# Local conformance benchmark

Run `cargo xtask benchmark` to measure the scale, populated development, and
verified deployment fixtures. The scale worker uses the production manifest
loader, graph finalization, canonicalization, and affected-set analysis for
10,000 units and 100,000 requirements. The populated fixture exercises native
history, MCP context, complete conformance, and recovery after index contention.
The benchmark reports stage latencies, resident memory sampled through `ps`,
and generated fixture storage growth.

On the declared macOS arm64 workstation configuration, `cargo xtask benchmark`
checks the measured limits and fails on a breach. Other configurations report
that the host is outside the qualified budget. The [S190 report](../../docs/eqm_product_v1/implementation/reports/S190.md)
records the qualified configuration, declared fixtures, and measured limits.
