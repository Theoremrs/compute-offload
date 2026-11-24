# W12: source-dependent conjunctions

The opt-in Rust profile in `src/conjunction.rs` evaluates the conjunction of
the supplied source-labelled assertions. A host explicitly chooses one latent
for all assertions from a source, or independent latents for distinct
assertions. Cross-source independence is separate and explicit. A repeated
`(source, proposition)` with the same prior adds no observation; conflicting
priors are refused. Shared latents require a single common prior.

`Backend::assess` admits bounded input before dispatch. It emits only indexed
facts and a positive conjunction, not caller-provided code or a general
statistical query. A report binds the model, source/data revision, assumptions
and host-attested deployment. The worker compiles with ProbLog 2.3.0 and
PySDD 1.0.7 only; the result is binary64 weighted model counting, not an
exact arithmetic certificate, error interval, or claim about model adequacy.
Priors are declared rather than calibrated. Source ambiguity and statistical
uncertainty are not estimated; there is no Monte Carlo sampling. The worker
refuses a prior its parser changed or a strictly positive model that
underflowed to zero.

## Installed backend evidence

On x86-64 Linux with CPython 3.11.6, the fixture returns 0.9 for a shared
latent and 0.81 with explicitly independent assertions. Repeating an
assertion changes neither the number nor the model identity. A process trace
(`strace -f -e trace=process`) of the independent fixture showed no process
creation inside the worker. Only the direct child is supervised. There is
no OS isolation or hard RSS bound and no guarantee about alternate engines or
deployments.

## Activation, admission and retained state

The profile's delivered activation shape is on-demand and per call: there is no
runtime, pool or resident worker to start, provision or retire. `Backend::assess`
admits the declarations, then spawns one supervised direct child, exchanges one
frame and reaps it. So installing the adapter allocates nothing per user until a
request is admitted (CO-STAT-04), and an inactive profile holds nothing
(CO-PERF-03). Two things now hold that description to evidence.

`tests/problog_activation.rs` checks the admission half without a backend. It
binds a deployment whose executable exists but cannot start, so a pre-dispatch
refusal and a deployment failure carry different codes. The widest admissible
declaration set - `MAX_SOURCES` (32) shared-latent sources over `MAX_ASSERTIONS`
(64) assertions - passes the count, model-byte and 1 MiB control-frame ceilings
and fails only at the spawn, which is what shows those ceilings are jointly
reachable rather than nominal. Every out-of-range declaration set, unset
revision, declared correlation and out-of-range allowance is refused with a
different code and never asks for a worker, so a refusal cannot consume an
activation.

`scripts/problog_activation_probe.py` measures interpreter startup, top-level
ProbLog imports, and full worker execution from outside the Rust host. It
reports wall time and the direct child's CPU time and peak RSS (`wait4`).
The initial isolated runs used 11 samples per stage on x86-64 Linux 6.1.189,
Intel Xeon @ 2.60 GHz, 8 vCPU, CPython 3.11.6, ProbLog 2.3.0, PySDD 1.0.7 and
Cython 3.3.1, with a warm page cache:

| stage | wall ms min/med/max | peak KiB min/med/max | cpu s min/med/max |
| --- | --- | --- | --- |
| interpreter spawn only | 9.6 / 11.0 / 20.3 | 10272 / 10464 / 10464 | 0.01 / 0.01 / 0.01 |
| plus the profile's imports | 61.5 / 77.4 / 106.1 | 17716 / 17812 / 17880 | 0.06 / 0.08 / 0.10 |
| one fixture conjunction (52-byte model) | 82.8 / 86.3 / 107.0 | 21400 / 21468 / 21516 | 0.08 / 0.09 / 0.10 |
| the ceiling set, 32 latents (1342-byte model) | 98.4 / 107.3 / 161.3 | 22048 / 22096 / 22208 | 0.10 / 0.11 / 0.16 |

Both operation cases compiled: the fixture returned 0.9 (1 latent, 1 SDD
variable), the ceiling set returned 0.03433683820292518 (32 latents, 178 SDD
nodes). A second run reproduced the ordering and probabilities, but its
import median was 19 ms lower. The different invocations do not isolate
kernel cost; do not infer it by subtracting stage medians. The application's
allowance of 1–30,000 ms covers the whole activation, not just the kernel.
Re-running the bounded probe in a newly installed locked environment produced
the same probabilities and stage ordering; median times were 10.5, 159.2,
194.6, and 207.1 ms, with median per-run peak RSS of 11,572, 22,744, 26,224,
and 26,728 KiB. The differences are another reason not to treat a measurement
as a deployment bound.

