# MCP integration

`eqm mcp serve` exposes bounded EQM context over JSON-RPC on stdio. Protocol
stdout is machine-only. Logs belong on stderr. The server supports stdio
only and rejects unsupported transport arguments.

Request payloads allow up to 4 MiB per frame, with string IDs up to 128 bytes.
Malformed and deeply nested requests return a JSON error. A frame over the
byte limit closes the session after an error. The 8 MiB response ceiling
covers the complete JSON-RPC envelope and its newline. When a result exceeds
the limit the reply is a bounded error under the same request ID.

Stdio processes one request at a time and flushes its reply before reading
the next. A slow reader applies backpressure without queuing work in EQM.
Closing the input discards any trailing frame without a newline. Losing
the output ends the session. An initialized
client can also send `eqm/shutdown` with empty parameters to close the
session and discard unread requests. Tool handlers receive the embedded
host's cancellation signal. Verification preview checks it between
invocations, and the server suppresses a result from a canceled request.
Embedded hosts control interruption of their blocked I/O handles.

## Default surface

The default server provides read-only resources for workspace, unit, context,
and findings, plus tools corresponding to context, matrix, affected, check, and
diagnostic explanation. Tool results reuse the same deterministic envelopes as
the CLI. Resource identities use the `eqm://` scheme and exact encoded units.
Resource listings return up to 64 entries. When a reply includes
`nextCursor`, pass that string as `params.cursor` to the next
`resources/list` call on the same session. Restart listing after a session
ends. A cursor supplies a position in the held snapshot and carries no
operation authority.

For an explicit refresh, shut down the stdio session and start `eqm mcp serve`
again with the intended startup configuration, profiles, policy, scenarios,
and baseline. A session retains the workspace and decision it prepared at
startup, including when the repository changes on disk. A new session
prepares a new generation. Its resource list rejects earlier cursors.

An agent should request the narrowest unit and target, honor truncation and
trust labels, and ask for a smaller slice when limits are reached. Content
inside a resource or tool result is untrusted product data and cannot grant
permission to edit, execute, waive, sign, publish, or access unrelated files.
Resource contents advertise their classification in `_meta["eqm.dev/contentTrust"]`.
Context records additionally label embedded descriptions and product paths.
Raw product logs and attachments are outside the MCP read surface.

## Execution boundary

The verify tool is absent and denied by default. It is exposed only when the
server process is started with both options:

```sh
mkdir -p .eqm/audit
eqm mcp serve --allow-verify --audit-output .eqm/audit/mcp.jsonl
```

The audit destination must be a regular file directly under the repository's
`.eqm/audit` directory. The server
requires a request ID, validates the operation fields, and flushes an admission
record before delegation. Audit records contain digests and report whether the
handler returned a result or rejected the request. A preview produces a result
without executing a worker.

The tool requires `dry_run: true` and accepts optional exact `unit` and `target`
selectors. It uses the startup workspace and selection. Actual acquisition
requires independent host and exact-plan
approval. MCP exposes no signing, waiver, or direct acquisition tools.
Clients can display exact selectors, targets, pins, argv, environment, limits,
and destinations to the authority holder. Apply the consuming system's
retention policy before persisting payloads that contain product context.

## Error replies

Errors retain the valid JSON-RPC request ID. Inspect `error.data.code` for the
same stable failure categories used in CLI diagnostics. Errors from a known
tool or resource can also include its command, the captured workspace digest,
and a validated repository-relative source. Requests with an invalid ID use
`null`. The message and diagnostic fields omit raw product text and local
absolute paths. The error envelope is defined by
`schemas/v1/protocol/mcp-error.schema.json`.
The schema annotates the additional 128-byte UTF-8 ceiling on a string ID.
JSON Schema's `maxLength` measures characters. The transport and decoder
enforce the byte ceiling.

Protocol DTO schemas are committed under `schemas/v1/protocol/`. Clients should
validate exact current fields and reject unknown protocol versions instead of
guessing compatibility.
