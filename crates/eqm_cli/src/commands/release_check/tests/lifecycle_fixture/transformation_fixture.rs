//! Synthetic, signed release transformation controls.

use super::deployment_consumption_fixture::observed_promotion;
use super::seal_field;
use eqm_application::release::{
    IssuedReleaseAuthorization, ObservedReleasePromotion, ReleaseAuthorizationConsumptionError,
    ReleasePromotionFacts, ReleaseTransformationError, ReleaseTransformationPolicy,
    consume_transformed_release_authorization, validate_release_promotion,
    validate_transformed_release_promotion,
};
use eqm_domain::{
    RawObjectDigest, ReleasePromotionArtifact, ReleaseRecord, SelectorText, Sha256Digest,
    UtcInstantV2,
};
use eqm_protocol::{
    ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE, ArtifactTransformationInput,
    CheckedArtifactTransformationV2, ReleaseRecordDto,
};
use serde_json::json;
use sigstore_verify::crypto::{KeyPair, VerificationKey};
use sigstore_verify::types::{DsseEnvelope, DsseSignature, KeyId, PayloadBytes, pae};
use std::cell::Cell;
use std::error::Error;
use std::fs;
use std::path::Path;

const APPROVED_RECIPE: &[u8] = b"\nfixture-packaging-v1\n";
const APPROVED_TRANSFORMER: &str = "fixture.packager-1";

fn stage_artifacts(
    directory: &Path,
) -> Result<(Sha256Digest, Sha256Digest, Sha256Digest), Box<dyn Error>> {
    let input = directory.join("candidate.bin");
    let output = directory.join("packaged.bin");
    let recipe = directory.join("recipe.txt");
    fs::write(&input, b"fixture-artifact")?;
    fs::write(&recipe, APPROVED_RECIPE)?;
    let input = fs::read(&input)?;
    let recipe = fs::read(&recipe)?;
    fs::write(&output, [input.as_slice(), recipe.as_slice()].concat())?;
    let output = fs::read(&output)?;
    let from = Sha256Digest::hash_content(&input);
    let to = Sha256Digest::hash_content(&output);
    assert_ne!(from, to);
    Ok((from, to, Sha256Digest::hash_content(&recipe)))
}

fn packaged_observation(
    original: &ReleaseRecord,
    artifact: Sha256Digest,
) -> Result<ObservedReleasePromotion, Box<dyn Error>> {
    let mut value = serde_json::to_value(ReleaseRecordDto::from(original))?;
    value["artifact_digest"] = json!(artifact.to_string());
    value
        .as_object_mut()
        .ok_or("fixture deployment record")?
        .remove("record_digest");
    seal_field(&mut value, "record_digest")?;
    let bytes = serde_json::to_vec(&value)?;
    let (_, packaged) = ReleaseRecordDto::decode(&bytes)?;
    assert_eq!(packaged.source_commit(), original.source_commit());
    assert_eq!(packaged.artifact_digest(), artifact);
    assert_ne!(packaged.record_digest(), original.record_digest());
    observed_promotion(&packaged, RawObjectDigest::hash_content(&bytes))
}

fn signed_witness(
    claim: ArtifactTransformationInput,
    key: &KeyPair,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let checked = CheckedArtifactTransformationV2::from_transformation(claim)?;
    sign_payload(checked.payload_bytes(), key)
}

fn sign_payload(payload: &[u8], key: &KeyPair) -> Result<Vec<u8>, Box<dyn Error>> {
    let payload_type = ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE;
    let signature = key.sign(&pae(payload_type, payload))?;
    let envelope = DsseEnvelope::new(
        payload_type,
        PayloadBytes::from_bytes(payload),
        DsseSignature::new(signature, KeyId::new(APPROVED_TRANSFORMER)),
    );
    VerificationKey::from_spki(&key.public_key_der()?)?
        .verify(envelope.pae(), &envelope.signature.sig)?;
    Ok(serde_json::to_vec(&envelope)?)
}

