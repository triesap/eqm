# Decisions, remaining inputs and activation gates

Revision 2 records owner approval of all review recommendations in [ADR-0012](../decisions/ADR-0012-approved-review-closure.md). Approved direction is distinguished from missing concrete inputs below. Do not ask the owner to approve the same recommendation again. The Codex supervisor decides scope and normative engineering contracts; the implementation agent chooses internal mechanics within those decisions. Actual product/security authority and access cannot be invented.

Keep exactly one mandatory step active and preserve order. Generic fail-closed implementation may proceed when unavailable values are explicit; missing inputs block the first affected step when safe implementation or required verification depends on them. Optional embedding remains deliberately inactive. Counts of decision records in the package manifest describe the catalog, not a claim that every direction is unresolved.

## Retained planning allocations

The new eqm_application crate initially owns application authority/storage/trust/acquisition/evaluation/query boundaries. Admit docs/eqm_product_v1 only after S001; use synthetic non-production fixtures, existing standard xtask gates and exact pins. Private stdio/report consumption is the default; no automatic service. Missing authority is unavailable/non-authorizing.

## Q01 — Real product repositories and workflows

**Kind:** Owner/access decision. **Status:** discovery_required.

**Approved direction:** DEV-037 selects two authorized product owners, their actual CLI, iOS, Android, desktop and provider roles, and bounded consumer manifests, adapters, test changes and isolated native qualification.

**Remaining inputs:** Exact execution commits, owner and evidence references, selected native test and smoke commands, output paths and provider configuration. Candidate coordinates and approved repositories are recorded privately.

