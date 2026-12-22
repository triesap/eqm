//! Unsigned snapshot attestations with an explicitly versioned EQM predicate.

use crate::schema_graph_v2::{RequirementText, Sha256Text, TargetIdText, UnitIdText, WaiverIdText};
use crate::{
    ATTESTATION_SCHEMA, ATTESTATION_SCHEMA_V2, AttestationPredicateDto, AttestationSubjectDto,
    CanonicalInstant, CanonicalSet, DecisionFacetStateV2, IN_TOTO_STATEMENT_V1,
    ObligationQueryReason, ObligationQuerySubjectV2, StrictJsonError,
};
use eqm_domain::{FullRequirementId, Sha256Digest, TargetId, UnitId, WaiverId};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema, schema_for};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};

/// Conformance recorded for one target in the evaluated decision.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttestationTargetConformanceV2 {
    /// The target met its required obligations.
    Conformant,
    /// The target did not meet its required obligations.
    Nonconformant,
    /// The decision recorded contributing waivers for the target.
    #[serde(rename = "conditionally_conformant")]
    Conditional,
}

/// One exact target outcome in the statement.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttestationTargetOutcomeV2Dto {
    /// Exact target identifier.
    #[schemars(with = "TargetIdText")]
    pub target: String,
    /// Conformance as recorded by the evaluator.
    pub conformance: AttestationTargetConformanceV2,
    /// Exact unresolved coordinates that affected this target.
    pub unresolved: CanonicalSet<AttestationUnresolvedV2Dto>,
}

/// One unresolved coordinate from the archived target outcome.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttestationUnresolvedV2Dto {
    /// Exact unit identifier.
    #[schemars(with = "UnitIdText")]
    pub unit: String,
    /// Exact full requirement identifier.
    #[schemars(with = "RequirementText")]
    pub requirement: String,
    /// Reason the coordinate did not produce a required obligation result.
    pub reason: ObligationQueryReason,
    /// Exact typed subject where the archived outcome recorded one.
    #[serde(
        default,
        deserialize_with = "crate::v2::deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "ObligationQuerySubjectV2")]
    pub subject: Option<Box<ObligationQuerySubjectV2>>,
}

/// One exact obligation outcome from the evaluated decision.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttestationFacetOutcomeV2Dto {
    /// Semantic digest of the exact obligation coordinate.
    #[schemars(with = "Sha256Text")]
    pub obligation: String,
    /// Recorded result, including failed, unknown, and unavailable states.
    pub status: DecisionFacetStateV2,
}

/// Immutable decision and input references in the EQM v2 attestation predicate.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttestationPredicateV2Dto {
    /// Semantic identity of the exact evaluated decision.
    #[schemars(with = "Sha256Text")]
    pub decision: String,
    /// Raw identity of the archived canonical input manifest.
    #[schemars(with = "Sha256Text")]
    pub input_manifest: String,
    /// Raw identity of the frozen subject manifest original.
    #[schemars(with = "Sha256Text")]
    pub subject_manifest: String,
    /// Canonical instant recorded by the decision.
    pub evaluated_at: CanonicalInstant,
    /// Raw identities of retained evidence originals.
    #[schemars(with = "CanonicalSet<Sha256Text>")]
    pub evidence: CanonicalSet<String>,
    /// Raw identities of retained supporting originals.
    #[schemars(with = "CanonicalSet<Sha256Text>")]
    pub supporting: CanonicalSet<String>,
    /// Raw identities of selected checked receipt originals.
    #[schemars(with = "CanonicalSet<Sha256Text>")]
    pub verification_receipts: CanonicalSet<String>,
    /// All recorded target outcomes in canonical order.
    pub target_outcomes: CanonicalSet<AttestationTargetOutcomeV2Dto>,
    /// All recorded facet outcomes in canonical order.
    pub facet_outcomes: CanonicalSet<AttestationFacetOutcomeV2Dto>,
    /// Exact contributing waiver IDs.
    #[schemars(with = "CanonicalSet<WaiverIdText>")]
    pub waivers: CanonicalSet<String>,
    /// Occurrence labels for which the decision has no artifact.
    #[schemars(schema_with = "unavailable_subjects_schema")]
    pub unavailable_subjects: CanonicalSet<String>,
    /// Recorded release context identity when the decision has one.
    #[serde(
        default,
        deserialize_with = "crate::v2::deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Sha256Text")]
    pub release_context: Option<String>,
}

