# W1 execution gaps

## Scope and intended outcome

Next gate after the planner contract foundation: close the W1 execution gaps
named in `docs/plans/planner-contracts/RECORD.md` — mixed bindings under
injection/restart (G01/T02), pre-dispatch quality (G02/T03), cache uncertainty
(G03, CO-CACHE-02 slice), and budget/evidence integration (CO-PLAN-02/03 slice,
CO-EVID-01/04/05). Aries migration and real LOTUS workers stay in W3/W4.

## Design decisions

- v0 wire shapes stay additive: absent fields keep the frozen receipt hash and
  the exploratory quality behavior. `require`/`permit_degraded` are explicit
  opt-ins reusing `contracts::QualityPolicy`.
- Context construction consumes the resolved typed input, not the original
  binding objects. Facts carry producer, pointer, evidence class and quality;
  omissions carry the same handle so a host can reopen them.
- Quality admission happens before dispatch: planner marks blocked steps, the
  runtime refuses to dispatch them, resume admits only qualifying or explicitly
  degraded results. Raw confidence never becomes quality.
- Cache entries store the producing receipt's evidence/quality/coverage and a
  key over interpretation dependencies; a hit reuses them verbatim.
- One budget ledger owns reservations; dispatch reserves, receipts reconcile
  once, cancellation leaves in-flight exposure visible. If a dispatched receipt
  is rejected, the hold stays unresolved and the error receipt preserves the
  reported meters and reservation identity as unverified recovery evidence,
  not settled spend or a bindable result.

## Action log

- Read plan, architecture, ledger, v0/v1 specs, planner, binding, executors,
  resumable, cache, costs, MCP and tests. Baseline `cargo test --locked
  --no-default-features` passed on branch `Travis-Gilbert/w1-execution-gaps`
  from `origin/main` at `f257135` (clean tree).
- Build target: `/Volumes/SSD Samsung/compute-offload-w1-target` (standalone
  checkout; no Theorem slot applies).

## Next gate

Implementation in progress; see units in the implementation progress section.

## Implementation progress

Units (each red/green, then verified):

1. `src/context.rs`: typed resolved context + evidence-aware packet with
   omission handles; injection/truncation consume resolved values only.
2. Quality policy on v0 `Operation` (`contracts::QualityPolicy`), pre-dispatch
   admission in planner + both execution paths + resume; blocked/degraded
   outcomes are explicit; raw confidence never substitutes for quality.
3. Receipt evidence (class, quality reports, coverage) additive with unchanged
   legacy hash; cache stores/reuses it; cache key covers interpretation deps.
4. Resume receives the same services (registry/planner) as initial execution;
   persisted state carries references only.
5. `src/budget.rs`: reservation-before-dispatch ledger, reconcile once,
   estimated/observed/priced/unobserved, in-flight exposure on cancellation.
6. MCP evidence-aware residual instruction and library/stdio parity tests.

## Verification and action log (continued)

- Red/green: the first `tests/w1_execution.rs` run failed on missing
  `context`, `budget`, `quality_policy`, `blocked`, `evidence`, `Blocked`,
  `put_receipt`, `*_with` services. Implemented each unit until green.
- Existing v0 tests were updated only where the packet wording changed
  (facts header, evidence tags, residual instruction); the benchmark's
  bucket-3 prompt-token comparison forced the residual instruction to stay
  bounded (class list, not a paragraph per fact).
- Fixed a real ordering defect found by mutation testing: a `require`-blocked
  synthesis step downstream of exact work was reported before its producers
  ran. Blocked steps are now skipped during dispatch and reported once every
  runnable step has completed; completed receipts are retained.
- `producer_failed` now covers executor error payloads and pre-dispatch
  refusals regardless of numeric quality; unknown producer / missing path /
  failed producer remain distinct.
- Crapper (fresh LLVM coverage) drove splitting `advance`,
  `execute_operations_with_services`, `plan`, `choose_candidate`,
  `resume_plan_with`, `call_tool`, `reserve_invocation` and the cache/receipt
  builders into cohesive units; every new or materially changed function is
  below CRAP 10. Pre-existing SMT/predicate/graph/MCP-loop functions remain
  above 10 and are listed as untouched gaps.
