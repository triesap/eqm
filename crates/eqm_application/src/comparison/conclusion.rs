//! Contract-relative conclusions over checked cohort and evidence inputs.

use super::{CheckedComparisonOutcome, ComparisonContextError};
use crate::PreparedObligationIdentities;
use eqm_domain::{
    ComparisonContextDigest, EvidenceSubject, ExpectedSelectionSource, OccurrenceId, Revision,
    ScenarioSubject, SelectorText, Sha256Digest, SubjectAssignment, SubjectManifestDigest,
    TargetId,
};
use eqm_engine::{
    ComparisonEligibility, CompleteParticipantConformance, CoverageSubjectManifest,
    EquivalenceReport, EquivalenceStatus, FacetDecision, FacetStatus, ObligationKey,
    ParticipantAssessment, ScopeSubject, TargetConformance, TargetEvaluation, UnresolvedReason,
    VerificationObject, evaluate_target_set_equivalence,
};
use std::collections::{BTreeMap, BTreeSet};

/// Independent source of the approved relational rule. Implementations load
/// pre-result declarations from authority outside candidate evidence.
/// The application supplies no default rule or ambient provider.
pub trait ComparisonRuleAuthority {
    /// Approved relational coordinates and frozen sources for the exact
    /// context and rule reference, or absence when unavailable.
    fn required_relations(
        &self,
        context: ComparisonContextDigest,
        rule: Sha256Digest,
    ) -> Option<BTreeMap<ObligationKey, BTreeSet<ExpectedSelectionSource>>>;
}

/// Scoped comparison result, including prerequisites that could not be proven.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedComparisonConclusion<'a> {
    context: ComparisonContextDigest,
    subject_manifest: SubjectManifestDigest,
    cohort: (SelectorText, Revision),
    result: EquivalenceReport,
    unestablished: BTreeSet<ObligationKey>,
    relations: BTreeMap<ObligationKey, Option<FacetStatus>>,
    assessments: BTreeMap<OccurrenceId, &'a CompleteParticipantConformance>,
    missing_occurrences: BTreeSet<OccurrenceId>,
    universe: &'a eqm_engine::RequiredUniverse,
}

impl<'a> CheckedComparisonConclusion<'a> {
    /// Exact frozen universe against which this conclusion was admitted.
    #[must_use]
    pub const fn universe(&self) -> &'a eqm_engine::RequiredUniverse {
        self.universe
    }

    /// Approved shared comparison context.
    #[must_use]
    pub const fn context_digest(&self) -> ComparisonContextDigest {
        self.context
    }

    /// Exact subject manifest used in this conclusion.
    #[must_use]
    pub const fn subject_manifest_digest(&self) -> SubjectManifestDigest {
        self.subject_manifest
    }

    /// Exact authored cohort ID and revision.
    #[must_use]
    pub const fn cohort(&self) -> &(SelectorText, Revision) {
        &self.cohort
    }

    /// Conclusion, contributing waivers and reported extra targets.
    #[must_use]
    pub const fn result(&self) -> &EquivalenceReport {
        &self.result
    }

    /// Required coordinates lacking a current, exact decision for comparison.
    #[must_use]
    pub const fn unestablished(&self) -> &BTreeSet<ObligationKey> {
        &self.unestablished
    }

    /// Common facet status for each declared relation, when assessments agree.
    #[must_use]
    pub const fn relations(&self) -> &BTreeMap<ObligationKey, Option<FacetStatus>> {
        &self.relations
    }

    /// Complete underlying decisions, including failures, waivers and reasons.
    #[must_use]
    pub const fn assessments(&self) -> &BTreeMap<OccurrenceId, &'a CompleteParticipantConformance> {
        &self.assessments
    }

    /// Exact required target occurrences for which no assessment was supplied.
    #[must_use]
    pub const fn missing_occurrences(&self) -> &BTreeSet<OccurrenceId> {
        &self.missing_occurrences
    }
}

