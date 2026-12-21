//! Versioned machine reports for command failures that prevent normal output.
#![allow(missing_docs)]

use crate::schema_graph_v2::{RepoPathText, Sha256Text};
use crate::v2::deserialize_present;
use crate::{
    COMMAND_FAILURE_SCHEMA_V2, CanonicalSet, CommandIdentity, MAX_REPORT_JSON_BYTES, ToolVersionDto,
};
use eqm_domain::{RepoPath, Sha256Digest};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use std::error::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandFailureSchemaV2;

impl Serialize for CommandFailureSchemaV2 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&COMMAND_FAILURE_SCHEMA_V2.to_string())
    }
}

impl<'de> Deserialize<'de> for CommandFailureSchemaV2 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if String::deserialize(deserializer)? == COMMAND_FAILURE_SCHEMA_V2.to_string() {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(
                "unsupported command failure schema",
            ))
        }
    }
}

impl JsonSchema for CommandFailureSchemaV2 {
    fn schema_name() -> Cow<'static, str> {
        "CommandFailureSchemaV2".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type":"string","const":COMMAND_FAILURE_SCHEMA_V2.to_string()})
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandFailureOutcomeV2 {
    Error,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandFailureCode {
    InvalidRequest,
    InvalidAuthority,
    UnavailableWorkspace,
    UnavailableCapability,
    AcquisitionFailed,
    MalformedEvidence,
    VerificationRejected,
    ResourceLimit,
    StorageFailure,
    Cancelled,
    OutputFailed,
    InternalFailure,
}

impl CommandFailureCode {
    /// Returns the public message without including input or internal causes.
    #[must_use]
    pub const fn safe_message(self) -> &'static str {
        match self {
            Self::InvalidRequest => "Correct the command or its arguments and try again.",
            Self::InvalidAuthority => {
                "The request lacks valid workspace or independently approved authority."
            }
            Self::UnavailableWorkspace => "The selected workspace or an input is unavailable.",
            Self::UnavailableCapability => {
                "The selected operation needs an unavailable capability."
            }
            Self::AcquisitionFailed => "The authorized acquisition could not complete.",
            Self::MalformedEvidence => {
                "The returned evidence is invalid for the requested acquisition."
            }
            Self::VerificationRejected => "Independent verification could not accept the material.",
            Self::ResourceLimit => "The complete operation exceeds a configured resource limit.",
            Self::StorageFailure => "Required storage could not be read or committed.",
            Self::Cancelled => "The operation was cancelled.",
            Self::OutputFailed => "Command output could not be delivered to the requested sink.",
            Self::InternalFailure => "The command could not complete.",
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFailureReportV2Dto {
    pub schema: CommandFailureSchemaV2,
    #[schemars(schema_with = "tool_version_schema")]
    pub tool_version: ToolVersionDto,
    pub command: CommandIdentity,
    pub outcome: CommandFailureOutcomeV2,
    pub error: CommandFailureV2Dto,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFailureV2Dto {
    pub code: CommandFailureCode,
    #[schemars(schema_with = "exit_code_schema")]
    pub exit_code: u8,
    #[schemars(length(min = 1, max = 4096))]
    pub message: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "RepoPathText")]
    pub source: Option<String>,
    #[schemars(with = "CanonicalSet<Sha256Text>")]
    pub committed_evidence: CanonicalSet<String>,
}

impl CommandFailureReportV2Dto {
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
        if !matches!(self.error.exit_code, 2 | 5 | 6 | 7 | 130)
            || self.error.message.is_empty()
            || self.error.message.chars().count() > 4096
            || self.error.message.chars().any(char::is_control)
        {
            return Err("invalid command failure report".into());
        }
        if let Some(source) = &self.error.source {
            RepoPath::new(source.as_str())?;
        }
        for digest in self.error.committed_evidence.iter() {
            digest.parse::<Sha256Digest>()?;
        }
        Ok(())
    }
}

fn tool_version_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"string","const":eqm_domain::ToolVersion::CURRENT.as_str()})
}

fn exit_code_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type":"integer","enum":[2,5,6,7,130]})
}
