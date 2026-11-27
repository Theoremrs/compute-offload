# Decompose contract (operation DAG emission)

This is the wire contract a language model targets to hand work to the planner.
The model emits a JSON operation DAG; `validate_operation_dag` turns it into
typed operations; `decompose_and_plan` validates then plans. The reference
implementation lives in `src/decompose.rs`.

## Wire shape

```json
{
  "operations": [
    {
      "operation_id": "unique-stable-id",
      "kind": "graph_page_rank",
      "description": "short human description",
      "input_key": { "any": "json or a result binding the executor needs" },
      "estimated_rows": 100,
      "selectivity": 0.1,
      "quality_floor": 0.7,
      "fusion_key": "optional-batch-key",
      "dependencies": ["other-operation-id"]
    }
  ]
}
```

Only `operation_id` and `kind` are required per operation. All other fields have
defaults (`description: ""`, `input_key: null`, `estimated_rows: 1`,
`selectivity: 1.0`, `quality_floor: 0.0`, `fusion_key: absent`,
`dependencies: []`, `candidates: []`).

## Kinds

| kind | axis | executor arm |
|------|------|--------------|
| `predicate_filter` | predicate pushdown | PredicateExecutor |
| `datalog_derivation` | symbolic offload | DatalogExecutor (rustyred-datalog: Compiled or Runtime) |
| `probabilistic_reliability` | symbolic offload | ReliabilityExecutor (Beta-Bernoulli) |
| `numeric_calculation` | symbolic offload | exact rational SI numerical profile |
| `constraint_check` | symbolic offload | SMT executor (Z3 or cvc5 subprocess) |
| `constraint_optimize` | symbolic offload | Pumpkin (`cp`) or Aries temporal scheduling (`aries`) |
| `equality_rewrite` | symbolic offload | RustyRedDB equality engine (versioned pure expression profile) |
| `unary_synthesis` | symbolic offload | host-attested cvc5 SyGuS deployment (fixed unary integer grammar) |
| `graph_page_rank` | symbolic offload | GraphExecutor |
| `graph_community` | symbolic offload | GraphExecutor |
| `graph_shortest_path` | symbolic offload | GraphExecutor |
| `verification_check` | verification offload | VerificationExecutor |
| `code_synthesis_surrogate` | computation reuse | cache |
| `code_exec` | symbolic offload | host sandbox (no shipped executor) |
| `neural_synthesis` | model cascade | cheap or expensive model |

`constraint_check` has two canonical input forms: a raw array of
`{claim_id, formula}` values, or a raw SMT-LIB2 script string. Claim-set input
uses each `claim_id` as the exact SMT assertion name and rejects duplicate
identifiers before execution, so every `expected_core` entry is an original
`claim_id`. Script assertions without `:named` receive deterministic generated
names. An object wrapper with `claims` or `script` is also
accepted when the operation needs a `solver` override (`backend` set to `z3`
or `cvc5`, an optional lower `time_limit_ms`, and an optional pinned `seed`).
Executable paths and process arguments are never accepted from an operation.
User `set-option` and query commands are rejected with the typed
`DisallowedCommand` validation error; the executor owns limits and the
dialogue.

`constraint_optimize` accepts the Pumpkin templates `pack`, `schedule`, and
`assign`. Valuation fields ending in `_scaled` use fixed milli-units (scale
factor 1000).

The `temporal` template invokes the pinned Aries solver when built with
`--features aries`. It minimizes makespan over fixed tasks and returns the
agent, start, and end for each task. Durations, bounds, and half-open calendar
windows use the same relative time unit. Each task names eligible agents and
may declare a pinned agent or start, precedence constraints, resource demands,
and an exclusive group. Each agent and shared resource has a cumulative
capacity. The input must declare a finite horizon. The Rust `temporal::LIMITS`
constant and receipts publish the numeric, model-size, and search limits.

`optimal` carries an independently validated assignment and solver-reported
optimality. A `feasible` receipt puts a validated incumbent in `incumbent` for
explicit host admission. `infeasible`, `unknown`, `invalid`, and `unavailable`
are distinct outcomes. The scheduling receipt tracks wall-clock latency,
solver work units, and input/output identity separately from mathematical proof
and semantic quality. All disabled-`aries` builds return `unavailable` for
`temporal`.

Receipts from the native `constraint_optimize` adapters carry a shared
`solver_fidelity` object beside the legacy keys. This includes the
unavailable-Aries receipt, but not generic planner or budget refusals that did
not reach a solver adapter.

