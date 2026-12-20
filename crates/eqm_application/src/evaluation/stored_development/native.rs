//! Read-only development evaluation of retained local acquisition results.

use super::{StoredDevelopmentEvaluation, local_acquisition_profiles};
use crate::acquisition_preview::digest_executable;
use crate::source::inspect_development_identity;
use crate::storage::sqlite::{LocalAcquisition, ReadOnlyEvidenceIndex};
use crate::{PreparedObligations, PreparedSession};
use eqm_domain::{
    AttemptAggregate, AttemptOutcome, Binding, DurationMillis, EvidenceSelector,
    EvidenceSpecification, PositiveCount, RepositoryIdentity, RunnerId, RunnerProgram,
    Sha256Digest, SourceCommit, TrustLevel, aggregate_terminal_attempts,
};
use eqm_engine::{
    CoverageStatus, EvidenceOutcome, FacetEvaluationInput, FreshnessLimits, FreshnessStatus,
    Obligation, ObservationAge, ScopeSubject, SelectedPolicyProfiles, SupportingCheck,
    TrustEvaluation, TruthValue, WaiverEvaluation, classify_observation_age,
};
use eqm_protocol::{EvidencePayloadDto, EvidenceResultDto, ProfileValueDto, ScopeSubjectDto};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;

struct Publication {
    receipt: LocalAcquisition,
    result: EvidenceResultDto,
    outcomes: Option<Vec<AttemptOutcome>>,
}

struct LocalResults {
    publications: BTreeMap<String, Vec<Publication>>,
    repository: RepositoryIdentity,
    commit: SourceCommit,
    profiles: Option<Vec<ProfileValueDto>>,
}

impl LocalResults {
    fn current_context(
        &self,
        result: &EvidenceResultDto,
        workspace: &str,
        runner: Option<&str>,
    ) -> bool {
        result.subject.repository == self.repository.as_str()
            && result.subject.source_commit == self.commit.as_str()
            && result.subject.target_configuration_digest == workspace
            && result.contract_digest == workspace
            && result.policy_digest == workspace
            && runner.is_some()
            && result.runner_digest.as_deref() == runner
            && self.profiles.as_deref() == Some(result.profile_values.as_slice())
    }
}

fn load_local_results(
    session: &PreparedSession,
    selection: &SelectedPolicyProfiles<'_>,
) -> Result<Option<LocalResults>, Box<dyn Error>> {
    let Some(store) = session.evidence_store()? else {
        return Ok(None);
    };
    let Some(mut index) = ReadOnlyEvidenceIndex::open(&store)? else {
        return Ok(None);
    };
    let records = index.local_acquisitions()?;
    if records.is_empty() {
        return Ok(None);
    }
    let root = session.repository_root();
    let git = Path::new("/usr/bin/git").canonicalize()?;
    let (repository, commit) = inspect_development_identity(root, &git)?;
    let mut remaining = eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES;
    let mut publications = BTreeMap::<_, Vec<_>>::new();
    for receipt in records {
        let result =
            eqm_runner::read_published_result_bounded(root, receipt.digest, &mut remaining)?;
        let outcomes = single_case_outcomes(&result)?;
        publications
            .entry(receipt.selection.clone())
            .or_default()
            .push(Publication {
                receipt,
                result,
                outcomes,
            });
    }
    Ok(Some(LocalResults {
        publications,
        repository,
        commit,
        profiles: local_acquisition_profiles(selection).ok(),
    }))
}

fn observe_runner(
    session: &PreparedSession,
    id: &RunnerId,
    remaining: &mut usize,
) -> Result<Option<String>, Box<dyn Error>> {
    let mut definitions = session
        .finalized()
        .graph()
        .runners()
        .values()
        .filter(|definition| definition.id() == id);
    let (Some(definition), None) = (definitions.next(), definitions.next()) else {
        return Ok(None);
    };
    let RunnerProgram::Repository(path) = definition.program() else {
        return Ok(None);
    };
    if !crate::host_execution::supports_native_local(definition) {
        return Ok(None);
    }
    let program = match digest_executable(session.repository_root(), path.as_str(), remaining) {
        Ok(value) => value,
        Err(error @ crate::acquisition_preview::AcquisitionPreviewError::ExecutableTooLarge) => {
            return Err(error.into());
        }
        Err(_) => return Ok(None),
    };
    Ok(
        eqm_runner::observed_local_runner_identity(definition, program)
            .map(|identity| identity.to_string()),
    )
}

