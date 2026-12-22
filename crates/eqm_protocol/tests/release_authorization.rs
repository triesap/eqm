//! Checked release authorization wire claims and generated schema parity.

use eqm_domain::{
    AuthorityDigest, EvaluationContextDigest, OccurrenceId, PolicySelectionDigest,
    ReleaseAuthorizationError, ReleaseAuthorizationRecord, ReleaseAuthorizationRequest,
    ReleaseAuthorizationRequestInput, ReleaseAuthorizationSubjectClaim,
    ReleaseAuthorizationSubjectConfigurationClaim, ReleaseAuthorizationSubjectManifest,
    ReleaseChannel, ReleasePromotionArtifact, RepositoryIdentity, Revision, SchemaKind, SchemaUri,
    SchemaVersion, SelectorText, Sha256Digest, SourceCommit, TrustConfigurationDigest,
};
use eqm_protocol::{
    CheckedReleaseAuthorizationRecordV2, CheckedReleaseAuthorizationRequestV2,
    RELEASE_AUTHORIZATION_SCHEMA_V2, ReleaseAuthorizationV2Error, SUBJECT_MANIFEST_SCHEMA_V2,
    StrictJsonError, protocol_schemas,
};
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;

fn digest(hex: char) -> String {
    format!("sha256:{}", hex.to_string().repeat(64))
}

fn request() -> Value {
    let entry = |occurrence, configuration: &str, artifact| {
        let mut entry = json!({
            "occurrence": occurrence,
            "repository": "https://example.com/team/source",
            "source_commit": "a".repeat(40),
            "source_content_digest": digest('1'),
            "build_id": "fixture-build",
            "artifact_digest": digest(artifact),
        });
        entry[configuration] = json!(digest('2'));
        entry
    };
    json!({
        "schema": RELEASE_AUTHORIZATION_SCHEMA_V2.to_string(),
        "kind": "request",
        "terms": {
            "decision": digest('3'),
            "readiness_context": digest('4'),
            "authority": digest('5'),
            "evaluator_receipt": digest('6'),
            "policy_selection": digest('7'),
            "trust_configuration": digest('8'),
            "subjects": {
                "schema": SUBJECT_MANIFEST_SCHEMA_V2.to_string(),
                "id": "release.fixture",
                "revision": 1,
                "entries": [
                    entry("web", "target_configuration_digest", 'a'),
                    entry("mail", "provider_configuration_digest", 'a'),
                    entry("mobile", "target_configuration_digest", 'b')
                ],
            },
            "artifacts": [
                {"occurrence": "web", "artifact": digest('a')},
                {"occurrence": "mail", "artifact": digest('a')}
            ],
            "promotion": "planned-fixture-promotion",
            "destination": "isolated-fixture-environment",
            "channel": "internal",
            "valid_from": "2026-12-22T12:00:00.125Z",
            "valid_until": "2026-12-22T12:00:01Z",
            "allowed_deviations": [
                {"obligation": digest('c'), "waiver": "waiver.fixture", "approval": digest('d')},
                {"obligation": digest('e'), "waiver": "waiver.fixture", "approval": digest('f')}
            ],
        }
    })
}

fn record() -> Result<Value, Box<dyn Error>> {
    let mut document = request();
    let checked =
        CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&document)?)?;
    document["kind"] = json!("record");
    document["request_digest"] = json!(checked.digest().to_string());
    document["current_evaluation"] = json!(digest('1'));
    document["approval_digest"] = json!(digest('9'));
    document["issued_at"] = json!("2026-12-22T12:00:00.500Z");
    Ok(document)
}

