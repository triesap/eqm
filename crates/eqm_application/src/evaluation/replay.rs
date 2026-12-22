//! Historical reproduction using exact archived context and checked originals.

use super::participants::{frozen_release_candidate, prepare_frozen_inputs};
use super::snapshot::{
    evaluate_decision_snapshot_for_release_phase, evaluator_projection, release_candidate_digest,
};
use super::{
    AdmittedFacetRequest, AdmittedParticipantError, DecisionSnapshotError,
    FrozenVerificationReports, PreparedParticipantInputs, evaluate_decision_snapshot,
};
use crate::authority::EvaluatorIdentity;
use crate::release::checked_frozen_phase_candidate;
use crate::storage::sqlite::{ArchivedDecision, DecisionArchiveError, FrozenEvaluationInputs};
use crate::trust::provenance::{receipt_bytes, verifier_context};
use crate::{EvidenceVerifier, VerificationError, VerificationReport, VerificationRequest};
use eqm_domain::{DurationMillis, Sha256Digest, TrustConfigurationDigest, UtcInstant};
use eqm_engine::{FinalizedWorkspaceGraph, ObligationKey};
use eqm_protocol::{CheckedReleaseEvaluationContextV2, WireUint, canonical_member_bytes};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// A reproduced historical decision and its recorded evaluation context.
/// This type carries no current acceptance or publication capability.
#[derive(Debug)]
pub struct HistoricalDecisionReplay {
    decision: Sha256Digest,
    evaluated_at: UtcInstant,
    canonical_decision: Vec<u8>,
}

impl HistoricalDecisionReplay {
    /// Returns the exact reproduced decision identity.
    #[must_use]
    pub const fn decision(&self) -> Sha256Digest {
        self.decision
    }

    /// Returns the historical time used by the evaluator.
    #[must_use]
    pub const fn evaluated_at(&self) -> UtcInstant {
        self.evaluated_at
    }

    /// Returns the canonical decision reproduced from the original inputs.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.canonical_decision
    }
}

/// Reproduction could not establish the original decision exactly.
#[derive(Debug)]
pub enum HistoricalReplayError {
    /// The operator's available evaluator differs from the archived identity.
    UnsupportedEvaluator,
    /// The archived decision or input manifest could not be interpreted.
    Archive(DecisionArchiveError),
    /// The prepared evaluation inputs do not match the archived context.
    ForeignInputs,
    /// The exact archived inputs no longer reproduce the recorded outcome.
    DifferentDecision,
    /// A selected archived receipt or its exact material could not be rechecked.
    Verification(VerificationError),
    /// Fresh historical checks disagree with the archived receipt bytes.
    DifferentReceipt,
    /// Admitted evidence could not be prepared for this historical context.
    Preparation(AdmittedParticipantError),
    /// The checked historical evaluation itself failed.
    Evaluation(DecisionSnapshotError),
}

impl Display for HistoricalReplayError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedEvaluator => formatter.write_str("archived evaluator is unavailable"),
            Self::Archive(error) => write!(formatter, "historical archive unavailable: {error}"),
            Self::ForeignInputs => {
                formatter.write_str("prepared inputs differ from the historical archive")
            }
            Self::DifferentDecision => {
                formatter.write_str("archived inputs did not reproduce the historical decision")
            }
            Self::Evaluation(error) => write!(formatter, "historical evaluation failed: {error}"),
            Self::Verification(error) => {
                write!(formatter, "historical verification failed: {error}")
            }
            Self::DifferentReceipt => {
                formatter.write_str("historical verification differs from its archived receipt")
            }
            Self::Preparation(error) => write!(
                formatter,
                "historical inputs could not be prepared: {error}"
            ),
        }
    }
}

impl Error for HistoricalReplayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Archive(error) => Some(error),
            Self::Evaluation(error) => Some(error),
            Self::Verification(error) => Some(error),
            Self::Preparation(error) => Some(error),
            _ => None,
        }
    }
}

