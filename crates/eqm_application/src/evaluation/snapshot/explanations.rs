//! Stable explanation tokens and their typed arguments.

use super::{DecisionSnapshotError, lineage, obligation};
use crate::evaluation::AdmittedParticipantConformance;
use crate::storage::sqlite::FrozenEvaluationInputs;
use eqm_domain::{EvidencePayload, ExpectedSelectionSource};
use eqm_engine::{
    CampaignRetryReason, CampaignRetryReport, CampaignRetryState, CampaignSelectionReport,
    CampaignSelectionState, CompleteCoverageMismatch, CoverageMismatch, CoverageStatus,
    EvidenceOutcome, ExecutableSelectionReason, FacetReason, FacetStatus, FacetWaiverReport,
    FinalizedWorkspaceGraph, FreshnessStatus, ManualReviewReason, ReferenceComparison,
    SupportingCheck, TargetConformance, TrustEvaluation, TruthValue, UnresolvedCoordinate,
    UnresolvedReason, VerificationAssessment, VerificationBinding, VerificationDimension,
    VerificationObject, VerificationReason, VerificationStatus, WaiverInvalidReason,
};
use eqm_protocol::{EvidenceSubjectV2Dto, WireUint};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

macro_rules! tokens {
    ($name:ident, $ty:ident, $($case:ident => $token:literal),+ $(,)?) => {
        const fn $name(value: $ty) -> &'static str {
            match value {
                $($ty::$case => $token,)+
            }
        }
    };
}

tokens!(facet_status, FacetStatus,
    NotApplicable => "not_applicable", Satisfied => "satisfied", Waived => "waived",
    Failed => "failed", Stale => "stale", Missing => "missing", Unstable => "unstable",
    Unknown => "unknown",
);
tokens!(coverage_status, CoverageStatus, Covered => "covered", Missing => "missing", Unknown => "unknown");
tokens!(retry_state, CampaignRetryState,
    Passed => "passed", Failed => "failed", Missing => "missing", Unstable => "unstable",
    Unknown => "unknown", PendingKindEvaluation => "pending_kind_evaluation",
);
tokens!(truth, TruthValue, True => "true", False => "false", Unknown => "unknown");
tokens!(evidence_outcome, EvidenceOutcome,
    Satisfied => "satisfied", Failed => "failed", Missing => "missing",
    Unstable => "unstable", Unknown => "unknown",
);
tokens!(freshness, FreshnessStatus, Fresh => "fresh", Stale => "stale", Unknown => "unknown");
tokens!(trust, TrustEvaluation,
    Sufficient => "sufficient", Insufficient => "insufficient", Unknown => "unknown",
);
tokens!(support, SupportingCheck,
    NotRequired => "not_required", Passed => "passed", Failed => "failed",
    Missing => "missing", Unknown => "unknown",
);
tokens!(target_status, TargetConformance,
    Conformant => "conformant", ConditionallyConformant => "conditionally_conformant",
    Nonconformant => "nonconformant",
);
tokens!(verification_status, VerificationStatus,
    Unknown => "unknown", Rejected => "rejected", Insufficient => "insufficient",
    MeetsMinimum => "meets_minimum",
);
tokens!(dimension, VerificationDimension,
    Signature => "signature", Identity => "identity", Issuer => "issuer",
    SignerAuthority => "signer_authority", Producer => "producer", Subject => "subject",
    ExecutionContext => "execution_context", TemporalEligibility => "temporal_eligibility",
    Revocation => "revocation", Material => "material",
);
tokens!(comparison, ReferenceComparison,
    MissingExpectation => "missing_expectation", InvalidCounts => "invalid_counts",
    FailedCount => "failed_count", IncompleteCounts => "incomplete_counts",
    MissingObject => "missing_object", IdentityMismatch => "identity_mismatch",
    IncompleteInventory => "incomplete_inventory", IneligibleTime => "ineligible_time",
    MissingFact => "missing_fact", Mismatch => "mismatch", Match => "match",
);
tokens!(waiver_reason, WaiverInvalidReason,
    Status => "status", PolicyProhibits => "policy_prohibits", Policy => "policy",
    Subject => "subject", Unit => "unit", Requirement => "requirement", Facet => "facet",
    Profiles => "profiles", Date => "date", Duration => "duration", Approvers => "approvers",
    Controls => "controls", UnsatisfiedControls => "unsatisfied_controls", Approval => "approval",
    Context => "context", DuplicateIdentity => "duplicate_identity",
);
tokens!(coverage_axis, CoverageMismatch,
    EvidenceSpecId => "evidence_spec_id", EvidenceSpecDigest => "evidence_spec_digest",
    Requirement => "requirement", Facet => "facet", Subject => "subject",
    Repository => "repository", RepositoryIdentity => "repository_identity",
    SourceCommit => "source_commit", Build => "build", Artifact => "artifact",
    TargetConfiguration => "target_configuration", Target => "target", Unit => "unit",
    Kind => "kind", ContractDigest => "contract_digest", BindingDigest => "binding_digest",
    PolicyDigest => "policy_digest", RunnerDigest => "runner_digest", AdapterDigest => "adapter_digest",
    RuntimeFacts => "runtime_facts", Profiles => "profiles", ReleaseContext => "release_context",
);
tokens!(unresolved_reason, UnresolvedReason,
    NotApplicable => "not_applicable", UnknownApplicability => "unknown_applicability",
    UnknownParticipation => "unknown_participation", MissingScopeAuthority => "missing_scope_authority",
    UnmatchedPolicy => "unmatched_policy",
);

