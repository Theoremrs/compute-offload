# Planner contract foundation

## Scope and intended outcome

User request: begin the expanded architecture with composable planner schemas,
identities and lineage, preparing LOTUS and Aries integration. This is the first
contract slice of W1, not completion of W1 or the full architecture.

1. Establish versioned, backend-neutral data contracts and a complete scope ledger.
2. Write failing public-consumer tests, then implement bounded plan and result
   validation, stable scoped identities, schemas, lineage and explicit policies.
3. Exercise library and MCP parity, publish generated schemas and an independent
   host example, then run relevant compatibility and quality checks.

## Design decisions

- Preserve the v0 planner API. V1 validation is an explicit new boundary; do not
  invent source provenance or silently convert v0 numeric quality into evidence.
- Store compact operation records in vectors and lookup indexes by typed IDs.
  Collection position is never identity. Validation owns temporary indexes and
  compiled schemas; no process-global registry or mutable shared plan is needed.
- Namespace/version operator descriptors so an unrelated host can register new
  semantics without editing a closed core enum. Registration is a declaration,
  not evidence that a backend implements or has permission to execute it.
- Reuse Serde, jsonschema and petgraph; generate interchange schemas with
  Schemars. Custom code is limited to domain invariants and correlation checks.
- Contracts do not reserve budget, authorize handles, execute effects, prove
  source truth, or implement LOTUS/Aries. Those acceptance gates remain open.

## Action log and evidence

- Read the requested ub-mode skill and both supplied documents to establish
  workflow, architecture scope and applicable standards.
- Inspected the empty local Git repository, fetched origin, and created
  `Travis-Gilbert/planner-contract-foundation` from `origin/main` at `fe791d6`.
  No pre-existing local files or work were replaced; no worktree was created.
- Inspected existing operations, DAG validation, binding resolution, schemas,
  MCP transport, CI and dependencies before choosing reusable libraries.
- Checked installed quality tools and disk capacity. Builds use a separate
  target on the external SSD because the internal disk has little free space.
- Read Context7 documentation for jsonschema and Schemars; runtime schemas must
  reject remote/file resolution and generated schemas must follow Serde shapes.
- Started the unchanged no-default-features baseline test suite.

## Next gate

Public contract regression tests, then implementation. Update this record with
measured check outcomes and remaining integration boundaries before completion.
