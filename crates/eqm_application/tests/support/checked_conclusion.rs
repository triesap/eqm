//! Checked comparison over a synthetic mixed-build scenario and pure facts.

use super::{candidate_with_configurations, comparison_setup, evaluation_time, fixture};
use eqm_application::{
    ComparisonRuleAuthority, PreparedSession, SessionRequest, conclude_checked_comparison,
    evaluate_checked_comparison, prepare, prepare_expected_selections,
    prepare_obligation_identities, prepare_obligations_with_scope_bindings, resolve_cohort,
};
use eqm_domain::{
    AttemptId, AttemptOutcome, CampaignId, ComparisonContextDigest, DimensionId, EvidenceAttempt,
    EvidenceCounts, EvidenceKind, EvidenceLineage, EvidenceLineageParts, EvidencePayload,
    EvidenceResult, EvidenceScopeSubject, EvidenceSubject, ExpectedSelectionManifest,
    ExpectedSelectionSource, Extensions, LogicalCaseId, PlanId, PolicyId, PositiveCount, ProfileId,
    ProfileSelection, RawObjectDigest, RequirementScenarioBindings, Revision, RunId, ScenarioRef,
    SelectionCountUnit, SelectorText, SemanticEvidenceDigest, Sha256Digest, SymbolicValueId,
    TargetId, TrustConfigurationDigest, TrustLevel,
};
use eqm_engine::{
    AuthorityOrigin, CampaignPolicy, CompleteCoverageExpectation, CompleteEvidenceCandidate,
    CompletePolicyResolution, CoverageExpectation, CoverageStatus, EquivalenceStatus,
    EvaluationMode, EvidenceNormalizationCandidate, EvidenceOutcome, FacetEvaluationInput,
    FacetEvidence, FacetStatus, FacetVerification, FreshnessStatus, ObligationKey,
    PolicyProfileRequest, PolicyRef, PreciseParticipantFacet, ProfileRequest, ScopeSubject,
    SupportingCheck, TrustEvaluation, TruthValue, VerificationCheck, VerificationDimension,
    VerificationFacts, WaiverContext, WaiverEvaluation, WaiverFacetFacts,
    aggregate_participant_conformance, assess_authorized_campaign, assess_executable_selections,
    evaluate_precise_participants, evaluate_required_facets, required_evidence_verification,
};
use eqm_manifest::{
    canonicalize_binding_v2, canonicalize_contract_v2, canonicalize_evidence_spec_v2,
    canonicalize_policy_selection_v2, canonicalize_target_configuration_v2,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::Path;

fn fixture_assertion(
    structural: &CoverageExpectation,
    outcome: AttemptOutcome,
    identity: &[u8],
) -> Result<(SemanticEvidenceDigest, EvidenceResult), Box<dyn Error>> {
    let evidence = SemanticEvidenceDigest::hash_content(identity);
    let start = "2026-01-02T03:04:00Z".parse()?;
    let finish = "2026-01-02T03:04:04Z".parse()?;
    let check = eqm_domain::ExecutionPayload::new(
        vec![EvidenceAttempt::new(
            PositiveCount::ONE,
            outcome,
            start,
            finish,
            None,
        )?],
        EvidenceCounts::new(
            1,
            u64::from(outcome == AttemptOutcome::Passed),
            u64::from(outcome == AttemptOutcome::Failed),
            0,
            0,
            0,
        )?,
        start,
        finish,
    )?;
    let result = EvidenceResult::new(
        evidence.as_digest(),
        structural.subject.clone(),
        structural.target.clone(),
        structural.unit.clone(),
        vec![structural.requirement.clone()],
        vec![structural.facet],
        EvidenceKind::Test,
        structural.evidence_spec_digest,
        structural.contract_digest,
        structural.binding_digest,
        structural.policy_digest,
        None,
        None,
        None,
        None,
        structural.profiles.values().cloned().collect(),
        "producer://local/fixture/comparison".parse()?,
        TrustLevel::UntrustedLocal,
        finish,
        EvidencePayload::Test(check),
        vec![],
        evidence.as_digest(),
        Extensions::default(),
    )?;
    Ok((evidence, result))
}

fn assess_relation<'a>(
    universe: &eqm_engine::RequiredUniverse,
    scope: &'a WaiverContext,
    input: &'a FacetEvaluationInput,
    executable: &'a eqm_engine::ExecutableSelectionReport<'a>,
    campaign: Option<&'a eqm_engine::CampaignSelectionReport<'a>>,
    verification: FacetVerification<'a>,
) -> Result<eqm_engine::CompleteParticipantConformance, eqm_engine::ConformanceError> {
    evaluate_precise_participants(
        universe,
        verification.evaluated_at,
        verification.configuration,
        BTreeMap::from([(
            scope.coordinate.clone(),
            PreciseParticipantFacet {
                facts: WaiverFacetFacts {
                    context: scope,
                    input,
                },
                expected: scope,
                controls: None,
                waivers: &[],
                evidence: Some(FacetEvidence::Executable(executable)),
                campaign,
                verification,
            },
        )]),
    )
}

