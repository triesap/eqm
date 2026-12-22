//! Canonical payload claims for independently verified artifact transformations.

use crate::schema_graph_v2::{OccurrenceText, Sha256Text, selector_text_schema};
use crate::{
    ARTIFACT_TRANSFORMATION_SCHEMA_V2, CanonicalInstant, StrictJsonError, canonical_member_bytes,
};
use eqm_domain::{OccurrenceId, SelectorText, Sha256Digest, UtcInstantV2};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Display, Formatter};

/// Exact DSSE payload type for canonical v2 artifact transformation claims.
pub const ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE: &str =
    "application/vnd.eqm.artifact-transformation.v2+json";

/// Closed wire payload for a single occurrence's artifact transformation.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactTransformationV2Dto {
    /// Exact v2 schema URI.
    #[schemars(schema_with = "transformation_schema_marker")]
    pub schema: String,
    /// Claimed semantic identity of the authorization record.
    #[schemars(with = "Sha256Text")]
    pub authorization: String,
    /// Exact promoted occurrence whose artifact was transformed.
    #[schemars(with = "OccurrenceText")]
    pub occurrence: String,
    /// Claimed exact input artifact digest.
    #[schemars(with = "Sha256Text")]
    pub input_artifact: String,
    /// Claimed exact output artifact digest.
    #[schemars(with = "Sha256Text")]
    pub output_artifact: String,
    /// Claimed transformer identity.
    #[schemars(schema_with = "selector_text_schema")]
    pub transformer: String,
    /// Claimed digest of the exact transformation recipe or configuration.
    #[schemars(with = "Sha256Text")]
    pub recipe_digest: String,
    /// Claimed instant at which the transformation occurred.
    pub transformed_at: CanonicalInstant,
}

/// Typed structural claims for an exact artifact transformation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactTransformationInput {
    /// Claimed authorization identity, checked separately against a protected record.
    pub authorization: Sha256Digest,
    /// Exact promoted occurrence.
    pub occurrence: OccurrenceId,
    /// Claimed exact input artifact digest.
    pub input_artifact: Sha256Digest,
    /// Claimed exact output artifact digest.
    pub output_artifact: Sha256Digest,
    /// Claimed transformer identity.
    pub transformer: SelectorText,
    /// Claimed recipe or configuration digest, checked against an independent pin.
    pub recipe_digest: Sha256Digest,
    /// Claimed transformation instant.
    pub transformed_at: UtcInstantV2,
}

/// Structurally checked transformation claims and their exact canonical payload.
/// Signature verification and authorization belong to the consuming application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedArtifactTransformationV2 {
    transformation: ArtifactTransformationInput,
    payload: Vec<u8>,
}

impl CheckedArtifactTransformationV2 {
    /// Projects typed claims into the canonical bytes for the DSSE payload.
    pub fn from_transformation(
        transformation: ArtifactTransformationInput,
    ) -> Result<Self, ArtifactTransformationV2Error> {
        let dto = ArtifactTransformationV2Dto {
            schema: ARTIFACT_TRANSFORMATION_SCHEMA_V2.to_string(),
            authorization: transformation.authorization.to_string(),
            occurrence: transformation.occurrence.to_string(),
            input_artifact: transformation.input_artifact.to_string(),
            output_artifact: transformation.output_artifact.to_string(),
            transformer: transformation.transformer.to_string(),
            recipe_digest: transformation.recipe_digest.to_string(),
            transformed_at: CanonicalInstant::new(transformation.transformed_at),
        };
        let payload =
            canonical_member_bytes(&dto).map_err(|_| ArtifactTransformationV2Error::Encoding)?;
        Ok(Self {
            transformation,
            payload,
        })
    }

    /// Reads bounded strict JSON and requires the exact canonical payload bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ArtifactTransformationV2Error> {
        use ArtifactTransformationV2Error::*;
        let dto: ArtifactTransformationV2Dto = crate::strict_from_slice(bytes).map_err(Json)?;
        if dto.schema != ARTIFACT_TRANSFORMATION_SCHEMA_V2.to_string() {
            return Err(InvalidSchema);
        }
        let checked = Self::from_transformation(ArtifactTransformationInput {
            authorization: dto.authorization.parse().map_err(|_| InvalidDigest)?,
            occurrence: dto.occurrence.parse().map_err(|_| InvalidOccurrence)?,
            input_artifact: dto.input_artifact.parse().map_err(|_| InvalidDigest)?,
            output_artifact: dto.output_artifact.parse().map_err(|_| InvalidDigest)?,
            transformer: SelectorText::new(dto.transformer).map_err(|_| InvalidTransformer)?,
            recipe_digest: dto.recipe_digest.parse().map_err(|_| InvalidDigest)?,
            transformed_at: dto.transformed_at.get(),
        })?;
        if checked.payload != bytes {
            return Err(NonCanonical);
        }
        Ok(checked)
    }

    /// Returns the typed structural claims.
    #[must_use]
    pub const fn transformation(&self) -> &ArtifactTransformationInput {
        &self.transformation
    }

    /// Returns the exact bytes to sign or verify as the DSSE payload.
    #[must_use]
    pub fn payload_bytes(&self) -> &[u8] {
        &self.payload
    }
}

fn transformation_schema_marker(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "string", "const": ARTIFACT_TRANSFORMATION_SCHEMA_V2.to_string()})
}

/// Failure checking a transformation payload's wire claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArtifactTransformationV2Error {
    /// Strict bounded JSON read failed.
    Json(StrictJsonError),
    /// Schema URI was not the allocated v2 transformation URI.
    InvalidSchema,
    /// A digest reference was not exact lowercase SHA-256.
    InvalidDigest,
    /// The transformed occurrence was not a valid occurrence ID.
    InvalidOccurrence,
    /// The transformer identity was not valid selector text.
    InvalidTransformer,
    /// The input differed from the canonical payload encoding.
    NonCanonical,
    /// Canonical payload encoding failed.
    Encoding,
}

impl Display for ArtifactTransformationV2Error {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Json(error) => return Display::fmt(error, formatter),
            Self::InvalidSchema => "unsupported artifact transformation schema",
            Self::InvalidDigest => "invalid artifact transformation digest reference",
            Self::InvalidOccurrence => "invalid transformed occurrence identity",
            Self::InvalidTransformer => "invalid transformer identity",
            Self::NonCanonical => "artifact transformation payload is not canonical",
            Self::Encoding => "artifact transformation payload could not be canonically encoded",
        })
    }
}

impl std::error::Error for ArtifactTransformationV2Error {}