fn source(value: &ExpectedSelectionSource) -> Value {
    json!({
        "binding": value.binding.as_str(),
        "binding_revision": WireUint::new(value.binding_revision.get()),
        "binding_digest": value.binding_digest.to_string(),
        "specification": value.specification.as_str(),
        "specification_digest": value.specification_digest.to_string(),
        "plan": value.plan.as_str(),
        "campaign": value.campaign.as_str(),
    })
}

fn mismatch(value: &CompleteCoverageMismatch) -> Value {
    use CompleteCoverageMismatch::*;
    match value {
        Structural(axis) => json!({"kind": "structural", "axis": coverage_axis(*axis)}),
        Coordinate => json!({"kind": "coordinate"}),
        ObligationIdentity => json!({"kind": "obligation_identity"}),
        SubjectManifest => json!({"kind": "subject_manifest"}),
        Plan => json!({"kind": "plan"}),
        Campaign => json!({"kind": "campaign"}),
        LogicalCase => json!({"kind": "logical_case"}),
    }
}

fn retry(reason: &CampaignRetryReason) -> Value {
    use CampaignRetryReason::*;
    match reason {
        Terminal(value) => json!({"kind": "terminal", "outcome": value.as_str()}),
        ImmutableConflict => json!({"kind": "immutable_conflict"}),
        MissingSelectedCase(value, case) => json!({
            "kind": "missing_selected_case", "source": source(value), "case": case.as_str(),
        }),
        PendingKind(value) => json!({"kind": "pending_kind", "evidence_kind": value.as_str()}),
    }
}

fn executable(reason: &ExecutableSelectionReason) -> Value {
    use ExecutableSelectionReason::*;
    match reason {
        Terminal(value) => json!({"kind": "terminal", "outcome": value.as_str()}),
        ImmutableConflict => json!({"kind": "immutable_conflict"}),
        MissingSelectedCase(value, case) => json!({
            "kind": "missing_selected_case", "source": source(value), "case": case.as_str(),
        }),
        ZeroSelection => json!({"kind": "zero_selection"}),
        NoPassingCount => json!({"kind": "no_passing_count"}),
        FailedCount => json!({"kind": "failed_count"}),
        SkippedCount => json!({"kind": "skipped_count"}),
        FilteredCount => json!({"kind": "filtered_count"}),
        QuarantinedCount => json!({"kind": "quarantined_count"}),
        InsufficientPassingCases => json!({"kind": "insufficient_passing_cases"}),
        IndependentVerificationRequired => json!({"kind": "independent_verification_required"}),
        StructuralFactsRequired => json!({"kind": "structural_facts_required"}),
    }
}

