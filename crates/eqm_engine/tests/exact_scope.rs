//! S052 owning exact-scope controls over real authored workspace ingestion.

#[path = "support/adversarial_reference.rs"]
mod adversarial_reference;
#[path = "support/reference_evaluation.rs"]
mod reference_evaluation;
mod support;

use eqm_domain::{
    DimensionId, FullRequirementId, PolicyId, ProfileId, RequirementScenarioBindings, Revision,
    ScenarioId, ScenarioRef, ScenarioSubject, SymbolicValueId, TargetId,
};
use eqm_engine::{
    ApplicabilityContext, AuthorityOrigin, CompletePolicyResolution, ConformanceError,
    CoverageStatus, EvaluationMode, EvidenceOutcome, FacetEvaluationInput, FinalizedWorkspaceGraph,
    FragmentDigestMap, FreshnessStatus, ObligationError, PolicyProfileRequest, PolicyRef,
    ProfileRequest, RequiredUniverse, ScopeBindingFailure, ScopeSubject, SupportingCheck,
    TargetConformance, TrustEvaluation, TruthValue, UnresolvedReason, WaiverEvaluation,
    derive_required_universe, derive_required_universe_with_scope_bindings,
    evaluate_complete_target_conformance, evaluate_required_facets, expand_fragments,
    resolve_graph, select_policy_profiles,
};
use eqm_manifest::{LoadedWorkspace, canonicalize_fragment};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::Path;

const REQUIREMENT: &str = "account.create.signup.otp#valid_code_advances";
const SCENARIO: &str = "scenario.fixture_signup";

// S061 pure grouped matching controls. Scope/configuration/binding/specification
// come from the real checked graph. Synthetic assertion/context identities are
// explicit engine input data, not wire canonicalization or verified provenance;
// the application owning controls exercise actual bytes and S054 identities.
struct CoverageFixture {
    expected: eqm_engine::CompleteCoverageExpectation,
    result: eqm_domain::EvidenceResult,
    identity: eqm_domain::SemanticEvidenceDigest,
    lineage: eqm_domain::EvidenceLineage,
    provenance: eqm_domain::SelectorText,
}

impl CoverageFixture {
    fn candidate(&self) -> eqm_engine::CompleteEvidenceCandidate<'_> {
        eqm_engine::CompleteEvidenceCandidate {
            delivery: eqm_engine::EvidenceNormalizationCandidate {
                result: &self.result,
                lineage: &self.lineage,
                semantic_identity: self.identity,
                raw_identity: eqm_domain::RawObjectDigest::hash_content(
                    b"synthetic exact original",
                ),
                evidence_spec_id: &self.expected.structural.evidence_spec_id,
                provenance: &self.provenance,
            },
            coordinate: Some(&self.expected.coordinate),
            identity: Some(self.expected.identity),
            subjects: self.expected.subjects.as_ref(),
        }
    }
}

fn coverage_fixture(
    graph: &FinalizedWorkspaceGraph,
    key: eqm_engine::ObligationKey,
) -> Result<CoverageFixture, Box<dyn Error>> {
    coverage_fixture_for(graph, key, eqm_domain::EvidenceKind::Test)
}

fn coverage_fixture_for(
    graph: &FinalizedWorkspaceGraph,
    key: eqm_engine::ObligationKey,
    kind: eqm_domain::EvidenceKind,
) -> Result<CoverageFixture, Box<dyn Error>> {
    use eqm_domain::*;
    let target = TargetId::new("android")?;
    let binding = graph
        .graph()
        .bindings()
        .values()
        .find(|binding| binding.target() == &target && binding.unit() == &key.unit)
        .ok_or("owning binding missing")?;
    let specification = binding
        .evidence()
        .values()
        .find(|spec| {
            spec.kind() == kind
                && spec.requirements().contains(&key.requirement)
                && spec.facets().contains(&key.facet)
        })
        .ok_or("owning test specification missing")?;
    let participants = match &key.subject {
        ScopeSubject::Scenario(scope) => scope.participants().clone(),
        ScopeSubject::CheckedProvider(scope) => {
            let mut participants = BTreeSet::new();
            for target in scope
                .dependers()
                .iter()
                .filter(|target| key.subject.participates(target))
            {
                participants.insert(ScenarioParticipant::new(
                    OccurrenceId::new(format!("fixture_{}", target.as_str()))?,
                    RoleId::new("edge")?,
                    ScenarioSubject::Target(target.clone()),
                ));
            }
            participants.insert(ScenarioParticipant::new(
                OccurrenceId::new("fixture_provider")?,
                RoleId::new("service")?,
                ScenarioSubject::Provider(scope.provider().clone()),
            ));
            participants
        }
        _ => return Err("checked grouped scope required".into()),
    };
    let repository: RepositoryIdentity = "https://example.com/fixture/group".parse()?;
    let commit: SourceCommit = "a".repeat(40).parse()?;
    let build = SelectorText::new("fixture-build")?;
    let artifact = Sha256Digest::hash_content(b"synthetic built artifact");
    let configuration = eqm_manifest::canonicalize_target_configuration_v2(
        graph
            .graph()
            .targets()
            .get(&target)
            .ok_or("target missing")?,
    )?
    .digest();
    let mut assignments = Vec::new();
    for participant in &participants {
        let (target_configuration, provider_configuration) = match participant.subject() {
            ScenarioSubject::Target(target) => (
                Some(
                    eqm_manifest::canonicalize_target_configuration_v2(
                        graph
                            .graph()
                            .targets()
                            .get(target)
                            .ok_or("participant target missing")?,
                    )?
                    .digest(),
                ),
                None,
            ),
            ScenarioSubject::Provider(provider) => (
                None,
                Some(
                    eqm_manifest::canonicalize_provider_configuration_v2(
                        graph
                            .graph()
                            .providers()
                            .get(provider)
                            .ok_or("participant provider missing")?,
                    )?
                    .digest(),
                ),
            ),
        };
        assignments.push(SubjectAssignment::new(
            participant.occurrence().clone(),
            repository.clone(),
            commit.clone(),
            Some(Sha256Digest::hash_content(b"synthetic source content")),
            target_configuration,
            provider_configuration,
            Some(build.clone()),
            Some(artifact),
        )?);
    }
    let subjects = eqm_engine::CoverageSubjectManifest {
        participants,
        subjects: SubjectManifest::new(
            SelectorText::new("fixture_subjects")?,
            Revision::new(1)?,
            assignments,
        )?,
    };
    let scope = match &key.subject {
        ScopeSubject::Scenario(scope) => {
            EvidenceScopeSubject::TargetSet(scope.selected_targets().clone())
        }
        ScopeSubject::CheckedProvider(scope) => {
            EvidenceScopeSubject::Provider(scope.provider().clone())
        }
        _ => return Err("checked group missing".into()),
    };
    let subject = EvidenceSubject::new(
        repository,
        Sha256Digest::hash_content(b"synthetic repository identity"),
        scope,
        commit,
        Some(build),
        Some(artifact),
        configuration.as_digest(),
    );
    let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(PlanId::new("fixture.plan")?),
        campaign: Some(CampaignId::new("fixture.campaign")?),
        run: Some(RunId::new("fixture.run")?),
        logical_case: Some(LogicalCaseId::new("fixture.case")?),
        attempt: Some(AttemptId::new("fixture.attempt")?),
    })?;
    let selection = ExpectedSelectionManifest::new(
        ExpectedSelectionSource {
            binding: binding.id().clone(),
            binding_revision: binding.revision(),
            binding_digest: eqm_manifest::canonicalize_binding_v2(binding)?.digest(),
            specification: specification.id().clone(),
            specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(specification)?
                .digest(),
            plan: lineage.plan().clone(),
            campaign: lineage.campaign().clone(),
        },
        kind,
        match kind {
            EvidenceKind::Test => SelectionCountUnit::LogicalTestCase,
            EvidenceKind::Snapshot => SelectionCountUnit::Snapshot,
            EvidenceKind::StructuralCheck => SelectionCountUnit::StructuralFact,
            EvidenceKind::ManualReview => SelectionCountUnit::ReviewSlot,
            EvidenceKind::StaticInventory => SelectionCountUnit::InventoryFact,
            EvidenceKind::RuntimeSnapshot => SelectionCountUnit::RuntimeFact,
            EvidenceKind::ReleaseRecord => SelectionCountUnit::VerifiedRecord,
        },
        vec![lineage.logical_case().clone()],
        vec![],
        false,
    )?;
    let profiles = key
        .profiles
        .iter()
        .map(|(id, selected)| {
            let values = selected
                .values()
                .iter()
                .map(|(dimension, value)| {
                    Ok((
                        dimension.clone(),
                        value.clone().ok_or("unknown fixture profile")?,
                    ))
                })
                .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
            Ok((
                id.clone(),
                ProfileSelection::new(id.clone(), selected.revision(), values)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>, Box<dyn Error>>>()?;
    let structural = eqm_engine::CoverageExpectation {
        evidence_spec_id: specification.id().clone(),
        evidence_spec_digest: selection.source().specification_digest.as_digest(),
        requirement: key.requirement.clone(),
        facet: key.facet,
        subject,
        target,
        unit: key.unit.clone(),
        kind,
        contract_digest: eqm_manifest::canonicalize_contract_v2(graph.graph())?
            .digest()
            .as_digest(),
        binding_digest: selection.source().binding_digest.as_digest(),
        policy_digest: Sha256Digest::hash_content(b"synthetic selected policy"),
        runner_digest: None,
        adapter_digest: (kind == EvidenceKind::StaticInventory)
            .then(|| Sha256Digest::hash_content(b"fixture adapter")),
        runtime_facts_digest: (kind == EvidenceKind::RuntimeSnapshot)
            .then(|| Sha256Digest::hash_content(b"fixture runtime")),
        profiles,
        release_record_digest: key.release_record_digest,
    };
    let expected = eqm_engine::CompleteCoverageExpectation {
        structural,
        coordinate: key,
        identity: ObligationDigest::hash_content(b"synthetic pure context identity"),
        selection,
        subjects: Some(subjects),
    };
    let identity = SemanticEvidenceDigest::hash_content(b"synthetic pure passed assertion");
    let result = if kind == EvidenceKind::StaticInventory {
        reference_inventory_assertion(
            &expected,
            identity,
            EvidenceCounts::new(12, 12, 0, 0, 0, 0)?,
        )?
    } else if let Some(runtime_facts_digest) = expected.structural.runtime_facts_digest {
        coverage_assertion_with_payload(
            &expected,
            identity,
            EvidencePayload::RuntimeSnapshot {
                runtime_facts_digest,
                counts: EvidenceCounts::new(1, 1, 0, 0, 0, 0)?,
            },
        )?
    } else {
        match kind {
            EvidenceKind::ManualReview => coverage_assertion_with_payload(
                &expected,
                identity,
                EvidencePayload::manual_review(
                    AttemptOutcome::Passed,
                    "owner://team/fixture".parse()?,
                    None,
                )?,
            )?,
            EvidenceKind::ReleaseRecord => coverage_assertion_with_payload(
                &expected,
                identity,
                EvidencePayload::ReleaseRecord {
                    release_record_digest: expected
                        .structural
                        .release_record_digest
                        .ok_or("fixture release digest")?,
                },
            )?,
            _ => coverage_assertion(&expected, identity, AttemptOutcome::Passed)?,
        }
    };
    Ok(CoverageFixture {
        expected,
        result,
        identity,
        lineage,
        provenance: SelectorText::new("fixture.receipt")?,
    })
}

fn coverage_assertion(
    expected: &eqm_engine::CompleteCoverageExpectation,
    identity: eqm_domain::SemanticEvidenceDigest,
    outcome: eqm_domain::AttemptOutcome,
) -> Result<eqm_domain::EvidenceResult, Box<dyn Error>> {
    use eqm_domain::*;
    let counts = EvidenceCounts::new(
        1,
        u64::from(outcome == AttemptOutcome::Passed),
        u64::from(outcome == AttemptOutcome::Failed),
        0,
        0,
        0,
    )?;
    coverage_assertion_with_counts(expected, identity, outcome, counts)
}

fn coverage_assertion_with_counts(
    expected: &eqm_engine::CompleteCoverageExpectation,
    identity: eqm_domain::SemanticEvidenceDigest,
    outcome: eqm_domain::AttemptOutcome,
    counts: eqm_domain::EvidenceCounts,
) -> Result<eqm_domain::EvidenceResult, Box<dyn Error>> {
    use eqm_domain::*;
    let start: UtcInstant = "2026-01-02T03:00:00Z".parse()?;
    let finish: UtcInstant = "2026-01-02T03:00:01Z".parse()?;
    let execution = ExecutionPayload::new(
        vec![EvidenceAttempt::new(
            PositiveCount::new(1)?,
            outcome,
            start,
            finish,
            None,
        )?],
        counts,
        start,
        finish,
    )?;
    let payload = match expected.structural.kind {
        EvidenceKind::Test => EvidencePayload::Test(execution),
        EvidenceKind::Snapshot => EvidencePayload::Snapshot(execution),
        EvidenceKind::StructuralCheck => EvidencePayload::StructuralCheck(execution),
        _ => return Err("fixture must use an executable evidence kind".into()),
    };
    coverage_assertion_with_payload(expected, identity, payload)
}

fn reference_inventory_assertion(
    expected: &eqm_engine::CompleteCoverageExpectation,
    identity: eqm_domain::SemanticEvidenceDigest,
    counts: eqm_domain::EvidenceCounts,
) -> Result<eqm_domain::EvidenceResult, Box<dyn Error>> {
    coverage_assertion_with_payload(
        expected,
        identity,
        eqm_domain::EvidencePayload::StaticInventory {
            inventory_digest: eqm_domain::Sha256Digest::hash_content(b"fixture inventory"),
            counts,
        },
    )
}

fn coverage_assertion_with_payload(
    expected: &eqm_engine::CompleteCoverageExpectation,
    identity: eqm_domain::SemanticEvidenceDigest,
    payload: eqm_domain::EvidencePayload,
) -> Result<eqm_domain::EvidenceResult, Box<dyn Error>> {
    coverage_assertion_observed_at(expected, identity, payload, "2026-01-02T03:00:01Z".parse()?)
}

fn coverage_assertion_observed_at(
    expected: &eqm_engine::CompleteCoverageExpectation,
    identity: eqm_domain::SemanticEvidenceDigest,
    payload: eqm_domain::EvidencePayload,
    observed_at: eqm_domain::UtcInstant,
) -> Result<eqm_domain::EvidenceResult, Box<dyn Error>> {
    use eqm_domain::*;
    let base = &expected.structural;
    Ok(EvidenceResult::new(
        identity.as_digest(),
        base.subject.clone(),
        base.target.clone(),
        base.unit.clone(),
        vec![base.requirement.clone()],
        vec![base.facet],
        base.kind,
        base.evidence_spec_digest,
        base.contract_digest,
        base.binding_digest,
        base.policy_digest,
        base.runner_digest,
        base.adapter_digest,
        base.runtime_facts_digest,
        base.release_record_digest,
        base.profiles.values().cloned().collect(),
        "producer://local/fixture/grouped".parse()?,
        TrustLevel::UntrustedLocal,
        observed_at,
        payload,
        vec![],
        identity.as_digest(),
        Extensions::default(),
    )?)
}

fn checked_coverage_fixture(
    provider: bool,
) -> Result<(tempfile::TempDir, CoverageFixture), Box<dyn Error>> {
    let (root, fixture, _) = checked_count_coverage_fixture(provider)?;
    Ok((root, fixture))
}

fn checked_count_coverage_fixture(
    provider: bool,
) -> Result<(tempfile::TempDir, CoverageFixture, RequiredUniverse), Box<dyn Error>> {
    checked_count_coverage_fixture_for(provider, eqm_domain::EvidenceKind::Test)
}

fn checked_count_coverage_fixture_for(
    provider: bool,
    kind: eqm_domain::EvidenceKind,
) -> Result<(tempfile::TempDir, CoverageFixture, RequiredUniverse), Box<dyn Error>> {
    checked_count_coverage_fixture_with(provider, kind, |_| Ok(()))
}

#[test]
fn grouped_release_support_binds_the_candidate_and_distinct_runtime_primary()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{EvidenceKind, EvidencePayload, Sha256Digest, TrustConfigurationDigest};
    use eqm_engine::{
        VerificationObject, assess_campaign_retry_history, bind_expected_selections,
        exact_grouped_supporting_scope, frozen_reference_verification,
        frozen_reference_verification_with_release, required_evidence_verification_with_release,
    };

    let (_root, mut fixture, universe) =
        checked_count_coverage_fixture_for(false, EvidenceKind::ReleaseRecord)?;
    let candidate_target = TargetId::new("ios")?;
    let release = fixture
        .expected
        .coordinate
        .release_record_digest
        .ok_or("release")?;
    let runtime = Sha256Digest::hash_content(b"peer runtime");
    fixture.expected.structural.runtime_facts_digest = Some(runtime);
    let candidate = distinct_release_candidate(&mut fixture.expected, &candidate_target)?;
    fixture.result = coverage_assertion_with_payload(
        &fixture.expected,
        fixture.identity,
        EvidencePayload::ReleaseRecord {
            release_record_digest: release,
        },
    )?;

    let expected = std::slice::from_ref(&fixture.expected);
    let key = &fixture.expected.coordinate;
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
    )?;
    let history = assess_campaign_retry_history(&universe, expected, &[fixture.candidate()])?;
    let configuration = TrustConfigurationDigest::hash_content(b"synthetic trust configuration");
    let at = "2026-01-02T03:00:02Z".parse()?;
    let original = frozen_reference_verification(expected, configuration, at);
    assert!(
        original
            .iter()
            .all(|binding| binding.subject == fixture.expected.structural.subject)
    );
    let references =
        frozen_reference_verification_with_release(expected, configuration, at, Some(&candidate));
    let checks =
        required_evidence_verification_with_release(&history, configuration, at, Some(&candidate));
    assert_eq!(references.len(), 2);
    assert_eq!(checks.len(), 3);
    assert!(references.is_subset(&checks));
    for binding in &checks {
        let group = binding.grouped_subjects.as_deref().ok_or("binding group")?;
        assert_eq!(Some(group), fixture.expected.subjects.as_ref());
        assert_eq!(binding.evaluated_at, at);
        assert_eq!(binding.trust_configuration, configuration);
        assert_eq!(binding.obligation, fixture.expected.identity);
        match binding.object {
            VerificationObject::Release(digest) => {
                assert_eq!(digest, release);
                assert_eq!(binding.subject, candidate);
                assert!(exact_grouped_supporting_scope(
                    key,
                    &binding.subject,
                    &candidate_target,
                    group
                ));
            }
            VerificationObject::Runtime(digest) => {
                let peer = &fixture.expected.structural;
                assert_eq!(digest, runtime);
                assert_eq!(
                    binding.subject.source_commit(),
                    peer.subject.source_commit()
                );
                assert_ne!(
                    binding.subject.artifact_digest(),
                    candidate.artifact_digest()
                );
                assert!(exact_grouped_supporting_scope(
                    key,
                    &binding.subject,
                    &peer.target,
                    group
                ));
                assert!(!exact_grouped_supporting_scope(
                    key,
                    &binding.subject,
                    &candidate_target,
                    group
                ));
            }
            VerificationObject::Evidence(digest) => {
                assert_eq!(digest, fixture.identity);
                assert_eq!(binding.subject, fixture.expected.structural.subject);
            }
            _ => return Err("unexpected binding".into()),
        }
    }
    Ok(())
}

#[test]
fn release_phases_keep_obligation_identity_separate_from_the_evidence_record()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{EvidenceKind, Sha256Digest, TrustConfigurationDigest};
    use eqm_engine::{
        CompleteCoverageError, MonotonicityError, VerificationObject, compare_protected_scope,
        derive_obligations_and_universe_for_release_phase, derive_obligations_with_scope_bindings,
        enforce_required_universe_strengthening, evaluate_complete_evidence_coverage,
        frozen_reference_verification_with_release,
    };

    let (root, _, _) = checked_count_coverage_fixture(false)?;
    let graph = finalize(&eqm_manifest::load_workspace(root.path(), None)?)?;
    let (selection, applicability) = fixture_selection(
        &graph,
        Some("us"),
        1,
        EvaluationMode::Release,
        AuthorityOrigin::ProtectedBaseline,
    )?;
    let scopes = bindings(REQUIREMENT, SCENARIO, 1)?;
    let readiness = Sha256Digest::hash_content(b"readiness phase");
    let deployment = Sha256Digest::hash_content(b"deployed phase");
    let record = Sha256Digest::hash_content(b"actual release record");
    let derive = |phase, record, scopes: &RequirementScenarioBindings| {
        derive_obligations_and_universe_for_release_phase(
            &graph,
            &selection,
            &applicability,
            phase,
            record,
            scopes,
        )
    };
    for (phase, record) in [(readiness, None), (deployment, Some(record))] {
        let (derivation, universe) = derive(phase, record, &scopes)?;
        assert_eq!(universe.release_context(), Some(phase));
        assert_eq!(universe.release_record_digest(), record);
        assert_eq!(&derivation.obligations, universe.obligations());
        assert_eq!(&derivation.unresolved, universe.unresolved());
        assert!(universe.coordinates().iter().all(|key| {
            key.release_context == Some(phase) && key.release_record_digest == record
        }));
        let key = universe
            .coordinates()
            .iter()
            .find(|key| {
                key.requirement.as_str() == REQUIREMENT && key.facet == eqm_domain::Facet::Behavior
            })
            .ok_or("phase scenario obligation")?;
        let mut fixture = coverage_fixture_for(&graph, key.clone(), EvidenceKind::Test)?;
        let valid = evaluate_complete_evidence_coverage(&fixture.expected, &[fixture.candidate()])?;
        assert!(
            valid
                .eligible()
                .contains(&(fixture.identity, fixture.lineage.clone()))
        );

        let mut foreign = fixture.expected.clone();
        foreign.structural.release_record_digest = Some(phase);
        assert!(matches!(
            evaluate_complete_evidence_coverage(&foreign, &[]),
            Err(CompleteCoverageError::InvalidExpectation)
        ));
        let foreign_result = coverage_assertion(
            &foreign,
            fixture.identity,
            eqm_domain::AttemptOutcome::Passed,
        )?;
        let valid_delivery = fixture.candidate();
        let foreign_delivery = eqm_engine::CompleteEvidenceCandidate {
            delivery: eqm_engine::EvidenceNormalizationCandidate {
                result: &foreign_result,
                ..valid_delivery.delivery
            },
            ..valid_delivery
        };
        assert!(
            evaluate_complete_evidence_coverage(&fixture.expected, &[foreign_delivery])?
                .eligible()
                .is_empty()
        );

        let candidate = distinct_release_candidate(&mut fixture.expected, &TargetId::new("ios")?)?;
        let receipts = frozen_reference_verification_with_release(
            std::slice::from_ref(&fixture.expected),
            TrustConfigurationDigest::hash_content(b"test trust"),
            "2026-01-02T04:00:00Z".parse()?,
            Some(&candidate),
        );
        if let Some(record) = record {
            assert_eq!(receipts.len(), 1);
            let binding = receipts.first().ok_or("deployed receipt")?;
            assert_eq!(binding.object, VerificationObject::Release(record));
            assert_eq!(binding.subject, candidate);
        } else {
            assert!(receipts.is_empty());
        }
    }

    // Keep unresolved work and the separate record axis even without the scenario binding.
    let empty = RequirementScenarioBindings::new(Vec::new())?;
    let (without_record, readiness_universe) = derive(readiness, None, &empty)?;
    let (with_record, foreign_universe) = derive(readiness, Some(record), &empty)?;
    assert!(
        without_record
            .unresolved
            .iter()
            .any(|item| item.requirement.as_str() == REQUIREMENT
                && item.release_context == Some(readiness)
                && item.release_record_digest.is_none())
    );
    assert_ne!(without_record, with_record);
    assert!(!readiness_universe.is_subset_of(&foreign_universe));
    assert!(matches!(
        enforce_required_universe_strengthening(&readiness_universe, &foreign_universe),
        Err(MonotonicityError::IncomparableAuthority)
    ));
    assert!(matches!(
        compare_protected_scope(&readiness_universe, &foreign_universe),
        Err(MonotonicityError::IncomparableAuthority)
    ));

    let (explicit_legacy, explicit_universe) = derive(record, Some(record), &scopes)?;
    assert_eq!(
        explicit_legacy,
        derive_obligations_with_scope_bindings(
            &graph,
            &selection,
            &applicability,
            Some(record),
            &scopes,
        )?
    );
    assert_eq!(
        explicit_universe,
        derive_required_universe_with_scope_bindings(
            &graph,
            &selection,
            &applicability,
            Some(record),
            &scopes,
        )?
    );
    Ok(())
}

