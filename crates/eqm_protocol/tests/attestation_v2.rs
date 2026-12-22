//! Strict snapshot-statement and committed schema parity.

use eqm_protocol::{
    ATTESTATION_SCHEMA, ATTESTATION_SCHEMA_V2, AttestResultDto, AttestationSubjectDto,
    AttestationTargetConformanceV2, AttestationV2DtoError, CommandIdentity, DSSE_PAYLOAD_TYPE,
    DecisionFacetStateV2, DsseEnvelopeDto, DsseSignatureDto, EvaluationModeDto,
    IN_TOTO_STATEMENT_V1, InTotoStatementDto, InTotoStatementV2Dto, InvocationContextDto,
    MAX_REPORT_JSON_BYTES, ReportEnvelope, StrictJsonError, SubjectDigestDto,
};
use jsonschema::{Draft, Validator};
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;

const TIME: &str = "2026-12-22T12:34:56Z";

fn digest(hex: char) -> String {
    format!("sha256:{}", hex.to_string().repeat(64))
}

fn subject(name: &str, hex: char) -> AttestationSubjectDto {
    AttestationSubjectDto {
        name: name.to_owned(),
        digest: SubjectDigestDto {
            sha256: hex.to_string().repeat(64),
        },
    }
}

fn v2_statement() -> Value {
    json!({
        "_type": IN_TOTO_STATEMENT_V1,
        "predicateType": ATTESTATION_SCHEMA_V2.to_string(),
        "subject": [subject("target.web", '1'), subject("target.android", '2')],
        "predicate": {
            "decision": digest('a'),
            "input_manifest": digest('b'),
            "subject_manifest": digest('c'),
            "evaluated_at": TIME,
            "evidence": [digest('e'), digest('d')],
            "supporting": [digest('f')],
            "verification_receipts": [digest('0')],
            "target_outcomes": [
                {"target":"web", "conformance":"conditionally_conformant", "unresolved":[]},
                {"target":"android", "conformance":"nonconformant", "unresolved":[
                    {
                        "unit":"account.create",
                        "requirement":"account.create.signup.identifier#email_default",
                        "reason":"unknown_applicability",
                        "subject":{"kind":"target", "target":"android", "configuration_digest":digest('8')}
                    },
                    {
                        "unit":"account.create",
                        "requirement":"account.create.signup.otp#review",
                        "reason":"missing_scope_authority"
                    }
                ]}
            ],
            "facet_outcomes": [
                {"obligation":digest('3'), "status":"unknown"},
                {"obligation":digest('4'), "status":"failed"}
            ],
            "waivers": ["waiver.fixture"],
            "unavailable_subjects": ["target.ios"]
        }
    })
}

fn v1_statement() -> Value {
    json!({
        "_type": IN_TOTO_STATEMENT_V1,
        "predicateType": ATTESTATION_SCHEMA.to_string(),
        "subject": [subject("target.web", '1')],
        "predicate": {
            "tool_version": "0.1.0",
            "command": "attest",
            "workspace_digest": digest('a'),
            "policy_digest": digest('b'),
            "profile_values": [{"profile":"deployment.example","revision":u64::MAX,"dimension":"region","value":"eu"}],
            "evaluation_subject": {
                "repository":"https://example.com/fixture",
                "repository_id_digest":digest('c'),
                "scope":{"kind":"target","target":"web"},
                "source_commit":"a".repeat(40),
                "build_id":null,
                "artifact_digest":null,
                "target_configuration_digest":digest('d')
            },
            "evidence_digests": [digest('e')],
            "runtime_facts_digest": null,
            "release_record_digest": null,
            "trust_config_digest": digest('f'),
            "evaluated_at": TIME,
            "conformance": "unknown",
            "equivalence": "unknown",
            "release_status": "unknown",
            "waivers": []
        }
    })
}

fn validate_schema(name: &str) -> Result<Validator, Box<dyn Error>> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/v2/protocol")
        .join(format!("{name}.schema.json"));
    let schema: Value = serde_json::from_slice(&std::fs::read(file)?)?;
    Ok(jsonschema::options()
        .with_draft(Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)?)
}

