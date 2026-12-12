//! Exact protected waiver validation and application.

use crate::{
    AuthorityOrigin, CoverageSubjectManifest, FacetEvaluationInput, FacetStatus, ObligationKey,
    RequiredUniverse, ScopeSubject, complete_coverage::exact_coverage_scope,
    conformance::provisional_facet_status,
};
use eqm_domain::{
    CalendarDate, EvidenceScopeSubject, EvidenceSubject, Facet, ObligationDigest, OwnerRef, Policy,
    TargetId, Waiver, WaiverId,
};
use std::collections::{BTreeMap, BTreeSet};

/// Provisional evidence status supplied to waiver evaluation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaivableStatus {
    /// Terminal failure.
    Failed,
    /// Stale evidence.
    Stale,
    /// Missing evidence.
    Missing,
    /// Unknown is never waivable.
    Unknown,
    /// Unstable is never waivable.
    Unstable,
    /// Satisfaction never needs and cannot be created by a waiver.
    Satisfied,
}

/// Closed reason that a waiver did not validate.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WaiverInvalidReason {
    /// The provisional status is not waivable.
    Status,
    /// Protected policy prohibits waivers.
    PolicyProhibits,
    /// Policy ID differs.
    Policy,
    /// Scope subject differs.
    Subject,
    /// Unit differs.
    Unit,
    /// Requirement differs.
    Requirement,
    /// Facet is outside the exact authorized set.
    Facet,
    /// Profile IDs or values differ.
    Profiles,
    /// Evaluation date is outside the half-open waiver window.
    Date,
    /// Waiver duration exceeds the policy ceiling.
    Duration,
    /// Approvers are insufficient or outside protected authority.
    Approvers,
    /// Required controls are absent from the waiver declaration.
    Controls,
    /// Required controls are not independently satisfied.
    UnsatisfiedControls,
    /// No protected approval binds the entire waiver and exact context.
    Approval,
    /// The request does not describe a complete derived obligation and scope.
    Context,
    /// More than one candidate asserts the same waiver identity.
    DuplicateIdentity,
}

/// Complete waiver application result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WaiverEvaluation {
    /// Exactly one valid waiver applies; the result remains visibly waived.
    Waived(WaiverId),
    /// No waiver applies, with deterministic per-waiver reasons.
    NotApplied(BTreeMap<WaiverId, BTreeSet<WaiverInvalidReason>>),
    /// More than one valid waiver matched the same obligation.
    Ambiguous(BTreeSet<WaiverId>),
}

/// Validates candidate waivers against exact obligation and protected authority.
#[must_use]
pub fn evaluate_waivers(
    waivers: &[&Waiver],
    policy: &Policy,
    obligation: &ObligationKey,
    status: WaivableStatus,
    evaluated_on: CalendarDate,
    protected_approvers: &BTreeSet<OwnerRef>,
    satisfied_controls: &BTreeSet<Facet>,
) -> WaiverEvaluation {
    let subject = evidence_subject(&obligation.subject);
    let mut valid = Vec::new();
    let mut invalid = BTreeMap::new();
    for waiver in waivers {
        let reasons = invalid_reasons(
            waiver,
            policy,
            obligation,
            status,
            evaluated_on,
            protected_approvers,
            satisfied_controls,
            subject.as_ref(),
        );
        if reasons.is_empty() {
            valid.push(waiver.id().clone());
        } else {
            invalid.insert(waiver.id().clone(), reasons);
        }
    }
    match valid.len() {
        0 => WaiverEvaluation::NotApplied(invalid),
        1 => WaiverEvaluation::Waived(valid.remove(0)),
        _ => WaiverEvaluation::Ambiguous(valid.into_iter().collect()),
    }
}

