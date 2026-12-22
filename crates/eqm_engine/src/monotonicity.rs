//! Protected-baseline policy monotonicity.

use crate::{ObligationKey, RequiredUniverse, UnresolvedCoordinate, UnresolvedReason};
use eqm_domain::{
    BindingId, Facet, FullRequirementId, ParticipationRuleId, Policy, RequirementLevel, RiskClass,
    RunnerId, Sha256Digest, TargetId,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Comparable strength axes for one exact protected contract requirement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedRequirement {
    invariant_identity: Sha256Digest,
    level: RequirementLevel,
    risk: RiskClass,
    facets: BTreeSet<Facet>,
}

impl ProtectedRequirement {
    /// Creates a requirement summary. The identity covers all non-comparable semantics.
    pub fn new(
        invariant_identity: Sha256Digest,
        level: RequirementLevel,
        risk: RiskClass,
        facets: Vec<Facet>,
    ) -> Result<Self, MonotonicityError> {
        let count = facets.len();
        let facets: BTreeSet<_> = facets.into_iter().collect();
        if facets.is_empty() || facets.len() != count {
            return Err(MonotonicityError::InvalidPreparedInput);
        }
        Ok(Self {
            invariant_identity,
            level,
            risk,
            facets,
        })
    }

    fn strengthens_or_equals(&self, baseline: &Self) -> Result<bool, MonotonicityError> {
        if self.invariant_identity != baseline.invariant_identity {
            return Err(MonotonicityError::IncomparableAuthority);
        }
        Ok(self.level >= baseline.level
            && self.risk >= baseline.risk
            && self.facets.is_superset(&baseline.facets))
    }
}

/// Exact prepared contract, policy, runner, waiver-authority, and trust input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedPolicyInput<'a> {
    /// Selected policy authority.
    pub policy: &'a Policy,
    /// Contract requirements by full immutable identity.
    pub requirements: BTreeMap<FullRequirementId, ProtectedRequirement>,
    /// Immutable runner authority digests that remain available.
    pub runner_authorities: BTreeSet<Sha256Digest>,
    /// Principals permitted to approve waivers, represented by immutable digests.
    pub waiver_authorities: BTreeSet<Sha256Digest>,
    /// Required trust roots and algorithm controls.
    pub trust_controls: BTreeSet<Sha256Digest>,
}

/// Successful monotonic comparison classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonotonicChange {
    /// Every protected semantic axis is equal.
    Unchanged,
    /// At least one axis is strictly stronger and none is weaker.
    Strengthened,
}

/// An ordered weakening or an unordered change to previously protected work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProtectedScopeIssue {
    /// The policy fails the ordered policy comparison.
    Policy(MonotonicityError),
    /// A required target was removed from the selected policy or graph.
    RequiredTargetRemoved(TargetId),
    /// A requirement disappeared or its surface no longer supplies it.
    RequirementRemoved(FullRequirementId),
    /// Requirement level, risk or facet strength decreased.
    RequirementWeakened(FullRequirementId),
    /// Requirement applicability, scope or provider association changed.
    RequirementChanged(FullRequirementId),
    /// A protected participation rule changed or disappeared.
    ParticipationChanged(ParticipationRuleId),
    /// An existing evidence binding or specification changed or disappeared.
    EvidenceMappingChanged(BindingId),
    /// A runner used by existing evidence changed or disappeared.
    RunnerChanged(RunnerId),
    /// An exact scenario binding changed.
    ScenarioBindingsChanged,
    /// A required coordinate is absent after the change.
    ObligationRemoved(Box<ObligationKey>),
    /// A retained coordinate uses weaker evidence constraints.
    ObligationWeakened(Box<ObligationKey>),
    /// Previously visible unresolved work disappeared.
    UnresolvedWorkRemoved(Box<UnresolvedCoordinate>),
    /// A frozen evidence selection changed at its own coordinate.
    ExpectedSelectionChanged(Box<ObligationKey>),
}

