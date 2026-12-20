# Acquisition, filesystem, process and transport security

## Explicit authorization (R30–R34)

A dry-run resolves every selected executable and digest, typed argv, selector/case selection, cwd, explicit environment/secret references, backend capabilities, time/output/resource/concurrency limits and output destination. It performs bounded approved reads but no execution, including no executable discovery. A plan identity binds subsequent approval. Any meaningful plan change invalidates approval; secret values never appear in the plan.

Execute direct argv, not shell command strings or ambiguous command interpolation. A repository-owned script can still execute arbitrary code; direct argv is not a sandbox. Execution authority is provided by the operator/host, not synthesized from candidate declarations of enforceable guarantees. Validate actual backend capabilities and reject unsupported guarantees.

Worker mounts/permissions prevent access to evaluator/authority mutation, durable evidence database writes, signing credentials and unrelated product/user data. Provide a dedicated output/staging area. Discovery that executes Gradle or another program is subject to the same rules. Hostile contribution builds may need disposable isolated workers; process groups and ordinary containers do not automatically establish every threat-model guarantee. Document supported isolation rather than pretending all hosts are equivalent.

## Complete process supervision (R32)

The deadline covers spawn, execution, descendants, stdout/stderr drainage, result-file acquisition and cleanup. Immediate-child exit is not the end of supervision. Readers signal overflow promptly; stop workers on overflow/cancellation/deadline and drain only within bounded shutdown. Reap owned children and clean staged outputs on every error path. Signal child trees using platform-appropriate ownership (including Windows Job Objects when Windows is supported), not only the direct child. Detached/escaped processes require explicit host containment rather than optimistic cleanup claims.

Define terminal precedence for simultaneous overflow/timeout/cancellation and retain all reasons. Success requires valid terminal execution and normalized output, not just exit zero. Persist failure/timeout/cancel receipts where safely possible so required work does not vanish. A result already atomically committed before cancellation remains discoverable; cancellation must not rewrite committed success or create a phantom completed record. Exact API cancellation semantics are frozen in tests before exposure.

Native execution keeps the Unix leader waitable while it supervises remaining
input and output after leader exit. The supervisor polls nonblocking pipes
directly and closes them on shutdown, even while a writer still holds a pipe.
The custodian owns the child from launch and signals the group before reaping.
Cancellation or deadline expiry revokes an unclaimed launch. On macOS, an
ambiguous group-signal refusal requires a bounded group-status snapshot showing
only zombies before cleanup can report success. The custodian is the sole reaper
and checks leader waitability before group signaling. A missing group requires a
fresh observation of a waitable exited leader. If ownership can no longer be
observed, cleanup fails without further signaling against that identity.
The caller waits at most one second for group signaling and reaping after
closing the pipes. Signal failures or expiration of that cleanup window cause
an explicit supervision failure. The custodian retains ownership through reaping.

The initial host matrix excludes Windows. Local execution requests on Windows
fail capability admission before worker staging or launch. A future Windows
backend requires native ownership and shutdown evidence under a separate matrix.

Acquisition commands use one cancellation token for their worker and evidence
publication. The CLI forwards SIGINT, SIGTERM, and SIGHUP to that token on Unix
and returns exit 130 with an acquisition cancellation diagnostic. A
cancelled batch reports any evidence identities it already committed. Staged
evidence enters atomic installation when the final cancellation check admits
it. Once admitted, publication finishes even if cancellation follows. The
committed result remains discoverable.

## Filesystem and byte boundaries (R33)

Perform confinement through safe opened handles/capability boundaries where available; lexical checks and final-component symlink checks alone are insufficient. Validate ancestors, final type, containment and limits. Address TOCTOU by retaining validated handles rather than validate-then-reopen where possible. Trusted execution uses immutable materialized inputs. Tests must cover parent symlinks, replacement races, path aliases/collisions and output files changed after child exit.

Enforce size before unbounded allocation. A result-file cap applies at read time, not only in a parser after fs::read. Bound existing collision files, imported evidence, attachments and logs. Validate digest and regular-file requirements after execution, do not assume a pre-created temp filename remained safe. Independently observe structural roles; never populate observed roles from authored declarations merely to make comparison pass.

The shared regular-file reader walks directory handles without following
links, reads at most the observed length within the caller's byte budget,
and checks that the opened file and its name still identify the same snapshot.
The initial native qualification is macOS arm64. The Unix implementation also
serves optional Linux portability. Hosts without the native handle API reject
these reads. The same boundary serves authored documents, workspace locks,
runner and adapter executable inspection, evidence input and collisions,
and release records. Evidence and runtime-facts directories are enumerated
from no-follow handles. Local document batches use the existing 64 MiB byte
ceiling and discovery uses the existing 10,000-entry ceiling. Configured
application-wide budgets remain with S114.

The local runner retains its pre-created result handle through execution and
matches the returned filename against that handle before reading. The read
uses the normalized result byte ceiling. Decoding checks the exact approved
selector before constructing the normalized attempts, and invalid results
cannot enter evidence persistence. Cleanup atomically retires the result name
through the confined directory handle without overwriting another entry.
Retirement preserves the captured payload for invocations without secrets,
including bytes visible through hard links. For secret-bearing invocations,
EQM clears the contents of its own staged inode through the original handle
before retirement or evidence persistence. Its hard links see the same cleared
file. A foreign replacement remains untouched. If a racing move captures it,
it stays at the retirement name for recovery.