struct FixtureRule<'a> {
    context: ComparisonContextDigest,
    digest: Sha256Digest,
    relations: &'a BTreeMap<ObligationKey, BTreeSet<ExpectedSelectionSource>>,
}

impl ComparisonRuleAuthority for FixtureRule<'_> {
    fn required_relations(
        &self,
        context: ComparisonContextDigest,
        rule: Sha256Digest,
    ) -> Option<BTreeMap<ObligationKey, BTreeSet<ExpectedSelectionSource>>> {
        (context == self.context && rule == self.digest).then(|| self.relations.clone())
    }
}

fn prepare_fixture(root: &Path) -> Result<PreparedSession, Box<dyn Error>> {
    let request = SessionRequest::new(None, evaluation_time()?);
    let original = prepare(&request, root)?;
    let graph = original.finalized().graph();
    let desktop = TargetId::new("desktop")?;
    let mobile = TargetId::new("mobile")?;
    let desktop_configuration =
        canonicalize_target_configuration_v2(graph.targets().get(&desktop).ok_or("desktop")?)?
            .digest();
    let mobile_configuration =
        canonicalize_target_configuration_v2(graph.targets().get(&mobile).ok_or("mobile")?)?
            .digest();
    let contracts = root.join("eqm/contracts");
    let path = contracts.join("scenario.signup.toml");
    let scenario = fs::read_to_string(&path)?.replace(
        "[[participants]]\nid = \"mailer\"\nrole = \"provider\"\n[participants.subject]\nprovider = \"provider.mailgun\"\n\n",
        "",
    );
    let (before, after) = scenario
        .rsplit_once("target = \"mobile\"")
        .ok_or("second actor")?;
    fs::write(path, format!("{before}target = \"desktop\"{after}"))?;
    let mut shared_handset = None;
    for cohort in ["cohort.n", "cohort.nplus1"] {
        let path = contracts.join(format!("{cohort}.toml"));
        let record = fs::read_to_string(&path)?;
        let (header, assignments) = record
            .split_once("[[assignments]]")
            .ok_or("mailer assignment")?;
        let (_, actors) = assignments
            .split_once("[[assignments]]")
            .ok_or("target assignments")?;
        let (handset, desktop) = actors
            .split_once("[[assignments]]")
            .ok_or("desktop actor")?;
        let handset = shared_handset.get_or_insert_with(|| handset.to_owned());
        let desktop = desktop
            .replace(
                &mobile_configuration.to_string(),
                &desktop_configuration.to_string(),
            )
            .replace(".phone", ".desktop");
        fs::write(
            path,
            format!("{header}[[assignments]]{handset}[[assignments]]{desktop}"),
        )?;
    }
    let path = contracts.join("surface.toml");
    let surface = fs::read_to_string(&path)?.replace("each_target", "end_to_end");
    fs::write(path, surface)?;
    let path = contracts.join("participation.toml");
    let participation =
        fs::read_to_string(&path)?.replace("[\"mobile\"]", "[\"desktop\", \"mobile\"]");
    fs::write(path, participation)?;
    let path = root.join("eqm/policies/policy.default.toml");
    let policy = fs::read_to_string(&path)?
        .replace("[\"mobile\"]", "[\"desktop\", \"mobile\"]")
        .replace(
            "units = [\"account.create\"]",
            "units = [\"account.create.signup.identifier\"]",
        );
    fs::write(path, policy)?;

    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios/eqm");
    fs::create_dir_all(root.join("eqm/runners"))?;
    fs::copy(
        example.join("runners/runner.android.toml"),
        root.join("eqm/runners/local.toml"),
    )?;
    let binding = fs::read_to_string(example.join("bindings/android.auth_signup.toml"))?
        .replace("target = \"android\"", "target = \"mobile\"")
        .replace(
            "apps/android/app/src/main/java/com/example/signup/SignupScreen.kt",
            "apps/mobile/SignupScreen.kt",
        )
        .replace("#email_default", "#create")
        .replace(
            "signupIdentifierDefaultsToEmail",
            "normalizedSignupOutcomesAgree",
        );
    fs::create_dir_all(root.join("eqm/bindings"))?;
    fs::write(root.join("eqm/bindings/mobile.toml"), binding)?;
    Ok(prepare(&request, root)?)
}

