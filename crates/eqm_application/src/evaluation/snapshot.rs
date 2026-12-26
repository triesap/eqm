//! Immutable canonical snapshots of evaluated frozen inputs.

mod explanations;

use super::participants::{
    AdmittedParticipantConformance, AdmittedParticipantError, PreparedParticipantInputs,
    evaluate_frozen_participant_conformance,
};
use crate::authority::EvaluatorIdentity;
use crate::storage::sqlite::FrozenEvaluationInputs;
use eqm_domain::{
    DigestDomain, EvidenceLineage, EvidenceSubject, FactValue, RawEvidenceObject, RawObjectDigest,
    Sha256Digest, UtcInstantV2,
};
use eqm_engine::{FinalizedWorkspaceGraph, ObligationKey, ReferenceExpectation};
use eqm_protocol::{
    CanonicalInstant, CanonicalSet, CheckedReleaseEvaluationContextV2, CheckedSubjectManifestV2,
    ObligationQueryFiltersV2, ObligationViewV2Dto, ObligationsReportV2Dto, WireInt,
    canonical_evidence_subject_v2, canonical_member_bytes,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

/// One immutable decision and its exact canonical record.
pub struct DecisionSnapshot<'a> {
    digest: Sha256Digest,
    bytes: Vec<u8>,
    originals: BTreeMap<RawObjectDigest, NonZeroUsize>,
    result: AdmittedParticipantConformance<'a>,
}

impl<'a> DecisionSnapshot<'a> {
    /// Returns the semantic identity under the decision domain.
    #[must_use]
    pub const fn digest(&self) -> Sha256Digest {
        self.digest
    }

    /// Returns the complete canonical decision bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the typed outcome used to construct the immutable record.
    #[must_use]
    pub const fn result(&self) -> &AdmittedParticipantConformance<'a> {
        &self.result
    }

    pub(crate) const fn originals(&self) -> &BTreeMap<RawObjectDigest, NonZeroUsize> {
        &self.originals
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub(crate) fn into_archive_parts(
        self,
    ) -> (
        Vec<u8>,
        BTreeMap<RawObjectDigest, NonZeroUsize>,
        AdmittedParticipantConformance<'a>,
    ) {
        (self.bytes, self.originals, self.result)
    }
}

/// A decision snapshot could not be constructed without losing context.
#[derive(Debug)]
pub enum DecisionSnapshotError {
    /// The evaluated graph, time, context, or typed description is inconsistent.
    Context,
    /// A protected evaluator pin differed or no development evaluator was named.
    Evaluator,
    /// The query projection for the complete scope failed.
    Scope(crate::QueryPreparationError),
    /// The prepared input could not be evaluated.
    Evaluation(AdmittedParticipantError),
    /// Canonical serialization failed or exceeded the snapshot byte limit.
    Encoding,
}

impl Display for DecisionSnapshotError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Context => formatter.write_str("decision context is incomplete or inconsistent"),
            Self::Evaluator => {
                formatter.write_str("decision evaluator identity is unavailable or inconsistent")
            }
            Self::Scope(error) => write!(formatter, "decision scope projection failed: {error}"),
            Self::Evaluation(error) => write!(formatter, "frozen evaluation failed: {error}"),
            Self::Encoding => formatter.write_str("canonical decision exceeds its encoding bound"),
        }
    }
}

impl Error for DecisionSnapshotError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Scope(error) => Some(error),
            Self::Evaluation(error) => Some(error),
            _ => None,
        }
    }
}

fn obligation(
    captured: &FrozenEvaluationInputs,
    key: &ObligationKey,
) -> Result<String, DecisionSnapshotError> {
    captured
        .identities()
        .identities()
        .get(key)
        .map(|identity| identity.digest().to_string())
        .ok_or(DecisionSnapshotError::Context)
}

pub(super) fn lineage(value: &EvidenceLineage) -> Value {
    json!({
        "plan": value.plan().as_str(),
        "campaign": value.campaign().as_str(),
        "run": value.run().as_str(),
        "case": value.logical_case().as_str(),
        "attempt": value.attempt().as_str(),
    })
}