#[test]
fn exact_identities_are_canonical_with_complete_subjects_and_a_promotion_subset()
-> Result<(), Box<dyn Error>> {
    let mut document = request();
    let original = serde_json::to_vec_pretty(&document)?;
    let checked = CheckedReleaseAuthorizationRequestV2::from_bytes(&original)?;
    assert_eq!(checked.raw_bytes(), original);
    assert_eq!(checked.request().terms().subjects.assignments().len(), 3);
    assert_eq!(checked.request().terms().artifacts.len(), 2);
    assert_eq!(
        checked.request().terms().artifacts[0].artifact,
        checked.request().terms().artifacts[1].artifact
    );
    assert_eq!(
        checked.subject_manifest_digest(),
        serde_json::from_value::<eqm_protocol::SubjectManifestV2Dto>(
            document["terms"]["subjects"].clone()
        )?
        .subject_manifest_digest()?
        .as_digest()
    );
    for ordered in [
        "/terms/subjects/entries",
        "/terms/artifacts",
        "/terms/allowed_deviations",
    ] {
        document
            .pointer_mut(ordered)
            .and_then(Value::as_array_mut)
            .ok_or("set")?
            .reverse();
    }
    let permuted =
        CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&document)?)?;
    assert_ne!(checked.raw_bytes(), permuted.raw_bytes());
    assert_eq!(checked.semantic_bytes(), permuted.semantic_bytes());
    assert_eq!(checked.digest(), permuted.digest());

    let mut document = record()?;
    let record =
        CheckedReleaseAuthorizationRecordV2::from_bytes(&serde_json::to_vec_pretty(&document)?)?;
    assert_eq!(record.request_digest(), checked.digest());
    assert_eq!(record.record().request(), checked.request());
    assert_ne!(
        record.record().current_evaluation(),
        checked.request().terms().decision
    );
    assert_ne!(record.digest().as_digest(), checked.digest().as_digest());
    document["terms"]["destination"] = json!("another-destination");
    assert_eq!(
        CheckedReleaseAuthorizationRecordV2::from_bytes(&serde_json::to_vec(&document)?),
        Err(ReleaseAuthorizationV2Error::RequestMismatch)
    );
    document["terms"]["destination"] = json!("isolated-fixture-environment");
    document["issued_at"] = document["terms"]["valid_until"].clone();
    assert_eq!(
        CheckedReleaseAuthorizationRecordV2::from_bytes(&serde_json::to_vec(&document)?),
        Err(ReleaseAuthorizationV2Error::Domain(
            ReleaseAuthorizationError::IssuedAtOrAfterValidityEnd
        ))
    );
    Ok(())
}

#[test]
fn typed_domain_projection_round_trips_as_wire_claims() -> Result<(), Box<dyn Error>> {
    use ReleaseAuthorizationSubjectConfigurationClaim::{Provider, Target};
    let raw = Sha256Digest::hash_content(b"fixture");
    let repository: RepositoryIdentity = "https://example.com/team/source".parse()?;
    let web = OccurrenceId::new("web")?;
    let mail = OccurrenceId::new("mail")?;
    let commit: SourceCommit = "a".repeat(40).parse()?;
    let build_id = SelectorText::new("build")?;
    let assignment = |occurrence, configuration| ReleaseAuthorizationSubjectClaim {
        occurrence,
        repository: repository.clone(),
        source_commit: commit.clone(),
        source_content: raw,
        configuration,
        build_id: build_id.clone(),
        artifact: raw,
    };
    let authority = AuthorityDigest::hash_content(b"operator");
    let target_config = Sha256Digest::hash_content(b"web");
    let provider_config = Sha256Digest::hash_content(b"mail");
    let request = ReleaseAuthorizationRequest::new(ReleaseAuthorizationRequestInput {
        decision: raw,
        readiness_context: EvaluationContextDigest::hash_content(b"ready").as_digest(),
        authority: authority.as_digest(),
        evaluator_receipt: raw,
        policy_selection: PolicySelectionDigest::hash_content(b"policy").as_digest(),
        trust_configuration: TrustConfigurationDigest::hash_content(b"trust").as_digest(),
        subjects: ReleaseAuthorizationSubjectManifest::new(
            SelectorText::new("fixture")?,
            Revision::new(1)?,
            vec![
                assignment(web.clone(), Target(target_config)),
                assignment(mail, Provider(provider_config)),
            ],
        )?,
        artifacts: vec![ReleasePromotionArtifact {
            occurrence: web,
            artifact: raw,
        }],
        promotion: SelectorText::new("promotion")?,
        destination: SelectorText::new("destination")?,
        channel: ReleaseChannel::Internal,
        valid_from: "2026-12-22T12:00:00Z".parse()?,
        valid_until: "2026-12-22T12:00:01Z".parse()?,
        allowed_deviations: vec![],
    })?;
    let checked = CheckedReleaseAuthorizationRequestV2::from_request(&request)?;
    let terms = checked.request().terms();
    let authority_claim: Sha256Digest = terms.authority;
    assert_eq!(authority_claim, authority.as_digest());
    assert_eq!(
        terms.subjects.assignments()[0].configuration,
        Provider(provider_config)
    );
    assert_eq!(
        terms.subjects.assignments()[1].configuration,
        Target(target_config)
    );
    assert_eq!(
        checked,
        CheckedReleaseAuthorizationRequestV2::from_bytes(checked.raw_bytes())?
    );
    let record = ReleaseAuthorizationRecord::new(
        request,
        Sha256Digest::hash_content(b"current"),
        raw,
        "2026-12-22T12:00:00.500Z".parse()?,
    )?;
    let checked_record = CheckedReleaseAuthorizationRecordV2::from_record(&record)?;
    assert_eq!(checked_record.request_digest(), checked.digest());
    assert_eq!(
        checked_record,
        CheckedReleaseAuthorizationRecordV2::from_bytes(checked_record.raw_bytes())?
    );
    Ok(())
}