#[test]
fn comparison_requires_the_same_cohort_and_observed_relational_rule() -> Result<(), Box<dyn Error>>
{
    let directory = fixture()?;
    let session = prepare_fixture(directory.path())?;
    let setup = comparison_setup(&session)?;
    let finalized = session.finalized();
    let graph = finalized.graph();
    let mobile = TargetId::new("mobile")?;
    let desktop = TargetId::new("desktop")?;
    let desktop_configuration =
        canonicalize_target_configuration_v2(&graph.targets()[&desktop])?.digest();
    let checked = |name| {
        let cohort = graph
            .cohorts()
            .values()
            .find(|cohort| cohort.id().as_str() == name)
            .ok_or("cohort")?;
        let claims = candidate_with_configurations(
            setup.scenario,
            cohort,
            |target| {
                if target == &desktop {
                    desktop_configuration.to_string()
                } else {
                    setup.target_config.clone()
                }
            },
            &setup.provider_config,
        )?;
        Ok::<_, Box<dyn Error>>(evaluate_checked_comparison(
            finalized,
            setup.scenario,
            &setup.selection,
            setup.rule,
            &setup.checked,
            &resolve_cohort(finalized, cohort)?,
            &claims,
        )?)
    };
    let cohort = checked("cohort.n")?;
    let other_cohort = checked("cohort.nplus1")?;
    assert_ne!(
        cohort.subject_manifest_digest(),
        other_cohort.subject_manifest_digest()
    );
    assert_eq!(cohort.context_digest(), other_cohort.context_digest());
    let handset = cohort
        .matched()
        .assignments()
        .iter()
        .find(|subject| subject.occurrence().as_str() == "phone_one")
        .ok_or("handset")?;
    let workstation = cohort
        .matched()
        .assignments()
        .iter()
        .find(|subject| subject.occurrence().as_str() == "phone_two")
        .ok_or("desktop")?;
    assert_ne!(handset.build_id(), workstation.build_id());

    let revision = Revision::new(1)?;
    let profile = ProfileId::new("audience.default")?;
    let locale = DimensionId::new("locale")?;
    let en = SymbolicValueId::new("en")?;
    let selection_request = PolicyProfileRequest::new(
        AuthorityOrigin::CandidateLocal,
        PolicyRef::new(PolicyId::new("policy.default")?, revision),
        vec![ProfileRequest::new(
            profile.clone(),
            revision,
            vec![(locale.clone(), Some(en.clone()))],
        )?],
    )?;
    let requirement = "account.create.signup.identifier#create".parse()?;
    let scopes = RequirementScenarioBindings::new(vec![(
        requirement,
        ScenarioRef::new(setup.scenario.id().clone(), setup.scenario.revision()),
    )])?;
    let obligations = prepare_obligations_with_scope_bindings(
        finalized,
        EvaluationMode::Development,
        Some(&selection_request),
        None,
        None,
        &scopes,
    )?;
    let key = obligations
        .universe()
        .coordinates()
        .iter()
        .next()
        .ok_or("relational obligation")?
        .clone();
    assert_eq!(obligations.universe().coordinates().len(), 1);
    assert!(matches!(key.subject, ScopeSubject::Scenario(_)));
    let binding = graph.bindings().values().next().ok_or("binding")?;
    let specification = binding
        .evidence()
        .values()
        .next()
        .ok_or("relational specification")?;
    let plan = PlanId::new("comparison.plan")?;
    let campaign = CampaignId::new("comparison.campaign")?;
    let case = LogicalCaseId::new("comparison.signup")?;
    let source = ExpectedSelectionSource {
        binding: binding.id().clone(),
        binding_revision: binding.revision(),
        binding_digest: canonicalize_binding_v2(binding)?.digest(),
        specification: specification.id().clone(),
        specification_digest: canonicalize_evidence_spec_v2(specification)?.digest(),
        plan: plan.clone(),
        campaign: campaign.clone(),
    };
    let frozen = ExpectedSelectionManifest::new(
        source.clone(),
        EvidenceKind::Test,
        SelectionCountUnit::LogicalTestCase,
        vec![case.clone()],
        vec![],
        false,
    )?;
    let frozen = prepare_expected_selections(
        finalized,
        &obligations,
        Some(BTreeMap::from([(key.clone(), vec![frozen.clone()])])),
    )
    .map(|prepared| (prepared, frozen))?;
    let prepared = prepare_obligation_identities(finalized, &frozen.0)?;
    let universe = prepared.universe();
    let identity = prepared.identities()[&key].digest();
    let subject = EvidenceSubject::new(
        handset.repository().clone(),
        Sha256Digest::hash_content(b"synthetic repository ID"),
        EvidenceScopeSubject::TargetSet(BTreeSet::from([desktop, mobile.clone()])),
        handset.source_commit().clone(),
        handset.build_id().cloned(),
        handset.artifact_digest(),
        handset
            .target_configuration()
            .ok_or("target configuration")?
            .as_digest(),
    );
    let expected = CompleteCoverageExpectation {
        structural: CoverageExpectation {
            evidence_spec_id: source.specification.clone(),
            evidence_spec_digest: source.specification_digest.as_digest(),
            requirement: key.requirement.clone(),
            facet: key.facet,
            subject: subject.clone(),
            target: mobile.clone(),
            unit: key.unit.clone(),
            kind: EvidenceKind::Test,
            contract_digest: canonicalize_contract_v2(graph)?.digest().as_digest(),
            binding_digest: source.binding_digest.as_digest(),
            policy_digest: canonicalize_policy_selection_v2(&setup.selection)?
                .digest()
                .as_digest(),
            runner_digest: None,
            adapter_digest: None,
            runtime_facts_digest: None,
            profiles: BTreeMap::from([(
                profile.clone(),
                ProfileSelection::new(profile, revision, vec![(locale, en)])?,
            )]),
            release_record_digest: None,
        },
        coordinate: key.clone(),
        identity,
        selection: frozen.1,
        subjects: Some(eqm_engine::CoverageSubjectManifest {
            participants: setup.scenario.participants().clone(),
            subjects: cohort.matched().clone(),
        }),
    };
    let scope = WaiverContext {
        coordinate: key.clone(),
        identity,
        subject,
        target: mobile,
        subjects: expected.subjects.clone(),
    };
    let evaluated_at = evaluation_time()?;
    let (evidence, assertion) = fixture_assertion(
        &expected.structural,
        AttemptOutcome::Passed,
        b"synthetic passing relation",
    )?;
    let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(plan.clone()),
        campaign: Some(campaign.clone()),
        run: Some(RunId::new("comparison.run")?),
        logical_case: Some(case),
        attempt: Some(AttemptId::new("comparison.attempt")?),
    })?;
    let provenance = SelectorText::new("fixture.receipt")?;
    let candidates = [CompleteEvidenceCandidate {
        delivery: EvidenceNormalizationCandidate {
            result: &assertion,
            lineage: &lineage,
            semantic_identity: evidence,
            raw_identity: RawObjectDigest::hash_content(b"synthetic raw assertion"),
            evidence_spec_id: &source.specification,
            provenance: &provenance,
        },
        coordinate: Some(&key),
        identity: Some(identity),
        subjects: expected.subjects.as_ref(),
    }];
    let policy = CampaignPolicy {
        coordinate: key.clone(),
        identity,
        origin: universe.authority_origin(),
        plan,
        eligible: BTreeSet::from([campaign]),
        supersessions: BTreeSet::new(),
    };
    let expected = std::slice::from_ref(&expected);
    let campaign = assess_authorized_campaign(universe, expected, Some(&policy), &candidates)?;
    let executable = assess_executable_selections(universe, expected, &candidates)?;
    let trust_configuration = TrustConfigurationDigest::hash_content(b"synthetic trust policy");
    let verify = |campaign: &eqm_engine::CampaignSelectionReport<'_>| {
        let history = campaign.history().ok_or("selected campaign")?;
        Ok::<_, Box<dyn Error>>(
            required_evidence_verification(history, trust_configuration, evaluated_at)
                .into_iter()
                .map(|binding| VerificationFacts {
                    binding,
                    checks: VerificationDimension::ALL
                        .into_iter()
                        .map(|dimension| (dimension, VerificationCheck::Passed))
                        .collect(),
                    effective_trust: Some(TrustLevel::SignedCi),
                    source_content: None,
                })
                .collect::<Vec<_>>(),
        )
    };
    let facts = verify(&campaign)?;
    let checks = facts
        .iter()
        .map(|facts| (facts.binding.clone(), Some(facts)))
        .collect();
    let verification = FacetVerification {
        configuration: trust_configuration,
        evaluated_at,
        future_skew: Some(eqm_domain::DurationMillis::new(1)?),
        inputs: &checks,
    };
    let input = FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: CoverageStatus::Covered,
        outcome: EvidenceOutcome::Satisfied,
        freshness: FreshnessStatus::Fresh,
        trust: TrustEvaluation::Sufficient,
        structure: SupportingCheck::NotRequired,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    };
    let accepted = assess_relation(
        universe,
        &scope,
        &input,
        &executable,
        Some(&campaign),
        verification,
    )?;
    let declarations = BTreeMap::from([(key.clone(), BTreeSet::from([source.clone()]))]);
    let extras = BTreeSet::from([TargetId::new("cli")?]);
    let conclude =
        |cohort: &eqm_application::CheckedComparisonOutcome,
         assessment,
         relations: &BTreeMap<ObligationKey, BTreeSet<ExpectedSelectionSource>>| {
            let occurrences = cohort
                .matched()
                .assignments()
                .iter()
                .filter(|subject| subject.target_configuration().is_some())
                .map(|subject| (subject.occurrence().clone(), assessment))
                .collect();
            conclude_checked_comparison(
                cohort,
                &prepared,
                occurrences,
                &FixtureRule {
                    context: cohort.context_digest(),
                    digest: setup.rule,
                    relations,
                },
                &extras,
            )
        };
    let result = conclude(&cohort, &accepted, &declarations)?;
    assert_eq!(
        result.result().status,
        EquivalenceStatus::Equivalent,
        "{result:?}"
    );
    assert_eq!(result.result().extra_targets, extras);
    assert_eq!(
        result.relations().get(&key),
        Some(&Some(FacetStatus::Satisfied))
    );
    assert_eq!(
        result.subject_manifest_digest(),
        cohort.subject_manifest_digest()
    );

    // Reinterpret the very same assertion and primary build under the other
    // approved cohort, substituting only its independently matched desktop.
    let other_handset = other_cohort
        .matched()
        .assignments()
        .iter()
        .find(|value| value.occurrence() == handset.occurrence())
        .ok_or("other handset")?;
    assert_eq!(handset, other_handset);
    let replayed_group = eqm_engine::CoverageSubjectManifest {
        participants: setup.scenario.participants().clone(),
        subjects: other_cohort.matched().clone(),
    };
    let replayed_expected = [CompleteCoverageExpectation {
        subjects: Some(replayed_group.clone()),
        ..expected[0].clone()
    }];
    let replayed_scope = WaiverContext {
        subjects: Some(replayed_group),
        ..scope.clone()
    };
    let replayed_candidates = [CompleteEvidenceCandidate {
        subjects: replayed_expected[0].subjects.as_ref(),
        ..candidates[0]
    }];
    let replayed_campaign = assess_authorized_campaign(
        universe,
        &replayed_expected,
        Some(&policy),
        &replayed_candidates,
    )?;
    let replayed_executable =
        assess_executable_selections(universe, &replayed_expected, &replayed_candidates)?;
    assert_eq!(replayed_executable.outcome(), EvidenceOutcome::Satisfied);
    let replayed = assess_relation(
        universe,
        &replayed_scope,
        &input,
        &replayed_executable,
        Some(&replayed_campaign),
        verification,
    )?;
    assert_eq!(replayed.resolution().facets()[&key], FacetStatus::Unknown);
    let rejected = conclude(&other_cohort, &replayed, &declarations)?;
    assert_eq!(rejected.result().status, EquivalenceStatus::Unknown);
    assert_eq!(
        rejected.relations().get(&key),
        Some(&Some(FacetStatus::Unknown))
    );

    let (failed_id, failed_assertion) = fixture_assertion(
        &expected[0].structural,
        AttemptOutcome::Failed,
        b"synthetic failing relation",
    )?;
    let failed_candidates = [CompleteEvidenceCandidate {
        delivery: EvidenceNormalizationCandidate {
            result: &failed_assertion,
            semantic_identity: failed_id,
            raw_identity: RawObjectDigest::hash_content(b"synthetic failing assertion"),
            ..candidates[0].delivery
        },
        ..candidates[0]
    }];
    let failed_campaign =
        assess_authorized_campaign(universe, expected, Some(&policy), &failed_candidates)?;
    let failed_executable = assess_executable_selections(universe, expected, &failed_candidates)?;
    let failed_facts = verify(&failed_campaign)?;
    let failed_checks = failed_facts
        .iter()
        .map(|fact| (fact.binding.clone(), Some(fact)))
        .collect();
    let failed = assess_relation(
        universe,
        &scope,
        &input,
        &failed_executable,
        Some(&failed_campaign),
        FacetVerification {
            inputs: &failed_checks,
            ..verification
        },
    )?;
    let failed_result = conclude(&cohort, &failed, &declarations)?;
    assert_eq!(
        failed_result.result().status,
        EquivalenceStatus::NotEquivalent
    );
    assert!(matches!(
        eqm_application::query::generate_comparison_matrix(
            failed.resolution(),
            Some(&result),
            Some(&key.unit),
            None,
        ),
        Err(eqm_engine::MatrixError::ForeignAssessmentContext)
    ));

    let missing_campaign = assess_authorized_campaign(universe, expected, Some(&policy), &[])?;
    let missing_executable = assess_executable_selections(universe, expected, &[])?;
    let missing = assess_relation(
        universe,
        &scope,
        &input,
        &missing_executable,
        Some(&missing_campaign),
        FacetVerification {
            inputs: &BTreeMap::new(),
            ..verification
        },
    )?;
    let missing_result = conclude(&cohort, &missing, &declarations)?;
    for (snapshot, conclusion, expected) in [
        (&accepted, &result, eqm_engine::MatrixStatus::Pass),
        (&failed, &failed_result, eqm_engine::MatrixStatus::Fail),
        (&missing, &missing_result, eqm_engine::MatrixStatus::Unknown),
    ] {
        let matrix = eqm_application::query::generate_comparison_matrix(
            snapshot.resolution(),
            Some(conclusion),
            Some(&key.unit),
            None,
        )?;
        let [cell] = matrix.cells.as_slice() else {
            return Err("one checked comparison cell".into());
        };
        assert_eq!(cell.value.status, expected);
        assert!(cell.value.obligations.contains(&key));
        assert_eq!(
            matrix,
            eqm_application::query::generate_comparison_matrix(
                snapshot.resolution(),
                Some(conclusion),
                Some(&key.unit),
                Some(&scope.target),
            )?
        );
    }
    assert_eq!(missing_result.result().status, EquivalenceStatus::Unknown);
    assert_eq!(
        missing_result.relations().get(&key),
        Some(&Some(FacetStatus::Missing))
    );
    let partially_supplied = conclude_checked_comparison(
        &cohort,
        &prepared,
        BTreeMap::from([(handset.occurrence().clone(), &failed)]),
        &FixtureRule {
            context: cohort.context_digest(),
            digest: setup.rule,
            relations: &declarations,
        },
        &extras,
    )?;
    assert_eq!(
        partially_supplied.result().status,
        EquivalenceStatus::Unknown
    );
    assert_eq!(
        partially_supplied.missing_occurrences(),
        &BTreeSet::from([workstation.occurrence().clone()])
    );
    assert_eq!(
        partially_supplied.assessments()[handset.occurrence()]
            .resolution()
            .facets()[&key],
        FacetStatus::Failed,
    );

    // Each isolated snapshot looks satisfied, but both results identify the
    // exact same attempt and assert different immutable semantic identities.
    let (split_id, split_assertion) = fixture_assertion(
        &expected[0].structural,
        AttemptOutcome::Passed,
        b"another assertion for the same attempt",
    )?;
    let alternate_lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(lineage.plan().clone()),
        campaign: Some(lineage.campaign().clone()),
        run: Some(RunId::new("comparison.alternate_run")?),
        logical_case: Some(lineage.logical_case().clone()),
        attempt: Some(AttemptId::new("comparison.alternate_attempt")?),
    })?;
    for aliased in [false, true] {
        let mut split_scope = scope.clone();
        if aliased {
            // Identical role and build assignments are still one group when
            // a different manifest label and a disjoint passing run are used.
            let group = split_scope.subjects.as_mut().ok_or("relational group")?;
            group.subjects = eqm_domain::SubjectManifest::new(
                SelectorText::new("comparison.alias")?,
                Revision::new(2)?,
                cohort.matched().assignments().to_vec(),
            )?;
        }
        let split_expected = [CompleteCoverageExpectation {
            subjects: split_scope.subjects.clone(),
            ..expected[0].clone()
        }];
        let split_candidates = [CompleteEvidenceCandidate {
            delivery: EvidenceNormalizationCandidate {
                result: &split_assertion,
                semantic_identity: split_id,
                raw_identity: RawObjectDigest::hash_content(b"alternate raw assertion"),
                lineage: if aliased {
                    &alternate_lineage
                } else {
                    &lineage
                },
                ..candidates[0].delivery
            },
            subjects: split_expected[0].subjects.as_ref(),
            ..candidates[0]
        }];
        let split_campaign = assess_authorized_campaign(
            universe,
            &split_expected,
            Some(&policy),
            &split_candidates,
        )?;
        let split_executable =
            assess_executable_selections(universe, &split_expected, &split_candidates)?;
        let split_facts = verify(&split_campaign)?;
        let split_checks = split_facts
            .iter()
            .map(|fact| (fact.binding.clone(), Some(fact)))
            .collect();
        let split = assess_relation(
            universe,
            &split_scope,
            &input,
            &split_executable,
            Some(&split_campaign),
            FacetVerification {
                inputs: &split_checks,
                ..verification
            },
        )?;
        assert_eq!(split.resolution().facets()[&key], FacetStatus::Satisfied);
        if !aliased {
            assert_eq!(
                assess_executable_selections(
                    universe,
                    expected,
                    &[candidates[0], split_candidates[0]]
                )?
                .outcome(),
                EvidenceOutcome::Unknown,
            );
        }
        let conflicting = conclude_checked_comparison(
            &cohort,
            &prepared,
            BTreeMap::from([
                (handset.occurrence().clone(), &accepted),
                (workstation.occurrence().clone(), &split),
            ]),
            &FixtureRule {
                context: cohort.context_digest(),
                digest: setup.rule,
                relations: &declarations,
            },
            &extras,
        )?;
        assert_eq!(conflicting.result().status, EquivalenceStatus::Unknown);
        assert_eq!(conflicting.unestablished(), &BTreeSet::from([key.clone()]));
        assert_eq!(
            conflicting.relations().get(&key),
            if aliased {
                Some(&None)
            } else {
                Some(&Some(FacetStatus::Unknown))
            }
        );
        if aliased {
            let uniform_alias = conclude_checked_comparison(
                &cohort,
                &prepared,
                BTreeMap::from([
                    (handset.occurrence().clone(), &split),
                    (workstation.occurrence().clone(), &split),
                ]),
                &FixtureRule {
                    context: cohort.context_digest(),
                    digest: setup.rule,
                    relations: &declarations,
                },
                &extras,
            )?;
            assert_eq!(uniform_alias.result().status, EquivalenceStatus::Unknown);
            assert_eq!(uniform_alias.relations().get(&key), Some(&None));
            assert_eq!(
                uniform_alias.unestablished(),
                &BTreeSet::from([key.clone()])
            );
        }
    }

    let raw = aggregate_participant_conformance(CompletePolicyResolution::new(
        universe.clone(),
        evaluate_required_facets(universe, BTreeMap::from([(key.clone(), input.clone())]))?,
    )?);
    let unselected = assess_relation(universe, &scope, &input, &executable, None, verification)?;
    let authority_missing = assess_authorized_campaign(universe, expected, None, &candidates)?;
    let unauthorized = assess_relation(
        universe,
        &scope,
        &input,
        &executable,
        Some(&authority_missing),
        verification,
    )?;
    for report in [&unselected, &unauthorized] {
        assert_eq!(report.resolution().facets()[&key], FacetStatus::Unknown);
        assert!(
            report
                .targets()
                .values()
                .all(|target| target.status() == eqm_engine::TargetConformance::Nonconformant)
        );
    }
    for (checked, assessment) in [
        (&other_cohort, &accepted),
        (&cohort, &raw),
        (&cohort, &unselected),
        (&cohort, &unauthorized),
    ] {
        let result = conclude(checked, assessment, &declarations)?;
        assert_eq!(result.result().status, EquivalenceStatus::Unknown);
        assert_eq!(result.relations().get(&key), Some(&None));
        assert_eq!(result.unestablished(), &BTreeSet::from([key.clone()]));
    }
    assert_eq!(
        conclude(&cohort, &accepted, &BTreeMap::new())?
            .result()
            .status,
        EquivalenceStatus::Unknown
    );
    let different = ExpectedSelectionSource {
        campaign: CampaignId::new("foreign.campaign")?,
        ..source
    };
    let other_sources = BTreeMap::from([(key.clone(), BTreeSet::from([different]))]);
    let unobserved = conclude(&cohort, &accepted, &other_sources)?;
    assert_eq!(unobserved.result().status, EquivalenceStatus::Unknown);
    assert_eq!(unobserved.unestablished(), &BTreeSet::from([key.clone()]));
    assert_eq!(unobserved.assessments().len(), 2);
    Ok(())
}
