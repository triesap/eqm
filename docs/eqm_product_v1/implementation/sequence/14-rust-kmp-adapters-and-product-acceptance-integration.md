# Chapter 14: Rust KMP adapters and product acceptance integration

Read the [global execution rules](../COMMIT_SEQUENCE.md) and [verification contract](../VERIFICATION.md) first. This is cycle EQM-P14, containing 11 separate ordered commits, S191–S201; it is not one combined commit. All implementation steps are pending.

**Definition of green:** Actual authorized Rust/KMP/provider tasks, approved product scenarios and supported cohorts pass; optional embedding disposition recorded.

**Verification lane:** Each step: listed owning regressions, cargo xtask check and git diff --check; cycle exit additionally requires its declared platform/product/security lanes.

**Admission inputs:** Q01, Q02, Q06, Q12. Approved directions are in [ADR-0012](../../decisions/ADR-0012-approved-review-closure.md); unavailable real inputs remain explicit.

<a id="s191"></a>
## S191 — Discover real product targets and native commands

**Predecessor:** S190. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Discover real product targets and native commands.

### 2. Purpose
Avoid invented Gradle/Xcode selectors and unsupported platform promises.

### 3. Exact scope of code changes
Resolve Q01/Q02/Q06/Q12 against both authorized product owners. Pin the selected runtime source, artifacts, providers, native selectors, test and smoke commands, device/SDK/JVM lanes, supported cohorts and evidence owners. Reconcile S107 command discovery with the final subjects before editing product adapters.

### 4. Files/modules likely involved
- `docs/eqm_product_v1/implementation/OPEN_QUESTIONS.md`
- `docs/integrations/`
- `examples/`

### 5. Unit tests or integration tests required
Verify the selected commands in authorized isolated fixtures and distinguish discovery, exact native execution and product acceptance. Record the real source and output identities and the explicit unavailable inputs.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked --workspace
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Real integration has exact known inputs or an explicit blocker instead of fabricated tasks.

### 8. Commit message
```text
docs: record native product integration contracts
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s192"></a>
## S192 — Define native result adapter contracts

**Predecessor:** S191. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Define native result adapter contracts.

### 2. Purpose
Preserve expected selection and subject identity across test frameworks.

### 3. Exact scope of code changes
Implement the minimal normalized result and receipt boundary for pinned native selectors, expected and executed cases, assertions, attempts and artifacts. Bind source/build/device/profile/provider/fixture and preserve independent observations through normalization. Use existing product test producers.

### 4. Files/modules likely involved
- `crates/eqm_runner/src/normalized.rs`
- `crates/eqm_protocol/src/`
- `tests/fixtures/`

### 5. Unit tests or integration tests required
Equivalent normalized facts from the existing test producers have the same meaning and distinct subjects. Missing, wrong-subject, skipped, filtered, repeated, failed and stale cases retain their correct outcomes and cannot gain coverage.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked -p eqm_runner -p eqm_protocol
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Native producers can supply exact conformance evidence independently of UI frameworks.

### 8. Commit message
```text
feat: define native evidence adapter contracts
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s193"></a>
## S193 — Integrate the Rust product CLI test adapter

**Predecessor:** S192. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Integrate the Rust product CLI test adapter.

### 2. Purpose
Verify the product CLI without confusing it with EQM's binary.

### 3. Exact scope of code changes
Author the Rust CLI consumer workspace and bind the installed CLI support result, exact test/smoke selectors and structured output to its own contract. Reuse the existing support runner and implement only the authorized adapter or focused test changes needed for the named assertions.

### 4. Files/modules likely involved
- `examples/`
- `tests/fixtures/`
- `crates/eqm_runner tests`
- `authorized product Rust test adapter path discovered in Q01`

### 5. Unit tests or integration tests required
The installed native CLI emits subject-bound selected results and typed errors. Reject wrong or malformed selection and verify the original operation identity is available for provider reconciliation.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked -p eqm_runner
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Rust product CLI evidence participates in the common conformance model.

### 8. Commit message
```text
feat: integrate rust product conformance evidence
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s194"></a>
## S194 — Integrate desktop KMP test evidence

**Predecessor:** S193. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Integrate desktop KMP test evidence.

### 2. Purpose
Connect actual packaged desktop account and session tests to EQM contracts.

### 3. Exact scope of code changes
Author and validate the versioned KMP product workspace with iOS, Android and desktop targets, shared source components, contracts, policies, profiles and lock. Bind the packaged desktop QA selectors for account admission, protected-session restoration and sign-out. Record explicit participation for the selected desktop scope and extend the mobile bindings at S195.

### 4. Files/modules likely involved
- `docs/integrations/`
- `examples/`
- `tests/fixtures/`
- `authorized desktop KMP test adapter path discovered in Q01`

### 5. Unit tests or integration tests required
Validate the workspace and its distinct target and provider references. Run the packaged account/session flow against the authorized localhost service with the exact selected JVM/build and provider identities. Verify account admission, relaunch restoration, sign-out and exact selected-case coverage.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked --workspace
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Desktop account/session conformance is supported by actual packaged desktop evidence and its approved participation.

### 8. Commit message
```text
feat: integrate desktop kmp conformance evidence
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s195"></a>
## S195 — Integrate mobile capture and lifecycle evidence