The probe converts `ru_maxrss` from its platform unit (KiB on Linux, bytes on
macOS) and refuses other platforms. On an Apple M1 Max under macOS 27.0.1
with CPython 3.11.14 and the same locked packages, 11 samples per stage gave
median wall times of 16.9, 48.8, 63.2 and 73.0 ms and median peak RSS of
14,560, 24,560, 29,040 and 30,688 KiB. Both operation cases returned the same
probabilities, latent counts and SDD sizes as on Linux. Comparing platforms
does not isolate any single cost.

`activation_is_per_call_and_retains_nothing` (opt-in, needs the locked
interpreter) tests an `indeterminate` result under a 1 ms whole-operation
allowance, then assesses the same model twice and
compares the two records for equality. After each of the three calls it lists
this process's live direct children and requires none, so neither an overdue nor
a completed activation leaves a worker behind, and the second call had no process
to reuse. Linux answers from `/proc/self/task/*/children`; macOS answers from
`pgrep -P`, which was checked to report a deliberately retained `sleep` child.
Where neither answers, the test reports that it did not observe retention rather
than claiming it. The test passed on both platforms, and the ProbLog CI job runs
it serially.

What these numbers are and are not: observations of one profile on two
deployments, with the page cache warm and the locked environment occupying 18 MiB
on disk. They are not profile metadata, not portable to another engine or
machine, and not a bound - the host enforces no memory limit and no OS isolation,
which the scoped report's `limits.supervision` already states. A host that
provisioned a shared pool would change them; none exists here.

```sh
export UV_PROJECT_ENVIRONMENT=/absolute/path/problog-env
uv sync --locked --project workers/problog --python 3.11
export OFFLOAD_PROBLOG_PYTHON="$UV_PROJECT_ENVIRONMENT/bin/python"
"$OFFLOAD_PROBLOG_PYTHON" -B -m unittest discover -s workers/problog
cargo test --locked --no-default-features --lib conjunction::
cargo test --locked --no-default-features --test problog_conjunction -- --ignored --test-threads=1
cargo test --locked --no-default-features --test problog_activation
"$OFFLOAD_PROBLOG_PYTHON" scripts/problog_activation_probe.py \
  "$OFFLOAD_PROBLOG_PYTHON" workers/problog/worker.py 11
cargo test --locked --no-default-features --test problog_activation -- --ignored --test-threads=1
```

No Python interpreter is needed for the default Rust suite, and
`a_refused_declaration_set_never_asks_for_a_worker` in the new suite runs inside
it; the two ignored suites and the probe all need the locked environment.

## Diagnostics and adequacy

Every report now carries `diagnostics` and `adequacy` (CO-STAT-03). Each
diagnostic family states whether this profile supports it:

- convergence is `not_applicable`, because exact knowledge compilation neither
  iterates nor samples;
- residuals are `not_applicable`, because nothing is fitted to data;
- the predictive check is `unavailable`, because the profile receives no
  observations to check against;
- sensitivity is `supported`. Every latent is required by the query, so the
  probability is the product of the latent priors. Its first-order derivative
  with respect to one prior is the product of the others. That figure follows
  from the admitted structure and is computed by the Rust adapter, not by the
  backend.

`adequacy.state` is always `not_established`. The priors are declared rather
than calibrated, and no prediction was checked. A finished compile therefore
says what the declarations imply, not that they describe the world. Causal
queries are `unresolved`, because a conjunction of declared beliefs identifies
none.

`diagnostics_state_what_this_profile_can_and_cannot_check` and
`process_success_never_establishes_adequacy` cover this in the default suite.
`the_report_is_one_scoped_record` checks it against the locked backend: each
latent's derivative equals the other latent's prior, and the compiled
probability is their product. That suite passed on macOS with the locked
environment, and `mutator` killed the one mutation site in the new code.

## Still open

`CO-STAT-04`, `CO-PERF-03` and T33 remain partial. The observations qualify
one opt-in Rust profile, not concurrency, hard memory enforcement or shared
pool behavior across specialist deployments. Measured costs are not yet in
capability metadata or receipts. Conditioning, negation, correlated
sources, causal inference, a predictive check against observations, and an MCP
route remain open for this profile.