#[allow(clippy::too_many_arguments)]
fn invalid_reasons(
    waiver: &Waiver,
    policy: &Policy,
    obligation: &ObligationKey,
    status: WaivableStatus,
    evaluated_on: CalendarDate,
    protected_approvers: &BTreeSet<OwnerRef>,
    satisfied_controls: &BTreeSet<Facet>,
    subject: Option<&EvidenceScopeSubject>,
) -> BTreeSet<WaiverInvalidReason> {
    let mut reasons = BTreeSet::new();
    if !matches!(
        status,
        WaivableStatus::Failed | WaivableStatus::Stale | WaivableStatus::Missing
    ) {
        reasons.insert(WaiverInvalidReason::Status);
    }
    if !policy.waivers().allowed() {
        reasons.insert(WaiverInvalidReason::PolicyProhibits);
    }
    if waiver.policy() != policy.id()
        || obligation.policy != *policy.id()
        || obligation.policy_revision != policy.revision()
    {
        reasons.insert(WaiverInvalidReason::Policy);
    }
    let scope = waiver.scope();
    if subject != Some(scope.target()) {
        reasons.insert(WaiverInvalidReason::Subject);
    }
    if scope.unit() != &obligation.unit {
        reasons.insert(WaiverInvalidReason::Unit);
    }
    if scope.requirement() != &obligation.requirement {
        reasons.insert(WaiverInvalidReason::Requirement);
    }
    if !scope.facets().contains(&obligation.facet) {
        reasons.insert(WaiverInvalidReason::Facet);
    }
    let profiles_match = scope.profiles().len() == obligation.profiles.len()
        && scope.profiles().iter().all(|(id, waiver_profile)| {
            obligation.profiles.get(id).is_some_and(|selected| {
                selected.values().len() == waiver_profile.values().len()
                    && selected.values().iter().all(|(dimension, value)| {
                        value.as_ref().is_some_and(|value| {
                            waiver_profile.values().get(dimension) == Some(value)
                        })
                    })
            })
        });
    if !profiles_match {
        reasons.insert(WaiverInvalidReason::Profiles);
    }
    if !waiver.is_active_on(evaluated_on) {
        reasons.insert(WaiverInvalidReason::Date);
    }
    if policy.waivers().maximum_days().is_none_or(|maximum| {
        waiver
            .starts_on()
            .days_until(waiver.expires_on())
            .is_none_or(|days| days > u64::from(maximum.get()))
    }) {
        reasons.insert(WaiverInvalidReason::Duration);
    }
    if u64::try_from(waiver.approvers().len()).map_or(true, |count| {
        count < policy.waivers().minimum_approvers().get()
    }) || !waiver.approvers().is_subset(protected_approvers)
    {
        reasons.insert(WaiverInvalidReason::Approvers);
    }
    if !waiver
        .controls()
        .is_superset(policy.waivers().required_controls())
    {
        reasons.insert(WaiverInvalidReason::Controls);
    }
    if !satisfied_controls.is_superset(policy.waivers().required_controls())
        || !satisfied_controls.is_superset(waiver.controls())
    {
        reasons.insert(WaiverInvalidReason::UnsatisfiedControls);
    }
    reasons
}

fn evidence_subject(subject: &ScopeSubject) -> Option<EvidenceScopeSubject> {
    match subject {
        ScopeSubject::Target(target) => Some(EvidenceScopeSubject::Target(target.clone())),
        ScopeSubject::Provider(provider) => Some(EvidenceScopeSubject::Provider(provider.clone())),
        ScopeSubject::TargetSet(targets) => Some(EvidenceScopeSubject::TargetSet(targets.clone())),
        ScopeSubject::CheckedProvider(_) | ScopeSubject::Scenario(_) => None,
    }
}

/// Exact obligation and subject to which an independently prepared waiver applies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaiverContext {
    /// Derived coordinate, including policy and profile revisions and release context.
    pub coordinate: ObligationKey,
    /// Pre-result identity for the complete obligation.
    pub identity: ObligationDigest,
    /// Full independently prepared subject.
    pub subject: EvidenceSubject,
    /// Exact primary target for the supplied subject.
    pub target: TargetId,
    /// Complete participant subject assignments for grouped scopes.
    pub subjects: Option<CoverageSubjectManifest>,
}

/// Facet facts and the independent context under which they were prepared.
#[derive(Clone, Copy, Debug)]
pub struct WaiverFacetFacts<'a> {
    /// Full context of the evaluated facts.
    pub context: &'a WaiverContext,
    /// Prepared canonical facet input.
    pub input: &'a FacetEvaluationInput,
}

/// Supplied protected approval data for pure interpretation.
#[derive(Clone, Copy, Debug)]
pub struct WaiverApproval<'a> {
    /// Actual independently selected approval origin.
    pub origin: AuthorityOrigin,
    /// Entire independently approved waiver definition.
    pub waiver: &'a Waiver,
    /// Exact context covered by the approval.
    pub context: &'a WaiverContext,
    /// Authorized principals from the protected approval input.
    pub approvers: &'a BTreeSet<OwnerRef>,
}

/// One candidate and its independently supplied protected approval, if available.
#[derive(Clone, Copy, Debug)]
pub struct WaiverCandidate<'a> {
    /// Candidate definition to evaluate.
    pub waiver: &'a Waiver,
    /// Exact approval supplied at the preparation boundary.
    pub approval: Option<&'a WaiverApproval<'a>>,
}

/// Independently satisfied compensating controls for a precise context.
#[derive(Clone, Copy, Debug)]
pub struct WaiverControls<'a> {
    /// Context checked by the control provider.
    pub context: &'a WaiverContext,
    /// Confirmed control facets.
    pub satisfied: &'a BTreeSet<Facet>,
}

