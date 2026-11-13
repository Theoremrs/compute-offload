# Planner contract v1

This is a neutral declaration and result-validation boundary for the expanded
architecture. It coexists with the v0 planner and receipt contracts. It does not
execute a LOTUS fragment, invoke Aries, or automatically convert v0 receipts.

## Public entry points

- `contracts::validate_json(bytes)` returns an immutable `ValidatedPlan` or a
  serializable `ContractError`. `validate_request` accepts host-constructed data.
- `contracts::inspect_json(bytes)` returns the wire `PlanValidation` outcome.
- MCP `validate_plan_v1` takes the same `PlanRequest` object and returns the same
  outcome in `structuredContent`. Invalid declarations are typed `invalid`
  outcomes, not successful execution or JSON-RPC transport failures.
- `ValidatedPlan::validate_resolved_input` checks a host-resolved input against
  its operation's input schema.
- `ValidatedPlan::validate_result_json` checks result correlation, output schema,
  lineage, coverage, evidence declarations and quality policy.

Run `cargo run --example planner_contract` for an independent-host example.
Its fixture declares an intended LOTUS backend and supplies fixture output; it
does not run that library or measure semantic quality.

## Single schema authority

Rust records in `src/contracts/` are the authored wire-shape definitions.
`cargo run --example contract_schemas` generates:

- `spec/schemas/plan_request_v1.json`
- `spec/schemas/result_envelope_v1.json`
- `spec/schemas/plan_validation_v1.json`

Tests check generated/committed parity and fixture conformance. JSON Schema
describes shape; cross-record identity, graph, coverage and policy invariants
also require the Rust validator. Unknown fields and unsupported wire versions
are rejected. There is no implicit migration from an unversioned v0 plan.
Wire decoding checks the generated schema before constructing Rust records;
duplicate set entries are rejected rather than silently deduplicated by Serde.

User schemas use Draft 2020-12. They may contain local `$defs` and references.
They cannot retrieve HTTP or filesystem resources, even if a consuming crate
enables the validator dependency's retrieval features. Ship self-contained
schemas. The library uses `jsonschema` rather than implementing a schema engine;
Schemars generates wire schemas and petgraph checks operation/fragment DAGs.

## Data ownership and limits

The host assigns IDs, immutable source/relation revisions and monotonically
advancing plan revisions. IDs are case-sensitive ASCII tokens of 1–128
characters, starting with an alphanumeric character; subsequent characters may
also include `.`, `_`, `:`, `/`, and `-`. Validation does not normalize them.
Domain-specific Rust newtypes prevent mixing operation, source, run and row IDs.

A validated plan owns its records, schema validators, operation index and
dependency order. It exposes borrowed immutable data. No global registry or
mutable shared runtime is introduced. Operation vectors serve sequential
validation; maps provide identity lookup; bulk source bodies stay outside plans.
Input order never assigns identity or defines dependency order.

External plan/result control messages are limited to 1 MiB, JSON depth 64, and
1–1024 operations per plan. Inline result arrays must fit the same limit; larger
result transport and authenticated adapter materialization belong to W2. The
byte entry points check size before parsing. Typed entry points assume the host
already owns the input allocations and still check serialized size and depth.
The existing MCP transport parses its JSON-RPC frame before argument validation;
this slice does not add a transport-level frame-size limit to the v0 server.
These bounds do not make arbitrary schema compilation a hard CPU-time sandbox;
an exposed multi-tenant service must additionally bound request concurrency and
its worker lifetime.

## Composition and delegation

An `OperatorRef` is `(namespace, name, version)`. A host can declare a new
operator without modifying an exhaustive enum in the core. Its descriptor
declares a parameter schema, permitted effects and required capabilities.
Parameters outside that schema fail validation. A descriptor is a declaration
of semantics, not a registered executable backend or an authorization grant.

Each logical operation declares input/output schemas, immutable output relation,
effect, capability requirements, quality policy, coverage scope and explicit
dependencies. Nested `$from` bindings reuse the existing binding syntax.
Unlike v0 decomposition, v1 rejects undeclared binding dependencies instead of
silently adding them. Static validation does not claim to solve JSON Schema
subtyping or infer the type at an arbitrary result pointer. After resolution,
the host must call the input validator before dispatch.

