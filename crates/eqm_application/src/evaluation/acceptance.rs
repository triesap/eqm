//! Pure current eligibility for an exact historical decision.

use super::{
    DecisionSnapshot,
    snapshot::{evaluator_projection, release_candidate_digest},
};
use crate::authority::{ProtectedEvaluatorReceipt, ProtectedWaiverApproval};
use crate::preparation_cache::PreparationCache;
use crate::release::{ReleaseEvaluation, ReleasePhaseDecision};
use crate::storage::sqlite::{ArchivedDecision, DecisionArchiveError};
use crate::{AuthorityRequest, VerificationReport, VerificationRequest};
use eqm_domain::{
    DurationMillis, EvidenceScopeSubject, ObligationDigest, RawObjectDigest, ReleaseDeviation,
    ReleaseRecord, Sha256Digest, TrustLevel, UtcInstant,
};
use eqm_engine::{
    AuthorityOrigin, CompletePolicyResolution, EvaluationMode, FacetStatus, FreshnessLimits,
    ObligationKey, ObservationAge, ParticipantAssessment, ReleaseCheck, ReleaseSubject,
    TargetConformance, UnresolvedReason, VerificationBinding, VerificationObject,
    VerificationReason, VerificationStatus, classify_observation_age,
};
use eqm_protocol::{
    CanonicalSet, CheckedReleaseEvaluationContextV2, CheckedReleaseEvaluationPhaseV2,
    CheckedSubjectManifestV2, ProfileValueDto, ReleaseRecordDto, RuntimeFactsV2Dto,
    canonical_member_bytes,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// Independently authorized present-day context for one exact release candidate.
pub struct CurrentReleaseCriteria<'a> {
    /// Time captured independently for this current check.
    pub evaluated_at: UtcInstant,
    /// Measured current release evaluator and operator authority.
    pub authority: &'a ProtectedEvaluatorReceipt,
    /// Exact participant, build, artifact and channel currently requested.
    pub release: &'a ReleaseRecord,
    /// Independent verification of the exact current release record.
    pub release_verification: Option<CurrentReleaseVerification<'a>>,
    /// Exact retained current runtime original and verification.
    pub runtime: Option<CurrentReleaseVerification<'a>>,
}

/// The checked request identifies the retained original without a
/// caller-supplied digest or decoded observation.
#[derive(Clone, Copy)]
pub struct CurrentReleaseVerification<'a> {
    /// Current protected request over the exact retained bytes.
    pub request: &'a VerificationRequest<'a>,
    /// Checked report selected for the current decision.
    pub verification: &'a VerificationReport,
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
    /// The current release context differs from the request or deployed exposure contradicts it.
    DeploymentContextMismatch,
    /// Exact current release verification or required deployed observation is unavailable.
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
#[derive(Clone, Debug)]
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
    let Some(expectation) = criteria.authority.release_expectation() else {
        reasons.insert(CurrentAuthorityMismatch);
        return Ok(acceptance_result(archive, current.digest(), reasons));
    };
    let manifest = checked_recorded_manifest(&record)?;
    if expectation.record != *criteria.release || manifest.digest() != expectation.subject_manifest
    {
        reasons.insert(DeploymentContextMismatch);
    }
    compare_recorded_inputs(&historical, &record, &mut reasons);
    let now = criteria.evaluated_at;
    let reevaluated = current.result().conformance();
    let context = reevaluated.evaluation_context();
    let authority = criteria.authority;
    if archive.trust_configuration()? != authority.trust_configuration().as_digest() {
        reasons.insert(TrustChanged);
    }
    let resolution = reevaluated.resolution();
    let historical_scope = legacy_obligation_scope(&historical)?;
    let current_scope = legacy_obligation_scope(&record)?;
    let current_bindings = resolution
        .decisions()
        .values()
        .flat_map(|decision| decision.verification())
        .map(|assessment| assessment.binding())
        .chain(
            current
                .result()
                .unavailable_verification()
                .values()
                .flatten(),
        );
    if stable_obligation_inputs(&historical, "required_verification", &historical_scope)?
        != stable_obligation_inputs(&record, "required_verification", &current_scope)?
        || !compare_mandatory_binding_digests(
            &original,
            archive.evaluated_at()?,
            current_bindings,
            |obligation| historical_scope.get(&obligation.as_digest()).copied(),
            true,
        )?
    {
        reasons.insert(InputsChanged);
    }
    if context.map(|(time, _)| time) != Some(now) {
        reasons.insert(CurrentTimeMismatch);
    }
    if record["authority"]["evaluator_receipt"].as_str()
        != Some(authority.digest().to_string().as_str())
        || context.map(|(_, trust)| trust) != Some(authority.trust_configuration())
        || resolution.universe().mode() != EvaluationMode::Release
        || resolution.universe().authority_origin() != AuthorityOrigin::ProtectedBaseline
        || authority.request().mode != EvaluationMode::Release
        || authority.request().release_phase_record().is_some()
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
        if let Some(maximum_age) = participant_maximum_age(resolution, target.required()) {
            reasons.extend(archive_age_reason(
                archive.evaluated_at()?,
                now,
                maximum_age,
            ));
        } else {
            reasons.insert(CurrentCohortUnavailable);
        }
        check_release_verification(
            criteria,
            &record,
            resolution,
            target.required(),
            &mut reasons,
        );
        if criteria.runtime.as_ref().is_none_or(|runtime| {
            !runtime_verification_matches(
                criteria,
                &record,
                &manifest,
                resolution,
                target.required(),
                runtime,
            )
        }) {
            reasons.insert(DeploymentVerificationUnavailable);
        }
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
                if assessment.status() != VerificationStatus::MeetsMinimum
                    && assessment.reasons().is_empty()
                {
                    reasons.insert(Verification(
                        assessment.binding().object.clone(),
                        VerificationReason::MissingFacts,
                    ));
                }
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
    Ok(acceptance_result(archive, current.digest(), reasons))
}

fn acceptance_result(
    archive: &ArchivedDecision,
    current_evaluation: Sha256Digest,
    reasons: BTreeSet<CurrentAcceptanceReason>,
) -> CurrentDecisionAcceptance {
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
    CurrentDecisionAcceptance {
        decision: archive.reference().decision(),
        current_evaluation,
        status,
        reasons,
    }
}

/// Checks an archived lifecycle decision against a fresh protected evaluation
/// of the same phase. The archive supplies historical facts only.
pub fn evaluate_current_release_phase_acceptance(
    archive: &ArchivedDecision,
    current: &ReleaseEvaluation,
    evaluated_at: UtcInstant,
    authority: &ProtectedEvaluatorReceipt,
) -> Result<CurrentDecisionAcceptance, DecisionArchiveError> {
    evaluate_release_phase_acceptance(archive, current, evaluated_at, authority, None)
        .map(|(acceptance, _)| acceptance)
}

