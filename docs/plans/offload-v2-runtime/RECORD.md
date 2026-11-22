# Compute Offload architecture v2 continuation

The implementation branch starts at the merged W1 commit
`dcec31bb9d73124997b3f98750b3535c7f6fdd02`. The v2 [architecture](../../architecture.md)
and [requirements ledger](../../requirements.json) retain the original
requirements plus the new runtime and adapter work.

## Delivered

| Slice | Implementation and boundary |
| --- | --- |
| Filesystem corpus | [FileCorpus](../../../src/corpus.rs) publishes immutable source and snapshot metadata over content-addressed chunks. Host-issued grants bind reads to the run and snapshot. Metadata pages, byte ranges, whole-source reads and batches have explicit limits. Graph projections retain pointers to source revisions. Historical source revisions remain addressable. |
| Durable synthesis continuation | [FileCheckpointStore](../../../src/resumable/checkpoint.rs) stores versioned run frontiers. An exclusive file lock serializes cross-process advances. Accepted replies and accounting are committed before downstream dispatch. Checkpoint status recovers the latest frontier, final outcome or preserved progress after interruption. Old revisions cannot advance a run again. Synthesis operations may declare an offline Draft 2020-12 schema for reply validation. |
| Public MCP recovery | [offload-mcp](../../../bins/offload-mcp.rs) uses durable handles when launched with `OFFLOAD_CHECKPOINT_DIR`. Both explicit resume and native sampling retry use the same store. The original `session_id` scopes recovery in the trusted stdio process. Rust hosts supply authenticated scope separately. |
| Standalone Aries | The optional `aries` feature routes the temporal constraint template to pinned native Aries (`fd5d0d41f66f12060156edcbb224b6c9f4d37176`). The adapter validates assignments independently, reports solver status separately from validation and proof, and exposes typed unavailable when disabled. Theorem consumption remains a downstream gate. |
| Traceability | The ledger records 111 requirements, 35 acceptance cases, 12 work packages, 22 capability profiles and eight retained extensions. The test audits completeness and preserves previously documented evidence. |

## Evidence

- [Filesystem corpus tests](../../../tests/file_corpus.rs) cover chunk-bounded
  reads, immutable revisions and lineage, denied, stale and expired access,
  corruption and reopening in another process.
- [Durable runtime test](../../../tests/durable_runtime.rs) reissues a real
  corpus grant in a fresh process using an injected native executor. A second
  run exits after writing an observable marker during dispatch. Recovery
  preserves the accepted reply and reconciled budget and refuses to replay
  the interrupted revision.
- [MCP stdio tests](../../../tests/mcp_stdio.rs) use fresh server processes to
  verify cross-session denial, invalid reply rejection, stale revision
  rejection, committed completion and lost-response recovery.
- [Aries tests](../../../tests/aries_schedule.rs) exercise the public library
  executor. The [MCP tests](../../../tests/mcp_stdio.rs) also compare the
  native adapter's outcomes through stdio and the library. Native tests
  compare bounded schedules with an exhaustive oracle, validate returned
  assignments independently and exercise invalid or unavailable input and
  solver status distinctions. A deterministic receipt fixture exercises the
  feasible-incumbent admission boundary.
- [Ledger audit](../../../tests/planner_contracts.rs) checks requirement,
  acceptance, package, capability and extension traceability.
- Theorem CLI code search and its test-call analysis were used against this
  checkout. The build queue's internal disk floor initially refused execution.
  The workspace check kept its original checkout and used the CLI queue on the
  external SSD, with Cargo on the prescribed shared target.

The local verification environment was arm64 macOS and Rust 1.97.1. The
commands ran against the implementation branch with the changes described above.
An initial concurrent check overwrote the shared MCP binary with a different
feature build. The final matrix runs the profiles serially.