fn manual(reason: &ManualReviewReason) -> Value {
    use ManualReviewReason::*;
    match reason {
        Terminal(value) => json!({"kind": "terminal", "outcome": value.as_str()}),
        ImmutableConflict => json!({"kind": "immutable_conflict"}),
        MissingSelectedCase(value, case) => json!({
            "kind": "missing_selected_case", "source": source(value), "case": case.as_str(),
        }),
        InsufficientPassingSlots => json!({"kind": "insufficient_passing_slots"}),
        IndependentVerificationRequired => json!({"kind": "independent_verification_required"}),
        DistinctAuthorizedPrincipalsRequired => {
            json!({"kind": "distinct_authorized_principals_required"})
        }
        UnsupportedPayload => json!({"kind": "unsupported_payload"}),
    }
}

fn verification_reason(reason: &VerificationReason) -> Value {
    use VerificationReason::*;
    match reason {
        MissingFacts => json!({"kind": "missing_facts"}),
        BindingMismatch => json!({"kind": "binding_mismatch"}),
        MissingDimension(check) => {
            json!({"kind": "missing_dimension", "dimension": dimension(*check)})
        }
        RejectedDimension(check) => {
            json!({"kind": "rejected_dimension", "dimension": dimension(*check)})
        }
        MissingEffectiveTrust => json!({"kind": "missing_effective_trust"}),
        BelowMinimum => json!({"kind": "below_minimum"}),
    }
}

fn subject(
    value: &eqm_domain::EvidenceSubject,
) -> Result<EvidenceSubjectV2Dto, DecisionSnapshotError> {
    EvidenceSubjectV2Dto::try_from(value).map_err(|_| DecisionSnapshotError::Context)
}

pub(super) fn binding_record(
    binding: &VerificationBinding,
) -> Result<Value, DecisionSnapshotError> {
    let (kind, digest) = match binding.object {
        VerificationObject::Evidence(value) => ("evidence_v2", value.as_digest()),
        VerificationObject::EvidenceV1(value) => ("evidence_v1", value),
        VerificationObject::Candidate(value) => ("candidate", value),
        VerificationObject::Release(value) => ("release", value),
        VerificationObject::Runtime(value) => ("runtime", value),
        VerificationObject::Inventory(value) => ("inventory", value),
    };
    let context = crate::trust::verification_binding_digest(binding)
        .map_err(|_| DecisionSnapshotError::Context)?;
    Ok(json!({
        "binding": context.to_string(),
        "obligation": binding.obligation.to_string(),
        "object": {"kind": kind, "digest": digest.to_string()},
        "subject": subject(&binding.subject)?,
    }))
}

fn verification(assessment: &VerificationAssessment) -> Result<Value, DecisionSnapshotError> {
    let mut record = json!({
        "input": binding_record(assessment.binding())?,
        "minimum_trust": assessment.minimum_trust().as_str(),
        "status": verification_status(assessment.status()),
        "reasons": assessment.reasons().iter().map(verification_reason).collect::<Vec<_>>(),
    });
    if let Some(content) = assessment.source_content() {
        record["verified_source_content"] = json!(content.to_string());
    }
    Ok(record)
}

