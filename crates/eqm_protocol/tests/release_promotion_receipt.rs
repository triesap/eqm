//! Exact versioning, structural claims, and original promotion receipt bytes.

use eqm_domain::{
    DigestDomain, OccurrenceId, RawObjectDigest, ReleaseChannel, ReleasePromotionArtifact,
    ReleasePromotionReceiptDigest, SchemaKind, SchemaUri, SchemaVersion, SelectorText,
    Sha256Digest,
};
use eqm_protocol::{
    CheckedReleasePromotionReceiptV2, MAX_JSON_BYTES, RELEASE_PROMOTION_RECEIPT_SCHEMA_V2,
    ReleasePromotionReceiptInput, ReleasePromotionReceiptV2Error, StrictJsonError,
    protocol_schemas,
};
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;

fn receipt_input() -> Result<ReleasePromotionReceiptInput, Box<dyn Error>> {
    let artifact = Sha256Digest::hash_content(b"synthetic shared artifact");
    Ok(ReleasePromotionReceiptInput {
        authorization: Sha256Digest::hash_content(b"synthetic authorization reference"),
        release_record_original: RawObjectDigest::hash_content(b"synthetic deployment original")
            .as_digest(),
        promotion: SelectorText::new("fixture.promotion")?,
        artifacts: vec![
            ReleasePromotionArtifact {
                occurrence: OccurrenceId::new("web")?,
                artifact,
            },
            ReleasePromotionArtifact {
                occurrence: OccurrenceId::new("ios")?,
                artifact,
            },
        ],
        destination: SelectorText::new("fixture.destination")?,
        channel: ReleaseChannel::Internal,
        promoted_at: "2026-12-22T12:00:00.125Z".parse()?,
    })
}

#[test]
fn canonical_promotion_retains_exact_original_and_distinct_occurrences()
-> Result<(), Box<dyn Error>> {
    let mut input = receipt_input()?;
    let projected = CheckedReleasePromotionReceiptV2::from_promotion(input.clone())?;
    input.artifacts.reverse();
    assert_eq!(projected.receipt(), &input);
    assert_eq!(
        projected,
        CheckedReleasePromotionReceiptV2::from_promotion(input)?
    );
    assert_eq!(projected.raw_bytes(), projected.semantic_bytes());
    assert_eq!(
        DigestDomain::ReleasePromotionReceipt.as_bytes(),
        b"eqm:v2:release-promotion-receipt"
    );
    assert_eq!(
        projected.digest(),
        ReleasePromotionReceiptDigest::hash_content(projected.semantic_bytes())
    );
    assert_ne!(
        projected.digest().as_digest(),
        RawObjectDigest::hash_content(projected.raw_bytes()).as_digest()
    );

    let mut wire: Value = serde_json::from_slice(projected.raw_bytes())?;
    wire["artifacts"]
        .as_array_mut()
        .ok_or("promotion artifacts")?
        .reverse();
    let received = serde_json::to_vec_pretty(&wire)?;
    let checked = CheckedReleasePromotionReceiptV2::from_bytes(&received)?;
    assert_eq!(checked.raw_bytes(), received);
    assert_ne!(checked.raw_bytes(), projected.raw_bytes());
    assert_eq!(checked.semantic_bytes(), projected.semantic_bytes());
    assert_eq!(checked.digest(), projected.digest());
    assert_eq!(checked.receipt(), projected.receipt());
    for field in ["authorization", "release_record_original"] {
        let mut changed = wire.clone();
        changed[field] = json!(Sha256Digest::hash_content(b"another reference").to_string());
        let changed = CheckedReleasePromotionReceiptV2::from_bytes(&serde_json::to_vec(&changed)?)?;
        assert_ne!(changed.digest(), checked.digest());
    }
    Ok(())
}

