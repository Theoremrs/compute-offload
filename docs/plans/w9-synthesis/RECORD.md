# W9 — Unary integer synthesis

## Delivered slice

The typed Rust API at `compute_offload::executors::sygus` connects to a trusted,
host-installed cvc5 executable. The first profile takes one mathematical integer
in a declared signed-64-bit interval and selects a closed term from an explicitly
admitted subset of `x`, `-x`, `x + 1`, `x - 1`, `0`, and `1`. The unchanged
specification is equivalence to a supplied affine reference over the whole
interval. There are no raw solver scripts, dynamic imports, callbacks, strings
interpolated from the problem, or generated native code.

The adapter structurally admits only those terms and then uses a separate Rust
validator. The difference between two affine functions is affine, so equality
at both interval endpoints proves equality throughout the interval. A singleton
needs one check. The validator uses `i128`, which represents the exact result of
the admitted specification at every `i64` input. Search wall time and validation
comparisons have separate allowances.

The report binds the profile, immutable problem and source interpretation
revision, cvc5 version, command, and host-provided deployment revision (via
backend identity). A successful report additionally names the validator. `infeasible`
is cvc5’s result for the posed grammar and interval; it is not an independent
unsatisfiability proof. `fail`/`unknown`, a wall deadline, and execution/protocol
failure cannot become `no_solution`. The transport requires a clean subprocess
exit before admitting any result.

Reuse requires the exact problem and deployment, and an input inside the
original interval. The Rust host can also pass saved `SynthesisRun` JSON to
`Cvc5Synthesis::readmit`. This treats the bytes as untrusted, repeats the
bounded grammar and affine checks without launching cvc5, and returns only
the evaluated value. It does not authenticate the report or reconstruct a
trusted run. The host supplies current interpretation and deployment
identities and reconnects when its cvc5 build changes.

## Registry, planner and MCP wiring

The same profile now reaches a plan step through the ordinary route, reusing the
typed request and report semantics instead of duplicating them.

- `OperationKind::UnarySynthesis` (`"unary_synthesis"`) is a canonical operation
  kind on the symbolic-offload axis. Like `equality_rewrite` it
  `requires_local_execution`: normalization replaces any caller-supplied
  candidates with exactly one `cpu_affordance` arm for affordance
  `sygus.unary_integer`, so the planner can never select a model, a cache entry,
  or a learned arm for a synthesis obligation. `choose_candidate`, the cache-hit
  gate and the learned dispatch gate all honour that rule, and online replanning
  revises only model steps, so the route is stable after binding.
- The single arm's estimate comes from `sygus::planned_cost`, which charges the
  request's own `search_timeout_ms` as the CPU allowance and adds the fixed
  process start-up allowance to latency. An absent deadline plans and enforces
  the profile ceiling of 30 s; a deadline the planner cannot read as a valid
  integer also plans that ceiling, and the adapter then refuses the request
  rather than searching under an unintended bound. A refusal therefore keeps its
  reservation instead of looking free. Because the kind `requires_local_execution`,
  a historical observation can refine only this arm's timings under the existing
  rule — it cannot raise its quality from 0.0, so an explicit `require` policy
  still blocks a synthesis step rather than being admitted by timing history.
- `executors::sygus::SynthesisExecutor` implements `OperationExecutor` for the
  kind. It admits the canonical JSON, lowers it to the typed `SynthesisProblem`
  with the host's source revision, checks an optional `expected_backend_identity`
  pin, and only then calls `Cvc5Synthesis::synthesize`. Admission and the pin are
  resolved before any subprocess starts, so a rejected request consumes no search
  allowance. Grammar, interval, universal validation, protocol decoding and
  transport classification stay in the typed adapter.
- The receipt `output` is the canonical `unary_synthesis_run` document. Every
  post-admission status repeats the profile, the exact obligation with its source
  revision and problem identity, the backend identity and version, and the
  deadline actually enforced. `solution` adds the term, the validator name, the
  assurance scope `cvc5_search_plus_affine_endpoint_validation`, and
  `artifact_reuse: in_memory_report_only` — nothing claims durable artifact
  reuse. `no_solution` says `cvc5_infeasible_for_admitted_grammar`. `unknown`,
  `timeout`, `protocol_failure`, `transport_failure` and `invalid_candidate`
  carry `assurance: none` plus a typed reason, so a resource limit or a broken
  pipe cannot read as "no such function exists". `invalid_candidate` separates
  the candidate's fate from the search result with a `rejection` code
  (`outside_grammar`, `counterexample` naming one violated input,
  `validation_budget`). `invalid_input`, `stale_backend` and `unavailable` say
  nothing about the problem at all.
