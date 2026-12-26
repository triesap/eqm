# Shadow rollout, release authorization and rollback

## Before enforcement

DEV-036 sets macOS arm64 on the approved workstation as the initial EQM support and release host. Qualify the product and device matrix at its owning steps.

Record exact protected expectations, evaluator artifact/configuration, required target/provider/scenario scope, supported mixed-version cohorts, signer/verifier authority, exact artifact identities, destination/channel, validity and allowed deviation policy. Run the final supported-host/native/product/security/crypto/storage gates. Assign accountable reviewers/operators.

Use shadow mode first. Compare EQM decisions with independently reviewed expected outcomes for representative passing and deliberately failing cases, including deleted requirements, wrong subjects, missing end-to-end evidence, failed manual review, duplicate attempts, expiry, unverifiable runtime facts and unauthorized waivers. Investigate discrepancies; do not adjust expectations merely to match the code.

`eqm release check` reports a shadow assessment. Its JSON verdict and exit code describe the evaluation result even when enforcement is unavailable. A passing assessment alone grants no promotion admission.

## Enforcement activation

The deployment integration starts in shadow. An authorized operator supplies independent approval from protected operator state for the exact measured environment, deployment integration, evaluator artifact and version, effective configuration, authority, policy, trust, destination, channel and any permitted transformation policy. The integration compares its own measurements with that approval. Missing product, host or identity evidence means remain in shadow. CLI inputs and verdicts cannot activate enforcement.

## A release

Prepare the candidate subject manifest and approved plan; acquire/import evidence under independent worker authority; freeze inputs; evaluate complete scope; establish current acceptance; optionally sign the decision; request protected authorization. Validate every mandatory verification input. Conditional acceptance needs exact permitted deviations; unknown never authorizes.

The existing deployment integration validates the authorization against actual artifacts, destination, channel and time. At commitment it rechecks the live configuration and supplies fresh operation facts and time to the enforcement gate with the validated exact or transformed promotion. It commits only the admitted operation. Transformed artifacts require approved verified provenance or reevaluation. EQM supplies the records and admission checks. The deployment integration owns the effect.

Post-deployment receipts/observations feed a later conformance evaluation. Do not require impossible future observations in initial readiness or construct circular evidence/decision digests.

## Rollback

On suspected evaluator/trust/store correctness failure, pause promotion or restore the previously reviewed evaluator/authority using tested compatibility/recovery procedures. Preserve current and historical decisions for diagnosis. Never replace verification with producer claims, disable subject checks, auto-waive failures, or map unknown to pass for availability.

Revert active enforcement with the exact approval that activated it, and withdraw the activation in the protected operator state so a restarted integration also stays in shadow. After reversion, previously validated promotions require a fresh operational admission under a newly approved activation.

## Final records

Record actual decision/input/authorization/deployment references, exact artifacts/configuration, contributing waivers, current-acceptance context, independent review, commands/results and remaining platform gaps. Separate software readiness from operational permission. No part of this runbook grants blanket live signer, publishing, or deployment access.