- Dryer at 0.8: no duplicate candidates in the touched files.
- Mutator: `src/context.rs`, `src/budget.rs`, `src/binding.rs`,
  `src/resumable.rs` — every executed mutant killed (54 + 20 sites, one
  uncovered snapshot line). `src/executors/mod.rs` — the changed functions
  (receipt builders/hash, cache hit, learned dispatch, reserve/reconcile,
  admit_quality, run_step) killed; remaining survivors are in untouched
  predicate/reliability/SMT executors.

| Check | Result |
| --- | --- |
| `cargo test --locked` on 1.97.1 and 1.96.1 | 191 passed on each; two existing real-SMT tests ignored. |
| `cargo test --locked --no-default-features` on both | 175 passed on each; same two ignored. |
| Benchmark consumer tests on both toolchains | 7 passed on each. |
| Root Clippy (default and no-default) and benchmark Clippy, `-D warnings` | Passed on 1.97.1. |
| Root and benchmark formatting; rustdoc `-D warnings` | Passed. |
| `mixed_workload` and `planner_contract` examples | Passed. |
| Real-binary MCP parity (mixed parents, quality block, evidence labels) | Passed (`tests/mcp_stdio.rs`). |
| Crapper on touched files | New/changed functions < 10; untouched legacy functions listed above. |
| Dryer 0.8 | No duplicates. |
| Mutator | 100% of executed sites in context/budget/binding/resumable; changed executor functions killed. |

One 1.96.1 no-default run had two stdio tests time out while a concurrent
Theorem build saturated the machine; rerun in isolation and then the full
suite passed. Build target `/Volumes/SSD Samsung/compute-offload-w1-target`
is retained for this checkout; the old contract target symlink points at a
missing `/Volumes/BuildCache` path and was not used.

## Explicit remaining boundaries

- Candidate quality is the declared/calibrated estimate; calibration
  authenticity (PLAN-06) and real LOTUS/Abacus execution (W4) are not claimed.
- Budget reservations are enforced in-process; live provider leases,
  recursive child runs sharing one ledger (RUN-04) and optimizer-call
  accounting remain host/W2 work. Dollars are priced only when the limits
  name a known pricing version; otherwise events are counted unpriced.
- Cache identity covers declared `interpretation` dependencies and policy;
  hosts must declare them. Durable dependency invalidation and corrected
  entity merges (CACHE-03/04, DATA-05) remain W2.
- Restart shares the injected registry/planner in-process; a real
  cross-process worker restart with corpus/inference services (RUN-01/02)
  remains W2. Checkpoints carry a budget snapshot and pending reservations.
- Context uses the documented chars/4 estimate; actual tokenizer counting
  (CTX-02) and bundle constraints (CTX-03) remain W5.
- Aries migration (W3) and Theorem cutover (W6) are untouched. All 68 ledger
  entries are retained; statuses updated only with local test evidence.

## Publication

- Branch `Travis-Gilbert/w1-execution-gaps` pushed as a fast-forward from
  `origin/main` (`f257135`); PR #1
  (https://github.com/Travis-Gilbert/compute-offload/pull/1). No push to main.
- Remote CI run 44625145804 on the PR head: `lint`, `test (1.96.1)`,
  `test (stable)` all passed on Linux; CodeRabbit check passed. This is the
  Linux verification for the slice; it is not production acceptance.

## Next gate

W2 corpus/durable runtime (scoped handles, real process restart with injected
services, dependency invalidation) and W3 native Aries parity, then W4 real
LOTUS/Palimpzest workers against these contracts.

## Follow-up: cache admission in both runtimes

Two regressions reproduced treating a binding template as a cache identity and
starting synthesis even though the plan selected a fresh replay. A template
does not bind current producer values or evidence, so the runtime only plans
in-memory reuse for operations without upstream inputs. Both execution modes
recheck freshness at dispatch. A selected replay with no fresh evidence reports
`cache_unavailable` without reusing stale data or authorizing new execution.
Materialized dependency identities are a separate follow-up.

## Graph verification is structural

Missing, empty or malformed obligations are unresolved, not a passing graph
check. A well-formed check only establishes presence or absence of current nodes
and edges. Its digest binds the checked obligations and the supplied snapshot
contents; a tombstoned endpoint cannot support an edge. The executor labels this
structural validation, not factual entailment, and leaves CPU time unobserved.