pub(crate) struct ReleaseAuthorizationDeviations<'a> {
    pub historical: &'a BTreeMap<ObligationDigest, ProtectedWaiverApproval>,
    pub allowed: &'a [ReleaseDeviation],
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct PhaseDecisionKey {
    archived_decision: Sha256Digest,
    archived_original: Sha256Digest,
    archived_inputs: Sha256Digest,
    current: Sha256Digest,
    authority: Sha256Digest,
    authority_request: AuthorityRequest,
    exposure: Option<(ReleaseCheck, bool)>,
}

struct ReusablePhaseDecision {
    key: PhaseDecisionKey,
    evaluated_at: UtcInstant,
    archived_at: UtcInstant,
    maximum_age: DurationMillis,
    acceptance: CurrentDecisionAcceptance,
}

impl ReusablePhaseDecision {
    fn matches(&self, key: PhaseDecisionKey, evaluated_at: UtcInstant) -> bool {
        self.key == key
            // A composed decision binds the evaluation instant, including the
            // freshness and material windows of its current evidence.
            && self.evaluated_at == evaluated_at
            && archive_age_reason(self.archived_at, evaluated_at, self.maximum_age).is_none()
    }
}

static PHASE_DECISIONS: Mutex<PreparationCache<ReusablePhaseDecision>> =
    Mutex::new(PreparationCache::new());

fn cached_phase_acceptance(
    key: PhaseDecisionKey,
    evaluated_at: UtcInstant,
) -> Option<CurrentDecisionAcceptance> {
    PHASE_DECISIONS
        .lock()
        .ok()?
        .get(|entry| entry.matches(key, evaluated_at))
        .map(|entry| entry.acceptance.clone())
}

pub(crate) fn evaluate_release_phase_acceptance(
    archive: &ArchivedDecision,
    current: &ReleaseEvaluation,
    evaluated_at: UtcInstant,
    authority: &ProtectedEvaluatorReceipt,
    authorization: Option<ReleaseAuthorizationDeviations<'_>>,
) -> Result<(CurrentDecisionAcceptance, bool), DecisionArchiveError> {
    use CurrentAcceptanceReason::*;
    use DecisionArchiveError::Inconsistent;

    let (decision, exposure) = match current {
        ReleaseEvaluation::CandidateReadiness(result) => (result.decision(), None),
        ReleaseEvaluation::DeployedConformance(result) => {
            (result.decision(), Some(result.exposure()))
        }
    };
    let reevaluated = decision.conformance();
    let resolution = reevaluated.resolution();
    // A decision digest binds the current outcome and frozen inputs, including
    // campaigns and checked verification material. Waiver and authorization
    // paths always re-evaluate their distinct approval provenance.
    let reuse_key = (authorization.is_none()
        && decision.applied_waivers().is_empty()
        && resolution.decisions().values().all(|facet| {
            facet.waiver().is_none_or(|waiver| {
                waiver.contributing.is_none()
                    && waiver.ambiguous.is_empty()
                    && waiver.rejected.is_empty()
            })
        }))
    .then(|| {
        let reference = archive.reference();
        PhaseDecisionKey {
            archived_decision: reference.decision(),
            archived_original: reference.decision_original(),
            archived_inputs: reference.input_original(),
            current: decision.digest(),
            authority: authority.digest(),
            authority_request: authority.request(),
            exposure: exposure.map(|value| (value.status(), value.runtime_matches_context())),
        }
    });
    if let Some(key) = reuse_key
        && let Some(acceptance) = cached_phase_acceptance(key, evaluated_at)
    {
        return Ok((acceptance, true));
    }
    let historical = archive.input_record()?;
    let archived_at = archive.evaluated_at()?;
    let original: Value =
        serde_json::from_slice(archive.decision().bytes()).map_err(|_| Inconsistent)?;
    let record: Value = serde_json::from_slice(decision.bytes()).map_err(|_| Inconsistent)?;
    let prior_phase = checked_recorded_phase(&historical)?;
    let phase = checked_recorded_phase(&record)?;
    let release_record = match phase.phase() {
        CheckedReleaseEvaluationPhaseV2::CandidateReadiness if exposure.is_none() => None,
        CheckedReleaseEvaluationPhaseV2::DeployedConformance {
            deployment_record_digest,
            ..
        } if exposure.is_some() => Some(deployment_record_digest),
        _ => return Err(Inconsistent),
    };
    let mut reasons = BTreeSet::new();
    if !same_phase_dependencies(&prior_phase, &phase) {
        reasons.insert(DeploymentContextMismatch);
    }
    let (historical_scope, current_scope) =
        compare_phase_inputs(&historical, &record, &mut reasons)?;

    let context = reevaluated.evaluation_context();
    if !matches_historical_mandatory_bindings(
        &original,
        &historical_scope,
        &current_scope,
        archived_at,
        resolution
            .decisions()
            .values()
            .flat_map(|decision| decision.verification())
            .map(|assessment| assessment.binding()),
    )? {
        reasons.insert(InputsChanged);
    }
    let request = authority.request();
    let context_digest = Some(phase.digest().as_digest());
    if record["evaluated_at"].as_str() != Some(evaluated_at.to_string().as_str())
        || context.map(|(time, _)| time) != Some(evaluated_at)
    {
        reasons.insert(CurrentTimeMismatch);
    }
    if record["authority"]["evaluator_receipt"].as_str()
        != Some(authority.digest().to_string().as_str())
        || record["authority"]["digest"].as_str()
            != Some(authority.authority().to_string().as_str())
        || record["evaluator"] != evaluator_projection(authority.identity())
        || context.map(|(_, trust)| trust) != Some(authority.trust_configuration())
        || request.mode != EvaluationMode::Release
        || request.release_context() != context_digest
        || request.release_phase_record() != Some(release_record)
        || resolution.universe().mode() != EvaluationMode::Release
        || resolution.universe().authority_origin() != AuthorityOrigin::ProtectedBaseline
        || resolution.universe().release_context() != context_digest
    {
        reasons.insert(CurrentAuthorityMismatch);
    }
    if archive.trust_configuration()? != authority.trust_configuration().as_digest() {
        reasons.insert(TrustChanged);
    }
    let mut cache_maximum_age = None;
    let deviations_match = if let Some(deviations) = authorization {
        let exact = matches_release_deviations(
            &deviations,
            decision.applied_waivers(),
            &historical_scope,
            &current_scope,
        );
        check_authorization_cohort(
            &original,
            &record,
            decision,
            &historical_scope,
            (archived_at, evaluated_at),
            exact.then_some(deviations.historical),
            &mut reasons,
        )?;
        exact
    } else {
        if !original["outcome"]["targets"]
            .as_array()
            .ok_or(Inconsistent)?
            .iter()
            .any(|assessment| {
                assessment["target"].as_str() == Some(prior_phase.target().as_str())
                    && assessment["status"].as_str() == Some("conformant")
            })
        {
            reasons.insert(HistoricalParticipantBlocked);
        }
        if let Some(participant) = reevaluated.target(phase.target()) {
            if let Some(maximum_age) = participant_maximum_age(resolution, participant.required()) {
                reasons.extend(archive_age_reason(archived_at, evaluated_at, maximum_age));
                cache_maximum_age = Some(maximum_age);
            } else {
                reasons.insert(CurrentCohortUnavailable);
            }
            check_phase_facets(participant, resolution, &record, &mut reasons)?;
        } else {
            reasons.insert(CurrentCohortUnavailable);
        }
        true
    };
    if let Some(exposure) = exposure {
        match (exposure.status(), exposure.runtime_matches_context()) {
            (ReleaseCheck::Match, true) => {}
            (ReleaseCheck::Mismatch, true) => {
                reasons.insert(DeploymentContextMismatch);
            }
            _ => {
                reasons.insert(DeploymentVerificationUnavailable);
            }
        }
    }
    let acceptance = acceptance_result(archive, decision.digest(), reasons);
    if let (Some(key), Some(maximum_age)) = (reuse_key, cache_maximum_age)
        && acceptance.status() == CurrentAcceptanceStatus::Acceptable
        && let Ok(mut cache) = PHASE_DECISIONS.lock()
        && cache
            .get(|entry| entry.matches(key, evaluated_at))
            .is_none()
    {
        cache.insert(
            std::mem::size_of::<ReusablePhaseDecision>() + 64,
            Arc::new(ReusablePhaseDecision {
                key,
                evaluated_at,
                archived_at,
                maximum_age,
                acceptance: acceptance.clone(),
            }),
        );
    }
    Ok((acceptance, deviations_match))
}