fn report(statement: Value) -> Result<Value, Box<dyn Error>> {
    report_for(AttestResultDto {
        kind: CommandIdentity::Attest,
        statement,
        signed: false,
        signer: None,
    })
}

fn report_for<S: serde::Serialize>(result: AttestResultDto<S>) -> Result<Value, Box<dyn Error>> {
    let envelope = ReportEnvelope::new(
        CommandIdentity::Attest,
        None,
        InvocationContextDto::<(), ()>::new(
            EvaluationModeDto::Development,
            vec![],
            None,
            None,
            true,
            TIME.parse()?,
        )?,
        Some(result),
        vec![],
    )?;
    Ok(serde_json::from_slice(
        &envelope.to_public_json(MAX_REPORT_JSON_BYTES)?,
    )?)
}

#[test]
fn public_attest_schema_distinguishes_signed_dsse_and_unsigned_statements()
-> Result<(), Box<dyn Error>> {
    let commands = validate_schema("command-result")?;
    // The protocol schema checks the envelope shape. Application tests bind
    // and verify the actual v2 statement and signature bytes.
    let statement = DsseEnvelopeDto {
        payload_type: DSSE_PAYLOAD_TYPE.to_owned(),
        payload: "e30=".to_owned(),
        signatures: [DsseSignatureDto {
            keyid: "fixture-key".to_owned(),
            sig: "AQIDBA==".to_owned(),
        }]
        .into(),
    };
    let signed = report_for(AttestResultDto {
        kind: CommandIdentity::Attest,
        statement: statement.clone(),
        signed: true,
        signer: Some("fixture-signer".to_owned()),
    })?;
    assert!(commands.is_valid(&signed));
    assert_eq!(
        signed["result"]["statement"],
        serde_json::to_value(statement)?
    );

    let v2 = InTotoStatementV2Dto::from_json(&serde_json::to_vec(&v2_statement())?)?;
    for original in [v1_statement(), serde_json::to_value(v2)?] {
        let unsigned = report(original.clone())?;
        assert!(commands.is_valid(&unsigned));
        assert_eq!(unsigned["result"]["statement"], original);
        assert_eq!(unsigned["result"]["signed"], false);
        assert!(unsigned["result"].get("signer").is_none());
        let mut wrong_state = unsigned.clone();
        wrong_state["result"]["signed"] = json!(true);
        wrong_state["result"]["signer"] = json!("fixture-signer");
        assert!(!commands.is_valid(&wrong_state));
        let mut with_signer = unsigned;
        with_signer["result"]["signer"] = json!("fixture-signer");
        assert!(!commands.is_valid(&with_signer));
    }

    let repeated_signature = signed["result"]["statement"]["signatures"][0].clone();
    for (pointer, value) in [
        ("/result/signed", json!(false)),
        ("/result/signed", json!("true")),
        ("/result/signer", json!("")),
        ("/result/signer", Value::Null),
        ("/result/statement/payloadType", json!("application/json")),
        ("/result/statement/payload", json!("")),
        ("/result/statement/payload", json!("e30")),
        ("/result/statement/payload", json!("e31=")),
        ("/result/statement/signatures", json!([])),
        (
            "/result/statement/signatures",
            json!([repeated_signature, repeated_signature]),
        ),
        ("/result/statement/signatures/0/sig", json!("////=")),
        (
            "/result/statement/signatures/0/sig",
            json!("AAAA".repeat(4_097)),
        ),
        ("/result/statement/signatures/0/keyid", Value::Null),
    ] {
        let mut malformed = signed.clone();
        *malformed.pointer_mut(pointer).ok_or("fixture field")? = value;
        assert!(!commands.is_valid(&malformed), "{pointer}");
    }
    let mut no_signer = signed.clone();
    no_signer["result"]
        .as_object_mut()
        .ok_or("result object")?
        .remove("signer");
    assert!(!commands.is_valid(&no_signer));
    let mut unknown_envelope_field = signed;
    unknown_envelope_field["result"]["statement"]["predicate"] = json!({});
    assert!(!commands.is_valid(&unknown_envelope_field));
    Ok(())
}