/// An in-toto Statement v1 envelope carrying the EQM v2 predicate.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InTotoStatementV2Dto {
    /// Exact in-toto envelope type.
    #[serde(rename = "_type")]
    #[schemars(schema_with = "statement_type_schema")]
    pub statement_type: String,
    /// Canonical set of named artifact digests.
    #[schemars(schema_with = "subject_set_schema")]
    pub subject: CanonicalSet<AttestationSubjectDto>,
    /// Exact EQM v2 predicate URI.
    #[serde(rename = "predicateType")]
    #[schemars(schema_with = "predicate_type_v2_schema")]
    pub predicate_type: String,
    /// Exact snapshot projection.
    pub predicate: AttestationPredicateV2Dto,
}

impl InTotoStatementV2Dto {
    /// Builds a validated statement in canonical set order.
    pub fn new(
        subject: Vec<AttestationSubjectDto>,
        predicate: AttestationPredicateV2Dto,
    ) -> Result<Self, AttestationV2DtoError> {
        let subject = CanonicalSet::from_members(subject)
            .map_err(|_| AttestationV2DtoError::DuplicateSubject)?;
        let statement = Self {
            statement_type: IN_TOTO_STATEMENT_V1.to_owned(),
            subject,
            predicate_type: ATTESTATION_SCHEMA_V2.to_string(),
            predicate,
        };
        statement.validate()?;
        Ok(statement)
    }

    /// Reads bounded JSON with duplicate-member and version validation.
    pub fn from_json(bytes: &[u8]) -> Result<Self, AttestationV2DtoError> {
        let statement: Self =
            crate::strict_from_slice(bytes).map_err(AttestationV2DtoError::Json)?;
        statement.validate()?;
        Ok(statement)
    }

    fn validate(&self) -> Result<(), AttestationV2DtoError> {
        use AttestationV2DtoError::*;
        if self.statement_type != IN_TOTO_STATEMENT_V1
            || self.predicate_type != ATTESTATION_SCHEMA_V2.to_string()
        {
            return Err(InvalidType);
        }
        if self.subject.is_empty() {
            return Err(SubjectRequired);
        }
        let predicate = &self.predicate;
        let mut names = BTreeSet::new();
        for subject in &self.subject {
            let sha256 = subject.digest.sha256.as_bytes();
            if sha256.len() != 64
                || !sha256
                    .iter()
                    .all(|&byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return Err(InvalidDigest);
            }
            if subject.name.is_empty() {
                return Err(InvalidSubjectName);
            }
            if !names.insert(subject.name.as_str()) {
                return Err(DuplicateSubject);
            }
        }
        for unavailable in &predicate.unavailable_subjects {
            if unavailable.is_empty() {
                return Err(InvalidSubjectName);
            }
            if !names.insert(unavailable.as_str()) {
                return Err(DuplicateSubject);
            }
        }
        let mut references = [
            &predicate.decision,
            &predicate.input_manifest,
            &predicate.subject_manifest,
        ]
        .into_iter()
        .chain(&predicate.evidence)
        .chain(&predicate.supporting)
        .chain(&predicate.verification_receipts)
        .chain(&predicate.release_context);
        if references.any(|digest| digest.parse::<Sha256Digest>().is_err()) {
            return Err(InvalidDigest);
        }
        let mut targets = BTreeSet::new();
        for outcome in &predicate.target_outcomes {
            if outcome.target.parse::<TargetId>().is_err() {
                return Err(InvalidTarget);
            }
            if !targets.insert(outcome.target.as_str()) {
                return Err(DuplicateTarget);
            }
            for unresolved in &outcome.unresolved {
                if unresolved.unit.parse::<UnitId>().is_err()
                    || unresolved.requirement.parse::<FullRequirementId>().is_err()
                    || unresolved
                        .subject
                        .as_ref()
                        .is_some_and(|subject| subject.validate().is_err())
                {
                    return Err(InvalidUnresolved);
                }
            }
        }
        let mut obligations = BTreeSet::new();
        for outcome in &predicate.facet_outcomes {
            if outcome.obligation.parse::<Sha256Digest>().is_err() {
                return Err(InvalidDigest);
            }
            if !obligations.insert(outcome.obligation.as_str()) {
                return Err(DuplicateObligation);
            }
        }
        if predicate
            .waivers
            .iter()
            .any(|waiver| waiver.parse::<WaiverId>().is_err())
        {
            return Err(InvalidWaiver);
        }
        Ok(())
    }
}

