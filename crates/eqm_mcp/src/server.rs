//! Current-version line-framed JSON-RPC MCP stdio server.

use crate::resources::ResourceCatalog;
use crate::tools::{
    call_read_tool_cancellable, call_verify_tool, parse_tool, validate_verify_input,
};
use crate::{
    McpReadToolHandler, McpResourceError, McpResourceUri, McpToolError, PreparedMcpSession,
    ResourceTrust, list_resources, read_resource, read_tool_schemas, verify_tool_schema,
};
use eqm_domain::Sha256Digest;
use eqm_protocol::{
    BoundedJsonError, CommandFailureCode, CommandIdentity, MAX_REPORT_JSON_BYTES, MCP_MAX_ID_BYTES,
    McpErrorResponseDto, McpFailureDataDto, McpJsonRpcVersion, McpResponseErrorDto,
    parse_strict_limited, to_bounded_json,
};
use eqm_runner::CancellationToken;
use serde_json::{Map, Value, json};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io::{BufRead, Write};

/// The sole supported v1 MCP protocol revision.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
// A control character in a string ID can occupy six serialized bytes.
const MIN_RESPONSE_BYTES: usize = MCP_MAX_ID_BYTES * 6 + 512;

#[derive(Clone, Copy)]
struct ResponseBudget(usize);