fn matches_release_deviations(
    deviations: &ReleaseAuthorizationDeviations<'_>,
    current: &BTreeMap<ObligationDigest, ProtectedWaiverApproval>,
    historical_scope: &StablePhaseScope,
    current_scope: &StablePhaseScope,
) -> bool {
    deviations.allowed.len() == deviations.historical.len()
        && deviations.allowed.len() == current.len()
        && deviations.allowed.iter().all(|allowed| {
            let Some(stable) = historical_scope.obligations.get(&allowed.obligation) else {
                return false;
            };
            let approvals = historical_scope
                .original_by_stable
                .get(stable)
                .and_then(|obligation| deviations.historical.get(obligation))
                .zip(
                    current_scope
                        .original_by_stable
                        .get(stable)
                        .and_then(|obligation| current.get(obligation)),
                );
            approvals.is_some_and(|(historical, current)| {
                historical.waiver().id() == &allowed.waiver
                    && historical.digest() == allowed.approval
                    && historical.same_approval_provenance(current)
            })
        })
}

fn check_authorization_cohort(
    original: &Value,
    record: &Value,
    decision: &ReleasePhaseDecision,
    historical_scope: &StablePhaseScope,
    (archived_at, evaluated_at): (UtcInstant, UtcInstant),
    historical_waivers: Option<&BTreeMap<ObligationDigest, ProtectedWaiverApproval>>,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) -> Result<(), DecisionArchiveError> {
    use CurrentAcceptanceReason::*;
    use DecisionArchiveError::Inconsistent;

    let conformance = decision.conformance();
    let resolution = conformance.resolution();
    let universe = resolution.universe();
    let targets = universe.policy().required_targets();
    let mut archived_targets = BTreeSet::new();
    for target in original["outcome"]["targets"]
        .as_array()
        .ok_or(Inconsistent)?
    {
        let id = target["target"].as_str().ok_or(Inconsistent)?;
        if !archived_targets.insert(id)
            || !matches!(
                target["status"].as_str(),
                Some("conformant" | "conditionally_conformant")
            )
        {
            reasons.insert(HistoricalParticipantBlocked);
        }
    }
    if !archived_targets
        .into_iter()
        .eq(targets.iter().map(|target| target.as_str()))
    {
        reasons.insert(HistoricalParticipantBlocked);
    }
    if targets.is_empty()
        || !conformance.targets().keys().eq(targets.iter())
        || conformance.targets().values().any(|participant| {
            !matches!(
                participant.status(),
                TargetConformance::Conformant | TargetConformance::ConditionallyConformant
            )
        })
    {
        reasons.insert(CurrentCohortUnavailable);
    }
    if let Some(maximum_age) = participant_maximum_age(resolution, universe.coordinates()) {
        reasons.extend(archive_age_reason(archived_at, evaluated_at, maximum_age));
    } else {
        reasons.insert(CurrentCohortUnavailable);
    }
    reasons.extend(universe.unresolved().iter().filter_map(|coordinate| {
        matches!(
            coordinate.reason,
            UnresolvedReason::MissingScopeAuthority
                | UnresolvedReason::UnknownApplicability
                | UnresolvedReason::UnknownParticipation
        )
        .then_some(UnresolvedScope(coordinate.reason))
    }));
    let historical_selected = selected_phase_receipts(original)?;
    let mut seen_facets = BTreeSet::new();
    for facet in original["outcome"]["facets"]
        .as_array()
        .ok_or(Inconsistent)?
    {
        let raw = facet["obligation"]
            .as_str()
            .and_then(|digest| digest.parse::<Sha256Digest>().ok())
            .ok_or(Inconsistent)?;
        let exact = historical_scope
            .obligations
            .get(&raw)
            .and_then(|stable| historical_scope.original_by_stable.get(stable))
            .ok_or(Inconsistent)?;
        let status = match facet["status"].as_str() {
            Some("satisfied" | "not_applicable") => true,
            Some("waived") => historical_waivers
                .and_then(|waivers| waivers.get(exact))
                .is_some_and(|approval| {
                    facet["waiver"]["applied"].as_str() == Some(approval.waiver().id().as_str())
                }),
            _ => false,
        };
        if !seen_facets.insert(raw)
            || !status
            || !facet["verification"].as_array().is_some_and(|assessments| {
                assessments.iter().all(|assessment| {
                    assessment["status"] == "meets_minimum"
                        && assessment["reasons"].as_array().is_some_and(Vec::is_empty)
                        && assessment["input"]["binding"]
                            .as_str()
                            .is_some_and(|binding| historical_selected.contains(binding))
                })
            })
        {
            reasons.insert(HistoricalParticipantBlocked);
        }
    }
    if !seen_facets.iter().eq(historical_scope.obligations.keys()) {
        reasons.insert(HistoricalParticipantBlocked);
    }
    let current_waived = historical_waivers
        .into_iter()
        .flat_map(|_| decision.applied_waivers().values())
        .map(ProtectedWaiverApproval::coordinate)
        .collect();
    check_phase_coordinates(
        universe.coordinates(),
        resolution,
        record,
        &current_waived,
        reasons,
    )
}