**Predecessor:** S194. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Integrate mobile capture and lifecycle evidence.

### 2. Purpose
Verify edge behavior through actual platform tests.

### 3. Exact scope of code changes
Bind iOS and Android as distinct shipped targets with their shared and native source components. Author the iOS reference and mobile parity scopes for private-draft recovery and document review. Map native restart, document opening, semantic content inspection and review recording to exact distinct assertions.

### 4. Files/modules likely involved
- `docs/integrations/`
- `examples/`
- `tests/fixtures/`
- `authorized mobile test adapter path discovered in Q01`

### 5. Unit tests or integration tests required
Run each supported native selector and its device/SDK profile. Prove actual process restart and original-operation recovery. For document review retain each assertion's native and independent content evidence, including the declared accessibility lanes, with unresolved coverage visible.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked --workspace
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
The iOS baseline and Android catch-up are measurable against the same approved behaviors with exact per-target evidence.

### 8. Commit message
```text
feat: integrate mobile edge conformance evidence
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s196"></a>
## S196 — Integrate provider and runtime observations

**Predecessor:** S195. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R24, R28, R30, R48, R49, R55, R59. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC024, AC028, AC030, AC048, AC049, AC055, AC059.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md), [repo/REVIEW_FINDINGS.md](../../repo/REVIEW_FINDINGS.md), [implementation/review_regressions.json](../../implementation/review_regressions.json), [decisions/ADR-0012-approved-review-closure.md](../../decisions/ADR-0012-approved-review-closure.md).

### 1. Step title
Integrate provider and runtime observations.

### 2. Purpose
Bind shared services and actual exposure to exact subjects.

### 3. Exact scope of code changes
Bind each product's actual observed provider dependencies. Adapt document/owner/revision/effect readback for the mobile scenario and API/worker/owner settlement for the CLI scenario. Retain exposure and inventory coverage and distinguish partial from complete independently verified facts.

### 4. Files/modules likely involved
- `crates/eqm_runner/src/inventory.rs`
- `examples/`
- `tests/fixtures/`
- `authorized provider adapter path discovered in Q01`

### 5. Unit tests or integration tests required
Wrong provider/config/build and partial/stale observations cannot satisfy required dependencies.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked -p eqm_runner
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Shared providers have independent exact evidence rather than inferred client success.

### 8. Commit message
```text
feat: integrate exact provider runtime evidence
```

**Approved review regression contributions:** RA21.
Read their Given/When/Expected contracts in the referenced regression catalog. This step implements/tests its contribution using already available dependencies; later integration contributions remain pending until their owning steps. A reference here is not closure evidence.

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s197"></a>
## S197 — Implement the cross-runtime lifecycle scenario

**Predecessor:** S196. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Implement the cross-runtime lifecycle scenario.

### 2. Purpose
Verify the two approved product lifecycles with exact same-record evidence within each product.

### 3. Exact scope of code changes
Run the mobile-to-authorized-reader/provider current-document scenario and the installed Rust CLI-to-provider support/replay scenario. Execute the selected iOS and Android campaigns with their exact subjects, retain the standalone desktop account/session obligations, and use each product's existing authorized fixture and independent oracle.

### 4. Files/modules likely involved
- `tests/fixtures/`
- `examples/`
- `crates/eqm_application tests`
- `authorized native integration test paths from Q01`

### 5. Unit tests or integration tests required
Mobile, reader and provider agree on task, authorized actor, opened artifact, exact revision and expected logical effects. CLI, worker and independent owner agree on the original settled operation and replay produces zero new sends. Check acknowledged state, access and exact participant coverage where required.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked -p eqm_application
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Each product's release scenario has independently produced relational evidence over its actual participant set.

### 8. Commit message
```text
test: verify the evidence lifecycle across runtimes
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s198"></a>
## S198 — Add product failure and account-boundary scenarios

**Predecessor:** S197. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Add product failure and account-boundary scenarios.

### 2. Purpose
Exercise failure contracts beyond the happy path.

### 3. Exact scope of code changes
Exercise the approved wrong or revoked actor, stale artifact, material correction, interrupted upload, lost reply and conflicting or delayed outcome cases at their product-owned boundaries. Preserve exact owner-approved transitions and denied effects.

### 4. Files/modules likely involved
- `tests/fixtures/`
- `authorized product integration test paths from Q01`
- `docs/eqm_product_v1/specs/ACCEPTANCE_CRITERIA.md`

### 5. Unit tests or integration tests required
The wrong actor or stale artifact cannot record review of a current revision, retained history remains bound to its original revision, interrupted operations reconcile without duplicate logical effects, and invalid or unobserved attempts stay non-authorizing.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked --workspace
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Product assurance covers the approved lifecycle failure boundaries.

