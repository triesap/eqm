//! Exact release authorization wire claims. Eligibility is evaluated separately.

use crate::schema_graph_v2::{
    OccurrenceText, ReleaseChannelText, Sha256Text, SourceCommitText, WaiverIdText,
    repository_schema, selector_text_schema,
};
use crate::{
    CanonicalInstant, CanonicalSet, CheckedSubjectManifestV2, RELEASE_AUTHORIZATION_SCHEMA_V2,
    SUBJECT_MANIFEST_SCHEMA_V2, StrictJsonError, SubjectManifestEntryV2Dto, SubjectManifestV2Dto,
    WireUint, canonical_member_bytes,
};
use eqm_domain::{
    OccurrenceId, ReleaseAuthorizationError, ReleaseAuthorizationRecord,
    ReleaseAuthorizationRecordDigest, ReleaseAuthorizationRequest,
    ReleaseAuthorizationRequestDigest, ReleaseAuthorizationRequestInput,
    ReleaseAuthorizationSubjectClaim, ReleaseAuthorizationSubjectConfigurationClaim,
    ReleaseAuthorizationSubjectManifest, ReleaseChannel, ReleaseDeviation,
    ReleasePromotionArtifact, Revision, SelectorText, Sha256Digest, SubjectManifestDigest,
    WaiverId,
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Display, Formatter};

/// One occurrence and its exact artifact selected for promotion.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePromotionArtifactV2Dto {
    /// Occurrence in the complete subject manifest.
    #[schemars(with = "OccurrenceText")]
    pub occurrence: String,
    /// Artifact digest of that occurrence.
    #[schemars(with = "Sha256Text")]
    pub artifact: String,
}

/// One exact deviation and its independently referenced waiver approval.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseDeviationV2Dto {
    /// Semantic digest of the exact obligation.
    #[schemars(with = "Sha256Text")]
    pub obligation: String,
    /// Exact contributing waiver.
    #[schemars(with = "WaiverIdText")]
    pub waiver: String,
    /// Exact protected waiver approval identity.
    #[schemars(with = "Sha256Text")]
    pub approval: String,
}

/// Complete common terms of a release authorization request and record.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorizationTermsV2Dto {
    /// Exact historical candidate readiness decision.
    #[schemars(with = "Sha256Text")]
    pub decision: String,
    /// Exact candidate readiness context recorded by the decision.
    #[schemars(with = "Sha256Text")]
    pub readiness_context: String,
    /// Exact independently protected baseline authority.
    #[schemars(with = "Sha256Text")]
    pub authority: String,
    /// Exact protected evaluator receipt.
    #[schemars(with = "Sha256Text")]
    pub evaluator_receipt: String,
    /// Exact protected policy and profile selection.
    #[schemars(with = "Sha256Text")]
    pub policy_selection: String,
    /// Exact protected trust configuration.
    #[schemars(with = "Sha256Text")]
    pub trust_configuration: String,
    /// Complete cohort. Promoted occurrences are declared separately.
    #[schemars(schema_with = "complete_subject_manifest_schema")]
    pub subjects: SubjectManifestV2Dto,
    /// Nonempty subset of exact promoted occurrences and artifacts.
    #[schemars(schema_with = "promotion_artifacts_schema")]
    pub artifacts: CanonicalSet<ReleasePromotionArtifactV2Dto>,
    /// Exact planned promotion identity.
    #[schemars(schema_with = "selector_text_schema")]
    pub promotion: String,
    /// Exact deployment destination identity.
    #[schemars(schema_with = "selector_text_schema")]
    pub destination: String,
    /// Exact release channel.
    #[schemars(with = "ReleaseChannelText")]
    pub channel: String,
    /// Inclusive validity start.
    pub valid_from: CanonicalInstant,
    /// Exclusive validity end.
    pub valid_until: CanonicalInstant,
    /// Exact deviations named in the request.
    pub allowed_deviations: CanonicalSet<ReleaseDeviationV2Dto>,
}

/// Literal request discriminator in the v2 authorization family.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseAuthorizationRequestKindV2 {
    /// Request claims.
    Request,
}

