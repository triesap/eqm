//! Protected evaluation at distinct points in the release lifecycle.

use super::exposure::evaluate_authored_exposure;
use super::snapshot::VerifiedReleaseInputs;
use super::{
    ConsumedReleaseAuthorization, ReleaseExposure, ReleaseExposureReason, ReleaseSnapshotInputs,
};
use crate::authority::{AuthorityRequest, ProtectedWaiverApproval};
use crate::evaluation::{
    DecisionSnapshot, evaluate_decision_snapshot_for_release_phase, local_acquisition_profiles,
    prepare_frozen_inputs,
};
use crate::selection::prepare_protected_obligations_for_request;
use crate::session::PreparedSession;
use crate::storage::sqlite::{
    FreezeEvaluationError, FrozenEvaluationInputs, ReadOnlyEvidenceIndex, SupportingRecordError,
    SupportingRecordExpectation, VerificationReceiptError,
};
use crate::trust::{checked_runtime_v1, checked_runtime_v2};
use crate::{
    AuthorityProvider, PolicySelectionRequest, PreparedObligations, ProtectedPreparationError,
};
use eqm_domain::{
    EvaluationContextDigest, EvidenceScopeSubject, EvidenceSubject, ObligationDigest,
    RawObjectDigest, ReleaseRecord, Sha256Digest, TargetId, TrustLevel, UtcInstant,
    validate_deployed_release_time,
};
use eqm_engine::{
    AuthorityOrigin, CompleteParticipantConformance, EvaluationMode, VerificationObject,
};
use eqm_protocol::{
    CheckedReleaseEvaluationContextV2, CheckedReleaseEvaluationPhaseV2,
    CheckedReleasePromotionReceiptV2, CheckedSubjectManifestV2, ReleaseRecordDto, RuntimeFactsDto,
    RuntimeFactsV2Dto,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

/// A checked phase proposed for one workspace evaluation.
pub struct PreparedReleaseEvaluation<'a> {
    workspace: &'a PreparedSession,
    context: &'a CheckedReleaseEvaluationContextV2,
    evaluated_at: UtcInstant,
}

/// The predecessor supplied by the application, where the phase requires one.
pub enum ReleasePredecessor<'a> {
    /// Initial readiness has no deployment predecessor.
    None,
    /// An earlier readiness decision evaluated over its exact protected inputs.
    Readiness(&'a CandidateReadiness),
}

/// The evaluated phase and its canonical typed decision.
pub enum ReleaseEvaluation {
    /// Candidate evaluation before deployment.
    CandidateReadiness(Box<CandidateReadiness>),
    /// Evaluation of an actual later recorded promotion and its observation.
    DeployedConformance(Box<DeployedConformance>),
}

/// Owned immutable decision for a release phase, independent of input buffer lifetimes.
pub struct ReleasePhaseDecision {
    digest: Sha256Digest,
    bytes: Vec<u8>,
    originals: BTreeMap<RawObjectDigest, NonZeroUsize>,
    conformance: CompleteParticipantConformance,
    applied_waivers: BTreeMap<ObligationDigest, ProtectedWaiverApproval>,
}

impl ReleasePhaseDecision {
    fn from_snapshot(snapshot: DecisionSnapshot<'_>) -> Self {
        let digest = snapshot.digest();
        let conformance = snapshot.result().conformance().clone();
        let applied_waivers = snapshot.result().applied_waivers().clone();
        let (bytes, originals) = snapshot.into_archive_parts();
        Self {
            digest,
            conformance,
            bytes,
            originals,
            applied_waivers,
        }
    }

    /// Semantic identity of the exact canonical decision.
    #[must_use]
    pub const fn digest(&self) -> Sha256Digest {
        self.digest
    }

    /// Canonical bytes with the phase context bound in the decision scope.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Typed target, provider and scenario conformance.
    #[must_use]
    pub const fn conformance(&self) -> &CompleteParticipantConformance {
        &self.conformance
    }

    pub(crate) const fn originals(&self) -> &BTreeMap<RawObjectDigest, NonZeroUsize> {
        &self.originals
    }