fn checked_recorded_phase(
    record: &Value,
) -> Result<CheckedReleaseEvaluationContextV2, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let inputs = &record["inputs"];
    let phase_bytes = canonical_member_bytes(&inputs["release_phase"]).map_err(|_| Inconsistent)?;
    let phase =
        CheckedReleaseEvaluationContextV2::from_bytes(&phase_bytes).map_err(|_| Inconsistent)?;
    let manifest = checked_recorded_manifest(record)?;
    if record["evaluated_at"].as_str() != Some(phase.evaluated_at().to_string().as_str())
        || record["scope"]["release_context"].as_str() != Some(phase.digest().to_string().as_str())
        || record["scope"]["mode"] != "release"
        || record["scope"]["authority_origin"] != "protected_baseline"
        || manifest.digest().as_digest() != phase.candidate_manifest_digest()
        || inputs["release_candidate_subject"]
            .as_str()
            .and_then(|value| value.parse::<Sha256Digest>().ok())
            .is_none()
    {
        return Err(Inconsistent);
    }
    if let CheckedReleaseEvaluationPhaseV2::DeployedConformance {
        deployment_receipt_digest,
        runtime_facts_digest,
        ..
    } = phase.phase()
    {
        let supporting = inputs["supporting"].as_array().ok_or(Inconsistent)?;
        if [deployment_receipt_digest, runtime_facts_digest]
            .iter()
            .any(|digest| !supporting.iter().any(|raw| raw == &digest.to_string()))
        {
            return Err(Inconsistent);
        }
    }
    Ok(phase)
}

fn checked_recorded_manifest(
    record: &Value,
) -> Result<CheckedSubjectManifestV2, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let bytes = canonical_member_bytes(&record["inputs"]["subjects"]["assignments"])
        .map_err(|_| Inconsistent)?;
    CheckedSubjectManifestV2::from_bytes(&bytes).map_err(|_| Inconsistent)
}

fn same_phase_dependencies(
    historical: &CheckedReleaseEvaluationContextV2,
    current: &CheckedReleaseEvaluationContextV2,
) -> bool {
    historical.target() == current.target()
        && historical.candidate_manifest_digest() == current.candidate_manifest_digest()
        && historical.phase() == current.phase()
}

fn canonical_set(members: Vec<Value>) -> Result<Value, DecisionArchiveError> {
    let set =
        CanonicalSet::from_members(members).map_err(|_| DecisionArchiveError::Inconsistent)?;
    serde_json::to_value(set).map_err(|_| DecisionArchiveError::Inconsistent)
}

struct StablePhaseScope {
    projection: Value,
    obligations: BTreeMap<Sha256Digest, ObligationDigest>,
    original_by_stable: BTreeMap<ObligationDigest, ObligationDigest>,
}

fn recorded_obligation(record: &Value) -> Result<ObligationDigest, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let reference = record["reference"]
        .as_str()
        .and_then(|value| value.strip_prefix("eqm:v2:obligation:"))
        .and_then(|digest| digest.parse::<Sha256Digest>().ok())
        .ok_or(Inconsistent)?;
    let bytes = canonical_member_bytes(&record["coordinate"]).map_err(|_| Inconsistent)?;
    let exact = ObligationDigest::hash_content(&bytes);
    if exact.as_digest() != reference {
        return Err(Inconsistent);
    }
    Ok(exact)
}

fn legacy_obligation_scope(
    record: &Value,
) -> Result<BTreeMap<Sha256Digest, ObligationDigest>, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let mut obligations = BTreeMap::new();
    for row in record["scope"]["records"].as_array().ok_or(Inconsistent)? {
        if row["kind"] == "required" {
            let exact = recorded_obligation(row)?;
            if obligations.insert(exact.as_digest(), exact).is_some() {
                return Err(Inconsistent);
            }
        }
    }
    Ok(obligations)
}

fn stable_phase_scope(record: &Value) -> Result<StablePhaseScope, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let mut projection = record["scope"].clone();
    let phase_digest = projection
        .as_object_mut()
        .ok_or(Inconsistent)?
        .remove("release_context")
        .ok_or(Inconsistent)?;
    let records = projection["records"].as_array_mut().ok_or(Inconsistent)?;
    let mut obligations = BTreeMap::new();
    let mut original_by_stable = BTreeMap::new();
    for record in records.iter_mut() {
        let (coordinate, reference) = match record["kind"].as_str() {
            Some("required") => {
                let exact = recorded_obligation(record)?;
                (&mut record["coordinate"], Some(exact))
            }
            Some("unresolved") => (&mut *record, None),
            _ => return Err(Inconsistent),
        };
        if coordinate
            .as_object_mut()
            .ok_or(Inconsistent)?
            .remove("release_context")
            .as_ref()
            != Some(&phase_digest)
        {
            return Err(Inconsistent);
        }
        if let Some(reference) = reference {
            let bytes = canonical_member_bytes(coordinate).map_err(|_| Inconsistent)?;
            let stable = ObligationDigest::hash_content(&bytes);
            if obligations.insert(reference.as_digest(), stable).is_some()
                || original_by_stable.insert(stable, reference).is_some()
            {
                return Err(Inconsistent);
            }
            record
                .as_object_mut()
                .ok_or(Inconsistent)?
                .remove("reference");
        }
    }
    projection["records"] = canonical_set(std::mem::take(records))?;
    Ok(StablePhaseScope {
        projection,
        obligations,
        original_by_stable,
    })
}

fn stable_obligation_inputs(
    record: &Value,
    name: &str,
    obligations: &BTreeMap<Sha256Digest, ObligationDigest>,
) -> Result<Value, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let mut rows = record["inputs"][name]
        .as_array()
        .ok_or(Inconsistent)?
        .clone();
    let mut seen = BTreeSet::new();
    for row in &mut rows {
        let reference = row["obligation"]
            .as_str()
            .and_then(|value| value.parse::<Sha256Digest>().ok())
            .ok_or(Inconsistent)?;
        if !seen.insert(reference) {
            return Err(Inconsistent);
        }
        let stable = obligations.get(&reference).ok_or(Inconsistent)?;
        row["obligation"] = Value::String(stable.to_string());
        if name == "required_verification" {
            let bindings = row["bindings"].as_array_mut().ok_or(Inconsistent)?;
            for binding in bindings.iter_mut() {
                if binding["obligation"].as_str() != Some(reference.to_string().as_str()) {
                    return Err(Inconsistent);
                }
                let object = binding.as_object_mut().ok_or(Inconsistent)?;
                object.remove("obligation").ok_or(Inconsistent)?;
                // Receipt identities include the phase-scoped obligation and
                // time. The exact selected current receipts are checked below.
                object.remove("binding").ok_or(Inconsistent)?;
            }
            row["bindings"] = canonical_set(std::mem::take(bindings))?;
        }
    }
    canonical_set(rows)
}

