# MCP integration

`eqm mcp serve` exposes bounded EQM context over JSON-RPC on stdio. Protocol
stdout is machine-only; logs belong on stderr. Frames, output bytes, and context
depth are bounded and malformed or unsupported messages fail as JSON errors.

## Default surface

The default server provides read-only resources for workspace, unit, context,
and findings, plus tools corresponding to context, matrix, affected, check, and
diagnostic explanation. Tool results reuse the same deterministic envelopes as
the CLI. Resource identities use the `eqm://` scheme and exact encoded units.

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

Protocol DTO schemas are committed under `schemas/v1/protocol/`. Clients should
validate exact current fields and reject unknown protocol versions instead of
guessing compatibility.
