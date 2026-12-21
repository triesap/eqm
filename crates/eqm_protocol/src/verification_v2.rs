//! Versioned results for completed or cancelled verification acquisition.
#![allow(missing_docs)]

use crate::schema_graph_v2::Sha256Text;
use crate::v2::{CanonicalInstant, deserialize_present};
use crate::{
    CanonicalSet, DiagnosticDto, MAX_REPORT_JSON_BYTES, ToolVersionDto,
    VERIFICATION_RESULT_SCHEMA_V2, WireUint,
};
use eqm_domain::{BindingId, EvidenceSpecId, Sha256Digest, TargetId};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerificationSchemaV2;

impl Serialize for VerificationSchemaV2 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&VERIFICATION_RESULT_SCHEMA_V2.to_string())
    }
}

impl<'de> Deserialize<'de> for VerificationSchemaV2 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if String::deserialize(deserializer)? == VERIFICATION_RESULT_SCHEMA_V2.to_string() {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(
                "unsupported verification result schema",
            ))
        }
    }
}

impl JsonSchema for VerificationSchemaV2 {
    fn schema_name() -> Cow<'static, str> {
        "VerificationSchemaV2".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type":"string","const":VERIFICATION_RESULT_SCHEMA_V2.to_string()})
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyExecutionCommand {
    Verify,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyExecutionReportV2Dto {
    pub schema: VerificationSchemaV2,
    #[schemars(schema_with = "tool_version_schema")]
    pub tool_version: ToolVersionDto,
    pub command: VerifyExecutionCommand,
    #[schemars(with = "Sha256Text")]
    pub workspace_digest: String,
    pub context: VerifyExecutionContextV2Dto,
    pub result: VerifyExecutionResultV2Dto,
    pub diagnostics: Vec<DiagnosticDto>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyExecutionContextV2Dto {
    pub offline: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "CanonicalInstant")]
    pub evaluated_at: Option<CanonicalInstant>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyExecutionResultV2Dto {
    pub selection: CanonicalSet<String>,
    #[schemars(with = "CanonicalSet<Sha256Text>")]
    pub evidence_results: CanonicalSet<String>,
    pub acquisition: VerifyAcquisitionDto,
    pub conformance: VerifyConformanceDto,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyAcquisitionDto {
    pub selected: WireUint,
    pub published: WireUint,
    pub cancelled: bool,
    pub outcomes: BTreeMap<VerifyAttemptOutcomeDto, WireUint>,
}

#[derive(
    Clone, Copy, Debug, Deserialize, JsonSchema, Eq, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum VerifyAttemptOutcomeDto {
    Passed,
    Failed,
    Missing,
    Unknown,
    Unstable,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyConformanceDto {
    pub status: VerifyConformanceStatusDto,
    pub targets: BTreeMap<String, VerifyTargetConformanceDto>,
}

impl VerifyConformanceDto {
    pub fn evaluated(targets: BTreeMap<String, VerifyTargetConformanceDto>) -> Self {
        let status = Self::aggregate(&targets);
        Self { status, targets }
    }

    fn aggregate(
        targets: &BTreeMap<String, VerifyTargetConformanceDto>,
    ) -> VerifyConformanceStatusDto {
        if targets.is_empty() {
            VerifyConformanceStatusDto::NotEvaluated
        } else if targets
            .values()
            .any(|status| *status == VerifyTargetConformanceDto::Nonconformant)
        {
            VerifyConformanceStatusDto::Nonconformant
        } else if targets
            .values()
            .any(|status| *status == VerifyTargetConformanceDto::ConditionallyConformant)
        {
            VerifyConformanceStatusDto::ConditionallyConformant
        } else {
            VerifyConformanceStatusDto::Conformant
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyTargetConformanceDto {
    Conformant,
    ConditionallyConformant,
    Nonconformant,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyConformanceStatusDto {
    Conformant,
    ConditionallyConformant,
    Nonconformant,
    NotEvaluated,
    Unavailable,
}

fn tool_version_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"string","const":eqm_domain::ToolVersion::CURRENT.as_str()})
}

impl VerifyExecutionReportV2Dto {
    pub fn from_json(bytes: &[u8]) -> Result<Self, Box<dyn Error>> {
        let report: Self = crate::strict_from_slice_limited(bytes, MAX_REPORT_JSON_BYTES)?;
        report.validate()?;
        Ok(report)
    }

    pub fn to_json(&self) -> Result<Vec<u8>, Box<dyn Error>> {
        self.validate()?;
        Ok(crate::to_bounded_json(self, MAX_REPORT_JSON_BYTES)?)
    }

    fn validate(&self) -> Result<(), Box<dyn Error>> {
        self.workspace_digest.parse::<Sha256Digest>()?;
        for item in self.result.selection.iter() {
            let (binding, spec) = item
                .split_once(':')
                .ok_or("invalid verification selection")?;
            binding.parse::<BindingId>()?;
            spec.parse::<EvidenceSpecId>()?;
        }
        for digest in self.result.evidence_results.iter() {
            digest.parse::<Sha256Digest>()?;
        }
        for target in self.result.conformance.targets.keys() {
            target.parse::<TargetId>()?;
        }
        let acquisition = &self.result.acquisition;
        let total = acquisition
            .outcomes
            .values()
            .try_fold(0_u64, |sum, count| {
                sum.checked_add(count.get())
                    .ok_or("verification outcome count overflow")
            })?;
        if acquisition.selected.get() != u64::try_from(self.result.selection.len())?
            || acquisition.selected.get() == 0
            || acquisition.published.get() > acquisition.selected.get()
            || (!acquisition.cancelled && acquisition.published != acquisition.selected)
            || acquisition.published.get() != total
            || acquisition.outcomes.values().any(|count| count.get() == 0)
            || u64::try_from(self.result.evidence_results.len())? > total
            || self.result.evidence_results.is_empty() != (total == 0)
        {
            return Err("inconsistent verification acquisition counts".into());
        }
        let conformance = &self.result.conformance;
        let consistent = match conformance.status {
            VerifyConformanceStatusDto::Unavailable => {
                conformance.targets.is_empty() && self.context.evaluated_at.is_none()
            }
            VerifyConformanceStatusDto::NotEvaluated => conformance.targets.is_empty(),
            status => {
                self.context.evaluated_at.is_some()
                    && status == VerifyConformanceDto::aggregate(&conformance.targets)
            }
        };
        if !consistent
            || (acquisition.cancelled
                && (conformance.status != VerifyConformanceStatusDto::NotEvaluated
                    || self.context.evaluated_at.is_some()))
        {
            return Err("inconsistent verification policy assessment".into());
        }
        Ok(())
    }
}
