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

## Campaign authority follow-up

Separate gate review of `7048baf832cfb5e7f9ab2f3402283ce4195d40f7`
found that a development report could supply evidence to a trusted evaluation
when both histories were equal. A report now retains the immutable semantic
context of its selection. Both evaluator paths check that context and the typed
history before the campaign can contribute evidence to a facet decision or waiver.
Independently derived contexts with equal graph, policy, authority, expectations
and all other frozen inputs remain interchangeable. Expected manifests within
each coordinate form a conjunction and are stored in canonical source order.

The exact-scope regression selects the same retry history in both candidate-local
Development and trusted Pull Request contexts. The trusted selection retains its
contributing waiver. Applying the development report in the trusted context leaves
the facet unknown and unable to contribute a waiver. Both evaluator paths agree
on the rejected report and affected target decisions.
With two frozen manifests supplied in opposite orders, both evaluators retain
the matching campaign and the waiver still contributes.

Campaign reports share the frozen context with their universe. The eight
universe accessors that read that context now require runtime calls.
The workspace has no constant-context callers of those accessors.

The follow-up passed the focused exact-scope regression, formatting, locked
workspace compilation and strict workspace Clippy under Rust 1.99.0. The
engine and application gate passed 336 executions across 33 summaries.
The standard gate passed 993 executions across 92 summaries, including seven
end-to-end executions. Both test gates had zero failures and zero ignored tests.
Independent local source and evidence review accepted the follow-up and
matched all eight changed Rust files to the final tested manifest.

## Gate

Separate independent complete-universe and reference-evaluator review accepted
`ff2fd6dbbaa617a2df2c35c5ef24bbfb47cfac88` before S077. The review matched final source
and receipts and confirmed the provider-only, campaign authority, captured
clock, full comparison manifest and seven-kind reference controls. All native,
operational, trust-provider, persistence and release acceptance gates retain
their original scope.
