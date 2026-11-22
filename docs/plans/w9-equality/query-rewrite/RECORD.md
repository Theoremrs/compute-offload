# W9: explicit Rusty Red query rewrite adapter (library slice)

[Architecture §13](../../../architecture.md#13-equality-rewriting-and-syntax-guided-synthesis)
name two candidate equality backends. The [first W9 record](../RECORD.md)
(which this isolated record does not modify) delivered the pure RustyRedDB
expression profile. This slice delivers the second one honestly: the pinned
`rustyred-query-saturate` optimizer behind an opt-in `query-rewrite` feature,
reached only through the typed public library API
[`compute_offload::query_rewrite`](../../../src/query_rewrite.rs). It is not a
runtime profile: no operation kind, executor, receipt sealing or MCP route
reaches it yet, and the standalone operation DAG is refused as input rather
than reinterpreted as query IR. Presenting it as a shipped public operator
would be exactly the overstatement §13 forbids.

## Work log and rationale

1. Read §13, the v2.1 ledger entries for CO-EQ-01..04/T23, and the pinned
   upstream source at `bf6e58ef`. Confirmed the query optimizer needs Rusty
   Red query IR, live registries and a graph watermark, so reuse of the actual
   API (not a reinterpretation of the operation DAG, not a duplicate
   implementation) is the only honest first deliverable.
2. Reused the existing Datalog pin; added `rustyred-query-saturate` and
   `rustyred-engine` (the registry host) as **optional** dependencies gated by
   the new `query-rewrite` feature, so the default, `cp`, `aries` and bench
   package graphs are untouched. The pin pulled a large engine tree into
   `Cargo.lock` (~2.3k added lines); that cost is accepted knowingly and is
   why the dependency is opt-in.
3. Wrote [public-entry tests](../../../tests/query_rewrite.rs) first (TDD):
   they drove the pinned API before the adapter existed, and the first
   genuine failures surfaced two facts this record now pins: the runner's
   `{:?}` stop reason carries its data (`IterationLimit(1)`), and
   `check_lowering`-style identity comparisons are self-satisfying by
   construction because the encoder receives the identity it stamps.
4. Built the adapter around four gates, each refusing before spending a
   runner iteration where possible: request shape (typed IR only, unknown
   fields refused, adapter ceilings on node/iteration/time), authoritative
   identity (requested revision = live access-method watermark = handle
   revision, and the cost model re-derived from the registries, optionally
   matched against the caller's expectation), the pinned lowering's
   round-trip, and same-library checked replay — the engine's own plus this
   adapter's independent recheck, with a declared-library-version refusal.
   After the search, the cost snapshot is re-captured, which catches cost
   content drifting at an unchanged revision (covered by a custom
   `AccessMethod` in the tests).
5. Documented what cannot be guaranteed here: the pinned runner exposes no
   memory limit and saturation runs in-process, so the adapter enforces
   ceilings instead of a memory allowance and declares `memory`,
   `host isolation` and `measured runtime` as unverified on every result.
   Replay is a same-library rule-based check, not a certificate; the
   admitted regions are structural query algebra, and bag/order/tie
   behaviour and live ranker determinism are declared in the result scope,
   not discharged. Five join-plan IR fields are refused outright because the
   pinned lowering silently resets them to the native floor.

## Evidence

- **Real upstream route.** At the exact pin `bf6e58ef`,
  `cargo test -p rustyred-query-saturate` in a scratch copy of the pinned
  checkout: 46 unit + 17 gate + 4 differential tests, all passed (Linux
  x86-64, Rust 1.96.1). The adapter then drives that same pinned crate
  through its public API; there is no local rewrite engine.
- **Focused suite.** `tests/query_rewrite.rs`, 14 tests, all passing through
  the real engine and registries (`RelationalLens`, native access-method
  defaults, `LayerRegistry::with_native_defaults`). It pins: registry- and
  snapshot-derived identity equality; fixed point versus iteration/node
  truncation with the runner's own wording; refusal of zero/oversized
  allowances before the engine; refusal of missing/mismatched watermarks,
  handle-revision disagreement, stale expected snapshots, and cost drift at
  an unchanged revision; refusal of the five reset-prone IR fields; refusal
  of operation/DAG-shaped JSON in both directions (typed request parse and
  the shipped `equality_rewrite` executor); replay refusal on another
  library version and tampering; the admitted-surface sweep (every predicate
  family, joins, fusion, semiring, pinned revisions, multi-layer rank and
  absent-ranker fusion refusals) with semantic-fingerprint equality.
- **Mutation check.** 16 targeted mutants on the adapter's gates; 11 killed
  by the suite. The five survivors are forward guards, not dead logic at
  this pin: upstream already verifies replay before returning, extraction
  minimizes the bound cost function, the adapter's encoding call mirrors
  upstream's own, and the lowering round-trips every one of 20 swept shapes
  exactly. They exist so an upstream change cannot silently weaken a gate.
- **Matrices run with this change** (Linux x86-64, Rust 1.96.1, debug
  info and incremental compilation off):

| Check | Result |
| --- | --- |
| `cargo test --locked --all-targets --no-default-features` | 225 passed, 4 ignored, exit 0 |
| `cargo test --locked --all-targets --no-default-features --features query-rewrite` | 238 passed, 4 ignored; 1 failure (below) |
| `cargo test --locked --all-targets` (default `cp`) | 241 passed, 4 ignored in 2 of 4 runs; see flake |
| `cargo clippy --locked --all-targets --no-default-features --features query-rewrite -- -D warnings` | Passed |
| `cargo fmt --check`, `git diff --check` | Passed |
| Focused suite rerun directly from the built test binary, `--test-threads=1` | 14 passed |

- **Known pre-existing flake.** `tests/semantic_workers.rs::durable_attempts`
  intermittently fails (`reopens_committed_result_without_a_second_provider_
  call` with `AttemptBusy`, `reusing_an_attempt_with_changed_
  materialization_is_refused`) under parallel execution and disk pressure.
  The same already-built binary, run standalone with no cargo concurrency,
  failed 5 of 10 attempts on code this slice does not touch (neither
  `src/workers/` nor `tests/semantic_workers.rs` is in the diff), and the
  untouched `main` baseline exhibited the same flip during full-suite runs
  here. It is reported, not hidden, and not attributed to this change.

## Limits and remaining gates to T23

This slice does not claim T23 or CO-EQ-01..04 completion; the ledger stays
`partial`. The optional RustyRedDB dependency adds a substantial optional
graph to the root lockfile, and its platform resolver constrains the root
`wasm-bindgen` family to `0.2.127`; the benchmark lockfile is unchanged.
Remaining:

1. **Route.** No public operation kind, executor registration, sealed
   receipt, schema or MCP stdio parity for query rewriting. Until one
   exists, "a standalone public operation invokes an actual engine" holds
   for the expression profile only; `query_rewrite::saturate` is a library
   entry point, not the standalone runtime.
2. **Neutral lowering.** Converting the typed operation DAG or query text
   (Cypher/SQL/GQL) into the admitted IR is unbuilt and deliberately
   refused; the round-trip sweep defines the admitted surface a lowering
   must target.
3. **Memory and host identity.** No memory allowance is enforced because
   the pinned runner offers none and the search runs in-process; ceilings
   plus declared `UNVERIFIED_ALLOWANCES` stand in. Durable cross-process
   registry/snapshot identity (reopening a watermarked index after restart)
   is not wired.
4. **Extensional parity.** No per-request re-execution of input versus
   output plans against live rows; the fingerprint and replay are
   structural checks within the admitted library. Theorem parity fixtures
   for the query side remain unrun.
5. **Assurance ceiling.** Checked rewrite replay shares the admitting
   library, so it cannot detect a library-wide misjudgement; upgrading
   beyond pinned egglog 2.0.0/vendored egg for independent certificates
   needs the compatibility and assurance review §13 requires.
6. **Unrun validations.** The `aries` matrix and `bench/Cargo.toml` suite
   were not rerun under the shared-runner disk reserve. The new dependencies
   are feature-gated and absent from those graphs, and the default `cp`
   matrix did fully pass twice, but those profiles are argued, not measured,
   here.
