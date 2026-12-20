# Trust activation, rotation and current acceptance

## Initial activation

1. Resolve [Q04](../implementation/OPEN_QUESTIONS.md#q04--production-verification-and-signer-authority)
   for the selected environment. Record the operator, issuer and exact
   credential kind and identity, repository scope, purposes, builder
   parameters, approved signer provider, and original trust material.
2. Pin the protected baseline, measured evaluator artifact, evaluator
   configuration, selected verifier identity and artifact, and the
   verification policy digest. The protected launcher supplies the
   configured verifier instance. Its verifier declaration covers every
   required verification dimension.
3. Qualify the proposed configuration with the offline suite and exact
   authorized environment subjects. Exercise absence of material,
   expired or revoked material, and mismatched authority. Capture current
   results, supporting originals, and independent review. Keep signer
   access and writes to authority or the evidence store outside workers.
4. Resolve [Q15](../implementation/OPEN_QUESTIONS.md#q15--operational-ownership-and-activation-evidence)
   with named owners, access evidence, shadow review, and an explicit
   activation disposition before enabling operational enforcement.

### Validated fixture configuration

The Rust integration fixture in
`crates/eqm_application/tests/support/configured_baseline.rs` builds
`ProtectedAuthorityConfiguration` with `ProtectedBaseline` authority.
The associated `selection_preparation` test binds the exact instance and
builds a separate `VerificationPolicy`. These values are test placeholders.

| Input | Offline example |
| --- | --- |
| Evaluator | `producer://release/test_baseline/test-evaluator` with fixture version `0.0.0-test` and exact fixture artifact and settings digests |
| Verifier | `producer://release/test_baseline/test-verifier`, exact fixture artifact digest, and `VerificationDimension::ALL` |
| Baseline | `project_baseline_expectations` over the selected fixture graph, scope, policy, profiles, and expected selections |
| Verification policy | `VerificationPolicy::digest()` over exact subject and builder expectations, scoped signer grant, material digests and roles, authenticated-signature age limit, and material validity windows |
| Original material | Public Sigstore staging bundle and root, and independently pinned fixture revocation snapshots |

The selected configuration and the verifier instance are supplied by the
operator capability. The fixture uses typed construction and currently
ships without an administration command or a production configuration file.

## Rotation or trust change

1. Create a successor configuration and pin the exact new root, grants,
   revocation snapshot, verifier/evaluator artifacts, and material
   validity intervals that apply. Include the cutover instant and
   disposition of the old signer or root in the approval record.
2. Rehearse the successor in isolation. Confirm that the selected
   successor verifies an approved current subject with its allowed
   signer/material. Confirm old or revoked inputs fail whenever the
   successor policy excludes them. Keep historical originals, exact
   configuration and verifier identity according to retention.
3. After approval, switch the launcher to the exact successor and
   reevaluate affected current decisions at a freshly captured instant.
   Invalidate current acceptance or caches keyed to the old trust context.
4. For an audit, replay under its archived configuration, original
   bytes, and archived evaluation instant. Record the distinct historical
   result. Use the active configuration and freshly established current
   eligibility for every new authorization.

The offline fixture replaces the pinned revocation snapshot in both the
required material set and the material validity map, then pins the new
policy digest in a separately prepared operator configuration. The old
snapshot leaves current revocation unresolved under the replacement
policy. The new snapshot rejects the fixture credential. Replaying the
original configuration retains its archived result.

## Revocation/compromise

Suspend affected current authorization while impact is uncertain. Identify
decisions and evidence bound to the affected signer, root, builder, or
evaluator through the retained provenance. Pin the reviewed replacement
material and rerun current verification. Record the current reason and
preserve the archived receipts. Missing required material leaves the check
unknown and blocks authorization. Restore authority through the approved,
independently reviewed path.

## Signing versus authorization

Sign only an exact selected decision under explicit signer authority.
Signed failed and unknown decisions are audit artifacts. Release
authorization requires a current eligible outcome and exact subject and
destination checks through the protected action. Ordinary report reads
have no signer authority.

## Required evidence

Keep actual command names and protected configuration paths in the
environment's operator record. Retain raw payload and bundle references,
checked dimensions, verifier and authority identities, evaluation time,
material digests and windows, test results, review, and unresolved
limitations. Keep private key material under the approved signer provider.