- `termination` is the stop the backend actually reached: `optimal`,
  `limit_reached` (with the configured allowance, never measured elapsed time),
  `infeasible`, or `unknown`. `not_run` identifies an admission refusal or
  unavailable backend. `adapter_failed` identifies a failure to produce a
  usable solver result without asserting whether search ran.
- `solution_availability` is `available`, `proven_none`, `undetermined`, or
  `not_searched`. `proven_none` means the backend reported infeasibility, not
  that a certificate was independently checked. A search that stops without a
  candidate is `undetermined`, never a claim that no solution exists.
- `gap` is `exact` with `absolute: 0` and the objective's unit at a reported
  optimum, `unbracketed` where the run left a one-sided incumbent and the pinned
  backend reports no second bound, and `not_applicable` otherwise.
- `residuals` says whether `constraint_slack` carries per-constraint numbers
  (`recorded`), only the arm's structural validation (`validation_only`), or
  nothing (`not_applicable`, because the outcome has no candidate).
- `certificate` says whether `proof` is absent (`absent`) or a stored artifact
  whose content address and length are verified on retrieval but whose contents
  are not checked (`stored_unchecked`). A missing certificate is never inferred
  from a status word.

The adapters derive `status` from `termination` and `solution_availability`.
Adapter faults use the existing `unknown` word; `invalid` denotes refused
input. The Pack, Schedule and Assign executor rejects backend results whose
template, candidate, objective, residuals or proof reference contradict the
declared fidelity. This is a consistency check, not mathematical verification.
No shipped template admits an unbounded objective. An adapter for a profile
that does admit one must report unboundedness separately.

### Equality rewrite

Submit this operation through Rust `execute_operations` or MCP `execute_plan`:

```json
{
  "operation_id": "simplify",
  "kind": "equality_rewrite",
  "input_key": {
    "profile": "i64_add_zero_v1",
    "expression": {"add": [{"integer": "9007199254740993"}, {"integer": "0"}]},
    "max_iterations": 4
  }
}
```

The expression is a tree of `{"integer":"<decimal>"}` and
`{"add":[left,right]}`. Integers are canonical signed 64-bit decimal strings
so they survive JSON readers that use IEEE-754 numbers. The profile preserves
checked signed addition (an overflowing expression is not made defined), but
does not evaluate sums. Its only rule is `x + 0 → x`. It accepts up to 127
expression nodes within the shared 64-level JSON limit and `max_iterations`
from 1 through 16. The rule merges existing terms rather than creating new ones.
There are no caller-supplied programs, effects, cost functions or query plans;
no model, cache or alternate engine is selected as a fallback.

An optional `expected_rule_pack` SHA-256 digest pins the installed rule pack
before dispatch. A `candidate` result records the typed input and selected
expression, engine revision, rule-pack and additive cost-model identities,
observed counters, and `FixedPoint` or `IterationLimit`. A candidate found at the
iteration limit is not a fixed point. The engine checks that input and candidate
are in the same e-class. This is neither a derivation trace nor an independent
proof; the extracted cost is not measured runtime savings. The receipt measures
wall latency, not CPU time. This in-process profile does not enforce a separate
wall-time or memory limit.

`invalid_input`, `stale_rule_pack`, `unavailable` (for a custom registry without
the adapter), and `engine_failure` return an error without a candidate.
Rejections by the installed adapter name its revision; a stale-pack rejection
also returns `installed_rule_pack`. Rust hosts using a selective registry can
register `compute_offload::executors::EqualityExecutor`.

