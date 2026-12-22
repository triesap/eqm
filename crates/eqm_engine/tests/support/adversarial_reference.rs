//! Adversarial cases through both complete evaluation assemblies.

use super::reference_evaluation::{self, ReferenceEvaluation};
use super::{
    CoverageFixture, complete_reference_fixture, complete_reference_scenario, coverage_assertion,
    passing_facet_input,
};
use eqm_domain::{
    AttemptId, AttemptOutcome, CampaignId, EvidenceKind, EvidenceLineage, EvidenceLineageParts,
    EvidenceResult, ExpectedSelectionManifest, FrozenSelectionAlternative, LogicalCaseId,
    RawObjectDigest, SemanticEvidenceDigest, Sha256Digest, SubjectAssignment, SubjectManifest,
    TrustConfigurationDigest, TrustLevel, UtcInstant,
};
use eqm_engine::{
    CampaignPolicy, CampaignSelectionReport, CompleteCoverageExpectation, CompleteCoverageMismatch,
    CompleteEvidenceCandidate, CoverageStatus, CoverageSubjectManifest,
    EvidenceNormalizationCandidate, FacetEvaluationInput, FacetEvidence, FacetStatus,
    FacetVerification, PreciseParticipantFacet, RequiredUniverse, TargetConformance,
    VerificationBinding, VerificationCheck, VerificationDimension, VerificationFacts,
    WaiverContext, WaiverFacetFacts, assess_authorized_campaign, assess_executable_selections,
    bind_expected_selections, evaluate_precise_participants, required_evidence_verification,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

fn campaign_policy(universe: &RequiredUniverse, fixture: &CoverageFixture) -> CampaignPolicy {
    CampaignPolicy {
        coordinate: fixture.expected.coordinate.clone(),
        identity: fixture.expected.identity,
        origin: universe.authority_origin(),
        plan: fixture.lineage.plan().clone(),
        eligible: BTreeSet::from([fixture.lineage.campaign().clone()]),
        supersessions: BTreeSet::new(),
    }
}

fn assess<'input>(
    universe: &RequiredUniverse,
    expected: &CompleteCoverageExpectation,
    campaign: &CampaignSelectionReport<'input>,
    evidence: Option<FacetEvidence<'_, 'input>>,
    evaluated_at: UtcInstant,
    independent: impl Fn(&VerificationBinding) -> Option<VerificationBinding>,
) -> Result<ReferenceEvaluation, Box<dyn Error>> {
    assess_with_facts(
        universe,
        expected,
        campaign,
        evidence,
        evaluated_at,
        independent,
        passing_facet_input(),
    )
}

fn assess_with_facts<'input>(
    universe: &RequiredUniverse,
    expected: &CompleteCoverageExpectation,
    campaign: &CampaignSelectionReport<'input>,
    evidence: Option<FacetEvidence<'_, 'input>>,
    evaluated_at: UtcInstant,
    independent: impl Fn(&VerificationBinding) -> Option<VerificationBinding>,
    facts: FacetEvaluationInput,
) -> Result<ReferenceEvaluation, Box<dyn Error>> {
    let configuration = TrustConfigurationDigest::hash_content(b"adversarial trust configuration");
    let checks = campaign
        .history()
        .into_iter()
        .flat_map(|history| required_evidence_verification(history, configuration, evaluated_at))
        .map(|binding| {
            let facts = independent(&binding).map(|actual| VerificationFacts {
                binding: actual,
                checks: VerificationDimension::ALL
                    .into_iter()
                    .map(|dimension| (dimension, VerificationCheck::Passed))
                    .collect(),
                effective_trust: Some(TrustLevel::SignedCi),
                source_content: None,
            });
            (binding, facts)
        })
        .collect::<Vec<_>>();
    let inputs = checks
        .iter()
        .map(|(binding, facts)| (binding.clone(), facts.as_ref()))
        .collect();
    let context = WaiverContext {
        coordinate: expected.coordinate.clone(),
        identity: expected.identity,
        subject: expected.structural.subject.clone(),
        target: expected.structural.target.clone(),
        subjects: expected.subjects.clone(),
    };
    let facets = FacetEvaluationInput {
        coverage: campaign
            .history()
            .map_or(CoverageStatus::Unknown, |history| {
                history.constraints().observations().status()
            }),
        ..facts
    };
    let request = PreciseParticipantFacet {
        facts: WaiverFacetFacts {
            context: &context,
            input: &facets,
        },
        expected: &context,
        controls: None,
        waivers: &[],
        evidence,
        campaign: Some(campaign),
        verification: FacetVerification {
            configuration,
            evaluated_at,
            future_skew: Some(eqm_domain::DurationMillis::new(1)?),
            inputs: &inputs,
        },
    };
    let coordinate = expected.coordinate.clone();
    let reference = reference_evaluation::evaluate(
        universe,
        evaluated_at,
        configuration,
        [(coordinate.clone(), request)],
    )?;
    let production = evaluate_precise_participants(
        universe,
        evaluated_at,
        configuration,
        BTreeMap::from([(coordinate, request)]),
    )?;
    reference_evaluation::assert_matches(&reference, &production);
    Ok(reference)
}

fn deliver<'a>(
    primary: CompleteEvidenceCandidate<'a>,
    result: &'a EvidenceResult,
    lineage: &'a EvidenceLineage,
    semantic: SemanticEvidenceDigest,
    original: &[u8],
) -> CompleteEvidenceCandidate<'a> {
    CompleteEvidenceCandidate {
        delivery: EvidenceNormalizationCandidate {
            result,
            lineage,
            semantic_identity: semantic,
            raw_identity: RawObjectDigest::hash_content(original),
            ..primary.delivery
        },
        ..primary
    }
}

