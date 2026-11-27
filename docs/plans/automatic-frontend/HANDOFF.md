# Automatic semantic frontend: handoff

For the next agent picking up [PLAN.md](PLAN.md). Read
[ARCHITECTURE.md](ARCHITECTURE.md) first. This page records where the work
stands, not how it is designed.

## State

| Unit | Status | Where |
| --- | --- | --- |
| p1-core | Done | compute-offload PR #13, branch `automatic-frontend` |
| p2-index | Done | same PR |
| p1-mcp | Done | same PR (`bins/offload-mcp.rs`, `tests/mcp_stdio.rs`) |
| p1-theorem | Done, in review | Theorem PR #1181, branch `feat/automatic-offload` |
| p3-exact | Not started | |
| p4-adaptive | Not started | |
| p5-learned | Blocked | needs independently evaluated episodes |
| p6-procedures | Blocked | needs recorded workloads with accepted outcomes |

### Merge order

1. Merge compute-offload #13.
2. In Theorem, resync the vendored copy to the merged commit:
   `scripts/sync-compute-offload.sh <compute-offload repo> <merged sha>`. The
   branch vendors `8ea3d0b`. Commits after that, including this handoff, are
   docs only, but a squash merge changes the SHA anyway. Commit the resync as
   `chore(compute-offload): sync to <sha> ...` on `feat/automatic-offload`.
3. Merge Theorem #1181.

## What exists

compute-offload `src/frontend/`:

- `mod.rs`: `Frontend` runs the cascade. Its main pieces:
  - Construction: `new(CapabilityIndex)`, `with_lowerer`, `with_scorer`, `with_policy`.
  - Calls: `compile`, `resume`, `offload`, `offload_resume`.
  - Types: `TaskState`, `DetectionRecord`, `Stage` and `Decision`, `Obligation` and `Grounding`, and `FormulationRequest` and `FormulationState`.
  - Errors: `FrontendError`, including `HostLowering`.
  - Ports: `StructuralLowerer` and `OpportunityScorer`. `OperationDagLowerer` is the built-in lowerer for the structured key `operations` (`OPERATIONS_KEY`).
- `index.rs`: one capability descriptor per `OperationKind`, with BM25 retrieval through the `bm25` crate. Availability comes from the executor registry.
- `execute.rs`: `execute` sorts an execution run into evidence and `Unresolved`. Model-routed, failed and blocked operations never become evidence.

Theorem, after #1181:

- `rustyredcore_THG/crates/api/src/executable_environment.rs`: the `compute_operation` actions `offload` and `offload_resume`. A formulation state persists under a tenant-scoped ref.
- `rustyredcore_THG/crates/agent/src/compute_frontend.rs`, called from `turn_loop.rs`: runs before a turn's first inference.
- `apps/theorem-proxy/src/offload.rs`: the proxy stage, moved onto `Frontend`:
  - `GateScorer` is the scorer.
  - `NativeQueryLowerer` lowers SQL, Cypher and query IR.
  - The decomposer is the formulation transport.

## Next: p3-exact

Add deterministic `StructuralLowerer`s for numerics, sets, graph operations and constraint checks. Each one needs two checks:

- a reference comparison: the lowered result equals an independent computation on fixtures
- an objective-preservation check: the task's own objective survives verbatim in `Grounding`, and any restatement sits beside it, never in its place

Register them in `Frontend::with_lowerer` order, ahead of retrieval. A lowerer that recognizes its structure and finds it malformed reports `FrontendError::HostLowering` (host lowerers) or its own variant. It must not return a silent pass.

## Next: p4-adaptive

When a lowered DAG contains `neural_synthesis`, run it through the resumable executor (`src/resumable.rs`, `src/resumable/adaptive.rs`). Model-bound fragments come back as synthesis requests, and exact fragments keep their evidence. Today `frontend/execute.rs` marks model-routed operations as `UnresolvedReason::ModelRouted`; that is the seam to replace. Cross-turn reuse goes through `src/cache/`. Existing coverage to extend is `tests/adaptive_fragments.rs` and `tests/w2_dependency_cache.rs`.

## Working conventions

- Follow the commit format `<type>(<scope>): <description>`, with a required scope and a body that says why, what changed and how it was proved. Add no Co-Authored-By lines and no generated-with lines.
- Before handing back compute-offload work, run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`.
- Theorem build environment:
  - Set `CARGO_TARGET_DIR="/Volumes/SSD Samsung/cargo-target-theorem"` and `CARGO_INCREMENTAL=0`.
  - `theorem build check` refuses when disk is low, so run cargo directly in the background.
  - Never run `cargo fmt -p` on Theorem crates; run `rustfmt --edition 2021` on individual files.
  - `apps/theorem-proxy` is its own Cargo workspace.
  - Proxy tests that run code need `THEOREM_JS_CELL` pointing at the built `theorem-js-cell` in that target directory.
- When you compare against base by restoring old files in the proxy, the base build rewrites `apps/theorem-proxy/Cargo.lock`. Restore it before returning to the branch.

## Known failures that are not this work

These fail the same way on the base commit, so don't chase them as regressions:

- Proxy `passthrough`:
  - `hosted_catalog_is_available_on_the_direct_models_route`
  - `ledger_receives_proxy_frontier...`
- Proxy `startup`: the two no-executor startup tests.
- Proxy `substrate_memory`: a timing flake. It failed in 5 of 8 runs on base.
- Agent: two `conversation_synthesis` tests.
- Api: four tests:
  - `find_tool_returns_lane_attributed_hits`
  - `inspect_scoped_to_a_task...`
  - `a_cell_reaches_what_it_lists...`
  - `a_cell_on_the_node_is_told...`

## Not verified

The ignored `live_registered_gate_smoke` test needs a deployment. It was updated to send a nominated task, but it was never run.

The three-configuration evaluation in ARCHITECTURE.md (direct model, explicit tool, automatic frontend) waits on real harness traffic after #1181 deploys.
