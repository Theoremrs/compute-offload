# Theorem cutover inventory: scheduling, context and recovery

This is a scoped source audit for `CO-MIG-01` and `T18`, not evidence of
adoption. It compares standalone `66edb70131eb6c7db0fc911413d78c262e78a8ec`
with Theorem [`f2ebcef858f25ff65b1b1c674cbcbac01abe1364`](https://github.com/Travis-Gilbert/Theorem/tree/f2ebcef858f25ff65b1b1c674cbcbac01abe1364).
The embedded `compute-offload/` tree was unchanged between that Theorem
revision and the architecture's historical `0b6e97d…` pin.

| Surface | Theorem at the inspected pin | Standalone public boundary and compatibility obligation |
| --- | --- | --- |
| Joint scheduling | [`plan.lock`](https://github.com/Travis-Gilbert/Theorem/blob/f2ebcef858f25ff65b1b1c674cbcbac01abe1364/rustyredcore_THG/crates/api/src/plan_substrate/estimated_schedule.rs#L108) and [`plan.assign`](https://github.com/Travis-Gilbert/Theorem/blob/f2ebcef858f25ff65b1b1c674cbcbac01abe1364/rustyredcore_THG/crates/api/src/plan_substrate/assignment.rs#L1) use [`schedule_promoted_plan_joint`](https://github.com/Travis-Gilbert/Theorem/blob/f2ebcef858f25ff65b1b1c674cbcbac01abe1364/rustyredcore_THG/crates/theorem-harness-runtime/src/plan_schedule.rs#L769). Both copies pin the same Aries commit. | [`constraint_optimize` / `temporal`](../../../spec/decompose-contract.md#kinds), `executors::temporal`. Theorem's API explicitly enables Aries; its harness runtime currently inherits Aries from the embedded default and needs to enable it explicitly. Do not infer feasibility, optimality or semantic quality from one another. |
| Feasible incumbent | The embedded path reads feasible task assignments from `solution` on the joint-schedule path. | A feasible incumbent is returned under `incumbent`, not `solution`. The host must decide whether to admit it and independently validate it. Audit host fitness fallbacks that read the receipt's quality placeholder. |
| Context packing | [`execute_pack_operation`](https://github.com/Travis-Gilbert/Theorem/blob/f2ebcef858f25ff65b1b1c674cbcbac01abe1364/rustyredcore_THG/crates/api/src/connector_gateway.rs#L2404) calls a separate `rustyred-thg-offload` route and Pumpkin bridge. | Standalone exposes its own `pack` template and evidence context packet. Verify both the scheduling-side and live MCP pack paths against the standalone inputs, outputs, units and coverage. Swapping the crate path alone leaves the second planner active. |
| Recovery | The host persists schedule inputs and receipts, not solver state. Its [`execute_resumable_job`](https://github.com/Travis-Gilbert/Theorem/blob/f2ebcef858f25ff65b1b1c674cbcbac01abe1364/rustyredcore_THG/crates/theorem-receiver/src/offload.rs#L153) moves the pending state through a job payload and calls resume. | The [checkpoint store](../../../src/resumable/checkpoint.rs) distinguishes pending, finished and interrupted frontiers. Qualify resume/rollback with the actual host job state and scoped checkpoint handles. Do not replay unknown external effects. |
| Package ownership | The API and harness use an embedded crate by path; it uses local `theorem-datalog`. | Standalone uses pinned RustyRedDB packages. Prefer a pinned git dependency for initial host qualification. Crates.io `aries-solver 0.6.0` has different source provenance (`a3f6fff…`) from the tested pin (`fd5d0d4…`); requalify before substituting it. |

## Current standalone boundaries and required host evidence

The original pins above identify the source audit. They are not a
recommendation to integrate that standalone revision. Use the following
boundaries when choosing an actual consumer pin.

| Gate | Standalone behavior to preserve | Evidence to capture from Theorem |
| --- | --- | --- |
| `CO-ARI-05`: admission and replanning | [`temporal::validate_schedule`](../../../src/executors/temporal.rs) checks constraints in relative schedule units. A feasible incumbent is not dispatch permission. Scoped [checkpoint append](../../../src/resumable/adaptive.rs) preserves existing operation decisions; it does not own admitted schedule tasks or live leases. | Trace a shadow schedule from the plan-substrate call to the host's admission, lease and attempt records. Delay one admitted task past its estimate, confirm protected capacity stays held, and replan with started and accepted work pinned. Show that completed effects are not replayed and measured milliseconds are not substituted for relative units. Confirm ownership in the host's `admission.rs`, `process_lease.rs` and `plan_substrate/attempts.rs`. |
| `CO-CTX-06`: prompt and policy compatibility | [`ResolvedContext` and `StrictPacket`](../../../src/context.rs) can carry cited source ranges and count dynamic context with a separately charged host envelope. `route_operation` packs its own receipts; it does not ingest arbitrary preassembled source evidence. | Exercise the connector and the turn assembly in `theorem-prompt`, `sampling_boundary.rs` and `context_window_cascade.rs`. Record unchanged prefix bytes and provider cache behavior, changed dynamic evidence, and unchanged advisory policy. A matching packet or token count alone does not show a cache hit. |
| `CO-MIG-02`/`03`: consumption and rollback | Use a retrievable immutable standalone revision with the `aries` feature explicit. The [checkpoint APIs](../../../src/resumable/checkpoint.rs) persist versioned progress, not host service instances. | Run the real scheduling and context entry points and the receiver across restart using that same pin. Record which backend ran, what committed work survived and which checkpoint versions rollback accepts. During shadowing, compare pure/read-only work or replay recorded outcomes; never duplicate external actions. Do not retire the embedded paths until the live comparison and rollback pass. |

These gates need an attached Theorem checkout, its build dependencies and a
scratch host tenant/checkpoint directory. A standalone fixture is not a
substitute for a host lease, provider cache observation or receiver restart.

## Current pin and host decisions

Source inspection compared Theorem [`5db2de6`](https://github.com/Travis-Gilbert/Theorem/tree/5db2de657989e2ffc3e3f146de04d7ec3bbcaa75)
with the retrievable standalone revision [`d72ef10`](https://github.com/Travis-Gilbert/compute-offload/tree/d72ef106d174152fdfb1ff13fd2cd5f4b7b30584).
This is a candidate for qualification, not an adopted pin. The standalone
default enables Pumpkin, not Aries. At that pin the dependency versions
appear compatible by inspection, but resolution and a downstream build
were not run. `cargo metadata --locked --no-deps --format-version 1
--manifest-path rustyredcore_THG/Cargo.toml` confirmed that Theorem's API,
harness runtime, receiver and context planner still use the embedded path.
The standalone Rusty Red Datalog/egraph packages would initially coexist with
their Theorem equivalents.
A baseline `cargo check --locked -p theorem-harness-runtime --lib` on the
unchanged checkout used a pooled target slot but ran out of runner time while
building dependencies. It did not establish even the embedded build baseline.

- The [joint scheduler](https://github.com/Travis-Gilbert/Theorem/blob/5db2de657989e2ffc3e3f146de04d7ec3bbcaa75/rustyredcore_THG/crates/theorem-harness-runtime/src/plan_schedule.rs#L819)
  currently accepts the `feasible` status and reads task intervals from
  `solution`. The candidate pin places an interrupted run's usable schedule in
  `incumbent`. Shadow comparison should record it without dispatching it;
  admitting it for live work needs an explicit host policy.
- The [native environment's discovery](https://github.com/Travis-Gilbert/Theorem/blob/5db2de657989e2ffc3e3f146de04d7ec3bbcaa75/rustyredcore_THG/crates/api/src/executable_environment.rs#L16)
  includes embedded-only `ContextQuery` and `ContextRecall` variants. Preserve
  those capabilities through an explicitly versioned boundary rather than
  deleting them to make the new pin compile. The
  [context-pack route](https://github.com/Travis-Gilbert/Theorem/blob/5db2de657989e2ffc3e3f146de04d7ec3bbcaa75/rustyredcore_THG/crates/api/src/connector_gateway.rs#L2404)
  would still run the separate host planner after a dependency substitution.
- The [receiver loop](https://github.com/Travis-Gilbert/Theorem/blob/5db2de657989e2ffc3e3f146de04d7ec3bbcaa75/rustyredcore_THG/crates/theorem-receiver/src/offload.rs#L153)
  has no disposition for standalone `ExecutionOutcome::Blocked` and keeps
  pending state in the stack frame. A host restart test needs a persisted,
  scoped pending frontier; rerunning the job from its original inputs does not
  establish recovery. Rollback also needs an explicit engine-identity and
  checkpoint compatibility policy.

Qualify scheduling first with Aries enabled explicitly, then run the real
receiver and context boundaries against the same pin before retiring either
path. No host shadow run, host lockfile change, or deployment has been performed.

## Read-only scheduling shadow

[`temporal::shadow::compare`](../../../src/executors/temporal/shadow.rs) is the
standalone half of the scheduling shadow. The host solves one
`TemporalProblem` with its active (embedded) scheduler and with the standalone
pin. Solving is pure, so neither run dispatches, leases or commits anything,
and only the active side's schedule may be admitted. The host then passes both
serialized receipts to `compare`. Receipts cross as JSON because the two pins'
Rust types are distinct. A searched schedule is read from `solution.tasks`, or
from `incumbent.tasks`, which is where the candidate pin puts a limit-stopped
candidate.

`compare` re-validates each offered schedule with `validate_schedule` rather
than trusting either solver. Two valid schedules with the same status and
makespan agree, even if their assignments differ, because a makespan problem
can have several optima. The report says whether the assignments were also
identical. The run diverges in any of these cases:

- the two status words differ;
- the two validated makespans differ;
- a schedule fails validation, including a stated makespan the intervals
  contradict;
- a receipt lacks the schedule shape.

Each divergence is listed separately. Latency is reported for both sides and
is never a divergence. Two `infeasible` answers agree. Aries attaches no
certificate to either, so their agreement is only agreement.

`tests/schedule_shadow.rs` writes receipts out in the wire shape, so the
comparison is checked without Aries. One `aries`-gated case compares two real
runs through `execute_operations`. On macOS the suite passed under the default,
`aries` and exact-only feature sets. `crapper` scored every function at CRAP
6 or below with full line coverage, `mutator` killed all 5 mutants, and
`dryer` found no duplication in the temporal module.

The comparison is not yet the host shadow. Theorem still has to:

- call it from `schedule_promoted_plan_joint` beside the active run;
- record the report without admitting the shadow's schedule;
- run that against the candidate pin with `aries` enabled.

Rollback over compatible checkpoint state, identifying the active
implementation, a context-path shadow, and shim retirement conditions remain
open under `CO-MIG-03`.

## Evidence and next gates

- A read-only source audit traced the call sites above and compared the
  embedded and standalone manifests. No Theorem checkout or deployment
  was modified.
- In a scratch copy of standalone, `cargo test --features aries --test
  aries_schedule` passed seven tests, including the pinned native backend.
  `cargo test --no-default-features --features cp --test aries_schedule`
  passed six and exercised the typed unavailable result. These are
  standalone tests, not downstream or live admission evidence.
- On an attached Theorem worktree, complete the bidirectional inventory
  of operation/schema, corpus, semantic worker, context, calibration and
  persistence differences. Pin the upstream crate, enable Aries
  explicitly, and select incumbent and rollback policies.
- Shadow the real `plan.lock`/`plan.assign` and context-pack entry points on
  pure or read-only runs, then qualify a receiver restart against the
  same pin. Retire the duplicate planner paths only after those checks.
  Actual leases, provider scopes and workload acceptance remain host work.
