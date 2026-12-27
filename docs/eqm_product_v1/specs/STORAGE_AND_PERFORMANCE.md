# Persistence, lifecycle and performance

## Storage model (R35–R37)

Use immutable content-addressed objects and a transactional local metadata/index store. The approved initial index direction is SQLite. Keep trusted release storage outside candidate-writable mounts; development `.eqm/` remains ignored generated state. Do not assume a developer-owned directory is a hostile-worker security boundary.

Publication protocol: write/validate in protected staging; durably install the immutable object; commit the index transaction referencing installed objects; expose the committed record. A crash before indexing can leave an orphan. A visible completed record must never reference bytes that were not safely published. Test the actual file/directory durability guarantees on supported OS/filesystem combinations.

Handle concurrent directory initialization, duplicate installation, transaction contention and idempotency. Distinguish raw-object collision, equivalent semantic transport and conflicting attempt identity. Immutable objects do not prevent legitimate extra raw encodings, nor permit contradictory attempts to overwrite one another.

Store enough immutable manifests/receipts and metadata to rebuild indexes without minting trust or losing conflicts. Validate referenced objects when reopening/replaying. A missing or corrupt object produces a bounded explicit unavailable result, not fabricated history. Use short read snapshots for coherent decisions; avoid long-lived transactions across native test execution.

Local decision publication requires approval of the exact semantic decision.
Install the canonical decision and input manifests before committing their
association and the original retention references together. Repeating an
identical publication yields the same references. An interrupted publication
may leave installed objects with no visible association. Archive inspection
reads the original pair within an explicit byte budget.

Native acquisition stores the approved plan digest, campaign, run, selection
and known cases before dispatch. Each terminal receipt records the exact
acquisition outcome. Publication intent retains the proposed result digest
before installation, and a successful terminal receipt requires the same digest
and a confined readback of the installed result. If the process stops between
installation and receipt commit, history retains an unfinished run and its
publication intent. Evidence files can be checked against that intent, and
subsequent evaluation still applies its independent evidence admission rules.
Retain the result files referenced by successful receipts with the recovery
manifest. Replay requires those exact bytes within its original-byte budget.

## SQLite operational contract (R36)

Pin and audit an implementation containing SQLite's documented WAL-reset corruption fix. The upstream fix is in 3.51.3 and later or documented backports; this is a fix floor, not an instruction to pin that old release forever. Verify the actually linked runtime, not only a wrapper crate's version. WAL is for a local host, not network-filesystem or cross-device synchronization. One writer at a time requires bounded contention handling and explicit checkpoint ownership. Decide/test durability settings, transaction atomicity, busy behavior, crash recovery and backups.

Configuration/version evidence belongs in the implementation ADR and build reports. Current library/feature names and pin versions must be discovered and audited before dependency commits, with explicit lockfile changes.

## Retention and GC (R37)

Define classes for temporary local work, long-lived release evidence, original signed payloads, verification material, logs and attachments. Exact periods require owner policy. Immutable does not mean retain forever. GC respects running acquisitions, active readers, snapshots, archive references and release decisions; use reachability/leases appropriate to the store and test races. Reclaim orphan staging only after proving it is not live.

Prefer synthetic product data for conformance tests. Restrict sensitive attachments/log access and do not put actual business media or account secrets into public fixtures. Encryption/access policies are an operator decision, not an unapproved cryptographic subsystem to invent in this module.