/// Failure to read or construct an exact v2 statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttestationV2DtoError {
    /// Strict JSON decoding or conversion failed.
    Json(StrictJsonError),
    /// The in-toto type or EQM predicate URI did not match.
    InvalidType,
    /// The statement had no actual artifact.
    SubjectRequired,
    /// A subject label was empty.
    InvalidSubjectName,
    /// A name appeared more than once among artifact and unavailable subjects.
    DuplicateSubject,
    /// An artifact or reference was not an exact SHA-256 value.
    InvalidDigest,
    /// A target did not match the target identifier grammar.
    InvalidTarget,
    /// More than one outcome named the same target.
    DuplicateTarget,
    /// An unresolved coordinate had an invalid unit, requirement, or subject.
    InvalidUnresolved,
    /// More than one outcome named the same obligation.
    DuplicateObligation,
    /// A contributing waiver ID did not match the waiver identifier grammar.
    InvalidWaiver,
}

impl Display for AttestationV2DtoError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => Display::fmt(error, formatter),
            Self::SubjectRequired => {
                formatter.write_str("v2 attestation requires at least one artifact")
            }
            _ => write!(formatter, "invalid v2 attestation: {self:?}"),
        }
    }
}

impl std::error::Error for AttestationV2DtoError {}

fn statement_type_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"string", "const":IN_TOTO_STATEMENT_V1})
}

fn predicate_type_v2_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"string", "const":ATTESTATION_SCHEMA_V2.to_string()})
}

fn unavailable_subjects_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"array", "uniqueItems":true, "items":{"type":"string", "minLength":1}})
}

fn subject_set_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type":"array", "minItems":1, "uniqueItems":true,
        "items":{
            "type":"object", "additionalProperties":false, "required":["name","digest"],
            "properties":{
                "name":{"type":"string", "minLength":1},
                "digest":{
                    "type":"object", "additionalProperties":false, "required":["sha256"],
                    "properties":{"sha256":{"type":"string", "minLength":64, "maxLength":64, "pattern":"^[0-9a-f]{64}$"}}
                }
            }
        }
    })
}

// The public result accepts explicitly distinguished predicate versions.
// Keep the original v1 predicate as a separate schema resource so normalizing
// the outer v2 report cannot alter its numbers, nulls, or existing shape.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code, reason = "Schema-only union for embedded attestations")]
pub(crate) enum EmbeddedAttestationStatement {
    V1(Box<EmbeddedAttestationStatementV1>),
    V2(Box<InTotoStatementV2Dto>),
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "Schema-only representation of the unchanged v1 envelope"
)]
pub(crate) struct EmbeddedAttestationStatementV1 {
    #[serde(rename = "_type")]
    #[schemars(schema_with = "statement_type_schema")]
    statement_type: String,
    subject: Vec<AttestationSubjectDto>,
    #[serde(rename = "predicateType")]
    #[schemars(schema_with = "predicate_type_v1_schema")]
    predicate_type: String,
    #[schemars(schema_with = "legacy_predicate_schema")]
    predicate: AttestationPredicateDto,
}

fn predicate_type_v1_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"string", "const":ATTESTATION_SCHEMA.to_string()})
}

fn legacy_predicate_schema(_: &mut SchemaGenerator) -> Schema {
    let mut schema = schema_for!(AttestationPredicateDto);
    schema.insert(
        "$id".into(),
        serde_json::json!(ATTESTATION_SCHEMA.to_string()),
    );
    schema
}