/// Literal record discriminator in the v2 authorization family.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseAuthorizationRecordKindV2 {
    /// Record claims.
    Record,
}

/// Wire claims in a v2 release authorization request.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorizationRequestV2Dto {
    /// Exact v2 release authorization URI.
    #[schemars(schema_with = "authorization_schema_marker")]
    pub schema: String,
    /// Exact request discriminator.
    pub kind: ReleaseAuthorizationRequestKindV2,
    /// Full request terms.
    pub terms: ReleaseAuthorizationTermsV2Dto,
}

/// Wire claims in a v2 release authorization record.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorizationRecordV2Dto {
    /// Exact v2 release authorization URI.
    #[schemars(schema_with = "authorization_schema_marker")]
    pub schema: String,
    /// Exact record discriminator.
    pub kind: ReleaseAuthorizationRecordKindV2,
    /// Same terms as the referenced request.
    pub terms: ReleaseAuthorizationTermsV2Dto,
    /// Semantic identity of the reconstructed exact request.
    #[schemars(with = "Sha256Text")]
    pub request_digest: String,
    /// Present evaluation identity, distinct from the historical readiness reference.
    #[schemars(with = "Sha256Text")]
    pub current_evaluation: String,
    /// Reference to the independent operator approval original.
    #[schemars(with = "Sha256Text")]
    pub approval_digest: String,
    /// Claimed issuance instant.
    pub issued_at: CanonicalInstant,
}

/// The two closed members of the v2 authorization schema family.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ReleaseAuthorizationV2Dto {
    /// Request claims.
    Request(Box<ReleaseAuthorizationRequestV2Dto>),
    /// Record claims.
    Record(Box<ReleaseAuthorizationRecordV2Dto>),
}

/// Structurally checked request claims with their canonical and original bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedReleaseAuthorizationRequestV2 {
    request: ReleaseAuthorizationRequest,
    digest: ReleaseAuthorizationRequestDigest,
    subject_manifest: SubjectManifestDigest,
    canonical: Vec<u8>,
    original: Vec<u8>,
}

impl CheckedReleaseAuthorizationRequestV2 {
    /// Reads a bounded, strict JSON request without granting authority.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ReleaseAuthorizationV2Error> {
        let dto: ReleaseAuthorizationRequestV2Dto =
            crate::strict_from_slice(bytes).map_err(ReleaseAuthorizationV2Error::Json)?;
        check_schema(&dto.schema)?;
        let (request, subject_manifest) = decode_terms(&dto.terms)?;
        Ok(Self::checked(
            request,
            subject_manifest,
            canonical(&dto)?,
            Some(bytes),
        ))
    }

    /// Projects structurally validated domain terms into the canonical wire form.
    pub fn from_request(
        request: &ReleaseAuthorizationRequest,
    ) -> Result<Self, ReleaseAuthorizationV2Error> {
        let dto = request_dto(project_terms(request)?);
        let subject_manifest = manifest_digest(&dto.terms.subjects)?;
        Ok(Self::checked(
            request.clone(),
            subject_manifest,
            canonical(&dto)?,
            None,
        ))
    }

    fn checked(
        request: ReleaseAuthorizationRequest,
        subject_manifest: SubjectManifestDigest,
        canonical: Vec<u8>,
        original: Option<&[u8]>,
    ) -> Self {
        let digest = ReleaseAuthorizationRequestDigest::hash_content(&canonical);
        let original = original.unwrap_or(&canonical).to_vec();
        Self {
            request,
            digest,
            subject_manifest,
            canonical,
            original,
        }
    }

    /// Returns the structurally validated domain request.
    #[must_use]
    pub const fn request(&self) -> &ReleaseAuthorizationRequest {
        &self.request
    }

    /// Returns the canonical request identity.
    #[must_use]
    pub const fn digest(&self) -> ReleaseAuthorizationRequestDigest {
        self.digest
    }

    /// Returns the independently comparable semantic identity of the complete manifest.
    #[must_use]
    pub const fn subject_manifest_digest(&self) -> Sha256Digest {
        self.subject_manifest.as_digest()
    }

    /// Returns the exact received bytes, or canonical bytes for a typed projection.
    #[must_use]
    pub fn raw_bytes(&self) -> &[u8] {
        &self.original
    }

    /// Returns the canonical bytes used for the semantic identity.
    #[must_use]
    pub fn semantic_bytes(&self) -> &[u8] {
        &self.canonical
    }
}

