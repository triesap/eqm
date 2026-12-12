# S076 complete-evaluator gate repair

Baseline `333591897eb76e6358e759e288020a1018494258`. The separate
complete-universe and reference-evaluator review withheld acceptance of S077.
This repair retains the original S076 adversarial results and addresses the
local defects recorded at that review.

- A provider-only scenario can admit its exact authored participant manifest
  through an actual assigned and participating execution target. The verified
  scope still contains the provider occurrence and its full subject identity.
- The participant evaluator binds the typed history to the independently
  selected campaign before computing conformance or a waiver. An unavailable
  or nonmatching campaign leaves the decision unknown.
- Precise facet evaluation applies the composed maximum age and explicitly
  supplied future skew to the actual selected observations at the captured
  evaluation instant. A previously fresh input cannot keep expired evidence
  current. Missing skew and unsupported captured instants remain unresolved,
  including when a selected campaign has no observations.
- Comparison requires equality with the full checked manifest, including its
  ID and revision. The same alternate manifest across every occurrence
  cannot support a conclusion naming the checked manifest.
- The whole-decision reference fixtures now cover all seven evidence kinds.
  The added controls include snapshot success and failure, independently
  observed structural mismatch, manual review success and rejection, and
  an exact release reference with or without its independent receipt.

## Verification

| Repository verification command | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo check --workspace --all-targets --locked` | Passed under Rust 1.99.0 |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed |
| `cargo test --all-targets --locked -p eqm_engine -p eqm_application` | 336 passed across 33 summaries |
| `cargo xtask check` | 993 passed across 92 summaries, including seven end-to-end executions |

Both test gates had zero failures and zero ignored tests. Only the final
source candidate's receipts count toward qualification. Independent local
source and evidence review accepted the repair and matched all nine
changed Rust files to the tested manifest.

## Gate

S077 remains held until separate independent acceptance of the committed
repair. All native, operational, trust-provider, persistence and release
acceptance gates retain their original scope.