#[test]
fn strict_statement_is_canonical_and_keeps_failed_and_unknown_distinct()
-> Result<(), Box<dyn Error>> {
    let mut wire = v2_statement();
    let first = InTotoStatementV2Dto::from_json(&serde_json::to_vec(&wire)?)?;
    wire["predicate"]["target_outcomes"][1]["unresolved"]
        .as_array_mut()
        .ok_or("unresolved set")?
        .reverse();
    wire["subject"].as_array_mut().ok_or("subject")?.reverse();
    for field in ["evidence", "facet_outcomes", "target_outcomes"] {
        wire["predicate"][field]
            .as_array_mut()
            .ok_or("predicate set")?
            .reverse();
    }
    let second = InTotoStatementV2Dto::from_json(&serde_json::to_vec(&wire)?)?;
    let built = InTotoStatementV2Dto::new(
        first.subject.as_slice().iter().rev().cloned().collect(),
        first.predicate.clone(),
    )?;
    assert_eq!(built, first);
    assert_eq!(serde_json::to_vec(&first)?, serde_json::to_vec(&second)?);
    assert_eq!(first.subject.len(), 2);
    assert!(
        first
            .predicate
            .target_outcomes
            .iter()
            .any(|outcome| { outcome.conformance == AttestationTargetConformanceV2::Conditional })
    );
    for status in [DecisionFacetStateV2::Failed, DecisionFacetStateV2::Unknown] {
        assert!(
            first
                .predicate
                .facet_outcomes
                .iter()
                .any(|outcome| outcome.status == status)
        );
    }
    let output = serde_json::to_value(&first)?;
    assert_eq!(
        output["predicate"]["target_outcomes"][0]["conformance"],
        "conditionally_conformant"
    );
    assert!(output["predicate"].get("release_context").is_none());
    let android = first
        .predicate
        .target_outcomes
        .iter()
        .find(|item| item.target == "android")
        .ok_or("android outcome")?;
    assert_eq!(android.unresolved.len(), 2);
    let serialized = serde_json::to_value(&android.unresolved)?;
    assert!(
        serialized
            .as_array()
            .ok_or("unresolved array")?
            .iter()
            .any(|row| {
                row["reason"] == "missing_scope_authority" && row.get("subject").is_none()
            })
    );
    Ok(())
}