## JSON Schema (draft 2020-12)

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "OperationDag",
  "type": "object",
  "required": ["operations"],
  "properties": {
    "operations": {
      "type": "array",
      "minItems": 1,
      "items": {
        "type": "object",
        "required": ["operation_id", "kind"],
        "properties": {
          "operation_id": { "type": "string", "minLength": 1 },
          "kind": {
            "type": "string",
            "enum": [
              "predicate_filter", "datalog_derivation", "probabilistic_reliability",
              "constraint_check", "constraint_optimize", "graph_page_rank", "graph_community",
              "graph_shortest_path", "verification_check", "code_synthesis_surrogate",
              "code_exec", "neural_synthesis", "equality_rewrite"
            ]
          },
          "description": { "type": "string" },
          "input_key": {},
          "estimated_rows": { "type": "integer", "minimum": 0 },
          "selectivity": { "type": "number", "minimum": 0, "maximum": 1 },
          "quality_floor": { "type": "number", "minimum": 0, "maximum": 1 },
          "fusion_key": { "type": "string" },
          "dependencies": { "type": "array", "items": { "type": "string" } }
        },
        "additionalProperties": true
      }
    }
  }
}
```

### Result bindings

A prior result may be substituted anywhere inside `input_key`:

```json
{ "$from": "producer-operation-id", "path": "/rfc6901/json/pointer" }
```

Objects and arrays are walked recursively. `path` uses RFC 6901 JSON Pointer;
the empty string binds the producer's entire `ExecutionReceipt.output`.
Binding objects contain exactly `$from` and `path`. Every `$from` derives a
dependency edge. Repeating that edge in `dependencies` is legal and deduplicated.

Beyond the schema, `validate_operation_dag` enforces structural rules the schema
alone cannot: explicit and binding-derived dependencies must reference an
`operation_id` present in the same DAG, binding objects must be well formed, and
the combined dependency graph must be acyclic.

## Validation rules and rejections

`validate_operation_dag` returns a typed `DecomposeError` for each failure:

- `not_an_object`, `missing_operations`, `operations_not_array`, `empty_operations`
- `invalid_operation { index, reason }` (not an object, missing `kind`, or serde failure)
- `missing_operation_id { index }`
- `unknown_kind { index, kind }`
- `quality_floor_out_of_range { operation_id, floor }`
- `duplicate_operation_id { operation_id }`
- `unknown_dependency { operation_id, dependency }`
- `invalid_binding { operation_id, pointer, reason }`
- `unknown_binding_target { operation_id, target }`
- `dependency_cycle { involved }`

A DAG that validates is guaranteed to topologically order in the planner without
the reorder fallback firing.

## System prompt

The exact prompt the reference uses is `decompose::DECOMPOSE_SYSTEM_PROMPT`. The
host appends the natural-language task and expects only the JSON object back.

## Worked examples

Eleven examples spanning the three cost-test buckets. Bucket 1 is pure symbolic
(the exact CPU answer, no synthesis). Bucket 2 is the model-only control where
offload cannot help (its delta near zero is the proof the offload causes the
bucket 1 and 3 deltas). Bucket 3 is mixed (predicate pushdown plus offload plus
one synthesis). These match `decompose::worked_examples()` and are exercised as
golden tests.

### Bucket 1: pure symbolic

1. `b1_pagerank` rank nodes by centrality:
```json
{ "operations": [ { "operation_id": "rank", "kind": "graph_page_rank", "estimated_rows": 500 } ] }
```

2. `b1_transitive_closure` derive reachability:
```json
{ "operations": [ { "operation_id": "reach", "kind": "datalog_derivation",
  "input_key": { "edges": [["a","b"],["b","c"]] } } ] }
```

3. `b1_reliability` source reliability posterior:
```json
{ "operations": [ { "operation_id": "rel", "kind": "probabilistic_reliability",
  "input_key": { "corroborations": 8, "contradictions": 2 } } ] }
```

4. `b1_predicate_only` keep rows above a threshold:
```json
{ "operations": [ { "operation_id": "flt", "kind": "predicate_filter",
  "estimated_rows": 1000, "selectivity": 0.05,
  "input_key": { "rows": [1,2,3], "predicate": { "op": ">", "value": 1 } } } ] }
```

5. `b1_constraint_consistency` checks a set of named SMT assertions. The
executor names every assertion, owns all resource options, and returns `sat`,
`unsat`, `unknown`, `timeout`, or `invalid`:
```json
{ "operations": [ { "operation_id": "consistent", "kind": "constraint_check",
  "input_key": [
    { "claim_id": "positive-budget", "formula": "(>= 8 0)" },
    { "claim_id": "within-cap", "formula": "(<= 8 12)" }
  ] } ] }
```

6. `b1_constraint_entailment` supplies the script form. Entailment is encoded
as premises plus a negated conclusion; `unsat` means the conclusion follows.
`set-option`, `check-sat`, and result-query commands are not accepted in user
scripts:
```json
{ "operations": [ { "operation_id": "entailed", "kind": "constraint_check",
  "input_key": "(set-logic QF_LIA) (declare-const x Int) (assert (> x 4)) (assert (not (> x 0)))" } ] }