fn distinct_release_candidate(
    expected: &mut eqm_engine::CompleteCoverageExpectation,
    candidate_target: &TargetId,
) -> Result<eqm_domain::EvidenceSubject, Box<dyn Error>> {
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, SelectorText, Sha256Digest, SubjectAssignment,
        SubjectManifest,
    };

    let group = expected.subjects.as_mut().ok_or("group")?;
    let occurrence = group
        .participants
        .iter()
        .find(|actor| actor.subject() == &ScenarioSubject::Target(candidate_target.clone()))
        .ok_or("candidate occurrence")?
        .occurrence();
    let candidate_source = group
        .subjects
        .assignments()
        .iter()
        .find(|assignment| assignment.occurrence() == occurrence)
        .ok_or("candidate assignment")?;
    let candidate_configuration = candidate_source
        .target_configuration()
        .ok_or("target config")?;
    let commit = "b".repeat(40).parse()?;
    let build = SelectorText::new("42")?;
    let artifact = Sha256Digest::hash_content(b"candidate artifact");
    let assignment = SubjectAssignment::new(
        occurrence.clone(),
        candidate_source.repository().clone(),
        commit,
        Some(Sha256Digest::hash_content(b"candidate content")),
        Some(candidate_configuration),
        None,
        Some(build),
        Some(artifact),
    )?;
    let candidate = EvidenceSubject::new(
        assignment.repository().clone(),
        expected.structural.subject.repository_id_digest(),
        EvidenceScopeSubject::Target(candidate_target.clone()),
        assignment.source_commit().clone(),
        assignment.build_id().cloned(),
        assignment.artifact_digest(),
        candidate_configuration.as_digest(),
    );
    let assignments = group
        .subjects
        .assignments()
        .iter()
        .map(|old| {
            if old.occurrence() == occurrence {
                assignment.clone()
            } else {
                old.clone()
            }
        })
        .collect::<Vec<_>>();
    group.subjects = SubjectManifest::new(
        group.subjects.id().clone(),
        group.subjects.revision(),
        assignments,
    )?;
    Ok(candidate)
}

#[test]
fn grouped_runtime_and_release_references_satisfy_the_shared_release_evaluator()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CampaignPolicy, FacetEvidence, FacetStatus, FacetVerification, PreciseParticipantFacet,
        ReferenceExpectation, ReferenceObjects, ReleaseSubject, VerificationCheck,
        VerificationDimension, VerificationFacts, VerificationObject, WaiverContext,
        WaiverFacetFacts, assess_authorized_campaign, assess_reference_selections_with_release,
        bind_expected_selections, evaluate_precise_release_participants,
        required_evidence_verification_with_release,
    };

    for kind in [EvidenceKind::RuntimeSnapshot, EvidenceKind::ReleaseRecord] {
        let (root, _, _) = checked_count_coverage_fixture_for(false, kind)?;
        let graph = finalize(&eqm_manifest::load_workspace(root.path(), None)?)?;
        let release_digest = Sha256Digest::hash_content(b"candidate record");
        let universe = universe_with_authority(
            &graph,
            &bindings(REQUIREMENT, SCENARIO, 1)?,
            Some("us"),
            1,
            Some(release_digest),
            (EvaluationMode::Release, AuthorityOrigin::ProtectedBaseline),
        )?;
        let key = universe
            .coordinates()
            .iter()
            .find(|key| {
                key.requirement.as_str() == REQUIREMENT
                    && key.facet == Facet::Behavior
                    && matches!(key.subject, ScopeSubject::Scenario(_))
            })
            .ok_or("grouped release obligation")?
            .clone();
        let mut fixture = coverage_fixture_for(&graph, key.clone(), kind)?;
        let target = TargetId::new("ios")?;
        let candidate = distinct_release_candidate(&mut fixture.expected, &target)?;
        let expected = std::slice::from_ref(&fixture.expected);
        let universe = bind_expected_selections(
            universe,
            BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
        )?;
        let deliveries = [fixture.candidate()];
        let campaign = assess_authorized_campaign(
            &universe,
            expected,
            Some(&CampaignPolicy {
                coordinate: key.clone(),
                identity: fixture.expected.identity,
                origin: universe.authority_origin(),
                plan: fixture.lineage.plan().clone(),
                eligible: BTreeSet::from([fixture.lineage.campaign().clone()]),
                supersessions: BTreeSet::new(),
            }),
            &deliveries,
        )?;
        let at = "2026-01-02T04:00:00Z".parse()?;
        let configuration = TrustConfigurationDigest::hash_content(b"fixture trust");
        let required = required_evidence_verification_with_release(
            campaign.history().ok_or("selected campaign")?,
            configuration,
            at,
            Some(&candidate),
        );
        let mut objects = ReferenceObjects::default();
        let runtime;
        let release;
        let expectation = if kind == EvidenceKind::RuntimeSnapshot {
            let (binding, digest) = required
                .iter()
                .find_map(|input| match input.object {
                    VerificationObject::Runtime(digest) => Some((input, digest)),
                    _ => None,
                })
                .ok_or("primary runtime binding")?;
            let fact = (
                SurfaceId::new("account.create.signup.otp")?,
                DimensionId::new("region")?,
                SelectorText::new("login")?,
            );
            let provider = ProviderId::new("provider.fixture")?;
            runtime = RuntimeFactsSnapshot::new(
                provider.clone(),
                binding.subject.clone(),
                fixture.result.target().clone(),
                fixture.result.profile_values().values().cloned().collect(),
                fixture.result.observed_at(),
                "2026-01-02T05:00:00Z".parse()?,
                vec![RuntimeFact::new(
                    fact.0.clone(),
                    fact.1.clone(),
                    fact.2.clone(),
                    FactValue::Boolean(true),
                )],
                "producer://runtime/fixture/snapshot".parse()?,
                TrustLevel::SignedCi,
                digest,
            )?;
            objects.runtime.insert(digest, &runtime);
            ReferenceExpectation::Runtime {
                record_type: SelectorText::new("component")?,
                provider,
                fact,
                value: FactValue::Boolean(true),
            }
        } else {
            release = ReleaseRecord::new(
                target,
                AppVersion::new("1.0.0")?,
                BuildNumber::new(candidate.build_id().ok_or("candidate build")?.as_str())?,
                candidate.source_commit().clone(),
                candidate.artifact_digest().ok_or("candidate artifact")?,
                ReleaseChannel::Development,
                fixture.result.observed_at(),
                "producer://release/fixture/candidate".parse()?,
                TrustLevel::SignedCi,
                release_digest,
            );
            objects.releases.insert(release_digest, &release);
            ReferenceExpectation::Release(ReleaseSubject::from(&release))
        };
        let comparisons = BTreeMap::from([(fixture.lineage.logical_case().clone(), expectation)]);
        let report = assess_reference_selections_with_release(
            &universe,
            expected,
            &deliveries,
            &comparisons,
            &objects,
            at,
            Some(&candidate),
        )?;
        assert_eq!(report.outcome(), EvidenceOutcome::Satisfied, "{kind:?}");
        let context = WaiverContext {
            coordinate: key.clone(),
            identity: fixture.expected.identity,
            subject: fixture.result.subject().clone(),
            target: fixture.result.target().clone(),
            subjects: fixture.expected.subjects.clone(),
        };
        let facts = FacetEvaluationInput {
            applicability: TruthValue::True,
            context_valid: true,
            coverage: CoverageStatus::Covered,
            outcome: EvidenceOutcome::Unknown,
            freshness: FreshnessStatus::Fresh,
            trust: TrustEvaluation::Unknown,
            structure: SupportingCheck::NotRequired,
            exposure: SupportingCheck::NotRequired,
            release: SupportingCheck::NotRequired,
            waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
        };
        let verified: BTreeMap<_, _> = required
            .into_iter()
            .map(|binding| {
                let checked = VerificationFacts {
                    binding: binding.clone(),
                    checks: VerificationDimension::ALL
                        .into_iter()
                        .map(|dimension| (dimension, VerificationCheck::Passed))
                        .collect(),
                    effective_trust: Some(TrustLevel::SignedCi),
                    source_content: None,
                };
                (binding, checked)
            })
            .collect();
        for with_support in [true, false] {
            let inputs = verified
                .iter()
                .map(|(binding, facts)| {
                    let evidence = matches!(binding.object, VerificationObject::Evidence(_));
                    (binding.clone(), (with_support || evidence).then_some(facts))
                })
                .collect();
            let result = evaluate_precise_release_participants(
                &universe,
                at,
                configuration,
                BTreeMap::from([(
                    key.clone(),
                    PreciseParticipantFacet {
                        facts: WaiverFacetFacts {
                            context: &context,
                            input: &facts,
                        },
                        expected: &context,
                        controls: None,
                        waivers: &[],
                        evidence: Some(FacetEvidence::Reference(&report)),
                        campaign: Some(&campaign),
                        verification: FacetVerification {
                            configuration,
                            evaluated_at: at,
                            future_skew: Some(DurationMillis::new(1)?),
                            inputs: &inputs,
                        },
                    },
                )]),
                &candidate,
            )?;
            let decision = &result.resolution().decisions()[&key];
            let expected = if with_support {
                FacetStatus::Satisfied
            } else {
                FacetStatus::Unknown
            };
            assert_eq!(decision.status(), expected, "{kind:?}: {decision:?}");
        }
    }
    Ok(())
}

fn checked_count_coverage_fixture_with(
    provider: bool,
    kind: eqm_domain::EvidenceKind,
    mutate: impl FnOnce(&Path) -> Result<(), Box<dyn Error>>,
) -> Result<(tempfile::TempDir, CoverageFixture, RequiredUniverse), Box<dyn Error>> {
    let (root, loaded) = support::loaded_example_with(|root| {
        // The example intentionally has no OTP binding. Declare an explicit
        // synthetic mapping before ingestion; never reuse the identifier mapping
        // implicitly for a different requirement.
        let binding = fs::read_to_string(root.join("eqm/bindings/android.auth_signup.toml"))?
            .replace("binding.android.auth_signup", "binding.android.fixture_otp")
            .replace(
                "account.create.signup.identifier#email_default",
                REQUIREMENT,
            )
            .replace(
                "account.create.signup.identifier",
                "account.create.signup.otp",
            );
        use eqm_domain::EvidenceKind;
        let prefix = binding
            .split_once("[[evidence]]")
            .ok_or("fixture evidence section")?
            .0;
        let runner = if matches!(
            kind,
            EvidenceKind::Test | EvidenceKind::Snapshot | EvidenceKind::StructuralCheck
        ) {
            "runner = \"runner.android\"\n"
        } else {
            ""
        };
        let selector = match kind {
            EvidenceKind::Test => {
                "[evidence.selector]\nkind = \"test\"\nframework = \"junit\"\ntest_id = \"signupIdentifierDefaultsToEmail\"\n"
            }
            EvidenceKind::Snapshot => {
                "[evidence.selector]\nkind = \"snapshot\"\nsnapshot_id = \"signup.otp\"\n"
            }
            EvidenceKind::StructuralCheck
            | EvidenceKind::StaticInventory
            | EvidenceKind::RuntimeSnapshot => {
                "[evidence.selector]\nkind = \"inventory\"\nrecord_type = \"component\"\nkey = \"login\"\n"
            }
            EvidenceKind::ManualReview => "",
            EvidenceKind::ReleaseRecord => {
                "[evidence.selector]\nkind = \"release\"\nchannel = \"development\"\n"
            }
        };
        let binding = format!(
            "{prefix}[[evidence]]\nid = \"identifier_behavior\"\nkind = \"{kind}\"\nrequirements = [\"{REQUIREMENT}\"]\nfacets = [\"behavior\"]\n{runner}\n{selector}"
        );
        fs::write(root.join("eqm/bindings/android.fixture_otp.toml"), binding)?;
        if provider {
            provider_workspace(root, true, false)?;
            let path = root.join("eqm/contracts/auth.signup.otp.toml");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace(
                    "scope = \"end_to_end\"",
                    "scope = \"shared_provider\"\nprovider = \"provider.required\"",
                ),
            )?;
        }
        mutate(root)
    })?;
    let graph = finalize(&loaded)?;
    let map = if provider {
        RequirementScenarioBindings::new(vec![])?
    } else {
        bindings(REQUIREMENT, SCENARIO, 1)?
    };
    let release_context = (kind == eqm_domain::EvidenceKind::ReleaseRecord)
        .then(|| eqm_domain::Sha256Digest::hash_content(b"fixture release record"));
    let required = universe_in_context(&graph, &map, Some("us"), 1, release_context)?;
    let key = required
        .coordinates()
        .iter()
        .find(|key| {
            key.requirement.as_str() == REQUIREMENT
                && key.facet == eqm_domain::Facet::Behavior
                && matches!(
                    &key.subject,
                    ScopeSubject::Scenario(_) | ScopeSubject::CheckedProvider(_)
                )
        })
        .ok_or("checked grouped behavior missing")?
        .clone();
    Ok((root, coverage_fixture_for(&graph, key, kind)?, required))
}

fn complete_reference_scenario()
-> Result<(tempfile::TempDir, CoverageFixture, RequiredUniverse), Box<dyn Error>> {
    complete_reference_fixture(eqm_domain::EvidenceKind::Test)
}

fn complete_reference_fixture(
    kind: eqm_domain::EvidenceKind,
) -> Result<(tempfile::TempDir, CoverageFixture, RequiredUniverse), Box<dyn Error>> {
    complete_reference_fixture_with(kind, |_| Ok(()))
}

fn complete_reference_fixture_with(
    kind: eqm_domain::EvidenceKind,
    mutate: impl FnOnce(&Path) -> Result<(), Box<dyn Error>>,
) -> Result<(tempfile::TempDir, CoverageFixture, RequiredUniverse), Box<dyn Error>> {
    checked_count_coverage_fixture_with(false, kind, |root| {
        let contracts = root.join("eqm/contracts");
        let identifier = contracts.join("auth.signup.identifier.toml");
        fs::write(
            &identifier,
            fs::read_to_string(&identifier)?
                .replace("level = \"required\"", "level = \"optional\""),
        )?;
        let otp = contracts.join("auth.signup.otp.toml");
        let definition = fs::read_to_string(&otp)?;
        let (definition, _) = definition
            .split_once("\n[[fragments]]")
            .ok_or("fixture fragment")?;
        fs::write(otp, format!("{definition}\n"))?;
        fs::remove_file(contracts.join("participation.signup.otp_six_digits.toml"))?;
        mutate(root)
    })
}

