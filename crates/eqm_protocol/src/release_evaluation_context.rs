//! Versioned release evaluation context and its checked semantic identity.

use crate::schema_graph_v2::TargetIdText;
use crate::{CanonicalInstant, RELEASE_EVALUATION_CONTEXT_SCHEMA_V2, StrictJsonError};
use eqm_domain::{EvaluationContextDigest, Sha256Digest, TargetId, UtcInstantV2};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Display, Formatter};

/// The exact release operation represented by a v2 context.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReleaseEvaluationPhaseV2Dto {
    /// Readiness evaluation before deployment.
    CandidateReadiness {},
    /// Conformance evaluation against an exact observed deployment.
    DeployedConformance {
        /// Canonical identity of the readiness context.
        #[schemars(schema_with = "digest_schema")]
        readiness_context_digest: String,
        /// Canonical identity of the readiness decision.
        #[schemars(schema_with = "digest_schema")]
        readiness_decision_digest: String,
        /// Canonical semantic identity of the v1 release record.
        #[schemars(schema_with = "digest_schema")]
        deployment_record_digest: String,
        /// Raw identity of the retained deployment receipt original.
        #[schemars(schema_with = "digest_schema")]
        deployment_receipt_digest: String,
        /// Raw identity of the retained runtime facts original.
        #[schemars(schema_with = "digest_schema")]
        runtime_facts_digest: String,
    },
}

/// Wire record binding a release evaluation to a candidate and shipped target.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseEvaluationContextV2Dto {
    /// Exact v2 release evaluation context schema URI.
    #[schemars(schema_with = "schema_marker")]
    pub schema: String,
    /// Semantic identity of the exact candidate subject manifest.
    #[schemars(schema_with = "digest_schema")]
    pub candidate_manifest_digest: String,
    /// Target selected for this release evaluation.
    #[schemars(with = "TargetIdText")]
    pub target: String,
    /// Canonical instant at which the phase is evaluated.
    pub evaluated_at: CanonicalInstant,
    /// Selected phase and any required deployment references.
    pub phase: ReleaseEvaluationPhaseV2Dto,
}

fn schema_marker(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "string",
        "const": RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string(),
    })
}

fn digest_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "string",
        "pattern": "^sha256:[0-9a-f]{64}$",
        "minLength": 71,
        "maxLength": 71,
    })
}

/// A parsed phase whose reference claims can be matched to independently
/// computed, domain-specific identities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckedReleaseEvaluationPhaseV2 {
    /// Readiness evaluation before deployment.
    CandidateReadiness,
    /// Conformance evaluation against an exact observed deployment.
    DeployedConformance {
        /// Claimed semantic identity of the predecessor context.
        readiness_context_digest: Sha256Digest,
        /// Claimed canonical identity of the readiness decision.
        readiness_decision_digest: Sha256Digest,
        /// Claimed canonical semantic identity of the v1 release record.
        deployment_record_digest: Sha256Digest,
        /// Claimed raw identity of the deployment receipt original.
        deployment_receipt_digest: Sha256Digest,
        /// Claimed raw identity of the runtime facts original.
        runtime_facts_digest: Sha256Digest,
    },
}

/// A v2 release context checked from its original bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedReleaseEvaluationContextV2 {
    record: ReleaseEvaluationContextV2Dto,
    candidate_manifest_digest: Sha256Digest,
    target: TargetId,
    phase: CheckedReleaseEvaluationPhaseV2,
    digest: EvaluationContextDigest,
    semantic_bytes: Vec<u8>,
    raw_bytes: Vec<u8>,
}

