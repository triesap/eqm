//! Pure current eligibility for an exact historical decision.

use super::DecisionSnapshot;
use crate::VerificationReport;
use crate::authority::ProtectedEvaluatorReceipt;
use crate::storage::sqlite::{ArchivedDecision, DecisionArchiveError};
use eqm_domain::{DurationMillis, ReleaseRecord, Sha256Digest, UtcInstant};
use eqm_engine::{
    CompletePolicyResolution, EvaluationMode, FacetStatus, FreshnessLimits, ObligationKey,
    ObservationAge, ReleaseSubject, UnresolvedReason, VerificationObject, VerificationReason,
    VerificationStatus, classify_observation_age,
};
use eqm_protocol::ReleaseRecordDto;
use serde_json::Value;
use std::collections::BTreeSet;

/// Independently authorized present-day context for one exact release candidate.
pub struct CurrentReleaseCriteria<'a> {
    /// Time captured independently for this current check.
    pub evaluated_at: UtcInstant,
    /// Measured current release evaluator and operator authority.
    pub authority: &'a ProtectedEvaluatorReceipt,
    /// Exact participant, build, artifact and channel currently requested.
    pub release: &'a ReleaseRecord,
    /// Independent verification of the exact current release record.
    pub release_verification: Option<&'a VerificationReport>,
}

/// Current eligibility of an archived decision. Deployment requires separate authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CurrentAcceptanceStatus {
    /// Every checked present-day prerequisite is satisfied.
    Acceptable,
    /// At least one present-day prerequisite demonstrably fails.
    Unacceptable,
    /// The exact evidence or authority needed for a conclusion is unavailable.
    Unknown,
}

/// All current blockers found while checking an archived decision.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CurrentAcceptanceReason {
    /// The archived decision's time exceeds the approved reuse age.
    ExpiredDecision,
    /// The archived clock falls outside the admitted current clock context.
    ArchivedTimeUnavailable,
    /// The current evidence was evaluated at a different instant.
    CurrentTimeMismatch,
    /// Current evaluator authority could not be bound to the evaluated release.
    CurrentAuthorityMismatch,
    /// The present selected policy differs from the archived policy.
    PolicyChanged,
    /// The protected scope, participant selection or expected release context changed.
    ScopeChanged,
    /// The present trust configuration differs from the archived configuration.
    TrustChanged,
    /// The selected exact originals, subjects, or campaign plan changed.
    InputsChanged,
    /// The archived result does not establish conformance for this participant.
    HistoricalParticipantBlocked,
    /// The current release context differs from the requested candidate.
    DeploymentContextMismatch,
    /// Exact current release verification is absent or mismatched.
    DeploymentVerificationUnavailable,
    /// The cohort's complete present-day obligations are unavailable.
    CurrentCohortUnavailable,
    /// Policy scope still contains unknown applicability, participation or authority.
    UnresolvedScope(UnresolvedReason),
    /// One expected obligation could not be assessed.
    MissingFacet(ObligationKey),
    /// One evaluated obligation has a present blocker.
    Facet(ObligationKey, FacetStatus),
    /// An independent current verification check is missing or rejected.
    Verification(VerificationObject, VerificationReason),
}

impl CurrentAcceptanceReason {
    fn proves_rejection(&self) -> bool {
        use CurrentAcceptanceReason::*;
        matches!(
            self,
            ExpiredDecision
                | PolicyChanged
                | ScopeChanged
                | TrustChanged
                | InputsChanged
                | HistoricalParticipantBlocked
                | DeploymentContextMismatch
                | Facet(_, FacetStatus::Failed | FacetStatus::Stale)
                | Verification(
                    _,
                    VerificationReason::RejectedDimension(_) | VerificationReason::BelowMinimum
                )
        )
    }
}

/// Bounded outcome for one named historical decision and current evaluation.
#[derive(Debug)]
pub struct CurrentDecisionAcceptance {
    decision: Sha256Digest,
    current_evaluation: Sha256Digest,
    status: CurrentAcceptanceStatus,
    reasons: BTreeSet<CurrentAcceptanceReason>,
}