/// Structurally checked record claims with their canonical and original bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedReleaseAuthorizationRecordV2 {
    record: ReleaseAuthorizationRecord,
    request_digest: ReleaseAuthorizationRequestDigest,
    digest: ReleaseAuthorizationRecordDigest,
    canonical: Vec<u8>,
    original: Vec<u8>,
}

impl CheckedReleaseAuthorizationRecordV2 {
    /// Reads a bounded, strict JSON record without granting authority.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ReleaseAuthorizationV2Error> {
        let dto: ReleaseAuthorizationRecordV2Dto =
            crate::strict_from_slice(bytes).map_err(ReleaseAuthorizationV2Error::Json)?;
        check_schema(&dto.schema)?;
        let (request, _) = decode_terms(&dto.terms)?;
        let request_digest = digest_request_terms(&dto.terms)?;
        if request_digest.as_digest() != parse_digest(&dto.request_digest)? {
            return Err(ReleaseAuthorizationV2Error::RequestMismatch);
        }
        let record = ReleaseAuthorizationRecord::new(
            request,
            parse_digest(&dto.current_evaluation)?,
            parse_digest(&dto.approval_digest)?,
            dto.issued_at.get(),
        )
        .map_err(ReleaseAuthorizationV2Error::Domain)?;
        Ok(Self::checked(
            record,
            request_digest,
            canonical(&dto)?,
            Some(bytes),
        ))
    }

    /// Projects a domain record's structural claims into the canonical wire form.
    pub fn from_record(
        record: &ReleaseAuthorizationRecord,
    ) -> Result<Self, ReleaseAuthorizationV2Error> {
        let terms = project_terms(record.request())?;
        let request_digest = digest_request_terms(&terms)?;
        let dto = ReleaseAuthorizationRecordV2Dto {
            schema: RELEASE_AUTHORIZATION_SCHEMA_V2.to_string(),
            kind: ReleaseAuthorizationRecordKindV2::Record,
            terms,
            request_digest: request_digest.to_string(),
            current_evaluation: record.current_evaluation().to_string(),
            approval_digest: record.approval().to_string(),
            issued_at: CanonicalInstant::new(record.issued_at()),
        };
        Ok(Self::checked(
            record.clone(),
            request_digest,
            canonical(&dto)?,
            None,
        ))
    }

    fn checked(
        record: ReleaseAuthorizationRecord,
        request_digest: ReleaseAuthorizationRequestDigest,
        canonical: Vec<u8>,
        original: Option<&[u8]>,
    ) -> Self {
        let digest = ReleaseAuthorizationRecordDigest::hash_content(&canonical);
        let original = original.unwrap_or(&canonical).to_vec();
        Self {
            record,
            request_digest,
            digest,
            canonical,
            original,
        }
    }

    /// Returns the structurally validated domain record.
    #[must_use]
    pub const fn record(&self) -> &ReleaseAuthorizationRecord {
        &self.record
    }

    /// Returns the verified structural link to the reconstructed request.
    #[must_use]
    pub const fn request_digest(&self) -> ReleaseAuthorizationRequestDigest {
        self.request_digest
    }

    /// Returns the canonical record identity.
    #[must_use]
    pub const fn digest(&self) -> ReleaseAuthorizationRecordDigest {
        self.digest
    }

    /// Returns the exact received bytes, or canonical bytes for a typed projection.
    #[must_use]
    pub fn raw_bytes(&self) -> &[u8] {
        &self.original
    }

    /// Returns the canonical bytes used for the semantic identity.
    #[must_use]
    pub fn semantic_bytes(&self) -> &[u8] {
        &self.canonical
    }
}