/// Derives a conclusion over complete assessments of the approved target occurrences.
/// Each occurrence may have a distinct exact build. Grouped decisions must cover
/// the checked participants. Subject coverage, all required assessments and
/// current relational observations are necessary for equivalence. This grants
/// no release authority.
pub fn conclude_checked_comparison<'a>(
    checked: &CheckedComparisonOutcome,
    prepared: &'a PreparedObligationIdentities,
    assessments: BTreeMap<OccurrenceId, &'a CompleteParticipantConformance>,
    authority: &dyn ComparisonRuleAuthority,
    extra_targets: &BTreeSet<TargetId>,
) -> Result<CheckedComparisonConclusion<'a>, ComparisonContextError> {
    let universe = prepared.universe();
    let evaluated = assessments
        .values()
        .find_map(|value| value.evaluation_context());
    if !prepared.matches_comparison_scope(checked.graph, checked.policy)
        || assessments.values().any(|value| {
            value.resolution().universe() != universe
                || value
                    .evaluation_context()
                    .is_some_and(|context| Some(context) != evaluated)
        })
    {
        return Err(ComparisonContextError::AssessmentContext);
    }

    let assignments: BTreeMap<_, _> = checked
        .matched
        .assignments()
        .iter()
        .map(|assignment| (assignment.occurrence(), assignment))
        .collect();
    let mut actors = BTreeMap::<&ScenarioSubject, Vec<&SubjectAssignment>>::new();
    let mut required = BTreeMap::new();
    let mut targets = BTreeSet::new();
    for participant in checked.scenario.participants() {
        let subject = assignments
            .get(participant.occurrence())
            .ok_or(ComparisonContextError::ScenarioCoverage)?;
        actors
            .entry(participant.subject())
            .or_default()
            .push(subject);
        if let ScenarioSubject::Target(target) = participant.subject() {
            targets.insert(target.clone());
            if checked.required_targets.contains(target) {
                required.insert(participant.occurrence(), (target, *subject));
            }
        }
    }
    if !checked.required_targets.is_subset(&targets)
        || assessments
            .keys()
            .any(|occurrence| !required.contains_key(occurrence))
    {
        return Err(ComparisonContextError::RequiredTargets);
    }
    let required_relations = authority
        .required_relations(checked.context, checked.rule)
        .unwrap_or_default();
    if required_relations.iter().any(|(key, sources)| {
        !universe.contains(key) || !same_scenario(checked, key) || sources.is_empty()
    }) {
        return Err(ComparisonContextError::RelationalDeclaration);
    }

    let mut unestablished = BTreeSet::new();
    let mut missing_occurrences = BTreeSet::new();
    let mut relation_statuses = BTreeMap::<_, BTreeSet<_>>::new();
    let mut target_results = BTreeMap::<&TargetId, Vec<Option<&ParticipantAssessment>>>::new();
    let mut reconciled_attempts = BTreeMap::new();
    let mut shared_histories = BTreeMap::new();
    let mut reconciliation_failures = BTreeSet::new();
    for (occurrence, (target, subject)) in required {
        let results = target_results.entry(target).or_default();
        let Some((snapshot, participant)) = assessments.get(occurrence).and_then(|snapshot| {
            snapshot
                .target(target)
                .map(|participant| (*snapshot, participant))
        }) else {
            missing_occurrences.insert(occurrence.clone());
            results.push(None);
            continue;
        };
        let mut complete = !participant.unresolved().iter().any(|value| {
            matches!(
                value.reason,
                UnresolvedReason::UnknownApplicability
                    | UnresolvedReason::UnknownParticipation
                    | UnresolvedReason::MissingScopeAuthority
            )
        });
        for key in participant.required() {
            let sources = required_relations.get(key);
            let decision = snapshot
                .resolution()
                .decisions()
                .get(key)
                .filter(|decision| {
                    matches_scope(checked, prepared, &actors, key, target, subject, decision)
                });
            if let Some(selection) = decision.and_then(FacetDecision::selection) {
                for (attempt, assertions) in selection.attempts() {
                    let (first_key, first_assertions) = reconciled_attempts
                        .entry(attempt)
                        .or_insert((key, assertions));
                    if *first_assertions != assertions {
                        reconciliation_failures.insert((*first_key).clone());
                        reconciliation_failures.insert(key.clone());
                    }
                }
                if let Some(group) = &selection.context().subjects {
                    let first = shared_histories
                        .entry((key, &group.participants, group.subjects.assignments()))
                        .or_insert(selection.attempts());
                    if *first != selection.attempts() {
                        reconciliation_failures.insert(key.clone());
                    }
                }
            }
            if let Some(sources) = sources {
                let status = decision
                    .filter(|decision| {
                        decision.selection().is_some_and(|selection| {
                            sources
                                .iter()
                                .all(|source| selection.expectations().contains_key(source))
                        })
                    })
                    .map(FacetDecision::status);
                relation_statuses
                    .entry(key.clone())
                    .or_default()
                    .insert(status);
            }
            if decision.is_none_or(|decision| {
                matches!(
                    decision.status(),
                    FacetStatus::Unknown | FacetStatus::Missing | FacetStatus::NotApplicable
                ) || sources.is_some_and(|sources| {
                    decision.selection().is_none_or(|selection| {
                        !sources
                            .iter()
                            .all(|source| selection.observed().contains_key(source))
                    })
                })
            }) {
                complete = false;
                unestablished.insert(key.clone());
            }
        }
        results.push(complete.then_some(participant));
    }
    unestablished.extend(reconciliation_failures.iter().cloned());
    let relations: BTreeMap<_, _> = required_relations
        .keys()
        .map(|key| {
            if reconciliation_failures.contains(key) {
                return (key.clone(), Some(FacetStatus::Unknown));
            }
            let status = relation_statuses
                .get(key)
                .filter(|states| states.len() == 1)
                .and_then(|states| states.first().copied().flatten());
            (key.clone(), status)
        })
        .collect();
    let context = checked.context.as_digest();
    let evaluations = target_results
        .into_iter()
        .filter_map(|(target, occurrences)| {
            let occurrences = occurrences.into_iter().collect::<Option<Vec<_>>>()?;
            Some((target.clone(), target_evaluation(context, &occurrences)))
        })
        .collect();
    let mut result =
        evaluate_target_set_equivalence(&checked.required_targets, context, &evaluations);
    result.extra_targets = extra_targets
        .union(&targets)
        .filter(|target| !checked.required_targets.contains(*target))
        .cloned()
        .collect();
    if result.status != EquivalenceStatus::NoMeaningfulComparison
        && (checked.eligibility != ComparisonEligibility::Eligible
            || !unestablished.is_empty()
            || relations.is_empty()
            || relations
                .iter()
                .any(|(key, status)| status.is_none() || unestablished.contains(key)))
    {
        result.status = EquivalenceStatus::Unknown;
        result.waivers.clear();
    }
    Ok(CheckedComparisonConclusion {
        context: checked.context,
        subject_manifest: checked.subject_manifest_digest,
        cohort: checked.cohort.clone(),
        result,
        unestablished,
        relations,
        assessments,
        missing_occurrences,
        universe,
    })
}

