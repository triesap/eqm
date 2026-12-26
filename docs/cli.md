# CLI reference

## Global options

Global options may appear before or after the command. Important options are
`--config PATH`, repeatable `--profile ID[@REVISION][=DIM:VALUE,...]`, `--policy
ID[@REVISION]`, repeatable
`--scenario FULL_REQUIREMENT=SCENARIO_ID@REVISION`, `--format human|json|sarif|markdown`, `--offline`,
`--no-progress`, `--color auto|always|never`, `--baseline ID`, and `--output
PATH`. `--output -` selects stdout. Machine formats emit one document
with their structured diagnostics. Progress goes to stderr.

Development selections allow omitted revisions only when exactly one stored
revision exists. Ambiguous or missing selections never resolve to a latest
revision. An explicit profile must belong to the selected policy; duplicate
profile or dimension selections reject.

Protected selections require exact policy and profile revisions and every
profile dimension value. These arguments are unverified claims checked against
independent protected authority, and never grant trust or fall back to
development defaults.

End-to-end requirements require an explicit exact scenario selection, for example
`--scenario account.create.signup.otp#valid_code_advances=scenario.signup@1`.
The referenced scenario must already exist in the same checked workspace.
Duplicate entries, missing or wrong revisions, unknown requirements/scenarios,
and mappings for a non-end-to-end requirement reject. Omission remains visible
as unresolved scope; it never selects all targets or all scenarios. Repeated
actors, roles and dependency edges remain part of the required scope.

Protected authority supplies the scope map together with the graph. A supplied
candidate map must equal that protected map; omission uses the protected map.
CLI arguments cannot replace protected authority. Provider scopes use declared
target assignments and dependency paths, rather than every selected target.
Missing scope or unknown participation emits `EQM-E0501` and cannot pass a check.
Existing target/provider-set waiver references do not authorize an exact
scenario or checked provider scope.

## Authoring commands

| Command | Purpose |
| --- | --- |
| `init [PATH] [--dry-run]` | Create the initial workspace files |
| `new KIND ID [--dry-run]` | Create one current-schema authored document |
| `fmt [PATH ...] [--check|--dry-run]` | Deterministically format manifests |
| `lock update [--import PIN] [--adapter PIN] [--dry-run]` | Review or write exact pins |

These commands can apply changes to authored EQM metadata. Dry runs preview
the proposed changes. An explicit `--output` selects a separate destination
for the report.

## Read and analysis commands

| Command | Purpose |
| --- | --- |
| `validate` | Load, resolve, expand, and validate the semantic graph |
| `check [--target ID] [--unit ID]` | Evaluate prepared evidence without execution |
| `show KIND ID` | Return one exact typed entity and source |
| `locate UNIT [--target ID]` | Locate bound source, artifacts, and evidence |
| `context UNIT [--target ID] [--max-bytes N] [--max-depth N]` | Return bounded trust-labeled context |
| `matrix KIND [--unit ID] [--target ID]` | Render a deterministic matrix view |
| `obligations [--unit ID] [--target ID] [--status STATUS]` | Inspect complete pre-evidence scope |
| `diff [--candidate ID]` | Compare exact baseline and candidate graphs |
| `affected [--path PATH]` | Derive conservative change impact |
| `explain EQM-CODE` or `explain OBLIGATION-REFERENCE` | Explain a diagnostic or an evaluated obligation in the selected workspace |
| `doctor` | Inspect consumer configuration, lock pins, workspace authority, and generated state |

`doctor` prepares the same authored workspace as the other inspection
commands. A new workspace can have no generated state. After acquisition,
the command checks the confined generated paths and opens the existing
SQLite index in read-only mode. It reports readiness without acquiring
evidence or creating an index. A bounded scan or temporarily unavailable
index can yield a partial result. EQM contributor toolchain and source-tree
checks are part of the EQM repository's verification command.