/// Compares checked baseline and successor universes without granting approval.
/// Unlike the same-graph monotonicity check, this retains diagnostic detail
/// when independently selected authorities contain different graph material.
pub fn compare_protected_scope(
    baseline: &RequiredUniverse,
    candidate: &RequiredUniverse,
) -> Result<Vec<ProtectedScopeIssue>, MonotonicityError> {
    if baseline.mode() != candidate.mode()
        || baseline.release_context() != candidate.release_context()
        || baseline.release_record_digest() != candidate.release_record_digest()
    {
        return Err(MonotonicityError::IncomparableAuthority);
    }
    let mut issues = Vec::new();
    let before_graph = &baseline.context.graph;
    let after_graph = &candidate.context.graph;
    if let Err(error) = check_policy_strengthening(candidate.policy(), baseline.policy()) {
        issues.push(ProtectedScopeIssue::Policy(error));
    }
    for target in baseline.policy().required_targets() {
        if !candidate.policy().required_targets().contains(target)
            || !after_graph.targets().contains_key(target)
        {
            issues.push(ProtectedScopeIssue::RequiredTargetRemoved(target.clone()));
        }
    }
    for (unit, surface) in before_graph.surfaces() {
        for (local, requirement) in surface.requirements() {
            let id = FullRequirementId::new(format!("{}#{}", unit.as_str(), local.as_str()))
                .map_err(|_| MonotonicityError::InvalidPreparedInput)?;
            let next = after_graph.surfaces().get(unit).and_then(|surface| {
                surface
                    .requirements()
                    .get(local)
                    .map(|requirement| (surface, requirement))
            });
            let Some((successor_surface, next)) = next else {
                issues.push(ProtectedScopeIssue::RequirementRemoved(id));
                continue;
            };
            let before_journey = before_graph
                .journeys()
                .get(surface.journey())
                .ok_or(MonotonicityError::InvalidPreparedInput)?;
            let after_journey = after_graph
                .journeys()
                .get(successor_surface.journey())
                .ok_or(MonotonicityError::InvalidPreparedInput)?;
            let before_risk = requirement
                .risk_class()
                .unwrap_or(before_journey.risk_class());
            let after_risk = next.risk_class().unwrap_or(after_journey.risk_class());
            if next.level() < requirement.level()
                || after_risk < before_risk
                || !next.facets().is_superset(requirement.facets())
            {
                issues.push(ProtectedScopeIssue::RequirementWeakened(id.clone()));
            }
            if next.applicability() != requirement.applicability()
                || next.scope() != requirement.scope()
                || next.provider() != requirement.provider()
                || next.statement() != requirement.statement()
            {
                issues.push(ProtectedScopeIssue::RequirementChanged(id));
            }
        }
    }
    for (id, rule) in before_graph.participation() {
        if after_graph.participation().get(id) != Some(rule) {
            issues.push(ProtectedScopeIssue::ParticipationChanged(id.clone()));
        }
    }
    let mut used_runners = BTreeSet::new();
    for (id, binding) in before_graph.bindings() {
        if after_graph.bindings().get(id) != Some(binding) {
            issues.push(ProtectedScopeIssue::EvidenceMappingChanged(id.clone()));
        }
        used_runners.extend(binding.evidence().values().filter_map(|spec| spec.runner()));
    }
    let changed_runners: BTreeSet<_> = before_graph
        .runners()
        .keys()
        .chain(after_graph.runners().keys())
        .filter(|key| {
            used_runners.contains(&key.0)
                && before_graph.runners().get(*key) != after_graph.runners().get(*key)
        })
        .map(|key| key.0.clone())
        .collect();
    issues.extend(
        changed_runners
            .into_iter()
            .map(ProtectedScopeIssue::RunnerChanged),
    );
    if candidate.scope_bindings() != baseline.scope_bindings() {
        issues.push(ProtectedScopeIssue::ScenarioBindingsChanged);
    }

    compare_protected_coordinates(baseline, candidate, &mut issues);
    Ok(issues)
}