impl ResponseBudget {
    fn new(bytes: usize) -> Result<Self, McpServerError> {
        if !(MIN_RESPONSE_BYTES..=MAX_REPORT_JSON_BYTES).contains(&bytes) {
            return Err(McpServerError::InvalidBudget);
        }
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Lifecycle {
    AwaitingInitialization,
    Active,
    Stopped,
}

struct Transport<'a> {
    catalog: ResourceCatalog,
    lifecycle: Lifecycle,
    verification_audit: Option<&'a mut dyn Write>,
    cancellation: CancellationToken,
}

/// Serves newline-delimited JSON-RPC without writing logs to protocol output.
pub fn serve(
    session: &PreparedMcpSession<'_>,
    handler: &impl McpReadToolHandler,
    input: impl BufRead,
    output: impl Write,
    allow_verify: bool,
    audit: Option<&mut dyn Write>,
) -> Result<(), McpServerError> {
    serve_cancellable(
        session,
        handler,
        input,
        output,
        allow_verify,
        audit,
        &CancellationToken::default(),
    )
}

/// Serves one stdio generation with cooperative host cancellation.
/// The host controls interruption of a blocked read or write on its handles.
pub fn serve_cancellable(
    session: &PreparedMcpSession<'_>,
    handler: &impl McpReadToolHandler,
    input: impl BufRead,
    output: impl Write,
    allow_verify: bool,
    audit: Option<&mut dyn Write>,
    cancellation: &CancellationToken,
) -> Result<(), McpServerError> {
    if cancellation.is_cancelled() {
        return Ok(());
    }
    let catalog = ResourceCatalog::new(list_resources(session)).map_err(|_| McpServerError::Io)?;
    let transport = Transport {
        catalog,
        lifecycle: Lifecycle::AwaitingInitialization,
        verification_audit: audit.filter(|_| allow_verify),
        cancellation: cancellation.clone(),
    };
    serve_bounded(
        session,
        handler,
        input,
        output,
        transport,
        ResponseBudget::new(MAX_REPORT_JSON_BYTES)?,
    )
}

// Stdio owns one active frame and uses response delivery as backpressure.
// It starts no tasks that could outlive an EOF, shutdown or transport error.
fn serve_bounded(
    session: &PreparedMcpSession<'_>,
    handler: &impl McpReadToolHandler,
    mut input: impl BufRead,
    mut output: impl Write,
    mut transport: Transport<'_>,
    budget: ResponseBudget,
) -> Result<(), McpServerError> {
    let mut frame = Vec::new();
    while !transport.cancellation.is_cancelled() {
        frame.clear();
        let (count, oversized) =
            read_bounded_frame(&mut input, &mut frame, &transport.cancellation)?;
        if count == 0 || transport.cancellation.is_cancelled() {
            break;
        }
        if oversized {
            write_response(
                &mut output,
                error(Value::Null, -32600, "frame exceeds v1 limit"),
                budget,
                &transport.cancellation,
            )?;
            break;
        }
        while matches!(frame.last(), Some(b'\n' | b'\r')) {
            frame.pop();
        }
        if frame.is_empty() {
            write_response(
                &mut output,
                error(Value::Null, -32700, "empty JSON-RPC frame"),
                budget,
                &transport.cancellation,
            )?;
            continue;
        }
        let request = match parse_strict_limited(&frame, MAX_FRAME_BYTES) {
            Ok(value) => value,
            Err(_) => {
                write_response(
                    &mut output,
                    error(Value::Null, -32700, "malformed JSON"),
                    budget,
                    &transport.cancellation,
                )?;
                continue;
            }
        };
        let Some(object) = request.as_object() else {
            write_response(
                &mut output,
                error(Value::Null, -32600, "request must be an object"),
                budget,
                &transport.cancellation,
            )?;
            continue;
        };
        let response = dispatch(session, handler, object, &mut transport);
        if transport.cancellation.is_cancelled() {
            break;
        }
        if object.contains_key("id") {
            write_response(
                &mut output,
                response.unwrap_or_else(|response| response),
                budget,
                &transport.cancellation,
            )?;
        }
        if transport.lifecycle == Lifecycle::Stopped {
            break;
        }
    }
    Ok(())
}

fn read_bounded_frame(
    input: &mut impl BufRead,
    frame: &mut Vec<u8>,
    cancellation: &CancellationToken,
) -> Result<(usize, bool), McpServerError> {
    while !cancellation.is_cancelled() {
        let available = input.fill_buf().map_err(|_| McpServerError::Io)?;
        if available.is_empty() {
            return Ok(if frame.len() > MAX_FRAME_BYTES {
                (frame.len(), true)
            } else {
                (0, false)
            });
        }
        let remaining = (MAX_FRAME_BYTES + 2) - frame.len();
        let available = &available[..available.len().min(remaining)];
        let consumed = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        let ended = available[..consumed].last() == Some(&b'\n');
        frame.extend_from_slice(&available[..consumed]);
        input.consume(consumed);
        if ended {
            let payload_len = frame
                .strip_suffix(b"\n")
                .and_then(|value| value.strip_suffix(b"\r").or(Some(value)))
                .map_or(frame.len(), <[u8]>::len);
            return Ok((frame.len(), payload_len > MAX_FRAME_BYTES));
        }
        if frame.len() > MAX_FRAME_BYTES + 1 {
            return Ok((frame.len(), true));
        }
    }
    Ok((0, false))
}

fn dispatch(
    session: &PreparedMcpSession<'_>,
    handler: &impl McpReadToolHandler,
    object: &Map<String, Value>,
    transport: &mut Transport<'_>,
) -> Result<Value, Value> {
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    if transport.cancellation.is_cancelled() {
        return Err(error(Value::Null, -32000, "session canceled"));
    }
    if object.get("id").is_some_and(|value| {
        !(value.is_number()
            || value
                .as_str()
                .is_some_and(|id| id.len() <= MCP_MAX_ID_BYTES))
    }) {
        return Err(error(Value::Null, -32600, "invalid JSON-RPC request ID"));
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || object.get("method").and_then(Value::as_str).is_none()
    {
        return Err(error(id, -32600, "invalid JSON-RPC request"));
    }
    let method = object["method"]
        .as_str()
        .ok_or_else(|| error(id.clone(), -32600, "invalid method"))?;
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    if method == "initialize" {
        let version = params
            .as_object()
            .and_then(|value| value.get("protocolVersion"))
            .and_then(Value::as_str);
        if version != Some(MCP_PROTOCOL_VERSION) {
            return Err(error(id, -32602, "unsupported MCP protocol version"));
        }
        transport.lifecycle = Lifecycle::Active;
        return Ok(success(
            id,
            json!({
                "protocolVersion":MCP_PROTOCOL_VERSION,
                "capabilities":{"resources":{"listChanged":false,"subscribe":false},"tools":{"listChanged":false}},
                "serverInfo":{"name":"eqm","version":env!("CARGO_PKG_VERSION")}
            }),
        ));
    }
    if transport.lifecycle != Lifecycle::Active {
        return Err(error(id, -32002, "server is not initialized"));
    }
    match method {
        "notifications/initialized" => Ok(success(id, json!({}))),
        "ping" => Ok(success(id, json!({}))),
        "eqm/shutdown" => {
            if !params.as_object().is_some_and(Map::is_empty) {
                return Err(error(id, -32602, "shutdown requires empty params"));
            }
            transport.lifecycle = Lifecycle::Stopped;
            Ok(success(id, json!({})))
        }
        "resources/list" => list_resource_page(&transport.catalog, id, &params),
        "resources/read" => {
            let uri = params
                .as_object()
                .and_then(|value| value.get("uri"))
                .and_then(Value::as_str)
                .ok_or_else(|| error(id.clone(), -32602, "resource URI required"))?;
            let uri: McpResourceUri = uri
                .parse()
                .map_err(|_| error(id.clone(), -32602, "invalid resource URI"))?;
            let resource = read_resource(session, &uri)
                .map_err(|cause| resource_error(session, id.clone(), &uri, cause))?;
            let trust = match resource.trust {
                ResourceTrust::TrustedAuthority => "eqm_authority",
                ResourceTrust::Mixed => "mixed_with_untrusted_product_data",
            };
            Ok(success(
                id,
                json!({"contents":[{"uri":resource.uri.to_string(),"mimeType":"application/json","text":resource.text,"_meta":{"eqm.dev/contentTrust":trust}}]}),
            ))
        }
        "tools/list" => {
            let mut tools = read_tool_schemas()
                .into_iter()
                .map(|(name, input_schema)| json!({"name":name,"inputSchema":input_schema}))
                .collect::<Vec<_>>();
            if !params.as_object().is_some_and(Map::is_empty) {
                return Err(error(id, -32602, "tools list requires empty params"));
            }
            if transport.verification_audit.is_some() {
                tools.push(json!({"name":"eqm_verify","inputSchema":verify_tool_schema()}));
            }
            Ok(success(id, json!({"tools":tools})))
        }
        "tools/call" => {
            let params = params
                .as_object()
                .ok_or_else(|| error(id.clone(), -32602, "tool params required"))?;
            if params
                .keys()
                .any(|key| !matches!(key.as_str(), "name" | "arguments"))
            {
                return Err(error(id, -32602, "unknown tool call field"));
            }
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| error(id.clone(), -32602, "tool name required"))?;
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = if name == "eqm_verify" {
                if id.is_null() {
                    return Err(error(id, -32601, "tool not available"));
                }
                let audit = transport.verification_audit.as_deref_mut().ok_or_else(|| {
                    command_error(
                        session,
                        id.clone(),
                        Some(CommandIdentity::Verify),
                        CommandFailureCode::InvalidAuthority,
                        None,
                        -32601,
                    )
                })?;
                validate_verify_input(&arguments).map_err(|cause| {
                    tool_error(session, id.clone(), Some(CommandIdentity::Verify), cause)
                })?;
                let audit_failure = |_| {
                    command_error(
                        session,
                        id.clone(),
                        Some(CommandIdentity::Verify),
                        CommandFailureCode::StorageFailure,
                        None,
                        -32603,
                    )
                };
                write_audit(session, audit, &arguments, "admitted").map_err(audit_failure)?;
                let result = call_verify_tool(handler, &arguments, &transport.cancellation);
                write_audit(
                    session,
                    audit,
                    &arguments,
                    if transport.cancellation.is_cancelled() {
                        "canceled"
                    } else if result.is_ok() {
                        "result_returned"
                    } else {
                        "rejected"
                    },
                )
                .map_err(audit_failure)?;
                result.map_err(|cause| {
                    tool_error(session, id.clone(), Some(CommandIdentity::Verify), cause)
                })?
            } else {
                call_read_tool_cancellable(handler, name, &arguments, &transport.cancellation)
                    .map_err(|cause| {
                        let command = parse_tool(name).ok().map(crate::ReadTool::command);
                        tool_error(session, id.clone(), command, cause)
                    })?
            };
            Ok(success(
                id,
                json!({"content":[],"structuredContent":result.structured_content,"isError":false}),
            ))
        }
        _ => Err(error(id, -32601, "method not found")),
    }
}

fn list_resource_page(
    catalog: &ResourceCatalog,
    id: Value,
    params: &Value,
) -> Result<Value, Value> {
    let params = params
        .as_object()
        .filter(|params| params.keys().all(|key| key == "cursor"))
        .ok_or_else(|| error(id.clone(), -32602, "invalid resource listing options"))?;
    let cursor = params
        .get("cursor")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| error(id.clone(), -32602, "invalid resource cursor"))
        })
        .transpose()?;
    let (page, cursor) = catalog
        .page(cursor)
        .ok_or_else(|| error(id.clone(), -32602, "invalid or stale resource cursor"))?;
    let resources: Vec<_> = page
        .iter()
        .map(|uri| {
            let uri = uri.to_string();
            json!({"uri":uri,"name":uri,"mimeType":"application/json"})
        })
        .collect();
    let mut result = json!({"resources":resources});
    if let Some(cursor) = cursor {
        result["nextCursor"] = Value::String(cursor);
    }
    Ok(success(id, result))
}