#[test]
fn campaign_policy_supersession_excludes_older_failures_and_newer_forged_deliveries()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CampaignPolicy, CampaignRetryState, CampaignSelectionError, CampaignSelectionState,
        CompleteCoverageMismatch, assess_authorized_campaign, bind_expected_selections,
    };
    let (_root, fixture, required) = checked_count_coverage_fixture(false)?;
    let universe = bind_expected_selections(
        required,
        BTreeMap::from([(
            fixture.expected.coordinate.clone(),
            vec![fixture.expected.selection.clone()],
        )]),
    )?;
    let expected = std::slice::from_ref(&fixture.expected);
    let old = CampaignId::new("campaign.previous")?;
    let current = fixture.lineage.campaign().clone();
    let outsider = CampaignId::new("campaign.forged")?;
    let policy = CampaignPolicy {
        coordinate: fixture.expected.coordinate.clone(),
        identity: fixture.expected.identity,
        origin: universe.authority_origin(),
        plan: fixture.lineage.plan().clone(),
        eligible: BTreeSet::from([old.clone(), current.clone()]),
        supersessions: BTreeSet::from([(old.clone(), current.clone())]),
    };
    let selected = fixture.candidate();
    let rejected_lineage = |campaign, attempt| {
        EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(fixture.lineage.plan().clone()),
            campaign: Some(campaign),
            run: Some(fixture.lineage.run().clone()),
            logical_case: Some(fixture.lineage.logical_case().clone()),
            attempt: Some(attempt),
        })
    };
    let old_lineage = rejected_lineage(old.clone(), fixture.lineage.attempt().clone())?;
    let retry_lineage = rejected_lineage(old.clone(), AttemptId::new("fixture.old_retry")?)?;
    let forged_lineage = rejected_lineage(outsider, fixture.lineage.attempt().clone())?;
    let old_identity = SemanticEvidenceDigest::hash_content(b"older raised failure");
    let retry_identity = SemanticEvidenceDigest::hash_content(b"older passing retry");
    let forged_identity = SemanticEvidenceDigest::hash_content(b"forged future success");
    let failure = coverage_assertion(&fixture.expected, old_identity, AttemptOutcome::Failed)?;
    let retry = coverage_assertion(&fixture.expected, retry_identity, AttemptOutcome::Passed)?;
    let forged = coverage_assertion_observed_at(
        &fixture.expected,
        forged_identity,
        fixture.result.payload().clone(),
        "2099-01-02T03:00:01Z".parse()?,
    )?;
    let older_failure = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &failure,
            lineage: &old_lineage,
            semantic_identity: old_identity,
            raw_identity: RawObjectDigest::hash_content(b"old failure bytes"),
            ..selected.delivery
        },
        ..selected
    };
    let newer_forgery = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &forged,
            lineage: &forged_lineage,
            semantic_identity: forged_identity,
            raw_identity: RawObjectDigest::hash_content(b"forged bytes"),
            ..selected.delivery
        },
        ..selected
    };
    let older_retry = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &retry,
            lineage: &retry_lineage,
            semantic_identity: retry_identity,
            raw_identity: RawObjectDigest::hash_content(b"old passing retry bytes"),
            ..selected.delivery
        },
        ..selected
    };
    let historical = [older_failure, older_retry, newer_forgery];
    let deliveries = [older_failure, older_retry, newer_forgery, selected];
    let report = assess_authorized_campaign(&universe, expected, Some(&policy), &deliveries)?;
    assert_eq!(
        report.state(),
        &CampaignSelectionState::Selected(ExpectedLineageAuthority::new(
            fixture.lineage.plan().clone(),
            current.clone(),
        ))
    );
    let history = report.history().ok_or("selected campaign history")?;
    assert_eq!(history.state(), CampaignRetryState::Passed);
    let audit = &report.audit().matching()[fixture.expected.selection.source()];
    for rejected in [&failure, &retry, &forged] {
        assert!(audit.rejected()[&rejected.id()].contains(&CompleteCoverageMismatch::Campaign));
    }
    assert_eq!(audit.normalized().attempts().len(), 4);
    let missing = assess_authorized_campaign(&universe, expected, Some(&policy), &historical)?;
    assert_eq!(missing.state(), report.state());
    assert_eq!(
        missing.history().ok_or("missing evidence history")?.state(),
        CampaignRetryState::Missing
    );
    let missing_authority = assess_authorized_campaign(&universe, expected, None, &deliveries)?;
    assert_eq!(
        missing_authority.state(),
        &CampaignSelectionState::MissingAuthority
    );
    assert!(missing_authority.history().is_none());
    assert_eq!(missing_authority.audit(), report.audit());

    let mut alternate = policy.clone();
    alternate.supersessions.clear();
    let ambiguous = assess_authorized_campaign(&universe, expected, Some(&alternate), &deliveries)?;
    assert_eq!(
        ambiguous.state(),
        &CampaignSelectionState::Ambiguous(policy.eligible.clone())
    );
    assert!(ambiguous.history().is_none());
    assert_eq!(ambiguous.audit(), report.audit());
    alternate.eligible.clear();
    let missing_campaign =
        assess_authorized_campaign(&universe, expected, Some(&alternate), &deliveries)?;
    assert_eq!(
        missing_campaign.state(),
        &CampaignSelectionState::MissingCampaign
    );
    assert_eq!(missing_campaign.audit(), report.audit());
    alternate.eligible.insert(old.clone());
    assert_eq!(
        assess_authorized_campaign(&universe, expected, Some(&alternate), &[selected]),
        Err(CampaignSelectionError::AuthorityContext),
    );
    alternate
        .supersessions
        .insert((old.clone(), current.clone()));
    assert_eq!(
        assess_authorized_campaign(&universe, expected, Some(&alternate), &[selected]),
        Err(CampaignSelectionError::InvalidSupersession),
    );
    alternate.eligible.insert(current.clone());
    alternate.supersessions.insert((current, old));
    assert_eq!(
        assess_authorized_campaign(&universe, expected, Some(&alternate), &[selected]),
        Err(CampaignSelectionError::InvalidSupersession),
    );
    Ok(())
}

#[test]
fn reference_selection_uses_frozen_inventory_selector_counts_and_attempts()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        ReferenceExpectation, ReferenceObjects, ReferenceSelectionError,
        assess_reference_selections, bind_expected_selections,
    };
    let (_root, fixture, required) =
        checked_count_coverage_fixture_for(false, EvidenceKind::StaticInventory)?;
    let universe = bind_expected_selections(
        required,
        BTreeMap::from([(
            fixture.expected.coordinate.clone(),
            vec![fixture.expected.selection.clone()],
        )]),
    )?;
    let expected = std::slice::from_ref(&fixture.expected);
    let at = "2026-01-02T03:00:01Z".parse()?;
    let entry = (SelectorText::new("component")?, SelectorText::new("login")?);
    let comparisons = BTreeMap::from([(
        fixture.lineage.logical_case().clone(),
        ReferenceExpectation::Inventory {
            entry: entry.clone(),
            present: true,
            attribute: None,
        },
    )]);
    let inventory_digest = Sha256Digest::hash_content(b"fixture inventory");
    let inventory = Inventory::new(
        AdapterId::new("adapter.fixture")?,
        fixture
            .expected
            .structural
            .adapter_digest
            .ok_or("fixture adapter")?,
        fixture.result.subject().clone(),
        fixture.result.target().clone(),
        at,
        InventoryCompleteness::Complete,
        vec![InventoryEntry::new(
            entry.0,
            entry.1,
            vec![],
            "src/login.rs".parse()?,
        )?],
        vec![],
        inventory_digest,
    )?;
    let objects = ReferenceObjects {
        inventories: BTreeMap::from([(inventory_digest, &inventory)]),
        ..ReferenceObjects::default()
    };
    let delivery = fixture.candidate();
    let report = assess_reference_selections(
        &universe,
        expected,
        &[delivery; 10],
        &comparisons,
        &objects,
        at,
    )?;
    assert_eq!(report.matched_units(), 1);
    assert_eq!(report.outcome(), EvidenceOutcome::Satisfied);
    assert_eq!(report.acceptance(), EvidenceOutcome::Unknown);
    let missing = assess_reference_selections(
        &universe,
        expected,
        &[delivery],
        &comparisons,
        &ReferenceObjects::default(),
        at,
    )?;
    assert_eq!(missing.outcome(), EvidenceOutcome::Missing);
    assert_eq!(missing.matched_units(), 0);
    let wrong_selector = BTreeMap::from([(
        fixture.lineage.logical_case().clone(),
        ReferenceExpectation::Inventory {
            entry: (SelectorText::new("component")?, SelectorText::new("other")?),
            present: true,
            attribute: None,
        },
    )]);
    assert_eq!(
        assess_reference_selections(
            &universe,
            expected,
            &[delivery],
            &wrong_selector,
            &objects,
            at
        ),
        Err(ReferenceSelectionError::Selector),
    );
    let failing_identity = SemanticEvidenceDigest::hash_content(b"failed inventory assertion");
    let failure = reference_inventory_assertion(
        &fixture.expected,
        failing_identity,
        EvidenceCounts::new(1, 0, 1, 0, 0, 0)?,
    )?;
    let failing_delivery = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &failure,
            semantic_identity: failing_identity,
            raw_identity: RawObjectDigest::hash_content(b"failed inventory bytes"),
            ..delivery.delivery
        },
        ..delivery
    };
    let failed = assess_reference_selections(
        &universe,
        expected,
        &[failing_delivery],
        &comparisons,
        &objects,
        at,
    )?;
    assert_eq!(failed.outcome(), EvidenceOutcome::Failed);
    let conflict = assess_reference_selections(
        &universe,
        expected,
        &[delivery, failing_delivery],
        &comparisons,
        &objects,
        at,
    )?;
    assert_eq!(conflict.outcome(), EvidenceOutcome::Unknown);
    assert_eq!(conflict.matched_units(), 0);
    let retry = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(fixture.lineage.plan().clone()),
        campaign: Some(fixture.lineage.campaign().clone()),
        run: Some(RunId::new("fixture.reference_retry")?),
        logical_case: Some(fixture.lineage.logical_case().clone()),
        attempt: Some(AttemptId::new("fixture.reference_retry")?),
    })?;
    let retry_delivery = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            lineage: &retry,
            ..failing_delivery.delivery
        },
        ..failing_delivery
    };
    assert_eq!(
        assess_reference_selections(
            &universe,
            expected,
            &[delivery, retry_delivery],
            &comparisons,
            &objects,
            at
        )?
        .outcome(),
        EvidenceOutcome::Unstable,
    );
    let missing_object = coverage_assertion_with_payload(
        &fixture.expected,
        failing_identity,
        EvidencePayload::StaticInventory {
            inventory_digest: Sha256Digest::hash_content(b"unavailable inventory"),
            counts: EvidenceCounts::new(1, 0, 1, 0, 0, 0)?,
        },
    )?;
    let unavailable_retry = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &missing_object,
            ..retry_delivery.delivery
        },
        ..retry_delivery
    };
    let unavailable = assess_reference_selections(
        &universe,
        expected,
        &[delivery, unavailable_retry],
        &comparisons,
        &objects,
        at,
    )?;
    assert_eq!(unavailable.outcome(), EvidenceOutcome::Missing);
    assert_eq!(unavailable.matched_units(), 0);
    Ok(())
}

#[test]
fn reference_selection_matches_runtime_selector_and_observation_interval()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        FacetEvidence, FacetReason, FacetStatus, FacetVerification, ReferenceComparison,
        ReferenceExpectation, ReferenceObjects, WaiverContext, WaiverFacetFacts, WaiverRequest,
        assess_reference_selections, bind_expected_selections, evaluate_precise_facet_decision,
    };
    let (_root, fixture, required) =
        checked_count_coverage_fixture_for(false, EvidenceKind::RuntimeSnapshot)?;
    let universe = bind_expected_selections(
        required,
        BTreeMap::from([(
            fixture.expected.coordinate.clone(),
            vec![fixture.expected.selection.clone()],
        )]),
    )?;
    let fact = (
        SurfaceId::new("account.create.signup.otp")?,
        DimensionId::new("region")?,
        SelectorText::new("login")?,
    );
    let provider = ProviderId::new("provider.fixture")?;
    let comparisons = BTreeMap::from([(
        fixture.lineage.logical_case().clone(),
        ReferenceExpectation::Runtime {
            record_type: SelectorText::new("component")?,
            provider: provider.clone(),
            fact: fact.clone(),
            value: FactValue::Boolean(true),
        },
    )]);
    let evaluated_at = "2026-01-02T04:00:00Z".parse()?;
    let digest = fixture
        .expected
        .structural
        .runtime_facts_digest
        .ok_or("fixture runtime digest")?;
    for (observed_at, expected) in [
        (fixture.result.observed_at(), ReferenceComparison::Match),
        (evaluated_at, ReferenceComparison::IneligibleTime),
    ] {
        let snapshot = RuntimeFactsSnapshot::new(
            provider.clone(),
            fixture.result.subject().clone(),
            fixture.result.target().clone(),
            fixture.result.profile_values().values().cloned().collect(),
            observed_at,
            "2026-01-02T05:00:00Z".parse()?,
            vec![RuntimeFact::new(
                fact.0.clone(),
                fact.1.clone(),
                fact.2.clone(),
                FactValue::Boolean(true),
            )],
            "producer://runtime/fixture/snapshot".parse()?,
            TrustLevel::SignedCi,
            digest,
        )?;
        let objects = ReferenceObjects {
            runtime: BTreeMap::from([(digest, &snapshot)]),
            ..ReferenceObjects::default()
        };
        let report = assess_reference_selections(
            &universe,
            std::slice::from_ref(&fixture.expected),
            &[fixture.candidate()],
            &comparisons,
            &objects,
            evaluated_at,
        )?;
        assert_eq!(
            report.comparisons().values().next(),
            Some(&BTreeSet::from([expected]))
        );
        assert_eq!(report.acceptance(), EvidenceOutcome::Unknown);
        let context = WaiverContext {
            coordinate: fixture.expected.coordinate.clone(),
            identity: fixture.expected.identity,
            subject: fixture.result.subject().clone(),
            target: fixture.result.target().clone(),
            subjects: fixture.expected.subjects.clone(),
        };
        let input = FacetEvaluationInput {
            applicability: TruthValue::True,
            context_valid: true,
            coverage: CoverageStatus::Covered,
            outcome: EvidenceOutcome::Satisfied,
            freshness: FreshnessStatus::Fresh,
            trust: TrustEvaluation::Sufficient,
            structure: SupportingCheck::NotRequired,
            exposure: SupportingCheck::Passed,
            release: SupportingCheck::NotRequired,
            waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
        };
        let request = WaiverRequest {
            universe: &universe,
            context: &context,
            evaluated_on: evaluated_at.calendar_date(),
            controls: None,
        };
        let inputs = BTreeMap::new();
        let clock = FacetVerification {
            configuration: TrustConfigurationDigest::hash_content(b"runtime configuration"),
            evaluated_at,
            future_skew: Some(DurationMillis::new(1)?),
            inputs: &inputs,
        };
        let decision = |verification| {
            evaluate_precise_facet_decision(
                WaiverFacetFacts {
                    context: &context,
                    input: &input,
                },
                &request,
                &[],
                Some(FacetEvidence::Reference(&report)),
                verification,
            )
        };
        if expected == ReferenceComparison::Match {
            let replay = decision(FacetVerification {
                evaluated_at: snapshot.expires_at(),
                ..clock
            });
            assert_eq!(replay.status(), FacetStatus::Unknown);
            assert!(replay.reasons().contains(&FacetReason::EvaluationTime));
        } else {
            let blocked = decision(clock);
            assert_eq!(blocked.status(), FacetStatus::Unknown);
            assert!(blocked.reasons().contains(&FacetReason::ReferenceCount {
                matched: 0,
                minimum: report.history().constraints().effective_minimum(),
            }));
        }
    }
    Ok(())
}

#[test]
fn complete_grouped_matching_preserves_roles_subjects_and_rejected_relevance()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{RoleId, ScenarioParticipant};
    use eqm_engine::{
        CompleteCoverageError, CompleteCoverageMismatch, evaluate_complete_evidence_coverage,
    };
    for provider in [false, true] {
        let (_root, fixture) = checked_coverage_fixture(provider)?;
        let candidate = fixture.candidate();
        let accepted =
            evaluate_complete_evidence_coverage(&fixture.expected, &[candidate, candidate])?;
        assert_eq!(
            accepted.status(),
            CoverageStatus::Covered,
            "provider={provider}"
        );
        assert_eq!(
            accepted.eligible(),
            &BTreeSet::from([(fixture.identity, fixture.lineage.clone())])
        );
        assert!(accepted.rejected().is_empty());
        assert!(accepted.conflicts().is_empty());
        let mut wrong_roles = fixture
            .expected
            .subjects
            .clone()
            .ok_or("group subjects absent")?;
        let actor = wrong_roles
            .participants
            .iter()
            .next()
            .ok_or("participant absent")?
            .clone();
        wrong_roles.participants.remove(&actor);
        wrong_roles.participants.insert(ScenarioParticipant::new(
            actor.occurrence().clone(),
            RoleId::new("substituted_role")?,
            actor.subject().clone(),
        ));
        let mut missing_actor = fixture
            .expected
            .subjects
            .clone()
            .ok_or("group subjects absent")?;
        missing_actor.participants.remove(&actor);
        for claim in [
            eqm_engine::CompleteEvidenceCandidate {
                subjects: None,
                ..candidate
            },
            eqm_engine::CompleteEvidenceCandidate {
                subjects: Some(&wrong_roles),
                ..candidate
            },
            eqm_engine::CompleteEvidenceCandidate {
                subjects: Some(&missing_actor),
                ..candidate
            },
        ] {
            let rejected = evaluate_complete_evidence_coverage(&fixture.expected, &[claim, claim])?;
            assert_eq!(rejected.status(), CoverageStatus::Missing);
            assert!(rejected.eligible().is_empty());
            assert!(rejected.conflicts().is_empty());
            assert_eq!(
                rejected.rejected()[&fixture.result.id()],
                BTreeSet::from([CompleteCoverageMismatch::SubjectManifest])
            );
            let mixed =
                evaluate_complete_evidence_coverage(&fixture.expected, &[candidate, claim, claim])?;
            assert_eq!(mixed.status(), CoverageStatus::Covered);
            assert_eq!(mixed.eligible(), accepted.eligible());
            assert_eq!(
                evaluate_complete_evidence_coverage(&fixture.expected, &[claim, candidate, claim])?,
                mixed
            );
        }
        let mut incomplete = fixture.expected.clone();
        incomplete.subjects = None;
        assert_eq!(
            evaluate_complete_evidence_coverage(&incomplete, &[]),
            Err(CompleteCoverageError::InvalidExpectation)
        );
        let mut inconsistent = fixture.expected.clone();
        inconsistent.subjects = Some(missing_actor);
        assert_eq!(
            evaluate_complete_evidence_coverage(&inconsistent, &[]),
            Err(CompleteCoverageError::InvalidExpectation)
        );
    }
    Ok(())
}