fn substitute_artifact(
    group: &CoverageSubjectManifest,
) -> Result<CoverageSubjectManifest, Box<dyn Error>> {
    let mut subjects = group.subjects.assignments().to_vec();
    let subject = subjects.last_mut().ok_or("group assignment")?;
    *subject = SubjectAssignment::new(
        subject.occurrence().clone(),
        subject.repository().clone(),
        subject.source_commit().clone(),
        subject.source_content(),
        subject.target_configuration(),
        subject.provider_configuration(),
        subject.build_id().cloned(),
        Some(Sha256Digest::hash_content(b"foreign secondary artifact")),
    )?;
    Ok(CoverageSubjectManifest {
        participants: group.participants.clone(),
        subjects: SubjectManifest::new(
            group.subjects.id().clone(),
            group.subjects.revision(),
            subjects,
        )?,
    })
}

#[test]
fn adversarial_campaign_preserves_case_credit_and_rejected_history() -> Result<(), Box<dyn Error>> {
    let (_root, fixture, universe) = complete_reference_scenario()?;
    let key = &fixture.expected.coordinate;
    let second_case = LogicalCaseId::new("fixture.second")?;
    let alternate_case = LogicalCaseId::new("fixture.alternate")?;
    let mut expected = fixture.expected.clone();
    let original = &fixture.expected.selection;
    expected.selection = ExpectedSelectionManifest::new(
        original.source().clone(),
        original.kind(),
        original.count_unit(),
        vec![fixture.lineage.logical_case().clone()],
        vec![FrozenSelectionAlternative::new(
            LogicalCaseId::new("fixture.choice")?,
            vec![
                (
                    LogicalCaseId::new("option.selected")?,
                    vec![second_case.clone()],
                ),
                (
                    LogicalCaseId::new("option.unselected")?,
                    vec![alternate_case.clone()],
                ),
            ],
            LogicalCaseId::new("option.selected")?,
        )?],
        false,
    )?;
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![expected.selection.clone()])]),
    )?;
    let primary = fixture.candidate();
    let lineage = |case, attempt| {
        EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(fixture.lineage.plan().clone()),
            campaign: Some(fixture.lineage.campaign().clone()),
            run: Some(fixture.lineage.run().clone()),
            logical_case: Some(case),
            attempt: Some(attempt),
        })
    };
    let alternate = lineage(alternate_case, fixture.lineage.attempt().clone())?;
    let second = lineage(second_case, fixture.lineage.attempt().clone())?;
    let retry = lineage(
        fixture.lineage.logical_case().clone(),
        AttemptId::new("fixture.failing_retry")?,
    )?;
    let pass_id = SemanticEvidenceDigest::hash_content(b"adversarial second pass");
    let fail_id = SemanticEvidenceDigest::hash_content(b"adversarial failure");
    let passing = coverage_assertion(&expected, pass_id, AttemptOutcome::Passed)?;
    let failing = coverage_assertion(&expected, fail_id, AttemptOutcome::Failed)?;
    let alternate_id = SemanticEvidenceDigest::hash_content(b"unselected passing alternative");
    let earlier_id = SemanticEvidenceDigest::hash_content(b"superseded passing case");
    let alternate_pass = coverage_assertion(&expected, alternate_id, AttemptOutcome::Passed)?;
    let earlier_pass = coverage_assertion(&expected, earlier_id, AttemptOutcome::Passed)?;
    let earlier_campaign = CampaignId::new("fixture.superseded")?;
    let earlier_lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(second.plan().clone()),
        campaign: Some(earlier_campaign.clone()),
        run: Some(second.run().clone()),
        logical_case: Some(second.logical_case().clone()),
        attempt: Some(second.attempt().clone()),
    })?;
    let earlier = deliver(
        primary,
        &earlier_pass,
        &earlier_lineage,
        earlier_id,
        b"superseded pass bytes",
    );
    let unselected = deliver(
        primary,
        &alternate_pass,
        &alternate,
        alternate_id,
        b"unselected pass bytes",
    );
    let present = deliver(
        primary,
        &passing,
        &second,
        pass_id,
        b"passing second case bytes",
    );
    let copy = deliver(
        primary,
        &fixture.result,
        &fixture.lineage,
        fixture.identity,
        b"another transport of first case",
    );
    let clash = deliver(
        primary,
        &failing,
        &fixture.lineage,
        fail_id,
        b"same-attempt contradiction",
    );
    let failing_retry = deliver(primary, &failing, &retry, fail_id, b"separate retry");
    let foreign_group =
        substitute_artifact(expected.subjects.as_ref().ok_or("scenario manifest")?)?;
    let foreign = CompleteEvidenceCandidate {
        subjects: Some(&foreign_group),
        ..clash
    };
    let mut policy = campaign_policy(&universe, &fixture);
    policy.eligible.insert(earlier_campaign.clone());
    policy
        .supersessions
        .insert((earlier_campaign, fixture.lineage.campaign().clone()));
    let at = fixture.result.observed_at();
    let expectations = std::slice::from_ref(&expected);
    for (name, mut deliveries, status, units, rejected) in [
        (
            "complete",
            vec![primary, present],
            FacetStatus::Satisfied,
            2,
            false,
        ),
        (
            "duplicate",
            vec![primary, primary, copy, present],
            FacetStatus::Satisfied,
            2,
            false,
        ),
        (
            "foreign contradiction",
            vec![primary, present, foreign, foreign],
            FacetStatus::Satisfied,
            2,
            true,
        ),
        (
            "conflict",
            vec![primary, present, clash],
            FacetStatus::Unknown,
            1,
            false,
        ),
        (
            "retry",
            vec![primary, present, failing_retry],
            FacetStatus::Unstable,
            2,
            false,
        ),
        (
            "deleted first",
            vec![present],
            FacetStatus::Missing,
            1,
            false,
        ),
        (
            "deleted second",
            vec![primary, copy, primary],
            FacetStatus::Missing,
            1,
            false,
        ),
        ("deleted both", vec![], FacetStatus::Missing, 0, false),
        (
            "unselected alternative",
            vec![primary, unselected],
            FacetStatus::Missing,
            1,
            false,
        ),
        (
            "superseded campaign",
            vec![primary, earlier],
            FacetStatus::Missing,
            1,
            false,
        ),
    ] {
        let run = |deliveries: &[CompleteEvidenceCandidate<'_>]| {
            let campaign =
                assess_authorized_campaign(&universe, expectations, Some(&policy), deliveries)?;
            let executable = assess_executable_selections(&universe, expectations, deliveries)?;
            assess(
                &universe,
                &expected,
                &campaign,
                Some(FacetEvidence::Executable(&executable)),
                at,
                |binding| Some(binding.clone()),
            )
        };
        let reference = run(&deliveries)?;
        assert_eq!(reference.decisions[key].status(), status, "{name}");
        let campaign = &reference.campaigns[key];
        assert_eq!(
            campaign
                .selected_units
                .as_ref()
                .ok_or("selected campaign units")?
                .len(),
            units,
            "{name}"
        );
        let audit = &campaign.sources[expected.selection.source()];
        assert_eq!(
            audit.rejected.get(&fail_id.as_digest()).is_some_and(|reasons| reasons.contains(&CompleteCoverageMismatch::SubjectManifest)),
            rejected,
            "{name}",
        );
        if name == "duplicate" {
            assert_eq!(
                audit
                    .deliveries
                    .values()
                    .find_map(|assertions| assertions.get(&fixture.identity))
                    .map(BTreeSet::len),
                Some(2),
            );
        }
        if name == "unselected alternative" {
            assert!(
                audit.rejected[&alternate_id.as_digest()]
                    .contains(&CompleteCoverageMismatch::LogicalCase)
            );
        }
        if name == "superseded campaign" {
            assert!(
                audit.rejected[&earlier_id.as_digest()]
                    .contains(&CompleteCoverageMismatch::Campaign)
            );
        }
        for participant in reference.targets.values() {
            assert_eq!(participant.required, BTreeSet::from([key.clone()]));
            assert_eq!(
                participant.status,
                if status == FacetStatus::Satisfied {
                    TargetConformance::Conformant
                } else {
                    TargetConformance::Nonconformant
                },
                "{name}"
            );
        }
        deliveries.reverse();
        assert_eq!(reference, run(&deliveries)?, "{name}");
    }
    Ok(())
}

