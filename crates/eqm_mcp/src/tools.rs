//! Closed read-only tool schemas and delegation boundary.

use eqm_application::query::{CONTEXT_BYTE_BUDGET_RANGE, CONTEXT_DEPTH_RANGE};
use eqm_domain::{RepoPath, TargetId, UnitId};
use eqm_protocol::{CommandFailureCode, CommandIdentity, RESULT_SCHEMA};
use eqm_runner::CancellationToken;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Closed read-only MCP tool identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ReadTool {
    /// Bounded unit context.
    Context,
    /// Complete matrix query.
    Matrix,
    /// Conservative affected analysis.
    Affected,
    /// Non-executing conformance check.
    Check,
    /// Diagnostic registry explanation.
    Explain,
}

impl ReadTool {
    /// Returns the exact public MCP tool name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Context => "eqm_context",
            Self::Matrix => "eqm_matrix",
            Self::Affected => "eqm_affected",
            Self::Check => "eqm_check",
            Self::Explain => "eqm_explain",
        }
    }

    pub(super) const fn command(self) -> CommandIdentity {
        match self {
            Self::Context => CommandIdentity::Context,
            Self::Matrix => CommandIdentity::Matrix,
            Self::Affected => CommandIdentity::Affected,
            Self::Check => CommandIdentity::Check,
            Self::Explain => CommandIdentity::Explain,
        }
    }
}

/// Adapter for shared snapshot queries and separately authorized verification.
pub trait McpReadToolHandler {
    /// Invokes one already validated read-only tool.
    fn invoke(&self, tool: ReadTool, input: &Value) -> Result<Value, McpToolError>;

    /// Invokes a read tool with the session's cooperative cancellation signal.
    fn invoke_cancellable(
        &self,
        tool: ReadTool,
        input: &Value,
        cancellation: &CancellationToken,
    ) -> Result<Value, McpToolError> {
        require_active(cancellation)?;
        self.invoke(tool, input)
    }

    /// Returns a preview for an admitted verification request.
    fn invoke_verify(&self, _input: &Value) -> Result<Value, McpToolError> {
        Err(McpToolError::Invocation)
    }

    /// Previews verification with the session's cooperative cancellation signal.
    fn invoke_verify_cancellable(
        &self,
        input: &Value,
        cancellation: &CancellationToken,
    ) -> Result<Value, McpToolError> {
        require_active(cancellation)?;
        self.invoke_verify(input)
    }
}

/// Structured authoritative tool result.
#[derive(Clone, Debug, PartialEq)]
pub struct McpToolResult {
    /// Common EQM result envelope.
    pub structured_content: Value,
}

/// Returns closed JSON Schemas for every read-only v1 tool.
#[must_use]
pub fn read_tool_schemas() -> BTreeMap<&'static str, Value> {
    [
        (
            ReadTool::Context,
            schema(&["unit"], &["unit", "target", "max_bytes", "max_depth"]),
        ),
        (
            ReadTool::Matrix,
            schema(&["kind"], &["kind", "unit", "target"]),
        ),
        (
            ReadTool::Affected,
            schema(&["baseline"], &["baseline", "paths"]),
        ),
        (ReadTool::Check, schema(&[], &["units", "targets"])),
        (ReadTool::Explain, schema(&["code"], &["code"])),
    ]
    .into_iter()
    .map(|(tool, schema)| (tool.name(), schema))
    .collect()
}

/// Returns the closed schema for the separately authorized verification preview.
#[must_use]
pub fn verify_tool_schema() -> Value {
    schema(&["dry_run"], &["unit", "target", "dry_run"])
}

/// Invokes a verify request admitted and audited by the server.
pub(super) fn call_verify_tool(
    handler: &impl McpReadToolHandler,
    input: &Value,
    cancellation: &CancellationToken,
) -> Result<McpToolResult, McpToolError> {
    require_active(cancellation)?;
    let structured_content = handler.invoke_verify_cancellable(input, cancellation)?;
    require_active(cancellation)?;
    validate_command_envelope("verify", &structured_content)?;
    Ok(McpToolResult { structured_content })
}