| Check through `theorem build run` | Result |
| --- | --- |
| `cargo test --locked --all-targets --features aries` | 220 passed |
| `cargo test --locked --all-targets --no-default-features` | 197 passed |
| `cargo test --locked --all-targets` | 213 passed |
| `cargo clippy --locked --all-targets --features aries -- -D warnings` | Passed |
| `cargo clippy --locked --all-targets --no-default-features -- -D warnings` | Passed |
| `cargo test --locked --manifest-path bench/Cargo.toml` | 7 passed |

Each test profile retained the two existing ignored tests that require external
Z3 and cvc5 binaries. Root and benchmark format checks and `git diff --check`
passed. The Linux CI workflow includes the new Aries profile. Linux and
minimum-toolchain CI qualification remain pending for this branch.

## Semantic workers

The [public Rust filter entry point](../../../src/workers.rs) executes the
pinned [LOTUS](../../../workers/lotus/worker.py) and
[Palimpzest/Abacus](../../../workers/palimpzest/worker.py) adapters in separate
locked Python 3.12 environments. The [worker protocol](../../../spec/SPEC-SEMANTIC-WORKER-v1.md)
binds the admitted relation, backend revision, call purpose, host model grant,
and invocation. The Rust coordinator reconstructs the result rows and lineage
from the input materialization and validates the v1 result before commitment.

- The actual LOTUS LazyFrame passed the Rust front-door test with one host
  inference callback per input row. Its Python process tests cover a
  zero-call empty relation, stable IDs for identical text, an outage, and
  malformed or truncated replies.
- The actual Abacus optimizer compared two candidates with a separate
  judge. The four-row fixture used four optimizer calls, two judge calls,
  and four execution calls. It selected the route with better judge
  agreement and returned the expected rows, including a row held out from
  optimization. The Python process tests also cover provider outages and
  malformed answers. The provider responses were controlled fixture data.
  The pinned adapter rebuilds the judge generator to preserve the actual
  judge route and leaves built-in catalog routes inactive so worker startup
  stays offline. Abacus still runs its native sampled optimizer.
- [Rust protocol tests](../../../tests/semantic_workers.rs) verify manifest
  negotiation, scope checks, model admission, inherited call limits, stale
  and duplicate identities, unknown provider exposure and priced versus
  unpriced token receipts. The installed-worker tests exercise both real
  adapters through the same public entry point.
- The worker processes ran on arm64 macOS with CPython 3.12.12. Both
  adapter origin checks verified their pinned Git revisions. Theorem CLI
  ran the local engine checks from the SSD queue.

| Check through `theorem build run` | Result |
| --- | --- |
| `cargo test --locked --no-default-features --test semantic_workers` | Five protocol tests passed |
| `cargo test --locked --no-default-features --test semantic_workers -- --ignored --test-threads=1` with both locked Python paths | Both installed-worker tests passed |
| `cargo test --locked --all-targets --features aries` | 230 passed |
| `cargo test --locked --all-targets --no-default-features` | 207 passed |
| `cargo test --locked --manifest-path bench/Cargo.toml` | Seven passed |
| `cargo clippy --locked --all-targets --features aries -- -D warnings` | Passed |

The full Rust suites excluded the two separately run worker tests and the
two pre-existing external SMT tests. The Python process suites passed all
five tests. Cargo formatting, Ruff and `git diff --check` passed.

The adapters support the bounded text-filter profile. LOTUS cascade
calibration, other semantic operators and a held-out evaluation using a live
provider remain open. The filtered row materialization is supplied by the host.
Downstream MCP execution, late provider settlement and host-level budget
restoration remain open.

## Durable semantic attempts

The public Rust filter API offers a filesystem-backed execution path keyed
by authenticated scope, plan revision, fragment and invocation. The store
holds one lock per attempt, binds the materialization and profile, and
commits each reservation before dispatch and each observed receipt before
replying to the worker. A retry returns the committed result or reports an
interrupted attempt without repeating provider work.

