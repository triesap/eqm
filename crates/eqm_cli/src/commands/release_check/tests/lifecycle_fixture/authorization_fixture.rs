use super::super::snapshot_fixture::SnapshotFixture;
use eqm_application::authority::ProtectedEvaluatorReceipt;
use eqm_application::release::{
    CandidateReadiness, ProtectedReleaseAuthorizationPin, ReleaseAuthorizationAdmissionError,
    prepare_release_authorization,
};
use eqm_domain::{
    ObligationDigest, PolicySelectionDigest, ReleaseAuthorizationRecord,
    ReleaseAuthorizationRequest, ReleaseAuthorizationRequestInput,
    ReleaseAuthorizationSubjectClaim, ReleaseAuthorizationSubjectConfigurationClaim,
    ReleaseAuthorizationSubjectManifest, ReleaseChannel, ReleaseDeviation,
    ReleasePromotionArtifact, SelectorText, Sha256Digest, WaiverId,
};
use eqm_protocol::{
    CheckedReleaseAuthorizationRecordV2, CheckedReleaseAuthorizationRequestV2,
    CheckedReleaseEvaluationContextV2, CheckedSubjectManifestV2, canonical_member_bytes,
};
use serde_json::Value;
use std::error::Error;

pub(super) struct AuthorizationFixture {
    pub request: CheckedReleaseAuthorizationRequestV2,
    pub issue_pin: ProtectedReleaseAuthorizationPin,
    pub retained_record_pin: ProtectedReleaseAuthorizationPin,
}