fn request_dto(terms: ReleaseAuthorizationTermsV2Dto) -> ReleaseAuthorizationRequestV2Dto {
    ReleaseAuthorizationRequestV2Dto {
        schema: RELEASE_AUTHORIZATION_SCHEMA_V2.to_string(),
        kind: ReleaseAuthorizationRequestKindV2::Request,
        terms,
    }
}

fn project_terms(
    request: &ReleaseAuthorizationRequest,
) -> Result<ReleaseAuthorizationTermsV2Dto, ReleaseAuthorizationV2Error> {
    let terms = request.terms();
    Ok(ReleaseAuthorizationTermsV2Dto {
        decision: terms.decision.to_string(),
        readiness_context: terms.readiness_context.to_string(),
        authority: terms.authority.to_string(),
        evaluator_receipt: terms.evaluator_receipt.to_string(),
        policy_selection: terms.policy_selection.to_string(),
        trust_configuration: terms.trust_configuration.to_string(),
        subjects: SubjectManifestV2Dto {
            schema: SUBJECT_MANIFEST_SCHEMA_V2.to_string(),
            id: terms.subjects.id().to_string(),
            revision: WireUint::new(terms.subjects.revision().get()),
            entries: canonical_set(
                terms
                    .subjects
                    .assignments()
                    .iter()
                    .map(project_subject)
                    .collect(),
            )?,
        },
        artifacts: canonical_set(
            terms
                .artifacts
                .iter()
                .map(|artifact| ReleasePromotionArtifactV2Dto {
                    occurrence: artifact.occurrence.to_string(),
                    artifact: artifact.artifact.to_string(),
                })
                .collect(),
        )?,
        promotion: terms.promotion.to_string(),
        destination: terms.destination.to_string(),
        channel: terms.channel.to_string(),
        valid_from: CanonicalInstant::new(terms.valid_from),
        valid_until: CanonicalInstant::new(terms.valid_until),
        allowed_deviations: canonical_set(
            terms
                .allowed_deviations
                .iter()
                .map(|deviation| ReleaseDeviationV2Dto {
                    obligation: deviation.obligation.to_string(),
                    waiver: deviation.waiver.to_string(),
                    approval: deviation.approval.to_string(),
                })
                .collect(),
        )?,
    })
}

fn project_subject(assignment: &ReleaseAuthorizationSubjectClaim) -> SubjectManifestEntryV2Dto {
    use ReleaseAuthorizationSubjectConfigurationClaim::{Provider, Target};
    let (target_configuration_digest, provider_configuration_digest) =
        match &assignment.configuration {
            Target(digest) => (Some(digest.to_string()), None),
            Provider(digest) => (None, Some(digest.to_string())),
        };
    SubjectManifestEntryV2Dto {
        occurrence: assignment.occurrence.to_string(),
        repository: assignment.repository.as_str().to_owned(),
        source_commit: assignment.source_commit.as_str().to_owned(),
        source_content_digest: Some(assignment.source_content.to_string()),
        target_configuration_digest,
        provider_configuration_digest,
        build_id: Some(assignment.build_id.to_string()),
        artifact_digest: Some(assignment.artifact.to_string()),
    }
}

fn digest_request_terms(
    terms: &ReleaseAuthorizationTermsV2Dto,
) -> Result<ReleaseAuthorizationRequestDigest, ReleaseAuthorizationV2Error> {
    Ok(ReleaseAuthorizationRequestDigest::hash_content(&canonical(
        &request_dto(terms.clone()),
    )?))
}

fn manifest_digest(
    manifest: &SubjectManifestV2Dto,
) -> Result<SubjectManifestDigest, ReleaseAuthorizationV2Error> {
    manifest
        .subject_manifest_digest()
        .map_err(|_| ReleaseAuthorizationV2Error::InvalidSubjects)
}

