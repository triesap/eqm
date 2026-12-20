# ADR-0004: Protect independent authority and use real verification

**Status:** Accepted. **Date:** 2026-09-26. **Requirement links:** R23,R24,R25,R26,R64.

## Context

The existing EQM repository has useful typed/pure boundaries but incomplete orchestration. The user's product spans Rust CLI and KMP desktop/mobile roles, with independently produced conformance evidence. The approved pressure test requires accurate claims and explicit safety boundaries rather than architectural theater.

## Decision

Protect expectations and grader independently of candidate; verify every mandatory input dimension with reviewed cryptography. Sigstore bundle integration is the default direction, not a granted live identity.

## Consequences and rejected shortcuts

A scalar trust claim, serialized verified flag or synthetic test signer is not production authority. Exact providers/credentials remain gated.

## Verification and implementation

Use the matching requirements in implementation/TRACEABILITY.md to find acceptance cases and ordered commits. The choice is approved as intent, not verified implementation. Record actual public API/host/dependency decisions in a follow-on implementation ADR when the plan calls for discovery; owner-controlled values in OPEN_QUESTIONS.md remain unresolved.

## S121 implementation decision

Use the in-process `sigstore-verify` 0.18.0 crate through an application-owned
backend. The workspace manifest pins the version and the lock records the
exact registry graph. The applicable configuration disables the crate's
default features and enables its AWS-LC provider. The resolved verifier graph
excludes TUF, online trust-root retrieval and TLS clients. The backend takes
exact bounded payload and bundle bytes and a separately pinned explicit root.
Its policy requires the configured signer and issuer and retains upstream
certificate, transparency and certificate-transparency checks.
[Release source](https://github.com/sigstore/sigstore-rust/tree/a8e4012003b7a8eb0de0f82ee6cf085723b1875f)

Use of the in-process library avoids an extra verifier executable, tool
installation or invocation contract. The application keeps verifier types
within the backend and retains its existing protected verification interface.
Typed evidence relationships and durable results remain with their owning
steps. Q04 owns actual trust roots, signer authorization and operating evidence.

The license gate records version-specific ISC and BSD-3-Clause allowances
for the seven resolved packages requiring them. Redistribution must retain
the applicable notices. The workspace also pins patched serde_json 1.0.157
and replaces unmaintained Chrono with the Jiff 1.1.1 already resolved for
Sigstore. The timestamp transition preserves the v1 wire form and the
separate v2 rules. [ISC](https://spdx.org/licenses/ISC.html) · [BSD-3-Clause](https://spdx.org/licenses/BSD-3-Clause.html) · [Chrono advisory](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)
