use super::super::{
    SyntheticReleaseAuthority, checked_release_authority, each_target_only, release_fixture_with,
    rewrite_contract, with_manual_review,
};
use super::{SnapshotPhase, context_at, phase_inputs, pin_authority, session_at};
use eqm_application::authority::{ProtectedEvaluatorReceipt, ProtectedWaiverApproval};
use eqm_application::evaluation::{
    CurrentAcceptanceReason, CurrentAcceptanceStatus, evaluate_current_release_phase_acceptance,
};
use eqm_application::release::{
    CandidateReadiness, ProtectedReleaseAuthorizationPin, ReleaseAuthorizationIssueError,
    ReleaseEvaluation, ReleasePredecessor, issue_release_authorization,
    prepare_release_authorization,
};
use eqm_application::storage::sqlite::{
    ArchivedDecision, ReadOnlyEvidenceIndex, StoreEvidenceIndex,
};
use eqm_application::storage::{StoreLocation, initialize_store_roots, open_read_only_store};
use eqm_domain::{
    EvidenceSubject, Facet, MAX_RAW_EVIDENCE_BYTES, PolicySelectionDigest,
    ReleaseAuthorizationRequest, ReleaseAuthorizationRequestInput,
    ReleaseAuthorizationSubjectManifest, ReleaseChannel, ReleaseDeviation,
    ReleasePromotionArtifact, Revision, SelectorText, Sha256Digest, TargetId, UtcInstant, WaiverId,
};
use eqm_engine::{ScopeSubject, VerificationObject, WaiverContext};
use eqm_protocol::{
    CanonicalInstant, CheckedReleaseAuthorizationRequestV2, CheckedSubjectManifestV2,
    RELEASE_EVALUATION_CONTEXT_SCHEMA_V2, ReleaseEvaluationContextV2Dto,
    ReleaseEvaluationPhaseV2Dto, canonical_member_bytes,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;

const REQUIREMENT: &str = "account.create.signup.identifier#email_default";
const WAIVER: &str = "waiver.fixture.release";

struct ConditionalFixture {
    repository: tempfile::TempDir,
    authority: SyntheticReleaseAuthority,
    context: ReleaseEvaluationContextV2Dto,
    subject: EvidenceSubject,
}

struct EvaluatedPhase {
    evaluation: ReleaseEvaluation,
    evaluator: ProtectedEvaluatorReceipt,
    subjects: ReleaseAuthorizationSubjectManifest,
    obligation: Sha256Digest,
    deviation: Option<ReleaseDeviation>,
    foreign_deviation: Option<ReleaseDeviation>,
    context: Sha256Digest,
    policy_selection: PolicySelectionDigest,
}

#[derive(Clone, Copy)]
enum FixtureApproval {
    None,
    Exact(Sha256Digest),
    ExactAndForeignSubject(Sha256Digest),
    MissingVerification,
}

impl EvaluatedPhase {
    fn deviation(&self) -> Result<&ReleaseDeviation, Box<dyn Error>> {
        self.deviation
            .as_ref()
            .ok_or_else(|| "expected a configured exact fixture deviation".into())
    }

    fn readiness(&self) -> Result<&CandidateReadiness, Box<dyn Error>> {
        let ReleaseEvaluation::CandidateReadiness(readiness) = &self.evaluation else {
            return Err("expected a checked readiness evaluation".into());
        };
        Ok(readiness)
    }

    fn assert_outcome(&self, status: &str, applied: Option<&str>) -> Result<(), Box<dyn Error>> {
        let saved: Value = serde_json::from_slice(self.readiness()?.decision().bytes())?;
        let facet = saved["outcome"]["facets"]
            .as_array()
            .ok_or("saved readiness facets")?
            .iter()
            .find(|facet| facet["obligation"] == self.obligation.to_string())
            .ok_or("saved reviewed obligation")?;
        assert_eq!(facet["status"], status, "{facet}");
        assert_eq!(facet["waiver"]["applied"].as_str(), applied);
        if status == "failed" {
            let assessments = facet["verification"]
                .as_array()
                .ok_or("failed review verification")?;
            assert!(!assessments.is_empty());
            assert!(
                assessments
                    .iter()
                    .all(|assessment| assessment["status"] == "meets_minimum")
            );
        }
        if status == "unknown" {
            let assessments = facet["verification"]
                .as_array()
                .ok_or("unknown verification")?;
            assert!(
                assessments
                    .iter()
                    .any(|assessment| assessment["status"] == "unknown")
            );
        }
        let target = saved["outcome"]["targets"]
            .as_array()
            .ok_or("saved readiness targets")?
            .iter()
            .find(|target| target["target"] == "web")
            .ok_or("saved web target")?;
        let target_status = match status {
            "waived" => "conditionally_conformant",
            "satisfied" => "conformant",
            _ => "nonconformant",
        };
        assert_eq!(target["status"], target_status, "{target}");
        Ok(())
    }
}

impl ConditionalFixture {
    fn new(readiness_at: UtcInstant, failed_review: bool) -> Result<Self, Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            if failed_review {
                with_manual_review(root)?;
            } else {
                each_target_only(root)?;
            }
            rewrite_contract(
                root,
                "eqm/policies/release.toml",
                "required_targets = [\"android\", \"ios\", \"web\"]",
                "required_targets = [\"web\"]",
            )?;
            rewrite_contract(
                root,
                "eqm/policies/release.toml",
                "required_controls = [\"behavior\"]",
                "required_controls = []",
            )?;
            let path = root.join("eqm/waivers/release.toml");
            let original = fs::read_to_string(&path)?;
            let waiver = original
                .replace("controls = [\"behavior\"]", "controls = []")
                .replace("account.create.signup.otp#six_decimal_digits", REQUIREMENT)
                .replace(
                    "account.create.signup.otp",
                    "account.create.signup.identifier",
                );
            fs::write(path, waiver)?;
            Ok(())
        })?;
        let root = repository.path();
        let mut authority = checked_release_authority(root, readiness_at)?;
        authority.enable_lifecycle_test_signatures()?;
        let template = authority.snapshot.as_ref().ok_or("release template")?;
        let subject = template
            .receipts
            .keys()
            .find(|binding| matches!(binding.object, VerificationObject::Evidence(_)))
            .ok_or("independently checked fixture evidence subject")?
            .subject
            .clone();
        let session = session_at(root, readiness_at)?;
        let target = TargetId::new("web")?;
        let configuration =
            eqm_application::prepare_target_configuration(&session, &target)?.digest();
        let context = ReleaseEvaluationContextV2Dto {
            schema: RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string(),
            candidate_manifest_digest: template.phase_manifest_digest(configuration)?.to_string(),
            target: target.to_string(),
            evaluated_at: CanonicalInstant::new(readiness_at.to_string().parse()?),
            phase: ReleaseEvaluationPhaseV2Dto::CandidateReadiness {},
        };
        let parked = tempfile::tempdir()?;
        for name in ["store", "releases", "runtime-facts"] {
            fs::rename(root.join(".eqm").join(name), parked.path().join(name))?;
        }
        Ok(Self {
            repository,
            authority,
            context,
            subject,
        })
    }

    fn evaluate(
        &mut self,
        now: UtcInstant,
        observed_at: UtcInstant,
        approval: FixtureApproval,
    ) -> Result<EvaluatedPhase, Box<dyn Error>> {
        let session = session_at(self.repository.path(), now)?;
        let context = context_at(
            &self.context,
            now,
            ReleaseEvaluationPhaseV2Dto::CandidateReadiness {},
        )?;
        pin_authority(&mut self.authority, &context)?;
        let policy_selection = self.authority.configuration.baseline().policy_selection;
        let approved_at = "2026-08-08T00:00:01Z".parse()?;
        let (exact, foreign, obligation, waiver_id) = {
            let (_, _, identities) = phase_inputs(&session, &context, &self.authority)?;
            let (key, identity) = identities
                .identities()
                .iter()
                .find(|(key, _)| {
                    key.subject == ScopeSubject::Target(context.target().clone())
                        && key.requirement.as_str() == REQUIREMENT
                        && key.facet == Facet::Behavior
                })
                .ok_or("phase-specific reviewed obligation")?;
            let waiver_id = WaiverId::new(WAIVER)?;
            let waiver = session
                .finalized()
                .graph()
                .waivers()
                .get(&(waiver_id.clone(), Revision::new(1)?))
                .ok_or("fixture waiver")?;
            let approve = |subject, approval_original| {
                ProtectedWaiverApproval::from_operator(
                    waiver.clone(),
                    WaiverContext {
                        coordinate: key.clone(),
                        identity: identity.digest(),
                        subject,
                        target: context.target().clone(),
                        subjects: None,
                    },
                    waiver.approvers().clone(),
                    approved_at,
                    approval_original,
                )
            };
            let exact = match approval {
                FixtureApproval::Exact(original)
                | FixtureApproval::ExactAndForeignSubject(original) => {
                    Some(approve(self.subject.clone(), original)?)
                }
                FixtureApproval::None | FixtureApproval::MissingVerification => None,
            };
            let foreign = match approval {
                FixtureApproval::ExactAndForeignSubject(original) => {
                    let subject = &self.subject;
                    Some(approve(
                        EvidenceSubject::new(
                            subject.repository().clone(),
                            subject.repository_id_digest(),
                            subject.scope().clone(),
                            subject.source_commit().clone(),
                            subject.build_id().cloned(),
                            Some(Sha256Digest::hash_content(b"unrelated fixture artifact")),
                            subject.target_configuration_digest(),
                        ),
                        original,
                    )?)
                }
                _ => None,
            };
            (exact, foreign, identity.digest().as_digest(), waiver_id)
        };
        let deviation_for = |approval: &ProtectedWaiverApproval| ReleaseDeviation {
            obligation,
            waiver: waiver_id.clone(),
            approval: approval.digest(),
        };
        let deviation = exact.as_ref().map(deviation_for);
        let foreign_deviation = foreign.as_ref().map(deviation_for);
        self.authority.configuration = self
            .authority
            .configuration
            .clone()
            .with_waiver_approvals(exact.into_iter().chain(foreign).collect())?;
        let (phase, prepared, identities) = phase_inputs(&session, &context, &self.authority)?;
        let template = self.authority.snapshot.as_ref().ok_or("release template")?;
        let verifier = self
            .authority
            .verifier
            .as_deref()
            .ok_or("synthetic verifier")?;
        let mut fixture = template.seed_phase_from(
            &session,
            &prepared,
            &identities,
            verifier,
            SnapshotPhase::Readiness,
            observed_at,
        )?;
        if matches!(approval, FixtureApproval::MissingVerification) {
            let receipts_before = fixture.receipts.len();
            fixture
                .receipts
                .retain(|binding, _| binding.obligation.as_digest() != obligation);
            assert!(fixture.receipts.len() < receipts_before);
        }
        let evaluation = fixture
            .with_inputs(
                &prepared,
                &identities,
                verifier,
                &BTreeSet::new(),
                &[],
                |inputs| phase.evaluate(&prepared, inputs, ReleasePredecessor::None),
            )?
            .ok_or("exact release readiness evaluation")?;
        let ReleaseEvaluation::CandidateReadiness(readiness) = &evaluation else {
            return Err("candidate readiness fixture".into());
        };
        let saved: Value = serde_json::from_slice(readiness.decision().bytes())?;
        let manifest = CheckedSubjectManifestV2::from_bytes(&canonical_member_bytes(
            &saved["inputs"]["subjects"]["assignments"],
        )?)?;
        let subjects = ReleaseAuthorizationSubjectManifest::from_manifest(
            &fixture.matched_subjects(&manifest)?,
        )?;
        let evaluator = prepared
            .evaluator_receipt()
            .ok_or("protected evaluator")?
            .clone();
        Ok(EvaluatedPhase {
            evaluation,
            evaluator,
            subjects,
            obligation,
            deviation,
            foreign_deviation,
            context: context.digest().as_digest(),
            policy_selection,
        })
    }

    fn request(
        historical: &EvaluatedPhase,
        allowed_deviations: Vec<ReleaseDeviation>,
    ) -> Result<CheckedReleaseAuthorizationRequestV2, Box<dyn Error>> {
        let promoted = historical
            .subjects
            .assignments()
            .iter()
            .find(|row| row.occurrence.as_str() == "web")
            .ok_or("web promotion occurrence")?;
        let request = ReleaseAuthorizationRequest::new(ReleaseAuthorizationRequestInput {
            decision: historical.readiness()?.decision().digest(),
            readiness_context: historical.context,
            authority: historical.evaluator.authority().as_digest(),
            evaluator_receipt: historical.evaluator.digest(),
            policy_selection: historical.policy_selection.as_digest(),
            trust_configuration: historical.evaluator.trust_configuration().as_digest(),
            subjects: historical.subjects.clone(),
            artifacts: vec![ReleasePromotionArtifact {
                occurrence: promoted.occurrence.clone(),
                artifact: promoted.artifact,
            }],
            promotion: SelectorText::new("fixture.conditional-promotion")?,
            destination: SelectorText::new("fixture.conditional-destination")?,
            channel: ReleaseChannel::Beta,
            valid_from: "2026-08-08T00:00:03Z".parse()?,
            valid_until: "2026-08-08T00:01:00Z".parse()?,
            allowed_deviations,
        })?;
        Ok(CheckedReleaseAuthorizationRequestV2::from_request(
            &request,
        )?)
    }

    fn archive(&self, historical: &EvaluatedPhase) -> Result<ArchivedDecision, Box<dyn Error>> {
        let repository = self.repository.path().canonicalize()?;
        let location = || StoreLocation::Development {
            repository: &repository,
        };
        let store = initialize_store_roots(location())?;
        let decision = historical.readiness()?.decision();
        let reference =
            StoreEvidenceIndex::open(&store)?.archive_release_phase(decision.digest(), decision)?;
        let store = open_read_only_store(location())?.ok_or("fixture archive store")?;
        let mut reader = ReadOnlyEvidenceIndex::open(&store)?.ok_or("fixture archive index")?;
        let archive = reader
            .read_decision_archive(
                reference.decision(),
                NonZeroUsize::new(2 * MAX_RAW_EVIDENCE_BYTES).ok_or("archive byte budget")?,
            )?
            .ok_or("retained historical readiness")?;
        assert_eq!(archive.decision().bytes(), decision.bytes());
        Ok(archive)
    }
}