fn decode_terms(
    terms: &ReleaseAuthorizationTermsV2Dto,
) -> Result<(ReleaseAuthorizationRequest, SubjectManifestDigest), ReleaseAuthorizationV2Error> {
    use ReleaseAuthorizationV2Error::*;
    let manifest = CheckedSubjectManifestV2::from_bytes(&canonical(&terms.subjects)?)
        .map_err(|_| InvalidSubjects)?;
    let subjects = manifest
        .record()
        .entries
        .iter()
        .map(decode_subject)
        .collect::<Result<Vec<_>, _>>()?;
    let subjects = ReleaseAuthorizationSubjectManifest::new(
        SelectorText::new(manifest.record().id.as_str()).map_err(|_| InvalidSubjects)?,
        Revision::new(manifest.record().revision.get()).map_err(|_| InvalidSubjects)?,
        subjects,
    )
    .map_err(Domain)?;
    let request = ReleaseAuthorizationRequest::new(ReleaseAuthorizationRequestInput {
        decision: parse_digest(&terms.decision)?,
        readiness_context: parse_digest(&terms.readiness_context)?,
        authority: parse_digest(&terms.authority)?,
        evaluator_receipt: parse_digest(&terms.evaluator_receipt)?,
        policy_selection: parse_digest(&terms.policy_selection)?,
        trust_configuration: parse_digest(&terms.trust_configuration)?,
        subjects,
        artifacts: terms
            .artifacts
            .iter()
            .map(|artifact| {
                Ok(ReleasePromotionArtifact {
                    occurrence: artifact
                        .occurrence
                        .parse::<OccurrenceId>()
                        .map_err(|_| InvalidOccurrence)?,
                    artifact: parse_digest(&artifact.artifact)?,
                })
            })
            .collect::<Result<Vec<_>, ReleaseAuthorizationV2Error>>()?,
        promotion: SelectorText::new(terms.promotion.as_str()).map_err(|_| InvalidSelector)?,
        destination: SelectorText::new(terms.destination.as_str()).map_err(|_| InvalidSelector)?,
        channel: terms
            .channel
            .parse::<ReleaseChannel>()
            .map_err(|_| InvalidChannel)?,
        valid_from: terms.valid_from.get(),
        valid_until: terms.valid_until.get(),
        allowed_deviations: terms
            .allowed_deviations
            .iter()
            .map(|deviation| {
                Ok(ReleaseDeviation {
                    obligation: parse_digest(&deviation.obligation)?,
                    waiver: deviation
                        .waiver
                        .parse::<WaiverId>()
                        .map_err(|_| InvalidWaiver)?,
                    approval: parse_digest(&deviation.approval)?,
                })
            })
            .collect::<Result<Vec<_>, ReleaseAuthorizationV2Error>>()?,
    })
    .map_err(Domain)?;
    Ok((request, manifest.digest()))
}

fn decode_subject(
    entry: &SubjectManifestEntryV2Dto,
) -> Result<ReleaseAuthorizationSubjectClaim, ReleaseAuthorizationV2Error> {
    use ReleaseAuthorizationSubjectConfigurationClaim::{Provider, Target};
    use ReleaseAuthorizationV2Error::InvalidSubjects;
    let configuration = match (
        &entry.target_configuration_digest,
        &entry.provider_configuration_digest,
    ) {
        (Some(value), None) => Target(parse_digest(value)?),
        (None, Some(value)) => Provider(parse_digest(value)?),
        _ => return Err(InvalidSubjects),
    };
    Ok(ReleaseAuthorizationSubjectClaim {
        occurrence: entry.occurrence.parse().map_err(|_| InvalidSubjects)?,
        repository: entry.repository.parse().map_err(|_| InvalidSubjects)?,
        source_commit: entry.source_commit.parse().map_err(|_| InvalidSubjects)?,
        source_content: parse_digest(
            entry
                .source_content_digest
                .as_deref()
                .ok_or(InvalidSubjects)?,
        )?,
        configuration,
        build_id: SelectorText::new(entry.build_id.as_deref().ok_or(InvalidSubjects)?)
            .map_err(|_| InvalidSubjects)?,
        artifact: parse_digest(entry.artifact_digest.as_deref().ok_or(InvalidSubjects)?)?,
    })
}