#[test]
fn trusted_non_test_mismatches_block_complete_reference_evaluation() -> Result<(), Box<dyn Error>> {
    use eqm_domain::{
        AdapterId, DimensionId, EvidenceCounts, EvidencePayload, FactValue, Inventory,
        InventoryCompleteness, InventoryEntry, ProviderId, RuntimeFact, RuntimeFactsSnapshot,
        SelectorText, SurfaceId,
    };
    use eqm_engine::{
        FacetReason, ReferenceComparison, ReferenceExpectation, ReferenceObjects,
        VerificationObject, VerificationReason, VerificationStatus, assess_reference_selections,
    };
    #[derive(Clone, Copy, Debug)]
    enum Support {
        Exact,
        Absent,
        Foreign,
    }
    for kind in [EvidenceKind::StaticInventory, EvidenceKind::RuntimeSnapshot] {
        let (_root, fixture, universe) = complete_reference_fixture(kind)?;
        let key = &fixture.expected.coordinate;
        assert_eq!(universe.coordinates(), &BTreeSet::from([key.clone()]));
        let universe = bind_expected_selections(
            universe,
            BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
        )?;
        let policy = campaign_policy(&universe, &fixture);
        let at = fixture.result.observed_at();
        let record_type = SelectorText::new("component")?;
        let name = SelectorText::new("login")?;
        let fact = (
            SurfaceId::new("account.create.signup.otp")?,
            DimensionId::new("region")?,
            name.clone(),
        );
        let provider = ProviderId::new("provider.fixture")?;
        let is_inventory = kind == EvidenceKind::StaticInventory;
        let comparison = if is_inventory {
            ReferenceExpectation::Inventory {
                entry: (record_type.clone(), name.clone()),
                present: true,
                attribute: None,
            }
        } else {
            ReferenceExpectation::Runtime {
                record_type: record_type.clone(),
                provider: provider.clone(),
                fact: fact.clone(),
                value: FactValue::Boolean(true),
            }
        };
        let comparisons = BTreeMap::from([(fixture.lineage.logical_case().clone(), comparison)]);
        // The synthetic object IDs commit to different observed content. The
        // assertion and object each require their own independent fixture receipt.
        let object_digest = |matches| {
            Sha256Digest::hash_content(format!("fixture {:?}: login={matches}", kind).as_bytes())
        };
        let support_binding = |digest| {
            if is_inventory {
                VerificationObject::Inventory(digest)
            } else {
                VerificationObject::Runtime(digest)
            }
        };
        for (matches, support, golden) in [
            (true, Support::Exact, FacetStatus::Satisfied),
            (false, Support::Exact, FacetStatus::Failed),
            (false, Support::Absent, FacetStatus::Unknown),
            (false, Support::Foreign, FacetStatus::Unknown),
        ] {
            let digest = object_digest(matches);
            let mut expected = fixture.expected.clone();
            let counts = EvidenceCounts::new(1, 1, 0, 0, 0, 0)?;
            let payload = if is_inventory {
                EvidencePayload::StaticInventory {
                    inventory_digest: digest,
                    counts,
                }
            } else {
                expected.structural.runtime_facts_digest = Some(digest);
                EvidencePayload::RuntimeSnapshot {
                    runtime_facts_digest: digest,
                    counts,
                }
            };
            let assertion_id = SemanticEvidenceDigest::hash_content(digest.to_string().as_bytes());
            let record = super::coverage_assertion_with_payload(&expected, assertion_id, payload)?;
            let deliveries = [deliver(
                fixture.candidate(),
                &record,
                &fixture.lineage,
                assertion_id,
                digest.to_string().as_bytes(),
            )];
            let expectations = std::slice::from_ref(&expected);
            let campaign =
                assess_authorized_campaign(&universe, expectations, Some(&policy), &deliveries)?;
            let inventory = expected
                .structural
                .adapter_digest
                .map(|adapter| {
                    let actual = if matches {
                        name.clone()
                    } else {
                        SelectorText::new("unrelated")?
                    };
                    Ok::<_, Box<dyn Error>>(Inventory::new(
                        AdapterId::new("adapter.fixture")?,
                        adapter,
                        fixture.result.subject().clone(),
                        fixture.result.target().clone(),
                        at,
                        InventoryCompleteness::Complete,
                        vec![InventoryEntry::new(
                            record_type.clone(),
                            actual,
                            vec![],
                            "src/component.rs".parse()?,
                        )?],
                        vec![],
                        digest,
                    )?)
                })
                .transpose()?;
            let runtime = expected
                .structural
                .runtime_facts_digest
                .map(|digest| {
                    Ok::<_, Box<dyn Error>>(RuntimeFactsSnapshot::new(
                        provider.clone(),
                        fixture.result.subject().clone(),
                        fixture.result.target().clone(),
                        fixture.result.profile_values().values().cloned().collect(),
                        at,
                        "2026-01-02T05:00:00Z".parse()?,
                        vec![RuntimeFact::new(
                            fact.0.clone(),
                            fact.1.clone(),
                            fact.2.clone(),
                            FactValue::Boolean(matches),
                        )],
                        "producer://runtime/fixture/snapshot".parse()?,
                        TrustLevel::SignedCi,
                        digest,
                    )?)
                })
                .transpose()?;
            let objects = ReferenceObjects {
                inventories: inventory.iter().map(|value| (digest, value)).collect(),
                runtime: runtime.iter().map(|value| (digest, value)).collect(),
                ..ReferenceObjects::default()
            };
            let typed = assess_reference_selections(
                &universe,
                expectations,
                &deliveries,
                &comparisons,
                &objects,
                at,
            )?;
            let reference = assess(
                &universe,
                &expected,
                &campaign,
                Some(FacetEvidence::Reference(&typed)),
                at,
                |binding| {
                    if binding.object == VerificationObject::Evidence(assertion_id) {
                        return Some(binding.clone());
                    }
                    assert_eq!(binding.object, support_binding(digest));
                    match support {
                        Support::Exact => Some(binding.clone()),
                        Support::Absent => None,
                        Support::Foreign => Some(VerificationBinding {
                            object: support_binding(object_digest(true)),
                            ..binding.clone()
                        }),
                    }
                },
            )?;
            let decision = &reference.decisions[key];
            assert_eq!(
                decision.status(),
                golden,
                "{kind:?} {matches:?} {support:?}"
            );
            assert_eq!(decision.verification().len(), 2, "{kind:?}");
            let assertion = decision
                .verification()
                .iter()
                .find(|value| value.binding().object == VerificationObject::Evidence(assertion_id))
                .ok_or("assertion verification")?;
            assert_eq!(assertion.status(), VerificationStatus::MeetsMinimum);
            let supporting = decision
                .verification()
                .iter()
                .find(|value| value.binding().object == support_binding(digest))
                .ok_or("supporting verification")?;
            match support {
                Support::Exact => assert_eq!(supporting.status(), VerificationStatus::MeetsMinimum),
                Support::Absent => assert_eq!(
                    supporting.reasons(),
                    &BTreeSet::from([VerificationReason::MissingFacts])
                ),
                Support::Foreign => assert_eq!(
                    supporting.reasons(),
                    &BTreeSet::from([VerificationReason::BindingMismatch])
                ),
            }
            if !matches {
                assert!(decision.reasons().contains(&FacetReason::Reference(
                    eqm_engine::CampaignRetryCase {
                        logical_case: fixture.lineage.logical_case().clone(),
                        subject: fixture.result.subject().clone(),
                    },
                    ReferenceComparison::Mismatch,
                )));
            }
            assert_eq!(reference.targets.len(), 2);
            for participant in reference.targets.values() {
                assert_eq!(
                    participant.status,
                    if golden == FacetStatus::Satisfied {
                        TargetConformance::Conformant
                    } else {
                        TargetConformance::Nonconformant
                    }
                );
            }
        }
    }
    Ok(())
}