#[test]
fn complete_grouped_matching_rejects_each_subject_assignment_substitution()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CompleteCoverageError, CompleteCoverageMismatch, evaluate_complete_evidence_coverage,
    };
    for provider in [false, true] {
        let (_root, fixture) = checked_coverage_fixture(provider)?;
        let original = fixture.expected.subjects.as_ref().ok_or("group manifest")?;
        let base = fixture.candidate();
        for axis in [
            "repository",
            "commit",
            "content",
            "configuration",
            "configuration_kind",
            "build",
            "artifact",
            "occurrence",
            "missing_content",
            "missing_build",
            "missing_artifact",
            "manifest_id",
            "manifest_revision",
        ] {
            let mut assignments = original.subjects.assignments().to_vec();
            let first = &assignments[0];
            let (target_configuration, provider_configuration) = if axis == "configuration_kind" {
                if first.target_configuration().is_some() {
                    (
                        None,
                        Some(ProviderConfigurationDigest::hash_content(b"wrong kind")),
                    )
                } else {
                    (
                        Some(TargetConfigurationDigest::hash_content(b"wrong kind")),
                        None,
                    )
                }
            } else if axis == "configuration" {
                if first.target_configuration().is_some() {
                    (
                        Some(TargetConfigurationDigest::hash_content(
                            b"other configuration",
                        )),
                        None,
                    )
                } else {
                    (
                        None,
                        Some(ProviderConfigurationDigest::hash_content(
                            b"other configuration",
                        )),
                    )
                }
            } else {
                (first.target_configuration(), first.provider_configuration())
            };
            assignments[0] = SubjectAssignment::new(
                if axis == "occurrence" {
                    OccurrenceId::new("foreign_actor")?
                } else {
                    first.occurrence().clone()
                },
                if axis == "repository" {
                    "https://example.com/other".parse()?
                } else {
                    first.repository().clone()
                },
                if axis == "commit" {
                    "b".repeat(40).parse()?
                } else {
                    first.source_commit().clone()
                },
                if axis == "missing_content" {
                    None
                } else if axis == "content" {
                    Some(Sha256Digest::hash_content(b"other source"))
                } else {
                    first.source_content()
                },
                target_configuration,
                provider_configuration,
                if axis == "missing_build" {
                    None
                } else if axis == "build" {
                    Some(SelectorText::new("other-build")?)
                } else {
                    first.build_id().cloned()
                },
                if axis == "missing_artifact" {
                    None
                } else if axis == "artifact" {
                    Some(Sha256Digest::hash_content(b"other artifact"))
                } else {
                    first.artifact_digest()
                },
            )?;
            let changed = eqm_engine::CoverageSubjectManifest {
                participants: original.participants.clone(),
                subjects: SubjectManifest::new(
                    if axis == "manifest_id" {
                        SelectorText::new("other_subjects")?
                    } else {
                        original.subjects.id().clone()
                    },
                    if axis == "manifest_revision" {
                        Revision::new(2)?
                    } else {
                        original.subjects.revision()
                    },
                    assignments,
                )?,
            };
            let rejected = eqm_engine::CompleteEvidenceCandidate {
                subjects: Some(&changed),
                ..base
            };
            let report = evaluate_complete_evidence_coverage(&fixture.expected, &[rejected])?;
            assert_eq!(
                report.status(),
                CoverageStatus::Missing,
                "{provider}/{axis}"
            );
            assert!(report.eligible().is_empty());
            assert!(report.conflicts().is_empty());
            assert_eq!(
                report.rejected()[&fixture.result.id()],
                BTreeSet::from([CompleteCoverageMismatch::SubjectManifest])
            );
            let mixed = evaluate_complete_evidence_coverage(
                &fixture.expected,
                &[rejected, base, rejected],
            )?;
            assert_eq!(mixed.status(), CoverageStatus::Covered);
            assert_eq!(
                mixed.eligible(),
                &BTreeSet::from([(fixture.identity, fixture.lineage.clone())])
            );
            assert_eq!(
                evaluate_complete_evidence_coverage(&fixture.expected, &[base, rejected])?,
                mixed
            );
            if matches!(
                axis,
                "configuration_kind"
                    | "occurrence"
                    | "missing_content"
                    | "missing_build"
                    | "missing_artifact"
            ) {
                let mut invalid_expected = fixture.expected.clone();
                invalid_expected.subjects = Some(changed);
                assert_eq!(
                    evaluate_complete_evidence_coverage(&invalid_expected, &[]),
                    Err(CompleteCoverageError::InvalidExpectation),
                    "{provider}/{axis}"
                );
            }
        }
        let mut inconsistent = fixture.expected.clone();
        inconsistent.structural.subject = EvidenceSubject::new(
            inconsistent.structural.subject.repository().clone(),
            inconsistent.structural.subject.repository_id_digest(),
            inconsistent.structural.subject.scope().clone(),
            inconsistent.structural.subject.source_commit().clone(),
            Some(SelectorText::new("unassociated-build")?),
            inconsistent.structural.subject.artifact_digest(),
            inconsistent
                .structural
                .subject
                .target_configuration_digest(),
        );
        assert_eq!(
            evaluate_complete_evidence_coverage(&inconsistent, &[]),
            Err(CompleteCoverageError::InvalidExpectation)
        );
        let mut flattened = fixture.expected.clone();
        flattened.coordinate.subject = match &flattened.coordinate.subject {
            ScopeSubject::Scenario(scope) => {
                ScopeSubject::TargetSet(scope.selected_targets().clone())
            }
            ScopeSubject::CheckedProvider(scope) => {
                ScopeSubject::Provider(scope.provider().clone())
            }
            _ => return Err("checked group".into()),
        };
        assert_eq!(
            evaluate_complete_evidence_coverage(&flattened, &[]),
            Err(CompleteCoverageError::InvalidExpectation)
        );
    }
    Ok(())
}

#[test]
fn complete_matching_enforces_delivery_and_context_work_boundaries() -> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CandidateNormalizationError, CompleteCoverageError, CompleteCoverageMismatch,
        evaluate_complete_evidence_coverage,
    };
    let (_root, mut fixture) = checked_coverage_fixture(false)?;
    fixture.expected.coordinate.subject = ScopeSubject::Target(TargetId::new("android")?);
    fixture.expected.subjects = None;
    let old = &fixture.expected.structural.subject;
    fixture.expected.structural.subject = EvidenceSubject::new(
        old.repository().clone(),
        old.repository_id_digest(),
        EvidenceScopeSubject::Target(TargetId::new("android")?),
        old.source_commit().clone(),
        old.build_id().cloned(),
        old.artifact_digest(),
        old.target_configuration_digest(),
    );
    fixture.result =
        coverage_assertion(&fixture.expected, fixture.identity, AttemptOutcome::Passed)?;
    let base = fixture.candidate();
    assert_eq!(
        evaluate_complete_evidence_coverage(&fixture.expected, &vec![base; 10_000])?.status(),
        CoverageStatus::Covered
    );
    assert_eq!(
        evaluate_complete_evidence_coverage(&fixture.expected, &vec![base; 10_001]),
        Err(CompleteCoverageError::Normalization(
            CandidateNormalizationError::LimitExceeded
        ))
    );
    // Literal boundary witness: 9,982 selected cases, one profile dimension,
    // one expected target and 64 foreign targets across 10,000 deliveries.
    // This consumes exactly the declared 1,000,000 context-work slots.
    let generated = (0..9981)
        .map(|i| LogicalCaseId::new(format!("case.c{i}")))
        .collect::<Result<Vec<_>, _>>()?;
    let cases = std::iter::once(fixture.lineage.logical_case().clone())
        .chain(generated)
        .collect();
    fixture.expected.selection = ExpectedSelectionManifest::new(
        fixture.expected.selection.source().clone(),
        EvidenceKind::Test,
        SelectionCountUnit::LogicalTestCase,
        cases,
        vec![],
        false,
    )?;
    let mut foreign = fixture.expected.coordinate.clone();
    foreign.subject = ScopeSubject::TargetSet(
        (0..64)
            .map(|i| TargetId::new(format!("target_{i}")))
            .collect::<Result<BTreeSet<_>, _>>()?,
    );
    let candidate = eqm_engine::CompleteEvidenceCandidate {
        coordinate: Some(&foreign),
        ..fixture.candidate()
    };
    let report = evaluate_complete_evidence_coverage(&fixture.expected, &vec![candidate; 10_000])?;
    assert_eq!(report.status(), CoverageStatus::Missing);
    assert!(report.eligible().is_empty());
    assert_eq!(
        report.rejected()[&fixture.result.id()],
        BTreeSet::from([CompleteCoverageMismatch::Coordinate])
    );
    let observations = eqm_engine::collect_logical_observations(
        std::slice::from_ref(&fixture.expected),
        &vec![candidate; 10_000],
    )?;
    assert_eq!(observations.status(), CoverageStatus::Missing);
    assert!(observations.observed().is_empty());
    assert_eq!(
        observations.missing()[fixture.expected.selection.source()],
        *fixture.expected.selection.selected()
    );
    assert_eq!(
        eqm_engine::collect_logical_observations(
            &[fixture.expected.clone(), fixture.expected.clone()],
            &vec![candidate; 10_000]
        ),
        Err(eqm_engine::LogicalObservationError::Matching(
            CompleteCoverageError::WorkLimitExceeded
        ))
    );

    foreign.subject = ScopeSubject::TargetSet(
        (0..65)
            .map(|i| TargetId::new(format!("target_{i}")))
            .collect::<Result<BTreeSet<_>, _>>()?,
    );
    let candidate = eqm_engine::CompleteEvidenceCandidate {
        coordinate: Some(&foreign),
        ..fixture.candidate()
    };
    assert_eq!(
        evaluate_complete_evidence_coverage(&fixture.expected, &vec![candidate; 10_000]),
        Err(CompleteCoverageError::WorkLimitExceeded)
    );
    Ok(())
}

#[test]
fn logical_observation_expectations_and_frozen_alternatives_are_checked()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{LogicalObservationError, collect_logical_observations};
    let (_root, fixture) = checked_coverage_fixture(false)?;
    let base = fixture.candidate();
    assert_eq!(
        collect_logical_observations(&[], &[base]),
        Err(LogicalObservationError::EmptyExpectations)
    );
    assert_eq!(
        collect_logical_observations(
            &[fixture.expected.clone(), fixture.expected.clone()],
            &[base]
        ),
        Err(LogicalObservationError::DuplicateSource)
    );
    let mut foreign = fixture.expected.clone();
    foreign.identity = ObligationDigest::hash_content(b"other context");
    assert_eq!(
        collect_logical_observations(&[fixture.expected.clone(), foreign], &[base]),
        Err(LogicalObservationError::Context)
    );
    let mut foreign = fixture.expected.clone();
    foreign.structural.policy_digest = Sha256Digest::hash_content(b"other policy");
    assert_eq!(
        collect_logical_observations(&[fixture.expected.clone(), foreign], &[]),
        Err(LogicalObservationError::Context)
    );
    let mut mixed = fixture.expected.clone();
    mixed.selection = ExpectedSelectionManifest::new(
        mixed.selection.source().clone(),
        EvidenceKind::StaticInventory,
        SelectionCountUnit::InventoryFact,
        vec![fixture.lineage.logical_case().clone()],
        vec![],
        false,
    )?;
    mixed.structural.kind = EvidenceKind::StaticInventory;
    assert_eq!(
        collect_logical_observations(&[fixture.expected.clone(), mixed], &[]),
        Err(LogicalObservationError::CountUnit)
    );
    // Explicit pure input-data alternative; it does not establish protected
    // authorization. The application preparation controls own that boundary.
    let a = LogicalCaseId::new("case.choice_a")?;
    let b = LogicalCaseId::new("case.choice_b")?;
    let alternative = FrozenSelectionAlternative::new(
        LogicalCaseId::new("group.choice")?,
        vec![
            (LogicalCaseId::new("option.a")?, vec![a.clone()]),
            (LogicalCaseId::new("option.b")?, vec![b.clone()]),
        ],
        LogicalCaseId::new("option.a")?,
    )?;
    let mut expected = fixture.expected.clone();
    expected.selection = ExpectedSelectionManifest::new(
        expected.selection.source().clone(),
        EvidenceKind::Test,
        SelectionCountUnit::LogicalTestCase,
        vec![fixture.lineage.logical_case().clone()],
        vec![alternative],
        false,
    )?;
    let a_lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(fixture.lineage.plan().clone()),
        campaign: Some(fixture.lineage.campaign().clone()),
        run: Some(fixture.lineage.run().clone()),
        logical_case: Some(a.clone()),
        attempt: Some(fixture.lineage.attempt().clone()),
    })?;
    let b_lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(fixture.lineage.plan().clone()),
        campaign: Some(fixture.lineage.campaign().clone()),
        run: Some(fixture.lineage.run().clone()),
        logical_case: Some(b.clone()),
        attempt: Some(fixture.lineage.attempt().clone()),
    })?;
    let a_candidate = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            lineage: &a_lineage,
            ..base.delivery
        },
        ..base
    };
    let b_candidate = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            lineage: &b_lineage,
            ..base.delivery
        },
        ..base
    };
    let incomplete = collect_logical_observations(
        std::slice::from_ref(&expected),
        &[base, b_candidate, b_candidate],
    )?;
    assert_eq!(incomplete.status(), CoverageStatus::Missing);
    assert_eq!(
        incomplete.observed(),
        &BTreeSet::from([fixture.lineage.logical_case().clone()])
    );
    assert_eq!(
        incomplete.missing()[expected.selection.source()],
        BTreeSet::from([a.clone()])
    );
    let complete = collect_logical_observations(
        std::slice::from_ref(&expected),
        &[b_candidate, base, a_candidate, a_candidate],
    )?;
    assert_eq!(complete.status(), CoverageStatus::Covered);
    assert_eq!(
        complete.observed(),
        &BTreeSet::from([fixture.lineage.logical_case().clone(), a])
    );
    assert!(complete.missing().values().all(BTreeSet::is_empty));
    assert_eq!(
        collect_logical_observations(&[expected], &[a_candidate, b_candidate, base])?,
        complete
    );
    Ok(())
}

#[test]
fn complete_matching_checks_selection_before_immutable_conflicts() -> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CompleteCoverageMismatch, CompleteEvidenceCandidate, evaluate_complete_evidence_coverage,
    };
    let (_root, fixture) = checked_coverage_fixture(false)?;
    let base = fixture.candidate();
    let failed_identity = SemanticEvidenceDigest::hash_content(b"synthetic pure failed assertion");
    let failed_record =
        coverage_assertion(&fixture.expected, failed_identity, AttemptOutcome::Failed)?;
    let failed = CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &failed_record,
            semantic_identity: failed_identity,
            raw_identity: RawObjectDigest::hash_content(b"synthetic failed raw"),
            ..base.delivery
        },
        ..base
    };
    let conflict = evaluate_complete_evidence_coverage(&fixture.expected, &[base, failed, base])?;
    assert_eq!(conflict.status(), CoverageStatus::Unknown);
    assert!(conflict.eligible().is_empty());
    let observations = eqm_engine::collect_logical_observations(
        std::slice::from_ref(&fixture.expected),
        &[base, failed, base],
    )?;
    assert_eq!(observations.status(), CoverageStatus::Unknown);
    assert!(observations.observed().is_empty());
    assert_eq!(
        observations.missing()[fixture.expected.selection.source()],
        BTreeSet::from([fixture.lineage.logical_case().clone()])
    );

    assert_eq!(
        conflict.conflicts(),
        &BTreeSet::from([(fixture.result.subject().clone(), fixture.lineage.clone())])
    );
    assert_eq!(
        evaluate_complete_evidence_coverage(&fixture.expected, &[failed, base, failed])?,
        conflict
    );
    for axis in [
        CompleteCoverageMismatch::Plan,
        CompleteCoverageMismatch::Campaign,
        CompleteCoverageMismatch::LogicalCase,
    ] {
        let changed = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(if axis == CompleteCoverageMismatch::Plan {
                PlanId::new("other.plan")?
            } else {
                fixture.lineage.plan().clone()
            }),
            campaign: Some(if axis == CompleteCoverageMismatch::Campaign {
                CampaignId::new("other.campaign")?
            } else {
                fixture.lineage.campaign().clone()
            }),
            run: Some(fixture.lineage.run().clone()),
            logical_case: Some(if axis == CompleteCoverageMismatch::LogicalCase {
                LogicalCaseId::new("other.case")?
            } else {
                fixture.lineage.logical_case().clone()
            }),
            attempt: Some(fixture.lineage.attempt().clone()),
        })?;
        let rejected_failure = CompleteEvidenceCandidate {
            delivery: eqm_engine::EvidenceNormalizationCandidate {
                lineage: &changed,
                ..failed.delivery
            },
            ..failed
        };
        let mixed = evaluate_complete_evidence_coverage(
            &fixture.expected,
            &[rejected_failure, base, rejected_failure],
        )?;
        assert_eq!(mixed.status(), CoverageStatus::Covered, "{axis:?}");
        assert!(mixed.conflicts().is_empty());
        assert_eq!(
            mixed.eligible(),
            &BTreeSet::from([(fixture.identity, fixture.lineage.clone())])
        );
        assert_eq!(
            mixed.rejected()[&failed_record.id()],
            BTreeSet::from([axis])
        );
        assert_eq!(
            evaluate_complete_evidence_coverage(&fixture.expected, &[base, rejected_failure])?,
            mixed
        );
    }
    for (run, attempt) in [
        (
            RunId::new("independent.run")?,
            fixture.lineage.attempt().clone(),
        ),
        (
            fixture.lineage.run().clone(),
            AttemptId::new("retry.attempt")?,
        ),
    ] {
        let changed = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(fixture.lineage.plan().clone()),
            campaign: Some(fixture.lineage.campaign().clone()),
            run: Some(run),
            logical_case: Some(fixture.lineage.logical_case().clone()),
            attempt: Some(attempt),
        })?;
        let history = CompleteEvidenceCandidate {
            delivery: eqm_engine::EvidenceNormalizationCandidate {
                lineage: &changed,
                ..failed.delivery
            },
            ..failed
        };
        let report = evaluate_complete_evidence_coverage(&fixture.expected, &[base, history])?;
        assert_eq!(report.status(), CoverageStatus::Covered);
        assert!(report.conflicts().is_empty());
        assert_eq!(report.eligible().len(), 2); // Eligibility is not passing outcome or observation credit.
    }
    Ok(())
}

fn finalize(loaded: &LoadedWorkspace) -> Result<FinalizedWorkspaceGraph, Box<dyn Error>> {
    let graph = resolve_graph(loaded.graph_input().clone(), loaded.source_map())?;
    let digests: FragmentDigestMap = graph
        .fragments()
        .iter()
        .map(|(key, value)| Ok((key.clone(), canonicalize_fragment(value)?.digest())))
        .collect::<Result<_, Box<dyn Error>>>()?;
    Ok(expand_fragments(graph, &digests, loaded.source_map())?)
}

fn bindings(
    requirement: &str,
    scenario: &str,
    revision: u64,
) -> Result<RequirementScenarioBindings, Box<dyn Error>> {
    Ok(RequirementScenarioBindings::new(vec![(
        FullRequirementId::new(requirement)?,
        ScenarioRef::new(ScenarioId::new(scenario)?, Revision::new(revision)?),
    )])?)
}

fn universe(
    graph: &FinalizedWorkspaceGraph,
    map: &RequirementScenarioBindings,
    region: Option<&str>,
) -> Result<RequiredUniverse, Box<dyn Error>> {
    universe_at_policy_revision(graph, map, region, 1)
}

fn universe_at_policy_revision(
    graph: &FinalizedWorkspaceGraph,
    map: &RequirementScenarioBindings,
    region: Option<&str>,
    policy_revision: u64,
) -> Result<RequiredUniverse, Box<dyn Error>> {
    universe_in_context(graph, map, region, policy_revision, None)
}

