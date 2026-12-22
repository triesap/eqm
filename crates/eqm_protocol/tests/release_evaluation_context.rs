//! Strict reader and generated schema parity for the v2 release context.

use eqm_domain::{EvaluationContextDigest, SchemaKind, SchemaUri, SchemaVersion};
use eqm_protocol::{
    CheckedReleaseEvaluationContextV2, CheckedReleaseEvaluationPhaseV2,
    RELEASE_EVALUATION_CONTEXT_SCHEMA_V2, ReleaseEvaluationContextError, StrictJsonError,
    protocol_schemas,
};
use jsonschema::Draft;
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;

const SCHEMA: &str = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/protocol/release-evaluation-context.schema.json";
const EVALUATED_AT: &str = "2026-12-21T14:52:13.125Z";
const TARGET: &str = "web.production";
const DEPLOYED_DIGESTS: [&str; 5] = [
    "readiness_context_digest",
    "readiness_decision_digest",
    "deployment_record_digest",
    "deployment_receipt_digest",
    "runtime_facts_digest",
];

fn digest(digit: &str) -> String {
    format!("sha256:{}", digit.repeat(64))
}

fn context(phase: Value) -> Value {
    json!({
        "schema": SCHEMA,
        "candidate_manifest_digest": digest("a"),
        "target": TARGET,
        "evaluated_at": EVALUATED_AT,
        "phase": phase,
    })
}

fn deployed() -> Value {
    context(json!({
        "kind": "deployed_conformance",
        "readiness_context_digest": digest("b"),
        "readiness_decision_digest": digest("c"),
        "deployment_record_digest": digest("9"),
        "deployment_receipt_digest": digest("d"),
        "runtime_facts_digest": digest("e"),
    }))
}

fn checked(value: &Value) -> Result<CheckedReleaseEvaluationContextV2, Box<dyn Error>> {
    Ok(CheckedReleaseEvaluationContextV2::from_bytes(
        &serde_json::to_vec(value)?,
    )?)
}

#[test]
fn checked_context_retains_originals_and_binds_each_semantic_axis() -> Result<(), Box<dyn Error>> {
    let candidate = digest("a");
    let original = format!(
        r#"{{ "target": "{TARGET}", "schema": "{SCHEMA}", "phase": {{ "kind": "candidate_readiness" }}, "evaluated_at": "{EVALUATED_AT}", "candidate_manifest_digest": "{candidate}" }}"#
    );
    let canonical = format!(
        r#"{{"candidate_manifest_digest":"{candidate}","evaluated_at":"{EVALUATED_AT}","phase":{{"kind":"candidate_readiness"}},"schema":"{SCHEMA}","target":"{TARGET}"}}"#
    );
    let readiness = CheckedReleaseEvaluationContextV2::from_bytes(original.as_bytes())?;
    let reencoded = CheckedReleaseEvaluationContextV2::from_bytes(canonical.as_bytes())?;
    assert_eq!(readiness.raw_bytes(), original.as_bytes());
    assert_eq!(reencoded.raw_bytes(), canonical.as_bytes());
    assert_ne!(readiness.raw_bytes(), reencoded.raw_bytes());
    assert_eq!(readiness.semantic_bytes(), canonical.as_bytes());
    assert_eq!(
        readiness.digest(),
        EvaluationContextDigest::hash_content(canonical.as_bytes())
    );
    assert_eq!(readiness.digest(), reencoded.digest());
    assert_eq!(readiness.candidate_manifest_digest(), candidate.parse()?);
    assert_eq!(readiness.target().as_str(), TARGET);
    assert_eq!(readiness.evaluated_at().to_string(), EVALUATED_AT);
    assert_eq!(
        readiness.phase(),
        CheckedReleaseEvaluationPhaseV2::CandidateReadiness
    );

    let document = deployed();
    let deployment = checked(&document)?;
    assert_eq!(
        deployment.phase(),
        CheckedReleaseEvaluationPhaseV2::DeployedConformance {
            readiness_context_digest: digest("b").parse()?,
            readiness_decision_digest: digest("c").parse()?,
            deployment_record_digest: digest("9").parse()?,
            deployment_receipt_digest: digest("d").parse()?,
            runtime_facts_digest: digest("e").parse()?,
        }
    );
    assert_ne!(deployment.digest(), readiness.digest());
    for field in DEPLOYED_DIGESTS {
        let mut changed = document.clone();
        changed["phase"][field] = json!(digest("f"));
        assert_ne!(checked(&changed)?.digest(), deployment.digest(), "{field}");
    }
    for (field, replacement) in [
        ("candidate_manifest_digest", json!(digest("f"))),
        ("target", json!("web.staging")),
        ("evaluated_at", json!("2026-12-21T14:52:14Z")),
    ] {
        let mut changed = document.clone();
        changed[field] = replacement;
        assert_ne!(checked(&changed)?.digest(), deployment.digest(), "{field}");
    }
    Ok(())
}