#[test]
fn receipt_refuses_duplicate_occurrences_and_unbounded_originals() -> Result<(), Box<dyn Error>> {
    use ReleasePromotionReceiptV2Error::*;
    let mut input = receipt_input()?;
    let projected = CheckedReleasePromotionReceiptV2::from_promotion(input.clone())?;
    input.artifacts[1].occurrence = input.artifacts[0].occurrence.clone();
    input.artifacts[1].artifact =
        Sha256Digest::hash_content(b"different bytes on the same occurrence");
    assert_eq!(
        CheckedReleasePromotionReceiptV2::from_promotion(input),
        Err(DuplicateOccurrence)
    );
    let mut wire: Value = serde_json::from_slice(projected.raw_bytes())?;
    wire["artifacts"][1]["occurrence"] = wire["artifacts"][0]["occurrence"].clone();
    assert!(CheckedReleasePromotionReceiptV2::from_bytes(&serde_json::to_vec(&wire)?).is_err());
    wire["artifacts"][1]["artifact"] =
        json!(Sha256Digest::hash_content(b"different bytes").to_string());
    assert_eq!(
        CheckedReleasePromotionReceiptV2::from_bytes(&serde_json::to_vec(&wire)?),
        Err(DuplicateOccurrence)
    );
    let original = std::str::from_utf8(projected.raw_bytes())?;
    let duplicate = original.replacen(r#""channel":"#, r#""channel":"internal","channel":"#, 1);
    assert_ne!(original, duplicate);
    assert_eq!(
        CheckedReleasePromotionReceiptV2::from_bytes(duplicate.as_bytes()),
        Err(Json(StrictJsonError::DuplicateMember))
    );
    assert_eq!(
        CheckedReleasePromotionReceiptV2::from_bytes(&vec![b' '; MAX_JSON_BYTES + 1]),
        Err(Json(StrictJsonError::TooLarge))
    );
    Ok(())
}

#[test]
fn generated_receipt_schema_and_strict_reader_agree_on_version_and_shape()
-> Result<(), Box<dyn Error>> {
    let kind = SchemaKind::ReleasePromotionReceipt;
    let schema = RELEASE_PROMOTION_RECEIPT_SCHEMA_V2;
    assert_eq!(SchemaUri::new(kind), schema);
    assert!(SchemaUri::try_versioned(kind, SchemaVersion::V1).is_err());
    assert!(protocol_schemas(SchemaVersion::V2).contains(&schema));
    assert!(!protocol_schemas(SchemaVersion::V1).contains(&schema));
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/v2/protocol/release-promotion-receipt.schema.json");
    let document: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    assert_eq!(document["$id"], schema.to_string());
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&document)?;
    let receipt = CheckedReleasePromotionReceiptV2::from_promotion(receipt_input()?)?;
    let valid: Value = serde_json::from_slice(receipt.raw_bytes())?;
    assert!(validator.is_valid(&valid));
    for (pointer, value) in [
        ("/schema", json!(schema.to_string().replace("/v2/", "/v1/"))),
        (
            "/authorization",
            json!(format!("sha256:{}", "A".repeat(64))),
        ),
        ("/release_record_original", Value::Null),
        ("/promotion", json!("")),
        ("/artifacts", json!([])),
        ("/artifacts/0/occurrence", json!("")),
        ("/destination", Value::Null),
        ("/channel", json!("unsupported")),
        ("/promoted_at", json!("2026-12-22T12:00:00+01:00")),
    ] {
        let mut changed = valid.clone();
        *changed.pointer_mut(pointer).ok_or("fixture member")? = value;
        assert!(!validator.is_valid(&changed), "{pointer}");
        assert!(
            CheckedReleasePromotionReceiptV2::from_bytes(&serde_json::to_vec(&changed)?).is_err(),
            "{pointer}"
        );
    }
    let mut extra = valid;
    extra["artifacts"][0]["unexpected"] = json!(true);
    assert!(!validator.is_valid(&extra));
    assert!(CheckedReleasePromotionReceiptV2::from_bytes(&serde_json::to_vec(&extra)?).is_err());
    Ok(())
}