#[test]
fn reference_retains_unknown_scope_for_every_dependent_target() -> Result<(), Box<dyn Error>> {
    use eqm_domain::RequirementScenarioBindings;
    use eqm_engine::{ScopeSubject, UnresolvedReason};
    use std::fs;
    let at = super::support::evaluation_time()?;
    let trust = TrustConfigurationDigest::hash_content(b"scope trust");
    let (_root, loaded) = super::support::loaded_example_with(|root| {
        let participation = root.join("eqm/contracts/participation.signup.otp_advance.toml");
        let content = fs::read_to_string(&participation)?.replace(
            "always = true",
            "dimension = \"region\"\noperator = \"eq\"\nvalue = \"us\"",
        );
        fs::write(participation, content)?;
        Ok(())
    })?;
    let graph = super::finalize(&loaded)?;
    let scope = super::bindings(super::REQUIREMENT, super::SCENARIO, 1)?;
    let absent = RequirementScenarioBindings::new(Vec::new())?;
    for (bindings, region, expected) in [
        (&absent, Some("us"), UnresolvedReason::MissingScopeAuthority),
        (&scope, None, UnresolvedReason::UnknownParticipation),
    ] {
        let universe = super::universe(&graph, bindings, region)?;
        let reference = reference_evaluation::evaluate(&universe, at, trust, [])?;
        let actual = evaluate_precise_participants(&universe, at, trust, BTreeMap::new())?;
        reference_evaluation::assert_matches(&reference, &actual);
        let affected = reference
            .unresolved
            .iter()
            .filter(|coordinate| coordinate.requirement.as_str() == super::REQUIREMENT)
            .collect::<Vec<_>>();
        assert_eq!(affected.len(), 1);
        assert_eq!(affected[0].reason, expected);
        match &affected[0].subject {
            Some(ScopeSubject::Scenario(scene)) => {
                assert_eq!(expected, UnresolvedReason::UnknownParticipation);
                assert_eq!(scene.participants().len(), 3);
                assert_eq!(scene.dependencies().len(), 1);
                assert_eq!(scene.selected_targets().len(), 2);
            }
            None => assert_eq!(expected, UnresolvedReason::MissingScopeAuthority),
            other => return Err(format!("unexpected unresolved scope: {other:?}").into()),
        }
        assert_eq!(reference.targets.len(), 2);
        for participant in reference.targets.values() {
            assert!(participant.unresolved.contains(affected[0]));
            assert_eq!(participant.status, TargetConformance::Nonconformant);
        }
    }
    Ok(())
}

