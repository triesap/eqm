//! Unoptimized reference assembly over frozen test inputs.
//!
//! The facet primitives remain canonical. This reference walks the entire
//! universe and independently builds each participant denominator and result.
//! No production path can substitute this aggregation for the owning evaluator.

use eqm_domain::{
    ExpectedSelectionSource, SemanticEvidenceDigest, Sha256Digest, TargetId,
    TrustConfigurationDigest, UtcInstant, WaiverId,
};
use eqm_engine::{
    CampaignRetryReport, CampaignSelectionReport, CampaignSelectionState, CompleteCoverageMismatch,
    CompleteParticipantConformance, ConformanceError, EvidenceDeliveryReference, FacetDecision,
    FacetEvidence, FacetStatus, ImmutableEvidenceAttempt, ObligationKey, PreciseParticipantFacet,
    RequiredUniverse, ScopeSubject, TargetConformance, TruthValue, UnresolvedCoordinate,
    UnresolvedReason, WaiverFacetFacts, WaiverRequest, evaluate_precise_facet_decision,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ReferenceEvaluation {
    pub(super) decisions: BTreeMap<ObligationKey, FacetDecision>,
    pub(super) targets: BTreeMap<TargetId, ReferenceTarget>,
    pub(super) unresolved: BTreeSet<UnresolvedCoordinate>,
    pub(super) campaigns: BTreeMap<ObligationKey, ReferenceCampaign>,
}

type AttemptDeliveries = BTreeMap<
    ImmutableEvidenceAttempt,
    BTreeMap<SemanticEvidenceDigest, BTreeSet<EvidenceDeliveryReference>>,
>;

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ReferenceCampaign {
    pub(super) state: CampaignSelectionState,
    pub(super) interpreted: bool,
    pub(super) sources: BTreeMap<ExpectedSelectionSource, AuditedSource>,
    pub(super) selected_units: Option<BTreeSet<eqm_engine::LogicalObservationUnit>>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct AuditedSource {
    pub(super) deliveries: AttemptDeliveries,
    pub(super) rejected: BTreeMap<Sha256Digest, BTreeSet<CompleteCoverageMismatch>>,
}

impl ReferenceCampaign {
    fn capture(report: &CampaignSelectionReport<'_>, interpreted: bool) -> Self {
        let sources = report
            .audit()
            .matching()
            .iter()
            .map(|(source, matched)| {
                let deliveries = matched
                    .normalized()
                    .attempts()
                    .iter()
                    .map(|(attempt, data)| {
                        (
                            attempt.clone(),
                            data.assertions()
                                .iter()
                                .map(|(id, assertion)| (*id, assertion.deliveries().clone()))
                                .collect(),
                        )
                    })
                    .collect();
                (
                    source.clone(),
                    AuditedSource {
                        deliveries,
                        rejected: matched.rejected().clone(),
                    },
                )
            })
            .collect();
        Self {
            state: report.state().clone(),
            interpreted,
            sources,
            selected_units: report
                .history()
                .map(|history| history.constraints().observations().units().clone()),
        }
    }
}

fn evidence_history<'a, 'input>(
    evidence: FacetEvidence<'a, 'input>,
) -> &'a CampaignRetryReport<'input> {
    match evidence {
        FacetEvidence::Executable(report) => report.history(),
        FacetEvidence::ManualReview(report) => report.history(),
        FacetEvidence::Reference(report) => report.history(),
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ReferenceTarget {
    pub(super) status: TargetConformance,
    pub(super) required: BTreeSet<ObligationKey>,
    pub(super) missing: BTreeSet<ObligationKey>,
    pub(super) unresolved: BTreeSet<UnresolvedCoordinate>,
    pub(super) waivers: BTreeSet<WaiverId>,
}

pub(super) fn evaluate<'a, 'input: 'a>(
    universe: &RequiredUniverse,
    at: UtcInstant,
    trust: TrustConfigurationDigest,
    inputs: impl IntoIterator<Item = (ObligationKey, PreciseParticipantFacet<'a, 'input>)>,
) -> Result<ReferenceEvaluation, ConformanceError> {
    let mut available = BTreeMap::new();
    for (key, input) in inputs {
        if !universe.coordinates().contains(&key) || available.insert(key, input).is_some() {
            return Err(ConformanceError::UnexpectedCoordinate);
        }
    }
    let mut decisions = BTreeMap::new();
    let mut campaigns = BTreeMap::new();
    for coordinate in universe.coordinates() {
        let Some(prepared) = available.get(coordinate) else {
            continue;
        };
        if prepared.facts.context.coordinate != *coordinate
            || prepared.expected.coordinate != *coordinate
            || prepared.verification.evaluated_at != at
            || prepared.verification.configuration != trust
        {
            return Err(ConformanceError::ForeignEvaluationContext);
        }
        let mut facts = prepared.facts.input.clone();
        if facts.applicability == TruthValue::False {
            // A coordinate already in the required denominator cannot be
            // excluded by reporting different applicability after derivation.
            facts.applicability = TruthValue::Unknown;
            facts.context_valid = false;
        }
        let selected = prepared.evidence.filter(|evidence| {
            prepared
                .campaign
                .filter(|report| report.matches_universe(universe))
                .and_then(CampaignSelectionReport::history)
                == Some(evidence_history(*evidence))
        });
        let decision = evaluate_precise_facet_decision(
            WaiverFacetFacts {
                context: prepared.facts.context,
                input: &facts,
            },
            &WaiverRequest {
                universe,
                context: prepared.expected,
                evaluated_on: at.calendar_date(),
                controls: prepared.controls,
            },
            prepared.waivers,
            selected,
            prepared.verification,
        );
        if let Some(campaign) = prepared.campaign {
            let interpreted = decision.selection().is_some();
            campaigns.insert(
                coordinate.clone(),
                ReferenceCampaign::capture(campaign, interpreted),
            );
        }
        decisions.insert(coordinate.clone(), decision);
    }
    let targets = universe
        .policy()
        .required_targets()
        .iter()
        .map(|target| {
            (
                target.clone(),
                evaluate_target(universe, &decisions, target),
            )
        })
        .collect();
    Ok(ReferenceEvaluation {
        decisions,
        targets,
        unresolved: universe.unresolved().clone(),
        campaigns,
    })
}

fn includes(scope: &ScopeSubject, target: &TargetId) -> bool {
    match scope {
        ScopeSubject::Target(member) => target == member,
        ScopeSubject::Scenario(scene) => scene.selected_targets().contains(target),
        ScopeSubject::CheckedProvider(provider) => {
            provider.dependers().contains(target)
                && matches!(
                    provider.participation().get(target),
                    Some(TruthValue::True | TruthValue::Unknown)
                )
        }
        ScopeSubject::TargetSet(members) => members.contains(target),
        ScopeSubject::Provider(_) => false,
    }
}

fn evaluate_target(
    universe: &RequiredUniverse,
    decisions: &BTreeMap<ObligationKey, FacetDecision>,
    target: &TargetId,
) -> ReferenceTarget {
    let mut result = ReferenceTarget {
        status: TargetConformance::Conformant,
        required: BTreeSet::new(),
        missing: BTreeSet::new(),
        unresolved: BTreeSet::new(),
        waivers: BTreeSet::new(),
    };
    for key in universe.coordinates() {
        if !includes(&key.subject, target) {
            continue;
        }
        result.required.insert(key.clone());
        match decisions.get(key) {
            Some(decision) => {
                match decision.status() {
                    FacetStatus::Satisfied | FacetStatus::NotApplicable => {}
                    FacetStatus::Waived => {
                        if result.status == TargetConformance::Conformant {
                            result.status = TargetConformance::ConditionallyConformant;
                        }
                    }
                    FacetStatus::Failed
                    | FacetStatus::Stale
                    | FacetStatus::Missing
                    | FacetStatus::Unstable
                    | FacetStatus::Unknown => {
                        result.status = TargetConformance::Nonconformant;
                    }
                }
                if let Some(id) = decision
                    .waiver()
                    .and_then(|report| report.contributing.as_ref())
                {
                    result.waivers.insert(id.clone());
                }
            }
            None => {
                result.missing.insert(key.clone());
                result.status = TargetConformance::Nonconformant;
            }
        }
    }
    for scope in universe.unresolved() {
        if scope.reason == UnresolvedReason::MissingScopeAuthority
            || scope
                .subject
                .as_ref()
                .is_none_or(|scope| includes(scope, target))
        {
            result.unresolved.insert(scope.clone());
            if matches!(
                scope.reason,
                UnresolvedReason::MissingScopeAuthority
                    | UnresolvedReason::UnknownApplicability
                    | UnresolvedReason::UnknownParticipation
            ) {
                result.status = TargetConformance::Nonconformant;
            }
        }
    }
    result
}

pub(super) fn assert_matches(
    reference: &ReferenceEvaluation,
    actual: &CompleteParticipantConformance,
) {
    assert_eq!(
        reference.unresolved,
        *actual.resolution().universe().unresolved()
    );
    assert_eq!(
        reference.decisions.len(),
        actual.resolution().decisions().len()
    );
    for (coordinate, expected) in &reference.decisions {
        let actual = &actual.resolution().decisions()[coordinate];
        assert_eq!(expected.status(), actual.status(), "{coordinate:?}");
        assert_eq!(
            expected.provisional(),
            actual.provisional(),
            "{coordinate:?}"
        );
        assert_eq!(expected.reasons(), actual.reasons(), "{coordinate:?}");
        assert_eq!(
            expected.verification(),
            actual.verification(),
            "{coordinate:?}"
        );
        assert_eq!(expected.waiver(), actual.waiver(), "{coordinate:?}");
        assert_eq!(
            expected.selection().map(|value| (
                value.context(),
                value.expectations(),
                value.attempts(),
                value.observed()
            )),
            actual.selection().map(|value| (
                value.context(),
                value.expectations(),
                value.attempts(),
                value.observed()
            )),
            "{coordinate:?}",
        );
        assert_eq!(
            reference
                .campaigns
                .get(coordinate)
                .is_some_and(|campaign| campaign.interpreted),
            actual
                .selection()
                .is_some_and(|selection| selection.campaign_selected()),
            "{coordinate:?}",
        );
    }
    assert_eq!(reference.targets.len(), actual.targets().len());
    for (target, expected) in &reference.targets {
        let actual = &actual.targets()[target];
        assert_eq!(expected.status, actual.status(), "{target}");
        assert_eq!(expected.required, *actual.required(), "{target}");
        assert_eq!(expected.missing, *actual.missing(), "{target}");
        assert_eq!(expected.unresolved, *actual.unresolved(), "{target}");
        assert_eq!(expected.waivers, *actual.waivers(), "{target}");
    }
}

#[test]
fn frozen_campaign_lifecycle_matches_literal_reference_outcomes()
-> Result<(), Box<dyn std::error::Error>> {
    use super::{complete_reference_scenario, coverage_assertion, passing_facet_input};
    use eqm_domain::{
        AttemptId, AttemptOutcome, DurationMillis, EvidenceLineage, EvidenceLineageParts,
        ExpectedSelectionManifest, LogicalCaseId, RawObjectDigest, SemanticEvidenceDigest,
        TrustLevel,
    };
    use eqm_engine::{
        CampaignPolicy, CoverageStatus, EvidenceNormalizationCandidate, FacetEvaluationInput,
        FacetVerification, FreshnessStatus, VerificationCheck, VerificationDimension,
        VerificationFacts, assess_authorized_campaign, assess_executable_selections,
        bind_expected_selections, evaluate_precise_participants, required_evidence_verification,
    };

    let (_root, fixture, universe) = complete_reference_scenario()?;
    let key = &fixture.expected.coordinate;
    assert_eq!(universe.coordinates(), &BTreeSet::from([key.clone()]));
    let first_case = fixture.lineage.logical_case().clone();
    let second_case = LogicalCaseId::new("fixture.second_case")?;
    let make_lineage = |logical_case, attempt| {
        EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(fixture.lineage.plan().clone()),
            campaign: Some(fixture.lineage.campaign().clone()),
            run: Some(fixture.lineage.run().clone()),
            logical_case: Some(logical_case),
            attempt: Some(attempt),
        })
    };
    let second = make_lineage(second_case.clone(), fixture.lineage.attempt().clone())?;
    let retry = make_lineage(first_case.clone(), AttemptId::new("fixture.retry")?)?;
    let mut expectation = fixture.expected.clone();
    let selection = &expectation.selection;
    expectation.selection = ExpectedSelectionManifest::new(
        selection.source().clone(),
        selection.kind(),
        selection.count_unit(),
        vec![first_case, second_case],
        vec![],
        false,
    )?;
    let expected = std::slice::from_ref(&expectation);
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![expectation.selection.clone()])]),
    )?;
    let policy = CampaignPolicy {
        coordinate: key.clone(),
        identity: expectation.identity,
        origin: universe.authority_origin(),
        plan: fixture.lineage.plan().clone(),
        eligible: BTreeSet::from([fixture.lineage.campaign().clone()]),
        supersessions: BTreeSet::new(),
    };
    let scope = eqm_engine::WaiverContext {
        coordinate: key.clone(),
        identity: expectation.identity,
        subject: expectation.structural.subject.clone(),
        target: expectation.structural.target.clone(),
        subjects: expectation.subjects.clone(),
    };
    let first = fixture.candidate();
    let pass_identity = SemanticEvidenceDigest::hash_content(b"second logical case passed");
    let failure_identity = SemanticEvidenceDigest::hash_content(b"one logical case failed");
    let second_pass = coverage_assertion(&expectation, pass_identity, AttemptOutcome::Passed)?;
    let failure = coverage_assertion(&expectation, failure_identity, AttemptOutcome::Failed)?;
    let delivered = |assertion, lineage, identity, raw| eqm_engine::CompleteEvidenceCandidate {
        delivery: EvidenceNormalizationCandidate {
            result: assertion,
            lineage,
            semantic_identity: identity,
            raw_identity: raw,
            ..first.delivery
        },
        ..first
    };
    let pass = delivered(
        &second_pass,
        &second,
        pass_identity,
        RawObjectDigest::hash_content(b"second passed bytes"),
    );
    let fail = delivered(
        &failure,
        &second,
        failure_identity,
        RawObjectDigest::hash_content(b"second failed bytes"),
    );
    let retry_failure = delivered(
        &failure,
        &retry,
        failure_identity,
        RawObjectDigest::hash_content(b"retry failed bytes"),
    );
    let conflict = delivered(
        &failure,
        &fixture.lineage,
        failure_identity,
        RawObjectDigest::hash_content(b"conflicting first bytes"),
    );
    let clock: UtcInstant = "2026-01-02T03:00:02Z".parse()?;
    let later: UtcInstant = "2026-08-15T00:00:00Z".parse()?;
    let configuration = TrustConfigurationDigest::hash_content(b"golden trust configuration");
    let future_skew = Some(DurationMillis::new(1)?);

    let indexes = eqm_engine::AffectedIndexes {
        all_units: BTreeSet::from([key.unit.clone()]),
        all_obligations: universe.coordinates().clone(),
        target_units: BTreeMap::from([(
            fixture.expected.structural.target.clone(),
            BTreeSet::from([key.unit.clone()]),
        )]),
        ..eqm_engine::AffectedIndexes::default()
    };
    let affected = eqm_engine::analyze_affected_set(
        &indexes,
        &BTreeSet::from([eqm_engine::ChangedFile {
            path: "fixture/partially_indexed_input".into(),
            target: Some(fixture.expected.structural.target.clone()),
        }]),
        &[],
    );
    assert!(affected.conservative);
    assert_eq!(affected.obligations, *universe.coordinates());
    assert!(
        affected
            .fallback_reasons
            .contains(&eqm_engine::AffectedFallbackReason::IncompleteObligationIndex)
    );

    for (label, mut deliveries, at, authorized, effective_trust, golden) in [
        (
            "complete",
            vec![first, pass],
            clock,
            true,
            Some(TrustLevel::SignedCi),
            FacetStatus::Satisfied,
        ),
        (
            "missing conjunct",
            vec![first],
            clock,
            true,
            Some(TrustLevel::SignedCi),
            FacetStatus::Missing,
        ),
        (
            "distinct case failed",
            vec![first, fail],
            clock,
            true,
            Some(TrustLevel::SignedCi),
            FacetStatus::Failed,
        ),
        (
            "same-case retry",
            vec![first, pass, retry_failure],
            clock,
            true,
            Some(TrustLevel::SignedCi),
            FacetStatus::Unstable,
        ),
        (
            "immutable conflict",
            vec![first, pass, conflict],
            clock,
            true,
            Some(TrustLevel::SignedCi),
            FacetStatus::Unknown,
        ),
        (
            "expired",
            vec![first, pass],
            later,
            true,
            Some(TrustLevel::SignedCi),
            FacetStatus::Stale,
        ),
        (
            "no current authority",
            vec![first, pass],
            clock,
            false,
            Some(TrustLevel::SignedCi),
            FacetStatus::Unknown,
        ),
        (
            "absent effective trust",
            vec![first, pass],
            clock,
            true,
            None,
            FacetStatus::Unknown,
        ),
    ] {
        let inspect = |deliveries: &[eqm_engine::CompleteEvidenceCandidate<'_>]| {
            let campaign = assess_authorized_campaign(
                &universe,
                expected,
                authorized.then_some(&policy),
                deliveries,
            )?;
            let history = campaign.history();
            let executable = history
                .map(|_| assess_executable_selections(&universe, expected, deliveries))
                .transpose()?;
            let checks = history
                .into_iter()
                .flat_map(|history| required_evidence_verification(history, configuration, at))
                .map(|binding| VerificationFacts {
                    binding,
                    checks: VerificationDimension::ALL
                        .into_iter()
                        .map(|dimension| (dimension, VerificationCheck::Passed))
                        .collect(),
                    effective_trust,
                    source_content: None,
                })
                .collect::<Vec<_>>();
            let verification = checks
                .iter()
                .map(|facts| (facts.binding.clone(), Some(facts)))
                .collect();
            let facets = FacetEvaluationInput {
                // The expired row carries the earlier positive freshness
                // input. The facet must rebind age to this evaluation clock.
                freshness: FreshnessStatus::Fresh,
                coverage: history.map_or(CoverageStatus::Unknown, |history| {
                    history.constraints().observations().status()
                }),
                ..passing_facet_input()
            };
            let precise = PreciseParticipantFacet {
                facts: WaiverFacetFacts {
                    context: &scope,
                    input: &facets,
                },
                expected: &scope,
                controls: None,
                waivers: &[],
                evidence: executable.as_ref().map(FacetEvidence::Executable),
                campaign: Some(&campaign),
                verification: FacetVerification {
                    evaluated_at: at,
                    configuration,
                    future_skew,
                    inputs: &verification,
                },
            };
            let reference = evaluate(&universe, at, configuration, [(key.clone(), precise)])?;
            let candidate_work = affected
                .obligations
                .iter()
                .cloned()
                .map(|coordinate| (coordinate, precise))
                .collect();
            let actual =
                evaluate_precise_participants(&universe, at, configuration, candidate_work)?;
            assert_matches(&reference, &actual);
            assert_eq!(reference.decisions[key].status(), golden, "{label}");
            let audited = &reference.campaigns[key];
            assert_eq!(audited.interpreted, authorized, "{label}");
            assert_eq!(
                audited.state,
                if authorized {
                    CampaignSelectionState::Selected(eqm_domain::ExpectedLineageAuthority::new(
                        fixture.lineage.plan().clone(),
                        fixture.lineage.campaign().clone(),
                    ))
                } else {
                    CampaignSelectionState::MissingAuthority
                },
                "{label}",
            );
            let audit = &audited.sources[expectation.selection.source()];
            assert!(
                audit
                    .deliveries
                    .values()
                    .flat_map(|assertions| assertions.keys())
                    .any(|digest| *digest == fixture.identity),
                "{label}"
            );
            assert_eq!(reference.targets.len(), 2);
            for target in reference.targets.values() {
                assert_eq!(target.required, BTreeSet::from([key.clone()]), "{label}");
                assert!(target.missing.is_empty(), "{label}");
                let status = if golden == FacetStatus::Satisfied {
                    TargetConformance::Conformant
                } else {
                    TargetConformance::Nonconformant
                };
                assert_eq!(target.status, status, "{label}");
            }
            Ok::<_, Box<dyn std::error::Error>>(reference)
        };
        let initial = inspect(&deliveries)?;
        deliveries.reverse();
        assert_eq!(initial, inspect(&deliveries)?, "{label}");
        let mut seed = 0x4551_4d31_8931_u64;
        for round in 0..12 {
            // Preserve the fixed scenario's semantics while introducing a
            // reproducible duplicate envelope and a different delivery order.
            let pick = |seed: &mut u64, limit: usize| {
                *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (*seed % limit as u64) as usize
            };
            let mut sampled = deliveries.clone();
            let duplicate = deliveries[pick(&mut seed, deliveries.len())];
            sampled.push(duplicate);
            let reference = inspect(&sampled)?;
            for position in (1..sampled.len()).rev() {
                sampled.swap(position, pick(&mut seed, position + 1));
            }
            assert_eq!(
                reference,
                inspect(&sampled)?,
                "{label}, bounded sample {round}"
            );
        }
    }
    Ok(())
}