/// Validates a closed input, delegates to the shared read adapter, and checks its envelope.
pub fn call_read_tool(
    handler: &impl McpReadToolHandler,
    name: &str,
    input: &Value,
) -> Result<McpToolResult, McpToolError> {
    call_read_tool_cancellable(handler, name, input, &CancellationToken::default())
}

pub(super) fn call_read_tool_cancellable(
    handler: &impl McpReadToolHandler,
    name: &str,
    input: &Value,
    cancellation: &CancellationToken,
) -> Result<McpToolResult, McpToolError> {
    require_active(cancellation)?;
    let tool = parse_tool(name)?;
    validate_input(tool, input)?;
    let structured_content = handler.invoke_cancellable(tool, input, cancellation)?;
    require_active(cancellation)?;
    validate_envelope(tool, &structured_content)?;
    Ok(McpToolResult { structured_content })
}

fn require_active(cancellation: &CancellationToken) -> Result<(), McpToolError> {
    if cancellation.is_cancelled() {
        return Err(McpToolError::Cancelled);
    }
    Ok(())
}

pub(super) fn parse_tool(name: &str) -> Result<ReadTool, McpToolError> {
    [
        ReadTool::Context,
        ReadTool::Matrix,
        ReadTool::Affected,
        ReadTool::Check,
        ReadTool::Explain,
    ]
    .into_iter()
    .find(|tool| tool.name() == name)
    .ok_or(McpToolError::UnknownTool)
}

fn validate_input(tool: ReadTool, input: &Value) -> Result<(), McpToolError> {
    let object = input.as_object().ok_or(McpToolError::InvalidInput)?;
    let (required, allowed): (&[&str], &[&str]) = match tool {
        ReadTool::Context => (&["unit"], &["unit", "target", "max_bytes", "max_depth"]),
        ReadTool::Matrix => (&["kind"], &["kind", "unit", "target"]),
        ReadTool::Affected => (&["baseline"], &["baseline", "paths"]),
        ReadTool::Check => (&[], &["units", "targets"]),
        ReadTool::Explain => (&["code"], &["code"]),
    };
    if object.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|key| !object.contains_key(*key))
    {
        return Err(McpToolError::InvalidInput);
    }
    for (key, value) in object {
        let valid = match key.as_str() {
            "max_bytes" => value
                .as_u64()
                .is_some_and(|value| CONTEXT_BYTE_BUDGET_RANGE.contains(&value)),
            "max_depth" => value
                .as_u64()
                .is_some_and(|value| CONTEXT_DEPTH_RANGE.contains(&value)),
            "paths" | "units" | "targets" => value
                .as_array()
                .is_some_and(|values| values.iter().all(Value::is_string)),
            _ => value.as_str().is_some_and(|value| !value.is_empty()),
        };
        if !valid {
            return Err(McpToolError::InvalidInput);
        }
    }
    Ok(())
}

pub(super) fn validate_verify_input(input: &Value) -> Result<(), McpToolError> {
    let object = input.as_object().ok_or(McpToolError::InvalidInput)?;
    if object.get("dry_run").and_then(Value::as_bool) != Some(true) {
        return Err(McpToolError::InvalidInput);
    }
    for (key, value) in object {
        let valid = match key.as_str() {
            "dry_run" => true,
            "unit" => value
                .as_str()
                .is_some_and(|value| UnitId::new(value).is_ok()),
            "target" => value
                .as_str()
                .is_some_and(|value| TargetId::new(value).is_ok()),
            _ => false,
        };
        if !valid {
            return Err(McpToolError::InvalidInput);
        }
    }
    Ok(())
}

fn validate_envelope(tool: ReadTool, value: &Value) -> Result<(), McpToolError> {
    let command = match tool {
        ReadTool::Context => "context",
        ReadTool::Matrix => "matrix",
        ReadTool::Affected => "affected",
        ReadTool::Check => "check",
        ReadTool::Explain => "explain",
    };
    validate_command_envelope(command, value)
}