#[test]
fn provider_only_scenario_admits_its_exact_authored_occurrence() -> Result<(), Box<dyn Error>> {
    use eqm_domain::{EvidenceScopeSubject, EvidenceSubject, ScenarioSubject, TargetId};
    use eqm_engine::{evaluate_complete_evidence_coverage, exact_grouped_supporting_scope};
    let (_root, fixture, universe) = super::complete_reference_fixture_with(
        EvidenceKind::Test,
        |root| {
            super::provider_workspace(root, true, false)?;
            std::fs::write(
                root.join("eqm/contracts/scenario.fixture_signup.toml"),
                format!(
                    "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json\"\nid = \"{}\"\nrevision = 1\n[[participants]]\nid = \"mailer\"\nrole = \"provider\"\n[participants.subject]\nprovider = \"provider.required\"\n",
                    super::SCENARIO,
                ),
            )?;
            Ok(())
        },
    )?;
    let key = &fixture.expected.coordinate;
    assert_eq!(universe.coordinates(), &BTreeSet::from([key.clone()]));
    let subjects = fixture
        .expected
        .subjects
        .as_ref()
        .ok_or("provider manifest")?;
    assert_eq!(subjects.participants.len(), 1);
    assert!(matches!(
        subjects
            .participants
            .first()
            .map(|participant| participant.subject()),
        Some(ScenarioSubject::Provider(_))
    ));
    let primary = fixture.result.subject();
    let target_subject = |target: &TargetId| {
        EvidenceSubject::new(
            primary.repository().clone(),
            primary.repository_id_digest(),
            EvidenceScopeSubject::Target(target.clone()),
            primary.source_commit().clone(),
            primary.build_id().cloned(),
            primary.artifact_digest(),
            primary.target_configuration_digest(),
        )
    };
    let depender = fixture.result.target();
    assert!(exact_grouped_supporting_scope(
        key,
        &target_subject(depender),
        depender,
        subjects
    ));
    let unassigned = TargetId::new("web")?;
    assert!(!exact_grouped_supporting_scope(
        key,
        &target_subject(&unassigned),
        &unassigned,
        subjects
    ));
    assert!(!exact_grouped_supporting_scope(
        key,
        &target_subject(depender),
        &unassigned,
        subjects
    ));
    let expected = std::slice::from_ref(&fixture.expected);
    let deliveries = [fixture.candidate()];
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
    )?;
    let policy = campaign_policy(&universe, &fixture);
    let campaign = assess_authorized_campaign(&universe, expected, Some(&policy), &deliveries)?;
    let executable = assess_executable_selections(&universe, expected, &deliveries)?;
    let reference = assess(
        &universe,
        &fixture.expected,
        &campaign,
        Some(FacetEvidence::Executable(&executable)),
        fixture.result.observed_at(),
        |binding| Some(binding.clone()),
    )?;
    assert_eq!(reference.decisions[key].status(), FacetStatus::Satisfied);
    assert_eq!(reference.targets.len(), 2);
    for participant in reference.targets.values() {
        assert_eq!(participant.required, BTreeSet::from([key.clone()]));
        assert_eq!(participant.status, TargetConformance::Conformant);
    }
    let without_provider = CompleteEvidenceCandidate {
        subjects: None,
        ..deliveries[0]
    };
    let incomplete = evaluate_complete_evidence_coverage(&fixture.expected, &[without_provider])?;
    assert_eq!(incomplete.status(), CoverageStatus::Missing);
    assert!(
        incomplete.rejected()[&fixture.identity.as_digest()]
            .contains(&CompleteCoverageMismatch::SubjectManifest)
    );
    Ok(())
}