pub(super) fn assert_protected_authorization(
    readiness: &CandidateReadiness,
    context: &CheckedReleaseEvaluationContextV2,
    fixture: &SnapshotFixture,
    evaluator: &ProtectedEvaluatorReceipt,
    policy_selection: PolicySelectionDigest,
) -> Result<AuthorizationFixture, Box<dyn Error>> {
    use ReleaseAuthorizationAdmissionError::{
        Deviations, Evaluator, Readiness, RecordClaims, RecordPin, RequestPin, Subjects,
    };

    let saved: Value = serde_json::from_slice(readiness.decision().bytes())?;
    let manifest = CheckedSubjectManifestV2::from_bytes(&canonical_member_bytes(
        &saved["inputs"]["subjects"]["assignments"],
    )?)?;
    let matched = fixture.matched_subjects(&manifest)?;
    let subjects = ReleaseAuthorizationSubjectManifest::from_manifest(&matched)?;
    let with_assignments = |assignments| {
        ReleaseAuthorizationSubjectManifest::new(
            matched.id().clone(),
            matched.revision(),
            assignments,
        )
    };
    let [peer, web] = subjects.assignments() else {
        return Err("readiness must retain both complete occurrences".into());
    };
    assert_ne!(peer.occurrence, web.occurrence);
    assert_eq!(peer.artifact, web.artifact);
    assert_eq!(web.occurrence.as_str(), "web");
    let artifact = web.artifact;
    let promoted = ReleasePromotionArtifact {
        occurrence: web.occurrence.clone(),
        artifact,
    };
    let partial = with_assignments(vec![web.clone()])?;
    let peer_promotion = ReleasePromotionArtifact {
        occurrence: peer.occurrence.clone(),
        artifact,
    };
    let substituted_artifact =
        Sha256Digest::hash_content(b"different artifact from the same commit");
    let foreign_manifest = with_assignments(vec![
        peer.clone(),
        ReleaseAuthorizationSubjectClaim {
            artifact: substituted_artifact,
            ..web.clone()
        },
    ])?;
    let ReleaseAuthorizationSubjectConfigurationClaim::Target(configuration) = &web.configuration
    else {
        return Err("readiness occurrence requires a target configuration".into());
    };
    let same_digest_wrong_configuration = with_assignments(vec![
        peer.clone(),
        ReleaseAuthorizationSubjectClaim {
            configuration: ReleaseAuthorizationSubjectConfigurationClaim::Provider(*configuration),
            ..web.clone()
        },
    ])?;
    let foreign_promotion = ReleasePromotionArtifact {
        occurrence: web.occurrence.clone(),
        artifact: substituted_artifact,
    };
    let terms = ReleaseAuthorizationRequestInput {
        decision: readiness.decision().digest(),
        readiness_context: context.digest().as_digest(),
        authority: evaluator.authority().as_digest(),
        evaluator_receipt: evaluator.digest(),
        policy_selection: policy_selection.as_digest(),
        trust_configuration: evaluator.trust_configuration().as_digest(),
        subjects,
        artifacts: vec![promoted],
        promotion: SelectorText::new("fixture.promotion-1")?,
        destination: SelectorText::new("fixture.destination-1")?,
        channel: ReleaseChannel::Production,
        valid_from: "2026-08-08T00:00:04Z".parse()?,
        valid_until: "2026-08-10T00:01:00Z".parse()?,
        allowed_deviations: Vec::new(),
    };
    let project = |terms| -> Result<_, Box<dyn Error>> {
        Ok(CheckedReleaseAuthorizationRequestV2::from_request(
            &ReleaseAuthorizationRequest::new(terms)?,
        )?)
    };
    let wire_request = project(terms.clone())?;
    let mut request_bytes = wire_request.raw_bytes().to_vec();
    request_bytes.push(b'\n');
    let request = CheckedReleaseAuthorizationRequestV2::from_bytes(&request_bytes)?;
    let approved_request = request.digest();
    let approval = Sha256Digest::hash_content(b"retained fixture approval original");
    let current_evaluation =
        Sha256Digest::hash_content(b"separate fixture present-day evaluation claim");
    let issued_at = "2026-08-08T00:00:04Z".parse()?;
    let project_record = |terms, approval, issued_at| -> Result<_, Box<dyn Error>> {
        let record = ReleaseAuthorizationRecord::new(
            ReleaseAuthorizationRequest::new(terms)?,
            current_evaluation,
            approval,
            issued_at,
        )?;
        Ok(CheckedReleaseAuthorizationRecordV2::from_record(&record)?)
    };
    let wire_record = project_record(terms.clone(), approval, issued_at)?;
    let mut record_bytes = wire_record.raw_bytes().to_vec();
    record_bytes.push(b'\n');
    let record = CheckedReleaseAuthorizationRecordV2::from_bytes(&record_bytes)?;
    assert_eq!(
        request.subject_manifest_digest(),
        manifest.digest().as_digest()
    );
    assert_eq!(request.request().terms().subjects.assignments().len(), 2);
    assert_eq!(request.request().terms().artifacts.len(), 1);
    assert_ne!(
        record.record().current_evaluation(),
        record.record().terms().decision
    );

    let request_only =
        ProtectedReleaseAuthorizationPin::from_operator(approved_request, approval, None);
    let prepared = prepare_release_authorization(&request, readiness, evaluator, request_only)?;
    assert_eq!(prepared.request().raw_bytes(), request_bytes);
    assert!(matches!(prepared.bind_record(&record), Err(RecordPin)));

    let pinned = ProtectedReleaseAuthorizationPin::from_operator(
        approved_request,
        approval,
        Some(record.digest()),
    );
    let prepared = prepare_release_authorization(&request, readiness, evaluator, pinned)?;
    assert_eq!(
        prepared.bind_record(&record)?.record().raw_bytes(),
        record_bytes
    );

    let other_destination = ReleaseAuthorizationRequestInput {
        destination: SelectorText::new("fixture.destination-2")?,
        ..terms.clone()
    };
    for substituted in [
        other_destination.clone(),
        ReleaseAuthorizationRequestInput {
            artifacts: vec![peer_promotion],
            ..terms.clone()
        },
        ReleaseAuthorizationRequestInput {
            channel: ReleaseChannel::Beta,
            ..terms.clone()
        },
        ReleaseAuthorizationRequestInput {
            promotion: SelectorText::new("fixture.promotion-2")?,
            ..terms.clone()
        },
        ReleaseAuthorizationRequestInput {
            valid_until: "2026-08-08T00:01:01Z".parse()?,
            ..terms.clone()
        },
    ] {
        assert!(matches!(
            prepare_release_authorization(
                &project(substituted)?,
                readiness,
                evaluator,
                request_only
            ),
            Err(RequestPin)
        ));
    }

    let unapproved_reference = saved["scope"]["records"]
        .as_array()
        .ok_or("exact scope")?
        .iter()
        .find(|record| record["kind"] == "required")
        .ok_or("required scope")?;
    let unapproved = ReleaseDeviation {
        obligation: ObligationDigest::hash_content(&canonical_member_bytes(
            &unapproved_reference["coordinate"],
        )?)
        .as_digest(),
        waiver: WaiverId::new("waiver.fixture.release")?,
        approval: Sha256Digest::hash_content(b"unconfigured waiver approval"),
    };
    for (substituted, expected) in [
        (
            ReleaseAuthorizationRequestInput {
                decision: current_evaluation,
                ..terms.clone()
            },
            Readiness,
        ),
        (
            ReleaseAuthorizationRequestInput {
                readiness_context: Sha256Digest::hash_content(b"different readiness context claim"),
                ..terms.clone()
            },
            Readiness,
        ),
        (
            ReleaseAuthorizationRequestInput {
                authority: Sha256Digest::hash_content(b"different authority claim"),
                ..terms.clone()
            },
            Evaluator,
        ),
        (
            ReleaseAuthorizationRequestInput {
                policy_selection: Sha256Digest::hash_content(b"other policy"),
                ..terms.clone()
            },
            Evaluator,
        ),
        (
            ReleaseAuthorizationRequestInput {
                evaluator_receipt: current_evaluation,
                ..terms.clone()
            },
            Evaluator,
        ),
        (
            ReleaseAuthorizationRequestInput {
                trust_configuration: Sha256Digest::hash_content(b"different trust claim"),
                ..terms.clone()
            },
            Evaluator,
        ),
        (
            ReleaseAuthorizationRequestInput {
                subjects: partial,
                ..terms.clone()
            },
            Subjects,
        ),
        (
            ReleaseAuthorizationRequestInput {
                subjects: same_digest_wrong_configuration,
                ..terms.clone()
            },
            Subjects,
        ),
        (
            ReleaseAuthorizationRequestInput {
                subjects: foreign_manifest,
                artifacts: vec![foreign_promotion],
                ..terms.clone()
            },
            Subjects,
        ),
        (
            ReleaseAuthorizationRequestInput {
                allowed_deviations: vec![unapproved],
                ..terms.clone()
            },
            Deviations,
        ),
    ] {
        let substituted = project(substituted)?;
        let pin =
            ProtectedReleaseAuthorizationPin::from_operator(substituted.digest(), approval, None);
        let Err(error) = prepare_release_authorization(&substituted, readiness, evaluator, pin)
        else {
            return Err(format!("substituted readiness request skipped {expected}").into());
        };
        assert_eq!(error, expected);
    }

    for substituted in [
        project_record(other_destination, approval, issued_at)?,
        project_record(terms.clone(), current_evaluation, issued_at)?,
        project_record(terms, approval, "2026-08-08T00:00:00Z".parse()?)?,
    ] {
        assert!(matches!(prepared.bind_record(&substituted), Err(RecordPin)));
        let pin = ProtectedReleaseAuthorizationPin::from_operator(
            approved_request,
            approval,
            Some(substituted.digest()),
        );
        let prepared = prepare_release_authorization(&request, readiness, evaluator, pin)?;
        assert!(matches!(
            prepared.bind_record(&substituted),
            Err(RecordClaims)
        ));
    }
    Ok(AuthorizationFixture {
        request,
        issue_pin: request_only,
        retained_record_pin: pinned,
    })
}