`context --max-bytes` limits the full response, including framing. Optional
records may be omitted with `truncated` and `omitted_bytes` set. A budget that
cannot hold the obligations and findings returns a limit error.
The obligations and findings use the captured development evaluation. Evidence
details report whether each considered local original was admitted, stale,
rejected, or unavailable. The exact obligation reference can be passed to
`explain` with the same policy and profiles to inspect the reasons and original
references.
Copy `authority.capture.identity` from `context` into `explain --capture ID`
to require the same capture. Its evaluation instant is retained for the
read-only explanation. A changed selection, observation, or decision makes
the requested capture unavailable.

The `equivalence` matrix shows checked relational conclusions across the
complete selected cohort. `--target` selects which units to display. A missing
checked context, participant or end-to-end observation leaves the comparison
unknown with a diagnostic.

`matrix exposure` and `matrix release` accept `--release-record PATH` to name
the exact release subject, using the same protected checks as `release check`.
Exposure rows aggregate the verified comparisons for each binding unit. The
release row reports the target-wide verdict before display filters. The
protected binding declarations supply the expectations. A surface declaration
without a route compares `(surface, "availability", "enabled")`. A route
declaration compares `(surface, "route", exact_route)`. Required means an
explicit Boolean true. Prohibited means an explicit Boolean false.

The runtime observation must match the candidate and selected profiles, be
current, and have independent signed CI verification. Missing facts, unresolved
applicability, and unavailable or insufficient evidence yield unknown
(`EQM-E0502`). A verified Boolean contradiction uses `EQM-E0503`.

`obligations` supports human and JSON output. It lists required coordinates as
`pending`, with every unresolved reason retained as `unknown` or justified
`not_applicable`. It does not read evidence or infer satisfaction, missing evidence,
waivers or release outcomes. `--status` accepts repeatable `pending`, `unknown` and
`not_applicable`; evaluated-state values such as `missing` are unsupported and
return `invalid_request` with exit 6.

Unit/target/status filters affect displayed records only. The result includes the
complete pre-filter `denominator.required` and `denominator.unresolved` counts,
`returned_count` and `presentation_filtered`. Unresolved includes N/A records.
A target filter keeps unknown/missing subject membership visible. Context records
exact policy/profile revisions, tagged unknown dimensions, graph/scope digests,
mode/origin, optional release context and the one captured evaluation instant.
Required records retain their complete typed canonical coordinate and prepared
reference, including exact provider/scenario dependencies and repeated actors.
These records and digest references confer no verification or release authority.

`affected --baseline` with explicit paths accepts an exact prepared workspace or
local commit. Git-derived changes require a full local commit ID and report
portable additions and deletions as separate paths. A deletion may be the old
side of a move. Deletions and unclassified changes expand selection to the
complete scope. Human and structured reports explain each observed fallback.

## Observation and execution

Structural checks distinguish file presence and ownership from semantic role
evidence. An authored artifact role cannot confirm itself. Present files without
independent role observations remain Unknown and block a successful check;
missing, wrongly typed or forbidden symlinked artifacts remain blocking findings.

| Command | Purpose |
| --- | --- |
| `discover --adapter ID --target ID [--inventory PATH \| --approve-plan DIGEST]` | Read a static inventory, preview executable discovery, or run the approved plan |
| `reconcile --target ID [--unit ID] [--inventory PATH]` | Compare inventory with authored exposure |
| `verify [--unit ID] [--target ID] --dry-run` | Preview bounded evidence runners in the standalone CLI |
| `attest [--evidence PATH]` | Build an unsigned in-toto statement for an exact subject |
| `release check --release-record PATH` | Evaluate one exact release subject |
| `mcp serve [--allow-verify --audit-output PATH]` | Serve the bounded MCP surface over stdio |

`verify --dry-run` shows the same complete plan and scope diagnostics in human
and JSON output. The human heading identifies resolved and unresolved work or
an empty selection. Before any worker starts, the preview checks the static
native input boundaries and displays environment sources and secret provider
references. An unresolved invocation has a reason and leaves the plan without
an approval fingerprint. An empty dry run is a valid preview. Executing an
empty selection returns an error before any worker activity.