#[test]
fn protected_policy_strengthening_cannot_promote_the_same_logical_coverage()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{
        ObligationDigest, PolicySelectionInputV2, SelectedDimensionStateV2, SelectedProfileInputV2,
    };
    use eqm_engine::{MonotonicChange, MonotonicityError, enforce_required_universe_strengthening};
    use std::fs;
    let (root, _, _) = super::complete_reference_fixture_with(EvidenceKind::Test, |root| {
        let policies = root.join("eqm/policies");
        let original = fs::read_to_string(policies.join("consumer.critical_flow.toml"))?;
        let stronger = original
            .replace("revision = 1\n", "revision = 2\n")
            .replace("minimum_count = 1", "minimum_count = 2");
        fs::write(
            policies.join("consumer.critical_flow.stronger.toml"),
            stronger,
        )?;
        Ok(())
    })?;
    let loaded = eqm_manifest::load_workspace(root.path(), None)?;
    let graph = super::finalize(&loaded)?;
    let scope = super::bindings(super::REQUIREMENT, super::SCENARIO, 1)?;
    let baseline = super::universe_at_policy_revision(&graph, &scope, Some("us"), 1)?;
    let stronger = super::universe_at_policy_revision(&graph, &scope, Some("us"), 2)?;
    assert_eq!(
        enforce_required_universe_strengthening(&stronger, &baseline)?,
        MonotonicChange::Strengthened
    );
    assert_eq!(
        enforce_required_universe_strengthening(&baseline, &stronger),
        Err(MonotonicityError::Weakening),
    );

    for (universe, minimum, golden) in [
        (baseline, 1, FacetStatus::Satisfied),
        (stronger, 2, FacetStatus::Missing),
    ] {
        let key = universe
            .coordinates()
            .first()
            .ok_or("required scenario")?
            .clone();
        assert_eq!(universe.coordinates(), &BTreeSet::from([key.clone()]));
        let profiles = universe
            .profiles()
            .values()
            .map(|selected| {
                let profile = graph
                    .graph()
                    .profiles()
                    .get(&(selected.id().clone(), selected.revision()))
                    .ok_or("profile definition")?;
                Ok::<_, Box<dyn Error>>(SelectedProfileInputV2::new(
                    profile,
                    selected
                        .values()
                        .iter()
                        .map(|(id, value)| {
                            (
                                id.clone(),
                                value
                                    .as_ref()
                                    .map_or(SelectedDimensionStateV2::Unknown, |value| {
                                        SelectedDimensionStateV2::Known(value.clone())
                                    }),
                            )
                        })
                        .collect(),
                )?)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let policy_selection = PolicySelectionInputV2::new(universe.policy(), profiles)?;
        let policy_digest =
            eqm_manifest::canonicalize_policy_selection_v2(&policy_selection)?.digest();
        let mut fixture = super::coverage_fixture_for(&graph, key.clone(), EvidenceKind::Test)?;
        fixture.expected.structural.policy_digest = policy_digest.as_digest();
        fixture.expected.identity =
            ObligationDigest::hash_content(policy_digest.to_string().as_bytes());
        fixture.identity =
            SemanticEvidenceDigest::hash_content(policy_digest.to_string().as_bytes());
        fixture.result =
            coverage_assertion(&fixture.expected, fixture.identity, AttemptOutcome::Passed)?;
        let selected = bind_expected_selections(
            universe,
            BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
        )?;
        let expected = std::slice::from_ref(&fixture.expected);
        let policy = campaign_policy(&selected, &fixture);
        let deliveries = [fixture.candidate(); 2];
        let campaign = assess_authorized_campaign(&selected, expected, Some(&policy), &deliveries)?;
        let history = campaign.history().ok_or("selected campaign")?;
        assert_eq!(history.constraints().effective_minimum().get(), minimum);
        let executable = assess_executable_selections(&selected, expected, &deliveries)?;
        let reference = assess(
            &selected,
            &fixture.expected,
            &campaign,
            Some(FacetEvidence::Executable(&executable)),
            fixture.result.observed_at(),
            |binding| Some(binding.clone()),
        )?;
        assert_eq!(
            reference.campaigns[&key]
                .selected_units
                .as_ref()
                .ok_or("selected units")?
                .len(),
            1
        );
        assert_eq!(reference.decisions[&key].status(), golden);
        for assessment in reference.targets.values() {
            assert_eq!(assessment.required, BTreeSet::from([key.clone()]));
            assert_eq!(
                assessment.status,
                if golden == FacetStatus::Satisfied {
                    TargetConformance::Conformant
                } else {
                    TargetConformance::Nonconformant
                }
            );
        }
    }
    Ok(())
}

#[test]
fn reference_keeps_pinned_fragment_obligations_under_inherited_critical_risk()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{Facet, RiskClass, TargetId};
    use eqm_engine::{ScopeSubject, expand_fragments, resolve_graph};
    use eqm_manifest::canonicalize_fragment;
    use std::fs;

    let at = super::support::evaluation_time()?;
    let trust = TrustConfigurationDigest::hash_content(b"protected fragment fixture");
    for explicit_lower in [false, true] {
        let (_root, loaded) = super::support::loaded_example_with(|root| {
            let contracts = root.join("eqm/contracts");
            let journey = contracts.join("auth.signup.toml");
            fs::write(
                &journey,
                fs::read_to_string(&journey)?
                    .replace("risk_class = \"high\"", "risk_class = \"critical\""),
            )?;
            let policy = root.join("eqm/policies/consumer.critical_flow.toml");
            let content = fs::read_to_string(&policy)?;
            fs::write(
                policy,
                format!(
                    "{content}\n[[rules]]\nminimum_level = \"required\"\nfacets = [\"behavior\"]\nminimum_trust = \"signed_ci\"\nmaximum_age = 60000\nminimum_count = 2\n[rules.selector]\nrequirements = [\"account.create.signup.otp#six_decimal_digits\"]\nrisk_classes = [\"critical\"]\n"
                ),
            )?;
            if explicit_lower {
                let fragment = contracts.join("auth.otp_entry.toml");
                let content = fs::read_to_string(&fragment)?;
                fs::write(fragment, format!("{content}\nrisk_class = \"high\"\n"))?;
                let current = eqm_manifest::load_workspace(root, None)?;
                let parsed = resolve_graph(current.graph_input().clone(), current.source_map())?;
                let definition = parsed.fragments().values().next().ok_or("fragment")?;
                let pin = canonicalize_fragment(definition)?.digest().to_string();
                let otp = contracts.join("auth.signup.otp.toml");
                fs::write(
                    &otp,
                    fs::read_to_string(&otp)?.replace(
                        "sha256:f4bd7d44c2fc00b13840d5f1d4b04826d6830e698359e4e468ce51d931e36378",
                        &pin,
                    ),
                )?;
            }
            Ok(())
        })?;
        let resolved = resolve_graph(loaded.graph_input().clone(), loaded.source_map())?;
        let pins = resolved
            .fragments()
            .iter()
            .map(|(key, fragment)| {
                Ok::<_, Box<dyn Error>>((key.clone(), canonicalize_fragment(fragment)?.digest()))
            })
            .collect::<Result<_, _>>()?;
        let expanded = expand_fragments(resolved, &pins, loaded.source_map());
        if explicit_lower {
            let error = expanded.err().ok_or("fragment risk weakening accepted")?;
            assert_eq!(error.diagnostics()[0].code().to_string(), "EQM-E0305");
            continue;
        }
        let graph = expanded?;
        let surface = graph
            .graph()
            .surfaces()
            .get(&"account.create.signup.otp".parse()?)
            .ok_or("OTP")?;
        let inherited = surface
            .requirements()
            .get(&"six_decimal_digits".parse()?)
            .ok_or("expanded requirement")?;
        assert_eq!(inherited.risk_class(), Some(RiskClass::Critical));
        let scope = super::bindings(super::REQUIREMENT, super::SCENARIO, 1)?;
        let universe = super::universe(&graph, &scope, Some("us"))?;
        let reference = reference_evaluation::evaluate(&universe, at, trust, [])?;
        let actual = evaluate_precise_participants(&universe, at, trust, BTreeMap::new())?;
        reference_evaluation::assert_matches(&reference, &actual);
        assert_eq!(reference.targets.len(), 2);
        for target in [TargetId::new("android")?, TargetId::new("ios")?] {
            let assessment = &reference.targets[&target];
            let fragment = assessment
                .required
                .iter()
                .find(|key| {
                    key.requirement.as_str() == "account.create.signup.otp#six_decimal_digits"
                })
                .ok_or("fragment disappeared from reference denominator")?;
            assert_eq!(fragment.subject, ScopeSubject::Target(target));
            assert_eq!(fragment.facet, Facet::Behavior);
            let strength = universe.obligations()[fragment].strength;
            assert_eq!(strength.minimum_count.get(), 2);
            assert_eq!(strength.minimum_trust, TrustLevel::SignedCi);
            assert_eq!(strength.maximum_age.get(), 60_000);
            assert!(assessment.missing.contains(fragment));
        }
    }
    Ok(())
}

