//! Command-specific schemas and v2 projection of the existing CLI result DTOs.

use crate::attestation_v2::EmbeddedAttestationStatement;
use crate::v2::CanonicalInstant;
use crate::{
    ATTESTATION_SCHEMA, AffectedResultDto, COMMAND_RESULT_SCHEMA_V2, CheckResultDto,
    CommandIdentity, ContextResultDto, DSSE_PAYLOAD_TYPE, DiffResultDto, DiscoverResultV2Dto,
    DoctorResultDto, DsseEnvelopeDto, ExplainResultDto, FmtResultDto, INVENTORY_SCHEMA,
    InitResultDto, InventoryDto, LocateResultDto, LockUpdateResultDto, MAX_REPORT_JSON_BYTES,
    MatrixResultDto, NewResultDto, ReconcileResultV2Dto, ReleaseCheckResultDto, ReportEnvelope,
    ShowResultDto, VerifyResultDto, WireInt, WireUint, bounded_unsigned_schema,
    canonical_member_bytes,
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema, schema_for};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::error::Error;

type SchemaFactory = fn() -> Result<Value, serde_json::Error>;
type ProjectionResult<T> = Result<T, Box<dyn Error>>;

fn report_schema<R: JsonSchema>() -> Result<Value, serde_json::Error> {
    serde_json::to_value(schema_for!(ReportEnvelope<R, Value, Value>))
}

// Embedded original inventory, attestation and release documents retain the
// exact representation of their own schemas. The enclosing result is typed.
const COMMAND_SCHEMAS: &[(&str, SchemaFactory)] = &[
    ("affected", report_schema::<AffectedResultDto>),
    ("attest", report_schema::<AttestReportShape>),
    ("check", report_schema::<CheckResultDto>),
    (
        "context",
        report_schema::<
            ContextResultDto<
                ContextAuthority,
                ContextRecords<ContextProductRecord>,
                ContextRecords<ContextEvidenceRecord>,
                ContextWaivers,
            >,
        >,
    ),
    ("diff", report_schema::<DiffResultDto>),
    ("discover", report_schema::<DiscoverResultV2Dto>),
    ("doctor", report_schema::<DoctorResultDto>),
    ("explain", report_schema::<ExplainResultDto>),
    ("fmt", report_schema::<FmtResultDto>),
    ("init", report_schema::<InitResultDto>),
    ("locate", report_schema::<LocateResultDto>),
    ("lock_update", report_schema::<LockUpdateResultDto>),
    ("matrix", report_schema::<MatrixResultDto>),
    ("new", report_schema::<NewResultDto>),
    ("reconcile", report_schema::<ReconcileResultV2Dto>),
    (
        "release_check",
        report_schema::<ReleaseCheckResultDto<Value, BTreeSet<String>>>,
    ),
    ("show", report_schema::<ShowResultDto<Value>>),
    (
        "verify",
        report_schema::<VerifyResultDto<BTreeSet<String>, BTreeSet<String>>>,
    ),
];

// Only the public command-result v2 schema distinguishes signing state. The
// generic result DTO and the legacy statement and DSSE types retain their
// existing representations.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code, reason = "Schema-only union for the public attest report")]
enum AttestReportShape {
    Unsigned(UnsignedAttestShape),
    Signed(SignedAttestShape),
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "Schema-only shape for the unchanged unsigned result"
)]
struct UnsignedAttestShape {
    kind: CommandIdentity,
    statement: EmbeddedAttestationStatement,
    #[schemars(schema_with = "unsigned_state_schema")]
    signed: bool,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "Schema-only shape for the signed result")]
struct SignedAttestShape {
    kind: CommandIdentity,
    #[schemars(schema_with = "signed_statement_schema")]
    statement: DsseEnvelopeDto,
    #[schemars(schema_with = "signed_state_schema")]
    signed: bool,
    #[schemars(length(min = 1, max = 512))]
    signer: String,
}

fn unsigned_state_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"const": false, "type": "boolean"})
}

fn signed_state_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"const": true, "type": "boolean"})
}

const MAX_ATTEST_SIGNATURE_BASE64: usize = 16 * 1024;
// Standard padded base64, including the unused low bits of the final sextet.
const STANDARD_BASE64: &str =
    "^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$";