fn parse_digest(text: &str) -> Result<Sha256Digest, ReleaseAuthorizationV2Error> {
    text.parse()
        .map_err(|_| ReleaseAuthorizationV2Error::InvalidDigest)
}

fn check_schema(schema: &str) -> Result<(), ReleaseAuthorizationV2Error> {
    if schema == RELEASE_AUTHORIZATION_SCHEMA_V2.to_string() {
        Ok(())
    } else {
        Err(ReleaseAuthorizationV2Error::InvalidSchema)
    }
}

fn canonical<T: Serialize>(value: &T) -> Result<Vec<u8>, ReleaseAuthorizationV2Error> {
    let bytes = canonical_member_bytes(value).map_err(|_| ReleaseAuthorizationV2Error::Encoding)?;
    if bytes.len() > crate::MAX_JSON_BYTES {
        return Err(ReleaseAuthorizationV2Error::Json(StrictJsonError::TooLarge));
    }
    Ok(bytes)
}

fn canonical_set<T: Serialize>(
    values: Vec<T>,
) -> Result<CanonicalSet<T>, ReleaseAuthorizationV2Error> {
    CanonicalSet::from_members(values).map_err(|_| ReleaseAuthorizationV2Error::Encoding)
}

fn authorization_schema_marker(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "string", "const": RELEASE_AUTHORIZATION_SCHEMA_V2.to_string()})
}

pub(crate) fn promotion_artifacts_schema(generator: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "array", "minItems": 1, "uniqueItems": true,
        "items": generator.subschema_for::<ReleasePromotionArtifactV2Dto>(),
    })
}

fn complete_subject_manifest_schema(generator: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "allOf": [generator.subschema_for::<SubjectManifestV2Dto>(), {
            "properties": {"entries": {
                "minItems": 1,
                "items": {
                    "required": ["source_content_digest", "build_id", "artifact_digest"],
                    "oneOf": [
                        {"required": ["target_configuration_digest"], "not": {"required": ["provider_configuration_digest"]}},
                        {"required": ["provider_configuration_digest"], "not": {"required": ["target_configuration_digest"]}}
                    ],
                    "properties": {
                        "occurrence": generator.subschema_for::<OccurrenceText>(),
                        "repository": repository_schema(generator),
                        "source_commit": generator.subschema_for::<SourceCommitText>(),
                        "source_content_digest": generator.subschema_for::<Sha256Text>(),
                        "target_configuration_digest": generator.subschema_for::<Sha256Text>(),
                        "provider_configuration_digest": generator.subschema_for::<Sha256Text>(),
                        "build_id": selector_text_schema(generator),
                        "artifact_digest": generator.subschema_for::<Sha256Text>(),
                    },
                },
            }},
        }],
    })
}

/// Failure checking release authorization wire claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseAuthorizationV2Error {
    /// Bounded strict JSON decoding or conversion failed.
    Json(StrictJsonError),
    /// The schema URI did not identify this v2 family.
    InvalidSchema,
    /// Canonical serialization failed.
    Encoding,
    /// A digest is missing its exact wire spelling.
    InvalidDigest,
    /// The promotion or destination identifier is invalid.
    InvalidSelector,
    /// The release channel is invalid.
    InvalidChannel,
    /// The embedded subject manifest is invalid or incomplete.
    InvalidSubjects,
    /// A promoted occurrence identifier is invalid.
    InvalidOccurrence,
    /// A deviation's waiver identifier is invalid.
    InvalidWaiver,
    /// Structural validation of the typed request or record failed.
    Domain(ReleaseAuthorizationError),
    /// The exact reconstructed request differs from the record's request digest.
    RequestMismatch,
}

impl Display for ReleaseAuthorizationV2Error {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => Display::fmt(error, formatter),
            Self::Domain(error) => Display::fmt(error, formatter),
            _ => write!(formatter, "invalid v2 release authorization: {self:?}"),
        }
    }
}

impl std::error::Error for ReleaseAuthorizationV2Error {}