#[test]
fn snapshot_and_structure_decisions_match_the_complete_reference() -> Result<(), Box<dyn Error>> {
    use eqm_domain::{ArtifactRole, RepoPath};
    use eqm_engine::{
        RepositoryEntry, RepositoryEntryKind, RepositoryView, SupportingCheck, evaluate_structure,
    };
    for kind in [EvidenceKind::Snapshot, EvidenceKind::StructuralCheck] {
        let (root, fixture, universe) = complete_reference_fixture(kind)?;
        let key = &fixture.expected.coordinate;
        let loaded = eqm_manifest::load_workspace(root.path(), None)?;
        let graph = super::finalize(&loaded)?;
        let binding = graph
            .graph()
            .bindings()
            .get(&fixture.expected.selection.source().binding)
            .ok_or("fixture binding")?;
        let target = graph
            .graph()
            .targets()
            .get(binding.target())
            .ok_or("fixture target")?;
        let fixture_path =
            RepoPath::new("apps/android/app/src/main/java/com/example/signup/SignupScreen.kt")?;
        let mut view = RepositoryView::from([(
            fixture_path.clone(),
            RepositoryEntry {
                kind: RepositoryEntryKind::File,
                resolved: None,
                roles: Some(BTreeSet::from([ArtifactRole::View])),
            },
        )]);
        assert!(evaluate_structure(binding, target, &view, false).satisfied());
        let policy = campaign_policy(&universe, &fixture);
        let universe = bind_expected_selections(
            universe,
            BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
        )?;
        let expected = std::slice::from_ref(&fixture.expected);
        let failed_id = SemanticEvidenceDigest::hash_content(b"failed executable fixture");
        let failed = coverage_assertion(&fixture.expected, failed_id, AttemptOutcome::Failed)?;
        let valid_delivery = fixture.candidate();
        let failed_delivery = deliver(
            valid_delivery,
            &failed,
            &fixture.lineage,
            failed_id,
            b"failing executable transport",
        );
        for (delivery, golden) in [
            (valid_delivery, FacetStatus::Satisfied),
            (failed_delivery, FacetStatus::Failed),
        ] {
            let campaign =
                assess_authorized_campaign(&universe, expected, Some(&policy), &[delivery])?;
            let executable = assess_executable_selections(&universe, expected, &[delivery])?;
            let mut input = passing_facet_input();
            if kind == EvidenceKind::StructuralCheck {
                input.structure = SupportingCheck::Passed;
            }
            let reference = assess_with_facts(
                &universe,
                &fixture.expected,
                &campaign,
                Some(FacetEvidence::Executable(&executable)),
                fixture.result.observed_at(),
                |binding| Some(binding.clone()),
                input,
            )?;
            assert_eq!(reference.decisions[key].status(), golden, "{kind:?}");
            assert_target_outcomes(&reference, golden);
        }
        if kind == EvidenceKind::StructuralCheck {
            view.get_mut(&fixture_path)
                .ok_or("structural observation")?
                .roles = Some(BTreeSet::new());
            let checked = evaluate_structure(binding, target, &view, false);
            assert!(
                checked
                    .findings
                    .iter()
                    .any(|finding| finding.kind == eqm_engine::StructureFindingKind::RoleMismatch)
            );
            let campaign =
                assess_authorized_campaign(&universe, expected, Some(&policy), &[valid_delivery])?;
            let executable = assess_executable_selections(&universe, expected, &[valid_delivery])?;
            let reference = assess_with_facts(
                &universe,
                &fixture.expected,
                &campaign,
                Some(FacetEvidence::Executable(&executable)),
                fixture.result.observed_at(),
                |binding| Some(binding.clone()),
                FacetEvaluationInput {
                    structure: SupportingCheck::Failed,
                    ..passing_facet_input()
                },
            )?;
            assert_eq!(reference.decisions[key].status(), FacetStatus::Failed);
            assert_target_outcomes(&reference, FacetStatus::Failed);
        }
    }
    Ok(())
}