An application integration can supply the exact approval and host execution
policy. The standalone CLI supports preview and returns exit 5 for a
verification execution request.
`verify --affected --baseline COMMIT --dry-run` previews invocations selected
against an exact local Git commit. Unit and target filters also apply.
Uncertain impact keeps the ordinary invocation scope and explains the
fallback. An affected plan's approval fingerprint binds the baseline, the
affected scope, and the invocations. Conformance still covers the complete
selected policy.

Executing `verify` reports the exact invocation selection and the committed
evidence digests under `schemas/v2/protocol/verification-result.schema.json`.
Dry runs use the v2 command result envelope with the existing invocation
preview fields. The `acquisition` object
counts selected and published invocations and outcomes derived from the worker
results. The separate `conformance`
object evaluates retained evidence against the entire selected development
policy, including each required target. The `--unit` and `--target` filters
select workers and leave the policy denominator intact. A passing worker and
a committed result can accompany a nonconformant policy when coverage or trust
requirements remain unsatisfied.

A completed execution returns exit 0 when the acquisition passes and the
development policy evaluates as conformant or conditionally conformant.
Blocking acquisition or policy results return exit 1. Insufficient local
evidence trust reports exit 7. Execution errors, including an empty execution
selection, return exit 5. If development policy evaluation becomes unavailable
after publication, the v2 report retains the acquisition facts and reports
`conformance.status` as `unavailable` with exit 5. Use the `conformance` result
for the evaluated status and `release check` for a separate release decision.

Static `discover --inventory PATH` reads a repository-relative file and
validates the exact target and committed adapter pin. It works offline.
Executable discovery uses the mutually exclusive `--approve-plan` option and
returns the plan digest under `outcome.plan_digest` when approval is required.
After discovery reads a claim, `outcome.kind` records its source as `imported`
or `executed`. Exit 0 indicates a structurally valid complete claim and
exit 4 covers partial or unknown completeness and missing approval.

Discovery reports eligibility separately under `outcome.assessment`.
`reconcile --inventory PATH` uses the same confined read and reports the
assessment under `result.inventory` alongside authored expectations and
observed facts. An imported assessment includes the digest of the original
file bytes. These commands report Unknown discovery eligibility and exposure
freshness without an independent expected subject, explicit age and trust
policy, and current verification authority. Complete current verified
inventory is required to prove absence. Reconciliation reads the authored
definitions and leaves them intact.

Release checks require exact explicit policy and profile revisions and every
profile dimension value, for example:

```sh
eqm --policy consumer.critical_flow@1 --profile audience.default@1=region:us release check --release-record .eqm/releases/pass.generated.json
```

Protected graph authority is independent of the candidate workspace and evidence
signatures. Until a protected provider is configured, a well-formed invocation
returns Unknown (exit 7); omitted or invalid selections remain errors. Local
synthetic test providers demonstrate semantics and do not establish live trust.

Executable `discover`, non-dry-run `verify`, and an explicitly enabled MCP
verify tool require separate authority. To run native discovery, inspect the
plan digest reported by `discover` and rerun with `--approve-plan DIGEST` after
reviewing the exact adapter and target. Approval permits ordinary local
development execution with ambient OS permissions and network access. Native
discovery declines `--offline`. Use `eqm attest --decision DIGEST` to emit
an unsigned in-toto statement for an exact decision retained in the
workspace's archive. The digest includes its `sha256:` prefix. Selection
of a recorded decision excludes evidence paths and evaluation overrides.
The v1 evidence-only form records unsigned provenance and leaves conformance
and equivalence unknown. Release and attestation verdicts come from evaluated
decisions.
Standalone `attest` refuses `--signer` while signer authority is unavailable.
An operator-configured host can admit `--signer ID` with the approved
`--decision DIGEST`. The default output delivers the DSSE envelope directly.
With `--format json`, the command result identifies the signer and includes
the envelope in `result.statement`. With `--offline`, the selected provider
must support signing without a network connection.