fn fact_value(value: &FactValue) -> Value {
    match value {
        FactValue::Boolean(value) => json!({"type": "boolean", "value": value}),
        FactValue::Integer(value) => json!({"type": "integer", "value": WireInt::new(*value)}),
        FactValue::Symbol(value) => json!({"type": "symbol", "value": value.as_str()}),
        FactValue::Text(value) => json!({"type": "text", "value": value.as_str()}),
    }
}

fn reference_comparison(value: &ReferenceExpectation) -> Value {
    match value {
        ReferenceExpectation::Inventory {
            entry,
            present,
            attribute,
        } => {
            let mut projection = json!({
                "kind": "inventory",
                "entry": [entry.0.as_str(), entry.1.as_str()],
                "present": present,
            });
            if let Some((key, value)) = attribute {
                projection["attribute"] = json!([key.as_str(), fact_value(value)]);
            }
            projection
        }
        ReferenceExpectation::Runtime {
            record_type,
            provider,
            fact,
            value,
        } => json!({
            "kind": "runtime",
            "record_type": record_type.as_str(),
            "provider": provider.as_str(),
            "fact": [fact.0.as_str(), fact.1.as_str(), fact.2.as_str()],
            "value": fact_value(value),
        }),
        ReferenceExpectation::Release(subject) => json!({
            "kind": "release",
            "target": subject.target.as_str(),
            "app_version": subject.app_version.as_str(),
            "build_number": subject.build_number.as_str(),
            "source_commit": subject.source_commit.as_str(),
            "artifact_digest": subject.artifact_digest.to_string(),
            "channel": subject.channel.to_string(),
        }),
    }
}