#[test]
fn strict_reader_and_generated_schema_are_exact_for_each_branch() -> Result<(), Box<dyn Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/v2/protocol/release-authorization.schema.json");
    let schema: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    assert_eq!(schema["$id"], RELEASE_AUTHORIZATION_SCHEMA_V2.to_string());
    assert_eq!(
        SchemaUri::new(SchemaKind::ReleaseAuthorization),
        RELEASE_AUTHORIZATION_SCHEMA_V2
    );
    assert!(SchemaUri::try_versioned(SchemaKind::ReleaseAuthorization, SchemaVersion::V1).is_err());
    assert!(!protocol_schemas(SchemaVersion::V1).contains(&RELEASE_AUTHORIZATION_SCHEMA_V2));
    assert!(protocol_schemas(SchemaVersion::V2).contains(&RELEASE_AUTHORIZATION_SCHEMA_V2));
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)?;
    let request = request();
    let record = record()?;
    assert!(validator.is_valid(&request));
    assert!(validator.is_valid(&record));
    assert!(
        CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&record)?).is_err()
    );
    assert!(
        CheckedReleaseAuthorizationRecordV2::from_bytes(&serde_json::to_vec(&request)?).is_err()
    );
    for (pointer, value) in [
        (
            "/schema",
            json!(
                RELEASE_AUTHORIZATION_SCHEMA_V2
                    .to_string()
                    .replace("/v2/", "/v1/")
            ),
        ),
        ("/kind", json!("authorization")),
        ("/terms/destination", Value::Null),
        ("/terms/policy_selection", json!(digest('A'))),
        ("/terms/artifacts", json!([])),
        (
            "/terms/subjects/entries/0/source_content_digest",
            Value::Null,
        ),
        ("/terms/subjects/entries/0/build_id", Value::Null),
        ("/terms/subjects/entries/0/artifact_digest", Value::Null),
    ] {
        let mut changed = request.clone();
        *changed.pointer_mut(pointer).ok_or("fixture member")? = value;
        assert!(!validator.is_valid(&changed), "{pointer}");
        assert!(
            CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&changed)?)
                .is_err(),
            "{pointer}"
        );
    }
    for member in [
        "source_content_digest",
        "build_id",
        "artifact_digest",
        "target_configuration_digest",
    ] {
        let mut changed = request.clone();
        changed["terms"]["subjects"]["entries"][0]
            .as_object_mut()
            .ok_or("subject entry")?
            .remove(member);
        assert!(!validator.is_valid(&changed), "{member}");
        assert!(
            CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&changed)?)
                .is_err(),
            "{member}"
        );
    }
    let mut both = request.clone();
    both["terms"]["subjects"]["entries"][0]["provider_configuration_digest"] = json!(digest('2'));
    assert!(!validator.is_valid(&both));
    assert!(CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&both)?).is_err());
    let mut record = record;
    record["request_digest"] = Value::Null;
    assert!(!validator.is_valid(&record));
    assert!(
        CheckedReleaseAuthorizationRecordV2::from_bytes(&serde_json::to_vec(&record)?).is_err()
    );
    Ok(())
}

#[test]
fn strict_wire_refuses_same_commit_artifact_substitution_and_ambiguous_keys()
-> Result<(), Box<dyn Error>> {
    let mut document = request();
    document["terms"]["artifacts"][0]["artifact"] = json!(digest('b'));
    assert_eq!(
        CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&document)?),
        Err(ReleaseAuthorizationV2Error::Domain(
            ReleaseAuthorizationError::ArtifactMismatch
        ))
    );
    let mut document = request();
    document["terms"]["artifacts"][1] = json!({"occurrence":"web","artifact":digest('b')});
    assert_eq!(
        CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&document)?),
        Err(ReleaseAuthorizationV2Error::Domain(
            ReleaseAuthorizationError::DuplicateArtifactOccurrence
        ))
    );
    document = request();
    document["terms"]["allowed_deviations"][1]["obligation"] = json!(digest('c'));
    assert_eq!(
        CheckedReleaseAuthorizationRequestV2::from_bytes(&serde_json::to_vec(&document)?),
        Err(ReleaseAuthorizationV2Error::Domain(
            ReleaseAuthorizationError::DuplicateDeviationObligation
        ))
    );
    let wire = serde_json::to_string(&request())?;
    let duplicate = wire.replacen(r#""channel":"#, r#""channel":"internal","channel":"#, 1);
    assert_ne!(duplicate, wire);
    assert_eq!(
        CheckedReleaseAuthorizationRequestV2::from_bytes(duplicate.as_bytes()),
        Err(ReleaseAuthorizationV2Error::Json(
            StrictJsonError::DuplicateMember
        ))
    );
    Ok(())
}