fn target_evaluation(
    context: Sha256Digest,
    occurrences: &[&ParticipantAssessment],
) -> TargetEvaluation {
    let conformance = if occurrences
        .iter()
        .any(|value| value.status() == TargetConformance::Nonconformant)
    {
        TargetConformance::Nonconformant
    } else if occurrences
        .iter()
        .any(|value| value.status() == TargetConformance::ConditionallyConformant)
    {
        TargetConformance::ConditionallyConformant
    } else {
        TargetConformance::Conformant
    };
    TargetEvaluation {
        context_digest: Some(context),
        conformance: Some(conformance),
        waivers: occurrences
            .iter()
            .flat_map(|assessment| assessment.waivers().iter().cloned())
            .collect(),
    }
}

fn same_scenario(checked: &CheckedComparisonOutcome, key: &ObligationKey) -> bool {
    matches!(&key.subject, ScopeSubject::Scenario(scope)
        if scope.scenario().id() == checked.scenario.id()
            && scope.scenario().revision() == checked.scenario.revision()
            && scope.participants() == checked.scenario.participants())
}

fn matches_scope(
    checked: &CheckedComparisonOutcome,
    prepared: &PreparedObligationIdentities,
    actors: &BTreeMap<&ScenarioSubject, Vec<&SubjectAssignment>>,
    key: &ObligationKey,
    target: &TargetId,
    subject: &SubjectAssignment,
    decision: &FacetDecision,
) -> bool {
    let Some(selection) = decision.selection() else {
        return false;
    };
    let context = selection.context();
    if !selection.campaign_selected()
        || prepared
            .identities()
            .get(key)
            .map(|identity| identity.digest())
            != Some(context.identity)
        || !selection
            .expectations()
            .values()
            .all(|coverage| prepared.matches_coverage_subjects(coverage, context.subjects.as_ref()))
    {
        return false;
    }
    match &key.subject {
        ScopeSubject::Target(_) => {
            matches_target(subject, &context.subject)
                && !selection.observed().is_empty()
                && selection.observed().values().flatten().all(|evidence| {
                    decision.verification().iter().any(|assessment| {
                        assessment.binding().object == VerificationObject::Evidence(*evidence)
                            && assessment.binding().subject == context.subject
                            && assessment.source_content().is_some()
                            && assessment.source_content() == subject.source_content()
                    })
                })
        }
        ScopeSubject::Scenario(_) if same_scenario(checked, key) => context
            .subjects
            .as_ref()
            .is_some_and(|subjects| subjects.subjects == checked.matched),
        ScopeSubject::Scenario(_) => context
            .subjects
            .as_ref()
            .is_some_and(|group| matches_scenario_prerequisite(checked, group)),
        ScopeSubject::CheckedProvider(_) => context
            .subjects
            .as_ref()
            .is_some_and(|group| matches_provider_prerequisite(actors, target, subject, group)),
        ScopeSubject::Provider(_) | ScopeSubject::TargetSet(_) => false,
    }
}

