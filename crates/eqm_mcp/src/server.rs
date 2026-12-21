//! Current-version line-framed JSON-RPC MCP stdio server.

use crate::tools::{call_verify_tool, validate_verify_input};
use crate::{
    McpReadToolHandler, McpResourceUri, PreparedMcpSession, ResourceTrust, call_read_tool,
    list_resources, read_resource, read_tool_schemas, verify_tool_schema,
};
use eqm_domain::Sha256Digest;
use serde_json::{Map, Value, json};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io::{BufRead, Write};

/// The sole supported v1 MCP protocol revision.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Serves newline-delimited JSON-RPC until EOF without writing logs to protocol output.
pub fn serve(
    session: &PreparedMcpSession<'_>,
    handler: &impl McpReadToolHandler,
    mut input: impl BufRead,
    mut output: impl Write,
    allow_verify: bool,
    audit: Option<&mut dyn Write>,
) -> Result<(), McpServerError> {
    let mut verification_audit = audit.filter(|_| allow_verify);
    let mut initialized = false;
    let mut frame = Vec::new();
    loop {
        frame.clear();
        let (count, oversized) = read_bounded_frame(&mut input, &mut frame)?;
        if count == 0 {
            break;
        }
        if oversized {
            write_response(
                &mut output,
                error(Value::Null, -32600, "frame exceeds v1 limit"),
            )?;
            continue;
        }
        while matches!(frame.last(), Some(b'\n' | b'\r')) {
            frame.pop();
        }
        if frame.is_empty() {
            write_response(
                &mut output,
                error(Value::Null, -32700, "empty JSON-RPC frame"),
            )?;
            continue;
        }
        let request: Value = match serde_json::from_slice(&frame) {
            Ok(value) => value,
            Err(_) => {
                write_response(&mut output, error(Value::Null, -32700, "malformed JSON"))?;
                continue;
            }
        };
        let Some(object) = request.as_object() else {
            write_response(
                &mut output,
                error(Value::Null, -32600, "request must be an object"),
            )?;
            continue;
        };
        let id = object.get("id").cloned();
        let notification = id.is_none();
        let response = dispatch(
            session,
            handler,
            object,
            &mut initialized,
            &mut verification_audit,
        );
        if !notification {
            write_response(&mut output, response.unwrap_or_else(|response| response))?;
        }
    }
    Ok(())
}

fn read_bounded_frame(
    input: &mut impl BufRead,
    frame: &mut Vec<u8>,
) -> Result<(usize, bool), McpServerError> {
    let mut consumed = 0_usize;
    let mut oversized = false;
    loop {
        let available = input.fill_buf().map_err(|_| McpServerError::Io)?;
        if available.is_empty() {
            oversized |= frame.len() > MAX_FRAME_BYTES;
            return Ok((consumed, oversized));
        }
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        consumed = consumed.saturating_add(end);
        if !oversized {
            let remaining = (MAX_FRAME_BYTES + 2).saturating_sub(frame.len());
            let copied = end.min(remaining);
            frame.extend_from_slice(&available[..copied]);
            oversized = copied < end;
        }
        let ended = available[..end].last() == Some(&b'\n');
        input.consume(end);
        if ended {
            let payload_len = frame
                .strip_suffix(b"\n")
                .and_then(|value| value.strip_suffix(b"\r").or(Some(value)))
                .map_or(frame.len(), <[u8]>::len);
            oversized |= payload_len > MAX_FRAME_BYTES;
            return Ok((consumed, oversized));
        }
        if frame.len() > MAX_FRAME_BYTES + 1 {
            oversized = true;
        }
    }
}