impl CurrentDecisionAcceptance {
    /// Returns the historical decision under consideration.
    #[must_use]
    pub const fn decision(&self) -> Sha256Digest {
        self.decision
    }

    /// Returns the independent present-day decision used for the checks.
    #[must_use]
    pub const fn current_evaluation(&self) -> Sha256Digest {
        self.current_evaluation
    }

    /// Returns the present eligibility finding.
    #[must_use]
    pub const fn status(&self) -> CurrentAcceptanceStatus {
        self.status
    }

    /// Returns every current blocker, including unavailable prerequisites.
    #[must_use]
    pub const fn reasons(&self) -> &BTreeSet<CurrentAcceptanceReason> {
        &self.reasons
    }
}

fn compare_recorded_inputs(
    historical: &Value,
    current: &Value,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) {
    use CurrentAcceptanceReason::*;
    if historical["scope"]["policy"] != current["scope"]["policy"]
        || historical.get("future_skew_ms") != current.get("future_skew_ms")
    {
        reasons.insert(PolicyChanged);
    }
    if historical["scope"] != current["scope"] {
        reasons.insert(ScopeChanged);
    }
    if historical["trust_configuration"] != current["trust_configuration"] {
        reasons.insert(TrustChanged);
    }
    if [
        "subjects",
        "evidence",
        "supporting",
        "campaigns",
        "comparisons",
    ]
    .iter()
    .any(|key| historical["inputs"][*key] != current["inputs"][*key])
    {
        reasons.insert(InputsChanged);
    }
}

/// Checks an archived decision against independently evaluated present inputs.
///
/// A historical replay cannot substitute for the current evaluation. The
/// check consumes current conformance and independently checked release facts
/// without changing either decision or executing a deployment.
pub fn evaluate_current_decision_acceptance(
    archive: &ArchivedDecision,
    current: &DecisionSnapshot<'_>,
    criteria: &CurrentReleaseCriteria<'_>,
) -> Result<CurrentDecisionAcceptance, DecisionArchiveError> {
    use CurrentAcceptanceReason::*;
    let historical = archive.input_record()?;
    let original: Value = serde_json::from_slice(archive.decision().bytes())
        .map_err(|_| DecisionArchiveError::Inconsistent)?;
    let record: Value =
        serde_json::from_slice(current.bytes()).map_err(|_| DecisionArchiveError::Inconsistent)?;
    let mut reasons = BTreeSet::new();
    compare_recorded_inputs(&historical, &record, &mut reasons);
    let now = criteria.evaluated_at;
    let reevaluated = current.result().conformance();
    let context = reevaluated.evaluation_context();
    let authority = criteria.authority;
    if archive.trust_configuration()? != authority.trust_configuration().as_digest() {
        reasons.insert(TrustChanged);
    }
    let resolution = reevaluated.resolution();
    if context.map(|(time, _)| time) != Some(now) {
        reasons.insert(CurrentTimeMismatch);
    }
    if record["authority"]["evaluator_receipt"].as_str()
        != Some(authority.digest().to_string().as_str())
        || context.map(|(_, trust)| trust) != Some(authority.trust_configuration())
        || resolution.universe().mode() != EvaluationMode::Release
    {
        reasons.insert(CurrentAuthorityMismatch);
    }
    let release = criteria.release;
    let target = release.target();
    if !original["outcome"]["targets"]
        .as_array()
        .ok_or(DecisionArchiveError::Inconsistent)?
        .iter()
        .any(|assessment| {
            assessment["target"].as_str() == Some(target.as_str())
                && assessment["status"].as_str() == Some("conformant")
        })
    {
        reasons.insert(HistoricalParticipantBlocked);
    }
    let release_context = Some(release.record_digest());
    if resolution.universe().release_context() != release_context
        || authority.request().release_context() != release_context
        || release.released_at() > now
    {
        reasons.insert(DeploymentContextMismatch);
    }
    if let Some(target) = reevaluated.target(target) {
        let maximum_age = target
            .required()
            .iter()
            .filter_map(|coordinate| {
                resolution
                    .universe()
                    .obligations()
                    .get(coordinate)
                    .map(|obligation| obligation.strength.maximum_age)
            })
            .min();
        if let Some(maximum_age) = maximum_age {
            let limits = FreshnessLimits {
                maximum_age,
                future_skew: DurationMillis::ZERO,
            };
            match classify_observation_age(archive.evaluated_at()?, now, limits) {
                ObservationAge::WithinLimits => {}
                ObservationAge::TooOld => {
                    reasons.insert(ExpiredDecision);
                }
                ObservationAge::TooFarInFuture | ObservationAge::UnsupportedInstant => {
                    reasons.insert(ArchivedTimeUnavailable);
                }
            }
        } else {
            reasons.insert(CurrentCohortUnavailable);
        }
        check_release_verification(criteria, resolution, target.required(), &mut reasons);
        reasons.extend(target.unresolved().iter().filter_map(|coordinate| {
            matches!(
                coordinate.reason,
                UnresolvedReason::MissingScopeAuthority
                    | UnresolvedReason::UnknownApplicability
                    | UnresolvedReason::UnknownParticipation
            )
            .then_some(UnresolvedScope(coordinate.reason))
        }));
        for coordinate in target.required() {
            let Some(decision) = resolution.decisions().get(coordinate) else {
                reasons.insert(MissingFacet(coordinate.clone()));
                continue;
            };
            if !matches!(
                decision.status(),
                FacetStatus::Satisfied | FacetStatus::NotApplicable
            ) {
                reasons.insert(Facet(coordinate.clone(), decision.status()));
            }
            for assessment in decision.verification() {
                reasons.extend(
                    assessment
                        .reasons()
                        .iter()
                        .map(|reason| Verification(assessment.binding().object.clone(), *reason)),
                );
            }
        }
    } else {
        reasons.insert(CurrentCohortUnavailable);
        reasons.insert(DeploymentVerificationUnavailable);
    }
    let status = if reasons.is_empty() {
        CurrentAcceptanceStatus::Acceptable
    } else if reasons
        .iter()
        .any(CurrentAcceptanceReason::proves_rejection)
    {
        CurrentAcceptanceStatus::Unacceptable
    } else {
        CurrentAcceptanceStatus::Unknown
    };
    Ok(CurrentDecisionAcceptance {
        decision: archive.reference().decision(),
        current_evaluation: current.digest(),
        status,
        reasons,
    })
}