fn compare_protected_coordinates(
    baseline: &RequiredUniverse,
    candidate: &RequiredUniverse,
    issues: &mut Vec<ProtectedScopeIssue>,
) {
    let stable_policy = baseline.policy().id() == candidate.policy().id();
    let after = candidate.obligations();
    for (key, obligation) in baseline.obligations() {
        let mut corresponding = key.clone();
        if stable_policy {
            corresponding.policy_revision = candidate.policy().revision();
        }
        match after.get(&corresponding) {
            None => issues.push(ProtectedScopeIssue::ObligationRemoved(Box::new(
                key.clone(),
            ))),
            Some(next)
                if next.strength.minimum_trust < obligation.strength.minimum_trust
                    || next.strength.minimum_count < obligation.strength.minimum_count
                    || next.strength.maximum_age > obligation.strength.maximum_age =>
            {
                issues.push(ProtectedScopeIssue::ObligationWeakened(Box::new(
                    key.clone(),
                )));
            }
            Some(_) => {}
        }
        if let Some(previous) = baseline.expected_selections().and_then(|map| map.get(key)) {
            let next = candidate
                .expected_selections()
                .and_then(|map| map.get(&corresponding));
            if next.is_none_or(|next| {
                previous.iter().any(|manifest| {
                    next.binary_search_by(|value| value.source().cmp(manifest.source()))
                        .ok()
                        .and_then(|index| next.get(index))
                        != Some(manifest)
                })
            }) {
                issues.push(ProtectedScopeIssue::ExpectedSelectionChanged(Box::new(
                    key.clone(),
                )));
            }
        }
    }

    let promoted: BTreeSet<_> = after
        .keys()
        .map(|key| {
            (
                &key.unit,
                &key.requirement,
                &key.subject,
                &key.profiles,
                key.release_context,
                key.release_record_digest,
            )
        })
        .collect();
    for unresolved in baseline.unresolved() {
        if candidate.unresolved().contains(unresolved) {
            continue;
        }
        let retained = unresolved.reason == UnresolvedReason::UnmatchedPolicy
            && unresolved.subject.as_ref().is_some_and(|subject| {
                promoted.contains(&(
                    &unresolved.unit,
                    &unresolved.requirement,
                    subject,
                    &unresolved.profiles,
                    unresolved.release_context,
                    unresolved.release_record_digest,
                ))
            });
        if !retained {
            issues.push(ProtectedScopeIssue::UnresolvedWorkRemoved(Box::new(
                unresolved.clone(),
            )));
        }
    }
}

/// Verifies that a candidate is no weaker than one exact protected baseline.
pub fn enforce_monotonic_policy(
    candidate: &ProtectedPolicyInput<'_>,
    baseline: &ProtectedPolicyInput<'_>,
) -> Result<MonotonicChange, MonotonicityError> {
    check_policy_strengthening(candidate.policy, baseline.policy)?;
    for (id, baseline_requirement) in &baseline.requirements {
        let candidate_requirement = candidate
            .requirements
            .get(id)
            .ok_or(MonotonicityError::Weakening)?;
        if !candidate_requirement.strengthens_or_equals(baseline_requirement)? {
            return Err(MonotonicityError::Weakening);
        }
    }
    if !candidate
        .runner_authorities
        .is_superset(&baseline.runner_authorities)
        || !candidate
            .trust_controls
            .is_superset(&baseline.trust_controls)
        || !candidate
            .waiver_authorities
            .is_subset(&baseline.waiver_authorities)
    {
        return Err(MonotonicityError::Weakening);
    }
    if candidate == baseline {
        Ok(MonotonicChange::Unchanged)
    } else {
        Ok(MonotonicChange::Strengthened)
    }
}

/// Checks ordered policy axes before comparing coordinates across revisions.
pub(crate) fn check_policy_strengthening(
    candidate: &Policy,
    baseline: &Policy,
) -> Result<(), MonotonicityError> {
    if candidate.id() != baseline.id()
        || candidate.title() != baseline.title()
        || candidate.owners() != baseline.owners()
        || candidate.description() != baseline.description()
        || candidate.extensions() != baseline.extensions()
    {
        return Err(MonotonicityError::IncomparableAuthority);
    }
    if !candidate.profiles().is_superset(baseline.profiles())
        || !candidate
            .required_targets()
            .is_superset(baseline.required_targets())
        || !candidate
            .waivers()
            .strengthens_or_equals(baseline.waivers())
    {
        return Err(MonotonicityError::Weakening);
    }
    for baseline_rule in baseline.rules() {
        if !candidate.rules().iter().any(|candidate_rule| {
            candidate_rule.selector() == baseline_rule.selector()
                && candidate_rule.strengthens_or_equals(baseline_rule)
        }) {
            return Err(MonotonicityError::Weakening);
        }
    }
    Ok(())
}

/// Protected-baseline comparison failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonotonicityError {
    /// Prepared input violated its closed invariants.
    InvalidPreparedInput,
    /// Candidate semantics replaced rather than ordered protected authority.
    IncomparableAuthority,
    /// At least one protected strength axis was weakened.
    Weakening,
}

impl Display for MonotonicityError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for MonotonicityError {}

#[cfg(test)]
mod display_tests {
    use super::MonotonicityError;

    #[test]
    fn error_display_is_stable() {
        assert_eq!(
            MonotonicityError::InvalidPreparedInput.to_string(),
            "InvalidPreparedInput"
        );
        assert_eq!(
            MonotonicityError::IncomparableAuthority.to_string(),
            "IncomparableAuthority"
        );
        assert_eq!(MonotonicityError::Weakening.to_string(), "Weakening");
    }
}