- CPU time is marked unobserved on every synthesis receipt, including a
  completed search: the subprocess wall deadline is not a measured CPU
  quantity. Latency is measured, and a solution's quality is 1.0 only inside its
  proved interval with `coverage: full`; every other status reports 0.0.
- Without a registered executor the kind returns a typed `unavailable` receipt in
  both runtimes, with `evidence: unresolved`, no backend attestation and no
  reservation held, so a saturated budget cannot misreport a missing capability
  as a budget refusal. This mirrors the host-route rule already used for
  `code_exec`.
- The executable and both identities are host attestation, never operation data.
  `SynthesisCapability` requires an absolute binary plus real deployment and
  source digests; `parse_digest` rejects a zero digest as unset. The MCP server
  reads `OFFLOAD_CVC5_BINARY`, `OFFLOAD_CVC5_DEPLOYMENT_REVISION` and
  `OFFLOAD_CVC5_SOURCE_REVISION` once per process, requires all three together,
  and fails the tool call with a deployment diagnosis if the install is missing,
  relative or broken — it does not degrade that into a solver outcome. Unlike
  `constraint_check`, this kind performs no `PATH` discovery, so the default
  registry never advertises it.
- Canonical schemas: `spec/schemas/unary_synthesis_request.json` and
  `spec/schemas/unary_synthesis_run.json`, with golden fixtures exercised by
  `tests/schema_conformance.rs`. The three v0 schemas that enumerate operation
  kinds (`operation`, `operation_dag`, `execution_receipt`) gained
  `unary_synthesis`. The request schema deliberately does not encode `lower <=
  upper` or i64 range: it describes the wire, and the adapter is the admission
  gate. The kind is also listed in the decompose contract table, the
  `DECOMPOSE_SYSTEM_PROMPT` kind guide, and the README.

## Evidence

- `cargo test --locked --no-default-features --lib executors::sygus`: grammar
  rejection, universal counterexample including a case that passes the first
  input, validation allowance, protocol framing, and subprocess status tests.
  The status tests use a native process fixture, not a real cvc5 unknown result.
- `OFFLOAD_TEST_CVC5=/usr/bin/cvc5 cargo test --locked --no-default-features --lib real_cvc5_search_is_scoped_and_reuse_requires_current_identity -- --ignored`:
  cvc5 1.0.3 returned an admitted solution and genuine infeasibility. The test
  also checks mathematical-integer results at machine extrema and refusal after
  assumptions, grammar, specification, source, or deployment changes.
- Review exposed malformed multi-expression output and an early-exit race in
  the subprocess writer. Both regressions failed before the fixes; malformed
  responses are now rejected and an early nonzero exit retains its exit code.
- All six focused tests (including cvc5), the exact-only `--all-targets` suite,
  exact-only Clippy with `-D warnings`, and formatting passed.
- Crapper peaked at 9.0 for the new adapter; Dryer found no duplicates at 0.8.
  The mutation run was stopped under shared runner storage pressure, so there
  is no complete mutation result for this slice.
- The Linux CI matrix installs cvc5 and Z3 and explicitly runs the otherwise
  ignored native-solver checks. The CI commands passed locally with cvc5 1.0.3
  and Z3 4.8.12; hosted CI was not run from this branch.
- `cargo test --locked --no-default-features --test w9_unary_synthesis`: 15
  public-route tests, no cvc5 required. Planning shape and deadline-driven cost,
  no `PATH` discovery in the default registry, typed `unavailable` in both
  runtimes with no reservation held, an explicit `require` policy refusing before
  any search, a cached value never substituted for a search, operation data
  unable to select an executable or an identity, backend pinning checked before
  dispatch, request canonicalisation and refusals, a bound interval reaching the
  solver, and the `unknown`/`timeout`/`protocol_failure`/`transport_failure`/
  `invalid_candidate` branches on a native process fixture that reads its script
  to EOF like cvc5. A concurrent Linux run hit `ETXTBSY` at the fixture's
  version probe. The unit and integration fixtures both bound retries for
  that specific spawn race; real solver calls are not retried.
- `OFFLOAD_TEST_CVC5=/usr/bin/cvc5 cargo test --locked --no-default-features
  --test w9_unary_synthesis -- --ignored`: real cvc5 1.0.3 through the public
  registry — a proved `solution` at `i64` extrema and on a narrow interval, a
  grammar-scoped `no_solution`, a stale pin refused against a replaced
  deployment, and the same `output`, evidence and backend identity over MCP stdio
  as in process.

## Still open

T24 is partial. Additional synthesis grammars, hard process memory isolation,
and automatic dependency invalidation and artifact selection through the
runtime cache remain open. MCP receipts are not inputs to the typed Rust
readmission method.
