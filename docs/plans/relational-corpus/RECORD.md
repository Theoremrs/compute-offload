# Relational corpus profile

The implementation starts at `b48f762` on `main`. It adds an independent,
optional `relational` feature. The [profile contract](../../../spec/SPEC-RELATIONAL-CORPUS-v1.md)
defines scoped admission, exact scalar values, whole-source lineage, and limits.

## Implementation

- `FileCorpus` resolves the exact table revision through the current run and
  scope grant. The profile checks source representation, declared schema,
  and encoded size before materializing the table, then checks the grant
  again before returning a result.
- The Arrow IPC adapter checks file ranges, schema, row and batch counts,
  and validity buffers before building the in-memory relation. DataFusion
  evaluates typed predicates and projection over that relation. The host
  reconstructs ordered results with exact values, source ordinals and the
  corpus lineage.
- The Cargo lock pins DataFusion 55.2.0, with Arrow 59.3.3 and the resolved
  DataFusion components. The exact-only and benchmark dependency trees
  stay clear of the optional profile.

## Verification

- The x86_64 Linux Sprite ran Rust 1.96.1. All eight public profile tests
  passed with real Arrow files and DataFusion. They cover exact integer and
  decimal values, null semantics, order and citations, grant errors,
  malformed input, output limits, and stable receipts.
- The focused engine regression passed for inconsistent validity metadata.
  The exact-only suite passed 219 tests, including typed profile unavailability.
- Feature Clippy and rustdoc passed with warnings denied. The separate
  relational CI job runs the public profile tests, the Arrow validity
  regression and Clippy.

## Remaining gates

This slice qualifies the bounded scalar Arrow portion of T32. Workload-scale
scans, durable relation artifacts, joins, aggregation and Substrait negotiation
remain open. A public MCP query requires a host-issued corpus grant resolver.