fn compare_phase_inputs(
    historical: &Value,
    current: &Value,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) -> Result<(StablePhaseScope, StablePhaseScope), DecisionArchiveError> {
    use CurrentAcceptanceReason::*;
    if historical["scope"]["policy"] != current["scope"]["policy"]
        || historical.get("future_skew_ms") != current.get("future_skew_ms")
    {
        reasons.insert(PolicyChanged);
    }
    let historic_scope = stable_phase_scope(historical)?;
    let current_scope = stable_phase_scope(current)?;
    if historic_scope.projection != current_scope.projection
        || historical["authority"]["digest"] != current["authority"]["digest"]
        || historical["evaluator"] != current["evaluator"]
    {
        reasons.insert(ScopeChanged);
    }
    for name in [
        "subjects",
        "evidence",
        "supporting",
        "release_candidate_subject",
    ] {
        if historical["inputs"][name] != current["inputs"][name] {
            reasons.insert(InputsChanged);
        }
    }
    for name in ["campaigns", "comparisons", "required_verification"] {
        if stable_obligation_inputs(historical, name, &historic_scope.obligations)?
            != stable_obligation_inputs(current, name, &current_scope.obligations)?
        {
            reasons.insert(InputsChanged);
        }
    }
    Ok((historic_scope, current_scope))
}

fn matches_historical_mandatory_bindings<'a>(
    original: &Value,
    historical_scope: &StablePhaseScope,
    current_scope: &StablePhaseScope,
    archived_at: UtcInstant,
    current: impl Iterator<Item = &'a VerificationBinding>,
) -> Result<bool, DecisionArchiveError> {
    compare_mandatory_binding_digests(
        original,
        archived_at,
        current,
        |obligation| {
            current_scope
                .obligations
                .get(&obligation.as_digest())
                .and_then(|stable| historical_scope.original_by_stable.get(stable))
                .copied()
        },
        false,
    )
}

fn compare_mandatory_binding_digests<'a>(
    original: &Value,
    archived_at: UtcInstant,
    current: impl Iterator<Item = &'a VerificationBinding>,
    historical_obligation: impl Fn(ObligationDigest) -> Option<ObligationDigest>,
    include_unavailable: bool,
) -> Result<bool, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    let mut historical = BTreeSet::new();
    for facet in original["outcome"]["facets"]
        .as_array()
        .ok_or(Inconsistent)?
    {
        let unavailable = facet["status"] == "unavailable";
        let bindings = if unavailable {
            if !include_unavailable {
                continue;
            }
            &facet["unavailable_verification"]
        } else {
            &facet["verification"]
        };
        for entry in bindings.as_array().ok_or(Inconsistent)? {
            let binding = if unavailable {
                &entry["binding"]
            } else {
                &entry["input"]["binding"]
            }
            .as_str()
            .and_then(|value| value.parse::<Sha256Digest>().ok())
            .ok_or(Inconsistent)?;
            if !historical.insert(binding) {
                return Err(Inconsistent);
            }
        }
    }
    for binding in current {
        let Some(obligation) = historical_obligation(binding.obligation) else {
            return Ok(false);
        };
        // The existing digest covers grouped roles and assignments. Rebase
        // only the independently checked obligation identity and instant.
        let rebased = VerificationBinding {
            obligation,
            evaluated_at: archived_at,
            ..binding.clone()
        };
        let digest =
            crate::trust::verification_binding_digest(&rebased).map_err(|_| Inconsistent)?;
        if !historical.remove(&digest) {
            return Ok(false);
        }
    }
    Ok(historical.is_empty())
}

fn participant_maximum_age(
    resolution: &CompletePolicyResolution,
    required: &BTreeSet<ObligationKey>,
) -> Option<DurationMillis> {
    required
        .iter()
        .filter_map(|coordinate| {
            resolution
                .universe()
                .obligations()
                .get(coordinate)
                .map(|obligation| obligation.strength.maximum_age)
        })
        .min()
}

fn archive_age_reason(
    archived_at: UtcInstant,
    now: UtcInstant,
    maximum_age: DurationMillis,
) -> Option<CurrentAcceptanceReason> {
    let limits = FreshnessLimits {
        maximum_age,
        future_skew: DurationMillis::ZERO,
    };
    match classify_observation_age(archived_at, now, limits) {
        ObservationAge::WithinLimits => None,
        ObservationAge::TooOld => Some(CurrentAcceptanceReason::ExpiredDecision),
        ObservationAge::TooFarInFuture | ObservationAge::UnsupportedInstant => {
            Some(CurrentAcceptanceReason::ArchivedTimeUnavailable)
        }
    }
}

fn check_phase_facets(
    participant: &ParticipantAssessment,
    resolution: &CompletePolicyResolution,
    record: &Value,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) -> Result<(), DecisionArchiveError> {
    use CurrentAcceptanceReason::*;
    reasons.extend(participant.unresolved().iter().filter_map(|coordinate| {
        matches!(
            coordinate.reason,
            UnresolvedReason::MissingScopeAuthority
                | UnresolvedReason::UnknownApplicability
                | UnresolvedReason::UnknownParticipation
        )
        .then_some(UnresolvedScope(coordinate.reason))
    }));
    check_phase_coordinates(
        participant.required(),
        resolution,
        record,
        &BTreeSet::new(),
        reasons,
    )
}

fn selected_phase_receipts(record: &Value) -> Result<BTreeSet<&str>, DecisionArchiveError> {
    use DecisionArchiveError::Inconsistent;
    record["inputs"]["selected_receipts"]
        .as_array()
        .ok_or(Inconsistent)?
        .iter()
        .map(|receipt| receipt["binding"].as_str().ok_or(Inconsistent))
        .collect()
}

