//! A protected promotion checks required targets outside the promoted subset.

use super::super::{
    SyntheticReleaseAuthority, checked_release_authority, each_target_only, release_fixture_with,
    rewrite_contract,
};
use super::{SnapshotPhase, context_at, phase_inputs, pin_authority, session_at};
use eqm_application::evaluation::{
    CurrentAcceptanceStatus, evaluate_current_release_phase_acceptance,
};
use eqm_application::release::{
    CandidateReadiness, ProtectedReleaseAuthorizationPin, ReleaseAuthorizationIssueError,
    ReleaseEvaluation, ReleasePredecessor, issue_release_authorization,
    prepare_release_authorization,
};
use eqm_domain::{
    CampaignId, EvidenceKind, ExpectedSelectionManifest, ExpectedSelectionSource, LogicalCaseId,
    PlanId, ReleaseAuthorizationRequest, ReleaseAuthorizationRequestInput,
    ReleaseAuthorizationSubjectManifest, ReleaseChannel, ReleasePromotionArtifact,
    SelectionCountUnit, SelectorText, Sha256Digest, TargetId, UtcInstant,
};
use eqm_engine::{
    EvaluationMode, FacetStatus, ScopeSubject, TargetConformance, VerificationObject,
    VerificationReason, VerificationStatus,
};
use eqm_protocol::{
    CanonicalInstant, CheckedReleaseAuthorizationRequestV2, CheckedReleaseEvaluationContextV2,
    CheckedSubjectManifestV2, RELEASE_EVALUATION_CONTEXT_SCHEMA_V2, ReleaseEvaluationContextV2Dto,
    ReleaseEvaluationPhaseV2Dto, canonical_member_bytes,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;

#[test]
fn protected_authorization_requires_the_current_peer_receipt_after_passing_readiness()
-> Result<(), Box<dyn Error>> {
    let readiness_at: UtcInstant = "2026-08-08T00:00:02Z".parse()?;
    let now: UtcInstant = "2026-08-08T00:00:03Z".parse()?;
    let repository = release_fixture_with("pass", false, "signed_ci", |root| {
        each_target_only(root)?;
        rewrite_contract(
            root,
            "eqm/policies/release.toml",
            "required_targets = [\"android\", \"ios\", \"web\"]",
            "required_targets = [\"ios\", \"web\"]",
        )?;
        let ios_otp = root.join("eqm/bindings/ios_otp.toml");
        let mut text = fs::read_to_string(&ios_otp)?;
        text.push_str(
            r#"

[[evidence]]
id = "otp_advance"
kind = "test"
requirements = ["account.create.signup.otp#valid_code_advances"]
facets = ["behavior"]
runner = "runner.fixture"

[evidence.selector]
kind = "test"
framework = "xctest"
test_id = "fixture ios otp advance"
"#,
        );
        fs::write(ios_otp, text)?;
        Ok(())
    })?;
    let root = repository.path();
    let mut authority = checked_release_authority(root, now)?;
    authority.enable_lifecycle_test_signatures()?;
    let parked = tempfile::tempdir()?;
    for name in ["store", "releases", "runtime-facts"] {
        fs::rename(root.join(".eqm").join(name), parked.path().join(name))?;
    }
    let session = session_at(root, readiness_at)?;
    let target = TargetId::new("web")?;
    let peer = TargetId::new("ios")?;
    add_peer_selection(&mut authority, &session, &peer)?;
    authority
        .snapshot
        .as_mut()
        .ok_or("release template")?
        .add_readiness_peer(&session, &peer)?;
    let configuration = eqm_application::prepare_target_configuration(&session, &target)?.digest();
    let template = authority.snapshot.as_ref().ok_or("release template")?;
    let record = ReleaseEvaluationContextV2Dto {
        schema: RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string(),
        candidate_manifest_digest: template.phase_manifest_digest(configuration)?.to_string(),
        target: target.to_string(),
        evaluated_at: CanonicalInstant::new(readiness_at.to_string().parse()?),
        phase: ReleaseEvaluationPhaseV2Dto::CandidateReadiness {},
    };
    let context = CheckedReleaseEvaluationContextV2::from_bytes(&serde_json::to_vec(&record)?)?;
    pin_authority(&mut authority, &context)?;
    let (phase, prepared, identities) = phase_inputs(&session, &context, &authority)?;
    let template = authority.snapshot.as_ref().ok_or("release template")?;
    let verifier = authority.verifier.as_deref().ok_or("synthetic verifier")?;
    let fixture = template.seed_phase_from(
        &session,
        &prepared,
        &identities,
        verifier,
        SnapshotPhase::Readiness,
        readiness_at,
    )?;
    let Some(ReleaseEvaluation::CandidateReadiness(readiness)) = fixture.with_inputs(
        &prepared,
        &identities,
        verifier,
        &BTreeSet::new(),
        &[],
        |inputs| phase.evaluate(&prepared, inputs, ReleasePredecessor::None),
    )?
    else {
        return Err("expected historical candidate readiness".into());
    };
    assert_complete_cohort(&readiness, &target, &peer)?;
    let archive = fixture.assert_phase_replay(
        &session,
        &prepared,
        &identities,
        verifier,
        &[],
        readiness.decision(),
    )?;
    let decision: Value = serde_json::from_slice(readiness.decision().bytes())?;
    let manifest = CheckedSubjectManifestV2::from_bytes(&canonical_member_bytes(
        &decision["inputs"]["subjects"]["assignments"],
    )?)?;
    let subjects =
        ReleaseAuthorizationSubjectManifest::from_manifest(&fixture.matched_subjects(&manifest)?)?;
    let web = subjects
        .assignments()
        .iter()
        .find(|assignment| assignment.occurrence.as_str() == target.as_str())
        .ok_or("promoted web occurrence")?;
    let ios = subjects
        .assignments()
        .iter()
        .find(|assignment| assignment.occurrence.as_str() == peer.as_str())
        .ok_or("unpromoted iOS occurrence")?;
    assert_ne!(web.configuration, ios.configuration);
    assert_ne!(web.artifact, ios.artifact);
    let artifacts = vec![ReleasePromotionArtifact {
        occurrence: web.occurrence.clone(),
        artifact: web.artifact,
    }];
    let evaluator = prepared.evaluator_receipt().ok_or("readiness evaluator")?;
    let request = CheckedReleaseAuthorizationRequestV2::from_request(
        &ReleaseAuthorizationRequest::new(ReleaseAuthorizationRequestInput {
            decision: readiness.decision().digest(),
            readiness_context: context.digest().as_digest(),
            authority: evaluator.authority().as_digest(),
            evaluator_receipt: evaluator.digest(),
            policy_selection: authority
                .configuration
                .baseline()
                .policy_selection
                .as_digest(),
            trust_configuration: evaluator.trust_configuration().as_digest(),
            subjects,
            artifacts,
            promotion: SelectorText::new("fixture.cohort-promotion")?,
            destination: SelectorText::new("fixture.destination")?,
            channel: ReleaseChannel::Beta,
            valid_from: now.to_string().parse()?,
            valid_until: "2026-08-08T00:01:00Z".parse()?,
            allowed_deviations: Vec::new(),
        })?,
    )?;
    let approval = Sha256Digest::hash_content(b"synthetic exact cohort approval");
    let pin = ProtectedReleaseAuthorizationPin::from_operator(request.digest(), approval, None);
    let authorization = prepare_release_authorization(&request, &readiness, evaluator, pin)?;

    let session = session_at(root, now)?;
    let context = context_at(
        &record,
        now,
        ReleaseEvaluationPhaseV2Dto::CandidateReadiness {},
    )?;
    pin_authority(&mut authority, &context)?;
    let (phase, prepared, identities) = phase_inputs(&session, &context, &authority)?;
    let template = authority.snapshot.as_ref().ok_or("release template")?;
    let verifier = authority.verifier.as_deref().ok_or("synthetic verifier")?;
    let mut fixture = template.seed_phase_from(
        &session,
        &prepared,
        &identities,
        verifier,
        SnapshotPhase::Readiness,
        readiness_at,
    )?;
    let current = fixture
        .with_inputs(
            &prepared,
            &identities,
            verifier,
            &BTreeSet::new(),
            &[],
            |inputs| phase.evaluate(&prepared, inputs, ReleasePredecessor::None),
        )?
        .ok_or("current candidate readiness")?;
    let ReleaseEvaluation::CandidateReadiness(current_readiness) = &current else {
        return Err("expected current candidate readiness".into());
    };
    assert_complete_cohort(current_readiness, &target, &peer)?;
    let evaluator = prepared.evaluator_receipt().ok_or("current evaluator")?;
    let issued = issue_release_authorization(&authorization, &archive, &current, now, evaluator)?;
    assert_eq!(issued.record().request_digest(), request.digest());
    assert_eq!(issued.record().record().terms().artifacts.len(), 1);

    let (key, identity) = identities
        .identities()
        .iter()
        .find(|(key, _)| {
            key.subject == ScopeSubject::Target(peer.clone())
                && key.requirement.as_str() == "account.create.signup.identifier#email_default"
        })
        .ok_or("exact peer identifier obligation")?;
    let binding = fixture
        .receipts
        .keys()
        .find(|binding| {
            binding.obligation == identity.digest()
                && matches!(binding.object, VerificationObject::Evidence(_))
        })
        .ok_or("current peer evidence receipt")?
        .clone();
    let removed_receipt = fixture
        .receipts
        .remove(&binding)
        .ok_or("selected peer receipt")?;
    let missing_peer = fixture
        .with_inputs(
            &prepared,
            &identities,
            verifier,
            &BTreeSet::new(),
            &[],
            |inputs| phase.evaluate(&prepared, inputs, ReleasePredecessor::None),
        )?
        .ok_or("current readiness without selected peer receipt")?;
    let ReleaseEvaluation::CandidateReadiness(missing_peer_readiness) = &missing_peer else {
        return Err("expected readiness without selected peer receipt".into());
    };
    let complete: Value = serde_json::from_slice(current_readiness.decision().bytes())?;
    let incomplete: Value = serde_json::from_slice(missing_peer_readiness.decision().bytes())?;
    for section in ["subjects", "evidence", "campaigns", "required_verification"] {
        assert_eq!(
            complete["inputs"][section], incomplete["inputs"][section],
            "{section}"
        );
    }
    let complete_receipts = complete["inputs"]["selected_receipts"]
        .as_array()
        .ok_or("current receipts")?;
    let incomplete_receipts = incomplete["inputs"]["selected_receipts"]
        .as_array()
        .ok_or("remaining current receipts")?;
    assert_eq!(complete_receipts.len(), incomplete_receipts.len() + 1);
    let removed = Value::String(removed_receipt.to_string());
    assert!(
        complete_receipts
            .iter()
            .any(|receipt| receipt["raw"] == removed)
    );
    assert!(
        incomplete_receipts
            .iter()
            .all(|receipt| receipt["raw"] != removed)
    );
    assert!(
        incomplete_receipts
            .iter()
            .all(|receipt| complete_receipts.contains(receipt))
    );
    assert_checked_target(missing_peer_readiness, &target)?;
    let conformance = missing_peer_readiness.decision().conformance();
    let peer = conformance
        .target(&peer)
        .ok_or("required peer participant")?;
    assert_eq!(peer.status(), TargetConformance::Nonconformant);
    assert!(peer.required().contains(key));
    let facet = conformance
        .resolution()
        .decisions()
        .get(key)
        .ok_or("retained evidence without a selected peer receipt")?;
    assert_eq!(facet.status(), FacetStatus::Unknown);
    assert!(facet.verification().iter().any(|check| {
        check.binding() == &binding
            && check.status() == VerificationStatus::Unknown
            && check.reasons().contains(&VerificationReason::MissingFacts)
    }));
    for other in peer.required().iter().filter(|other| *other != key) {
        assert_eq!(
            conformance.resolution().facets().get(other),
            Some(&FacetStatus::Satisfied)
        );
    }
    let promoted_acceptance =
        evaluate_current_release_phase_acceptance(&archive, &missing_peer, now, evaluator)?;
    assert_eq!(
        promoted_acceptance.status(),
        CurrentAcceptanceStatus::Acceptable,
        "promoted web must pass target-scoped acceptance: {:?}",
        promoted_acceptance.reasons()
    );
    assert!(matches!(
        issue_release_authorization(&authorization, &archive, &missing_peer, now, evaluator),
        Err(ReleaseAuthorizationIssueError::CurrentAcceptance)
    ));
    Ok(())
}

fn assert_complete_cohort(
    readiness: &CandidateReadiness,
    target: &TargetId,
    peer: &TargetId,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(readiness.decision().conformance().targets().len(), 2);
    assert_checked_target(readiness, target)?;
    assert_checked_target(readiness, peer)
}

fn assert_checked_target(
    readiness: &CandidateReadiness,
    target: &TargetId,
) -> Result<(), Box<dyn Error>> {
    let conformance = readiness.decision().conformance();
    let assessment = conformance.target(target).ok_or("checked participant")?;
    assert_eq!(assessment.status(), TargetConformance::Conformant);
    assert!(!assessment.required().is_empty());
    for key in assessment.required() {
        assert_eq!(key.subject, ScopeSubject::Target(target.clone()));
        let facet = conformance
            .resolution()
            .decisions()
            .get(key)
            .ok_or("checked promoted facet")?;
        assert_eq!(facet.status(), FacetStatus::Satisfied, "{key:?}");
        assert!(!facet.verification().is_empty(), "{key:?}");
        assert!(
            facet
                .verification()
                .iter()
                .all(|check| { check.status() == VerificationStatus::MeetsMinimum }),
            "{key:?}"
        );
    }
    Ok(())
}

fn add_peer_selection(
    authority: &mut SyntheticReleaseAuthority,
    session: &super::PreparedSession,
    peer: &TargetId,
) -> Result<(), Box<dyn Error>> {
    let draft = eqm_application::prepare_obligations_from_request(
        session.finalized(),
        EvaluationMode::Development,
        &authority.selection,
        None,
    )?;
    let peer_keys = draft
        .universe()
        .coordinates()
        .iter()
        .filter(|key| key.subject == ScopeSubject::Target(peer.clone()))
        .collect::<Vec<_>>();
    assert!(!peer_keys.is_empty());
    for key in peer_keys {
        let (binding, specification) = session
            .finalized()
            .graph()
            .bindings()
            .values()
            .filter(|binding| binding.target() == peer && binding.unit() == &key.unit)
            .flat_map(|binding| {
                binding
                    .evidence()
                    .values()
                    .map(move |specification| (binding, specification))
            })
            .find(|(_, specification)| {
                specification.requirements().contains(&key.requirement)
                    && specification.facets().contains(&key.facet)
            })
            .ok_or("authored peer evidence specification")?;
        assert_eq!(specification.kind(), EvidenceKind::Test);
        let selection = ExpectedSelectionManifest::new(
            ExpectedSelectionSource {
                binding: binding.id().clone(),
                binding_revision: binding.revision(),
                binding_digest: eqm_manifest::canonicalize_binding_v2(binding)?.digest(),
                specification: specification.id().clone(),
                specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(specification)?
                    .digest(),
                plan: PlanId::new("plan.release.peer")?,
                campaign: CampaignId::new("campaign.release.peer")?,
            },
            EvidenceKind::Test,
            SelectionCountUnit::LogicalTestCase,
            vec![LogicalCaseId::new("case.release.peer")?],
            vec![],
            false,
        )?;
        assert!(
            authority
                .selections
                .insert(key.clone(), vec![selection])
                .is_none()
        );
    }
    Ok(())
}