#[test]
fn conditional_issuance_binds_exact_contributors_across_readiness_phases()
-> Result<(), Box<dyn Error>> {
    let historical_at = "2026-08-08T00:00:02Z".parse()?;
    let now = "2026-08-08T00:00:03Z".parse()?;
    let provenance = Sha256Digest::hash_content(b"immutable fixture waiver approval original");
    let mut fixture = ConditionalFixture::new(historical_at, true)?;
    let approvals = FixtureApproval::ExactAndForeignSubject(provenance);
    let historical = fixture.evaluate(historical_at, historical_at, approvals)?;
    historical.assert_outcome("waived", Some(WAIVER))?;
    let archive = fixture.archive(&historical)?;
    let current = fixture.evaluate(now, historical_at, approvals)?;
    current.assert_outcome("waived", Some(WAIVER))?;
    let ordinary = evaluate_current_release_phase_acceptance(
        &archive,
        &current.evaluation,
        now,
        &current.evaluator,
    )?;
    assert_eq!(ordinary.status(), CurrentAcceptanceStatus::Unacceptable);
    assert!(
        ordinary
            .reasons()
            .contains(&CurrentAcceptanceReason::HistoricalParticipantBlocked)
    );
    assert!(ordinary.reasons().iter().any(|reason| matches!(reason,
        CurrentAcceptanceReason::Facet(key, eqm_engine::FacetStatus::Waived)
            if key.requirement.as_str() == REQUIREMENT && key.facet == Facet::Behavior
    )));
    let historical_deviation = historical.deviation()?;
    let current_deviation = current.deviation()?;
    assert_ne!(historical.context, current.context);
    assert_ne!(
        historical_deviation.obligation,
        current_deviation.obligation
    );
    assert_ne!(historical_deviation.approval, current_deviation.approval);
    let request = ConditionalFixture::request(&historical, vec![historical_deviation.clone()])?;
    let promotion_approval = Sha256Digest::hash_content(b"protected fixture promotion approval");
    let pin =
        ProtectedReleaseAuthorizationPin::from_operator(request.digest(), promotion_approval, None);
    let prepared = prepare_release_authorization(
        &request,
        historical.readiness()?,
        &historical.evaluator,
        pin,
    )?;
    let issued = issue_release_authorization(
        &prepared,
        &archive,
        &current.evaluation,
        now,
        &current.evaluator,
    )?;
    assert_eq!(issued.record().request_digest(), request.digest());
    assert_eq!(
        issued.record().record().current_evaluation(),
        current.readiness()?.decision().digest()
    );
    assert_eq!(issued.record().record().approval(), promotion_approval);
    assert_eq!(
        issued
            .record()
            .record()
            .terms()
            .allowed_deviations
            .as_slice(),
        std::slice::from_ref(historical_deviation)
    );

    let foreign = historical
        .foreign_deviation
        .clone()
        .ok_or("same waiver ID for another artifact")?;
    assert_eq!(foreign.waiver, historical_deviation.waiver);
    assert_eq!(foreign.obligation, historical_deviation.obligation);
    assert_ne!(foreign.approval, historical_deviation.approval);
    let foreign = ConditionalFixture::request(&historical, vec![foreign])?;
    let pin =
        ProtectedReleaseAuthorizationPin::from_operator(foreign.digest(), promotion_approval, None);
    let wrong_subject = prepare_release_authorization(
        &foreign,
        historical.readiness()?,
        &historical.evaluator,
        pin,
    )?;
    assert!(matches!(
        issue_release_authorization(
            &wrong_subject,
            &archive,
            &current.evaluation,
            now,
            &current.evaluator
        ),
        Err(ReleaseAuthorizationIssueError::Deviations),
    ));

    let replacement = fixture.evaluate(
        now,
        historical_at,
        FixtureApproval::ExactAndForeignSubject(Sha256Digest::hash_content(
            b"another fixture waiver approval original",
        )),
    )?;
    replacement.assert_outcome("waived", Some(WAIVER))?;
    assert_eq!(replacement.context, current.context);
    let replacement_deviation = replacement.deviation()?;
    assert_eq!(
        replacement_deviation.obligation,
        current_deviation.obligation
    );
    assert_ne!(replacement_deviation.approval, current_deviation.approval);
    assert!(matches!(
        issue_release_authorization(
            &prepared,
            &archive,
            &replacement.evaluation,
            now,
            &replacement.evaluator
        ),
        Err(ReleaseAuthorizationIssueError::Deviations),
    ));
    Ok(())
}