fn universe_in_context(
    graph: &FinalizedWorkspaceGraph,
    map: &RequirementScenarioBindings,
    region: Option<&str>,
    policy_revision: u64,
    release_context: Option<eqm_domain::Sha256Digest>,
) -> Result<RequiredUniverse, Box<dyn Error>> {
    universe_with_authority(
        graph,
        map,
        region,
        policy_revision,
        release_context,
        (
            EvaluationMode::PullRequest,
            AuthorityOrigin::TrustedInvocation,
        ),
    )
}

fn universe_with_authority(
    graph: &FinalizedWorkspaceGraph,
    map: &RequirementScenarioBindings,
    region: Option<&str>,
    policy_revision: u64,
    release_context: Option<eqm_domain::Sha256Digest>,
    (mode, origin): (EvaluationMode, AuthorityOrigin),
) -> Result<RequiredUniverse, Box<dyn Error>> {
    let (selection, context) = fixture_selection(graph, region, policy_revision, mode, origin)?;
    Ok(derive_required_universe_with_scope_bindings(
        graph,
        &selection,
        &context,
        release_context,
        map,
    )?)
}

fn fixture_selection<'a>(
    graph: &'a FinalizedWorkspaceGraph,
    region: Option<&str>,
    policy_revision: u64,
    mode: EvaluationMode,
    origin: AuthorityOrigin,
) -> Result<(eqm_engine::SelectedPolicyProfiles<'a>, ApplicabilityContext), Box<dyn Error>> {
    let request = PolicyProfileRequest::new(
        origin,
        PolicyRef::new(
            PolicyId::new("consumer.critical_flow")?,
            Revision::new(policy_revision)?,
        ),
        vec![ProfileRequest::new(
            ProfileId::new("audience.default")?,
            Revision::new(1)?,
            vec![(
                DimensionId::new("region")?,
                region.map(SymbolicValueId::new).transpose()?,
            )],
        )?],
    )?;
    let selection = select_policy_profiles(graph.graph(), mode, Some(&request), None)?;
    let profile = graph
        .graph()
        .profiles()
        .get(&(ProfileId::new("audience.default")?, Revision::new(1)?))
        .ok_or("fixture profile absent")?;
    let context = ApplicabilityContext::new(
        profile,
        BTreeMap::from([(
            DimensionId::new("region")?,
            region.map(SymbolicValueId::new).transpose()?,
        )]),
    )?;
    Ok((selection, context))
}

// Synthetic facet facts establish only scope completeness, never real evidence
// trust, product integration or operational release acceptance.
fn passing_facet_input() -> FacetEvaluationInput {
    FacetEvaluationInput {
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
    }
}

fn evaluated(universe: &RequiredUniverse) -> Result<eqm_engine::EvaluatedFacets, ConformanceError> {
    evaluate_required_facets(
        universe,
        universe
            .coordinates()
            .iter()
            .cloned()
            .map(|key| (key, passing_facet_input()))
            .collect(),
    )
}

#[test]
fn grouped_selection_rejects_a_genuine_participant_on_another_targets_binding()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{AttemptOutcome, EvidenceSubject, SemanticEvidenceDigest};
    use eqm_engine::{
        LogicalCountConstraintError, assess_logical_count_constraints, bind_expected_selections,
        evaluate_complete_evidence_coverage,
    };
    let (_root, mut fixture, universe) = checked_count_coverage_fixture(false)?;
    let key = &fixture.expected.coordinate;
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
    )?;
    let group = fixture.expected.subjects.as_ref().ok_or("group manifest")?;
    let target = TargetId::new("ios")?;
    let participant = group
        .participants
        .iter()
        .find(|participant| participant.subject() == &ScenarioSubject::Target(target.clone()))
        .ok_or("other genuine participant")?;
    let assignment = group
        .subjects
        .assignments()
        .iter()
        .find(|item| item.occurrence() == participant.occurrence())
        .ok_or("exact subject assignment")?;
    let original = &fixture.expected.structural.subject;
    fixture.expected.structural.target = target;
    fixture.expected.structural.subject = EvidenceSubject::new(
        assignment.repository().clone(),
        original.repository_id_digest(),
        original.scope().clone(),
        assignment.source_commit().clone(),
        assignment.build_id().cloned(),
        assignment.artifact_digest(),
        assignment
            .target_configuration()
            .ok_or("exact target configuration")?
            .as_digest(),
    );
    fixture.identity =
        SemanticEvidenceDigest::hash_content(b"other participant on original binding");
    fixture.result =
        coverage_assertion(&fixture.expected, fixture.identity, AttemptOutcome::Passed)?;
    let delivery = fixture.candidate();
    assert_eq!(
        evaluate_complete_evidence_coverage(&fixture.expected, &[delivery])?.status(),
        CoverageStatus::Covered
    );
    assert_eq!(
        assess_logical_count_constraints(
            &universe,
            std::slice::from_ref(&fixture.expected),
            &[delivery]
        ),
        Err(LogicalCountConstraintError::FrozenSelection),
    );
    Ok(())
}

#[test]
fn participant_aggregation_preserves_group_denominators_and_complete_blocking_decisions()
-> Result<(), Box<dyn Error>> {
    use eqm_engine::{
        FacetStatus, FacetVerification, PreciseParticipantFacet, WaiverContext, WaiverFacetFacts,
        aggregate_participant_conformance, evaluate_precise_participants,
    };
    for provider in [false, true] {
        let (_root, fixture, universe) = checked_count_coverage_fixture(provider)?;
        let group = &fixture.expected.coordinate;
        let required = universe
            .coordinates()
            .iter()
            .cloned()
            .map(|key| (key, passing_facet_input()))
            .collect::<BTreeMap<_, _>>();
        let mut omitted = required.clone();
        omitted.remove(group);
        let omission = aggregate_participant_conformance(CompletePolicyResolution::new(
            universe.clone(),
            evaluate_required_facets(&universe, omitted)?,
        )?);
        assert_eq!(
            omission.targets().keys().cloned().collect::<BTreeSet<_>>(),
            *universe.policy().required_targets()
        );
        let foreign = TargetId::new("foreign")?;
        assert!(omission.target(&foreign).is_none());
        assert_eq!(
            evaluate_complete_target_conformance(&foreign, omission.resolution()),
            Err(ConformanceError::UnexpectedTarget),
        );
        let context = WaiverContext {
            coordinate: group.clone(),
            identity: fixture.expected.identity,
            subject: fixture.expected.structural.subject.clone(),
            target: fixture.expected.structural.target.clone(),
            subjects: fixture.expected.subjects.clone(),
        };
        let false_input = FacetEvaluationInput {
            applicability: TruthValue::False,
            ..passing_facet_input()
        };
        let evaluated_at = "2026-01-02T03:00:00Z".parse()?;
        let configuration = eqm_domain::TrustConfigurationDigest::hash_content(b"fixture trust");
        let unverified = BTreeMap::new();
        let precise = PreciseParticipantFacet {
            facts: WaiverFacetFacts {
                context: &context,
                input: &false_input,
            },
            expected: &context,
            controls: None,
            waivers: &[],
            evidence: None,
            campaign: None,
            verification: FacetVerification {
                configuration,
                evaluated_at,
                future_skew: Some(eqm_domain::DurationMillis::new(1)?),
                inputs: &unverified,
            },
        };
        let asserted_false = evaluate_precise_participants(
            &universe,
            evaluated_at,
            configuration,
            BTreeMap::from([(group.clone(), precise)]),
        )?;
        let reference = reference_evaluation::evaluate(
            &universe,
            evaluated_at,
            configuration,
            [(group.clone(), precise)],
        )?;
        reference_evaluation::assert_matches(&reference, &asserted_false);
        assert_eq!(
            asserted_false.resolution().facets()[group],
            FacetStatus::Unknown
        );
        let mut asserted_false = required.clone();
        asserted_false.insert(group.clone(), false_input);
        let result = CompletePolicyResolution::new(
            universe.clone(),
            evaluate_required_facets(&universe, asserted_false)?,
        )?;
        assert_eq!(result.facets()[group], FacetStatus::Unknown);

        for outcome in [EvidenceOutcome::Failed, EvidenceOutcome::Unknown] {
            let mut supplied = required.clone();
            supplied.get_mut(group).ok_or("group input")?.outcome = outcome;
            let full = aggregate_participant_conformance(CompletePolicyResolution::new(
                universe.clone(),
                evaluate_required_facets(&universe, supplied)?,
            )?);
            assert_eq!(
                full.resolution().facets()[group],
                if outcome == EvidenceOutcome::Failed {
                    FacetStatus::Failed
                } else {
                    FacetStatus::Unknown
                }
            );
            for (target, participant) in full.targets() {
                let affected = group.subject.participates(target);
                assert_eq!(participant.required().contains(group), affected);
                assert!(participant.missing().is_empty());
                assert_eq!(
                    participant.status(),
                    if affected {
                        TargetConformance::Nonconformant
                    } else {
                        TargetConformance::Conformant
                    }
                );
                assert_eq!(
                    omission
                        .target(target)
                        .ok_or("target")?
                        .missing()
                        .contains(group),
                    affected
                );
            }
        }
    }
    Ok(())
}

fn scene(universe: &RequiredUniverse) -> Result<&eqm_engine::ScenarioScope, Box<dyn Error>> {
    universe
        .coordinates()
        .iter()
        .find_map(|key| match &key.subject {
            ScopeSubject::Scenario(scope) if key.requirement.as_str() == REQUIREMENT => Some(scope),
            _ => None,
        })
        .ok_or_else(|| "exact scenario coordinate absent".into())
}

fn provider_definition(root: &Path) -> Result<(), Box<dyn Error>> {
    fs::write(
        root.join("eqm/contracts/provider.required.toml"),
        r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/provider.schema.json"
id = "provider.required"
configuration_digest = "sha256:071ca2227754705837aa3ef9748ed59e9f8a015fd765c42f391a4cbc271c6d5e"
owners = ["owner://team/providers"]
"#,
    )?;
    Ok(())
}

fn provider_workspace(
    root: &Path,
    assignment: bool,
    unrelated: bool,
) -> Result<(), Box<dyn Error>> {
    provider_definition(root)?;
    let path = root.join("eqm.toml");
    let text = fs::read_to_string(&path)?.replace(
        "[targets.android]",
        "[targets.android]\ndepends_on = [\"ios\"]",
    );
    let mut text = if assignment {
        text.replace(
            "[targets.ios]",
            "[targets.ios]\nproviders = [\"provider.required\"]",
        )
    } else {
        text
    };
    if unrelated {
        fs::create_dir_all(root.join("targets/web"))?;
        text.push_str("\n[targets.web]\nroot = \"targets/web\"\nplatform = \"web\"\nframework = \"fixture\"\nowners = [\"owner://team/web\"]\n");
        let policy = root.join("eqm/policies/consumer.critical_flow.toml");
        fs::write(
            &policy,
            fs::read_to_string(&policy)?.replace(
                "required_targets = [\"android\", \"ios\"]",
                "required_targets = [\"android\", \"ios\", \"web\"]",
            ),
        )?;
    }
    fs::write(path, text)?;
    Ok(())
}

