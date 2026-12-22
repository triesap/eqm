# Evidence and trust

## Evidence flow

Policy derives exact obligations. Bindings select evidence producers. Runners
produce normalized results. EQM checks coordinate identity, result shape,
counts, freshness, retries, trust, and conflicts before evidence can satisfy an
obligation. `obligations` describes required and unresolved scope before
evidence. `check`, `matrix conformance`, and `context` evaluate retained
evidence over that scope. A display filter preserves the complete denominator.

```text
runner output -> normalized evidence -> identity/freshness/trust checks
                                      -> obligation status
```

Pass, failure, skip, filter, quarantine, retry, timeout, and malformed output
remain distinct. A pass count below policy minimum is missing. Conflicting
records, unstable retry history, expired evidence, or unverifiable identity do
not become success.

## Runner safety

Verification claims bind exact runner programs, typed arguments, approved
environment sources, and resource limits. EQM invokes the program directly.
Native development execution uses the host's ordinary process permissions.
The working-directory and file checks enforce configured path boundaries.
For configured secret-bearing runs, EQM suppresses retained streams and
rejects results containing configured secret values.

Inspect `eqm verify --dry-run` before authorizing execution. A resolved plan
identifies its selectors, targets, executables, arguments, environment
references, limits, and output destinations. Unresolved work is explicit.
An application integration supplies host policy and approval for the exact
plan. The standalone CLI is the preview entry point. An authorized execution
result separates acquisition, retained original digests, and development
policy conformance.

## Effective trust

Trust is computed from independent authority. A development acquisition
currently has effective trust `untrusted_local`. A policy can require a
higher trust level even after a successful worker run. Imported CI evidence must bind the exact
repository, target, source commit, build, artifact, profile, schema, and digest,
and its configured signature profile must verify. Replay, subject substitution,
signature tampering, and immutable-result collision are rejected.

Current verification uses the active operator configuration, its registered
verifier, the exact original and supporting material, and the evaluation
instant captured for the operation. Archived replay uses the recorded
context and produces an audit result. It supplies no current eligibility.
See the [trust operations runbook](eqm_product_v1/runbooks/TRUST_OPERATIONS.md)
for the validated offline fixture and the activation, rotation and
revocation procedures.

Inventory completeness is reported separately from eligibility. Static
`discover --inventory` reads a confined target claim with an exact adapter
pin. Executable discovery requires separate approval of the plan digest.
`reconcile` shows the assessment alongside the authored expectation.
Absence requires complete current inventory independently verified for the
expected subject. Partial, missing, or unverified observations leave absence Unknown.

## Generated state

Generated consumer state lives under ignored `.eqm/`. The local index retains
acquisition receipts, and `.eqm/results/` holds immutable originals. Publishing
the same identity and bytes is idempotent. A conflicting original fails
publication. A failed report delivery preserves committed receipts and reports
their exact digests when available.

## Waivers

A waiver is protected authored authority, not evidence. It requires explicit
scope, approvers, controls, reason, start, and expiry. It is visible in results
and may make a policy outcome conditional, but it never turns missing or failed
evidence into satisfied evidence. Automation and agents must not create,
broaden, renew, or reinterpret waivers without explicit human authority.

## Release records and attestations

A release record binds application version, build number, channel, producer,
target, repository identity, source commit, artifact digest, release time, and
claimed trust. Runtime facts and all evidence must bind the same exact subject.
The release gate reports pass, fail, conditional, or unknown based on explicit
preconditions; unknown is never pass.

`eqm attest --decision DIGEST` reads one archived decision and emits an
unsigned in-toto statement with the v2 EQM predicate. The statement identifies
the evaluated decision and input manifest. It reports recorded target and
facet outcomes, retained input references, and only the waivers the evaluator applied.
Artifact subjects follow the frozen occurrence assignments, so distinct
artifacts from different targets stay distinct. At least one recorded artifact
is required. The statement describes the recorded evaluation and confers no
release authorization.

The evidence-only form continues to emit the v1 predicate for a common exact
subject. It evaluates no waivers. Verdicts without independent verification
remain Unknown.

An operator-configured signer can sign an exact archived decision selected
with `--decision` and `--signer`. The signed result contains a DSSE envelope
whose payload is the canonical v2 statement. The signer and decision must
match the independent approval, and EQM checks the signature against the
approved public key. A signature preserves the recorded result, including
failure and unknown outcomes. Release authorization uses its separate gate.