#[test]
fn issuance_refuses_unused_exact_deviation_permission() -> Result<(), Box<dyn Error>> {
    let historical_at = "2026-08-08T00:00:02Z".parse()?;
    let now = "2026-08-08T00:00:03Z".parse()?;
    let provenance = Sha256Digest::hash_content(b"immutable unused fixture waiver approval");
    let mut fixture = ConditionalFixture::new(historical_at, false)?;
    let approvals = FixtureApproval::Exact(provenance);
    let historical = fixture.evaluate(historical_at, historical_at, approvals)?;
    historical.assert_outcome("satisfied", None)?;
    let archive = fixture.archive(&historical)?;
    let current = fixture.evaluate(now, historical_at, approvals)?;
    current.assert_outcome("satisfied", None)?;
    let baseline = ConditionalFixture::request(&historical, Vec::new())?;
    let approval = Sha256Digest::hash_content(b"protected fixture promotion approval");
    let baseline_pin =
        ProtectedReleaseAuthorizationPin::from_operator(baseline.digest(), approval, None);
    let baseline = prepare_release_authorization(
        &baseline,
        historical.readiness()?,
        &historical.evaluator,
        baseline_pin,
    )?;
    issue_release_authorization(
        &baseline,
        &archive,
        &current.evaluation,
        now,
        &current.evaluator,
    )?;
    let unknown = fixture.evaluate(now, historical_at, FixtureApproval::MissingVerification)?;
    unknown.assert_outcome("unknown", None)?;
    assert!(matches!(
        issue_release_authorization(
            &baseline,
            &archive,
            &unknown.evaluation,
            now,
            &unknown.evaluator
        ),
        Err(ReleaseAuthorizationIssueError::CurrentAcceptance),
    ));
    let request = ConditionalFixture::request(&historical, vec![historical.deviation()?.clone()])?;
    let pin = ProtectedReleaseAuthorizationPin::from_operator(request.digest(), approval, None);
    let prepared = prepare_release_authorization(
        &request,
        historical.readiness()?,
        &historical.evaluator,
        pin,
    )?;
    assert!(matches!(
        issue_release_authorization(
            &prepared,
            &archive,
            &current.evaluation,
            now,
            &current.evaluator
        ),
        Err(ReleaseAuthorizationIssueError::Deviations),
    ));
    Ok(())
}

