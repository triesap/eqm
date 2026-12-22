//! Structural wire claims for an exact release promotion.

use crate::release_authorization::promotion_artifacts_schema;
use crate::schema_graph_v2::{ReleaseChannelText, Sha256Text, selector_text_schema};
use crate::{
    CanonicalInstant, CanonicalSet, RELEASE_PROMOTION_RECEIPT_SCHEMA_V2,
    ReleasePromotionArtifactV2Dto, StrictJsonError, canonical_member_bytes,
};
use eqm_domain::{
    OccurrenceId, ReleaseChannel, ReleasePromotionArtifact, ReleasePromotionReceiptDigest,
    SelectorText, Sha256Digest, UtcInstantV2,
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Display, Formatter};

/// Wire claims about the artifacts and context of an actual promotion.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePromotionReceiptV2Dto {
    /// Exact v2 schema URI.
    #[schemars(schema_with = "receipt_schema_marker")]
    pub schema: String,
    /// Claimed semantic identity of the authorization record.
    #[schemars(with = "Sha256Text")]
    pub authorization: String,
    /// Claimed raw-object identity of the independently checked release record original.
    #[schemars(with = "Sha256Text")]
    pub release_record_original: String,
    /// Exact planned promotion identity reported by the deployment consumer.
    #[schemars(schema_with = "selector_text_schema")]
    pub promotion: String,
    /// Nonempty set of actual artifact digests keyed by occurrence.
    #[schemars(schema_with = "promotion_artifacts_schema")]
    pub artifacts: CanonicalSet<ReleasePromotionArtifactV2Dto>,
    /// Actual destination.
    #[schemars(schema_with = "selector_text_schema")]
    pub destination: String,
    /// Actual release channel.
    #[schemars(with = "ReleaseChannelText")]
    pub channel: String,
    /// Actual promotion instant.
    pub promoted_at: CanonicalInstant,
}

/// Typed promotion claims supplied by a caller or decoded from the wire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleasePromotionReceiptInput {
    /// Claimed authorization record identity. Verify against an independent record.
    pub authorization: Sha256Digest,
    /// Claimed raw-object identity of the release record original.
    pub release_record_original: Sha256Digest,
    /// Exact promotion identity.
    pub promotion: SelectorText,
    /// Nonempty list of actual artifact digests, unique by occurrence.
    pub artifacts: Vec<ReleasePromotionArtifact>,
    /// Actual destination.
    pub destination: SelectorText,
    /// Actual release channel.
    pub channel: ReleaseChannel,
    /// Actual promotion instant.
    pub promoted_at: UtcInstantV2,
}

/// Structurally checked promotion claims and their exact wire bytes.
/// Construction and parsing establish structure only. Authorization and the
/// occurrence of a deployment require independent application checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedReleasePromotionReceiptV2 {
    receipt: ReleasePromotionReceiptInput,
    digest: ReleasePromotionReceiptDigest,
    canonical: Vec<u8>,
    original: Vec<u8>,
}

impl CheckedReleasePromotionReceiptV2 {
    /// Encodes typed promotion claims after validating the complete artifact set.
    pub fn from_promotion(
        mut input: ReleasePromotionReceiptInput,
    ) -> Result<Self, ReleasePromotionReceiptV2Error> {
        order_artifacts(&mut input.artifacts)?;
        let artifacts = CanonicalSet::from_members(
            input
                .artifacts
                .iter()
                .map(|artifact| ReleasePromotionArtifactV2Dto {
                    occurrence: artifact.occurrence.to_string(),
                    artifact: artifact.artifact.to_string(),
                })
                .collect(),
        )
        .map_err(|_| ReleasePromotionReceiptV2Error::Encoding)?;
        let dto = ReleasePromotionReceiptV2Dto {
            schema: RELEASE_PROMOTION_RECEIPT_SCHEMA_V2.to_string(),
            authorization: input.authorization.to_string(),
            release_record_original: input.release_record_original.to_string(),
            promotion: input.promotion.to_string(),
            artifacts,
            destination: input.destination.to_string(),
            channel: input.channel.to_string(),
            promoted_at: CanonicalInstant::new(input.promoted_at),
        };
        Self::checked(input, &dto, None)
    }