#[test]
fn reader_and_generated_v2_schema_agree_on_closed_phase_and_field_shapes()
-> Result<(), Box<dyn Error>> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/v2/protocol/release-evaluation-context.schema.json");
    let schema: Value = serde_json::from_slice(&std::fs::read(file)?)?;
    assert_eq!(schema["$id"], SCHEMA);
    assert_eq!(RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string(), SCHEMA);
    assert!(protocol_schemas(SchemaVersion::V2).contains(&RELEASE_EVALUATION_CONTEXT_SCHEMA_V2));
    assert!(
        protocol_schemas(SchemaVersion::V1)
            .iter()
            .all(|uri| uri.kind() != SchemaKind::ReleaseEvaluationContext)
    );
    assert!(SCHEMA.replace("/v2/", "/v1/").parse::<SchemaUri>().is_err());
    let validator = jsonschema::options()
        .with_draft(Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)?;

    let deployment = deployed();
    let readiness = context(json!({"kind": "candidate_readiness"}));
    for positive in [&deployment, &readiness] {
        assert!(validator.is_valid(positive));
        assert!(checked(positive).is_ok());
    }

    let assert_invalid = |document: &Value| {
        assert!(!validator.is_valid(document), "{document}");
        assert!(checked(document).is_err(), "{document}");
    };
    for (field, value) in [
        ("schema", json!(SCHEMA.replace("/v2/", "/v1/"))),
        ("candidate_manifest_digest", json!(digest("A"))),
        ("target", json!("Web.Production")),
        ("evaluated_at", json!("2026-12-21T14:52:13.1250Z")),
        ("phase", json!({"kind": "deployment"})),
        ("foreign", json!(true)),
    ] {
        let mut changed = readiness.clone();
        changed[field] = value;
        assert_invalid(&changed);
    }
    for field in [
        "schema",
        "candidate_manifest_digest",
        "target",
        "evaluated_at",
        "phase",
    ] {
        let mut changed = readiness.clone();
        changed[field] = Value::Null;
        assert_invalid(&changed);
        changed
            .as_object_mut()
            .ok_or("expected context object")?
            .remove(field);
        assert_invalid(&changed);
    }
    for field in DEPLOYED_DIGESTS {
        let mut changed = deployment.clone();
        for malformed in [
            Value::Null,
            json!(digest("A")),
            json!(format!("{}\n", digest("a"))),
        ] {
            changed["phase"][field] = malformed;
            assert_invalid(&changed);
        }
        changed["phase"]
            .as_object_mut()
            .ok_or("expected phase object")?
            .remove(field);
        assert_invalid(&changed);
        let mut changed = readiness.clone();
        changed["phase"][field] = json!(digest("a"));
        assert_invalid(&changed);
    }
    for phase in [
        json!("candidate_readiness"),
        json!({}),
        json!({"kind": null}),
        json!({"kind": "candidate_readiness", "unknown": true}),
    ] {
        assert_invalid(&context(phase));
    }
    let mut changed = deployment;
    changed["phase"]["unknown"] = json!(true);
    assert_invalid(&changed);
    Ok(())
}

#[test]
fn checked_reader_refuses_duplicate_members_at_both_levels() -> Result<(), Box<dyn Error>> {
    let bytes = serde_json::to_string(&deployed())?;
    for (first, duplicate) in [
        (r#""target":"#, r#""target":"other","target":"#),
        (r#""kind":"#, r#""\u006bind":"other","kind":"#),
    ] {
        let malformed = bytes.replacen(first, duplicate, 1);
        assert_ne!(malformed, bytes);
        assert_eq!(
            CheckedReleaseEvaluationContextV2::from_bytes(malformed.as_bytes()),
            Err(ReleaseEvaluationContextError::Json(
                StrictJsonError::DuplicateMember
            ))
        );
    }
    Ok(())
}