pub(super) fn evaluate(
    session: &PreparedSession,
    prepared: &PreparedObligations<'_>,
) -> Result<StoredDevelopmentEvaluation, Box<dyn Error>> {
    if prepared.selection().mode() != eqm_engine::EvaluationMode::Development
        || !prepared.universe().matches_graph(session.finalized())
    {
        return Err(
            "stored development check requires its exact prepared development graph".into(),
        );
    }
    let results = load_local_results(session, prepared.selection())?;
    let mut runners = BTreeMap::<_, Option<String>>::new();
    let mut remaining = eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES;
    let graph = session.finalized().graph();
    let bindings: BTreeMap<_, _> = graph
        .bindings()
        .values()
        .map(|binding| ((binding.target(), binding.unit()), binding))
        .collect();
    let mut inputs = BTreeMap::new();
    let mut evidence = BTreeMap::new();
    let workspace = session.workspace_digest().to_string();
    let mut work = eqm_engine::MAX_COMPLETE_COVERAGE_WORK;
    for (coordinate, obligation) in &prepared.derivation().obligations {
        let binding = match &coordinate.subject {
            ScopeSubject::Target(target) => bindings.get(&(target, &coordinate.unit)).copied(),
            _ => None,
        };
        let mut facts = empty_facts();
        if let Some((results, binding)) = results.as_ref().zip(binding) {
            let mut observations = Vec::new();
            let mut references = BTreeSet::new();
            let mut campaigns = BTreeSet::new();
            work = work
                .checked_sub(binding.evidence().len())
                .ok_or("stored check work limit")?;
            for specification in binding.evidence().values().filter(|specification| {
                specification
                    .requirements()
                    .contains(&coordinate.requirement)
                    && specification.facets().contains(&coordinate.facet)
            }) {
                let selection = format!("{}:{}", binding.id(), specification.id());
                let candidates = results
                    .publications
                    .get(&selection)
                    .map_or(&[][..], Vec::as_slice);
                work = work
                    .checked_sub(candidates.len())
                    .ok_or("stored check work limit")?;
                let scoped: Vec<_> = candidates
                    .iter()
                    .filter(|candidate| {
                        matches_specification(results, binding, specification, candidate)
                    })
                    .collect();
                if let Some(id) = specification.runner().filter(|_| !scoped.is_empty())
                    && let std::collections::btree_map::Entry::Vacant(entry) =
                        runners.entry(id.clone())
                {
                    work = work
                        .checked_sub(graph.runners().len())
                        .ok_or("stored check work limit")?;
                    entry.insert(observe_runner(session, id, &mut remaining)?);
                }
                let runner = specification
                    .runner()
                    .and_then(|id| runners.get(id))
                    .and_then(Option::as_deref);
                let current: Vec<_> = scoped
                    .iter()
                    .copied()
                    .filter(|candidate| {
                        results.current_context(&candidate.result, &workspace, runner)
                    })
                    .collect();
                let observation = if current.is_empty() {
                    if candidates.is_empty() {
                        empty_facts()
                    } else if !scoped.is_empty() && runner.is_some() {
                        references.extend(scoped.iter().map(|candidate| candidate.receipt.digest));
                        // A previous graph, source or executable can explain a stale
                        // result, but its outcome cannot decide the current coordinate.
                        FacetEvaluationInput {
                            freshness: FreshnessStatus::Stale,
                            ..empty_facts()
                        }
                    } else {
                        references
                            .extend(candidates.iter().map(|candidate| candidate.receipt.digest));
                        unavailable_facts()
                    }
                } else {
                    references.extend(current.iter().map(|candidate| candidate.receipt.digest));
                    if let [candidate] = current.as_slice() {
                        campaigns.insert((&candidate.receipt.plan, &candidate.receipt.campaign));
                        assess_current_publication(session, specification, obligation, candidate)?
                    } else {
                        unavailable_facts()
                    }
                };
                observations.push(observation);
            }
            if campaigns.len() > 1 {
                facts = unavailable_facts();
            } else if !observations.is_empty() {
                facts = combine_observations(&observations);
            }
            if !references.is_empty() {
                evidence.insert(coordinate.clone(), references);
            }
        }
        inputs.insert(coordinate.clone(), facts);
    }
    Ok(StoredDevelopmentEvaluation {
        conformance: crate::evaluation::evaluate_prepared_participant_conformance(
            prepared, inputs,
        )?,
        evidence,
    })
}