/// One selected receipt freshly rechecked for a historical decision.
/// The internally checked facts cannot serve as a current verification report.
pub struct HistoricalDecisionReceipt<'a> {
    decision: Sha256Digest,
    request: &'a VerificationRequest<'a>,
    report: VerificationReport,
}

/// Rechecks a selected receipt at the archived time using its retained exact
/// copies of the signed original and verification material.
pub fn recheck_historical_decision_receipt<'a>(
    archive: &ArchivedDecision,
    frozen: &FrozenEvaluationInputs,
    request: &'a VerificationRequest<'a>,
    verifier: &dyn EvidenceVerifier,
) -> Result<HistoricalDecisionReceipt<'a>, HistoricalReplayError> {
    use HistoricalReplayError::{Archive, DifferentReceipt, ForeignInputs, Verification};
    if archive.evaluated_at().map_err(Archive)? != request.binding().evaluated_at
        || archive.trust_configuration().map_err(Archive)?
            != request.binding().trust_configuration.as_digest()
    {
        return Err(ForeignInputs);
    }
    let record = archive.input_record().map_err(Archive)?;
    let binding = crate::trust::verification_binding_digest(request.binding())
        .map_err(|_| ForeignInputs)?
        .to_string();
    let selection = record["inputs"]["selected_receipts"]
        .as_array()
        .ok_or(ForeignInputs)?
        .iter()
        .find(|entry| entry["binding"].as_str() == Some(binding.as_str()))
        .ok_or(ForeignInputs)?;
    let selected = selection["raw"].as_str().ok_or(ForeignInputs)?;
    let verifier_identity = verifier_context(request).map_err(Verification)?;
    let retained = frozen
        .verification()
        .iter()
        .find(|original| {
            original.binding() == request.binding()
                && original.verifier() == verifier_identity
                && original.receipt().digest().to_string() == selected
        })
        .ok_or(ForeignInputs)?;
    let rebound = request
        .with_archived_originals(retained.material())
        .map_err(Verification)?;
    let report = crate::verify_historical_input(rebound, verifier)
        .map_err(Verification)?
        .into_receipt_comparison(request)
        .map_err(Verification)?;
    if receipt_bytes(request, &report).map_err(Verification)? != retained.receipt().bytes() {
        return Err(DifferentReceipt);
    }
    Ok(HistoricalDecisionReceipt {
        decision: archive.reference().decision(),
        request,
        report,
    })
}

/// Independently prepared inputs needed to run historical reproduction.
pub struct HistoricalReplayRequest<'p, 'a, 'v> {
    /// Originals loaded using the archive's exact storage selection.
    pub frozen: &'p FrozenEvaluationInputs,
    /// Checked historical facet deliveries keyed by their exact coordinates.
    pub facets: BTreeMap<ObligationKey, Option<AdmittedFacetRequest<'a>>>,
    /// The historical trust configuration supplied by the local preparation.
    pub trust_configuration: TrustConfigurationDigest,
    /// Each selected receipt checked against the retained material.
    pub receipts: &'v [HistoricalDecisionReceipt<'v>],
}