#[test]
fn schemas_and_reader_reject_invalid_shapes_and_literal_versions() -> Result<(), Box<dyn Error>> {
    let predicate_schema = validate_schema("attestation")?;
    let commands = validate_schema("command-result")?;
    let mut wire = v2_statement();
    wire["predicate"]["release_context"] = json!(digest('9'));
    assert!(predicate_schema.is_valid(&wire["predicate"]));
    let envelope = report(wire.clone())?;
    assert!(commands.is_valid(&envelope));
    for (field, invalid) in [
        ("release_context", Value::Null),
        ("input_manifest", json!(digest('A'))),
        ("supporting", json!([digest('e'), digest('e')])),
        (
            "facet_outcomes",
            json!([{"obligation":digest('3'),"status":"passed"}]),
        ),
        (
            "facet_outcomes",
            json!([{"obligation":digest('A'),"status":"failed"}]),
        ),
        (
            "target_outcomes",
            json!([{"target":"Web","conformance":"conformant","unresolved":[]}]),
        ),
        (
            "target_outcomes",
            json!([{"target":"web","conformance":"unknown","unresolved":[]}]),
        ),
        ("authorization", json!(true)),
    ] {
        let mut changed = wire.clone();
        changed["predicate"][field] = invalid;
        assert!(!predicate_schema.is_valid(&changed["predicate"]), "{field}");
        assert!(
            InTotoStatementV2Dto::from_json(&serde_json::to_vec(&changed)?).is_err(),
            "{field}"
        );
    }
    let mut missing_facets = wire.clone();
    missing_facets["predicate"]
        .as_object_mut()
        .ok_or("predicate object")?
        .remove("facet_outcomes");
    assert!(!predicate_schema.is_valid(&missing_facets["predicate"]));
    assert!(InTotoStatementV2Dto::from_json(&serde_json::to_vec(&missing_facets)?).is_err());
    let mut missing_unresolved = wire.clone();
    missing_unresolved["predicate"]["target_outcomes"][1]
        .as_object_mut()
        .ok_or("target outcome")?
        .remove("unresolved");
    assert!(!predicate_schema.is_valid(&missing_unresolved["predicate"]));
    assert!(InTotoStatementV2Dto::from_json(&serde_json::to_vec(&missing_unresolved)?).is_err());
    for (field, invalid) in [
        ("unit", json!("account")),
        ("requirement", json!("email_default")),
        ("reason", json!("unavailable")),
        ("subject", Value::Null),
        (
            "subject",
            json!({"kind":"target", "target":"android", "configuration_digest":digest('A')}),
        ),
    ] {
        let mut changed = wire.clone();
        changed["predicate"]["target_outcomes"][1]["unresolved"][0][field] = invalid;
        assert!(!predicate_schema.is_valid(&changed["predicate"]), "{field}");
        assert!(
            InTotoStatementV2Dto::from_json(&serde_json::to_vec(&changed)?).is_err(),
            "{field}"
        );
    }
    for (field, invalid) in [
        ("subject", json!([])),
        ("subject", json!([subject("target.web", 'A')])),
        ("_type", json!("https://in-toto.io/Statement/v2")),
        ("predicateType", json!(ATTESTATION_SCHEMA.to_string())),
    ] {
        let mut changed = envelope.clone();
        changed["result"]["statement"][field] = invalid;
        assert!(!commands.is_valid(&changed), "{field}");
        assert!(
            InTotoStatementV2Dto::from_json(&serde_json::to_vec(&changed["result"]["statement"])?)
                .is_err(),
            "{field}"
        );
    }
    let legacy = v1_statement();
    let legacy_report = report(legacy.clone())?;
    assert!(commands.is_valid(&legacy_report));
    assert_eq!(legacy_report["result"]["statement"], legacy);
    assert!(InTotoStatementDto::from_json(&serde_json::to_vec(&legacy)?).is_ok());
    assert!(InTotoStatementDto::from_json(&serde_json::to_vec(&wire)?).is_err());
    assert!(InTotoStatementV2Dto::from_json(&serde_json::to_vec(&legacy)?).is_err());
    Ok(())
}

#[test]
fn strict_reader_refuses_key_collisions_and_duplicate_json_members() -> Result<(), Box<dyn Error>> {
    let valid = v2_statement();
    for (field, replacement, expected) in [
        (
            "subject",
            json!([subject("target.web", '1'), subject("target.web", '2')]),
            AttestationV2DtoError::DuplicateSubject,
        ),
        (
            "unavailable_subjects",
            json!(["target.web"]),
            AttestationV2DtoError::DuplicateSubject,
        ),
        (
            "facet_outcomes",
            json!([{"obligation":digest('3'),"status":"failed"},{"obligation":digest('3'),"status":"unknown"}]),
            AttestationV2DtoError::DuplicateObligation,
        ),
        (
            "target_outcomes",
            json!([{"target":"web","conformance":"nonconformant","unresolved":[]},{"target":"web","conformance":"conformant","unresolved":[]}]),
            AttestationV2DtoError::DuplicateTarget,
        ),
    ] {
        let mut changed = valid.clone();
        if field == "subject" {
            changed[field] = replacement;
        } else {
            changed["predicate"][field] = replacement;
        }
        assert_eq!(
            InTotoStatementV2Dto::from_json(&serde_json::to_vec(&changed)?),
            Err(expected)
        );
    }
    let text = serde_json::to_string(&valid)?;
    let duplicate = text.replacen(r#""decision":"#, r#""decision":"invalid","decision":"#, 1);
    assert_ne!(text, duplicate);
    assert_eq!(
        InTotoStatementV2Dto::from_json(duplicate.as_bytes()),
        Err(AttestationV2DtoError::Json(
            StrictJsonError::DuplicateMember
        ))
    );
    Ok(())
}
