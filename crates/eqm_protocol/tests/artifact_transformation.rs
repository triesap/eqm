//! Canonical transformation payload and generated schema parity.

use eqm_domain::{OccurrenceId, SchemaKind, SchemaUri, SchemaVersion, SelectorText, Sha256Digest};
use eqm_protocol::{
    ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE, ARTIFACT_TRANSFORMATION_SCHEMA_V2,
    ArtifactTransformationInput, ArtifactTransformationV2Error, CheckedArtifactTransformationV2,
    MAX_JSON_BYTES, StrictJsonError, canonical_member_bytes, protocol_schemas,
};
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;

fn input() -> Result<ArtifactTransformationInput, Box<dyn Error>> {
    Ok(ArtifactTransformationInput {
        authorization: Sha256Digest::hash_content(b"synthetic authorization claim"),
        occurrence: OccurrenceId::new("web")?,
        input_artifact: Sha256Digest::hash_content(b"evaluated artifact"),
        output_artifact: Sha256Digest::hash_content(b"transformed artifact"),
        transformer: SelectorText::new("fixture.transformer")?,
        recipe_digest: Sha256Digest::hash_content(b"exact recipe configuration"),
        transformed_at: "2026-12-22T12:00:00.000000001Z".parse()?,
    })
}

#[test]
fn exact_payload_binds_the_recipe_and_rejects_alternate_encodings() -> Result<(), Box<dyn Error>> {
    let input = input()?;
    let proof = CheckedArtifactTransformationV2::from_transformation(input.clone())?;
    assert_eq!(
        ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE,
        "application/vnd.eqm.artifact-transformation.v2+json"
    );
    let read = CheckedArtifactTransformationV2::from_bytes(proof.payload_bytes())?;
    assert_eq!(read.payload_bytes(), proof.payload_bytes());
    assert_eq!(read.transformation(), &input);
    let changed =
        CheckedArtifactTransformationV2::from_transformation(ArtifactTransformationInput {
            recipe_digest: Sha256Digest::hash_content(b"different recipe configuration"),
            ..input
        })?;
    assert_eq!(
        changed.transformation().transformer,
        proof.transformation().transformer
    );
    assert_ne!(changed.payload_bytes(), proof.payload_bytes());
    assert_ne!(
        CheckedArtifactTransformationV2::from_bytes(changed.payload_bytes())?
            .transformation()
            .recipe_digest,
        proof.transformation().recipe_digest
    );

    let value: Value = serde_json::from_slice(proof.payload_bytes())?;
    assert_eq!(proof.payload_bytes(), canonical_member_bytes(&value)?);
    assert_eq!(
        CheckedArtifactTransformationV2::from_bytes(&serde_json::to_vec_pretty(&value)?),
        Err(ArtifactTransformationV2Error::NonCanonical)
    );
    let text = std::str::from_utf8(proof.payload_bytes())?;
    let escaped = text.replacen(r#""occurrence":"web""#, r#""occurrence":"\u0077eb""#, 1);
    assert_ne!(escaped, text);
    assert_eq!(
        CheckedArtifactTransformationV2::from_bytes(escaped.as_bytes()),
        Err(ArtifactTransformationV2Error::NonCanonical)
    );
    let duplicate = text.replacen(r#""occurrence":"#, r#""occurrence":"web","occurrence":"#, 1);
    assert_ne!(duplicate, text);
    assert_eq!(
        CheckedArtifactTransformationV2::from_bytes(duplicate.as_bytes()),
        Err(ArtifactTransformationV2Error::Json(
            StrictJsonError::DuplicateMember
        ))
    );
    assert_eq!(
        CheckedArtifactTransformationV2::from_bytes(&vec![b' '; MAX_JSON_BYTES + 1]),
        Err(ArtifactTransformationV2Error::Json(
            StrictJsonError::TooLarge
        ))
    );
    Ok(())
}

#[test]
fn generated_schema_and_reader_close_the_versioned_transformation_shape()
-> Result<(), Box<dyn Error>> {
    let schema = ARTIFACT_TRANSFORMATION_SCHEMA_V2;
    let kind = SchemaKind::ArtifactTransformation;
    assert_eq!(SchemaUri::new(kind), schema);
    assert!(SchemaUri::try_versioned(kind, SchemaVersion::V1).is_err());
    assert!(protocol_schemas(SchemaVersion::V2).contains(&schema));
    assert!(!protocol_schemas(SchemaVersion::V1).contains(&schema));
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/v2/protocol/artifact-transformation.schema.json");
    let document: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    assert_eq!(document["$id"], schema.to_string());
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&document)?;
    let proof = CheckedArtifactTransformationV2::from_transformation(input()?)?;
    let valid: Value = serde_json::from_slice(proof.payload_bytes())?;
    assert!(validator.is_valid(&valid));
    for (field, invalid) in [
        ("schema", json!(schema.to_string().replace("/v2/", "/v1/"))),
        ("authorization", json!(format!("sha256:{}", "A".repeat(64)))),
        ("occurrence", json!("")),
        ("input_artifact", Value::Null),
        ("output_artifact", json!("sha256:1234")),
        ("transformer", json!("")),
        ("recipe_digest", json!("fixture.recipe")),
        ("transformed_at", json!("2026-12-22T12:00:00.1Z")),
        (
            "destination",
            json!("unexpected-duplicate-of-authorization-context"),
        ),
    ] {
        let mut changed = valid.clone();
        changed[field] = invalid;
        assert!(!validator.is_valid(&changed), "{field}");
        assert!(
            CheckedArtifactTransformationV2::from_bytes(&canonical_member_bytes(&changed)?)
                .is_err(),
            "{field}"
        );
    }
    let mut missing_recipe = valid;
    missing_recipe
        .as_object_mut()
        .ok_or("transformation object")?
        .remove("recipe_digest");
    assert!(!validator.is_valid(&missing_recipe));
    assert!(
        CheckedArtifactTransformationV2::from_bytes(&canonical_member_bytes(&missing_recipe)?)
            .is_err()
    );
    Ok(())
}