fn waiver(report: &FacetWaiverReport, applied: Option<&eqm_domain::WaiverId>) -> Value {
    let mut record = json!({
        "context_valid": report.context_valid,
        "provisional": facet_status(report.provisional),
        "status": facet_status(report.status),
        "ambiguous": report.ambiguous.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
        "rejected": report.rejected.iter().map(|(id, reasons)| {
            json!({"id": id.as_str(), "reasons": reasons.iter().map(|value| waiver_reason(*value)).collect::<Vec<_>>()})
        }).collect::<Vec<_>>(),
    });
    if let Some(id) = applied {
        record["applied"] = json!(id.as_str());
    }
    record
}

fn reason(value: &FacetReason) -> Result<Value, DecisionSnapshotError> {
    use FacetReason::*;
    Ok(match value {
        Applicability(value) => json!({"kind": "applicability", "state": truth(*value)}),
        Context => json!({"kind": "context"}),
        Coverage(value) => json!({"kind": "coverage", "state": coverage_status(*value)}),
        Outcome(value) => json!({"kind": "outcome", "state": evidence_outcome(*value)}),
        Freshness(value) => json!({"kind": "freshness", "state": freshness(*value)}),
        Trust(value) => json!({"kind": "trust", "state": trust(*value)}),
        Structure(value) => json!({"kind": "structure", "state": support(*value)}),
        Exposure(value) => json!({"kind": "exposure", "state": support(*value)}),
        Release(value) => json!({"kind": "release", "state": support(*value)}),
        MissingSelectionEvaluation => json!({"kind": "missing_selection_evaluation"}),
        Retry(value) => json!({"kind": "retry", "detail": retry(value)}),
        Executable(value) => json!({"kind": "executable", "detail": executable(value)}),
        Review(value) => json!({"kind": "manual_review", "detail": manual(value)}),
        Reference(case, value) => json!({
            "kind": "reference", "case": case.logical_case.as_str(),
            "subject": subject(&case.subject)?, "comparison": comparison(*value),
        }),
        ReferenceCount { matched, minimum } => json!({
            "kind": "reference_count",
            "matched": WireUint::new(*matched as u64),
            "minimum": WireUint::new(minimum.get()),
        }),
        EvaluationTime => json!({"kind": "evaluation_time"}),
        RejectedEvidence(selection, digest, axes) => json!({
            "kind": "rejected_evidence", "source": source(selection),
            "result": digest.to_string(), "axes": axes.iter().map(mismatch).collect::<Vec<_>>(),
        }),
        UnboundWaiver(id) => json!({"kind": "unbound_waiver", "id": id.as_str()}),
    })
}

fn retry_history(value: &CampaignRetryReport<'_>) -> Result<Value, DecisionSnapshotError> {
    let cases = value.histories().iter().map(|(case, history)| {
        let attempts = history.attempts().iter().map(|(attempt, assertions)| {
            let assertions = assertions.iter().map(|(digest, result)| {
                let mut record = json!({"semantic": digest.to_string(), "kind": result.kind().as_str()});
                match result.payload() {
                    EvidencePayload::Test(execution)
                    | EvidencePayload::Snapshot(execution)
                    | EvidencePayload::StructuralCheck(execution) => {
                        record["outcomes"] = json!(execution.attempts().iter().map(|attempt| {
                            json!({"number": WireUint::new(attempt.number().get()), "outcome": attempt.outcome().as_str()})
                        }).collect::<Vec<_>>());
                    }
                    EvidencePayload::ManualReview { outcome, reviewer, .. } => {
                        record["outcome"] = json!(outcome.as_str());
                        record["reviewer"] = json!(reviewer.as_str());
                    }
                    EvidencePayload::StaticInventory { .. }
                    | EvidencePayload::RuntimeSnapshot { .. }
                    | EvidencePayload::ReleaseRecord { .. } => {}
                }
                record
            }).collect::<Vec<_>>();
            json!({"lineage": lineage(attempt), "assertions": assertions})
        }).collect::<Vec<_>>();
        Ok(json!({
            "subject": subject(&case.subject)?,
            "case": case.logical_case.as_str(),
            "state": retry_state(history.state()),
            "reasons": history.reasons().iter().map(retry).collect::<Vec<_>>(),
            "attempts": attempts,
        }))
    }).collect::<Result<Vec<_>, DecisionSnapshotError>>()?;
    let sources = value
        .source_cases()
        .iter()
        .map(|((selection, case), matches)| {
            let subjects = matches
                .iter()
                .map(|item| subject(&item.subject))
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, DecisionSnapshotError>(json!({
                "source": source(selection), "case": case.as_str(), "subjects": subjects,
            }))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "state": retry_state(value.state()),
        "reasons": value.reasons().iter().map(retry).collect::<Vec<_>>(),
        "cases": cases,
        "sources": sources,
    }))
}

