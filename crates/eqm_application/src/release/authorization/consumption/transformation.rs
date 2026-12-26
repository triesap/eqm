//! Operator-pinned verification of exact transformed promotion artifacts.

use super::{
    ConsumedReleaseAuthorization, IssuedReleaseAuthorization, ObservedReleasePromotion,
    ReleaseAuthorizationConsumptionError, ReleasePromotionFacts, completed_promotion,
    ordered_promotion_artifacts, validate_observation_time, validate_promotion_time,
};
use eqm_domain::{
    OccurrenceId, RawObjectDigest, ReleasePromotionArtifact, SelectorText, Sha256Digest,
    UtcInstantV2,
};
use eqm_protocol::{
    ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE, CheckedArtifactTransformationV2,
    CheckedReleasePromotionReceiptV2, MAX_JSON_BYTES, parse_strict_limited,
};
use serde_json::Value;
use sigstore_verify::crypto::{SigningScheme, VerificationKey, validate_raw_public_key};
use sigstore_verify::types::DsseEnvelope;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

const MAX_KEY_BYTES: usize = 8 * 1024;
const MAX_ENVELOPE_BYTES: usize = 32 * 1024;

/// Independently supplied authority for one exact transformation recipe.
/// The deployment host supplies this capability from protected configuration.
pub struct ReleaseTransformationPolicy {
    identity: ReleaseTransformationPolicyIdentity,
    verification_key: VerificationKey,
}

/// Exact transformer, recipe and verification key used to admit a transformation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseTransformationPolicyIdentity {
    transformer: SelectorText,
    recipe_digest: Sha256Digest,
    verification_scheme: SigningScheme,
    verification_key: Sha256Digest,
}

impl ReleaseTransformationPolicy {
    /// Configures the exact transformer identity, recipe, and verification key.
    pub fn from_operator(
        transformer: SelectorText,
        recipe_digest: Sha256Digest,
        verification_key: VerificationKey,
    ) -> Result<Self, ReleaseTransformationError> {
        let key = verification_key.as_bytes();
        if key.is_empty()
            || key.len() > MAX_KEY_BYTES
            || validate_raw_public_key(verification_key.scheme(), key).is_err()
        {
            return Err(ReleaseTransformationError::InvalidKey);
        }
        Ok(Self {
            identity: ReleaseTransformationPolicyIdentity {
                transformer,
                recipe_digest,
                verification_scheme: verification_key.scheme(),
                verification_key: Sha256Digest::hash_content(key),
            },
            verification_key,
        })
    }

    /// Returns the policy identity to bind in protected activation.
    #[must_use]
    pub const fn identity(&self) -> &ReleaseTransformationPolicyIdentity {
        &self.identity
    }
}

/// Audit references for one verified transformed occurrence. The raw identity
/// names the original signed envelope, which the deployment caller can retain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseTransformationProofReference {
    /// Exact occurrence whose artifact changed.
    pub occurrence: OccurrenceId,
    /// Evaluated artifact named by the issued authorization.
    pub input: Sha256Digest,
    /// Artifact approved for promotion after transformation.
    pub output: Sha256Digest,
    /// Raw identity of the verified DSSE envelope.
    pub envelope: RawObjectDigest,
    /// Independently configured recipe or policy digest used for this assertion.
    pub recipe_digest: Sha256Digest,
}

/// Opaque validation of exact transformation outputs against issued authorization.
///
/// ```compile_fail
/// use eqm_application::release::ValidatedTransformedReleasePromotion;
/// fn bypass(bytes: &str) -> serde_json::Result<ValidatedTransformedReleasePromotion<'_>> {
///     serde_json::from_str(bytes)
/// }
/// ```
#[derive(Debug)]
pub struct ValidatedTransformedReleasePromotion<'a> {
    pub(super) issued: &'a IssuedReleaseAuthorization,
    pub(super) validated_at: UtcInstantV2,
    pub(super) outputs: Vec<ReleasePromotionArtifact>,
    pub(super) policy: ReleaseTransformationPolicyIdentity,
    proofs: Vec<ReleaseTransformationProofReference>,
}

/// A checked completed promotion with its verified transformation proof references.
#[derive(Debug)]
pub struct ConsumedTransformedReleaseAuthorization {
    completed: ConsumedReleaseAuthorization,
    proofs: Vec<ReleaseTransformationProofReference>,
}

impl ConsumedTransformedReleaseAuthorization {
    /// Returns the existing promotion receipt describing the actual output artifacts.
    #[must_use]
    pub const fn receipt(&self) -> &CheckedReleasePromotionReceiptV2 {
        self.completed.receipt()
    }

    /// Returns the readiness decision for the evaluated input artifacts.
    #[must_use]
    pub const fn readiness_decision(&self) -> Sha256Digest {
        self.completed.readiness_decision()
    }

    /// Returns the exact verified proof references in occurrence order.
    #[must_use]
    pub fn proof_references(&self) -> &[ReleaseTransformationProofReference] {
        &self.proofs
    }
}

/// The deployment or its transformation evidence failed a protected check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseTransformationError {
    /// The proposed or observed promotion differs from its authorized context.
    Promotion(ReleaseAuthorizationConsumptionError),
    /// The independently configured public key is invalid or outside its bound.
    InvalidKey,
    /// There must be exactly one assertion for each changed artifact.
    ProofSet,
    /// An envelope or the full batch exceeds its byte bound.
    Limit,
    /// The exact DSSE payload type or one-signature envelope is invalid.
    Envelope,
    /// The envelope failed verification against the independently configured key.
    Signature,
    /// The signed assertion is invalid or differs from the required relation.
    Assertion,
    /// The signed transformation time is outside the readiness and validation interval.
    Time,
}