#[test]
fn exact_scene_preserves_repeated_actors_and_omission_cannot_pass() -> Result<(), Box<dyn Error>> {
    let (_root, loaded) = support::loaded_example()?;
    let graph = finalize(&loaded)?;
    let required = universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
    assert!(required.unresolved().is_empty());
    let scope = scene(&required)?;
    assert_eq!(
        scope.scenario(),
        &ScenarioRef::new(ScenarioId::new(SCENARIO)?, Revision::new(1)?)
    );
    assert_eq!(scope.participants().len(), 3);
    assert_eq!(scope.participants().iter().filter(|actor| matches!(actor.subject(), ScenarioSubject::Target(id) if id.as_str() == "android")).count(), 2);
    assert_eq!(scope.dependencies().len(), 1);
    assert_eq!(
        scope.selected_targets(),
        &BTreeSet::from([TargetId::new("android")?, TargetId::new("ios")?])
    );
    assert!(!required.coordinates().iter().any(|key| matches!(
        key.subject,
        ScopeSubject::TargetSet(_) | ScopeSubject::Provider(_)
    )));
    let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
    for target in ["android", "ios"] {
        assert_eq!(
            evaluate_complete_target_conformance(&TargetId::new(target)?, &complete)?,
            TargetConformance::Conformant
        );
    }
    let mut facts = required
        .coordinates()
        .iter()
        .filter(|key| !matches!(key.subject, ScopeSubject::Scenario(_)))
        .cloned()
        .map(|key| {
            (
                key,
                FacetEvaluationInput {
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
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let partial = evaluate_required_facets(&required, std::mem::take(&mut facts))?;
    let incomplete = CompletePolicyResolution::new(required, partial)?;
    assert_eq!(
        evaluate_complete_target_conformance(&TargetId::new("android")?, &incomplete),
        Err(ConformanceError::IncompletePolicyResolution)
    );
    Ok(())
}

#[test]
fn absent_map_never_creates_implicit_end_to_end_scope() -> Result<(), Box<dyn Error>> {
    let (_root, loaded) = support::loaded_example()?;
    let graph = finalize(&loaded)?;
    let empty = RequirementScenarioBindings::new(Vec::new())?;
    let required = universe(&graph, &empty, Some("us"))?;
    assert!(!required.coordinates().iter().any(|key| matches!(
        key.subject,
        ScopeSubject::Scenario(_) | ScopeSubject::TargetSet(_)
    )));
    assert!(
        required
            .unresolved()
            .iter()
            .any(|coordinate| coordinate.requirement.as_str() == REQUIREMENT
                && coordinate.subject.is_none()
                && coordinate.reason == UnresolvedReason::MissingScopeAuthority)
    );
    let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
    for target in ["android", "ios"] {
        assert_eq!(
            evaluate_complete_target_conformance(&TargetId::new(target)?, &complete)?,
            TargetConformance::Nonconformant
        );
    }
    // Execute the production no-map wrapper as well, rather than merely a
    // helper-created empty map.
    let request = PolicyProfileRequest::new(
        AuthorityOrigin::TrustedInvocation,
        PolicyRef::new(PolicyId::new("consumer.critical_flow")?, Revision::new(1)?),
        vec![ProfileRequest::new(
            ProfileId::new("audience.default")?,
            Revision::new(1)?,
            vec![(
                DimensionId::new("region")?,
                Some(SymbolicValueId::new("us")?),
            )],
        )?],
    )?;
    let selection = select_policy_profiles(
        graph.graph(),
        EvaluationMode::PullRequest,
        Some(&request),
        None,
    )?;
    let context = ApplicabilityContext::from_profiles(
        selection
            .profiles()
            .values()
            .map(|selected| {
                let definition = graph
                    .graph()
                    .profiles()
                    .get(&(selected.id().clone(), selected.revision()))
                    .ok_or("profile")?;
                Ok((definition, selected.values()))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?,
    )?;
    assert_eq!(
        derive_required_universe(&graph, &selection, &context, None)?,
        required
    );
    Ok(())
}

#[test]
fn unknown_incompatible_and_wrong_revision_bindings_reject_exactly() -> Result<(), Box<dyn Error>> {
    let (_root, loaded) = support::loaded_example()?;
    let graph = finalize(&loaded)?;
    universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
    for (requirement, scenario, revision, expected) in [
        (
            "account.create.signup.otp#missing",
            SCENARIO,
            1,
            ScopeBindingFailure::UnknownRequirement,
        ),
        (
            "account.create.signup.identifier#email_default",
            SCENARIO,
            1,
            ScopeBindingFailure::NotEndToEnd,
        ),
        (
            REQUIREMENT,
            "scenario.missing",
            1,
            ScopeBindingFailure::UnknownScenario,
        ),
        (
            REQUIREMENT,
            SCENARIO,
            2,
            ScopeBindingFailure::UnknownScenario,
        ),
    ] {
        let error = universe(
            &graph,
            &bindings(requirement, scenario, revision)?,
            Some("us"),
        )
        .err()
        .ok_or("invalid binding admitted")?;
        assert_eq!(
            error.downcast_ref::<ObligationError>(),
            Some(&ObligationError::InvalidScopeBinding {
                requirement: FullRequirementId::new(requirement)?,
                scenario: ScenarioRef::new(ScenarioId::new(scenario)?, Revision::new(revision)?),
                reason: expected,
            })
        );
    }
    Ok(())
}

#[test]
fn false_unknown_and_mixed_scene_participation_preserves_every_occurrence()
-> Result<(), Box<dyn Error>> {
    for (case, expected) in [
        ("false", UnresolvedReason::NotApplicable),
        ("unknown", UnresolvedReason::UnknownParticipation),
        ("mixed", UnresolvedReason::UnknownParticipation),
    ] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            let path = root.join("eqm/contracts/participation.signup.otp_advance.toml");
            let mut text = fs::read_to_string(&path)?;
            if case == "unknown" {
                text = text.replace(
                    "always = true",
                    "dimension = \"region\"\noperator = \"eq\"\nvalue = \"us\"",
                );
            } else {
                text = text.replace("always = true", "always = false");
                if case == "mixed" {
                    text = text.replace(
                        "targets = [\"android\", \"ios\"]",
                        "targets = [\"android\"]",
                    );
                    fs::write(
                        root.join("eqm/contracts/participation.scene_ios.toml"),
                        format!(
                            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/participation.schema.json\"\nid = \"participation.scene_ios\"\nrequirement = \"{REQUIREMENT}\"\ntargets = [\"ios\"]\n[applicability]\nalways = true\n"
                        ),
                    )?;
                }
            }
            fs::write(path, text)?;
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let required = universe(
            &graph,
            &bindings(REQUIREMENT, SCENARIO, 1)?,
            if case == "unknown" { None } else { Some("us") },
        )?;
        assert!(
            !required
                .coordinates()
                .iter()
                .any(|key| matches!(key.subject, ScopeSubject::Scenario(_)))
        );
        let coordinate = required
            .unresolved()
            .iter()
            .find(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
            .ok_or("scene outcome missing")?;
        assert_eq!(coordinate.reason, expected, "{case}");
        let Some(ScopeSubject::Scenario(scope)) = &coordinate.subject else {
            return Err("scene authority was lost".into());
        };
        assert_eq!(scope.participants().len(), 3, "{case}");
        assert_eq!(scope.dependencies().len(), 1, "{case}");
        assert_eq!(scope.selected_targets().len(), 2, "{case}");
        assert_eq!(scope.participation().len(), 2, "{case}");
        if case == "mixed" {
            assert_eq!(
                scope.participation().get(&TargetId::new("android")?),
                Some(&TruthValue::False)
            );
            assert_eq!(
                scope.participation().get(&TargetId::new("ios")?),
                Some(&TruthValue::True)
            );
        }
    }
    Ok(())
}

#[test]
fn outside_cohort_actors_stay_visible_without_enlarging_required_targets()
-> Result<(), Box<dyn Error>> {
    for unknown_actor in [false, true] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            let policy = root.join("eqm/policies/consumer.critical_flow.toml");
            fs::write(
                &policy,
                fs::read_to_string(&policy)?.replace(
                    "required_targets = [\"android\", \"ios\"]",
                    "required_targets = [\"android\"]",
                ),
            )?;
            if unknown_actor {
                let participation =
                    root.join("eqm/contracts/participation.signup.otp_advance.toml");
                fs::write(
                    &participation,
                    fs::read_to_string(&participation)?.replace(
                        "targets = [\"android\", \"ios\"]",
                        "targets = [\"android\"]",
                    ),
                )?;
            }
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let required = universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
        let scope = if unknown_actor {
            let coordinate = required
                .unresolved()
                .iter()
                .find(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
                .ok_or("unknown actor absent")?;
            assert_eq!(coordinate.reason, UnresolvedReason::UnknownParticipation);
            let Some(ScopeSubject::Scenario(scope)) = &coordinate.subject else {
                return Err("scene lost".into());
            };
            scope
        } else {
            scene(&required)?
        };
        assert_eq!(scope.participants().len(), 3);
        assert_eq!(
            scope.selected_targets(),
            &BTreeSet::from([TargetId::new("android")?])
        );
        assert!(
            !required.coordinates().iter().any(
                |key| matches!(&key.subject, ScopeSubject::Target(id) if id.as_str() == "ios")
            )
        );
        let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
        assert_eq!(
            evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
            if unknown_actor {
                TargetConformance::Nonconformant
            } else {
                TargetConformance::Conformant
            }
        );
    }
    Ok(())
}

#[test]
fn provider_closure_uses_declared_paths_and_ignores_unrelated_participation()
-> Result<(), Box<dyn Error>> {
    let (_root, loaded) = support::loaded_example_with(|root| {
        provider_workspace(root, true, true)?;
        let contract = root.join("eqm/contracts/auth.signup.otp.toml");
        fs::write(
            &contract,
            fs::read_to_string(&contract)?.replace(
                "scope = \"end_to_end\"",
                "scope = \"shared_provider\"\nprovider = \"provider.required\"",
            ),
        )?;
        Ok(())
    })?;
    let graph = finalize(&loaded)?;
    let required = universe(
        &graph,
        &RequirementScenarioBindings::new(Vec::new())?,
        Some("us"),
    )?;
    let key = required
        .coordinates()
        .iter()
        .find(|key| matches!(key.subject, ScopeSubject::CheckedProvider(_)))
        .ok_or("provider missing")?;
    let ScopeSubject::CheckedProvider(scope) = &key.subject else {
        return Err("provider scope lost".into());
    };
    assert_eq!(
        scope.dependers(),
        &BTreeSet::from([TargetId::new("android")?, TargetId::new("ios")?])
    );
    assert_eq!(
        scope.assignments(),
        &BTreeSet::from([TargetId::new("ios")?])
    );
    assert_eq!(
        scope.dependencies(),
        &BTreeSet::from([(TargetId::new("android")?, TargetId::new("ios")?)])
    );
    assert!(!key.subject.participates(&TargetId::new("web")?));
    assert!(required.unresolved().iter().any(|coordinate| matches!(&coordinate.subject, Some(ScopeSubject::Target(id)) if id.as_str() == "web")));
    assert!(
        !required
            .unresolved()
            .iter()
            .any(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
    );
    let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
    assert_eq!(
        evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
        TargetConformance::Conformant
    );
    Ok(())
}

#[test]
fn provider_only_scene_requires_actual_assigned_dependers() -> Result<(), Box<dyn Error>> {
    for assignment in [true, false] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            provider_workspace(root, assignment, false)?;
            fs::write(
                root.join("eqm/contracts/scenario.fixture_signup.toml"),
                format!(
                    "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json\"\nid = \"{SCENARIO}\"\nrevision = 1\n[[participants]]\nid = \"mailer\"\nrole = \"provider\"\n[participants.subject]\nprovider = \"provider.required\"\n"
                ),
            )?;
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let required = universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
        if assignment {
            let scope = scene(&required)?;
            assert_eq!(scope.participants().len(), 1);
            assert_eq!(scope.selected_targets().len(), 2);
            assert_eq!(scope.provider_dependencies().len(), 1);
            assert!(required.unresolved().is_empty());
        } else {
            assert!(required.unresolved().iter().any(|coordinate| coordinate.requirement.as_str() == REQUIREMENT
                && coordinate.reason == UnresolvedReason::MissingScopeAuthority
                && matches!(&coordinate.subject, Some(ScopeSubject::Scenario(scope)) if scope.participants().len() == 1)));
            let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
            assert_eq!(
                evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
                TargetConformance::Nonconformant
            );
        }
    }
    Ok(())
}

#[test]
fn extra_valid_binding_does_not_enlarge_scope_or_erase_private_map_provenance()
-> Result<(), Box<dyn Error>> {
    let (_root, loaded) = support::loaded_example_with(|root| {
        let source = fs::read_to_string(root.join("eqm/contracts/auth.signup.otp.toml"))?;
        let extra = source
            .replace(
                "id = \"account.create.signup.otp\"",
                "id = \"account.create.signup.extra\"",
            )
            .replace(
                "[[fragments]]",
                "[requirements.applicability]\nalways = false\n\n[[fragments]]",
            );
        fs::write(root.join("eqm/contracts/extra.toml"), extra)?;
        let journey = root.join("eqm/contracts/auth.signup.toml");
        let original = fs::read_to_string(&journey)?;
        let expanded = original.replace("surfaces = [\"account.create.signup.identifier\", \"account.create.signup.otp\"]", "surfaces = [\"account.create.signup.identifier\", \"account.create.signup.otp\", \"account.create.signup.extra\"]");
        fs::write(
            journey,
            format!(
                "{expanded}\n[[transitions]]\nfrom = \"account.create.signup.otp\"\nto = \"account.create.signup.extra\"\ntrigger = \"fixture_next\"\n"
            ),
        )?;
        Ok(())
    })?;
    let graph = finalize(&loaded)?;
    let base = bindings(REQUIREMENT, SCENARIO, 1)?;
    let mut entries = base
        .bindings()
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Vec<_>>();
    entries.push((
        FullRequirementId::new("account.create.signup.extra#valid_code_advances")?,
        ScenarioRef::new(ScenarioId::new(SCENARIO)?, Revision::new(1)?),
    ));
    let extra = RequirementScenarioBindings::new(entries)?;
    let baseline = universe(&graph, &base, Some("us"))?;
    let extended = universe(&graph, &extra, Some("us"))?;
    assert_eq!(baseline.coordinates(), extended.coordinates());
    assert_ne!(baseline.scope_bindings(), extended.scope_bindings());
    let facts = evaluated(&baseline)?;
    CompletePolicyResolution::new(baseline.clone(), facts.clone())?;
    assert_eq!(
        CompletePolicyResolution::new(extended, facts),
        Err(ConformanceError::ForeignEvaluationContext)
    );
    Ok(())
}

#[test]
fn provider_missing_assignment_and_actual_depender_unknown_cannot_pass()
-> Result<(), Box<dyn Error>> {
    for case in ["valid", "unassigned", "unknown"] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            provider_workspace(root, case != "unassigned", false)?;
            let contract = root.join("eqm/contracts/auth.signup.otp.toml");
            fs::write(
                &contract,
                fs::read_to_string(&contract)?.replace(
                    "scope = \"end_to_end\"",
                    "scope = \"shared_provider\"\nprovider = \"provider.required\"",
                ),
            )?;
            if case == "unknown" {
                let path = root.join("eqm/contracts/participation.signup.otp_advance.toml");
                fs::write(
                    &path,
                    fs::read_to_string(&path)?
                        .replace("targets = [\"android\", \"ios\"]", "targets = [\"ios\"]"),
                )?;
            }
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let required = universe(
            &graph,
            &RequirementScenarioBindings::new(Vec::new())?,
            Some("us"),
        )?;
        if case == "valid" {
            assert!(required.unresolved().is_empty());
            assert!(
                required
                    .coordinates()
                    .iter()
                    .any(|key| matches!(key.subject, ScopeSubject::CheckedProvider(_)))
            );
        } else {
            let unresolved = required
                .unresolved()
                .iter()
                .find(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
                .ok_or("provider unknown omitted")?;
            assert_eq!(
                unresolved.reason,
                if case == "unassigned" {
                    UnresolvedReason::MissingScopeAuthority
                } else {
                    UnresolvedReason::UnknownParticipation
                }
            );
            if case == "unknown" {
                assert!(
                    matches!(&unresolved.subject, Some(ScopeSubject::CheckedProvider(scope))
                    if scope.dependers().len() == 2 && scope.participation().get(&TargetId::new("android")?) == Some(&TruthValue::Unknown))
                );
            }
        }
        let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
        assert_eq!(
            evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
            if case == "valid" {
                TargetConformance::Conformant
            } else {
                TargetConformance::Nonconformant
            }
        );
    }
    Ok(())
}

#[test]
fn scenario_outside_entire_policy_cohort_retains_scope_but_cannot_pass()
-> Result<(), Box<dyn Error>> {
    for outside_only in [false, true] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            let path = root.join("eqm/policies/consumer.critical_flow.toml");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace(
                    "required_targets = [\"android\", \"ios\"]",
                    "required_targets = [\"android\"]",
                ),
            )?;
            support::write_scenario(root, if outside_only { &["ios"] } else { &["android"] })?;
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let required = universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
        if outside_only {
            let unresolved = required
                .unresolved()
                .iter()
                .find(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
                .ok_or("outside-only scene disappeared")?;
            assert_eq!(unresolved.reason, UnresolvedReason::MissingScopeAuthority);
            assert!(
                matches!(&unresolved.subject, Some(ScopeSubject::Scenario(scope))
                if scope.selected_targets().is_empty() && scope.participants().len() == 2 && scope.dependencies().len() == 1)
            );
        } else {
            assert_eq!(scene(&required)?.selected_targets().len(), 1);
        }
        let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
        assert_eq!(
            evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
            if outside_only {
                TargetConformance::Nonconformant
            } else {
                TargetConformance::Conformant
            }
        );
    }
    Ok(())
}

#[test]
fn legacy_waiver_cannot_flatten_exact_scenario_subject() -> Result<(), Box<dyn Error>> {
    use eqm_domain::{
        EvidenceScopeSubject, Extensions, IssueRef, Waiver, WaiverId, WaiverProfileScope,
        WaiverReason, WaiverScope,
    };
    use eqm_engine::{WaivableStatus, WaiverInvalidReason, evaluate_waivers};
    let (_root, loaded) = support::loaded_example()?;
    let graph = finalize(&loaded)?;
    let required = universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
    let key = required
        .coordinates()
        .iter()
        .find(|key| matches!(key.subject, ScopeSubject::Scenario(_)))
        .ok_or("scene")?;
    let ScopeSubject::Scenario(scene) = &key.subject else {
        return Err("scene".into());
    };
    let legacy = ScopeSubject::TargetSet(scene.selected_targets().clone());
    let template = graph
        .graph()
        .waivers()
        .values()
        .next()
        .ok_or("waiver template")?;
    let scope = WaiverScope::new(
        EvidenceScopeSubject::TargetSet(scene.selected_targets().clone()),
        key.unit.clone(),
        key.requirement.clone(),
        vec![key.facet],
        key.profiles
            .values()
            .map(|selected| {
                Ok(WaiverProfileScope::new(
                    selected.id().clone(),
                    selected
                        .values()
                        .iter()
                        .map(|(dimension, value)| {
                            Ok((dimension.clone(), value.clone().ok_or("unknown")?))
                        })
                        .collect::<Result<Vec<_>, Box<dyn Error>>>()?,
                )?)
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?,
    )?;
    // Synthetic scope-boundary control only, no production waiver is created.
    let waiver = Waiver::new(
        WaiverId::new("waiver.synthetic_scope")?,
        Revision::new(1)?,
        template.owners().iter().cloned().collect(),
        key.policy.clone(),
        scope,
        WaiverReason::new("Synthetic exact scope regression")?,
        "issue://SCOPE-1".parse::<IssueRef>()?,
        template.approvers().iter().cloned().collect(),
        template.starts_on(),
        template.expires_on(),
        template.controls().iter().copied().collect(),
        Extensions::default(),
    )?;
    let policy = graph
        .graph()
        .policies()
        .get(&(key.policy.clone(), key.policy_revision))
        .ok_or("policy")?;
    let evaluated_on = "2026-08-15".parse()?;
    let evaluate = |key| {
        evaluate_waivers(
            &[&waiver],
            policy,
            key,
            WaivableStatus::Missing,
            evaluated_on,
            template.approvers(),
            template.controls(),
        )
    };
    let mut reference = key.clone();
    reference.subject = legacy;
    assert_eq!(
        evaluate(&reference),
        WaiverEvaluation::Waived(waiver.id().clone())
    );
    assert_eq!(
        evaluate(key),
        WaiverEvaluation::NotApplied(BTreeMap::from([(
            waiver.id().clone(),
            BTreeSet::from([WaiverInvalidReason::Subject])
        )]))
    );
    Ok(())
}

#[test]
fn precise_facet_decision_retains_conflicts_check_gaps_and_a_contributing_waiver()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        ExecutableSelectionReason, FacetEvidence, FacetReason, FacetStatus, FacetVerification,
        VerificationBinding, VerificationCheck, VerificationDimension, VerificationFacts,
        VerificationObject, VerificationReason, WaiverApproval, WaiverCandidate, WaiverContext,
        WaiverControls, WaiverFacetFacts, WaiverRequest, assess_executable_selections,
        bind_expected_selections, evaluate_precise_facet_decision,
    };
    let (fixture_root, fixture, universe) =
        complete_reference_fixture_with(EvidenceKind::Test, |root| {
            let path = root.join("eqm/bindings/android.fixture_otp.toml");
            let text = fs::read_to_string(&path)?;
            let (_, evidence) = text.split_once("[[evidence]]").ok_or("evidence")?;
            let second = evidence
                .replace("identifier_behavior", "identifier_second")
                .replace("signupIdentifierDefaultsToEmail", "signupIdentifierSecond");
            fs::write(path, format!("{text}\n[[evidence]]{second}"))?;
            Ok(())
        })?;
    let key = &fixture.expected.coordinate;
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
    )?;
    let expected = std::slice::from_ref(&fixture.expected);
    let delivery = fixture.candidate();
    let selected = assess_executable_selections(&universe, expected, &[delivery])?;
    let context = WaiverContext {
        coordinate: key.clone(),
        identity: fixture.expected.identity,
        subject: fixture.result.subject().clone(),
        target: fixture.result.target().clone(),
        subjects: fixture.expected.subjects.clone(),
    };
    let input = FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: CoverageStatus::Covered,
        outcome: EvidenceOutcome::Satisfied,
        freshness: FreshnessStatus::Stale,
        trust: TrustEvaluation::Sufficient,
        structure: SupportingCheck::NotRequired,
        exposure: SupportingCheck::Missing,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    };
    let controls = BTreeSet::from([Facet::Behavior]);
    let request = WaiverRequest {
        universe: &universe,
        context: &context,
        evaluated_on: "2026-08-15".parse()?,
        controls: Some(WaiverControls {
            context: &context,
            satisfied: &controls,
        }),
    };
    let facts = WaiverFacetFacts {
        context: &context,
        input: &input,
    };
    let evaluated_at = "2026-08-15T00:00:00Z".parse()?;
    let future_skew = Some(DurationMillis::new(1)?);
    let configuration =
        TrustConfigurationDigest::hash_content(b"fixture protected trust configuration");
    let assess = |inputs, evidence, candidates| {
        evaluate_precise_facet_decision(
            facts,
            &request,
            candidates,
            Some(evidence),
            FacetVerification {
                configuration,
                evaluated_at,
                future_skew,
                inputs,
            },
        )
    };
    let missing_facts = BTreeMap::new();
    let unknown = assess(&missing_facts, FacetEvidence::Executable(&selected), &[]);
    assert_eq!(unknown.status(), FacetStatus::Unknown);
    assert!(
        unknown
            .reasons()
            .contains(&FacetReason::Trust(TrustEvaluation::Unknown))
    );
    assert!(
        unknown
            .reasons()
            .contains(&FacetReason::Freshness(FreshnessStatus::Stale))
    );
    assert!(
        unknown
            .reasons()
            .contains(&FacetReason::Exposure(SupportingCheck::Missing))
    );
    assert_eq!(unknown.verification().len(), 1);
    assert!(
        unknown.verification()[0]
            .reasons()
            .contains(&VerificationReason::MissingFacts)
    );

    let binding = VerificationBinding {
        object: VerificationObject::Evidence(fixture.identity),
        obligation: fixture.expected.identity,
        subject: fixture.result.subject().clone(),
        grouped_subjects: fixture.expected.subjects.clone().map(std::sync::Arc::new),
        trust_configuration: configuration,
        evaluated_at,
    };
    let independently_checked = VerificationFacts {
        binding: binding.clone(),
        checks: VerificationDimension::ALL
            .into_iter()
            .map(|dimension| (dimension, VerificationCheck::Passed))
            .collect(),
        effective_trust: Some(TrustLevel::SignedCi),
        source_content: None,
    };
    let independently_assessed = BTreeMap::from([(binding, Some(&independently_checked))]);
    assert_eq!(
        assess(
            &independently_assessed,
            FacetEvidence::Executable(&selected),
            &[]
        )
        .status(),
        FacetStatus::Stale,
    );

    let conflicting_identity = SemanticEvidenceDigest::hash_content(b"contradictory failure");
    let failure = coverage_assertion(
        &fixture.expected,
        conflicting_identity,
        AttemptOutcome::Failed,
    )?;
    let conflict = eqm_engine::CompleteEvidenceCandidate {
        delivery: eqm_engine::EvidenceNormalizationCandidate {
            result: &failure,
            semantic_identity: conflicting_identity,
            raw_identity: RawObjectDigest::hash_content(b"conflicting transport"),
            ..delivery.delivery
        },
        ..delivery
    };
    let conflicted = assess_executable_selections(&universe, expected, &[delivery, conflict])?;
    let unknown = assess(
        &independently_assessed,
        FacetEvidence::Executable(&conflicted),
        &[],
    );
    assert_eq!(unknown.status(), FacetStatus::Unknown);
    assert!(unknown.reasons().contains(&FacetReason::Executable(
        ExecutableSelectionReason::ImmutableConflict
    )));
    for outcome in [AttemptOutcome::Passed, AttemptOutcome::Failed] {
        assert!(unknown.reasons().contains(&FacetReason::Executable(
            ExecutableSelectionReason::Terminal(outcome)
        )));
    }
    assert_eq!(unknown.verification().len(), 2);
    assert!(unknown.verification().iter().any(|assessment| {
        assessment
            .reasons()
            .contains(&VerificationReason::MissingFacts)
    }));

    let (_root, loaded) = support::loaded_example()?;
    let graph = finalize(&loaded)?;
    let template = graph
        .graph()
        .waivers()
        .values()
        .next()
        .ok_or("waiver template")?;
    let scope = WaiverScope::new(
        context.subject.scope().clone(),
        key.unit.clone(),
        key.requirement.clone(),
        vec![key.facet],
        template.scope().profiles().values().cloned().collect(),
    )?;
    let waiver = Waiver::new(
        WaiverId::new("waiver.synthetic_decision")?,
        Revision::new(1)?,
        template.owners().iter().cloned().collect(),
        key.policy.clone(),
        scope,
        WaiverReason::new("Synthetic decision regression")?,
        "issue://SCOPE-1".parse()?,
        template.approvers().iter().cloned().collect(),
        template.starts_on(),
        template.expires_on(),
        template.controls().iter().copied().collect(),
        Extensions::default(),
    )?;
    let approval = WaiverApproval {
        origin: AuthorityOrigin::ProtectedBaseline,
        waiver: &waiver,
        context: &context,
        approvers: template.approvers(),
    };
    let candidates = [WaiverCandidate {
        waiver: &waiver,
        approval: Some(&approval),
    }];
    let applied = assess(
        &independently_assessed,
        FacetEvidence::Executable(&selected),
        &candidates,
    );
    assert_eq!(applied.provisional(), FacetStatus::Stale);
    assert_eq!(applied.status(), FacetStatus::Waived);
    assert!(
        applied
            .reasons()
            .contains(&FacetReason::Freshness(FreshnessStatus::Stale))
    );
    assert_eq!(
        applied
            .waiver()
            .and_then(|report| report.contributing.as_ref()),
        Some(waiver.id())
    );
    let policy = eqm_engine::CampaignPolicy {
        coordinate: key.clone(),
        identity: context.identity,
        origin: universe.authority_origin(),
        plan: fixture.lineage.plan().clone(),
        eligible: BTreeSet::from([fixture.lineage.campaign().clone()]),
        supersessions: BTreeSet::new(),
    };
    let campaign =
        eqm_engine::assess_authorized_campaign(&universe, expected, Some(&policy), &[delivery])?;
    let precise = eqm_engine::PreciseParticipantFacet {
        facts,
        expected: &context,
        controls: request.controls,
        waivers: &candidates,
        evidence: Some(FacetEvidence::Executable(&selected)),
        campaign: Some(&campaign),
        verification: FacetVerification {
            configuration,
            evaluated_at,
            future_skew,
            inputs: &independently_assessed,
        },
    };
    let reference = reference_evaluation::evaluate(
        &universe,
        evaluated_at,
        configuration,
        [(key.clone(), precise)],
    )?;
    let actual = eqm_engine::evaluate_precise_participants(
        &universe,
        evaluated_at,
        configuration,
        BTreeMap::from([(key.clone(), precise)]),
    )?;
    reference_evaluation::assert_matches(&reference, &actual);
    assert_eq!(reference.decisions[key].status(), FacetStatus::Waived);
    assert_eq!(reference.targets.len(), 2);
    for assessment in reference.targets.values() {
        assert_eq!(
            assessment.status,
            TargetConformance::ConditionallyConformant
        );
        assert_eq!(assessment.waivers, BTreeSet::from([waiver.id().clone()]));
        assert_eq!(assessment.required, BTreeSet::from([key.clone()]));
        assert!(assessment.missing.is_empty());
    }

    let unauthorized = eqm_engine::evaluate_precise_participants(
        &universe,
        evaluated_at,
        configuration,
        BTreeMap::from([(
            key.clone(),
            eqm_engine::PreciseParticipantFacet {
                campaign: None,
                ..precise
            },
        )]),
    )?;
    let unauthorized = &unauthorized.resolution().decisions()[key];
    assert_eq!(unauthorized.status(), FacetStatus::Unknown);
    assert!(
        unauthorized
            .waiver()
            .is_none_or(|report| report.contributing.is_none())
    );

    let replay_graph = finalize(&eqm_manifest::load_workspace(fixture_root.path(), None)?)?;
    for (mode, origin, golden) in [
        (
            EvaluationMode::PullRequest,
            AuthorityOrigin::TrustedInvocation,
            FacetStatus::Waived,
        ),
        (
            EvaluationMode::Development,
            AuthorityOrigin::CandidateLocal,
            FacetStatus::Unknown,
        ),
    ] {
        let other = universe_with_authority(
            &replay_graph,
            universe.scope_bindings(),
            Some("us"),
            1,
            None,
            (mode, origin),
        )?;
        let other = bind_expected_selections(
            other,
            BTreeMap::from([(key.clone(), vec![fixture.expected.selection.clone()])]),
        )?;
        let replay = eqm_engine::assess_authorized_campaign(
            &other,
            expected,
            Some(&eqm_engine::CampaignPolicy {
                origin,
                ..policy.clone()
            }),
            &[delivery],
        )?;
        assert_eq!(replay.history(), campaign.history());
        assert_eq!(
            replay.matches_universe(&universe),
            golden == FacetStatus::Waived
        );
        let input = eqm_engine::PreciseParticipantFacet {
            campaign: Some(&replay),
            ..precise
        };
        let oracle = reference_evaluation::evaluate(
            &universe,
            evaluated_at,
            configuration,
            [(key.clone(), input)],
        )?;
        let actual = eqm_engine::evaluate_precise_participants(
            &universe,
            evaluated_at,
            configuration,
            BTreeMap::from([(key.clone(), input)]),
        )?;
        reference_evaluation::assert_matches(&oracle, &actual);
        let decision = &actual.resolution().decisions()[key];
        assert_eq!(decision.status(), golden);
        assert_eq!(
            decision
                .waiver()
                .and_then(|report| report.contributing.as_ref()),
            (golden == FacetStatus::Waived).then_some(waiver.id()),
        );
        if golden == FacetStatus::Unknown {
            assert!(
                actual
                    .targets()
                    .values()
                    .all(|target| target.status() == TargetConformance::Nonconformant)
            );
        }
    }

    let mut second = fixture.expected.clone();
    let mut source = second.selection.source().clone();
    source.specification = EvidenceSpecId::new("identifier_second")?;
    let definition =
        &replay_graph.graph().bindings()[&source.binding].evidence()[&source.specification];
    source.specification_digest = eqm_manifest::canonicalize_evidence_spec_v2(definition)?.digest();
    second.structural.evidence_spec_id = source.specification.clone();
    second.structural.evidence_spec_digest = source.specification_digest.as_digest();
    second.selection = ExpectedSelectionManifest::new(
        source,
        EvidenceKind::Test,
        SelectionCountUnit::LogicalTestCase,
        vec![LogicalCaseId::new("fixture.second")?],
        vec![],
        false,
    )?;
    let two_expected = [fixture.expected.clone(), second];
    let manifests = two_expected
        .iter()
        .map(|expected| expected.selection.clone())
        .collect::<Vec<_>>();
    let multiple = bind_expected_selections(
        universe.clone(),
        BTreeMap::from([(key.clone(), manifests.clone())]),
    )?;
    let reversed = bind_expected_selections(
        universe.clone(),
        BTreeMap::from([(key.clone(), manifests.into_iter().rev().collect())]),
    )?;
    let empty_campaign =
        eqm_engine::assess_authorized_campaign(&reversed, &two_expected, Some(&policy), &[])?;
    let empty_selection = assess_executable_selections(&multiple, &two_expected, &[])?;
    assert!(empty_campaign.matches_universe(&multiple));
    assert_eq!(empty_campaign.history(), Some(empty_selection.history()));
    let prior_fresh = FacetEvaluationInput {
        freshness: FreshnessStatus::Fresh,
        ..input.clone()
    };
    for (at, golden) in [
        (evaluated_at, FacetStatus::Waived),
        ("2026-08-15T23:59:60Z".parse()?, FacetStatus::Unknown),
    ] {
        let empty = eqm_engine::PreciseParticipantFacet {
            campaign: Some(&empty_campaign),
            evidence: Some(FacetEvidence::Executable(&empty_selection)),
            facts: WaiverFacetFacts {
                context: &context,
                input: &prior_fresh,
            },
            verification: FacetVerification {
                evaluated_at: at,
                inputs: &missing_facts,
                ..precise.verification
            },
            ..precise
        };
        let result = eqm_engine::evaluate_precise_participants(
            &multiple,
            at,
            configuration,
            BTreeMap::from([(key.clone(), empty)]),
        )?;
        let oracle =
            reference_evaluation::evaluate(&multiple, at, configuration, [(key.clone(), empty)])?;
        reference_evaluation::assert_matches(&oracle, &result);
        let decision = &result.resolution().decisions()[key];
        assert_eq!(decision.status(), golden);
        let contributing = decision
            .waiver()
            .and_then(|report| report.contributing.as_ref());
        assert_eq!(
            contributing,
            (golden == FacetStatus::Waived).then_some(waiver.id())
        );
    }

    let mut expected_runtime = fixture.expected.clone();
    let runtime_digest = Sha256Digest::hash_content(b"mandatory runtime object");
    expected_runtime.structural.runtime_facts_digest = Some(runtime_digest);
    let missing_delivery = assess_executable_selections(&universe, &[expected_runtime], &[])?;
    let unresolved = assess(
        &missing_facts,
        FacetEvidence::Executable(&missing_delivery),
        &candidates,
    );
    assert_eq!(unresolved.status(), FacetStatus::Unknown);
    assert!(
        unresolved
            .waiver()
            .and_then(|report| report.contributing.as_ref())
            .is_none()
    );
    assert!(unresolved.verification().iter().any(|assessment| {
        assessment.binding().object == VerificationObject::Runtime(runtime_digest)
            && assessment
                .reasons()
                .contains(&VerificationReason::MissingFacts)
    }));

    let foreign_context = WaiverContext {
        identity: ObligationDigest::hash_content(b"foreign prepared context"),
        ..context.clone()
    };
    let mut supposedly_inapplicable = input.clone();
    supposedly_inapplicable.applicability = TruthValue::False;
    let foreign = evaluate_precise_facet_decision(
        WaiverFacetFacts {
            context: &foreign_context,
            input: &supposedly_inapplicable,
        },
        &WaiverRequest {
            context: &foreign_context,
            ..request
        },
        &[],
        Some(FacetEvidence::Executable(&selected)),
        FacetVerification {
            configuration,
            evaluated_at,
            future_skew,
            inputs: &missing_facts,
        },
    );
    assert_eq!(foreign.status(), FacetStatus::Unknown);
    assert!(
        foreign
            .reasons()
            .contains(&FacetReason::Applicability(TruthValue::False))
    );
    assert!(foreign.reasons().contains(&FacetReason::Context));
    Ok(())
}

#[test]
fn precise_waiver_evaluation_requires_complete_group_subject_assignments()
-> Result<(), Box<dyn Error>> {
    use eqm_engine::{
        FacetStatus, WaiverContext, WaiverFacetFacts, WaiverRequest, evaluate_facet_waivers,
    };
    for provider in [false, true] {
        let (_root, fixture, universe) = checked_count_coverage_fixture(provider)?;
        let mut context = WaiverContext {
            coordinate: fixture.expected.coordinate.clone(),
            identity: fixture.expected.identity,
            subject: fixture.expected.structural.subject.clone(),
            target: fixture.expected.structural.target.clone(),
            subjects: fixture.expected.subjects.clone(),
        };
        let input = FacetEvaluationInput {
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
        };
        let evaluated_on = "2026-08-15".parse()?;
        let assess = |context: &WaiverContext| {
            evaluate_facet_waivers(
                WaiverFacetFacts {
                    context,
                    input: &input,
                },
                &WaiverRequest {
                    context,
                    universe: &universe,
                    evaluated_on,
                    controls: None,
                },
                &[],
            )
        };
        assert_eq!(assess(&context).status, FacetStatus::Missing);
        let _ = context
            .subjects
            .as_mut()
            .ok_or("group manifest")?
            .participants
            .pop_first();
        assert_eq!(assess(&context).status, FacetStatus::Unknown);
        context.subjects = None;
        assert_eq!(assess(&context).status, FacetStatus::Unknown);
    }
    Ok(())
}

#[test]
fn false_provider_depender_is_not_promoted_by_an_unknown_depender() -> Result<(), Box<dyn Error>> {
    let (_root, loaded) = support::loaded_example_with(|root| {
        provider_workspace(root, true, false)?;
        let path = root.join("eqm/contracts/auth.signup.otp.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace(
                "scope = \"end_to_end\"",
                "scope = \"shared_provider\"\nprovider = \"provider.required\"",
            ),
        )?;
        let path = root.join("eqm/contracts/participation.signup.otp_advance.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)?
                .replace(
                    "targets = [\"android\", \"ios\"]",
                    "targets = [\"android\"]",
                )
                .replace("always = true", "always = false"),
        )?;
        Ok(())
    })?;
    let graph = finalize(&loaded)?;
    let required = universe(
        &graph,
        &RequirementScenarioBindings::new(Vec::new())?,
        Some("us"),
    )?;
    let unresolved = required
        .unresolved()
        .iter()
        .find(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
        .ok_or("provider unknown")?;
    assert_eq!(unresolved.reason, UnresolvedReason::UnknownParticipation);
    let subject = unresolved.subject.as_ref().ok_or("subject")?;
    assert!(!subject.participates(&TargetId::new("android")?));
    assert!(subject.participates(&TargetId::new("ios")?));
    let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
    assert_eq!(
        evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
        TargetConformance::Conformant
    );
    assert_eq!(
        evaluate_complete_target_conformance(&TargetId::new("ios")?, &complete)?,
        TargetConformance::Nonconformant
    );
    Ok(())
}

#[test]
fn unknown_requirement_and_false_coordinate_participation_is_visible_not_applicable()
-> Result<(), Box<dyn Error>> {
    for scope in ["each_target", "shared_provider", "end_to_end"] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            if scope == "shared_provider" {
                provider_workspace(root, true, false)?;
            }
            let path = root.join("eqm/contracts/auth.signup.otp.toml");
            let replacement = if scope == "shared_provider" {
                "scope = \"shared_provider\"\nprovider = \"provider.required\"".to_owned()
            } else {
                format!("scope = \"{scope}\"")
            };
            fs::write(&path,fs::read_to_string(&path)?.replace("scope = \"end_to_end\"",&replacement).replace("facets = [\"behavior\"]","facets = [\"behavior\"]\n[requirements.applicability]\ndimension = \"region\"\noperator = \"eq\"\nvalue = \"us\""))?;
            let path = root.join("eqm/contracts/participation.signup.otp_advance.toml");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace("always = true", "always = false"),
            )?;
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let map = if scope == "end_to_end" {
            bindings(REQUIREMENT, SCENARIO, 1)?
        } else {
            RequirementScenarioBindings::new(Vec::new())?
        };
        let required = universe(&graph, &map, None)?;
        let outcomes = required
            .unresolved()
            .iter()
            .filter(|coordinate| coordinate.requirement.as_str() == REQUIREMENT)
            .collect::<Vec<_>>();
        assert!(!outcomes.is_empty(), "{scope}");
        assert!(
            outcomes
                .iter()
                .all(|coordinate| coordinate.reason == UnresolvedReason::NotApplicable),
            "{scope}: {outcomes:?}"
        );
        assert!(
            !required
                .coordinates()
                .iter()
                .any(|key| key.requirement.as_str() == REQUIREMENT)
        );
        let at = support::evaluation_time()?;
        let trust =
            eqm_domain::TrustConfigurationDigest::hash_content(b"fixture trust configuration");
        let reference = reference_evaluation::evaluate(&required, at, trust, [])?;
        let actual =
            eqm_engine::evaluate_precise_participants(&required, at, trust, BTreeMap::new())?;
        reference_evaluation::assert_matches(&reference, &actual);
        assert!(
            outcomes
                .iter()
                .all(|coordinate| reference.unresolved.contains(*coordinate))
        );
    }
    Ok(())
}

#[test]
fn unknown_requirement_cannot_hide_outside_scene_or_unassigned_provider()
-> Result<(), Box<dyn Error>> {
    for provider in [false, true] {
        let (_root, loaded) = support::loaded_example_with(|root| {
            let path = root.join("eqm/policies/consumer.critical_flow.toml");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace(
                    "required_targets = [\"android\", \"ios\"]",
                    "required_targets = [\"android\"]",
                ),
            )?;
            support::write_scenario(root, &["ios"])?;
            if provider {
                provider_workspace(root, false, false)?;
            }
            let path = root.join("eqm/contracts/auth.signup.otp.toml");
            let text=fs::read_to_string(&path)?.replace("facets = [\"behavior\"]","facets = [\"behavior\"]\n[requirements.applicability]\ndimension = \"region\"\noperator = \"eq\"\nvalue = \"us\"");
            fs::write(
                path,
                if provider {
                    text.replace(
                        "scope = \"end_to_end\"",
                        "scope = \"shared_provider\"\nprovider = \"provider.required\"",
                    )
                } else {
                    text
                },
            )?;
            Ok(())
        })?;
        let graph = finalize(&loaded)?;
        let map = if provider {
            RequirementScenarioBindings::new(Vec::new())?
        } else {
            bindings(REQUIREMENT, SCENARIO, 1)?
        };
        let required = universe(&graph, &map, None)?;
        assert!(
            required
                .unresolved()
                .iter()
                .any(|coordinate| coordinate.requirement.as_str() == REQUIREMENT
                    && coordinate.reason == UnresolvedReason::MissingScopeAuthority)
        );
        let complete = CompletePolicyResolution::new(required.clone(), evaluated(&required)?)?;
        assert_eq!(
            evaluate_complete_target_conformance(&TargetId::new("android")?, &complete)?,
            TargetConformance::Nonconformant
        );
    }
    Ok(())
}