fn check_phase_coordinates(
    required: &BTreeSet<ObligationKey>,
    resolution: &CompletePolicyResolution,
    record: &Value,
    allowed_waived: &BTreeSet<&ObligationKey>,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) -> Result<(), DecisionArchiveError> {
    use CurrentAcceptanceReason::*;
    use DecisionArchiveError::Inconsistent;
    let selected = selected_phase_receipts(record)?;
    for coordinate in required {
        let Some(decision) = resolution.decisions().get(coordinate) else {
            reasons.insert(MissingFacet(coordinate.clone()));
            continue;
        };
        let allowed = match decision.status() {
            FacetStatus::Satisfied | FacetStatus::NotApplicable => true,
            FacetStatus::Waived => allowed_waived.contains(coordinate),
            _ => false,
        };
        if !allowed {
            reasons.insert(Facet(coordinate.clone(), decision.status()));
        }
        for assessment in decision.verification() {
            let binding = assessment.binding();
            let digest =
                crate::trust::verification_binding_digest(binding).map_err(|_| Inconsistent)?;
            if !selected.contains(digest.to_string().as_str())
                || (assessment.status() != VerificationStatus::MeetsMinimum
                    && assessment.reasons().is_empty())
            {
                reasons.insert(Verification(
                    binding.object.clone(),
                    VerificationReason::MissingFacts,
                ));
            }
            reasons.extend(
                assessment
                    .reasons()
                    .iter()
                    .map(|reason| Verification(binding.object.clone(), *reason)),
            );
        }
    }
    Ok(())
}

fn check_release_verification(
    criteria: &CurrentReleaseCriteria<'_>,
    record: &Value,
    resolution: &CompletePolicyResolution,
    required: &BTreeSet<ObligationKey>,
    reasons: &mut BTreeSet<CurrentAcceptanceReason>,
) {
    use CurrentAcceptanceReason::{DeploymentVerificationUnavailable, Verification};
    let release = criteria.release;
    let Some(proof) = criteria.release_verification else {
        reasons.insert(DeploymentVerificationUnavailable);
        return;
    };
    let report = proof.verification;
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
    let original_matches = ReleaseRecordDto::decode(proof.request.originals().payload)
        .is_ok_and(|(_, original)| original == *release);
    if assessment.status() != VerificationStatus::MeetsMinimum
        || report.effective_trust() != Some(TrustLevel::SignedCi)
        || release.claimed_trust() != TrustLevel::SignedCi
        || !projected
        || !original_matches
        || !matches_selected_original(record, &proof)
    {
        reasons.insert(DeploymentVerificationUnavailable);
    }
}

fn runtime_verification_matches(
    criteria: &CurrentReleaseCriteria<'_>,
    record: &Value,
    manifest: &CheckedSubjectManifestV2,
    resolution: &CompletePolicyResolution,
    required: &BTreeSet<ObligationKey>,
    runtime: &CurrentReleaseVerification<'_>,
) -> bool {
    let report = runtime.verification;
    let assessment = report.assessment();
    let binding = assessment.binding();
    let VerificationObject::Runtime(digest) = binding.object else {
        return false;
    };
    let original = runtime.request.originals().payload;
    let subject = &binding.subject;
    let release = criteria.release;
    let Ok(candidate_digest) = release_candidate_digest(subject) else {
        return false;
    };
    if assessment.status() != VerificationStatus::MeetsMinimum
        || report.effective_trust() != Some(TrustLevel::SignedCi)
        || report.evaluator_receipt() != criteria.authority.digest()
        || binding.evaluated_at != criteria.evaluated_at
        || binding.trust_configuration != criteria.authority.trust_configuration()
        || !matches!(subject.scope(), EvidenceScopeSubject::Target(target) if target == release.target())
        || subject.source_commit() != release.source_commit()
        || subject.build_id().map(|value| value.as_str()) != Some(release.build_number().as_str())
        || subject.artifact_digest() != Some(release.artifact_digest())
        || record["inputs"]["release_candidate_subject"].as_str()
            != Some(candidate_digest.to_string().as_str())
        || !criteria
            .release_verification
            .is_some_and(|release| release.verification.assessment().binding().subject == *subject)
        || !required
            .iter()
            .filter_map(|key| resolution.decisions().get(key))
            .flat_map(|decision| decision.verification())
            .any(|current| current == assessment)
    {
        return false;
    }
    let source_commit = subject.source_commit().as_str();
    let target_configuration = subject.target_configuration_digest().to_string();
    let artifact = release.artifact_digest().to_string();
    let verified_source = assessment.source_content().map(|digest| digest.to_string());
    if !manifest.record().entries.iter().any(|entry| {
        entry.repository == subject.repository().as_str()
            && entry.source_commit == source_commit
            && entry.target_configuration_digest.as_deref() == Some(target_configuration.as_str())
            && entry.build_id.as_deref() == Some(release.build_number().as_str())
            && entry.artifact_digest.as_deref() == Some(artifact.as_str())
            && entry.source_content_digest.is_some()
            && verified_source
                .as_ref()
                .is_none_or(|source| entry.source_content_digest.as_ref() == Some(source))
    }) {
        return false;
    }
    if !matches_selected_original(record, runtime) {
        return false;
    }
    let observation = if let Ok(v2) = RuntimeFactsV2Dto::from_json(original) {
        crate::trust::checked_runtime_v2(v2, subject, digest)
    } else {
        crate::trust::checked_runtime_v1(original, subject, digest)
    };
    let Ok(observation) = observation else {
        return false;
    };
    let (Ok(observed), Ok(expires)) = (
        observation.observed_at.parse::<UtcInstant>(),
        observation.expires_at.parse::<UtcInstant>(),
    ) else {
        return false;
    };
    let mut profiles = Vec::new();
    for profile in resolution.universe().profiles().values() {
        for (dimension, value) in profile.values() {
            let Some(value) = value else {
                return false;
            };
            profiles.push(ProfileValueDto::from_parts(
                profile.id(),
                profile.revision(),
                dimension,
                value,
            ));
        }
    }
    profiles.sort_unstable();
    observation.target == release.target().as_str()
        && observation.claimed_trust == TrustLevel::SignedCi.as_str()
        && observation.profile_values == profiles
        && observed >= release.released_at()
        && (observed..expires).contains(&criteria.evaluated_at)
}