fn campaign(value: &CampaignSelectionReport<'_>) -> Result<Value, DecisionSnapshotError> {
    let state = match value.state() {
        CampaignSelectionState::MissingAuthority => json!({"state": "missing_authority"}),
        CampaignSelectionState::MissingCampaign => json!({"state": "missing_campaign"}),
        CampaignSelectionState::Ambiguous(ids) => json!({
            "state": "ambiguous", "campaigns": ids.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
        }),
        CampaignSelectionState::Selected(selected) => json!({
            "state": "selected", "plan": selected.plan().as_str(), "campaign": selected.campaign().as_str(),
        }),
    };
    let audit = value.audit();
    let mut deliveries = BTreeSet::new();
    for report in audit.matching().values() {
        for (attempt, observations) in report.normalized().attempts() {
            for (semantic, observation) in observations.assertions() {
                for delivery in observation.deliveries() {
                    deliveries.insert((attempt, semantic, delivery));
                }
            }
        }
    }
    let deliveries = deliveries
        .into_iter()
        .map(|(attempt, semantic, delivery)| {
            Ok(json!({
                "subject": subject(attempt.subject())?,
                "lineage": lineage(attempt.lineage()),
                "semantic": semantic.to_string(),
                "raw": delivery.raw_identity().to_string(),
                "specification": delivery.evidence_spec_id().as_str(),
                "provenance": delivery.provenance().as_str(),
            }))
        })
        .collect::<Result<Vec<_>, DecisionSnapshotError>>()?;
    let matching = audit
        .matching()
        .iter()
        .map(|(selection, report)| {
            let matched = report.matched().iter().map(|((context, attempt), assertions)| {
            Ok(json!({
                "subject": subject(context)?, "lineage": lineage(attempt),
                "assertions": assertions.iter().map(ToString::to_string).collect::<Vec<_>>(),
            }))
        }).collect::<Result<Vec<_>, DecisionSnapshotError>>()?;
            let conflicts = report
                .conflicts()
                .iter()
                .map(|(context, attempt)| {
                    Ok(json!({"subject": subject(context)?, "lineage": lineage(attempt)}))
                })
                .collect::<Result<Vec<_>, DecisionSnapshotError>>()?;
            let rejected = report.rejected().iter().map(|(digest, axes)| json!({
            "result": digest.to_string(), "axes": axes.iter().map(mismatch).collect::<Vec<_>>(),
        })).collect::<Vec<_>>();
            Ok::<_, DecisionSnapshotError>(json!({
                "source": source(selection),
                "matched": matched,
                "conflicts": conflicts,
                "eligible": report.eligible().iter().map(|(result, attempt)| json!({
                    "result": result.to_string(), "lineage": lineage(attempt),
                })).collect::<Vec<_>>(),
                "rejected": rejected,
            }))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut record = json!({
        "selection": state,
        "coverage": coverage_status(audit.status()),
        "observed_cases": audit.observed().iter().map(|case| case.as_str()).collect::<Vec<_>>(),
        "missing_cases": audit.missing().iter().map(|(selection, cases)| json!({
            "source": source(selection), "cases": cases.iter().map(|case| case.as_str()).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "matching": matching,
        "deliveries": deliveries,
    });
    if let Some(history) = value.history() {
        record["retry_history"] = retry_history(history)?;
    }
    Ok(record)
}

fn unresolved(
    graph: &FinalizedWorkspaceGraph,
    pins: &BTreeMap<eqm_domain::TargetId, eqm_domain::TargetConfigurationDigest>,
    value: &UnresolvedCoordinate,
) -> Result<Value, DecisionSnapshotError> {
    let mut record = json!({
        "unit": value.unit.as_str(),
        "requirement": value.requirement.as_str(),
        "reason": unresolved_reason(value.reason),
    });
    if let Some(subject) = &value.subject {
        let scope = crate::obligation_identity::subject(graph.graph(), subject, pins)
            .map_err(|_| DecisionSnapshotError::Context)?;
        let bytes = eqm_manifest::canonicalize_obligation_scope_v2(&scope)
            .map_err(|_| DecisionSnapshotError::Context)?;
        record["subject"] =
            serde_json::from_slice(&bytes).map_err(|_| DecisionSnapshotError::Encoding)?;
    }
    Ok(record)
}

pub(super) fn outcome(
    graph: &FinalizedWorkspaceGraph,
    captured: &FrozenEvaluationInputs,
    result: &AdmittedParticipantConformance<'_>,
) -> Result<Value, DecisionSnapshotError> {
    let resolution = result.conformance().resolution();
    let facets = resolution.universe().coordinates().iter().map(|key| {
        let identity = obligation(captured, key)?;
        let Some(decision) = resolution.decisions().get(key) else {
            let required = result.unavailable_verification().get(key)
                .into_iter().flatten().map(binding_record).collect::<Result<Vec<_>, _>>()?;
            return Ok(json!({
                "obligation": identity, "status": "unavailable", "unavailable_verification": required,
            }));
        };
        let mut facet = json!({
            "obligation": identity,
            "status": facet_status(decision.status()),
            "provisional": facet_status(decision.provisional()),
            "reasons": decision.reasons().iter().map(reason).collect::<Result<Vec<_>, _>>()?,
            "verification": decision.verification().iter().map(verification).collect::<Result<Vec<_>, _>>()?,
        });
        if let Some(value) = decision.waiver() {
            facet["waiver"] = waiver(value, crate::query::contributing_waiver(decision));
        }
        if let Some(value) = result.campaigns().get(key) {
            facet["campaign"] = campaign(value)?;
        }
        Ok::<_, DecisionSnapshotError>(facet)
    }).collect::<Result<Vec<_>, _>>()?;
    let pins = graph
        .graph()
        .targets()
        .keys()
        .filter_map(|target| {
            captured
                .identities()
                .frozen_target_configuration(target)
                .map(|pin| (target.clone(), pin))
        })
        .collect();
    let targets = result.conformance().targets().iter().map(|(target, assessment)| {
        Ok::<_, DecisionSnapshotError>(json!({
            "target": target.as_str(),
            "status": target_status(assessment.status()),
            "required": assessment.required().iter().map(|key| obligation(captured, key)).collect::<Result<Vec<_>, _>>()?,
            "missing": assessment.missing().iter().map(|key| obligation(captured, key)).collect::<Result<Vec<_>, _>>()?,
            "unresolved": assessment.unresolved().iter().map(|value| unresolved(graph, &pins, value)).collect::<Result<Vec<_>, _>>()?,
            "waivers": assessment.waivers().iter().map(|id| id.as_str()).collect::<Vec<_>>(),
        }))
    }).collect::<Result<Vec<_>, _>>()?;
    let optional = result
        .optional_verification()
        .iter()
        .map(verification)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "facets": facets,
        "targets": targets,
        "optional_verification": eqm_protocol::CanonicalSet::from_members(optional)
            .map_err(|_| DecisionSnapshotError::Encoding)?,
    }))
}