#[test]
fn checked_count_constraints_reject_foreign_requests_and_observation_context()
-> Result<(), Box<dyn Error>> {
    use eqm_engine::{
        LogicalCountConstraintError as Error, LogicalCountConstraintStatus as Status,
        assess_logical_count_constraints, bind_expected_selections, collect_logical_observations,
        validate_logical_count_context,
    };
    for provider in [false, true] {
        let (_root, fixture, required) = checked_count_coverage_fixture(provider)?;
        let expected = vec![fixture.expected.clone()];
        let required = bind_expected_selections(
            required,
            BTreeMap::from([(
                fixture.expected.coordinate.clone(),
                vec![fixture.expected.selection.clone()],
            )]),
        )?;
        let observed = collect_logical_observations(&expected, &[fixture.candidate()])?;
        let assessed =
            assess_logical_count_constraints(&required, &expected, &[fixture.candidate()])?;
        assert_eq!(assessed.policy_minimum().get(), 1);
        assert_eq!(assessed.effective_minimum().get(), 1);
        assert_eq!(assessed.capacity(), 1);
        assert_eq!(assessed.status(), Status::CapacityMet);
        assert_eq!(assessed.observations(), &observed);
        // Engine fixtures are explicit structural data; application tests bind
        // actual S054 identities and S059 bytes. Neither proves independent trust.
        assert_eq!(
            validate_logical_count_context(&required, &[]),
            Err(Error::EmptyExpectations)
        );
        assert_eq!(
            validate_logical_count_context(
                &required,
                &vec![fixture.expected.clone(); eqm_engine::MAX_CANDIDATE_DELIVERIES + 1]
            ),
            Err(Error::Bound)
        );
        assert_eq!(
            validate_logical_count_context(
                &required,
                &[fixture.expected.clone(), fixture.expected.clone()]
            ),
            Err(Error::FrozenSelection)
        );
        let mut changed = fixture.expected.clone();
        changed.coordinate.policy_revision = Revision::new(99)?;
        assert_eq!(
            validate_logical_count_context(&required, &[changed]),
            Err(Error::Coordinate)
        );
        let mut changed = fixture.expected.clone();
        changed.selection = eqm_domain::ExpectedSelectionManifest::new(
            changed.selection.source().clone(),
            eqm_domain::EvidenceKind::Test,
            eqm_domain::SelectionCountUnit::LogicalTestCase,
            vec![eqm_domain::LogicalCaseId::new("case.foreign")?],
            vec![],
            false,
        )?;
        assert_eq!(
            validate_logical_count_context(&required, &[changed]),
            Err(Error::FrozenSelection)
        );
        let missing = assess_logical_count_constraints(&required, &expected, &[])?;
        assert_eq!(missing.status(), Status::Missing);
        // The old reusable-report route is absent: collection always uses the
        // complete validated frozen expectations inside the count operation.
        let second = eqm_domain::LogicalCaseId::new("case.frozen_second")?;
        let mut full = fixture.expected.clone();
        full.selection = eqm_domain::ExpectedSelectionManifest::new(
            full.selection.source().clone(),
            eqm_domain::EvidenceKind::Test,
            eqm_domain::SelectionCountUnit::LogicalTestCase,
            vec![fixture.lineage.logical_case().clone(), second.clone()],
            vec![],
            false,
        )?;
        let complete_universe = bind_expected_selections(
            required.clone(),
            BTreeMap::from([(full.coordinate.clone(), vec![full.selection.clone()])]),
        )?;
        let weaker_report = collect_logical_observations(&expected, &[fixture.candidate()])?;
        assert_eq!(weaker_report.status(), CoverageStatus::Covered);
        let full_expected = vec![full];
        let retained = assess_logical_count_constraints(
            &complete_universe,
            &full_expected,
            &[fixture.candidate()],
        )?;
        assert_eq!(retained.status(), Status::Missing);
        assert_eq!(retained.capacity(), 1);
        assert_eq!(
            retained.observations().missing()[fixture.expected.selection.source()],
            BTreeSet::from([second])
        );
        assert_eq!(
            assess_logical_count_constraints(&complete_universe, &expected, &[fixture.candidate()]),
            Err(Error::FrozenSelection)
        );
        for axis in 0..2 {
            let mut changed = fixture.expected.clone();
            if axis == 0 {
                changed.structural.policy_digest =
                    eqm_domain::Sha256Digest::hash_content(b"foreign policy facts");
            } else {
                let base = &changed.structural.subject;
                changed.structural.subject = eqm_domain::EvidenceSubject::new(
                    base.repository().clone(),
                    base.repository_id_digest(),
                    base.scope().clone(),
                    base.source_commit().clone(),
                    base.build_id().cloned(),
                    Some(eqm_domain::Sha256Digest::hash_content(b"foreign artifact")),
                    base.target_configuration_digest(),
                );
            }
            let identity = eqm_domain::SemanticEvidenceDigest::hash_content(if axis == 0 {
                b"foreign policy assertion"
            } else {
                b"foreign subject assertion"
            });
            let result =
                coverage_assertion(&changed, identity, eqm_domain::AttemptOutcome::Passed)?;
            let mut candidate = fixture.candidate();
            candidate.delivery.result = &result;
            candidate.delivery.semantic_identity = identity;
            let rejected = assess_logical_count_constraints(&required, &expected, &[candidate])?;
            assert_eq!(rejected.status(), Status::Missing);
            assert_eq!(rejected.capacity(), 0);
            assert!(
                !rejected.observations().matching()[fixture.expected.selection.source()]
                    .rejected()
                    .is_empty()
            );
        }
        let mut candidate = fixture.candidate();
        candidate.subjects = None;
        let grouped = assess_logical_count_constraints(&required, &expected, &[candidate])?;
        assert_eq!(grouped.status(), Status::Missing);
        assert_eq!(grouped.capacity(), 0);
        assert_eq!(
            grouped.observations().matching()[fixture.expected.selection.source()].rejected()
                [&fixture.result.id()],
            BTreeSet::from([eqm_engine::CompleteCoverageMismatch::SubjectManifest])
        );
    }
    Ok(())
}

