# Sigstore staging fixtures

The unmodified payload and bundle are copies of the public sigstore-python
Rekor v2 staging sample as distributed by sigstore-rust in revision
`a8e4012003b7a8eb0de0f82ee6cf085723b1875f`. They are licensed under Apache-2.0,
provided with EQM in `LICENSE-APACHE`. The staged certificate and signature
are public test material. [Pinned upstream files](https://github.com/sigstore/sigstore-rust/tree/a8e4012003b7a8eb0de0f82ee6cf085723b1875f/crates/sigstore-verify/test_data/upstream/sigstore-python)

| File | SHA-256 |
|---|---|
| `staging-rekor-v2.txt` | `15f67246115921bb7c1de0e7e9e9275c8016dc254a0c009888944b7ed3644aaa` |
| `staging-rekor-v2.txt.sigstore.json` | `da456609abfaaf8f088bc52c8d365127e4651f70f09e31a260a84fb73c8f7a67` |

The test pins the staging root shipped in sigstore-trust-root 0.18.0.
Runtime verification requires explicit trust inputs from the operator.

The linked backend exercises the unchanged signature with the expected
signer and issuer, and rejects a different identity, issuer, or root pin.
The protected application test checks the same offline original alongside
builder, subject, material, time, configuration, and evaluator controls.
The admitted evidence test refuses an attempt absent from the declared
execution. It also refuses to import a checked receipt for a different
original from a second execution into a fresh SQLite store. Historical
replay of the staging bundle preserves unresolved release eligibility.
Live identity and network verification remain unconfigured in these tests.
