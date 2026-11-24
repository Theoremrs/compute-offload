# W9: First standalone equality profile

[Architecture §13](../../architecture.md#13-equality-rewriting-and-syntax-guided-synthesis)
calls for two distinct integrations. This change delivers one pure expression
profile through the standalone runtime. The query optimizer and cvc5 synthesis
remain separate gates.

## Work log and rationale

1. Read the v2.1 ledger, public execution paths and pinned RustyRedDB source.
   The Datalog gate refuses equality rules. The query optimizer needs Rusty Red
   query IR, registries and snapshot identity; it cannot consume the general
   operation DAG. Reuse the pure upstream engine rather than either of those
   routes or a local implementation.
2. Wrote public-entry tests first. On `b48f762` they failed because the
   runtime rejected the unknown `equality_rewrite` operation.
3. Added the direct dependency at the existing Datalog pin, typed admission,
   upstream saturation and extraction, a same-engine candidate check, and
   shared execution through Rust and MCP. Kept the only admitted rule pack
   byte-identical to the existing parity fixture and left routing and accounting
   with the enclosing runtime. The dependency adds no new package to the locks.
4. Added boundary and real stdio cases and updated the public schemas, contract
   and ledger. No architecture requirement or acceptance case was removed.
5. Used the mutation results to test the expression-size boundary with each
   child oversized in turn. Retested serially with clean adapter builds so
   each mutation exercised its own compiled code.

## Evidence and limits

- [Public Rust tests](../../../tests/equality_rewrite.rs) invoke the real
  engine, verify rule-pack identity, and distinguish fixed point from iteration
  exhaustion. They cover integer fidelity, effects, malformed or stale input
  and a missing custom-registry adapter.
- [MCP stdio tests](../../../tests/mcp_stdio.rs) compare the result and evidence
  to Rust through a fresh server process. The run uses the exact-only build
  without a Python worker or model call.
- The rule pack is the same as the [pinned RustyRedDB fixture](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-egraph/src/tests.rs)
  and the [embedded Theorem fixture](https://github.com/Travis-Gilbert/Theorem/blob/f2ebcef858f25ff65b1b1c674cbcbac01abe1364/rustyredcore_THG/crates/egraph/src/tests.rs).
  The latter ran successfully in a scratch crate with the `syn/full`
  build-dependency workaround used in RustyRedDB. Both it and the standalone
  API extracted `(Num 7)` from the same fixture. This was not a Theorem
  workspace or downstream integration test.
- `CO-EQ-01` through `CO-EQ-04` remain partial. T23 still needs query lowering
  against authoritative snapshots/registries, checked query replay and
  resource limits beyond expression size and iterations. The same-engine
  check is not an independently verified proof. The query engine, cvc5 SyGuS,
  and Theorem adoption were not delivered.

## Validation

Linux x86-64, Rust 1.96.1:

| Check | Result |
| --- | --- |
| `cargo test --locked --all-targets --no-default-features` | 224 passed |
| `cargo test --locked --all-targets` | 240 passed |
| `cargo test --locked --all-targets --features aries` | 248 passed with a separate target directory |
| `cargo test --locked --manifest-path bench/Cargo.toml` | 7 passed |
| Clippy with `--locked --all-targets -- -D warnings` for exact-only and Aries profiles | Passed |
| Root and benchmark formatting; `git diff --check` | Passed |
| Crapper on the new adapter with LLVM coverage from `equality_rewrite` | Maximum CRAP 9.2 |
| Dryer on the new adapter at 0.8 | No duplicate candidates |
| Mutator on the new adapter | 15 killed, 0 survived |

Each Rust test profile skipped the existing two installed-worker and two
external SMT tests. A concurrent exact-only build overwrote the first Aries
matrix's MCP binary at the shared target path; the isolated rerun passed
without changing the test or the adapter.

## Review follow-up

Public-entry regressions reproduced two defects: equality refusals reported a
measured zero CPU time, and historical cost samples could authorize an
equality rewrite under a quality floor. Refusals now report CPU time as
unobserved, and the required local routes use historical timing without
inheriting quality. The same routing rule also guards ready-step dispatch
after resume. Selective registries can register the shipped executor, and the
decomposition prompt and legacy evidence fallback now recognize the profile.

Both regressions failed before the fix. The exact-only, default and Aries
matrices passed after it (225, 241 and 249 tests respectively, four ignored
in each). Aries Clippy and the adapter's Crapper check also passed.