#[test]
fn issuance_refuses_verified_failed_review_without_an_applied_waiver() -> Result<(), Box<dyn Error>>
{
    let historical_at = "2026-08-08T00:00:02Z".parse()?;
    let now = "2026-08-08T00:00:03Z".parse()?;
    let mut fixture = ConditionalFixture::new(historical_at, true)?;
    let historical = fixture.evaluate(historical_at, historical_at, FixtureApproval::None)?;
    historical.assert_outcome("failed", None)?;
    let archive = fixture.archive(&historical)?;
    let current = fixture.evaluate(now, historical_at, FixtureApproval::None)?;
    current.assert_outcome("failed", None)?;
    let request = ConditionalFixture::request(&historical, Vec::new())?;
    let approval = Sha256Digest::hash_content(b"protected fixture promotion approval");
    let pin = ProtectedReleaseAuthorizationPin::from_operator(request.digest(), approval, None);
    let prepared = prepare_release_authorization(
        &request,
        historical.readiness()?,
        &historical.evaluator,
        pin,
    )?;
    assert!(matches!(
        issue_release_authorization(
            &prepared,
            &archive,
            &current.evaluation,
            now,
            &current.evaluator
        ),
        Err(ReleaseAuthorizationIssueError::CurrentAcceptance),
    ));
    Ok(())
}