**Resolution:** Retain S107 command discovery as provenance. Under [DEV-038](COMMIT_SEQUENCE.md#dev-038--current-homello-source-and-recoverable-qualification-inputs), freeze the current Homello monorepo source and real build/provider subjects, exact native selectors and durable outputs at S191. Record actual execution at the owning integration steps. Desktop remains a required product subject.

**Safe behavior:** Generic EQM adapters/fixtures can be built; live product acceptance remains blocked.

## Q02 — Supported hosts and native matrix

**Kind:** Owner decision. **Status:** direction_approved_evidence_pending.

**Approved direction:** macOS arm64 on the approved workstation is the sole initial EQM host for support, qualification, and release. Linux code and tests are optional portability work. Product targets are separate.

**Remaining inputs:** Required S107 native host evidence and exact product OS/architecture/SDK/device/JVM-native lanes, artifact identities and availability. Apply the owning product's support floors and physical-device dispositions to the selected assertions.

**Resolution:** [DEV-036](COMMIT_SEQUENCE.md#dev-036--initial-macos-arm64-host-matrix) governs the EQM host. [DEV-037](COMMIT_SEQUENCE.md#dev-037--real-product-workspaces-and-scoped-lifecycle-qualification) selects the product scope. Record required command/host constraints before S107 and exact product execution at its owning steps.

**Safe behavior:** Do not claim unsupported execution/storage/native readiness; portable contracts remain implementable.

## Q03 — Wire-version and compatibility transition

**Kind:** Contract decision. **Status:** engineering_decided_implementation_pending.

**Approved direction:** Explicit v2 namespace; preserve v1 accepted values,
existing schema bytes and signed originals; no implicit legacy readers.

**Remaining inputs:** No engineering decision blocks S015-R1–R5. A newly evidenced
external compatibility obligation returns to the supervisor with concrete evidence.

**Resolution:** ADR-0013 and supervisor DEV-002 fix exact numeric/time/absence
forms and allocate explicit v2 identities/generation and five actual protocol
families to S015. Later shapes remain with their existing owning steps.

**Safe behavior:** Do not change v1 meanings, silently normalize canonical
values, publish placeholder schemas or claim S015 complete before its checks.

## Q04 — Production verification and signer authority

**Kind:** Owner/security decision. **Status:** configuration_required.

**Approved direction:** Implement real reviewed verification with synthetic test-only material; real authority remains independent and unconfigured until supplied.

**Remaining inputs:** Authorized identities, issuers, builders, roots, signer providers and operator configuration.

**Activation evidence:** Identify the approved operator and verifier instance,
exact evaluator and verifier artifacts, scoped signer grants, builder and
subject expectations, trust roots, revocation source and freshness limits.
Retain live positive and refusal results against the admitted environment.
The [offline rotation rehearsal](../runbooks/TRUST_OPERATIONS.md#rotation-or-trust-change)
qualifies the fixture configuration and leaves this gate open.

**Resolution:** Implement real reviewed verification with synthetic test-only material; real authority remains independent and unconfigured until supplied. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Production trust/enforcement remains unconfigured and non-authorizing; never synthesize SignedCi.

## Q05 — Policy thresholds and campaign selection

**Kind:** Product/security decision. **Status:** semantics_approved_profiles_pending.

**Approved direction:** Use ADR-0012 conjunction, logical-count, retry/conflict, campaign, monotonicity, fragment-risk and exact-time rules; explicit configurable validated policy.

**Remaining inputs:** Concrete product minimum counts, ages/skew, authorized alternative groups/campaigns and permitted deviations.

**Resolution:** Use ADR-0012 conjunction, logical-count, retry/conflict, campaign, monotonicity, fragment-risk and exact-time rules; explicit configurable validated policy. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** No arbitrary thresholds or timestamp-based pass selection; unresolved required policies fail closed.

## Q06 — Supported mixed-version combinations

**Kind:** Product owner decision. **Status:** discovery_required.

**Approved direction:** Use the mobile product's approved supported predecessor-client/service combination and declared current cohort, and the CLI product's current-only policy. Require exact participant/build cohorts and refusal of unsupported combinations.

**Remaining inputs:** Exact supported predecessor, candidate and service artifacts, roles, scenario expectations and available evidence per approved combination.

**Resolution:** Pin supported combinations at S191 and execute at S199. An unavailable required cohort remains pending. Replacing it requires an explicit owner selection of the exact client and service builds and supported scenarios.

**Safe behavior:** Model general subject manifests; do not promise a particular compatibility window.

## Q07 — Retention, privacy and performance values

**Kind:** Operator/product decision. **Status:** configuration_required.

**Approved direction:** Implement explicit bounded policy and benchmark representative inputs; use synthetic public fixtures and protect sensitive artifacts.

**Remaining inputs:** Retention/privacy/access/encryption rules, operational resource ceilings, representative volumes and SLO values.

**Resolution:** Implement explicit bounded policy and benchmark representative inputs; use synthetic public fixtures and protect sensitive artifacts. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Implement validated limits/classes and safe bounded failure; do not invent legal retention obligations or numerical SLO claims.

**Local MCP evidence:** [S162](reports/S162.md) measures complete transport
limits and [S164](reports/S164.md) exercises the held snapshot, explicit
refresh, and local audit. Operator retention and representative performance
inputs remain subject to this decision.

**Local performance evidence:** [S190](reports/S190.md) records the declared
synthetic scale, populated, contention and deployed workloads and their
measured macOS arm64 regression budgets. These fixture ceilings are checked
by `cargo xtask benchmark` on the declared workstation configuration.
Operator resource ceilings, production load shapes and SLOs, and retention,
privacy, access and encryption policies remain configuration inputs.

## Q08 — Execution isolation and secrets

**Kind:** Security/operator decision. **Status:** configuration_required.

**Approved direction:** Resolve exact plans against independent host capabilities; reject unsupported guarantees and default missing privileges to unavailable.

**Remaining inputs:** Actual worker isolation/source immutability, network/secrets policies and provider configuration.

**Resolution:** Resolve exact plans against independent host capabilities; reject unsupported guarantees and default missing privileges to unavailable. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Unsupported guarantees reject execution; no false sandbox promise or blanket local privilege.

## Q09 — CI/deployment host and enforcement

**Kind:** Owner/operator decision. **Status:** discovery_required.

**Approved direction:** Integrate selected existing CI/promotion environment in shadow mode; EQM supplies records/validation without deployment orchestration.

**Remaining inputs:** Existing CI host/configuration, protected branch expectations, destinations and consumption integration.

**Resolution:** Integrate selected existing CI/promotion environment in shadow mode; EQM supplies records/validation without deployment orchestration. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Implement host-neutral contracts and shadow fixtures; never publish/deploy or enforce live gates automatically.

## Q10 — Storage implementation allocation

**Kind:** Engineering decision. **Status:** engineering_accepted_for_allocated_scope.

**Approved direction:** Engineering selects and pins an audited wrapper and actual linked fixed SQLite runtime with explicit host durability.

**Remaining inputs:** Native host durability and operator retention under Q02 and
Q07. The [S077 report](reports/S077.md) records the local linked runtime,
scoped audit and baseline exceptions.

**Resolution:** [ADR-0014](../decisions/ADR-0014-linked-sqlite-runtime.md)
selects rusqlite 0.44.0 and the bundled SQLite 3.55.0 runtime from
libsqlite3-sys 0.41.0. It records the durability and checkpoint policy.

**Safe behavior:** Default no implicit DB/network install; no assumptions that the system SQLite or network filesystem is safe.

## Q11 — Optional embedded evaluator activation

**Kind:** Product decision. **Status:** deferred_by_design.

**Approved direction:** Native embedding stays not_activated; default developer/CI deployment is approved.

**Remaining inputs:** Only a future explicitly approved in-app local-evaluation feature and exact matrix can activate N001-N016.

**Resolution:** Native embedding stays not_activated; default developer/CI deployment is approved. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Native bridge and persistent sidecar stay deferred by design, not unfinished mandatory work.

## Q12 — Business revision/conflict/normalization rules

**Kind:** Product decision. **Status:** discovery_required.

**Approved direction:** Apply DEV-037's authorized product lifecycles and the products' own fixture oracles for exact document/review/recovery and original CLI operation/replay.

**Remaining inputs:** Exact versioned oracle and native assertions, independent provider observations and reviewed normalization for the selected actors, tasks, artifacts, revisions and operations.

**Resolution:** Bind and verify product-owned revision, conflict and authorization rules at their owning steps. Normalize only approved presentation or transport variation and preserve logical identity, effects and permission outcomes.

**Safe behavior:** Use labeled synthetic scenarios; real business conformance cannot be claimed until rules and adapters exist.

## Q13 — Native/OS unsafe exception

**Kind:** Engineering/security decision. **Status:** conditional_engineering_gate.

**Approved direction:** Prefer safe maintained APIs; pure core remains unsafe-free; isolate and document any unavoidable boundary exception before code.

**Remaining inputs:** Evidence that a specific required host mechanism cannot use safe APIs, if such an exception is needed.

**Resolution:** Prefer safe maintained APIs; pure core remains unsafe-free; isolate and document any unavoidable boundary exception before code. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Never relax domain/engine unsafe rules or assume bridge safety from compilation.

## Q14 — Public command and exact API shape

**Kind:** Engineering/compatibility decision. **Status:** engineering_pending.

**Approved direction:** Engineering freezes minimal spec-backed symbols/fields/flags using existing command grammar where appropriate; no aliases or duplicate truth paths.

**Remaining inputs:** Exact versioned API/DTO/CLI representations and consumer tests at S006 and owning interface steps.

**Resolution:** Engineering freezes minimal spec-backed symbols/fields/flags using existing command grammar where appropriate; no aliases or duplicate truth paths. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** No invented compatibility aliases, duplicated command families or claimed existing symbols.

**Local interface evidence:** [S157](reports/S157.md) records the CLI exit.
[S163](reports/S163.md) records the versioned MCP error shape, and
[S164](reports/S164.md) records the native stdio session and permissions exit.
Later interface and compatibility gates retain their allocated verification.

## Q15 — Operational ownership and activation evidence

**Kind:** Owner decision. **Status:** ownership_required.

**Approved direction:** Keep implementation/local/platform/operational status separate; require independent shadow review and explicit final activation disposition.

**Remaining inputs:** Named semantics/trust/runner/storage/platform/release owners, actual access and sign-off evidence.

**Activation evidence:** Retain the environment's named owners and access
boundaries, independent shadow comparison and sign-off, the exact
activation disposition, and the designated revocation and recovery
authority. The [trust runbook](../runbooks/TRUST_OPERATIONS.md#initial-activation)
defines the rehearsal and required records. Operational activation remains
pending the actual owner and environment evidence.

**Resolution:** Keep implementation/local/platform/operational status separate; require independent shadow review and explicit final activation disposition. Record concrete evidence at the owning step; do not re-request settled direction.

**Safe behavior:** Code completion does not authorize real promotion or replace independent review.