    /// Reads strict bounded JSON and retains the exact received bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ReleasePromotionReceiptV2Error> {
        use ReleasePromotionReceiptV2Error::*;
        let dto: ReleasePromotionReceiptV2Dto = crate::strict_from_slice(bytes).map_err(Json)?;
        if dto.schema != RELEASE_PROMOTION_RECEIPT_SCHEMA_V2.to_string() {
            return Err(InvalidSchema);
        }
        let mut artifacts = dto
            .artifacts
            .iter()
            .map(|artifact| {
                Ok(ReleasePromotionArtifact {
                    occurrence: artifact
                        .occurrence
                        .parse::<OccurrenceId>()
                        .map_err(|_| InvalidOccurrence)?,
                    artifact: artifact.artifact.parse().map_err(|_| InvalidDigest)?,
                })
            })
            .collect::<Result<Vec<_>, ReleasePromotionReceiptV2Error>>()?;
        order_artifacts(&mut artifacts)?;
        let input = ReleasePromotionReceiptInput {
            authorization: dto.authorization.parse().map_err(|_| InvalidDigest)?,
            release_record_original: dto
                .release_record_original
                .parse()
                .map_err(|_| InvalidDigest)?,
            promotion: SelectorText::new(dto.promotion.as_str()).map_err(|_| InvalidSelector)?,
            artifacts,
            destination: SelectorText::new(dto.destination.as_str())
                .map_err(|_| InvalidSelector)?,
            channel: dto.channel.parse().map_err(|_| InvalidChannel)?,
            promoted_at: dto.promoted_at.get(),
        };
        Self::checked(input, &dto, Some(bytes))
    }

    fn checked(
        receipt: ReleasePromotionReceiptInput,
        dto: &ReleasePromotionReceiptV2Dto,
        original: Option<&[u8]>,
    ) -> Result<Self, ReleasePromotionReceiptV2Error> {
        use ReleasePromotionReceiptV2Error::*;
        let canonical = canonical_member_bytes(dto).map_err(|_| Encoding)?;
        if canonical.len() > crate::MAX_JSON_BYTES {
            return Err(Json(StrictJsonError::TooLarge));
        }
        Ok(Self {
            receipt,
            digest: ReleasePromotionReceiptDigest::hash_content(&canonical),
            original: original.unwrap_or(&canonical).to_vec(),
            canonical,
        })
    }

    /// Returns structural claims with artifacts ordered by occurrence.
    #[must_use]
    pub const fn receipt(&self) -> &ReleasePromotionReceiptInput {
        &self.receipt
    }

    /// Returns the original bytes, or the canonical projection for typed input.
    #[must_use]
    pub fn raw_bytes(&self) -> &[u8] {
        &self.original
    }

    /// Returns the canonical versioned receipt bytes.
    #[must_use]
    pub fn semantic_bytes(&self) -> &[u8] {
        &self.canonical
    }

    /// Returns the domain-separated digest of the canonical versioned receipt bytes.
    #[must_use]
    pub const fn digest(&self) -> ReleasePromotionReceiptDigest {
        self.digest
    }
}

fn order_artifacts(
    artifacts: &mut [ReleasePromotionArtifact],
) -> Result<(), ReleasePromotionReceiptV2Error> {
    if artifacts.is_empty() {
        return Err(ReleasePromotionReceiptV2Error::ArtifactsRequired);
    }
    artifacts.sort_unstable_by(|left, right| left.occurrence.cmp(&right.occurrence));
    if artifacts
        .windows(2)
        .any(|pair| pair[0].occurrence == pair[1].occurrence)
    {
        return Err(ReleasePromotionReceiptV2Error::DuplicateOccurrence);
    }
    Ok(())
}

fn receipt_schema_marker(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "string", "const": RELEASE_PROMOTION_RECEIPT_SCHEMA_V2.to_string()})
}

/// Failure checking exact promotion receipt claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleasePromotionReceiptV2Error {
    /// Strict JSON read failed or the canonical body exceeded the bound.
    Json(StrictJsonError),
    /// Schema URI was not the allocated v2 receipt URI.
    InvalidSchema,
    /// A referenced identity was not an exact SHA-256 string.
    InvalidDigest,
    /// A promotion or destination was not a valid selector.
    InvalidSelector,
    /// A release channel was outside the known vocabulary.
    InvalidChannel,
    /// An occurrence was not a valid occurrence ID.
    InvalidOccurrence,
    /// No promoted artifacts were supplied.
    ArtifactsRequired,
    /// The same occurrence was named more than once.
    DuplicateOccurrence,
    /// Canonical encoding failed.
    Encoding,
}

impl Display for ReleasePromotionReceiptV2Error {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Json(error) => return error.fmt(formatter),
            Self::InvalidSchema => "unsupported promotion receipt schema",
            Self::InvalidDigest => "invalid promotion receipt digest reference",
            Self::InvalidSelector => "invalid promotion identity or destination",
            Self::InvalidChannel => "invalid promotion channel",
            Self::InvalidOccurrence => "invalid promoted occurrence",
            Self::ArtifactsRequired => "promotion receipt requires an artifact",
            Self::DuplicateOccurrence => "promotion receipt repeats an occurrence",
            Self::Encoding => "promotion receipt could not be canonically encoded",
        })
    }
}

impl std::error::Error for ReleasePromotionReceiptV2Error {}