[Semantic worker tests](../../../tests/semantic_workers.rs) exercise
committed replay, scoped lookup, changed input, simultaneous requests and
a coordinator subprocess exiting during its second provider callback. The
first receipt and the second unresolved reservation survive the exit.
Attempt-local recovery covers part of W2, W4 and W8. Active-plan revision
enforcement, cross-attempt budget restoration and provider-side settlement
remain host integration gates.

The supplied v2.1 architecture also identifies W9 as an explicit upstream
integration of Theorem and RustyRedDB equality behavior. W9 still needs
public adapter and parity evidence for the standalone runtime.

## PR #2 continuation on Linux

- Rust 1.96.1 on an x86_64 Sprite passed 242 Aries-profile, 234 default-profile
  and 218 exact-only tests. The seven benchmark tests, Clippy, formatting and
  the focused mutation check of changed-attempt binding also passed.
- Native MCP synthesis now decodes schema-constrained values from correlated
  sampling replies. Fresh-process tests cover durable and portable retries,
  malformed JSON, boolean false and object results. Durable fallback
  instructions name the original session.
- The standalone Aries validator accepts assignments beyond the backend's
  model-building limit. A real pinned solver fixture exercises an incumbent
  with slack in the callback objective. The planner preserves observed
  timing and retains the native route's declared quality.
- Both locked Linux workers passed the real engine tests through the durable
  Rust filter API with controlled inference. The CUDA-enabled Palimpzest
  environment produced cold-import timeouts in its 30-second process fixtures.
  For x86_64 Linux the lock now uses the CPU PyTorch build. The installed
  environment fell from 6.3 GiB to 2.0 GiB on the same Sprite. The CPU profile
  passed the Abacus Rust integration test and both Python process tests with
  an initial callback deadline matching the Rust fixture. LOTUS passed all
  three Python process tests. Live-provider evaluation remains open.
- The prior GitHub stable matrix ran out of disk while compiling the
  benchmark workspace. The test job now disables debug information for test
  artifacts and retains the existing profile and benchmark checks.
- The follow-up CI exposed an intermittent failure before the SMT version
  probe deadline. Test fixtures now write executable scripts from a child
  process to avoid inheriting their writable descriptors during parallel
  test forks on Linux. The version-probe test checks the timeout reason and
  prints unexpected errors. [Rust report on executable-file races](https://github.com/rust-lang/rust/issues/114554)

## CUE structured problem preparation

The new [scalar preparation profile](../../../spec/SPEC-STRUCTURED-PROBLEM-v1.md)
uses a separately locked Go/CUE process behind the versioned Rust contract.
The Rust and MCP entry points negotiate the profile before sending scalar
data. Interpretation revisions retain objectives, assumptions, units and
provenance. CUE checks exact domains, observations and defaults. The host
keeps the source and interpretation records when reporting each field.

The Go tests exercise exact CUE constraints and the process protocol. The
Rust front-door tests check incomplete, conflicting and observed inputs,
explicit defaults, changed revision identity, and exact values beyond the
JavaScript integer range. The MCP parity test runs the same locked worker
from an independent stdio process. The CI profile builds and tests that
worker separately from the exact-only reference build.

This is the scalar slice of T21 and T22. Collections, temporal types, unit
conversion, coupled constraints and solver handoff remain open.

## Remaining acceptance boundaries

- Durable storage covers recorded synthesis frontiers and committed progress.
  Provider cancellation, reconciliation for calls dispatched after the last
  commit, shared recursive budgets, durable cache invalidation, and adaptive
  replanning remain open. The corpus adapter is filesystem-backed. Rusty Red
  query integration and live-provider worker qualification remain open.
  A synthesis result exceeding the checkpoint record limit still needs
  an artifact-backed recovery path.
- Native Aries is qualified locally. Theorem's live scheduling entry points,
  host leases, rollout and retirement of the embedded adapter are pending.
  The Git-only dependency also remains a crates.io release gate.
- The remaining v2 work packages and their acceptance gates are retained in
  the ledger.