fn input_projection(
    prepared: &PreparedParticipantInputs<'_, '_, '_>,
) -> Result<Value, DecisionSnapshotError> {
    use DecisionSnapshotError::{Context, Encoding};
    let captured = prepared.frozen;
    let checked =
        CheckedSubjectManifestV2::from_bytes(captured.subjects().bytes()).map_err(|_| Context)?;
    let mut evidence: Vec<_> = captured.evidence().iter().collect();
    evidence.sort_unstable_by_key(|entry| {
        (
            entry.reference().raw(),
            entry.lineage(),
            entry.reference().semantic(),
        )
    });
    let evidence = evidence
        .iter()
        .map(|entry| {
            json!({
                "raw": entry.reference().raw().to_string(),
                "semantic": entry.reference().semantic().to_string(),
                "lineage": lineage(entry.lineage()),
            })
        })
        .collect::<Vec<_>>();
    let supporting: Vec<_> = captured
        .supporting()
        .iter()
        .map(|original| original.digest().to_string())
        .collect();
    let verification = captured.verification().iter().map(|record| {
        let binding = crate::trust::verification_binding_digest(record.binding()).map_err(|_| Context)?;
        Ok(json!({
            "raw": record.receipt().digest().to_string(),
            "binding": binding.to_string(),
            "verifier": record.verifier().to_string(),
            "material": record.material().iter().map(|original| original.digest().to_string()).collect::<Vec<_>>(),
        }))
    }).collect::<Result<Vec<_>, _>>()?;
    let selected_receipts = prepared
        .selected_receipts
        .iter()
        .map(|(binding, raw)| {
            let binding =
                crate::trust::verification_binding_digest(binding).map_err(|_| Context)?;
            Ok(json!({"binding": binding.to_string(), "raw": raw.to_string()}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let required = captured
        .required_verification()
        .iter()
        .map(|(key, bindings)| {
            let bindings = bindings
                .iter()
                .map(explanations::binding_record)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({"obligation": obligation(captured, key)?, "bindings": bindings}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let comparisons = captured
        .comparisons()
        .iter()
        .map(|(key, cases)| {
            let cases = cases
                .iter()
                .map(|(case, comparison)| {
                    json!({
                        "case": case.as_str(), "comparison": reference_comparison(comparison),
                    })
                })
                .collect::<Vec<_>>();
            Ok::<_, DecisionSnapshotError>(
                json!({"obligation": obligation(captured, key)?, "cases": cases}),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let campaigns = captured.campaigns().iter().map(|campaign| {
        Ok::<_, DecisionSnapshotError>(json!({
            "obligation": obligation(captured, &campaign.coordinate)?,
            "plan": campaign.plan.as_str(),
            "eligible": campaign.eligible.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
            "supersessions": campaign.supersessions.iter().map(|(from, to)| [from.as_str(), to.as_str()]).collect::<Vec<_>>(),
        }))
    }).collect::<Result<Vec<_>, _>>()?;
    let mut inputs = json!({
        "subjects": {"raw": captured.subjects().digest().to_string(), "assignments": checked.record()},
        "evidence": CanonicalSet::from_members(evidence).map_err(|_| Encoding)?,
        "supporting": supporting,
        "verification": verification,
        "selected_receipts": CanonicalSet::from_members(selected_receipts).map_err(|_| Encoding)?,
        "required_verification": required,
        "comparisons": comparisons,
        "campaigns": campaigns,
    });
    if let Some(candidate) = prepared.release_candidate() {
        inputs["release_candidate_subject"] =
            json!(release_candidate_digest(candidate)?.to_string());
    }
    Ok(inputs)
}

pub(super) fn release_candidate_digest(
    candidate: &EvidenceSubject,
) -> Result<Sha256Digest, DecisionSnapshotError> {
    let canonical =
        canonical_evidence_subject_v2(candidate).map_err(|_| DecisionSnapshotError::Context)?;
    Ok(Sha256Digest::hash_content(&canonical))
}

fn referenced_originals(
    captured: &FrozenEvaluationInputs,
) -> Result<BTreeMap<RawObjectDigest, NonZeroUsize>, DecisionSnapshotError> {
    let verification = captured
        .verification()
        .iter()
        .flat_map(|record| std::iter::once(record.receipt()).chain(record.material()));
    std::iter::once(captured.subjects())
        .chain(captured.evidence().iter().map(|item| item.original()))
        .chain(captured.supporting())
        .chain(verification)
        .map(|object: &RawEvidenceObject| {
            let length =
                NonZeroUsize::new(object.bytes().len()).ok_or(DecisionSnapshotError::Context)?;
            Ok((object.digest(), length))
        })
        .collect()
}

fn scope_projection(
    graph: &FinalizedWorkspaceGraph,
    captured: &FrozenEvaluationInputs,
    time: UtcInstantV2,
) -> Result<Value, DecisionSnapshotError> {
    use DecisionSnapshotError::{Context, Encoding, Scope};
    let query =
        crate::prepare_obligation_query(graph, captured.identities(), time, true).map_err(Scope)?;
    let ObligationsReportV2Dto::Success {
        context, result, ..
    } = query
        .view(ObligationQueryFiltersV2 {
            unit: None,
            target: None,
            statuses: CanonicalSet::empty(),
        })
        .map_err(Scope)?
    else {
        return Err(Context);
    };
    let records = result
        .records
        .iter()
        .map(|record| match record {
            ObligationViewV2Dto::Required {
                reference,
                coordinate,
                ..
            } => json!({
                "kind": "required", "reference": reference, "coordinate": coordinate,
            }),
            ObligationViewV2Dto::Unresolved {
                reason,
                unit,
                requirement,
                profiles,
                subject,
                release_context,
                ..
            } => json!({
                "kind": "unresolved", "reason": reason, "unit": unit, "requirement": requirement,
                "profiles": profiles, "subject": subject, "release_context": release_context,
            }),
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "semantic_graph_digest": context.semantic_graph_digest,
        "scope_bindings_digest": context.scope_bindings_digest,
        "policy": context.policy,
        "profiles": context.profiles,
        "mode": context.mode,
        "authority_origin": context.authority_origin,
        "release_context": context.release_context,
        "denominator": result.denominator,
        "records": CanonicalSet::from_members(records).map_err(|_| Encoding)?,
    }))
}

/// Evaluates checked inputs and constructs an immutable exact decision record.
/// Protected executions use the measured evaluator already in the capture.
/// A development caller supplies its explicit evaluator identity.
pub fn evaluate_decision_snapshot<'a>(
    graph: &FinalizedWorkspaceGraph,
    prepared: PreparedParticipantInputs<'_, 'a, '_>,
    development_evaluator: Option<&EvaluatorIdentity>,
) -> Result<DecisionSnapshot<'a>, DecisionSnapshotError> {
    evaluate_decision_snapshot_with_phase(graph, prepared, development_evaluator, None)
}

pub(crate) fn evaluate_decision_snapshot_for_release_phase<'a>(
    graph: &FinalizedWorkspaceGraph,
    prepared: PreparedParticipantInputs<'_, 'a, '_>,
    phase: &CheckedReleaseEvaluationContextV2,
) -> Result<DecisionSnapshot<'a>, DecisionSnapshotError> {
    evaluate_decision_snapshot_with_phase(graph, prepared, None, Some(phase))
}

fn evaluate_decision_snapshot_with_phase<'a>(
    graph: &FinalizedWorkspaceGraph,
    prepared: PreparedParticipantInputs<'_, 'a, '_>,
    development_evaluator: Option<&EvaluatorIdentity>,
    phase: Option<&CheckedReleaseEvaluationContextV2>,
) -> Result<DecisionSnapshot<'a>, DecisionSnapshotError> {
    use DecisionSnapshotError::{Context, Encoding, Evaluation, Evaluator};
    let captured = prepared.frozen;
    let time: UtcInstantV2 = captured
        .evaluated_at()
        .to_string()
        .parse()
        .map_err(|_| Context)?;
    let (evaluator, receipt) = match (captured.evaluator(), development_evaluator) {
        (Some(receipt), None) => (receipt.identity(), Some(receipt)),
        (None, Some(identity)) => (identity, None),
        _ => return Err(Evaluator),
    };
    if receipt.is_some_and(|value| value.request().release_phase_record().is_some())
        != phase.is_some()
        || phase.is_some_and(|phase| {
            prepared.release_candidate().is_none()
                || phase.evaluated_at() != time
                || captured.identities().universe().release_context()
                    != Some(phase.digest().as_digest())
        })
    {
        return Err(Context);
    }
    let scope = scope_projection(graph, captured, time)?;
    let mut inputs = input_projection(&prepared)?;
    if let Some(phase) = phase {
        inputs["release_phase"] = serde_json::to_value(phase.record()).map_err(|_| Encoding)?;
    }
    let skew = prepared.future_skew();
    let result = evaluate_frozen_participant_conformance(prepared).map_err(Evaluation)?;
    let (_, trust) = result.conformance().evaluation_context().ok_or(Context)?;
    let mut record = json!({
        "kind": "eqm:v2:decision",
        "evaluated_at": CanonicalInstant::new(time),
        "trust_configuration": trust.to_string(),
        "evaluator": evaluator_projection(evaluator),
        "scope": scope,
        "inputs": inputs,
        "outcome": explanations::outcome(graph, captured, &result)?,
    });
    if let Some(receipt) = receipt {
        record["authority"] = json!({
            "digest": receipt.authority().to_string(),
            "evaluator_receipt": receipt.digest().to_string(),
        });
    }
    if let Some(skew) = skew {
        record["future_skew_ms"] = json!(eqm_protocol::WireUint::new(skew.get()));
    }
    let bytes = canonical_member_bytes(&record).map_err(|_| Encoding)?;
    if bytes.len() > eqm_domain::MAX_RAW_EVIDENCE_BYTES {
        return Err(Encoding);
    }
    let digest = Sha256Digest::hash_domain(DigestDomain::Decision, &bytes);
    Ok(DecisionSnapshot {
        digest,
        bytes,
        originals: referenced_originals(captured)?,
        result,
    })
}

pub(super) fn evaluator_projection(evaluator: &EvaluatorIdentity) -> Value {
    json!({
        "program": evaluator.program.identity.as_str(),
        "artifact": evaluator.program.artifact.to_string(),
        "version": evaluator.version.as_str(),
        "configuration": evaluator.configuration.to_string(),
    })
}