fn write_audit(
    session: &PreparedMcpSession<'_>,
    audit: &mut dyn Write,
    arguments: &Value,
    decision: &str,
) -> Result<(), McpServerError> {
    let request = serde_json::to_vec(arguments).map_err(|_| McpServerError::Protocol)?;
    let record = json!({
        "tool":"eqm_verify",
        "decision":decision,
        "request_digest":Sha256Digest::hash_content(&request).to_string(),
        "workspace_digest":session.workspace_digest().to_string()
    });
    let mut bytes = serde_json::to_vec(&record).map_err(|_| McpServerError::Protocol)?;
    bytes.push(b'\n');
    audit.write_all(&bytes).map_err(|_| McpServerError::Io)?;
    audit.flush().map_err(|_| McpServerError::Io)
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn error(id: Value, code: i64, message: &str) -> Value {
    let failure = match code {
        -32001 => CommandFailureCode::ResourceLimit,
        -32000 => CommandFailureCode::Cancelled,
        -32002 => CommandFailureCode::UnavailableCapability,
        -32603 => CommandFailureCode::InternalFailure,
        _ => CommandFailureCode::InvalidRequest,
    };
    error_with_data(
        id,
        code,
        message,
        McpFailureDataDto {
            code: failure,
            command: None,
            workspace_digest: None,
            source: None,
        },
    )
}

fn error_with_data(id: Value, code: i64, message: &str, data: McpFailureDataDto) -> Value {
    json!(McpErrorResponseDto {
        jsonrpc: McpJsonRpcVersion::V2,
        id,
        error: McpResponseErrorDto {
            code,
            message: message.into(),
            data
        },
    })
}

fn command_error(
    session: &PreparedMcpSession<'_>,
    id: Value,
    command: Option<CommandIdentity>,
    failure: CommandFailureCode,
    source: Option<String>,
    code: i64,
) -> Value {
    error_with_data(
        id,
        code,
        failure.safe_message(),
        McpFailureDataDto {
            code: failure,
            command,
            workspace_digest: Some(session.workspace_digest().to_string()),
            source,
        },
    )
}

fn tool_error(
    session: &PreparedMcpSession<'_>,
    id: Value,
    command: Option<CommandIdentity>,
    cause: McpToolError,
) -> Value {
    let (failure, source, code) = match cause {
        McpToolError::UnknownTool => (CommandFailureCode::InvalidRequest, None, -32601),
        McpToolError::InvalidInput => (CommandFailureCode::InvalidRequest, None, -32602),
        McpToolError::Cancelled => (CommandFailureCode::Cancelled, None, -32000),
        McpToolError::Invocation => (CommandFailureCode::UnavailableCapability, None, -32002),
        McpToolError::InvalidResult => (CommandFailureCode::InternalFailure, None, -32603),
        McpToolError::Command { code, source } => (
            code,
            source.map(|path| path.to_string()),
            operation_error_code(code),
        ),
    };
    command_error(session, id, command, failure, source, code)
}

fn resource_error(
    session: &PreparedMcpSession<'_>,
    id: Value,
    uri: &McpResourceUri,
    cause: McpResourceError,
) -> Value {
    let command = match uri {
        McpResourceUri::Workspace => CommandIdentity::Validate,
        McpResourceUri::Unit(_) => CommandIdentity::Show,
        McpResourceUri::Context(_) => CommandIdentity::Context,
        McpResourceUri::Findings => CommandIdentity::Check,
    };
    let failure = match cause {
        McpResourceError::InvalidUri | McpResourceError::NotFound => {
            CommandFailureCode::InvalidRequest
        }
        McpResourceError::DecisionUnavailable(code) => code,
        McpResourceError::Limit => CommandFailureCode::ResourceLimit,
        McpResourceError::Protocol => CommandFailureCode::InternalFailure,
    };
    command_error(
        session,
        id,
        Some(command),
        failure,
        None,
        operation_error_code(failure),
    )
}

fn operation_error_code(code: CommandFailureCode) -> i64 {
    match code {
        CommandFailureCode::InvalidRequest => -32602,
        CommandFailureCode::Cancelled => -32000,
        CommandFailureCode::ResourceLimit => -32001,
        CommandFailureCode::UnavailableCapability | CommandFailureCode::UnavailableWorkspace => {
            -32002
        }
        CommandFailureCode::InvalidAuthority => -32003,
        CommandFailureCode::StorageFailure => -32004,
        _ => -32603,
    }
}

fn write_response(
    output: &mut impl Write,
    response: Value,
    budget: ResponseBudget,
    cancellation: &CancellationToken,
) -> Result<(), McpServerError> {
    let limit = budget.0 - 1;
    let mut bytes = match to_bounded_json(&response, limit) {
        Ok(bytes) => bytes,
        Err(BoundedJsonError::LimitExceeded) => {
            let bounded_error = error(response["id"].clone(), -32001, "response exceeds v1 limit");
            to_bounded_json(&bounded_error, limit).map_err(|_| McpServerError::Protocol)?
        }
        Err(BoundedJsonError::Serialize(_)) => return Err(McpServerError::Protocol),
    };
    if cancellation.is_cancelled() {
        return Ok(());
    }
    bytes.push(b'\n');
    output.write_all(&bytes).map_err(|_| McpServerError::Io)?;
    output.flush().map_err(|_| McpServerError::Io)
}

/// Stdio transport or frame-construction failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McpServerError {
    /// Input or output failed.
    Io,
    /// A response could not be encoded.
    Protocol,
    /// A response budget cannot hold even the worst valid error envelope.
    InvalidBudget,
}
impl Display for McpServerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "MCP server error: {self:?}")
    }
}
impl Error for McpServerError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn unsupported_version_and_malformed_frames_fail_as_pure_json() {
        let responses = [
            error(json!(1), -32602, "unsupported MCP protocol version"),
            error(Value::Null, -32700, "malformed JSON"),
        ];
        for response in responses {
            assert!(serde_json::to_vec(&response).is_ok());
        }
    }

    #[test]
    fn bounded_reader_accepts_limit_and_stops_at_oversized_prefix() -> Result<(), McpServerError> {
        let mut input = vec![b'x'; MAX_FRAME_BYTES];
        input.push(b'\n');
        input.extend_from_slice(&vec![b'y'; MAX_FRAME_BYTES + 1]);
        input.push(b'\n');
        input.extend_from_slice(b"{}\n");
        let mut input = Cursor::new(input);
        let mut frame = Vec::new();
        let cancellation = CancellationToken::default();

        let (_, oversized) = read_bounded_frame(&mut input, &mut frame, &cancellation)?;
        assert!(!oversized);
        assert_eq!(frame.len(), MAX_FRAME_BYTES + 1);

        frame.clear();
        let (_, oversized) = read_bounded_frame(&mut input, &mut frame, &cancellation)?;
        assert!(oversized);
        assert_eq!(frame.len(), MAX_FRAME_BYTES + 2);
        assert_eq!(input.position() as usize, 2 * MAX_FRAME_BYTES + 3);

        frame.clear();
        let (_, oversized) = read_bounded_frame(&mut input, &mut frame, &cancellation)?;
        assert!(!oversized);
        assert_eq!(frame, b"{}\n");

        let mut input = Cursor::new(vec![b'z'; MAX_FRAME_BYTES + 1]);
        frame.clear();
        let (_, oversized) = read_bounded_frame(&mut input, &mut frame, &cancellation)?;
        assert!(oversized);
        Ok(())
    }

    #[test]
    fn resource_pages_cover_the_catalog_and_refuse_other_generations() -> Result<(), Box<dyn Error>>
    {
        let uris = (0..129)
            .map(|index| {
                eqm_domain::UnitId::new(format!("fixture.unit{index:03}")).map(McpResourceUri::Unit)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let catalog = ResourceCatalog::new(uris.clone()).map_err(|_| McpServerError::Io)?;
        let other = ResourceCatalog::new(uris.clone()).map_err(|_| McpServerError::Io)?;
        let mut seen = Vec::new();
        let mut params = json!({});
        let mut pages = 0;
        loop {
            let response = list_resource_page(&catalog, json!(1), &params)
                .map_err(|error| error.to_string())?;
            let page = response["result"]["resources"]
                .as_array()
                .ok_or("resource page")?;
            assert!(page.len() <= 64);
            for resource in page {
                seen.push(
                    resource["uri"]
                        .as_str()
                        .ok_or("URI")?
                        .parse::<McpResourceUri>()?,
                );
            }
            pages += 1;
            let Some(cursor) = response["result"].get("nextCursor") else {
                break;
            };
            params = json!({"cursor":cursor});
            assert_eq!(
                list_resource_page(&other, json!(1), &params)
                    .err()
                    .ok_or("stale cursor accepted")?["error"]["code"],
                -32602
            );
        }
        assert_eq!(pages, 3);
        assert_eq!(seen, uris);
        Ok(())
    }

    #[test]
    fn complete_response_limit_includes_frame_and_escaped_id() -> Result<(), Box<dyn Error>> {
        assert!(matches!(
            ResponseBudget::new(MIN_RESPONSE_BYTES - 1),
            Err(McpServerError::InvalidBudget)
        ));
        let budget = ResponseBudget::new(MIN_RESPONSE_BYTES)?;
        let id = json!("\u{0001}".repeat(MCP_MAX_ID_BYTES));
        let bounded = success(id.clone(), json!({"result":"x".repeat(MIN_RESPONSE_BYTES)}));
        let mut bytes = Vec::new();
        let cancellation = CancellationToken::default();
        write_response(&mut bytes, bounded, budget, &cancellation)?;
        assert!(bytes.len() <= MIN_RESPONSE_BYTES);
        assert_eq!(bytes.last(), Some(&b'\n'));
        let reply = parse_strict_limited(&bytes, MIN_RESPONSE_BYTES)?;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], -32001);
        assert!(reply.get("result").is_none());

        let empty = success(json!(1), json!(""));
        let overhead = serde_json::to_vec(&empty)?.len() + 1;
        let exact_data = "x".repeat(MIN_RESPONSE_BYTES - overhead);
        bytes.clear();
        write_response(
            &mut bytes,
            success(json!(1), json!(&exact_data)),
            budget,
            &cancellation,
        )?;
        assert_eq!(bytes.len(), MIN_RESPONSE_BYTES);
        assert_eq!(
            parse_strict_limited(&bytes, MIN_RESPONSE_BYTES)?["result"],
            exact_data
        );
        Ok(())
    }
}