fn validate_command_envelope(command: &str, value: &Value) -> Result<(), McpToolError> {
    let object = value.as_object().ok_or(McpToolError::InvalidResult)?;
    if object.get("schema").and_then(Value::as_str) != Some(&RESULT_SCHEMA.to_string())
        || object.get("command").and_then(Value::as_str) != Some(command)
        || object.get("result").is_none()
    {
        return Err(McpToolError::InvalidResult);
    }
    Ok(())
}

fn schema(required: &[&str], allowed: &[&str]) -> Value {
    let properties = allowed
        .iter()
        .map(|name| {
            let property = match *name {
                "max_bytes" => json!({"type":"integer","minimum":CONTEXT_BYTE_BUDGET_RANGE.start(),
                    "maximum":CONTEXT_BYTE_BUDGET_RANGE.end()}),
                "max_depth" => json!({"type":"integer","minimum":CONTEXT_DEPTH_RANGE.start(),
                    "maximum":CONTEXT_DEPTH_RANGE.end()}),
                "dry_run" => json!({"type":"boolean","const":true}),
                "paths" | "units" | "targets" => {
                    json!({"type":"array","items":{"type":"string"},"uniqueItems":true})
                }
                _ => json!({"type":"string","minLength":1}),
            };
            ((*name).to_owned(), property)
        })
        .collect::<Map<_, _>>();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

/// Read-tool routing, input, delegation, or output failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum McpToolError {
    /// Tool name is outside the closed read-only set.
    UnknownTool,
    /// Tool input is not a closed valid projection.
    InvalidInput,
    /// The application read operation was unavailable.
    Invocation,
    /// Delegated output is not the corresponding common result envelope.
    InvalidResult,
    /// The host canceled the active session.
    Cancelled,
    /// A shared command failure with an optional repository-relative source.
    Command {
        /// Stable category shared with CLI output.
        code: CommandFailureCode,
        /// Validated source, when the command can safely disclose one.
        source: Option<RepoPath>,
    },
}

impl Display for McpToolError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "MCP tool error: {self:?}")
    }
}
impl Error for McpToolError {}

#[cfg(test)]
mod tests {
    use super::*;

    struct Handler;
    impl McpReadToolHandler for Handler {
        fn invoke(&self, tool: ReadTool, _input: &Value) -> Result<Value, McpToolError> {
            Ok(
                json!({"schema":RESULT_SCHEMA.to_string(),"command":tool.name().trim_start_matches("eqm_"),"result":{}}),
            )
        }
    }

    #[test]
    fn schemas_are_closed_and_unknown_fields_tools_and_results_fail() {
        for schema in read_tool_schemas().values() {
            assert_eq!(schema["additionalProperties"], false);
        }
        assert!(call_read_tool(&Handler, "eqm_explain", &json!({"code":"EQM-E0300"})).is_ok());
        assert_eq!(
            call_read_tool(
                &Handler,
                "eqm_explain",
                &json!({"code":"EQM-E0300","extra":true})
            ),
            Err(McpToolError::InvalidInput)
        );
        assert_eq!(
            call_read_tool(&Handler, "eqm_unknown", &json!({})),
            Err(McpToolError::UnknownTool)
        );
        assert!(
            !read_tool_schemas()
                .keys()
                .any(|name| name.contains("waiver"))
        );
        assert_eq!(verify_tool_schema()["additionalProperties"], false);
        assert_eq!(verify_tool_schema()["required"], json!(["dry_run"]));
        assert_eq!(verify_tool_schema()["properties"]["dry_run"]["const"], true);
        assert!(validate_verify_input(&json!({"dry_run":true})).is_ok());
        assert!(validate_verify_input(&json!({})).is_err());
        assert!(validate_verify_input(&json!({"dry_run":false})).is_err());
        assert!(
            call_verify_tool(
                &Handler,
                &json!({"dry_run":true}),
                &CancellationToken::default()
            )
            .is_err()
        );
    }
}