### 8. Commit message
```text
test: cover cross-runtime failure and account boundaries
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s199"></a>
## S199 — Verify approved mixed-version cohorts

**Predecessor:** S198. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Verify approved mixed-version cohorts.

### 2. Purpose
Demonstrate independently released target compatibility.

### 3. Exact scope of code changes
Run the separately approved current and supported mixed mobile-client/provider cohorts. Qualify the CLI/provider current-only policy and reject undeclared combinations. Pin the exact builds, provider, participants and expected relational outcomes.

### 4. Files/modules likely involved
- `tests/fixtures/`
- `authorized product integration test paths from Q01`
- `examples/`

### 5. Unit tests or integration tests required
Approved current and supported mixed product subjects meet the declared outcomes. Absent, unsupported or substituted builds cannot reuse another cohort's passing evidence.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked --workspace
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Compatibility assurance is tied to tested exact cohorts, not a global same-version assumption.

### 8. Commit message
```text
test: verify approved runtime compatibility cohorts
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s200"></a>
## S200 — Publish a complete consumer integration example

**Predecessor:** S199. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R44, R48, R49, R53, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC044, AC048, AC049, AC053, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md), [repo/REVIEW_FINDINGS.md](../../repo/REVIEW_FINDINGS.md), [implementation/review_regressions.json](../../implementation/review_regressions.json), [decisions/ADR-0012-approved-review-closure.md](../../decisions/ADR-0012-approved-review-closure.md).

### 1. Step title
Publish a complete consumer integration example.

### 2. Purpose
Make the intended Rust/KMP adoption reconstructable.

### 3. Exact scope of code changes
Add a small copyable synthetic workspace with shared-source roles, participation, bindings, policies, profiles and native adapter contracts. Document the iOS baseline, Android comparison and selected desktop subset workflow, using safe validation, inspection, impact, dry-run and evaluated-matrix commands.

### 4. Files/modules likely involved
- `examples/`
- `docs/integrations/`
- `docs/getting-started.md`
- `tools/xtask/src/main.rs`

### 5. Unit tests or integration tests required
The example validates and reports missing or changed evidence accurately. Demonstrate that a shared component change reaches its declared dependers and single-target evidence produces a scoped conformance result. Review both actual consumers separately and keep private inputs and generated state out of the public example.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked -p xtask
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Consumers can reconstruct the phased parity workflow and trace an evaluated decision to its product-owned source and evidence.

### 8. Commit message
```text
docs: publish the multi-runtime integration example
```

**Approved review regression contributions:** RA19.
Read their Given/When/Expected contracts in the referenced regression catalog. This step implements/tests its contribution using already available dependencies; later integration contributions remain pending until their owning steps. A reference here is not closure evidence.

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.

<a id="s201"></a>
## S201 — Record optional embedding disposition

**Predecessor:** S200. **Contracts:** R01, R02, R03, R07, R09, R10, R16, R30, R48, R49, R55. **Acceptance:** AC001, AC002, AC003, AC007, AC009, AC010, AC016, AC030, AC048, AC049, AC055.

**Read:** [runbooks/OPERATIONS.md](../../runbooks/OPERATIONS.md), [specs/DATA_MODEL.md](../../specs/DATA_MODEL.md), [specs/EVALUATION_SEMANTICS.md](../../specs/EVALUATION_SEMANTICS.md), [specs/EVIDENCE_AND_IDENTITY.md](../../specs/EVIDENCE_AND_IDENTITY.md), [specs/EXECUTION_SECURITY.md](../../specs/EXECUTION_SECURITY.md), [specs/PRODUCT_SPEC.md](../../specs/PRODUCT_SPEC.md), [specs/RUNTIME_INTEGRATION.md](../../specs/RUNTIME_INTEGRATION.md).

### 1. Step title
Record optional embedding disposition.

### 2. Purpose
Preserve the approved default without silently starting bridge work.

### 3. Exact scope of code changes
Record that default EQM deployment is developer/CI; evaluate whether an actual local evaluation feature activates the separate optional sequence; do not add bridges/daemons otherwise.

### 4. Files/modules likely involved
- `docs/eqm_product_v1/implementation/OPEN_QUESTIONS.md`
- `docs/eqm_product_v1/decisions/`
- `docs/eqm_product_v1/specs/RUNTIME_INTEGRATION.md`

### 5. Unit tests or integration tests required
Package/dependency review confirms no unactivated native/daemon surface; activation decision references exact use case and matrix if granted.

### 6. Verification commands
```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --all-targets --locked --workspace
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo xtask check
git diff --check
```

**Required command discovery:**
- Discover and record the exact native host/product test and smoke commands for Q01/Q02 before this step. Run required native execution tests on the declared host; cross-compilation or synthetic EQM fixtures alone are not that evidence.

**Admission gate:** Q01/Q02/Q06/Q12 are required for real product tasks and acceptance. Missing product repos are explicit blockers for those steps; synthetic EQM fixtures alone do not close live product acceptance. Discover native commands before changing adapter code.

### 7. Expected result
Mandatory v1 scope is closed independently of optional embedding.

### 8. Commit message
```text
docs: record native embedding activation status
```

**Before advancing:** relevant checks pass (or an unchanged baseline exception is precisely recorded), the diff is self-reviewed, progress and step report are updated, and this step is committed. No later-step code is included. Newly introduced failures block the next step.