    pub(crate) const fn applied_waivers(
        &self,
    ) -> &BTreeMap<ObligationDigest, ProtectedWaiverApproval> {
        &self.applied_waivers
    }
}

/// A readiness decision that can be supplied as an earlier checked result.
pub struct CandidateReadiness {
    context_digest: EvaluationContextDigest,
    manifest: Sha256Digest,
    subject: EvidenceSubject,
    evaluated_at: UtcInstant,
    decision: ReleasePhaseDecision,
}

impl CandidateReadiness {
    /// The immutable, phase-bound decision evaluated before deployment.
    #[must_use]
    pub const fn decision(&self) -> &ReleasePhaseDecision {
        &self.decision
    }

    pub(super) const fn context_digest(&self) -> EvaluationContextDigest {
        self.context_digest
    }

    pub(super) const fn manifest_digest(&self) -> Sha256Digest {
        self.manifest
    }

    pub(super) const fn subject(&self) -> &EvidenceSubject {
        &self.subject
    }

    pub(super) const fn evaluated_at(&self) -> UtcInstant {
        self.evaluated_at
    }
}

/// A later decision and the exposure derived from its selected observation.
pub struct DeployedConformance {
    decision: ReleasePhaseDecision,
    exposure: ReleaseExposure,
}

impl DeployedConformance {
    /// The immutable, phase-bound participant decision.
    #[must_use]
    pub const fn decision(&self) -> &ReleasePhaseDecision {
        &self.decision
    }

    /// Exposure evidence for the exact promoted subject.
    #[must_use]
    pub const fn exposure(&self) -> &ReleaseExposure {
        &self.exposure
    }
}

/// A later conformance assessment paired with matched authorization consumption.
/// The inner decision records conformance. The receipt separately records the
/// completed promotion, even when later runtime conformance fails.
pub struct ConsumedDeploymentConformance<'a> {
    conformance: DeployedConformance,
    consumption: &'a ConsumedReleaseAuthorization,
}

impl ConsumedDeploymentConformance<'_> {
    /// Returns the evaluated deployment and its exposure.
    #[must_use]
    pub const fn conformance(&self) -> &DeployedConformance {
        &self.conformance
    }

    /// Returns the consumption receipt matched to the verified release original.
    #[must_use]
    pub const fn receipt(&self) -> &CheckedReleasePromotionReceiptV2 {
        self.consumption.receipt()
    }
}

/// An exact lifecycle input was unavailable or did not match its preparation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseEvaluationError {
    /// The phase, instant, independently selected context or frozen scope differs.
    Context,
    /// The protected manifest does not identify one complete candidate subject.
    Candidate,
    /// The phase does not have the required exact earlier readiness decision.
    Predecessor,
    /// A pinned original is missing from the frozen inputs.
    MissingOriginal,
    /// Recorded promotion or runtime material differs from the candidate.
    Material,
    /// Authorization consumption does not match the verified deployment witness.
    Consumption,
}

impl Display for ReleaseEvaluationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Context => "release phase differs from the protected evaluation context",
            Self::Candidate => "the protected manifest does not identify one complete candidate",
            Self::Predecessor => "the exact earlier readiness decision is required",
            Self::MissingOriginal => "a phase-bound original is absent from the frozen inputs",
            Self::Material => "recorded promotion or observation differs from the exact subject",
            Self::Consumption => {
                "authorization consumption differs from the verified deployment witness"
            }
        };
        formatter.write_str(message)
    }
}

impl Error for ReleaseEvaluationError {}

/// Checks the proposed phase's evaluation instant. Protected authority is
/// required separately before evaluation.
pub fn prepare_release_evaluation<'a>(
    workspace: &'a PreparedSession,
    context: &'a CheckedReleaseEvaluationContextV2,
) -> Result<PreparedReleaseEvaluation<'a>, ReleaseEvaluationError> {
    let evaluated_at = workspace.evaluation_time();
    if context.evaluated_at().to_string().parse().ok() != Some(evaluated_at) {
        return Err(ReleaseEvaluationError::Context);
    }
    Ok(PreparedReleaseEvaluation {
        workspace,
        context,
        evaluated_at,
    })
}

