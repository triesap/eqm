# Rust and Kotlin Multiplatform integration

## Required scope (R01–R03, R07–R10, R48)

Initial EQM runs in developer tooling and CI. The Rust product CLI and the desktop/mobile KMP apps are targets under test. Test adapters and selected runtime observation producers bridge native tools to EQM's normalized evidence. These adapters do not make the business app depend on EQM's internal crates.

DEV-037 selects the real product owners and scopes below. Record their exact source, build and provider subjects, test and smoke commands, platform minimums, desktop JVM configuration, device matrix and current compatibility policy at the admission and qualification steps. Repository-local synthetic fixtures can exercise EQM infrastructure. Product qualification executes the actual runtime with authorized fixture inputs.

Rust: link the shared EQM application service into EQM's own CLI. A product CLI needs a direct Rust dependency only for an actual local conformance feature; otherwise use it as a producer/consumer in test tooling. Keep EQM's package/binary distinct from the product's CLI.

KMP: represent shared source sets separately from shipped target outputs. `commonMain` changes invalidate all dependent outputs. Native tests retain their frameworks and explicit selectors. Adapter discovery is not permission to execute build scripts. Result normalization binds exact build/selection/attempt IDs and expected inventory; missing cases cannot vanish.

## Initial qualification under DEV-037

[DEV-038](../implementation/COMMIT_SEQUENCE.md#dev-038--current-homello-source-and-recoverable-qualification-inputs)
selects the current Homello monorepo for new native subjects and requires
durable custody of the exact qualified artifacts and original evidence.
Desktop participation and the supported mixed-version cohort retain their
admission and execution requirements.

### Consumer workspaces and participation

Each product keeps its own versioned EQM workspace, contracts, bindings, policies,
profiles, lock and thin adapters. Use existing manifest schemas. Declare iOS,
Android and desktop as distinct targets and attach the Kotlin and Rust source
components each consumes. The CLI workspace declares its own product CLI and
consumed providers. Bind requirement IDs to repo-relative implementation paths
and symbols, exact native selectors, expected assertions and product ownership.
Derive affected obligations from declared dependencies and retain unresolved
changes conservatively. Use released tooling for both workspaces and keep
generated state and private fixtures in approved locations.

Pin the approved iOS contract and build for the selected baseline. Record iOS
conformance in its own scope. Compare the iOS and Android builds using the same
logical profile and exact approved outcomes when both participate. Track missing
bindings and evidence distinctly from deliberate product exclusions. Add desktop
participation requirement by requirement. The initial desktop lane proves
email-code account admission, protected session restoration after app relaunch,
and sign-out against the exact packaged local QA candidate and localhost provider.

### Actual lifecycle evidence

1. **Mobile draft recovery.** Execute the approved private-draft fixture on iOS
   and Android through each native producer. Hold a committed response, prove the
   process stops and restarts, then reconcile the original operation to one
   logical draft for the correct owner. Verify retained acknowledged state on
   paths that promise it and keep that assertion distinct from lost-reply recovery.
2. **Mobile, document provider and authorized reader.** Execute the actual current
   document journey using the product's canonical fixture and independent ledger.
   Join each mobile execution to its own same-record provider and authorized
   guest-reader observations. Verify task, permitted actor, exact document revision,
   and review receipt. Prove exactly one logical effect per selected operation.
   Track open, semantic content inspection and record-review assertions separately.
   Supply current/corrected values and exact opened bytes from the product oracle.
3. **Installed CLI and support providers.** Execute the controlled support case
   through the installed product CLI, API and worker with independent owner readback.
   Join the structured result, receipts and settled provider state on the original
   operation. Check the replay outcome and confirm there are zero new sends.

Apply the product's existing correction and stale-review rules, wrong or revoked
actor checks, interrupted upload and lost-reply recovery to the approved cases.
Record which actor, task, artifact/revision, operation and logical effect each
assertion verifies. Normalize only reviewed presentation or transport variation.
Keep identity, disclosed fields, cardinality and retained attempt outcomes exact.
Test the actual supported mixed mobile-client/provider combination and the CLI
product's approved current-only combination. Unknown, unsupported or substituted
subjects cannot borrow evidence. Record real source, artifact, device, provider,
fixture, selector, expectation, run and attempt identities and independent receipts.

Additional media modalities, new desktop workflows and broader runtime coverage
enter through the owning product's selection and an exact qualification scope.

## Optional native embedding (R49)

Only activate for an explicitly required local evaluation feature. A desktop sidecar is a valid option for interactive local use or fault containment, not an automatic daemon. A read-only versioned report consumer may suffice. If a sidecar is chosen, use restricted IPC, version negotiation, bounded messages, cancellation and lifecycle ownership; no unauthenticated localhost default and no per-row process spawn.

If an in-process bridge is chosen, define a small Kotlin-facing abstraction and platform-specific implementations. UniFFI's documented Kotlin path uses JNA; it is not automatically a Kotlin/Native iOS implementation. Kotlin/Native C interop is an alternative boundary to evaluate. Select one coherent strategy with a demonstrated cross-platform slice, not multiple experimental bridges.

The bridge contract covers explicit allocation/free ownership, closed handles, cancellation/completion races, safe threading, errors, batch APIs, numeric/time mapping, supported ABI versions and bounded inputs. Never expose Rust memory layouts/collections over a stable ABI. Keep unsafe code isolated and reviewed; catch_unwind is not isolation from aborting panics. Product capture/media payloads stay in product/platform code, not large buffers through EQM evaluation APIs.

The optional sequence is in implementation/OPTIONAL_NATIVE_COMMIT_SEQUENCE.md. Do not mark it complete or activate it simply because the mandatory EQM core is approved.
