//! Published JSON-RPC error shape for the MCP adapter.

use crate::schema_graph_v2::{RepoPathText, Sha256Text};
use crate::{CommandFailureCode, CommandIdentity};
use eqm_domain::{RepoPath, SchemaKind, SchemaUri, Sha256Digest};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

/// Exact schema for MCP error replies.
pub const MCP_ERROR_SCHEMA: SchemaUri = SchemaUri::new(SchemaKind::McpError);

/// The maximum admitted UTF-8 byte count for a string request ID.
pub const MCP_MAX_ID_BYTES: usize = 128;

/// Exact JSON-RPC wire version used by MCP.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub enum McpJsonRpcVersion {
    /// JSON-RPC 2.0.
    #[serde(rename = "2.0")]
    V2,
}

/// A JSON-RPC failure response with safe EQM diagnostic data.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpErrorResponseDto {
    /// JSON-RPC envelope version.
    pub jsonrpc: McpJsonRpcVersion,
    /// Validated request ID or null when the request ID was unavailable.
    #[serde(deserialize_with = "decode_id")]
    #[schemars(schema_with = "request_id")]
    pub id: Value,
    /// Transport error and corresponding diagnostic.
    pub error: McpResponseErrorDto,
}

/// The JSON-RPC error object.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpResponseErrorDto {
    /// JSON-RPC error code.
    pub code: i64,
    /// Brief safe description of the failure.
    pub message: String,
    /// EQM's stable failure classification and available request context.
    pub data: McpFailureDataDto,
}

/// Failure details shared with the command diagnostics.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpFailureDataDto {
    /// Stable EQM command failure code.
    pub code: CommandFailureCode,
    /// Command corresponding to the resource or tool, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandIdentity>,
    /// Exact captured workspace identity.
    #[serde(
        default,
        deserialize_with = "decode_workspace",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<Sha256Text>")]
    pub workspace_digest: Option<String>,
    /// Validated repository-relative source, when available.
    #[serde(
        default,
        deserialize_with = "decode_source",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<RepoPathText>")]
    pub source: Option<String>,
}

fn request_id(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf":[
        {"type":"null"},
        {"type":"number"},
        {
            "type":"string",
            "maxLength":MCP_MAX_ID_BYTES,
            "x-eqm-maxUtf8Bytes":MCP_MAX_ID_BYTES,
            "description":"MCP also admits at most 128 UTF-8 bytes in a string request ID."
        }
    ]})
}

fn decode_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Value, D::Error> {
    let value = Value::deserialize(deserializer)?;
    if value.is_null()
        || value.is_number()
        || value
            .as_str()
            .is_some_and(|id| id.len() <= MCP_MAX_ID_BYTES)
    {
        return Ok(value);
    }
    Err(de::Error::custom("invalid MCP error request ID"))
}

fn decode_workspace<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    if value
        .as_ref()
        .is_some_and(|digest| digest.parse::<Sha256Digest>().is_err())
    {
        return Err(de::Error::custom("invalid MCP error workspace digest"));
    }
    Ok(value)
}

fn decode_source<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    if value
        .as_ref()
        .is_some_and(|path| RepoPath::new(path).is_err())
    {
        return Err(de::Error::custom("invalid MCP error source path"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_decoder_requires_safe_context_and_a_valid_request_identity() {
        let fixture = json!({
            "jsonrpc":"2.0", "id":"request-1",
            "error":{"code":-32602,"message":"invalid request","data":{"code":"invalid_request"}}
        });
        assert!(serde_json::from_value::<McpErrorResponseDto>(fixture.clone()).is_ok());
        for id in [json!({}), json!(true), json!("é".repeat(MCP_MAX_ID_BYTES))] {
            let mut malformed = fixture.clone();
            malformed["id"] = id;
            assert!(serde_json::from_value::<McpErrorResponseDto>(malformed).is_err());
        }
        for (field, value) in [
            ("workspace_digest", "invalid-digest"),
            ("source", "/fixture/absolute-source"),
            ("source", "../fixture/relative-escape"),
        ] {
            let mut malformed = fixture.clone();
            malformed["error"]["data"][field] = json!(value);
            assert!(serde_json::from_value::<McpErrorResponseDto>(malformed).is_err());
        }
    }
}