/// Evaluates checked historical inputs at the recorded instant and compares
/// both the canonical input manifest and the resulting decision with the archive.
/// The caller supplies the identity it independently supports for this run.
pub fn replay_historical_decision(
    archive: &ArchivedDecision,
    historical_graph: &FinalizedWorkspaceGraph,
    request: HistoricalReplayRequest<'_, '_, '_>,
    available_evaluator: &EvaluatorIdentity,
) -> Result<HistoricalDecisionReplay, HistoricalReplayError> {
    use HistoricalReplayError::{Archive, ForeignInputs, Preparation};
    if archive.trust_configuration().map_err(Archive)? != request.trust_configuration.as_digest()
        || request
            .receipts
            .iter()
            .any(|receipt| receipt.decision != archive.reference().decision())
    {
        return Err(ForeignInputs);
    }
    let record = archive.input_record().map_err(Archive)?;
    let phase = record["inputs"]
        .get("release_phase")
        .map(|record| {
            let bytes = canonical_member_bytes(record).map_err(|_| ForeignInputs)?;
            CheckedReleaseEvaluationContextV2::from_bytes(&bytes).map_err(|_| ForeignInputs)
        })
        .transpose()?;
    // The recorded digest identifies the preparation rule and is checked
    // against the independently matched frozen originals before evaluation.
    let candidate = record["inputs"]
        .get("release_candidate_subject")
        .map(|recorded| {
            let candidate = match &phase {
                Some(phase) => checked_frozen_phase_candidate(phase, request.frozen)
                    .map_err(|_| ForeignInputs)?,
                None => frozen_release_candidate(request.frozen).map_err(Preparation)?,
            };
            let digest =
                release_candidate_digest(&candidate).map_err(HistoricalReplayError::Evaluation)?;
            if recorded.as_str() != Some(digest.to_string().as_str()) {
                return Err(ForeignInputs);
            }
            Ok(candidate)
        })
        .transpose()?;
    let future_skew = record
        .get("future_skew_ms")
        .map(|value| {
            let skew: WireUint =
                serde_json::from_value(value.clone()).map_err(|_| ForeignInputs)?;
            DurationMillis::new(skew.get()).map_err(|_| ForeignInputs)
        })
        .transpose()?;
    let reports: Vec<_> = request
        .receipts
        .iter()
        .map(|receipt| (receipt.request, &receipt.report))
        .collect();
    let verification = FrozenVerificationReports {
        reports: &reports,
        future_skew,
    };
    let prepared = prepare_frozen_inputs(
        request.frozen,
        request.facets,
        request.trust_configuration,
        verification,
        candidate.as_ref(),
    )
    .map_err(Preparation)?;
    replay_prepared(
        archive,
        historical_graph,
        prepared,
        available_evaluator,
        phase.as_ref(),
    )
}

fn replay_prepared(
    archive: &ArchivedDecision,
    historical_graph: &FinalizedWorkspaceGraph,
    prepared: PreparedParticipantInputs<'_, '_, '_>,
    available_evaluator: &EvaluatorIdentity,
    phase: Option<&CheckedReleaseEvaluationContextV2>,
) -> Result<HistoricalDecisionReplay, HistoricalReplayError> {
    use HistoricalReplayError::{
        Archive, DifferentDecision, Evaluation, ForeignInputs, UnsupportedEvaluator,
    };
    let record = archive.input_record().map_err(Archive)?;
    let protected = prepared.frozen.evaluator();
    if record["evaluator"] != evaluator_projection(available_evaluator)
        || protected.is_some_and(|receipt| receipt.identity() != available_evaluator)
    {
        return Err(UnsupportedEvaluator);
    }
    let evaluated_at = archive.evaluated_at().map_err(Archive)?;
    if prepared.frozen.evaluated_at() != evaluated_at {
        return Err(ForeignInputs);
    }
    let development_evaluator = protected.is_none().then_some(available_evaluator);
    let snapshot = match phase {
        Some(phase) => {
            evaluate_decision_snapshot_for_release_phase(historical_graph, prepared, phase)
        }
        None => evaluate_decision_snapshot(historical_graph, prepared, development_evaluator),
    }
    .map_err(Evaluation)?;
    if !archive
        .matches_reproduced_inputs(snapshot.bytes())
        .map_err(Archive)?
    {
        return Err(ForeignInputs);
    }
    if snapshot.digest() != archive.reference().decision()
        || snapshot.bytes() != archive.decision().bytes()
    {
        return Err(DifferentDecision);
    }
    Ok(HistoricalDecisionReplay {
        decision: snapshot.digest(),
        canonical_decision: snapshot.into_bytes(),
        evaluated_at,
    })
}