fn dispatch(
    session: &PreparedMcpSession<'_>,
    handler: &impl McpReadToolHandler,
    object: &Map<String, Value>,
    initialized: &mut bool,
    verification_audit: &mut Option<&mut dyn Write>,
) -> Result<Value, Value> {
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params"))
        || object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || object.get("method").and_then(Value::as_str).is_none()
        || object
            .get("id")
            .is_some_and(|value| !(value.is_string() || value.is_number()))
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
        *initialized = true;
        return Ok(success(
            id,
            json!({
                "protocolVersion":MCP_PROTOCOL_VERSION,
                "capabilities":{"resources":{"listChanged":false,"subscribe":false},"tools":{"listChanged":false}},
                "serverInfo":{"name":"eqm","version":env!("CARGO_PKG_VERSION")}
            }),
        ));
    }
    if !*initialized {
        return Err(error(id, -32002, "server is not initialized"));
    }
    match method {
        "notifications/initialized" => Ok(success(id, json!({}))),
        "ping" => Ok(success(id, json!({}))),
        "resources/list" => Ok(success(
            id,
            json!({"resources":list_resources(session).into_iter().map(|uri| json!({"uri":uri.to_string(),"name":uri.to_string(),"mimeType":"application/json"})).collect::<Vec<_>>() }),
        )),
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
                .map_err(|_| error(id.clone(), -32602, "resource unavailable"))?;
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
            if verification_audit.is_some() {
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
                let audit = verification_audit
                    .as_deref_mut()
                    .ok_or_else(|| error(id.clone(), -32601, "tool not available"))?;
                validate_verify_input(&arguments)
                    .map_err(|_| error(id.clone(), -32602, "tool call rejected"))?;
                write_audit(session, audit, &arguments, "admitted")
                    .map_err(|_| error(id.clone(), -32603, "audit unavailable"))?;
                let result = call_verify_tool(handler, &arguments);
                write_audit(
                    session,
                    audit,
                    &arguments,
                    if result.is_ok() {
                        "result_returned"
                    } else {
                        "rejected"
                    },
                )
                .map_err(|_| error(id.clone(), -32603, "audit unavailable"))?;
                result.map_err(|_| error(id.clone(), -32602, "tool call rejected"))?
            } else {
                call_read_tool(handler, name, &arguments)
                    .map_err(|_| error(id.clone(), -32602, "tool call rejected"))?
            };
            Ok(success(
                id,
                json!({"content":[],"structuredContent":result.structured_content,"isError":false}),
            ))
        }
        _ => Err(error(id, -32601, "method not found")),
    }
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
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn write_response(output: &mut impl Write, response: Value) -> Result<(), McpServerError> {
    serde_json::to_writer(&mut *output, &response).map_err(|_| McpServerError::Protocol)?;
    output.write_all(b"\n").map_err(|_| McpServerError::Io)?;
    output.flush().map_err(|_| McpServerError::Io)
}

/// Stdio transport or frame-construction failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McpServerError {
    /// Input or output failed.
    Io,
    /// A response could not be encoded.
    Protocol,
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
    fn bounded_reader_accepts_limit_and_discards_oversized_remainder() -> Result<(), McpServerError>
    {
        let mut input = vec![b'x'; MAX_FRAME_BYTES];
        input.push(b'\n');
        input.extend_from_slice(&vec![b'y'; MAX_FRAME_BYTES + 1]);
        input.push(b'\n');
        input.extend_from_slice(b"{}\n");
        let mut input = Cursor::new(input);
        let mut frame = Vec::new();

        let (_, oversized) = read_bounded_frame(&mut input, &mut frame)?;
        assert!(!oversized);
        assert_eq!(frame.len(), MAX_FRAME_BYTES + 1);

        frame.clear();
        let (_, oversized) = read_bounded_frame(&mut input, &mut frame)?;
        assert!(oversized);
        assert_eq!(frame.len(), MAX_FRAME_BYTES + 2);

        frame.clear();
        let (_, oversized) = read_bounded_frame(&mut input, &mut frame)?;
        assert!(!oversized);
        assert_eq!(frame, b"{}\n");

        let mut input = Cursor::new(vec![b'z'; MAX_FRAME_BYTES + 1]);
        frame.clear();
        let (_, oversized) = read_bounded_frame(&mut input, &mut frame)?;
        assert!(oversized);
        Ok(())
    }
}
