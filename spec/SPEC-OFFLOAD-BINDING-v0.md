# SPEC-OFFLOAD-BINDING v0

This document freezes the result-binding convention used by operation DAGs and
execution receipts. It is versioned alongside `SPEC-OFFLOAD-RECEIPT-v0.md`.

## Wire form

```json
{ "$from": "producer-operation-id", "path": "/output/member" }
```

- A binding may appear at any depth in an operation's `input_key`, including
  inside objects and arrays.
- A binding object contains exactly `$from` and `path`.
- `$from` is a non-empty operation id in the same DAG.
- `path` is an RFC 6901 JSON Pointer into the producer's
  `ExecutionReceipt.output`. The empty string selects the whole output.
- Resolution replaces the complete binding object with the selected JSON value.

## Dependency semantics

Every `$from` derives a dependency edge from the consumer to the producer.
Explicit entries in `dependencies` remain legal. Explicit and derived edges are
deduplicated before cycle detection. An absent target is rejected as
`unknown_binding_target`; cycles introduced only by bindings are rejected the
same way as explicit dependency cycles.

## Execution semantics

Operations execute in deterministic topological order. Before an executor runs,
its `input_key` is deeply resolved against receipts accumulated so far. The
resolved value is stored in `ExecutionRun.resolved_inputs[operation_id]`.

Resolution never inserts `null` and never panics. A consuming operation receives
a zero-quality `ExecutionReceipt` with one of these typed errors:

- `unknown_producer { operation_id }`: no producer receipt exists.
- `path_missing { operation_id, path }`: the RFC 6901 pointer does not resolve.
- `producer_failed { operation_id }`: the producer receipt is an error.

## Synthesis boundaries

When a `neural_synthesis` operation has completed dependencies, context is
built from the **resolved** typed input (`context::ResolvedContext`), pairing
each declared binding with its resolved value and producer receipt. Exact and
earlier model outputs are both retained; `false`, `0` and `null` survive.
`context::ContextPacket::pack` fits facts under the configured token budget in
declared order; every dropped fact becomes an `Omission` carrying its producer
and pointer so a host can reopen it. `CostWeights::decide_injection` compares
CPU work plus injection plus residual synthesis against pure synthesis.

- On `offload: true`, the host synthesis executor receives the rendered packet:
  the instruction, one fact per line labeled with its evidence class (and
  quality/coverage for non-exact evidence), an omission notice, and a residual
  instruction describing the evidence actually supplied. The injected token
  count is priced on the synthesis ledger entry.
- On `offload: false`, the executor receives the resolved input unchanged.
- The `InjectionDecision` is recorded on the synthesis `LedgerEntry` in both
  cases.
- A producer whose receipt carries `error`, `blocked` or `budget_refused` is a
  `producer_failed` binding error regardless of its numeric quality.

## Replay fields

`ExecutionRun` adds:

- `resolved_inputs`: exact executor inputs after binding and FactBlock shaping.
- `calibration_samples`: model confidence/outcome samples captured on resume.

`ExecutionReceipt` adds optional `error`. `LedgerEntry` adds optional
`injection_decision`. These are additive v0 fields; old consumers must ignore
them when absent.