#[test]
fn manual_review_decisions_match_the_complete_reference() -> Result<(), Box<dyn Error>> {
    let (_root, fixture, universe) = complete_reference_fixture(EvidenceKind::ManualReview)?;
    let key = &fixture.expected.coordinate;
    let policy = campaign_policy(&universe, &fixture);
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
    )?;
    let expected = std::slice::from_ref(&fixture.expected);
    let failed_id = SemanticEvidenceDigest::hash_content(b"failed manual fixture");
    let failed = super::coverage_assertion_with_payload(
        &fixture.expected,
        failed_id,
        eqm_domain::EvidencePayload::manual_review(
            AttemptOutcome::Failed,
            "owner://team/fixture".parse()?,
            None,
        )?,
    )?;
    let ready = fixture.candidate();
    let failed = deliver(
        ready,
        &failed,
        &fixture.lineage,
        failed_id,
        b"manual failure transport",
    );
    for (candidate, status) in [
        (ready, FacetStatus::Satisfied),
        (failed, FacetStatus::Failed),
    ] {
        let campaign =
            assess_authorized_campaign(&universe, expected, Some(&policy), &[candidate])?;
        let review = eqm_engine::assess_manual_reviews(&universe, expected, &[candidate])?;
        let result = assess(
            &universe,
            &fixture.expected,
            &campaign,
            Some(FacetEvidence::ManualReview(&review)),
            fixture.result.observed_at(),
            |binding| Some(binding.clone()),
        )?;
        assert_eq!(result.decisions[key].status(), status);
        assert_target_outcomes(&result, status);
    }
    Ok(())
}

#[test]
fn release_record_decisions_match_the_complete_reference() -> Result<(), Box<dyn Error>> {
    use eqm_domain::{AppVersion, BuildNumber, ReleaseChannel, ReleaseRecord};
    use eqm_engine::{
        ReferenceExpectation, ReferenceObjects, ReleaseSubject, VerificationObject,
        assess_reference_selections,
    };
    let (_root, fixture, universe) = complete_reference_fixture(EvidenceKind::ReleaseRecord)?;
    let key = &fixture.expected.coordinate;
    let policy = campaign_policy(&universe, &fixture);
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
    )?;
    let expected = std::slice::from_ref(&fixture.expected);
    let deliveries = [fixture.candidate()];
    let campaign = assess_authorized_campaign(&universe, expected, Some(&policy), &deliveries)?;
    let at = fixture.result.observed_at();
    let digest = key.release_record_digest.ok_or("fixture release digest")?;
    let record = ReleaseRecord::new(
        fixture.result.target().clone(),
        AppVersion::new("1.0.0")?,
        BuildNumber::new("42")?,
        fixture.result.subject().source_commit().clone(),
        fixture
            .result
            .subject()
            .artifact_digest()
            .ok_or("fixture artifact")?,
        ReleaseChannel::Development,
        at,
        "producer://release/fixture/build-42".parse()?,
        TrustLevel::SignedCi,
        digest,
    );
    let comparison = BTreeMap::from([(
        fixture.lineage.logical_case().clone(),
        ReferenceExpectation::Release(ReleaseSubject::from(&record)),
    )]);
    let objects = ReferenceObjects {
        releases: BTreeMap::from([(digest, &record)]),
        ..ReferenceObjects::default()
    };
    let release =
        assess_reference_selections(&universe, expected, &deliveries, &comparison, &objects, at)?;
    for (verified, golden) in [
        (true, FacetStatus::Satisfied),
        (false, FacetStatus::Unknown),
    ] {
        let result = assess(
            &universe,
            &fixture.expected,
            &campaign,
            Some(FacetEvidence::Reference(&release)),
            at,
            |binding| {
                (verified || binding.object != VerificationObject::Release(digest))
                    .then(|| binding.clone())
            },
        )?;
        assert_eq!(result.decisions[key].status(), golden);
        assert_target_outcomes(&result, golden);
    }
    Ok(())
}

fn assert_target_outcomes(result: &ReferenceEvaluation, status: FacetStatus) {
    assert_eq!(result.targets.len(), 2);
    for target in result.targets.values() {
        assert!(target.missing.is_empty());
        assert_eq!(
            target.status,
            if status == FacetStatus::Satisfied {
                TargetConformance::Conformant
            } else {
                TargetConformance::Nonconformant
            }
        );
    }
}