impl PreparedReleaseEvaluation<'_> {
    /// Prepares protected authority under the exact phase context digest.
    pub fn prepare_authority<'a>(
        &self,
        claims: &PolicySelectionRequest,
        provider: Option<&'a dyn AuthorityProvider>,
    ) -> Result<PreparedObligations<'a>, ProtectedPreparationError> {
        if claims.origin() != AuthorityOrigin::ProtectedBaseline {
            return Err(ProtectedPreparationError::ProtectedClaimsRequired);
        }
        let record = match self.context.phase() {
            CheckedReleaseEvaluationPhaseV2::CandidateReadiness => None,
            CheckedReleaseEvaluationPhaseV2::DeployedConformance {
                deployment_record_digest,
                ..
            } => Some(deployment_record_digest),
        };
        let request = AuthorityRequest::new(EvaluationMode::Release)
            .with_release_phase(self.context.digest().as_digest(), record);
        let prepared = prepare_protected_obligations_for_request(
            self.workspace.finalized(),
            claims,
            provider,
            request,
        )?;
        if !prepared
            .selection()
            .policy()
            .required_targets()
            .contains(self.context.target())
        {
            return Err(ProtectedPreparationError::CandidateSubjectMismatch);
        }
        if record.is_none()
            && prepared
                .protected_expected_selections
                .as_ref()
                .and_then(|selected| selected.universe().expected_selections())
                .is_some_and(|selections| {
                    selections
                        .values()
                        .flatten()
                        .any(|evidence| evidence.kind() == eqm_domain::EvidenceKind::ReleaseRecord)
                })
        {
            return Err(ProtectedPreparationError::ReadinessRequiresDeploymentEvidence);
        }
        Ok(prepared)
    }

    /// Evaluates the selected phase against one read-only capture of its inputs.
    pub fn evaluate(
        &self,
        prepared: &PreparedObligations<'_>,
        inputs: ReleaseSnapshotInputs<'_>,
        predecessor: ReleasePredecessor<'_>,
    ) -> Result<Option<ReleaseEvaluation>, Box<dyn Error>> {
        self.evaluate_with_consumption(prepared, inputs, predecessor, None)
    }

    /// Evaluates a completed authorized promotion through the existing deployment lifecycle.
    /// The selected v1 original must independently verify and match the receipt.
    pub fn evaluate_consumed_deployment<'a>(
        &self,
        prepared: &PreparedObligations<'_>,
        inputs: ReleaseSnapshotInputs<'_>,
        readiness: &CandidateReadiness,
        consumption: &'a ConsumedReleaseAuthorization,
    ) -> Result<Option<ConsumedDeploymentConformance<'a>>, Box<dyn Error>> {
        let evaluation = self.evaluate_with_consumption(
            prepared,
            inputs,
            ReleasePredecessor::Readiness(readiness),
            Some(consumption),
        )?;
        match evaluation {
            Some(ReleaseEvaluation::DeployedConformance(conformance)) => {
                Ok(Some(ConsumedDeploymentConformance {
                    conformance: *conformance,
                    consumption,
                }))
            }
            None => Ok(None),
            Some(ReleaseEvaluation::CandidateReadiness(_)) => {
                Err(ReleaseEvaluationError::Consumption.into())
            }
        }
    }

    fn evaluate_with_consumption(
        &self,
        prepared: &PreparedObligations<'_>,
        inputs: ReleaseSnapshotInputs<'_>,
        predecessor: ReleasePredecessor<'_>,
        consumption: Option<&ConsumedReleaseAuthorization>,
    ) -> Result<Option<ReleaseEvaluation>, Box<dyn Error>> {
        use ReleaseEvaluationError::{Context, Predecessor};

        let target = self.context.target();
        let manifest = self.context.candidate_manifest_digest();
        let identities = inputs.capture.identities;
        let scope = identities.universe();
        let evaluator = inputs.capture.evaluator.ok_or(Context)?;
        let expected_record = match self.context.phase() {
            CheckedReleaseEvaluationPhaseV2::CandidateReadiness => None,
            CheckedReleaseEvaluationPhaseV2::DeployedConformance {
                deployment_record_digest,
                ..
            } => Some(deployment_record_digest),
        };
        if prepared
            .protected_expected_selections
            .as_ref()
            .map(|selected| selected.universe())
            != Some(scope)
            || scope.mode() != EvaluationMode::Release
            || scope.authority_origin() != AuthorityOrigin::ProtectedBaseline
            || scope.release_context() != Some(self.context.digest().as_digest())
            || evaluator.request().release_phase_record() != Some(expected_record)
            || !scope.matches_graph(self.workspace.finalized())
            || identities.evaluator_receipt() != Some(evaluator.digest())
            || prepared.evaluator_receipt().map(|receipt| receipt.digest())
                != Some(evaluator.digest())
            || inputs.capture.evaluated_at != self.evaluated_at
            || !scope.policy().required_targets().contains(target)
        {
            return Err(Context.into());
        }
        let previous = match (self.context.phase(), predecessor) {
            (CheckedReleaseEvaluationPhaseV2::CandidateReadiness, ReleasePredecessor::None) => None,
            (
                CheckedReleaseEvaluationPhaseV2::DeployedConformance {
                    readiness_context_digest,
                    readiness_decision_digest,
                    deployment_receipt_digest,
                    runtime_facts_digest,
                    ..
                },
                ReleasePredecessor::Readiness(readiness),
            ) => {
                let earlier = readiness.decision.conformance().resolution().universe();
                if readiness.context_digest.as_digest() != readiness_context_digest
                    || readiness.decision.digest() != readiness_decision_digest
                    || readiness.manifest != manifest
                    || readiness.evaluated_at >= self.evaluated_at
                    || !earlier.matches_graph(self.workspace.finalized())
                    || earlier.policy() != scope.policy()
                    || earlier.profiles() != scope.profiles()
                    || earlier.scope_bindings() != scope.scope_bindings()
                {
                    return Err(Predecessor.into());
                }
                Some((readiness, deployment_receipt_digest, runtime_facts_digest))
            }
            _ => return Err(Predecessor.into()),
        };
        if let Some(consumption) = consumption {
            let matches_predecessor_and_original = previous.is_some_and(|(readiness, raw, _)| {
                consumption.readiness_decision() == readiness.decision().digest()
                    && consumption.receipt().receipt().release_record_original == raw
            });
            if !matches_predecessor_and_original {
                return Err(ReleaseEvaluationError::Consumption.into());
            }
        }
        let Some(store) = self.workspace.evidence_store()? else {
            return Ok(None);
        };
        let Some(mut index) = ReadOnlyEvidenceIndex::open(&store)? else {
            return Ok(None);
        };
        let supporting = inputs.capture.supporting;
        let frozen = match index.freeze_evaluation_inputs(inputs.capture) {
            Ok(frozen) => frozen,
            Err(
                FreezeEvaluationError::Supporting(SupportingRecordError::MissingReference)
                | FreezeEvaluationError::Verification(VerificationReceiptError::MissingReference),
            ) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let subject = checked_frozen_phase_candidate(self.context, &frozen)?;
        let deployment = previous
            .map(|(readiness, receipt, runtime)| {
                if readiness.subject != subject {
                    return Err(Predecessor.into());
                }
                deployed_material(
                    &frozen,
                    supporting,
                    &subject,
                    receipt,
                    runtime,
                    readiness.evaluated_at,
                )
            })
            .transpose()?;
        let reports = inputs.verification.reports;
        let admitted = prepare_frozen_inputs(
            &frozen,
            inputs.facets,
            evaluator.trust_configuration(),
            inputs.verification,
            Some(&subject),
        )?;
        let decision = evaluate_decision_snapshot_for_release_phase(
            self.workspace.finalized(),
            admitted,
            self.context,
        )?;
        let evaluation = if let Some(deployment) = deployment {
            let verified = VerifiedReleaseInputs::new(
                decision.result().conformance(),
                target,
                &subject,
                reports,
            )?;
            let exposure =
                self.deployed_exposure(prepared, target, &verified, deployment, consumption)?;
            ReleaseEvaluation::DeployedConformance(Box::new(DeployedConformance {
                decision: ReleasePhaseDecision::from_snapshot(decision),
                exposure,
            }))
        } else {
            ReleaseEvaluation::CandidateReadiness(Box::new(CandidateReadiness {
                context_digest: self.context.digest(),
                manifest,
                subject,
                evaluated_at: self.evaluated_at,
                decision: ReleasePhaseDecision::from_snapshot(decision),
            }))
        };
        Ok(Some(evaluation))
    }

    fn deployed_exposure(
        &self,
        prepared: &PreparedObligations<'_>,
        target: &TargetId,
        verified: &VerifiedReleaseInputs<'_>,
        deployment: DeploymentMaterial<'_>,
        consumption: Option<&ConsumedReleaseAuthorization>,
    ) -> Result<ReleaseExposure, Box<dyn Error>> {
        let verified_payload =
            |object, payload| verified.trust(object, payload) == Some(TrustLevel::SignedCi);
        let trusted_release = deployment.record.claimed_trust() == TrustLevel::SignedCi
            && verified_payload(
                VerificationObject::Release(deployment.record.record_digest()),
                deployment.receipt_bytes,
            );
        if let Some(consumption) = consumption {
            let observed = consumption.receipt().receipt();
            if observed.channel != deployment.record.channel()
                || deployment.record.released_at().to_string().parse().ok()
                    != Some(observed.promoted_at)
                || !trusted_release
            {
                return Err(ReleaseEvaluationError::Consumption.into());
            }
        }
        let profile_values = local_acquisition_profiles(prepared.selection())?;
        let runtime = if deployment.runtime.target != target.as_str()
            || deployment.runtime.profile_values != profile_values
        {
            Err(ReleaseExposureReason::ForeignContext)
        } else if trusted_release
            && deployment.runtime.claimed_trust == TrustLevel::SignedCi.as_str()
            && verified_payload(
                VerificationObject::Runtime(deployment.runtime_digest),
                deployment.runtime_bytes,
            )
        {
            Ok(&deployment.runtime)
        } else {
            Err(ReleaseExposureReason::UnverifiedObservation)
        };
        evaluate_authored_exposure(self.workspace.finalized(), prepared, target, runtime)
    }
}