fn empty_facts() -> FacetEvaluationInput {
    FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: CoverageStatus::Missing,
        outcome: EvidenceOutcome::Missing,
        freshness: FreshnessStatus::Fresh,
        trust: TrustEvaluation::Sufficient,
        structure: SupportingCheck::NotRequired,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    }
}

fn unavailable_facts() -> FacetEvaluationInput {
    FacetEvaluationInput {
        context_valid: false,
        coverage: CoverageStatus::Unknown,
        outcome: EvidenceOutcome::Unknown,
        freshness: FreshnessStatus::Unknown,
        trust: TrustEvaluation::Unknown,
        ..empty_facts()
    }
}

fn matches_specification(
    results: &LocalResults,
    binding: &Binding,
    specification: &EvidenceSpecification,
    candidate: &Publication,
) -> bool {
    let Some(EvidenceSelector::Test { test_id, .. }) = specification.selector() else {
        return false;
    };
    let record = &candidate.result;
    let selection = Sha256Digest::hash_content(candidate.receipt.selection.as_bytes()).to_string();
    candidate.receipt.complete
        && candidate.receipt.expected_cases == [test_id.as_str()]
        && record.target == binding.target().as_str()
        && record.unit == binding.unit().as_str()
        && matches!(&record.subject.scope, ScopeSubjectDto::Target { target } if target == &record.target)
        && record.subject.repository == results.repository.as_str()
        && record.subject.repository_id_digest
            == Sha256Digest::hash_content(results.repository.as_str().as_bytes()).to_string()
        && record.subject.build_id.is_none()
        && record.subject.artifact_digest.is_none()
        && record.evidence_spec_digest == selection
        && record.binding_digest == selection
        && record.requirements
            == specification
                .requirements()
                .iter()
                .map(ToString::to_string)
                .collect::<BTreeSet<_>>()
        && record.facets
            == specification
                .facets()
                .iter()
                .map(ToString::to_string)
                .collect::<BTreeSet<_>>()
        && results.profiles.as_deref() == Some(record.profile_values.as_slice())
        && record.kind == specification.kind().as_str()
        && candidate.outcomes.is_some()
        && record.claimed_trust == TrustLevel::UntrustedLocal.as_str()
        && record.adapter_digest.is_none()
        && record.runtime_facts_digest.is_none()
        && record.release_record_digest.is_none()
        && matches!(
            record.producer.as_str(),
            "producer://local/eqm/v1-development-unverified"
                | "producer://local/eqm/v1-development-dirty"
        )
}