pub(super) fn assert_transformed_promotion(
    issued: &IssuedReleaseAuthorization,
    original: &ReleaseRecord,
) -> Result<(), Box<dyn Error>> {
    let staging = tempfile::tempdir()?;
    let (input, output, used_recipe) = stage_artifacts(staging.path())?;
    assert_eq!(used_recipe, Sha256Digest::hash_content(APPROVED_RECIPE));
    let terms = issued.record().record().terms();
    let [approved] = terms.artifacts.as_slice() else {
        return Err("fixture requires one independently approved occurrence".into());
    };
    assert_eq!(approved.occurrence.as_str(), "web");
    assert_eq!(approved.artifact, input);
    assert_eq!(original.artifact_digest(), input);

    let proposed = packaged_observation(original, output)?;
    assert!(matches!(
        validate_release_promotion(issued, &proposed.facts, proposed.promoted_at),
        Err(ReleaseAuthorizationConsumptionError::Artifacts),
    ));

    let transformer = SelectorText::new(APPROVED_TRANSFORMER)?;
    let transformed_at: UtcInstantV2 = "2026-08-08T00:00:02.500Z".parse()?;
    let readiness_at: UtcInstantV2 = "2026-08-08T00:00:02Z".parse()?;
    assert!(readiness_at < transformed_at && transformed_at < issued.record().record().issued_at());
    let claim = ArtifactTransformationInput {
        authorization: issued.record().digest().as_digest(),
        occurrence: approved.occurrence.clone(),
        input_artifact: input,
        output_artifact: output,
        transformer: transformer.clone(),
        recipe_digest: used_recipe,
        transformed_at,
    };
    let key = KeyPair::generate_ecdsa_p256()?;
    let policy = ReleaseTransformationPolicy::from_operator(
        transformer,
        Sha256Digest::hash_content(APPROVED_RECIPE),
        VerificationKey::from_spki(&key.public_key_der()?)?,
    )?;
    let validate = |witnesses: &[&[u8]]| {
        validate_transformed_release_promotion(
            issued,
            &proposed.facts,
            proposed.promoted_at,
            &policy,
            witnesses,
        )
    };
    let completions = Cell::new(0);
    let complete = || {
        completions.set(completions.get() + 1);
        let bytes = fs::read(staging.path().join("packaged.bin"))?;
        packaged_observation(original, Sha256Digest::hash_content(&bytes))
    };
    let denied = validate(&[]).map(|_| complete());
    assert!(matches!(denied, Err(ReleaseTransformationError::ProofSet)));
    assert_eq!(completions.get(), 0);

    let witness = signed_witness(claim.clone(), &key)?;
    assert!(matches!(
        validate(&[&witness, &witness]),
        Err(ReleaseTransformationError::ProofSet)
    ));
    let unchanged = ReleasePromotionFacts {
        promotion: proposed.facts.promotion.clone(),
        artifacts: vec![ReleasePromotionArtifact {
            occurrence: approved.occurrence.clone(),
            artifact: original.artifact_digest(),
        }],
        destination: proposed.facts.destination.clone(),
        channel: proposed.facts.channel,
    };
    assert!(validate_release_promotion(issued, &unchanged, proposed.promoted_at).is_ok());
    assert!(matches!(
        validate_transformed_release_promotion(
            issued,
            &unchanged,
            proposed.promoted_at,
            &policy,
            &[&witness]
        ),
        Err(ReleaseTransformationError::ProofSet)
    ));
    let permit = validate(&[&witness])?;
    let actual = complete()?;
    let consumed = consume_transformed_release_authorization(&permit, &actual)?;
    assert_eq!(consumed.readiness_decision(), terms.decision);
    let receipt = consumed.receipt().receipt();
    assert_eq!(receipt.authorization, issued.record().digest().as_digest());
    assert_eq!(receipt.artifacts, actual.facts.artifacts);
    assert_eq!(receipt.artifacts[0].artifact, output);
    assert_eq!(
        receipt.release_record_original,
        actual.release_record_original.as_digest()
    );
    let [proof] = consumed.proof_references() else {
        return Err("expected one checked transformation proof".into());
    };
    assert_eq!(proof.occurrence, approved.occurrence);
    assert_eq!(proof.input, input);
    assert_eq!(proof.output, output);
    assert_eq!(
        proof.recipe_digest,
        Sha256Digest::hash_content(APPROVED_RECIPE)
    );
    assert_eq!(proof.envelope, RawObjectDigest::hash_content(&witness));

    let canonical = CheckedArtifactTransformationV2::from_transformation(claim.clone())?;
    let mut noncanonical = canonical.payload_bytes().to_vec();
    noncanonical.push(b'\n');
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&noncanonical)?,
        serde_json::from_slice::<serde_json::Value>(canonical.payload_bytes())?,
    );
    let signed_noncanonical = sign_payload(&noncanonical, &key)?;
    assert!(matches!(
        validate(&[&signed_noncanonical]),
        Err(ReleaseTransformationError::Assertion),
    ));

    let different_output = Sha256Digest::hash_content(b"another packaging result");
    for (label, altered, expected) in [
        (
            "different evaluated input",
            ArtifactTransformationInput {
                input_artifact: Sha256Digest::hash_content(b"another evaluated input"),
                ..claim.clone()
            },
            ReleaseTransformationError::Assertion,
        ),
        (
            "different output",
            ArtifactTransformationInput {
                output_artifact: different_output,
                ..claim.clone()
            },
            ReleaseTransformationError::Assertion,
        ),
        (
            "unapproved transformer",
            ArtifactTransformationInput {
                transformer: SelectorText::new("fixture.foreign-packager")?,
                ..claim.clone()
            },
            ReleaseTransformationError::Assertion,
        ),
        (
            "same transformer with a different recipe",
            ArtifactTransformationInput {
                recipe_digest: Sha256Digest::hash_content(b"other recipe bytes"),
                ..claim.clone()
            },
            ReleaseTransformationError::Assertion,
        ),
        (
            "wrong authorization",
            ArtifactTransformationInput {
                authorization: issued.record().request_digest().as_digest(),
                ..claim.clone()
            },
            ReleaseTransformationError::Assertion,
        ),
        (
            "unpromoted occurrence",
            ArtifactTransformationInput {
                occurrence: "fixture_peer".parse()?,
                ..claim.clone()
            },
            ReleaseTransformationError::ProofSet,
        ),
        (
            "future transformation",
            ArtifactTransformationInput {
                transformed_at: "2026-08-08T00:00:04.000000001Z".parse()?,
                ..claim.clone()
            },
            ReleaseTransformationError::Time,
        ),
        (
            "pre-readiness transformation",
            ArtifactTransformationInput {
                transformed_at: "2026-08-08T00:00:01.999999999Z".parse()?,
                ..claim.clone()
            },
            ReleaseTransformationError::Time,
        ),
    ] {
        let signed = signed_witness(altered, &key)?;
        let Err(error) = validate(&[&signed]) else {
            return Err(format!("unexpected transformed promotion preflight for {label}").into());
        };
        assert_eq!(error, expected, "{label}");
    }
    let unapproved_key = KeyPair::generate_ecdsa_p256()?;
    let signed = signed_witness(claim, &unapproved_key)?;
    assert!(matches!(
        validate(&[&signed]),
        Err(ReleaseTransformationError::Signature)
    ));

    let changed = packaged_observation(original, different_output)?;
    assert!(matches!(
        consume_transformed_release_authorization(&permit, &changed),
        Err(ReleaseTransformationError::Promotion(
            ReleaseAuthorizationConsumptionError::Artifacts
        )),
    ));
    assert_eq!(completions.get(), 1);
    Ok(())
}
