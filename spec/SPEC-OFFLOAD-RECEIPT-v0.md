# SPEC-OFFLOAD-RECEIPT v0.1

The compute-offload receipt spec. Every planning and execution decision emits a
serializable record; this document freezes the shapes so other implementations
can produce and consume them, and this crate is the reference implementation.

## Schemas

JSON Schema (draft 2020-12) files live in `spec/schemas/`. Golden fixtures live
in `spec/fixtures/`. The Rust conformance test
(`tests/schema_conformance.rs`) serializes this crate's own serde output for each
type and validates it against the schema, and validates every fixture.

| Type | Schema | What it records |
|------|--------|-----------------|
| `CostEstimate` | `cost_estimate.json` | prompt/completion tokens, gpu-seconds, cpu-ms, latency, quality |
| `PhysicalCandidate` | `physical_candidate.json` | one executor arm and its cost |
| `Operation` | `operation.json` | one node of a work DAG |
| `OperationDag` | `operation_dag.json` | an LLM-emitted DAG (the decompose contract) |
| `OffloadPlan` | `offload_plan.json` | the full plan: steps, rewrites, cost summary |
| `LedgerEntry` | `ledger_entry.json` | one decision: baseline vs selected, axis, cost source |
| `VerificationReceipt` | `verification_receipt.json` | a claim-verification pass over a graph |
| `ExecutionReceipt` | `execution_receipt.json` | a measured executor run: kind, executor, cost, output |
| `CascadeDecision` | `cascade_decision.json` | a calibrated model-cascade choice with its calibrator version |

## Invariants encoded in the shapes

- Every `LedgerEntry` carries `cost_source` (`static_default` or `observed`), so
  a receipt never hides whether its numbers are invented or measured.
- A relaxed quality floor is never hidden: `quality_floor_met: false` rides the
  plan step and `CascadeDecision`.
- Every `CascadeDecision` carries `calibrator_version` for replay.
- `receipt_hash` on `VerificationReceipt` and `ExecutionReceipt` content-addresses
  the record.
- `ExecutionReceipt.error` carries a typed binding failure when a consumer could
  not resolve its input; its measured quality is zero.
- `ExecutionRun.resolved_inputs` records the exact post-binding input handed to
  each executor, making a run byte-replayable.
- `LedgerEntry.injection_decision` records the synthesis-boundary packet
  choice and injected token count when resolved dependencies are present.
- Additive v0.2 fields (absent keeps the v0.1 encoding and hash):
  `ExecutionReceipt.evidence` (how the result was obtained),
  `quality_reports` (raw confidence / calibrated estimate / observed outcome,
  never a substitute for `cost.quality`), `coverage` (evaluated domain and
  omissions) and `degraded` (an explicit `permit_degraded` authorization).
  `Operation.quality_policy` (`require`, `permit_degraded`, `exploratory`) and
  `Operation.interpretation` (cache-identity dependencies) are optional;
  `PlannedOperation.blocked` records a pre-dispatch `require` refusal.
  A cache hit reuses the stored evidence, quality and coverage verbatim;
  a legacy entry without recorded quality claims quality 0, never 1.0.

The binding-specific contract is versioned alongside this document in
`SPEC-OFFLOAD-BINDING-v0.md`.

`context_query` and `context_recall` are distinct operation kinds for Theorem's
cost history. They do not grant a portable runtime access to Theorem context.

If a dispatched receipt cannot reconcile, the unresolved error receipt
retains `output.accounting_evidence` with its reservation ID and the reported
meters. These are recovery claims, not settled spend or consumable output.
A budgeted external synthesis reply rejected for telemetry or reconciliation
likewise returns `rejected_metering` with these claims. Resume does not advance
the pending checkpoint or settle the rejected claim; a corrected reply can
still be submitted against the same reservation.

## Versioning

- Additive fields are a **minor** version bump. Consumers must ignore unknown
  fields (the schemas set `additionalProperties: true`), and producers must
  default new optional fields, so a v0.n receipt is readable by a v0.m reader.
- A change that removes a field, renames a field, or changes a field's type is a
  **major** version bump and gets a new spec file (`SPEC-OFFLOAD-RECEIPT-v1`).
- Enum variants added to `OperationKind`, `ExecutorKind`, `OffloadAxis`, or
  `CostSource` are additive (minor); removing a variant is major.

## Conformance

- Reference (Rust): `cargo test --test schema_conformance`.
- Second implementation (Python): `python spec/validate_binding_output.py`
  validates the Python binding's `LedgerEntry` dict against
  `spec/schemas/ledger_entry.json`, proving the shape is not Rust-specific.

## v0.1 learned execution receipts

`ExecutorKind::Learned { executor_id, version }` serializes as
`{"learned":{"executor_id":"gate","version":"v3"}}`. Existing executor
variants, including `verification_affordance`, retain their v0 wire spelling.

`ExecutionReceipt` adds `executor_id`, `executor_version`, and `fitness`
(calibrated probability in `[0,1]`). They are required on learned invocations
and optional for older executor kinds. Each present field participates in the
receipt hash, alongside the existing latency and cost fields. Absent fields
are omitted from the hash payload, preserving historical v0 receipt hashes.
`ExecutionReceipt::computed_hash` defines the canonical payload.

Learned executors run in process and declare fewer than 100 million parameters;
registration rejects larger artifacts. They produce numbers, labels, vectors,
rankings, or structured extractions. Prose generation is outside this contract.

`ExecutionRun.learned_feedback` records executor id, version, raw confidence,
and an optional observed outcome for each invocation. Missing labels remain
unknown until verification; confidence is never relabelled as ground truth.
A below-floor result is handed forward as `learned_handoff.value`, with its
source receipt and executor identity, while excluding that arm from replanning.
Those attempt receipts are retained for accounting, not supplied as dependency
results. The operation ledger sums token, GPU, and elapsed time across
sequential attempts, adding only observed CPU time from handoffs. The terminal
receipt determines the route and quality; unobserved terminal CPU time retains
the planner's estimate. If execution stops before a terminal receipt, the
ledger retains the planned route, reports no result quality, and counts only
the work already attempted. Learned synthesis output that fails its declared
schema is refused and cannot become a dependency result or handoff input.


## Speech amendment

`LearnedDomain::Speech` admits only the named speech checkpoints at their explicit
parameter bounds. External helpers register transport metadata without pretending
to be in-process functions. A speech invocation with no quality oracle retains
absent `fitness` and declares hashed output `learned_domain: "speech"` plus
`fitness_status: "unmeasured"`; numeric cost quality is the required zero
placeholder. These observations may enter the authoritative ledger but do not
enter quality-routing buckets or calibration samples. The exception is restricted
to `tts.chatterbox` and `stt.parakeet-unified`; all other learned receipts retain
the calibrated-fitness requirement above.


### Additive CPU observation availability

`execution_receipt.cpu_time_observation` is `observed` or `unobserved`.
Omission preserves the existing v0 observed contract. The field participates
in the content hash when present. Datalog records elapsed `latency_ms` and marks
CPU unobserved; its required numeric CPU placeholder is never a measured zero.
Ledger overlays retain the preceding CPU estimate, and cost learning excludes
unobserved CPU samples from both EWMA and quantiles while learning the other
observed components. A real observed zero remains a valid CPU sample.