impl CheckedReleaseEvaluationContextV2 {
    /// Checks the wire form and computes the context identity over the JCS
    /// encoding of the complete validated record, including its schema URI.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ReleaseEvaluationContextError> {
        let record: ReleaseEvaluationContextV2Dto =
            crate::strict::from_slice(bytes).map_err(ReleaseEvaluationContextError::Json)?;
        if record.schema != RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string() {
            return Err(ReleaseEvaluationContextError::InvalidSchema);
        }
        let target = record
            .target
            .parse()
            .map_err(|_| ReleaseEvaluationContextError::InvalidTarget)?;
        let candidate_manifest_digest = parse_digest(
            &record.candidate_manifest_digest,
            "candidate_manifest_digest",
        )?;
        let phase = match &record.phase {
            ReleaseEvaluationPhaseV2Dto::CandidateReadiness {} => {
                CheckedReleaseEvaluationPhaseV2::CandidateReadiness
            }
            ReleaseEvaluationPhaseV2Dto::DeployedConformance {
                readiness_context_digest,
                readiness_decision_digest,
                deployment_record_digest,
                deployment_receipt_digest,
                runtime_facts_digest,
            } => CheckedReleaseEvaluationPhaseV2::DeployedConformance {
                readiness_context_digest: parse_digest(
                    readiness_context_digest,
                    "readiness_context_digest",
                )?,
                readiness_decision_digest: parse_digest(
                    readiness_decision_digest,
                    "readiness_decision_digest",
                )?,
                deployment_record_digest: parse_digest(
                    deployment_record_digest,
                    "deployment_record_digest",
                )?,
                deployment_receipt_digest: parse_digest(
                    deployment_receipt_digest,
                    "deployment_receipt_digest",
                )?,
                runtime_facts_digest: parse_digest(runtime_facts_digest, "runtime_facts_digest")?,
            },
        };
        let semantic_bytes = crate::canonical_member_bytes(&record)
            .map_err(|_| ReleaseEvaluationContextError::Canonicalization)?;
        let digest = EvaluationContextDigest::hash_content(&semantic_bytes);
        Ok(Self {
            record,
            candidate_manifest_digest,
            target,
            phase,
            digest,
            semantic_bytes,
            raw_bytes: bytes.to_vec(),
        })
    }

    /// Returns the validated DTO for inspection.
    #[must_use]
    pub const fn record(&self) -> &ReleaseEvaluationContextV2Dto {
        &self.record
    }

    /// Returns the claimed semantic digest of the candidate subject manifest.
    #[must_use]
    pub const fn candidate_manifest_digest(&self) -> Sha256Digest {
        self.candidate_manifest_digest
    }

    /// Returns the parsed target identifier.
    #[must_use]
    pub const fn target(&self) -> &TargetId {
        &self.target
    }

    /// Returns the parsed canonical evaluation instant.
    #[must_use]
    pub const fn evaluated_at(&self) -> UtcInstantV2 {
        self.record.evaluated_at.get()
    }

    /// Returns the parsed phase and its digest claims.
    #[must_use]
    pub const fn phase(&self) -> CheckedReleaseEvaluationPhaseV2 {
        self.phase
    }

    /// Returns the semantic identity under the evaluation context domain.
    #[must_use]
    pub const fn digest(&self) -> EvaluationContextDigest {
        self.digest
    }

    /// Returns the JCS bytes used for the semantic identity.
    #[must_use]
    pub fn semantic_bytes(&self) -> &[u8] {
        &self.semantic_bytes
    }

    /// Returns the supplied bytes verbatim.
    #[must_use]
    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw_bytes
    }
}

fn parse_digest(
    text: &str,
    field: &'static str,
) -> Result<Sha256Digest, ReleaseEvaluationContextError> {
    text.parse()
        .map_err(|_| ReleaseEvaluationContextError::InvalidDigest(field))
}

/// A release evaluation context failed wire or semantic validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseEvaluationContextError {
    /// Strict JSON decoding or DTO conversion failed.
    Json(StrictJsonError),
    /// The exact schema URI was absent from the schema field.
    InvalidSchema,
    /// The target did not conform to the target identifier grammar.
    InvalidTarget,
    /// A reference did not conform to the digest grammar.
    InvalidDigest(&'static str),
    /// The checked DTO could not be serialized to canonical JSON.
    Canonicalization,
}

impl Display for ReleaseEvaluationContextError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => Display::fmt(error, formatter),
            Self::InvalidSchema => formatter.write_str("invalid release evaluation context schema"),
            Self::InvalidTarget => formatter.write_str("invalid release evaluation target"),
            Self::InvalidDigest(field) => write!(formatter, "invalid digest in {field}"),
            Self::Canonicalization => {
                formatter.write_str("could not canonicalize release evaluation context")
            }
        }
    }
}

impl std::error::Error for ReleaseEvaluationContextError {}
