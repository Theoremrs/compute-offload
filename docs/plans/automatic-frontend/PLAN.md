# Automatic semantic frontend: implementation plan

Governing design: [ARCHITECTURE.md](ARCHITECTURE.md). This plan names the units,
their acceptance checks, and the parts that cannot be qualified yet.

## Ownership

| Owner | Holds |
| --- | --- |
| compute-offload `src/frontend` | Detection cascade, capability index, structural lowering, focused formulation, grounding, execution to evidence and unresolved obligations |
| compute-offload `bins/offload-mcp.rs` | `offload` / `offload_resume` tools over the same frontend |
| Theorem harness | When the frontend runs (proxy stage, native agent loop), model access for formulation, authority and policy, host lowerers (SQL, Cypher, query IR) |

## Units

### p1-core: frontend core (compute-offload)

Accepted when:

- A conversational task compiles to `Pass` with no model call, and the detection
  record names the stage that decided.
- An explicit operation DAG in the task's structured input lowers
  deterministically and executes to evidence carrying receipt handles.
- A task that retrieves a capability yields a formulation request whose schema
  and prompt carry only the selected operator kinds; resuming with an emission
  validates it, rejects unselected kinds, and executes it.
- An emission of `{"operations": []}` is an explicit pass.
- Model-routed, failed, or blocked operations surface as unresolved obligations,
  never as evidence.
- The grounding keeps the task's own objective verbatim; a model restatement is
  recorded beside it, never in its place.

### p2-index: semantic capability index (compute-offload)

Accepted when:

- Every `OperationKind` has one descriptor: description, problem classes,
  preconditions, input guidance, assurance (evidence class), limitations, and
  examples.
- Availability comes from the executor registry and `capabilities::report`;
  an unavailable kind is never selected for formulation.
- Lexical retrieval uses the `bm25` crate (stemming and stopword tokenizer)
  rather than a hand-rolled ranker; a host `Embedder` port can add a semantic
  score without changing the cascade.
- The per-kind decomposer vocabulary lives in one place, and
  `DECOMPOSE_SYSTEM_PROMPT` is assembled from it byte-for-byte unchanged.

### p1-mcp: MCP tools (compute-offload)

`offload` compiles and, when ready, executes a task; `offload_resume` accepts a
formulation emission. Both are exercised by the stdio integration test.

### p1-theorem: harness integration (Theorem)

- Resync the vendored compute-offload.
- Move the theorem-proxy `OffloadStage` onto the frontend: the learned gate
  becomes the learned scorer, the HTTP decomposer becomes the formulation
  transport, SQL / Cypher / query IR become host structural lowerers.
- Run the frontend before inference in the in-product agent loop, with explicit
  pass-through.

Accepted when:

- The harness's `compute_operation` tool offers `offload` and `offload_resume`;
  a formulation state persists under a tenant-scoped ref, resume refuses an
  edited state or another tenant's ref, and an executed outcome persists once,
  unaccepted.
- The native agent loop calls `offload` before its first inference. Evidence
  reaches the first model request as a cited context block; a formulation
  request is shown only when the model can call `compute_operation` to resume
  it; a pass, an unavailable harness, or a public visitor leaves the turn as it
  was.
- In the proxy, explicit structure lowers before the gate is asked (operation
  DAGs through the frontend's own lowerer; SQL, Cypher and query IR through a
  host lowerer that reports its own malformed input as
  `FrontendError::HostLowering`). Conversation that retrieval does not
  nominate passes with no gate call. The gate scores only nominated tasks, and
  the decomposer receives the focused formulation prompt, its emission
  accepted through `resume`. Execution lanes, receipts, cost recording and
  evidence binding stay in the proxy.

### p3-exact: qualified deterministic lowering

Deterministic lowerers for numerics, sets, graph operations and constraint
checks, each with reference comparisons and an objective-preservation check.

The built-in order is `operations`, `numeric_calculation`,
`set_intersection`, `graph_shortest_path`, and `constraint_check`, followed
by host lowerers. The first recognized key decides before capability retrieval.
Each key takes the corresponding operation's input. Numeric calculation uses
the existing `rational_si_units_v1` request. Set intersection requires `left`
and `right` ID arrays. Shortest path uses the host's graph snapshot and takes
`source`, `target`, and an optional `max_depth` (default 8, maximum 256).
Its cost is the sum of one minus each edge's confidence. Constraint checking
accepts a claim array, SMT-LIB script, or their canonical wrapper with
an optional solver override. Execution requires a supported installed solver.
See the [operation contract](../../../spec/decompose-contract.md).

### p4-adaptive: adaptive execution

Lowered DAGs that contain `neural_synthesis` run through the resumable executor,
so model-bound fragments return as synthesis requests and exact fragments keep
their evidence; cross-turn reuse through the computation cache.

On `Frontend::offload` and `offload_resume`, an outcome can carry
`pending_synthesis` beside the exact evidence produced so far. A Rust host
can use `ObligationOutcome::resume_synthesis` with the correlated replies.
The existing resumable APIs handle durable checkpointing and append-only
fragments. Over MCP, pass the pending state and replies to `resume_plan`
with the original session ID. A successful synthesis is kept in the run's
receipts for dependent operations. The evidence list still cites the work
that the executors established.

For cross-turn reuse, the host selects a recorded artifact and nominates
its current dependency versions to `FileDependencyCache::lookup_exact_computation`.
A fresh numeric or set result with exact evidence can seed that turn's
planner cache. Changed inputs, dependencies, and operations with unresolved
bindings must execute against their current inputs.

## Blocked

- **p5-learned (learned opportunity detection).** The scorer port exists in
  p1-core, but qualifying a trained scorer needs independently evaluated
  episodes that do not exist yet.
- **p6-procedures (procedure acquisition).** Needs recorded workloads with
  accepted outcomes to mine parameterized procedures from; none are recorded yet.

## Evaluation

The three configurations in the architecture (direct model, explicit tool,
automatic frontend) are compared once p1-theorem lands, because only the
harness sees real task traffic.