Isolated worker preparation requires operator-approved source and output roots.
It verifies a read-only source mount, the exact source-tree digest including
POSIX ownership and permissions, and a
separate empty writable output directory outside protected roots. A container
plan requires independent runtime authority for process isolation and source
protection. Ordinary native local runs are explicit untrusted development
work. They reject an isolation request before launch. The operator-selected
Git executable observes the repository, checkout commit and untracked inputs
without invoking a repository filesystem monitor or content filters. Missing
objects fail locally with lazy fetch and Git transports disabled. These
observations never authorize a clean source-tree claim.

Application dispatch selects the backend declared in the resolved runner and
requires its matching host capability. The local path requires a separate
identity, digest and canonical executable on a read-only mount for a locked
program. The container path requires an exact runtime configuration and a
verified container plan. Its executor owns the resource bounds, cancellation and
cleanup. Container environment and secret bindings remain unavailable in this
path. Missing or mismatched capabilities fail before launch.

Executable discovery first prepares a read-only digest of the selected adapter
request and host paths. Execution requires explicit approval of that exact
plan and uses the bounded adapter supervisor. Changing the workspace contract,
target or pin invalidates the approval. The request nonce is generated for
each invocation and remains checked against the response. Native discovery
requires an ambient-access grant and rejects requests for offline execution.

## Environment and secrets

Clear ambient environment; provide an operator-authorized host PATH and explicitly declared inputs, not a hardcoded Unix PATH on all systems. Resolve secret references through an explicit provider. Redact retained outputs and structured errors with bounded behavior, but do not claim redaction stops a malicious authorized process exfiltrating secrets. Avoid giving untrusted workers secrets at all. Logging, plans, reports and test fixtures must not include production credentials.

The operator grants an exact runner, environment name, and provider reference
within the reviewed local plan. The entire batch is admitted before provider
lookup. Missing authorization or values prevent launch. Local evidence still
has development trust. Secret-bearing runs suppress retained stream bytes and
reject literal secret values in decoded result keys and values. The inspection
shares one budget across payload and attachments, and a rejected result exposes
only a safe error category. Ordinary retained streams apply their byte ceiling
after UTF-8 replacement and end on a character boundary. A cut through a
secret-bearing stream leaves no retained prefix. These rules protect retained
output from accidental disclosure. An authorized process with network or
filesystem access can still disclose values it receives.

## Resource limits (R42)

Bound parser bytes/depth, graph/fragment expansion, profile combinations, candidate evidence, attachment sizes, queue lengths, worker concurrency and requests. Exact budgets are configured and benchmarked; this conversation did not approve arbitrary numeric values. Limits must fail explicitly and non-authorizing, never silently truncate the required universe. Preserve deterministic ordering under bounded concurrency.

An acquisition supervisor shares one scheduler across its plans. The scheduler
admits complete batches under the configured queue capacity and checks the
requested concurrency and canonical resource identities before dispatch. A
worker holds its exclusive leases through cleanup. Results retain input order,
including work cancelled in the queue. Supervisor failure closes admission and
signals every owned plan, and shutdown waits for the plans' workers to return.
Device ownership shared across independently running supervisors requires a
common host lease authority.

## MCP and consumer transport (R47)

MCP is read-only by default and reads prepared snapshots. Text/descriptions/logs/attachments remain untrusted data and cannot become instructions, runner approval, signer selection or waiver authority. Use private stdio or restricted authenticated IPC; do not add an unauthenticated localhost HTTP daemon by default. Bound requests/responses and show pagination/truncation truthfully. Mutating/executing/signing capabilities need separate explicit authorization and must not be inferred from read permissions.

## Security tests

Use adversarial fake workers and disposable fixture roots: inherited environment, shell metacharacters as one arg, parent symlink, bounded large result, flooding streams, immediate parent exit with open descendant pipes, cancellation races, malformed payload, missing expected selection, replay/conflict, unsupported backend guarantee and attempted authority-store writes. Run native host tests rather than treating cross-compilation as evidence of process isolation or durability.

## Approved lifecycle and host closure

macOS arm64 on the approved workstation is the sole initial EQM host for support, qualification, and release. Linux code and tests are optional portability work. Product targets are separate. DEV-036 governs native qualification. Unsupported hosts reject guarantees they cannot provide.

RA11 extends whole-invocation supervision explicitly to stdin: establish deadline/cancellation and cleanup ownership before request delivery, handle backpressure concurrently with output, and retain child ownership on broken pipes. Child exit does not end input/output/descendant cleanup supervision. Test all lifecycle stages, not only retained output size.

RA12 applies bounded regular-file handle and confinement rules to every ingress, including config/lock files, executable reads and existing-object comparisons. Test FIFO/device inputs, ancestor symlinks, replacement and growth races; do not allocate the full file before checking its budget or create work directories before validating confinement. Actual isolation/network/secrets and resource ceilings remain independent operator configuration, not worker declarations.
