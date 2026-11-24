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

This contract slice is complete. The W1 execution gaps (mixed bindings under
injection/restart, pre-dispatch quality, cache uncertainty, budget/evidence
integration) were implemented on `Travis-Gilbert/w1-execution-gaps`; see
`docs/plans/w1-execution/RECORD.md` for scope, evidence and remaining
boundaries. Next: W2 corpus/durable runtime and W3 native Aries parity, then
the real LOTUS worker/lowering against these contracts. Preserve all 68 ledger
entries and the architecture's W2–W7 gates; declaration validation is not live
backend qualification or Theorem cutover.

## Implementation progress

- Baseline: `cargo test --locked --no-default-features` passed 125 tests,
  with two existing real-SMT-binary tests ignored (build 81 seconds).
- Added public-consumer contract tests before code; the first run failed because
  `compute_offload::contracts` did not exist. Implemented the neutral data model
  and validation; the first eight cases then passed.
- Added real stdio/library parity before wiring MCP; it failed with a missing
  structured result, then passed through the new `validate_plan_v1` tool.
- Additional behavioral red/green cases closed reentrant fragments, require-policy
  degraded acceptance and source assertions without source lineage. The expanded
  23-test contract suite passes. These are contract/fixture results, not live
  LOTUS/Aries or semantic quality evidence.
- Source-checked pinned Theorem temporal adapter at
  `0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2` and LOTUS LazyFrame at
  `aa81339c813e828bc2e4f51d4209a853c81ce7a2`. Kept scheduling units, physical
  lowering and actual execution out of the logical declaration boundary.
- Added Schemars 1.2.3 (MIT), reused jsonschema 0.46.10 (MIT) as an offline runtime
  validator, and made existing transitive petgraph 0.8.3 (MIT/Apache-2.0) a direct
  dependency. Custom code is limited to domain validation. Disabling jsonschema
  retrieval defaults removes its HTTP/TLS stack from the root lockfile; a custom
  refusal retriever also protects against downstream Cargo feature unification.
  Updated the benchmark consumer lockfile for its new transitive dependencies.
- Generated and tested v1 wire schemas; documented compatibility, glossary,
  ownership, bounds and required host/runtime checks. Kept old v0 behavior intact.
- Dryer found no duplicate candidates at threshold 0.8. Crapper's preliminary
  complexity pass led to splitting validation into cohesive phases; all reported
  function complexities are below 10. Coverage-aware scoring and mutation testing
  are in progress. One Clippy collapsible-if finding was fixed.

## Final verification and action log

- The first coverage run passed its tests but could not export LCOV because the
  destination directory was absent. Created the directory, exported the existing
  profile, then reran coverage after the final code changes. No missing report is
  counted as successful coverage evidence.
- The full mutation pass at the initial contract implementation tested 78 sites:
  73 killed, five survived. Added independent tests for candidate coverage counts,
  the empty/max operation boundaries, the exact byte limit and internal fragment
  edges. Reran all five survivors plus affected byte-entry guards: eight executed,
  eight killed, no surviving selected mutations. Unchanged logic retains the
  earlier full-pass evidence; this is not a claim of exhaustive fault detection.
- Coverage also identified scalar/no-value result paths. Added direct public API
  tests, local-schema-reference tests and source/fragment boundary cases.
- Interface review found Serde set deduplication disagreed with generated schemas.
  Observed the new regression fail (29 passed, one failed), then made wire decoding
  validate the generated schema before constructing Rust records. All 30 contract
  tests now pass. Declared petgraph's directly used `graphmap` feature explicitly.
- Verified crate packaging includes schemas, docs, fixtures and the independent
  host example. Confirmed the pinned RustyRedDB dependency repository is public;
  Compute Offload itself remains private and no crate release was published.
- Final code revision: `453ee93b186927b2e4a3840d3abd954b3be12c48`, with subsequent
  documentation/ledger updates only. Environment: macOS arm64, Rust 1.97.1 and
  minimum-supported Rust 1.96.1; dev/test debug info disabled for disk usage.
- Build target: `/Volumes/SSD Samsung/compute-offload-contract-target`. This is a
  standalone checkout, not a Theorem checkout or a new worktree. The dedicated
  cache is retained for this repository; unrelated builds and caches were not
  changed. Mutation overlays are removed by the tool; the temporary test draft
  was removed after its tests were committed.

| Check | Result |
| --- | --- |
| `cargo test --locked` on 1.97.1 and 1.96.1 | 172 passed on each; two existing real-SMT tests ignored. |
| `cargo test --locked --no-default-features` on both toolchains | 156 passed on each; same two ignored tests. |
| Benchmark consumer tests on both toolchains | Seven passed on each; consumer lockfile updated. |
| Root and benchmark Clippy, all targets, warnings denied | Passed on 1.97.1. |
| Root and benchmark formatting checks | Passed. |
| Documentation with warnings denied | Passed. |
| Existing mixed-workload and new planner-contract examples | Passed; new semantic output is explicitly a fixture. |
| Generated schemas and complete requirement ledger | Conformance/traceability tests passed. |
| Crapper with fresh LLVM coverage | Maximum function CRAP 9.0, below 10. |
| Dryer at similarity 0.8 | No duplicate candidates. |
| Mutation qualification | Initial 73/78; all five survivors caught in the final 8/8 targeted rerun. |

Machine-readable local evidence is in [evidence.json](evidence.json). Publication
uses a fast-forward push after checking remote ancestry. Remote CI is recorded
by the repository's GitHub Actions workflow for the pushed revision.

The ledger check also resolves recorded repository paths, Markdown headings,
and Rust function or module names. This catches stale references; it does not
certify that a referenced test ran or that its evidence meets a release gate.

## Explicit remaining boundaries

No LOTUS/Palimpzest worker, Aries solver migration, live resource admission,
credential/handle authorization, runtime budget ledger, checkpoint/restart,
calibration authenticity or downstream Theorem cutover is claimed here. Row
existence and source entailment require adapters/evidence evaluation. V0 known
gaps remain mapped in the ledger. The existing MCP frame parser is not newly
bounded by the v1 argument limit. All these remain required architecture work.

## Linux CI dependency repair

The first push, `b6892bf`, started
[CI run 43520559004](https://github.com/Travis-Gilbert/compute-offload/actions/runs/43520559004).
Root formatting, root Clippy and the default-feature tests passed on Linux, but
benchmark Clippy failed in `yeslogic-fontconfig-sys`: `pkg-config` could not find
`fontconfig.pc`. The current Ubuntu runner lacked a benchmark build prerequisite.
The pinned font-kit 0.14.3 README and its upstream documentation specify
`pkg-config libfreetype6-dev libfontconfig1-dev`. Added those packages to both CI
jobs and documented the Linux benchmark setup. This changes runner provisioning,
not solver/contract behavior or test assertions. The next CI run is the actual
Linux verification gate for the repair.