Qualification retains exact runnable subjects and independent original evidence
under the owning durable allocation. Disposable build state and locked vendor
payloads are reconstructed through the owning launcher. Before releasing output
holds, verify publication readback and rehearse restoring the required bundle
into a fresh managed workspace. See the
[custody and recovery runbook](../runbooks/OPERATIONS.md#qualification-artifact-custody-and-recovery).

## Historical replay versus current acceptance (R38)

Replay uses original input/evaluator/trust/time identities to reproduce the historical decision. Current acceptance checks present authorized trust/freshness/revocation/deployment context. Do not rewrite history on key rotation or expiry, and do not treat historical acceptance as perpetual permission. Missing archived material or unsupported evaluator versions are explicit replay limitations.

Historical replay selects the archived evidence coordinates, original
material, and selected verification receipts. It requires independently
prepared historical scope, trust configuration, and an evaluator that
matches the recorded identity. Recheck selected receipts with the retained
material at the recorded instant and reproduce the canonical decision. A
missing original, changed receipt, unsupported evaluator, or different
decision is an explicit replay failure.

Current acceptance uses a separate protected evaluation at the present
explicit instant. Derive the decision age limit from the current required
obligations and bind the verified release record to an exact checked
obligation in the current participant cohort. A different policy, trust
configuration, subject, or selected original requires a new decision.

## Incremental evaluation (R39–R43)

Stage caches separately: parsing/canonical projections, prepared graph/obligations, verified inputs and time-sensitive decisions. Keys cover relevant subject/authority/profile/specification/binding/runner/adapter/trust/evaluator identities. Record validity boundaries for time-based inputs and invalidate on trust/configuration/authority changes. Do not use wall-clock buckets that permit stale success across a boundary.

Build reverse dependencies from source components and shared KMP source sets to targets, and from contracts/profiles/runners/adapters/trust to obligations. Handle renames/deletions and unclassified paths conservatively. `verify --affected` must use the result rather than simply loading a baseline. A cache/index miss expands or recomputes work; it does not remove obligations.

Batch tests by compatible runner/target/device/selection. Multiple requirements may reference one execution without counting it as independent evidence repeatedly. Bounded scheduling must respect device exclusivity, resources, cancellation and stable result ordering. Do not start a Gradle/Xcode process for every requirement or a native call for every displayed cell.

A native test runner may set the normative extension
`extensions."dev.equivalencematrix.shared_native_test" = true` when its
declared target and selector identify the complete selection and device
context, and staging paths affect only result transport. The operator's
separate plan approval must record a reviewed input boundary for each exact
selection and executable to be shared. That review establishes that the test
uses tracked repository inputs and uses generated storage solely for output.
The plan can group adjacent requests for the same runner, target, and exact
selector when their obligation scopes are disjoint. The plan identity binds
the grouping. Sharing also requires the same bounded observation of tracked
regular input bytes before and after execution and before reuse. Changed or
unavailable input observations, outside or untracked inputs, secrets, and
staging-dependent working directories retain separate executions. Each
selected specification keeps its expected case list, attempts, publication,
and terminal record.

## Measurement

Measure cold preparation including canonicalization, derivation, evidence lookup, verification, full evaluation, serialization, storage contention/recovery and optional native overhead, plus warm/delta paths. Use realistic histories, profile combinations, cross-target scenarios, large matrices and host distributions. Record sample methodology, percentiles and peak memory on declared hardware. The baseline benchmark constants are not measured achievements from this conversation.

The local benchmark uses a 10,000-unit scale fixture and separate populated
conformance and deployed fixtures. Each populated run reports seven samples
per stage and nearest-rank percentiles in microseconds. With seven samples,
the 95th percentile is the maximum. The parent samples the scale worker's
resident memory rather than estimating it from allocations. Storage samples
sum regular-file logical lengths under the populated fixture's `.eqm` after
each campaign and after journal activity, including existing SQLite sidecars.
They describe the generated fixture's footprint at those observation points.

The journal measurement includes refusal while a writer holds the native
index ownership lock, a complete set of started and skipped run records, and
the first full capture after writer release. The recovered capture must match
the uncontended canonical capture. See [S190](../implementation/reports/S190.md)
for the declared workstation, workload and measured distributions. Q07 governs
the operator's representative volumes and operational performance budgets.

Keep a simple reference evaluation path. Property/differential tests compare optimized semantics to the reference for identical frozen inputs. Do not create a second independently evolving policy engine in the benchmark. Optimize bottlenecks only after correctness, with evidence of benefit and no relaxed validation.