pub(crate) fn checked_frozen_phase_candidate(
    phase: &CheckedReleaseEvaluationContextV2,
    frozen: &FrozenEvaluationInputs,
) -> Result<EvidenceSubject, ReleaseEvaluationError> {
    use ReleaseEvaluationError::{Context, MissingOriginal};

    let target = phase.target();
    let scope = frozen.identities().universe();
    let digest = phase.digest().as_digest();
    let request = frozen
        .evaluator()
        .map(|evaluator| evaluator.request())
        .ok_or(Context)?;
    if scope.mode() != EvaluationMode::Release
        || scope.authority_origin() != AuthorityOrigin::ProtectedBaseline
        || scope.release_context() != Some(digest)
        || request.release_context() != Some(digest)
        || phase.evaluated_at().to_string().parse().ok() != Some(frozen.evaluated_at())
        || !scope.policy().required_targets().contains(target)
    {
        return Err(Context);
    }
    match phase.phase() {
        CheckedReleaseEvaluationPhaseV2::CandidateReadiness => {
            if request.release_phase_record() != Some(None) {
                return Err(Context);
            }
        }
        CheckedReleaseEvaluationPhaseV2::DeployedConformance {
            deployment_record_digest,
            deployment_receipt_digest,
            runtime_facts_digest,
            ..
        } => {
            if request.release_phase_record() != Some(Some(deployment_record_digest)) {
                return Err(Context);
            }
            for raw in [deployment_receipt_digest, runtime_facts_digest] {
                if !frozen
                    .supporting()
                    .iter()
                    .any(|original| original.digest().as_digest() == raw)
                {
                    return Err(MissingOriginal);
                }
            }
        }
    }
    candidate_subject(target, phase.candidate_manifest_digest(), frozen)
}