#[test]
fn frozen_count_work_includes_unselected_alternatives_across_all_sources()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{
        EvidenceKind, EvidenceSpecId, ExpectedSelectionManifest, FrozenSelectionAlternative,
        LogicalCaseId, SelectionCountUnit,
    };
    use eqm_engine::{
        LogicalCountConstraintError as Error, bind_expected_selections,
        validate_logical_count_context,
    };
    let (_root, loaded) = support::loaded_example_with(|root| {
        let path = root.join("eqm/bindings/android.fixture_otp.toml");
        let original = fs::read_to_string(root.join("eqm/bindings/android.auth_signup.toml"))?
            .replace("binding.android.auth_signup", "binding.android.fixture_otp")
            .replace(
                "account.create.signup.identifier#email_default",
                REQUIREMENT,
            )
            .replace(
                "account.create.signup.identifier",
                "account.create.signup.otp",
            );
        let evidence = original.split_once("[[evidence]]").ok_or("evidence")?.1;
        let mut text = original.clone();
        for index in 1..7 {
            text.push_str("\n[[evidence]]");
            text.push_str(
                &evidence.replace("identifier_behavior", &format!("identifier_extra_{index}")),
            );
        }
        fs::write(path, text)?;
        Ok(())
    })?;
    let graph = finalize(&loaded)?;
    let required = universe(&graph, &bindings(REQUIREMENT, SCENARIO, 1)?, Some("us"))?;
    let key = required
        .coordinates()
        .iter()
        .find(|key| {
            key.requirement.as_str() == REQUIREMENT
                && key.facet == eqm_domain::Facet::Behavior
                && matches!(key.subject, ScopeSubject::Scenario(_))
        })
        .ok_or("scenario")?
        .clone();
    let fixture = coverage_fixture(&graph, key.clone())?;
    let binding = graph
        .graph()
        .bindings()
        .get(&fixture.expected.selection.source().binding)
        .ok_or("binding")?;
    let unselected = (0..79_999)
        .map(|index| LogicalCaseId::new(format!("case.unselected_{index}")))
        .collect::<Result<Vec<_>, _>>()?;
    let mut expected = Vec::new();
    for index in 0..7 {
        let specification = if index == 0 {
            EvidenceSpecId::new("identifier_behavior")?
        } else {
            EvidenceSpecId::new(format!("identifier_extra_{index}"))?
        };
        let definition = binding
            .evidence()
            .get(&specification)
            .ok_or("actual definition")?;
        let mut value = fixture.expected.clone();
        value.structural.evidence_spec_id = specification.clone();
        let digest = eqm_manifest::canonicalize_evidence_spec_v2(definition)?.digest();
        value.structural.evidence_spec_digest = digest.as_digest();
        let mut source = value.selection.source().clone();
        source.specification = specification;
        source.specification_digest = digest;
        value.selection = ExpectedSelectionManifest::new(
            source,
            EvidenceKind::Test,
            SelectionCountUnit::LogicalTestCase,
            vec![],
            vec![FrozenSelectionAlternative::new(
                LogicalCaseId::new("group.count")?,
                vec![
                    (
                        LogicalCaseId::new("option.selected")?,
                        vec![fixture.lineage.logical_case().clone()],
                    ),
                    (LogicalCaseId::new("option.unselected")?, unselected.clone()),
                ],
                LogicalCaseId::new("option.selected")?,
            )?],
            false,
        )?;
        assert_eq!(value.selection.selected().len(), 1);
        expected.push(value);
    }
    // Six complete 80,000-member manifests stay below the shared work budget;
    // adding the seventh exceeds it despite only seven selected logical labels.
    let frozen_six = bind_expected_selections(
        required.clone(),
        BTreeMap::from([(
            key.clone(),
            expected[..6]
                .iter()
                .map(|value| value.selection.clone())
                .collect(),
        )]),
    )?;
    assert_eq!(
        validate_logical_count_context(&frozen_six, &expected[..6]),
        Ok(())
    );
    drop(frozen_six);
    let frozen_seven = bind_expected_selections(
        required,
        BTreeMap::from([(
            key,
            expected
                .iter()
                .map(|value| value.selection.clone())
                .collect(),
        )]),
    )?;
    assert_eq!(
        validate_logical_count_context(&frozen_seven, &expected),
        Err(Error::Bound)
    );
    Ok(())
}

#[test]
fn checked_campaign_history_keeps_exact_matched_retries_and_rejected_audit()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{
        AttemptId, AttemptOutcome, CampaignId, EvidenceLineage, EvidenceLineageParts,
        ExpectedSelectionManifest, LogicalCaseId, RunId, SemanticEvidenceDigest,
    };
    use eqm_engine::{
        CampaignRetryReason as Reason, CampaignRetryState as State, assess_campaign_retry_history,
        bind_expected_selections,
    };
    for provider in [false, true] {
        let (_root, fixture, universe) = checked_count_coverage_fixture(provider)?;
        let expected = vec![fixture.expected.clone()];
        let universe = bind_expected_selections(
            universe,
            BTreeMap::from([(
                fixture.expected.coordinate.clone(),
                vec![fixture.expected.selection.clone()],
            )]),
        )?;
        let baseline = assess_campaign_retry_history(&universe, &expected, &[fixture.candidate()])?;
        assert_eq!(baseline.state(), State::Passed);
        let mut foreign = fixture.expected.clone();
        foreign.structural.policy_digest =
            eqm_domain::Sha256Digest::hash_content(b"rejected foreign policy");
        let foreign_id = SemanticEvidenceDigest::hash_content(b"rejected failure assertion");
        let rejected_result = coverage_assertion(&foreign, foreign_id, AttemptOutcome::Failed)?;
        let mut rejected = fixture.candidate();
        rejected.delivery.result = &rejected_result;
        rejected.delivery.semantic_identity = foreign_id;
        let mixed =
            assess_campaign_retry_history(&universe, &expected, &[fixture.candidate(), rejected])?;
        assert_eq!(mixed.state(), State::Passed);
        assert!(
            !mixed
                .reasons()
                .contains(&Reason::Terminal(AttemptOutcome::Failed))
        );
        let audit =
            &mixed.constraints().observations().matching()[fixture.expected.selection.source()];
        assert_eq!(
            audit.matched().values().map(BTreeSet::len).sum::<usize>(),
            1
        );
        assert_eq!(
            audit
                .normalized()
                .attempts()
                .values()
                .next()
                .ok_or("audit")?
                .assertions()
                .len(),
            2
        );
        assert!(!audit.rejected().is_empty());
        let failed_id = SemanticEvidenceDigest::hash_content(b"matched failure assertion");
        let failed = coverage_assertion(&fixture.expected, failed_id, AttemptOutcome::Failed)?;
        let mut failed_candidate = fixture.candidate();
        failed_candidate.delivery.result = &failed;
        failed_candidate.delivery.semantic_identity = failed_id;
        let conflict = assess_campaign_retry_history(
            &universe,
            &expected,
            &[fixture.candidate(), failed_candidate],
        )?;
        assert_eq!(conflict.state(), State::Unknown);
        assert!(conflict.reasons().contains(&Reason::ImmutableConflict));
        assert!(
            conflict
                .reasons()
                .contains(&Reason::Terminal(AttemptOutcome::Failed))
        );
        assert!(
            conflict
                .reasons()
                .contains(&Reason::Terminal(AttemptOutcome::Passed))
        );
        let retry = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(fixture.lineage.plan().clone()),
            campaign: Some(fixture.lineage.campaign().clone()),
            run: Some(RunId::new("fixture.retry_run")?),
            logical_case: Some(fixture.lineage.logical_case().clone()),
            attempt: Some(AttemptId::new("fixture.retry_attempt")?),
        })?;
        failed_candidate.delivery.lineage = &retry;
        let unstable = assess_campaign_retry_history(
            &universe,
            &expected,
            &[failed_candidate, fixture.candidate()],
        )?;
        assert_eq!(unstable.state(), State::Unstable);
        assert_eq!(
            unstable
                .histories()
                .values()
                .next()
                .ok_or("history")?
                .attempts()
                .len(),
            2
        );
        assert_eq!(
            assess_campaign_retry_history(
                &universe,
                &expected,
                &[fixture.candidate(), failed_candidate, fixture.candidate()]
            )?,
            unstable
        );
        let foreign_campaign = EvidenceLineage::from_parts(EvidenceLineageParts {
            campaign: Some(CampaignId::new("fixture.superseded")?),
            plan: Some(retry.plan().clone()),
            run: Some(retry.run().clone()),
            logical_case: Some(retry.logical_case().clone()),
            attempt: Some(retry.attempt().clone()),
        })?;
        failed_candidate.delivery.lineage = &foreign_campaign;
        let selected = assess_campaign_retry_history(
            &universe,
            &expected,
            &[fixture.candidate(), failed_candidate],
        )?;
        assert_eq!(selected.state(), State::Passed);
        assert!(
            !selected
                .reasons()
                .contains(&Reason::Terminal(AttemptOutcome::Failed))
        );
        assert!(
            !selected.constraints().observations().matching()[fixture.expected.selection.source()]
                .rejected()
                .is_empty()
        );
        let second_case = LogicalCaseId::new("fixture.required_second")?;
        let mut full = fixture.expected.clone();
        full.selection = ExpectedSelectionManifest::new(
            full.selection.source().clone(),
            full.selection.kind(),
            full.selection.count_unit(),
            vec![fixture.lineage.logical_case().clone(), second_case.clone()],
            vec![],
            false,
        )?;
        let full_universe = bind_expected_selections(
            universe.clone(),
            BTreeMap::from([(full.coordinate.clone(), vec![full.selection.clone()])]),
        )?;
        let second_lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
            plan: Some(retry.plan().clone()),
            campaign: Some(retry.campaign().clone()),
            run: Some(retry.run().clone()),
            logical_case: Some(second_case.clone()),
            attempt: Some(retry.attempt().clone()),
        })?;
        failed_candidate.delivery.lineage = &second_lineage;
        let separate = assess_campaign_retry_history(
            &full_universe,
            &[full.clone()],
            &[fixture.candidate(), failed_candidate],
        )?;
        assert_eq!(separate.state(), State::Failed);
        assert_eq!(separate.histories().len(), 2);
        let missing =
            assess_campaign_retry_history(&full_universe, &[full.clone()], &[fixture.candidate()])?;
        assert_eq!(missing.state(), State::Missing);
        assert!(missing.reasons().contains(&Reason::MissingSelectedCase(
            full.selection.source().clone(),
            second_case
        )));
        assert!(matches!(
            assess_campaign_retry_history(&full_universe, &expected, &[fixture.candidate()]),
            Err(eqm_engine::CampaignRetryError::Constraints(
                eqm_engine::LogicalCountConstraintError::FrozenSelection
            ))
        ));
        assert_eq!(baseline.constraints().capacity(), 1);
    }
    Ok(())
}

#[test]
fn checked_retry_history_work_is_cumulative_and_never_truncated() -> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CampaignRetryError, CampaignRetryState, MAX_COMPLETE_COVERAGE_WORK,
        assess_campaign_retry_history, bind_expected_selections,
    };
    let (_root, fixture, universe) = checked_count_coverage_fixture(false)?;
    let expected = vec![fixture.expected.clone()];
    let universe = bind_expected_selections(
        universe,
        BTreeMap::from([(
            fixture.expected.coordinate.clone(),
            vec![fixture.expected.selection.clone()],
        )]),
    )?;
    let retry = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(fixture.lineage.plan().clone()),
        campaign: Some(fixture.lineage.campaign().clone()),
        run: Some(RunId::new("fixture.bounded_retry")?),
        logical_case: Some(fixture.lineage.logical_case().clone()),
        attempt: Some(AttemptId::new("fixture.bounded_attempt")?),
    })?;
    // Synthetic pure structural assertions test the engine traversal bound;
    // actual-byte admission and prepared identities are tested in application.
    for (length, allowed) in [
        (MAX_COMPLETE_COVERAGE_WORK / 4 - 1, true),
        (MAX_COMPLETE_COVERAGE_WORK / 4, false),
    ] {
        let mut results = Vec::new();
        let mut ids = Vec::new();
        for label in [b"bounded.first".as_slice(), b"bounded.second".as_slice()] {
            let identity = SemanticEvidenceDigest::hash_content(label);
            ids.push(identity);
            let time: UtcInstant = "2026-01-02T03:00:00Z".parse()?;
            let attempts = (1..=length)
                .map(|number| -> Result<_, Box<dyn Error>> {
                    Ok(EvidenceAttempt::new(
                        PositiveCount::new(number as u64)?,
                        AttemptOutcome::Passed,
                        time,
                        time,
                        None,
                    )?)
                })
                .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
            let execution = ExecutionPayload::new(
                attempts,
                EvidenceCounts::new(1, 1, 0, 0, 0, 0)?,
                time,
                time,
            )?;
            let base = &fixture.expected.structural;
            results.push(EvidenceResult::new(
                identity.as_digest(),
                base.subject.clone(),
                base.target.clone(),
                base.unit.clone(),
                vec![base.requirement.clone()],
                vec![base.facet],
                base.kind,
                base.evidence_spec_digest,
                base.contract_digest,
                base.binding_digest,
                base.policy_digest,
                base.runner_digest,
                base.adapter_digest,
                base.runtime_facts_digest,
                base.release_record_digest,
                base.profiles.values().cloned().collect(),
                "producer://local/fixture/bounded".parse()?,
                TrustLevel::UntrustedLocal,
                time,
                EvidencePayload::Test(execution),
                vec![],
                identity.as_digest(),
                Extensions::default(),
            )?);
        }
        let mut first = fixture.candidate();
        first.delivery.result = &results[0];
        first.delivery.semantic_identity = ids[0];
        let mut second = fixture.candidate();
        second.delivery.result = &results[1];
        second.delivery.semantic_identity = ids[1];
        second.delivery.lineage = &retry;
        let report = assess_campaign_retry_history(&universe, &expected, &[first, second]);
        if allowed {
            let report = report?;
            assert_eq!(report.state(), CampaignRetryState::Passed);
            assert_eq!(
                report
                    .histories()
                    .values()
                    .next()
                    .ok_or("history")?
                    .attempts()
                    .len(),
                2
            );
            assert_eq!(report.constraints().capacity(), 1);
        } else {
            assert_eq!(report, Err(CampaignRetryError::WorkLimitExceeded));
        }
    }
    Ok(())
}

#[test]
fn checked_executable_selection_rejects_matched_count_contradictions_and_retains_rejected_audit()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::{AttemptOutcome, EvidenceCounts, SemanticEvidenceDigest, Sha256Digest};
    use eqm_engine::{
        EvidenceOutcome, ExecutableSelectionError, assess_executable_selections,
        bind_expected_selections,
    };
    for provider in [false, true] {
        let (_root, fixture, universe) = checked_count_coverage_fixture(provider)?;
        let expected = vec![fixture.expected.clone()];
        let universe = bind_expected_selections(
            universe,
            BTreeMap::from([(
                fixture.expected.coordinate.clone(),
                vec![fixture.expected.selection.clone()],
            )]),
        )?;
        let baseline = assess_executable_selections(&universe, &expected, &[fixture.candidate()])?;
        assert_eq!(baseline.outcome(), EvidenceOutcome::Satisfied);
        assert_eq!(baseline.acceptance(), EvidenceOutcome::Unknown);
        assert_eq!(baseline.passing_cases().len(), 1);
        for (outcome, counts) in [
            (
                AttemptOutcome::Passed,
                EvidenceCounts::new(0, 0, 0, 0, 0, 0)?,
            ),
            (
                AttemptOutcome::Failed,
                EvidenceCounts::new(1, 1, 0, 0, 0, 0)?,
            ),
            (
                AttemptOutcome::Passed,
                EvidenceCounts::new(2, 1, 0, 1, 0, 0)?,
            ),
            (
                AttemptOutcome::Passed,
                EvidenceCounts::new(2, 1, 0, 0, 1, 0)?,
            ),
            (
                AttemptOutcome::Passed,
                EvidenceCounts::new(2, 1, 0, 0, 0, 1)?,
            ),
        ] {
            let id =
                SemanticEvidenceDigest::hash_content(b"synthetic contradictory count assertion");
            let invalid = coverage_assertion_with_counts(&fixture.expected, id, outcome, counts)?;
            let mut candidate = fixture.candidate();
            candidate.delivery.result = &invalid;
            candidate.delivery.semantic_identity = id;
            assert!(matches!(
                assess_executable_selections(&universe, &expected, &[candidate]),
                Err(ExecutableSelectionError::CountOutcomeContradiction)
            ));
            let mut foreign = fixture.expected.clone();
            foreign.structural.policy_digest =
                Sha256Digest::hash_content(b"synthetic foreign policy");
            let rejected_result = coverage_assertion_with_counts(&foreign, id, outcome, counts)?;
            candidate.delivery.result = &rejected_result;
            let audited = assess_executable_selections(
                &universe,
                &expected,
                &[candidate, fixture.candidate()],
            )?;
            assert_eq!(audited.outcome(), baseline.outcome());
            assert_eq!(audited.passing_cases(), baseline.passing_cases());
            assert!(
                !audited.history().constraints().observations().matching()
                    [fixture.expected.selection.source()]
                .rejected()
                .is_empty()
            );
        }
    }
    Ok(())
}
