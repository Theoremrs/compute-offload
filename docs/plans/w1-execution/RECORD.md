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
  once, cancellation leaves in-flight exposure visible.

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