pub(super) fn candidate_subject(
    target: &TargetId,
    expected: Sha256Digest,
    frozen: &FrozenEvaluationInputs,
) -> Result<EvidenceSubject, ReleaseEvaluationError> {
    use ReleaseEvaluationError::Candidate;
    let checked =
        CheckedSubjectManifestV2::from_bytes(frozen.subjects().bytes()).map_err(|_| Candidate)?;
    if checked.digest().as_digest() != expected
        || frozen.subject_manifest().require_complete().is_err()
    {
        return Err(Candidate);
    }
    let configuration = frozen
        .identities()
        .frozen_target_configuration(target)
        .ok_or(Candidate)?;
    let mut subjects = frozen
        .subject_manifest()
        .assignments()
        .iter()
        .filter(|assignment| assignment.target_configuration() == Some(configuration))
        .map(|assignment| {
            EvidenceSubject::new(
                assignment.repository().clone(),
                Sha256Digest::hash_content(assignment.repository().as_str().as_bytes()),
                EvidenceScopeSubject::Target(target.clone()),
                assignment.source_commit().clone(),
                assignment.build_id().cloned(),
                assignment.artifact_digest(),
                configuration.as_digest(),
            )
        });
    let subject = subjects.next().ok_or(Candidate)?;
    if subjects.any(|other| other != subject) {
        return Err(Candidate);
    }
    Ok(subject)
}