/// Inputs for evaluating waivers on one derived obligation.
#[derive(Clone, Copy, Debug)]
pub struct WaiverRequest<'a> {
    /// Actual complete derivation and selected policy.
    pub universe: &'a RequiredUniverse,
    /// Independently prepared exact obligation context.
    pub context: &'a WaiverContext,
    /// Explicit evaluation date.
    pub evaluated_on: CalendarDate,
    /// Independently satisfied compensating controls, when available.
    pub controls: Option<WaiverControls<'a>>,
}

/// Canonical provisional facet result and precise waiver interpretation.
/// This pure result cannot issue or authenticate an approval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetWaiverReport {
    /// Whether the facet facts and expected context admitted the same exact context.
    pub context_valid: bool,
    /// Provisional status calculated without using the supplied waiver field.
    pub provisional: FacetStatus,
    /// Final status after considering precise approvals.
    pub status: FacetStatus,
    /// The sole waiver that changed this facet, when present.
    pub contributing: Option<WaiverId>,
    /// Competing eligible approvals, when none can contribute.
    pub ambiguous: BTreeSet<WaiverId>,
    /// All rejected candidates and their reasons.
    pub rejected: BTreeMap<WaiverId, BTreeSet<WaiverInvalidReason>>,
}

/// Apply at most one exact approved waiver to an eligible provisional facet.
/// This operation interprets supplied independent controls and approval results
/// over the frozen context and grants no protected input provenance.
#[must_use]
pub fn evaluate_facet_waivers(
    facts: WaiverFacetFacts<'_>,
    request: &WaiverRequest<'_>,
    candidates: &[WaiverCandidate<'_>],
) -> FacetWaiverReport {
    evaluate_facet_waivers_in_context(facts, request, candidates, true)
}

pub(crate) fn evaluate_facet_waivers_in_context(
    facts: WaiverFacetFacts<'_>,
    request: &WaiverRequest<'_>,
    candidates: &[WaiverCandidate<'_>],
    selection_context_valid: bool,
) -> FacetWaiverReport {
    let context = request.context;
    let exact_context = selection_context_valid
        && facts.context == context
        && request.universe.contains(&context.coordinate)
        && exact_coverage_scope(
            &context.coordinate,
            &context.subject,
            &context.target,
            context.subjects.as_ref(),
        );
    let provisional = if exact_context {
        provisional_facet_status(facts.input, facts.input.context_valid)
    } else {
        FacetStatus::Unknown
    };
    let status = match provisional {
        FacetStatus::Failed => WaivableStatus::Failed,
        FacetStatus::Stale => WaivableStatus::Stale,
        FacetStatus::Missing => WaivableStatus::Missing,
        FacetStatus::Unknown => WaivableStatus::Unknown,
        FacetStatus::Unstable => WaivableStatus::Unstable,
        FacetStatus::NotApplicable | FacetStatus::Satisfied | FacetStatus::Waived => {
            WaivableStatus::Satisfied
        }
    };
    let no_approvers = BTreeSet::new();
    let no_controls = BTreeSet::new();
    let controls = request
        .controls
        .filter(|control| control.context == request.context)
        .map_or(&no_controls, |control| control.satisfied);
    let mut eligible = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut duplicate = BTreeSet::new();
    let mut rejected: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for candidate in candidates {
        if !seen.insert(candidate.waiver.id().clone()) {
            duplicate.insert(candidate.waiver.id().clone());
        }
        let approval = candidate.approval.filter(|approval| {
            approval.origin == AuthorityOrigin::ProtectedBaseline
                && approval.waiver == candidate.waiver
                && approval.context == request.context
        });
        let mut reasons = invalid_reasons(
            candidate.waiver,
            request.universe.policy(),
            &request.context.coordinate,
            status,
            request.evaluated_on,
            approval.map_or(&no_approvers, |approval| approval.approvers),
            controls,
            Some(request.context.subject.scope()),
        );
        if !exact_context {
            reasons.insert(WaiverInvalidReason::Context);
        }
        if approval.is_none() {
            reasons.insert(WaiverInvalidReason::Approval);
        }
        if reasons.is_empty() {
            eligible.insert(candidate.waiver.id().clone());
        } else {
            rejected
                .entry(candidate.waiver.id().clone())
                .or_default()
                .extend(reasons);
        }
    }
    for id in &duplicate {
        rejected
            .entry(id.clone())
            .or_default()
            .insert(WaiverInvalidReason::DuplicateIdentity);
    }
    let contributing = if eligible.len() == 1 && eligible.is_disjoint(&duplicate) {
        eligible.pop_first()
    } else {
        None
    };
    FacetWaiverReport {
        context_valid: exact_context,
        provisional,
        status: if contributing.is_some() {
            FacetStatus::Waived
        } else {
            provisional
        },
        contributing,
        ambiguous: eligible,
        rejected,
    }
}