impl From<ReleaseAuthorizationConsumptionError> for ReleaseTransformationError {
    fn from(value: ReleaseAuthorizationConsumptionError) -> Self {
        Self::Promotion(value)
    }
}

impl Display for ReleaseTransformationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Promotion(error) => Display::fmt(error, formatter),
            Self::InvalidKey => formatter.write_str("transformation verification key is invalid"),
            Self::ProofSet => formatter
                .write_str("transformation assertions do not cover exactly the changed artifacts"),
            Self::Limit => formatter.write_str("transformation evidence exceeds its byte bound"),
            Self::Envelope => formatter.write_str("transformation DSSE envelope is invalid"),
            Self::Signature => formatter.write_str("transformation signature failed verification"),
            Self::Assertion => formatter
                .write_str("signed transformation does not match the authorized artifact relation"),
            Self::Time => formatter
                .write_str("transformation time is outside the readiness and validation interval"),
        }
    }
}

impl Error for ReleaseTransformationError {}

/// Checks the proposed outputs and independently supplied transformation policy
/// before promotion. Each changed occurrence needs one verified signed assertion.
pub fn validate_transformed_release_promotion<'a>(
    issued: &'a IssuedReleaseAuthorization,
    facts: &ReleasePromotionFacts,
    now: UtcInstantV2,
    policy: &ReleaseTransformationPolicy,
    envelopes: &[&[u8]],
) -> Result<ValidatedTransformedReleasePromotion<'a>, ReleaseTransformationError> {
    use ReleaseTransformationError::{Assertion, Limit, ProofSet, Time};

    let authorization = issued.record();
    let record = authorization.record();
    validate_promotion_time(record, now)?;
    let outputs = ordered_promotion_artifacts(record.terms(), facts)?;
    let mut changes: BTreeMap<_, _> = record
        .terms()
        .artifacts
        .iter()
        .zip(&outputs)
        .filter(|(input, output)| input.artifact != output.artifact)
        .map(|(input, output)| (&input.occurrence, (input.artifact, output.artifact)))
        .collect();
    if changes.is_empty() || envelopes.len() != changes.len() {
        return Err(ProofSet);
    }
    let mut proofs = Vec::new();
    let mut remaining = MAX_JSON_BYTES;
    for &envelope in envelopes {
        remaining = remaining.checked_sub(envelope.len()).ok_or(Limit)?;
        let checked = verify_envelope(policy, envelope)?;
        let assertion = checked.transformation();
        let (input, output) = changes.remove(&assertion.occurrence).ok_or(ProofSet)?;
        if assertion.authorization != authorization.digest().as_digest()
            || assertion.transformer != policy.identity.transformer
            || assertion.recipe_digest != policy.identity.recipe_digest
            || assertion.input_artifact != input
            || assertion.output_artifact != output
        {
            return Err(Assertion);
        }
        if assertion.transformed_at < issued.readiness_at || assertion.transformed_at > now {
            return Err(Time);
        }
        proofs.push(ReleaseTransformationProofReference {
            occurrence: assertion.occurrence.clone(),
            input,
            output,
            envelope: RawObjectDigest::hash_content(envelope),
            recipe_digest: policy.identity.recipe_digest,
        });
    }
    proofs.sort_unstable_by(|left, right| left.occurrence.cmp(&right.occurrence));
    Ok(ValidatedTransformedReleasePromotion {
        issued,
        validated_at: now,
        outputs,
        policy: policy.identity.clone(),
        proofs,
    })
}

/// Checks a completed operation against the exact verified output set and
/// returns its promotion receipt and transformation proof references.
pub fn consume_transformed_release_authorization(
    validated: &ValidatedTransformedReleasePromotion<'_>,
    observed: &ObservedReleasePromotion,
) -> Result<ConsumedTransformedReleaseAuthorization, ReleaseTransformationError> {
    let authorization = validated.issued.record();
    let record = authorization.record();
    validate_observation_time(record, validated.validated_at, observed.promoted_at)?;
    let artifacts = ordered_promotion_artifacts(record.terms(), &observed.facts)?;
    if artifacts != validated.outputs {
        return Err(ReleaseAuthorizationConsumptionError::Artifacts.into());
    }
    let completed = completed_promotion(authorization, observed, artifacts)?;
    Ok(ConsumedTransformedReleaseAuthorization {
        completed,
        proofs: validated.proofs.clone(),
    })
}

fn verify_envelope(
    policy: &ReleaseTransformationPolicy,
    original: &[u8],
) -> Result<CheckedArtifactTransformationV2, ReleaseTransformationError> {
    use ReleaseTransformationError::{Assertion, Envelope, Limit, Signature};

    if original.len() > MAX_ENVELOPE_BYTES {
        return Err(Limit);
    }
    let wire = parse_strict_limited(original, MAX_ENVELOPE_BYTES).map_err(|_| Envelope)?;
    if !wire
        .as_object()
        .is_some_and(|object| object.len() == 3 && object.contains_key("payload"))
        || wire["payloadType"].as_str() != Some(ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE)
        || !wire["signatures"].as_array().is_some_and(|signatures| {
            matches!(signatures.as_slice(), [signature] if signature.as_object().is_some_and(
                |object| object.len() == 2 && object.contains_key("sig")
                    && object.get("keyid").and_then(Value::as_str).is_some()
            ))
        })
    {
        return Err(Envelope);
    }
    let envelope: DsseEnvelope = serde_json::from_value(wire).map_err(|_| Envelope)?;
    if envelope.signature.sig.is_empty()
        || policy
            .verification_key
            .verify(envelope.pae(), &envelope.signature.sig)
            .is_err()
    {
        return Err(Signature);
    }
    CheckedArtifactTransformationV2::from_bytes(envelope.payload.as_bytes()).map_err(|_| Assertion)
}