fn matches_scenario_prerequisite(
    checked: &CheckedComparisonOutcome,
    group: &CoverageSubjectManifest,
) -> bool {
    group
        .participants
        .is_subset(checked.scenario.participants())
        && group
            .subjects
            .assignments()
            .iter()
            .all(|subject| checked.matched.assignments().binary_search(subject).is_ok())
}

fn matches_provider_prerequisite(
    approved: &BTreeMap<&ScenarioSubject, Vec<&SubjectAssignment>>,
    target: &TargetId,
    primary: &SubjectAssignment,
    group: &CoverageSubjectManifest,
) -> bool {
    let assignments: BTreeMap<_, _> = group
        .subjects
        .assignments()
        .iter()
        .map(|assignment| (assignment.occurrence(), assignment))
        .collect();
    group.participants.iter().all(|actor| {
        assignments.get(actor.occurrence()).is_some_and(|actual| {
            approved
                .get(actor.subject())
                .is_some_and(|expected| match actor.subject() {
                    ScenarioSubject::Target(id) if id == target => {
                        same_implementation(primary, actual)
                    }
                    ScenarioSubject::Target(_) => expected
                        .iter()
                        .any(|value| same_implementation(value, actual)),
                    ScenarioSubject::Provider(_) => expected
                        .iter()
                        .all(|value| same_implementation(value, actual)),
                })
        })
    })
}