fn assess_current_publication(
    session: &PreparedSession,
    specification: &EvidenceSpecification,
    obligation: &Obligation,
    candidate: &Publication,
) -> Result<FacetEvaluationInput, Box<dyn Error>> {
    let Some(outcomes) = &candidate.outcomes else {
        return Ok(unavailable_facts());
    };
    let maximum_age = specification
        .freshness()
        .map_or(obligation.strength.maximum_age, |age| {
            age.min(obligation.strength.maximum_age)
        });
    let freshness = match classify_observation_age(
        candidate.result.observed_at.parse()?,
        session.evaluation_time(),
        FreshnessLimits {
            maximum_age,
            future_skew: DurationMillis::ZERO,
        },
    ) {
        ObservationAge::WithinLimits => FreshnessStatus::Fresh,
        ObservationAge::TooOld => FreshnessStatus::Stale,
        ObservationAge::TooFarInFuture | ObservationAge::UnsupportedInstant => {
            FreshnessStatus::Unknown
        }
    };
    let minimum = specification
        .minimum_count()
        .unwrap_or(PositiveCount::ONE)
        .max(obligation.strength.minimum_count);
    let outcome = match aggregate_terminal_attempts(outcomes.iter().copied()) {
        AttemptAggregate::Satisfied if minimum == PositiveCount::ONE => EvidenceOutcome::Satisfied,
        AttemptAggregate::Satisfied | AttemptAggregate::Missing => EvidenceOutcome::Missing,
        AttemptAggregate::Failed => EvidenceOutcome::Failed,
        AttemptAggregate::Unstable => EvidenceOutcome::Unstable,
        AttemptAggregate::Unknown => EvidenceOutcome::Unknown,
    };
    Ok(FacetEvaluationInput {
        coverage: if minimum == PositiveCount::ONE {
            CoverageStatus::Covered
        } else {
            CoverageStatus::Missing
        },
        outcome,
        freshness,
        trust: if obligation.strength.minimum_trust == TrustLevel::UntrustedLocal {
            TrustEvaluation::Sufficient
        } else {
            TrustEvaluation::Insufficient
        },
        ..empty_facts()
    })
}

fn single_case_outcomes(
    result: &EvidenceResultDto,
) -> Result<Option<Vec<AttemptOutcome>>, Box<dyn Error>> {
    use eqm_domain::AttemptOutcome::{Failed, Filtered, Passed, Quarantined, Skipped};
    let EvidencePayloadDto::Test { execution } = &result.payload else {
        return Ok(None);
    };
    let counts = &execution.counts;
    if counts.selected != 1 {
        return Ok(None);
    }
    let outcomes: Vec<_> = execution
        .attempts
        .iter()
        .map(|attempt| attempt.outcome.parse())
        .collect::<Result<_, _>>()?;
    let consistent = [
        (Passed, counts.passed),
        (Failed, counts.failed),
        (Skipped, counts.skipped),
        (Filtered, counts.filtered),
        (Quarantined, counts.quarantined),
    ]
    .into_iter()
    .all(|(outcome, count)| outcomes.contains(&outcome) == (count != 0));
    Ok(consistent.then_some(outcomes))
}

fn combine_observations(observations: &[FacetEvaluationInput]) -> FacetEvaluationInput {
    let any_outcome = |outcome| observations.iter().any(|value| value.outcome == outcome);
    let any_age = |age| observations.iter().any(|value| value.freshness == age);
    let any_trust = |trust| observations.iter().any(|value| value.trust == trust);
    FacetEvaluationInput {
        context_valid: observations.iter().all(|value| value.context_valid),
        coverage: if observations
            .iter()
            .all(|value| value.coverage == CoverageStatus::Covered)
        {
            CoverageStatus::Covered
        } else {
            CoverageStatus::Missing
        },
        outcome: [
            EvidenceOutcome::Unknown,
            EvidenceOutcome::Unstable,
            EvidenceOutcome::Failed,
            EvidenceOutcome::Missing,
        ]
        .into_iter()
        .find(|outcome| any_outcome(*outcome))
        .unwrap_or(EvidenceOutcome::Satisfied),
        freshness: [FreshnessStatus::Unknown, FreshnessStatus::Stale]
            .into_iter()
            .find(|age| any_age(*age))
            .unwrap_or(FreshnessStatus::Fresh),
        trust: [TrustEvaluation::Unknown, TrustEvaluation::Insufficient]
            .into_iter()
            .find(|trust| any_trust(*trust))
            .unwrap_or(TrustEvaluation::Sufficient),
        ..empty_facts()
    }
}