Semantic fragments assign a pinned backend to declared operations. Each
operation has at most one fragment owner. Cross-fragment consumers require an
explicit materialized output. Collapsing fragments must leave an acyclic graph;
a worker cannot require an outside operation between two parts of its fragment.
Writes and external actions cannot be hidden inside a semantic rewrite region.
Aries will schedule the actual granularity exposed by a future adapter; logical
operation order is not a temporal schedule, assignment or resource lease.

## Results, identities and lineage

Results bind run ID, plan ID/revision, operation, invocation, pinned delegated
backend, output schema and exact output relation handle. A handle binds adapter,
scope, relation ID and immutable snapshot. References with a different scope,
revision or declared identity are refused. Matching an ID is not proof of
authorization, remote row existence or content integrity.

A row's durable identity is its relation/snapshot/row tuple. Its JSON Pointer
only locates the row inside this immutable serialized result. Rows output has
one lineage record per top-level array member; scalar output has one record at
the empty pointer. Duplicate row IDs or duplicate/missing locations are rejected.
One-to-many outputs use new output IDs and retain shared input parents; joins or
aggregates can name multiple parents. Parents must belong to input relations or
declared predecessor output relations. Source references preserve content and
extraction revisions with whole-source, byte, page or table-cell locations.
Source assertions require a source reference for every output row.

This validates declared lineage, not textual entailment. Resolving source bytes,
checking actual parent rows, retaining contradictions, verifying receipt bodies,
and detecting duplicate invocation completion remain runtime/adapter obligations.
References to receipts are not cryptographic proofs or authorization tokens.

## Evidence, quality and failure

Exact computation, structural validation, solver results, source assertions,
semantic judgments, hypotheses and unresolved evidence remain distinct classes.
Confidence reports, calibrated estimates and observed outcomes are different
variants. Observed/calibrated reports name a receipt; conflicting calibrated
estimates for one metric are rejected. An evidence tag does not independently
prove that its claimed verification happened.

For value-bearing results, `require` needs a qualifying calibrated estimate and
refuses degraded outcomes. `permit_degraded` needs either a qualifying estimate
or an explicitly degraded outcome. `exploratory` imposes no numeric threshold.
Raw confidence and observed labels do not substitute for calibration. Checking
receipt authenticity, calibration validity and candidate quality *before spending*
is still a planner/runtime integration gate; this contract checks declarations.

Complete, partial, degraded, failed, unknown and blocked outcomes are explicit.
Failed/unknown/blocked variants cannot carry an empty value disguised as success.
Coverage preserves the requested full/candidate/sample/unknown domain. Complete
full-scope results require a known total, all members evaluated and no omissions.
Partial results must name omissions. Empty candidate results remain candidate
results, not exhaustive corpus negatives.

## Compatibility and next integrations

V0 execution, resumable state and schemas remain available. No v1 capability is
advertised by adding a backend name to a fixture. The next implementation gates
are the remaining W1 runtime correctness work, native Aries parity migration and
the real LOTUS worker protocol/lowering. Those retain the full pinned upstream
behavior and accounting requirements in `docs/architecture.md`.

The complete requirement ledger is `docs/requirements.json`. Contract tests are
fixture-level evidence; they do not close real-backend or Theorem cutover gates.

## Glossary

| Term | Meaning |
| --- | --- |
| Run | One enclosing inquiry/execution identity, assigned by the host. |
| Plan revision | Immutable version of one run's declared computation. |
| Operator | Namespaced/versioned semantics, distinct from its implementation. |
| Operation | One identified invocation of operator semantics in a logical plan. |
| Fragment | A declared subgraph delegated to one pinned backend. |
| Materialization | A declared point where a fragment output becomes externally visible. |
| Relation handle | Adapter/scope/relation/snapshot/schema metadata, not embedded source data. |
| Row identity | Stable row key within an immutable relation snapshot. |
| Source reference | Exact source and extraction revision plus a typed location. |
| Lineage | Declared links from an output row to input rows and source locations. |
| Coverage | Which declared domain was evaluated, including omitted work. |
| Receipt reference | Identity of an accounting/evidence artifact; its body is validated elsewhere. |