```

7. `b1_capsule_pack` uses the typed `pack` optimization template. Values are
fixed-point integers scaled by 1000; the other accepted templates are
`schedule` and `assign`:
```json
{ "operations": [ { "operation_id": "pack", "kind": "constraint_optimize",
  "input_key": { "template": "pack", "budget": 8, "items": [
    { "id": "grounding", "cost": 5, "value_scaled": 9000, "pinned": false, "excludes": [] },
    { "id": "history", "cost": 3, "value_scaled": 4000, "pinned": false, "excludes": [] }
  ] } } ] }
```

### Bucket 2: model-only control

8. `b2_control_single_synthesis` one synthesis, nothing to offload:
```json
{ "operations": [ { "operation_id": "write", "kind": "neural_synthesis",
  "quality_floor": 0.8, "estimated_rows": 1 } ] }
```

9. `b2_control_fused_synthesis` two separate synthesis operations with a shared
fusion proposal key. The runtime does not combine or discount the invocations:
```json
{ "operations": [
  { "operation_id": "classify_a", "kind": "neural_synthesis", "quality_floor": 0.7, "fusion_key": "classify" },
  { "operation_id": "classify_b", "kind": "neural_synthesis", "quality_floor": 0.7, "fusion_key": "classify" }
] }
```

### Bucket 3: mixed

10. `b3_pushdown_then_synthesis` prune first, synthesize on the pruned set:
```json
{ "operations": [
  { "operation_id": "flt", "kind": "predicate_filter", "estimated_rows": 1000,
    "selectivity": 0.1,
    "input_key": { "rows": [1,2,3], "predicate": { "op": ">", "value": 1 } } },
  { "operation_id": "synth", "kind": "neural_synthesis", "quality_floor": 0.7,
    "estimated_rows": 1000,
    "input_key": { "rows": { "$from": "flt", "path": "/kept" } } }
] }
```

11. `b3_full_stack` prune, rank, verify, then write the grounded answer:
```json
{ "operations": [
  { "operation_id": "flt", "kind": "predicate_filter", "estimated_rows": 800, "selectivity": 0.2 },
  { "operation_id": "rank", "kind": "graph_page_rank", "dependencies": ["flt"] },
  { "operation_id": "verify", "kind": "verification_check", "dependencies": ["rank"], "input_key": { "checks": [] } },
  { "operation_id": "synth", "kind": "neural_synthesis", "quality_floor": 0.75, "dependencies": ["verify"] }
] }
```


## Datalog input and shared evidence

`datalog_derivation` resolves result bindings before decoding the typed
`DatalogInput` payload. The existing `{ "edges": [["a","b"],["b","c"]] }`
shape runs the consumer's reachability rule pack on `Runtime`; its sorted
`closure`, `base_count`, and `derived_count` output fields remain available.

For a fixed substrate rule, set `rule_id` to one of the shared ten rule IDs and
supply normalized record objects in `facts` (the same relation/entity_id,
attributes, source_ref and fact_id shape used by the substrate). Alternatively,
`relations` can carry the already normalized FactPack columns. These IDs select
`Compiled`; combining them with runtime text or legacy edges is refused.

Other rule programs use the typed string field `rules` and named scalar rows:

```json
{
  "rules": "(relation P (i64)) (relation Q (i64)) (rule ((P x)) ((Q x)) :name \"copy\")",
  "relations": { "P": [[7]] },
  "max_iterations": 100
}
```

`Runtime` validates the real egglog AST before execution. Relations accept
string, signed integer, finite float, and boolean columns; equality sorts,
union and other equality-saturation commands are refused. An unknown `rule_id`
requires runtime text. `max_iterations` is an optional positive runtime bound;
a bounded run that has not reached a fixed point is a zero-quality refusal,
with the actual incomplete derivation receipt retained.

Every executed Datalog run embeds the shared `DerivationReceipt` at
`output.derivation_receipt`: engine and backend identity, content hashes,
derived tuples, premise provenance, and observed iteration/match counters.
`cost.latency_ms` records elapsed wall time. CPU time is not measured by this
arm; its default numeric field is accompanied by
`output.measurement.cpu_time = "unobserved"` and the typed receipt field
`cpu_time_observation = "unobserved"`. The latter prevents CPU cost learning
and ledger replacement from treating the numeric placeholder as measured zero. The evaluator's `wall_time_ns`
remains an observation in the embedded receipt, never a CPU-work estimate.