fn check_release_verification(
    criteria: &CurrentReleaseCriteria<'_>,
    resolution: &CompletePolicyResolution,
    required: &BTreeSet<ObligationKey>,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) {
    use CurrentAcceptanceReason::{DeploymentVerificationUnavailable, Verification};
    let release = criteria.release;
    let Some(report) = criteria.release_verification else {
        reasons.insert(DeploymentVerificationUnavailable);
        return;
    };
    let assessment = report.assessment();
    let binding = assessment.binding();
    let expected = ReleaseSubject::from(release);
    if report.evaluator_receipt() != criteria.authority.digest()
        || binding.evaluated_at != criteria.evaluated_at
        || binding.trust_configuration != criteria.authority.trust_configuration()
        || binding.object != VerificationObject::Release(release.record_digest())
        || binding.subject.source_commit() != &expected.source_commit
        || binding.subject.build_id().map(|value| value.as_str())
            != Some(expected.build_number.as_str())
        || binding.subject.artifact_digest() != Some(expected.artifact_digest)
        || !required
            .iter()
            .filter_map(|key| resolution.decisions().get(key))
            .flat_map(|decision| decision.verification())
            .any(|current| current == assessment)
    {
        reasons.insert(DeploymentVerificationUnavailable);
        return;
    }
    reasons.extend(
        assessment
            .reasons()
            .iter()
            .map(|reason| Verification(binding.object.clone(), *reason)),
    );
    let projected = serde_json::to_vec(&ReleaseRecordDto::from(release))
        .is_ok_and(|bytes| report.matches_reference_projection(Sha256Digest::hash_content(&bytes)));
    if assessment.status() != VerificationStatus::MeetsMinimum || !projected {
        reasons.insert(DeploymentVerificationUnavailable);
    }
}