fn same_implementation(expected: &SubjectAssignment, actual: &SubjectAssignment) -> bool {
    expected.repository() == actual.repository()
        && expected.source_commit() == actual.source_commit()
        && expected.source_content() == actual.source_content()
        && expected.build_id() == actual.build_id()
        && expected.artifact_digest() == actual.artifact_digest()
        && expected.target_configuration() == actual.target_configuration()
        && expected.provider_configuration() == actual.provider_configuration()
}

fn matches_target(expected: &SubjectAssignment, observed: &EvidenceSubject) -> bool {
    expected.repository() == observed.repository()
        && expected.source_commit() == observed.source_commit()
        && expected.build_id() == observed.build_id()
        && expected.artifact_digest() == observed.artifact_digest()
        && expected
            .target_configuration()
            .map(|configuration| configuration.as_digest())
            == Some(observed.target_configuration_digest())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{
        ProviderConfigurationDigest, ProviderId, RoleId, ScenarioParticipant, SubjectManifest,
        TargetConfigurationDigest,
    };
    use std::error::Error;

    #[test]
    fn provider_prerequisite_binds_each_repeated_targets_exact_build() -> Result<(), Box<dyn Error>>
    {
        let target = TargetId::new("desktop")?;
        let target_actor = ScenarioSubject::Target(target.clone());
        let provider_actor = ScenarioSubject::Provider(ProviderId::new("provider.mail")?);
        let on = OccurrenceId::new("on")?;
        let off = OccurrenceId::new("off")?;
        let service = OccurrenceId::new("service")?;
        let repository: eqm_domain::RepositoryIdentity =
            "https://example.com/team/project".parse()?;
        let commit: eqm_domain::SourceCommit = "a".repeat(40).parse()?;
        let assignment = |occurrence, build: &str, provider: bool| {
            SubjectAssignment::new(
                occurrence,
                repository.clone(),
                commit.clone(),
                Some(Sha256Digest::hash_content(build.as_bytes())),
                (!provider).then(|| TargetConfigurationDigest::hash_content(b"desktop config")),
                provider.then(|| ProviderConfigurationDigest::hash_content(b"provider config")),
                Some(SelectorText::new(build)?),
                Some(Sha256Digest::hash_content(build.as_bytes())),
            )
            .map_err(Box::<dyn Error>::from)
        };
        let first = assignment(on.clone(), "build.first", false)?;
        let second = assignment(off.clone(), "build.second", false)?;
        let backend = assignment(service.clone(), "build.mail", true)?;
        let approved = BTreeMap::from([
            (&target_actor, vec![&first, &second]),
            (&provider_actor, vec![&backend]),
        ]);
        let group = |subject: &SubjectAssignment| {
            Ok::<_, Box<dyn Error>>(CoverageSubjectManifest {
                participants: BTreeSet::from([
                    ScenarioParticipant::new(
                        subject.occurrence().clone(),
                        RoleId::new("consumer")?,
                        target_actor.clone(),
                    ),
                    ScenarioParticipant::new(
                        service.clone(),
                        RoleId::new("service")?,
                        provider_actor.clone(),
                    ),
                ]),
                subjects: SubjectManifest::new(
                    SelectorText::new("provider.subjects")?,
                    Revision::new(1)?,
                    vec![subject.clone(), backend.clone()],
                )?,
            })
        };
        assert!(matches_provider_prerequisite(
            &approved,
            &target,
            &first,
            &group(&first)?
        ));
        assert!(matches_provider_prerequisite(
            &approved,
            &target,
            &second,
            &group(&second)?
        ));
        assert!(!matches_provider_prerequisite(
            &approved,
            &target,
            &second,
            &group(&first)?
        ));
        let incomplete = BTreeMap::from([(&target_actor, vec![&first, &second])]);
        assert!(!matches_provider_prerequisite(
            &incomplete,
            &target,
            &first,
            &group(&first)?
        ));
        Ok(())
    }
}