fn matches_selected_original(record: &Value, proof: &CurrentReleaseVerification<'_>) -> bool {
    let Ok(receipt) = crate::trust::provenance::receipt_bytes(proof.request, proof.verification)
    else {
        return false;
    };
    let receipt_raw = RawObjectDigest::hash_content(&receipt).to_string();
    let original_raw = RawObjectDigest::hash_content(proof.request.originals().payload).to_string();
    let inputs = &record["inputs"];
    inputs["selected_receipts"]
        .as_array()
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry["raw"].as_str() == Some(receipt_raw.as_str()))
        })
        && inputs["supporting"].as_array().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.as_str() == Some(original_raw.as_str()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{
        EvidenceSubject, OccurrenceId, ProviderConfigurationDigest, ProviderId, RepositoryIdentity,
        Revision, RoleId, ScenarioParticipant, ScenarioSubject, SelectorText, SourceCommit,
        SubjectAssignment, SubjectManifest, TargetConfigurationDigest, TargetId,
        TrustConfigurationDigest,
    };
    use eqm_engine::CoverageSubjectManifest;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn phase_decision_reuse_needs_the_exact_frozen_context_and_inclusive_age()
    -> Result<(), Box<dyn std::error::Error>> {
        let archived_at = "2026-08-08T00:00:00Z".parse()?;
        let evaluated_at = "2026-08-08T00:00:01Z".parse()?;
        let digest = |value: &str| Sha256Digest::hash_content(value.as_bytes());
        let phase = digest("release phase context");
        let key = PhaseDecisionKey {
            archived_decision: digest("archive"),
            archived_original: digest("archive bytes"),
            archived_inputs: digest("archive inputs"),
            current: digest("current exact campaigns and verification material"),
            authority: digest("current exact trust, policy and evaluator"),
            authority_request: AuthorityRequest::new(EvaluationMode::Release)
                .with_release_phase(phase, None),
            exposure: None,
        };
        let mut entry = ReusablePhaseDecision {
            key,
            evaluated_at,
            archived_at,
            maximum_age: DurationMillis::new(1_000)?,
            acceptance: CurrentDecisionAcceptance {
                decision: key.archived_decision,
                current_evaluation: key.current,
                status: CurrentAcceptanceStatus::Acceptable,
                reasons: BTreeSet::new(),
            },
        };
        assert!(entry.matches(key, evaluated_at));
        let context_only = PhaseDecisionKey {
            authority_request: AuthorityRequest::new(EvaluationMode::Release)
                .with_release_context(Some(phase)),
            ..key
        };
        assert!(cached_phase_acceptance(key, evaluated_at).is_none());
        PHASE_DECISIONS.lock().map_err(|_| "phase cache")?.insert(
            std::mem::size_of::<ReusablePhaseDecision>() + 64,
            Arc::new(ReusablePhaseDecision {
                acceptance: entry.acceptance.clone(),
                ..entry
            }),
        );
        let hit = cached_phase_acceptance(key, evaluated_at).ok_or("exact warm phase")?;
        assert_eq!(hit.status(), CurrentAcceptanceStatus::Acceptable);
        assert!(cached_phase_acceptance(context_only, evaluated_at).is_none());
        for changed in [
            PhaseDecisionKey {
                archived_inputs: digest("changed archived bytes"),
                ..key
            },
            PhaseDecisionKey {
                current: digest("changed current campaign"),
                ..key
            },
            PhaseDecisionKey {
                current: digest("changed revocation snapshot"),
                ..key
            },
            PhaseDecisionKey {
                authority: digest("changed evaluator"),
                ..key
            },
            PhaseDecisionKey {
                exposure: Some((ReleaseCheck::Mismatch, true)),
                ..key
            },
        ] {
            assert!(!entry.matches(changed, evaluated_at));
        }
        let after_boundary = "2026-08-08T00:00:01.000000001Z".parse()?;
        assert!(!entry.matches(key, after_boundary));
        entry.evaluated_at = after_boundary;
        assert!(!entry.matches(key, after_boundary));
        Ok(())
    }

    #[test]
    fn fresh_phase_preserves_inferred_grouped_binding_subjects_and_roles()
    -> Result<(), Box<dyn std::error::Error>> {
        let repository: RepositoryIdentity = "https://example.com/fixture".parse()?;
        let target = TargetId::new("web")?;
        let target_configuration = TargetConfigurationDigest::hash_content(b"web");
        let source: SourceCommit = "a".repeat(40).parse()?;
        let artifact = Sha256Digest::hash_content(b"web artifact");
        let build = SelectorText::new("42")?;
        let web = OccurrenceId::new("web")?;
        let provider = OccurrenceId::new("mail")?;
        let group = |role: &str, provider_commit: &str| -> Result<_, Box<dyn std::error::Error>> {
            let participants = BTreeSet::from([
                ScenarioParticipant::new(
                    web.clone(),
                    RoleId::new("actor")?,
                    ScenarioSubject::Target(target.clone()),
                ),
                ScenarioParticipant::new(
                    provider.clone(),
                    RoleId::new(role)?,
                    ScenarioSubject::Provider(ProviderId::new("provider.mail")?),
                ),
            ]);
            let subjects = SubjectManifest::new(
                SelectorText::new("fixture.subjects")?,
                Revision::new(1)?,
                vec![
                    SubjectAssignment::new(
                        web.clone(),
                        repository.clone(),
                        source.clone(),
                        Some(Sha256Digest::hash_content(b"web source")),
                        Some(target_configuration),
                        None,
                        Some(build.clone()),
                        Some(artifact),
                    )?,
                    SubjectAssignment::new(
                        provider.clone(),
                        repository.clone(),
                        provider_commit.parse()?,
                        Some(Sha256Digest::hash_content(b"mail source")),
                        None,
                        Some(ProviderConfigurationDigest::hash_content(b"mail")),
                        Some(SelectorText::new("mail.42")?),
                        Some(Sha256Digest::hash_content(b"mail artifact")),
                    )?,
                ],
            )?;
            Ok(Some(Arc::new(CoverageSubjectManifest {
                participants,
                subjects,
            })))
        };
        let archived_at = "2026-12-21T00:00:10Z".parse()?;
        let old = ObligationDigest::hash_content(b"archived phase coordinate");
        let new = ObligationDigest::hash_content(b"current phase coordinate");
        let stable = ObligationDigest::hash_content(b"stable coordinate");
        let scope = |obligation: ObligationDigest| StablePhaseScope {
            projection: Value::Null,
            obligations: BTreeMap::from([(obligation.as_digest(), stable)]),
            original_by_stable: BTreeMap::from([(stable, obligation)]),
        };
        let expected = VerificationBinding {
            object: VerificationObject::Runtime(Sha256Digest::hash_content(b"runtime")),
            obligation: old,
            subject: EvidenceSubject::new(
                repository.clone(),
                Sha256Digest::hash_content(repository.as_str().as_bytes()),
                EvidenceScopeSubject::Target(target.clone()),
                source.clone(),
                Some(build.clone()),
                Some(artifact),
                target_configuration.as_digest(),
            ),
            grouped_subjects: group("provider", &"b".repeat(40))?,
            trust_configuration: TrustConfigurationDigest::hash_content(b"policy"),
            evaluated_at: archived_at,
        };
        let original = json!({"outcome": {"facets": [{"verification": [{"input": {
            "binding": crate::trust::verification_binding_digest(&expected)?.to_string()
        }}]}]}});
        let current = VerificationBinding {
            obligation: new,
            evaluated_at: "2026-12-21T00:00:11Z".parse()?,
            ..expected
        };
        let matches = |binding: Option<&VerificationBinding>| {
            matches_historical_mandatory_bindings(
                &original,
                &scope(old),
                &scope(new),
                archived_at,
                binding.into_iter(),
            )
        };
        assert!(matches(Some(&current))?);
        assert!(!matches(None)?);
        for changed in [
            group("observer", &"b".repeat(40))?,
            group("provider", &"c".repeat(40))?,
            None,
        ] {
            let changed = VerificationBinding {
                grouped_subjects: changed,
                ..current.clone()
            };
            assert!(!matches(Some(&changed))?);
        }
        Ok(())
    }

    #[test]
    fn phase_continuity_allows_fresh_time_and_binds_each_dependency()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut value = json!({
            "schema": eqm_protocol::RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string(),
            "candidate_manifest_digest": Sha256Digest::hash_content(b"manifest").to_string(),
            "target": "web",
            "evaluated_at": "2026-12-21T00:00:10Z",
            "phase": {
                "kind": "deployed_conformance",
                "readiness_context_digest": Sha256Digest::hash_content(b"context").to_string(),
                "readiness_decision_digest": Sha256Digest::hash_content(b"decision").to_string(),
                "deployment_record_digest": Sha256Digest::hash_content(b"record").to_string(),
                "deployment_receipt_digest": Sha256Digest::hash_content(b"receipt").to_string(),
                "runtime_facts_digest": Sha256Digest::hash_content(b"runtime").to_string(),
            },
        });
        let checked = |document: &Value| -> Result<_, Box<dyn std::error::Error>> {
            Ok(CheckedReleaseEvaluationContextV2::from_bytes(
                &canonical_member_bytes(document)?,
            )?)
        };
        let historical = checked(&value)?;
        value["evaluated_at"] = json!("2026-12-21T00:00:11Z");
        let current = checked(&value)?;
        assert_ne!(historical.digest(), current.digest());
        assert!(same_phase_dependencies(&historical, &current));
        for field in [
            "readiness_context_digest",
            "readiness_decision_digest",
            "deployment_record_digest",
            "deployment_receipt_digest",
            "runtime_facts_digest",
        ] {
            let mut changed = value.clone();
            changed["phase"][field] = json!(Sha256Digest::hash_content(b"replacement").to_string());
            assert!(
                !same_phase_dependencies(&historical, &checked(&changed)?),
                "{field}"
            );
        }
        let mut changed = value.clone();
        changed["candidate_manifest_digest"] =
            json!(Sha256Digest::hash_content(b"another manifest").to_string());
        assert!(!same_phase_dependencies(&historical, &checked(&changed)?));
        changed = value.clone();
        changed["target"] = json!("other");
        assert!(!same_phase_dependencies(&historical, &checked(&changed)?));
        value["phase"] = json!({"kind": "candidate_readiness"});
        assert!(!same_phase_dependencies(&historical, &checked(&value)?));

        let archived_at = historical.evaluated_at().to_string().parse()?;
        let now = current.evaluated_at().to_string().parse()?;
        assert_eq!(
            archive_age_reason(archived_at, now, DurationMillis::new(1_000)?),
            None
        );
        assert_eq!(
            archive_age_reason(archived_at, now, DurationMillis::new(999)?),
            Some(CurrentAcceptanceReason::ExpiredDecision)
        );
        assert_eq!(
            archive_age_reason(now, archived_at, DurationMillis::new(1_000)?),
            Some(CurrentAcceptanceReason::ArchivedTimeUnavailable)
        );
        Ok(())
    }

    #[test]
    fn phase_input_comparison_matches_rebased_obligations_and_retains_originals()
    -> Result<(), Box<dyn std::error::Error>> {
        fn projection(phase: &str) -> Result<Value, DecisionArchiveError> {
            let coordinate = json!({"unit": "account.create", "release_context": phase});
            let bytes = canonical_member_bytes(&coordinate)
                .map_err(|_| DecisionArchiveError::Inconsistent)?;
            let obligation = ObligationDigest::hash_content(&bytes).to_string();
            Ok(json!({
                "scope": {
                    "release_context": phase,
                    "records": [
                        {"kind": "required", "coordinate": coordinate,
                         "reference": format!("eqm:v2:obligation:{obligation}")},
                        {"kind": "unresolved", "unit": "account.signup", "release_context": phase}
                    ]
                },
                "inputs": {
                    "subjects": {"raw": "manifest original"},
                    "evidence": [{"raw": "evidence original", "semantic": "evidence semantic digest"}],
                    "supporting": ["runtime original", "release original"],
                    "release_candidate_subject": "typed subject digest",
                    "campaigns": [{"obligation": obligation, "plan": "plan", "eligible": ["campaign"]}],
                    "comparisons": [{"obligation": obligation, "cases": ["reviewed comparison"]}],
                    "required_verification": [{
                        "obligation": obligation,
                        "bindings": [{"binding": phase, "obligation": obligation,
                            "object": {"kind": "runtime", "digest": "runtime semantic"},
                            "subject": "typed runtime subject"}]
                    }],
                    "selected_receipts": [{"binding": phase, "raw": phase}]
                }
            }))
        }

        let historical = projection("old context")?;
        let current = projection("current context")?;
        let mut reasons = BTreeSet::new();
        compare_phase_inputs(&historical, &current, &mut reasons)?;
        assert!(reasons.is_empty());
        for (field, replacement) in [
            ("subjects", json!({"raw": "reencoded manifest"})),
            (
                "supporting",
                json!(["reencoded runtime", "release original"]),
            ),
            (
                "evidence",
                json!([{"raw": "evidence original", "semantic": "different semantic digest"}]),
            ),
            (
                "release_candidate_subject",
                json!("foreign typed subject digest"),
            ),
        ] {
            let mut changed = current.clone();
            changed["inputs"][field] = replacement;
            let mut reasons = BTreeSet::new();
            compare_phase_inputs(&historical, &changed, &mut reasons)?;
            assert_eq!(
                reasons,
                BTreeSet::from([CurrentAcceptanceReason::InputsChanged]),
                "{field}"
            );
        }
        let mut changed = current.clone();
        changed["inputs"]["campaigns"][0]["eligible"] = json!(["different campaign"]);
        compare_phase_inputs(&historical, &changed, &mut reasons)?;
        assert_eq!(
            reasons,
            BTreeSet::from([CurrentAcceptanceReason::InputsChanged])
        );
        reasons.clear();
        let mut changed = current;
        changed["inputs"]["required_verification"][0]["bindings"][0]["object"]["digest"] =
            json!("different runtime semantic");
        compare_phase_inputs(&historical, &changed, &mut reasons)?;
        assert_eq!(
            reasons,
            BTreeSet::from([CurrentAcceptanceReason::InputsChanged])
        );
        Ok(())
    }
}