fn signed_statement_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "object",
        "additionalProperties": false,
        "required": ["payloadType", "payload", "signatures"],
        "properties": {
            "payloadType": {"type": "string", "const": DSSE_PAYLOAD_TYPE},
            "payload": {
                "type": "string", "minLength": 4, "maxLength": MAX_REPORT_JSON_BYTES,
                "pattern": STANDARD_BASE64,
            },
            "signatures": {
                "type": "array", "minItems": 1, "maxItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["keyid", "sig"],
                    "properties": {
                        "keyid": {"type": "string", "maxLength": 512},
                        "sig": {
                            "type": "string", "minLength": 4, "maxLength": MAX_ATTEST_SIGNATURE_BASE64,
                            "pattern": STANDARD_BASE64,
                        }
                    }
                }
            }
        }
    })
}

/// A compound schema resource preserves the embedded inventory's own wire
/// rules and definition names, including its v1 nulls and numbers.
pub(crate) struct OriginalInventorySchema;

impl JsonSchema for OriginalInventorySchema {
    fn schema_name() -> Cow<'static, str> {
        "OriginalInventory".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let mut schema = schema_for!(InventoryDto);
        schema.insert("$id".into(), json!(INVENTORY_SCHEMA.to_string()));
        schema
    }
}

mod context_dtos {
    #![allow(
        dead_code,
        reason = "These field declarations generate the context projection schemas"
    )]
    use super::*;

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextAuthority {
        trust: String,
        capture: ContextCapture,
        records: Vec<ContextAuthorityRecord>,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextCapture {
        identity: String,
        evaluated_at: CanonicalInstant,
        policy: String,
        profiles: Vec<ContextCaptureProfile>,
        scenarios: std::collections::BTreeMap<String, String>,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextCaptureProfile {
        profile: String,
        revision: u64,
        values: std::collections::BTreeMap<String, ContextDimensionValue>,
    }

    #[derive(JsonSchema, Serialize)]
    #[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
    pub(super) enum ContextDimensionValue {
        Known { value: String },
        Unknown,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextRecords<R> {
        trust: String,
        records: Vec<R>,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextAuthorityRecord {
        kind: String,
        provenance: String,
        embedded_text_trust: String,
        entity: Value,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextProductRecord {
        trust: String,
        target: String,
        role: String,
        path: String,
        symbol: Option<String>,
    }

    #[derive(JsonSchema)]
    #[serde(untagged)]
    pub(super) enum ContextEvidenceRecord {
        Observation(ContextReceipt),
        Declaration(ContextDeclaration),
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextReceipt {
        trust: String,
        digest: String,
        plan: String,
        plan_digest: String,
        campaign: String,
        run: String,
        selection: String,
        expected_cases: BTreeSet<String>,
        complete: bool,
        disposition: String,
        obligation: String,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextDeclaration {
        trust: String,
        target: String,
        id: String,
        kind: String,
        runner: Option<String>,
        requirements: BTreeSet<String>,
        facets: BTreeSet<String>,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextWaivers {
        trust: String,
        authority: String,
        records: Vec<ContextWaiver>,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ContextWaiver {
        trust: String,
        id: String,
        obligation: String,
    }
}

use context_dtos::*;

/// Identifies a declared context record shape for exact output budgeting.
#[derive(Clone, Copy)]
pub enum ContextProjectionSection {
    /// Authored authority and embedded entity.
    Authority,
    /// Untrusted product path description.
    ProductData,
    /// Declared or considered evidence.
    Evidence,
    /// Checked contributing waiver.
    Waivers,
}

impl ContextProjectionSection {
    /// Projects context records before their encoded bytes are charged.
    pub fn projector(self) -> ProjectionResult<impl Fn(Value) -> ProjectionResult<Value>> {
        let schema = match self {
            Self::Authority => serde_json::to_value(schema_for!(ContextAuthorityRecord))?,
            Self::ProductData => serde_json::to_value(schema_for!(ContextProductRecord))?,
            Self::Evidence => serde_json::to_value(schema_for!(ContextEvidenceRecord))?,
            Self::Waivers => serde_json::to_value(schema_for!(ContextWaiver))?,
        };
        Ok(move |mut record| {
            normalize(&mut record, &schema, &schema)?;
            Ok(record)
        })
    }
}

/// Generates the closed v2 result schema for each public CLI result projection.
pub fn command_result_schema_v2() -> Result<Value, Box<dyn Error>> {
    let mut definitions = Map::new();
    let mut variants = Vec::new();
    for &(command, factory) in COMMAND_SCHEMAS {
        let mut schema = factory()?;
        let context = schema["properties"]["context"]["$ref"]
            .as_str()
            .and_then(|reference| reference.strip_prefix('#'))
            .ok_or("command result context schema is missing")?
            .to_owned();
        schema
            .pointer_mut(&format!("{context}/properties/evaluated_at"))
            .ok_or("command result time schema is missing")?
            .clone_from(CanonicalInstant::json_schema(&mut SchemaGenerator::default()).as_value());
        let root = schema
            .as_object_mut()
            .ok_or("invalid command result shape")?;
        root.remove("$schema");
        let properties = root
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .ok_or("missing command properties")?;
        let payload = properties
            .remove("result")
            .ok_or("missing command payload")?;
        properties.insert("command".into(), json!({"const": command, "type":"string"}));
        properties.insert(
            "schema".into(),
            json!({"const": COMMAND_RESULT_SCHEMA_V2.to_string(), "type":"string"}),
        );
        properties.insert(
            "result".into(),
            json!({"allOf":[payload, {"type":"object","properties":{"kind":{"const":command}},"required":["kind"]}]}),
        );
        rewrite_schema(&mut schema)?;
        let branch_definitions = schema
            .as_object_mut()
            .and_then(|branch| branch.remove("$defs"))
            .ok_or("missing command result definitions")?;
        let Value::Object(branch_definitions) = branch_definitions else {
            return Err("invalid command result definitions".into());
        };
        for (name, definition) in branch_definitions {
            if let Some(previous) = definitions.get(&name) {
                if previous != &definition {
                    return Err(
                        format!("conflicting command result schema definition {name}").into(),
                    );
                }
            } else {
                definitions.insert(name, definition);
            }
        }
        variants.push(schema);
    }
    Ok(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "$id":COMMAND_RESULT_SCHEMA_V2.to_string(),
        "title":"CommandResultV2",
        "$defs":definitions,
        "oneOf":variants,
    }))
}

fn rewrite_schema(schema: &mut Value) -> Result<(), serde_json::Error> {
    if is_original_document(schema) {
        return Ok(());
    }
    let Some(node) = schema.as_object_mut() else {
        return Ok(());
    };
    if node.get("format").and_then(Value::as_str) == Some("uint64") {
        let min = node.get("minimum").and_then(Value::as_u64).unwrap_or(0);
        let max = node
            .get("maximum")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        *schema = serde_json::to_value(bounded_unsigned_schema(min, max))?;
        return Ok(());
    }
    if node.get("format").and_then(Value::as_str) == Some("int64") {
        *schema = serde_json::to_value(WireInt::json_schema(&mut SchemaGenerator::default()))?;
        return Ok(());
    }
    let required = required_properties(node);
    for key in ["properties", "$defs", "patternProperties"] {
        if let Some(fields) = node.get_mut(key).and_then(Value::as_object_mut) {
            for (name, field) in fields {
                let optional = key == "properties" && !required.contains(name.as_str());
                rewrite_schema(field)?;
                if optional {
                    *field = json!({"allOf":[field.take(),{"not":{"type":"null"}}]});
                }
            }
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(item) = node.get_mut(key) {
            rewrite_schema(item)?;
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(options) = node.get_mut(key).and_then(Value::as_array_mut) {
            for option in options {
                rewrite_schema(option)?;
            }
        }
    }
    Ok(())
}

fn required_properties(node: &Map<String, Value>) -> BTreeSet<String> {
    node.get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

pub(crate) fn project_public_result(
    mut value: Value,
    identity: CommandIdentity,
) -> Result<Value, Box<dyn Error>> {
    let name = serde_json::to_value(identity)?;
    let entry = COMMAND_SCHEMAS
        .iter()
        .find(|(command, _)| Some(*command) == name.as_str())
        .ok_or("no public result schema for command")?;
    let schema = (entry.1)()?;
    if identity == CommandIdentity::Context {
        let capture = &mut value["result"]["authority"]["capture"];
        *capture = project_context_capture_v2(capture.take())?;
    }
    normalize(&mut value, &schema, &schema)?;
    value["schema"] = Value::String(COMMAND_RESULT_SCHEMA_V2.to_string());
    if let Some(time) = value["context"]["evaluated_at"].as_str() {
        let instant: eqm_domain::UtcInstantV2 = time.parse()?;
        value["context"]["evaluated_at"] = Value::String(instant.to_string());
    }
    Ok(value)
}

/// Projects shared context and explain capture metadata without changing its identity.
pub fn project_context_capture_v2(mut capture: Value) -> Result<Value, Box<dyn Error>> {
    let profiles = capture["profiles"]
        .as_array_mut()
        .ok_or("context capture profiles")?;
    for profile in profiles {
        let values = profile["values"]
            .as_object_mut()
            .ok_or("context capture values")?;
        for dimension in values.values_mut() {
            let projection = match dimension {
                Value::Null => ContextDimensionValue::Unknown,
                Value::String(value) => ContextDimensionValue::Known {
                    value: value.clone(),
                },
                _ => return Err("invalid context capture dimension".into()),
            };
            *dimension = serde_json::to_value(projection)?;
        }
    }
    let schema = serde_json::to_value(schema_for!(ContextCapture))?;
    normalize(&mut capture, &schema, &schema)?;
    Ok(capture)
}

/// Projects the exact obligation shown by both context and explain.
pub fn project_obligation_v2(obligation: &crate::ObligationDto) -> Result<Value, Box<dyn Error>> {
    let mut value = serde_json::to_value(obligation)?;
    let schema = serde_json::to_value(schema_for!(crate::ObligationDto))?;
    normalize(&mut value, &schema, &schema)?;
    Ok(value)
}

fn normalize(value: &mut Value, shape: &Value, root: &Value) -> Result<(), Box<dyn Error>> {
    let shape = resolved_shape(value, shape, root);
    if is_original_document(shape) {
        return Ok(());
    }
    if let Some(map) = value.as_object_mut()
        && let Some(node) = shape.as_object()
        && (node.contains_key("properties") || node.contains_key("additionalProperties"))
    {
        let required = required_properties(node);
        map.retain(|key, value| !value.is_null() || required.contains(key));
        for (key, value) in map {
            if let Some(field) = node
                .get("properties")
                .and_then(|properties| properties.get(key))
                .or_else(|| node.get("additionalProperties"))
            {
                normalize(value, field, root)?;
            }
        }
    } else if let Some(items) = value.as_array_mut()
        && let Some(item_shape) = shape.get("items")
    {
        for item in &mut *items {
            normalize(item, item_shape, root)?;
        }
        if shape["uniqueItems"] == true {
            let mut ordered = std::mem::take(items)
                .into_iter()
                .map(|item| Ok((canonical_member_bytes(&item)?, item)))
                .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
            ordered.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            if ordered.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return Err("duplicate canonical command result set member".into());
            }
            items.extend(ordered.into_iter().map(|(_, item)| item));
        }
    } else {
        match shape["format"].as_str() {
            Some("uint64") if let Some(number) = value.as_u64() => {
                *value = serde_json::to_value(WireUint::new(number))?;
            }
            Some("int64") if let Some(number) = value.as_i64() => {
                *value = serde_json::to_value(WireInt::new(number))?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn is_original_document(shape: &Value) -> bool {
    shape["$id"].as_str().is_some_and(|id| {
        id == INVENTORY_SCHEMA.to_string() || id == ATTESTATION_SCHEMA.to_string()
    })
}

fn resolved_shape<'a>(value: &Value, shape: &'a Value, root: &'a Value) -> &'a Value {
    if let Some(path) = shape["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix('#'))
        && let Some(target) = root.pointer(path)
    {
        return resolved_shape(value, target, root);
    }
    if let Some(options) = shape["anyOf"]
        .as_array()
        .or_else(|| shape["oneOf"].as_array())
        && let Some(option) = options.iter().find(|option| {
            let candidate = resolved_shape(value, option, root);
            candidate["type"] != "null"
                && candidate["required"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .all(|name| value.get(name).is_some())
                && candidate["properties"]["kind"]["const"]
                    .as_str()
                    .is_none_or(|kind| value["kind"] == kind)
                && candidate["properties"]["status"]["const"]
                    .as_str()
                    .is_none_or(|status| value["status"] == status)
                && candidate["properties"]["signed"]["const"]
                    .as_bool()
                    .is_none_or(|signed| value["signed"] == signed)
                && candidate["properties"]["predicateType"]["const"]
                    .as_str()
                    .is_none_or(|predicate_type| value["predicateType"] == predicate_type)
        })
    {
        return resolved_shape(value, option, root);
    }
    shape
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EvaluationModeDto, FacetStatusDto, FindingDto, InvocationContextDto, ResultStatusDto,
    };
    use std::collections::BTreeMap;

    #[test]
    fn projected_reports_bind_the_command_and_canonical_wire_values() -> Result<(), Box<dyn Error>>
    {
        let time = "2026-08-07T12:00:00Z".parse()?;
        let result = CheckResultDto {
            kind: CommandIdentity::Check,
            status: ResultStatusDto::Error,
            obligation_counts: BTreeMap::from([(FacetStatusDto::Missing, u64::MAX)]),
            findings: BTreeSet::from([
                FindingDto {
                    diagnostic_code: "EQM-E0500".into(),
                    obligation: None,
                    status: FacetStatusDto::Failed,
                    evidence: Some("z".into()),
                    waiver: None,
                },
                FindingDto {
                    diagnostic_code: "EQM-E0500".into(),
                    obligation: None,
                    status: FacetStatusDto::Missing,
                    evidence: Some("a".into()),
                    waiver: None,
                },
            ]),
        };
        let envelope = ReportEnvelope::new(
            CommandIdentity::Check,
            None,
            InvocationContextDto::<(), ()>::new(
                EvaluationModeDto::Development,
                Vec::new(),
                None,
                None,
                false,
                time,
            )?,
            Some(result),
            Vec::new(),
        )?;
        let mut report: Value =
            serde_json::from_slice(&envelope.to_public_json(crate::MAX_REPORT_JSON_BYTES)?)?;
        assert_eq!(
            report["result"]["obligation_counts"]["missing"],
            u64::MAX.to_string()
        );
        assert!(report["context"].get("baseline").is_none());
        assert_eq!(report["result"]["findings"][0]["evidence"], "a");
        assert!(report["result"]["findings"][0].get("waiver").is_none());
        let validator = jsonschema::draft202012::new(&command_result_schema_v2()?)?;
        assert!(validator.is_valid(&report));
        report["context"]["baseline"] = Value::Null;
        assert!(!validator.is_valid(&report));
        report["context"]
            .as_object_mut()
            .ok_or("context")?
            .remove("baseline");
        report["command"] = json!("fmt");
        assert!(!validator.is_valid(&report));
        Ok(())
    }

    #[test]
    fn context_capture_projects_unknown_values_and_wide_revisions() -> Result<(), Box<dyn Error>> {
        let report = json!({
            "schema":crate::RESULT_SCHEMA.to_string(),
            "tool_version":eqm_domain::ToolVersion::CURRENT.as_str(),
            "command":"context",
            "workspace_digest":null,
            "context":{"mode":"development","profiles":[],"subject":null,"baseline":null,
                "offline":false,"evaluated_at":"2026-08-07T12:00:00Z"},
            "result":{"kind":"context","unit":"account.signup","target":null,
                "authority":{"trust":"procedural_authority","records":[],"capture":{
                    "identity":"capture","policy":"policy.signup@1","evaluated_at":"2026-08-07T12:00:00Z",
                    "scenarios":{},"profiles":[{"profile":"audience.default","revision":u64::MAX,
                        "values":{"region":null,"cohort":"default"}}]}},
                "product_data":{"trust":"untrusted_product_data","records":[{
                    "trust":"untrusted_product_path","target":"android","role":"view","path":"apps/signup",
                    "symbol":null}]},
                "obligations":[],"evidence":{"trust":"labeled_evidence","records":[]},
                "findings":[],"waivers":{"trust":"checked_waiver_decisions",
                    "authority":"unavailable_in_development_capture","records":[]},
                "truncated":false,"omitted_bytes":0},
            "diagnostics":[]
        });
        let mut projected = project_public_result(report, CommandIdentity::Context)?;
        let profile = &projected["result"]["authority"]["capture"]["profiles"][0];
        assert_eq!(profile["revision"], u64::MAX.to_string());
        assert_eq!(profile["values"]["region"], json!({"state":"unknown"}));
        assert_eq!(
            profile["values"]["cohort"],
            json!({"state":"known","value":"default"})
        );
        assert!(
            projected["result"]["product_data"]["records"][0]
                .get("symbol")
                .is_none()
        );
        let validator = jsonschema::draft202012::new(&command_result_schema_v2()?)?;
        assert!(validator.is_valid(&projected));
        projected["result"]["product_data"] = json!({"records":[]});
        assert!(!validator.is_valid(&projected));
        Ok(())
    }
}