## Output and exit behavior

Human and JSON output are supported for CLI commands. SARIF is supported by
`validate` and `check`. Markdown is supported by `context`. The parser rejects
other command and format pairs before loading the workspace or acquiring
evidence. `mcp serve` uses its stdio protocol.

When a command and JSON output have been recognized, a usage error produces
the v2 command failure envelope on stdout with exit 2 and leaves the workspace
untouched. Errors before a supported format and command are recognized use
stderr with exit 2. Execution failures use
`schemas/v2/protocol/command-failure.schema.json` for JSON output. The
envelope contains the command, a stable error code and exit class, a safe
message, and an available repository-relative source. The obligation query's
existing v2 error format and explicit result statuses remain in use.

An output delivery failure returns exit 6. If evidence has committed, the
failure reports its digests and the original receipts remain discoverable in
the workspace. Delivery failures for an explicit output file can use stdout
for the failure report. A broken stdout sink reports the failure in the
selected format on stderr. With `--no-progress`, the fallback is a standalone
document. Explicit command output cannot write into a reserved `.eqm` state
directory, including through a directory alias.

On Unix, SIGINT, SIGTERM, or SIGHUP cancels an active `discover` or
`verify` acquisition. The command waits for worker cleanup and reports
`EQM-E0701` with exit 130. A cancelled verification includes the digests
of evidence already committed under `.eqm/results` in both human and JSON
output and reports development policy conformance as `not_evaluated`.
Cancellation before publication admission leaves the result unpublished.

Obligation references in `obligations`, `context`, `check`, `affected` and `matrix`
use `eqm:v2:obligation:sha256:<hex>`. They identify the complete pre-evidence
coordinate: exact policy/profile definitions and values, graph and scope context,
expected selections, strength, mode, origin and optional release context.
Presentation filters preserve each surviving reference. A reference proves
neither evidence satisfaction nor checked source/build or release authority.
Unresolved scope labels remain descriptive diagnostics, not obligation digests.

JSON `obligations` uses `schemas/v2/protocol/result.schema.json`: a closed
`outcome:success` envelope with context/result, or `outcome:error` with a stable
code, bounded causal message and an available safe source path. Execution errors
retain exit 6 and produce JSON on stdout. Error codes are `invalid_request`,
`invalid_authority`, `unavailable_workspace`, `resource_limit` and
`internal_failure`. The full serialized query is bounded at 16 MiB and 100,000
visible records before filtering; a limit produces an error instead of truncation.
Existing v1 schemas and readers retain their original result shapes for their
command families. Public CLI results use `schemas/v2/protocol/command-result.schema.json`
except for `validate` and the dedicated v2 obligation query and verification
execution reports. The command result schema describes each command's payload.
Existing inventory, release record, and attestation documents embedded in a
report keep their own versioned representation.
Read the command's structured status together with its process code.

| Command | Process status |
| --- | --- |
| `validate` | 0 for a valid authored graph, 3 for validation failure |
| `doctor` | 0 for `ok` or `partial`, 1 for an error |
| `check` | 0 for a check with no blocking findings, 1 when findings block it |
| `matrix`, `obligations`, `context` | 0 when the view is emitted; inspect cells, scope records, or findings for the decision |
| `verify --dry-run` | 0 for a resolved or explicit empty plan, 1 for unresolved work |
| `verify` | 0 for a passing acquisition and acceptable development decision, 1 for blocking results, 5 for execution errors, 7 for insufficient trust |
| `release check` | 0 for pass, 1 for conditional or fail, 7 for unknown |

Usage failures use exit 2, output delivery failures use exit 6, and
acquisition cancellation uses exit 130.

Diagnostics have stable `EQM-` codes, severity, message, optional source and
related locations, remediation, and a canonical documentation path. Use `eqm
explain EQM-E0300` for a machine-accessible descriptor.