struct DeploymentMaterial<'a> {
    record: ReleaseRecord,
    receipt_bytes: &'a [u8],
    runtime: RuntimeFactsDto,
    runtime_digest: Sha256Digest,
    runtime_bytes: &'a [u8],
}

fn deployed_material<'a>(
    frozen: &'a FrozenEvaluationInputs,
    supporting: &[crate::storage::sqlite::FrozenSupportingInput<'_>],
    subject: &EvidenceSubject,
    receipt: Sha256Digest,
    runtime: Sha256Digest,
    readiness_at: UtcInstant,
) -> Result<DeploymentMaterial<'a>, Box<dyn Error>> {
    use ReleaseEvaluationError::{Material, MissingOriginal};
    let original = |digest| {
        frozen
            .supporting()
            .iter()
            .find(|original| original.digest().as_digest() == digest)
            .map(|original| original.bytes())
            .ok_or(MissingOriginal)
    };
    let receipt_bytes = original(receipt)?;
    let runtime_bytes = original(runtime)?;
    let (_, record) = ReleaseRecordDto::decode(receipt_bytes)?;
    if !matches!(subject.scope(), EvidenceScopeSubject::Target(target) if target == record.target())
        || record.source_commit() != subject.source_commit()
        || Some(record.build_number().as_str()) != subject.build_id().map(|id| id.as_str())
        || Some(record.artifact_digest()) != subject.artifact_digest()
        || !supporting.iter().any(|input| {
            input.raw.as_digest() == receipt
                && matches!(&input.expected, SupportingRecordExpectation::ReleaseForPhase { digest, subject, .. }
                    if *digest == record.record_digest() && **subject == eqm_engine::ReleaseSubject::from(&record))
        })
    {
        return Err(Material.into());
    }
    let (observation, runtime_digest) = supporting
        .iter()
        .filter(|input| input.raw.as_digest() == runtime)
        .find_map(|input| match &input.expected {
            SupportingRecordExpectation::RuntimeV1 {
                subject: expected,
                digest,
            } if *expected == subject => Some(
                checked_runtime_v1(runtime_bytes, subject, *digest).map(|value| (value, *digest)),
            ),
            SupportingRecordExpectation::RuntimeV2 {
                subject: expected,
                digest,
            } if *expected == subject => Some(
                RuntimeFactsV2Dto::from_json(runtime_bytes)
                    .map_err(|_| crate::trust::VerificationError::InvalidRequest)
                    .and_then(|dto| checked_runtime_v2(dto, subject, *digest))
                    .map(|value| (value, *digest)),
            ),
            _ => None,
        })
        .ok_or(Material)??;
    validate_deployed_release_time(
        readiness_at,
        record.released_at(),
        observation.observed_at.parse()?,
        observation.expires_at.parse()?,
        frozen.evaluated_at(),
    )?;
    Ok(DeploymentMaterial {
        record,
        receipt_bytes,
        runtime: observation,
        runtime_digest,
        runtime_bytes,
    })
}
