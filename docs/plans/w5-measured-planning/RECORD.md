# W5: Measured planning and honest fusion proposals

This slice covers part of [T12 and T13](../../architecture.md#acceptance-suite).

## Work log

1. Reproduced three defects with failing tests. An unrelated planned filter
   reduced the prompt reservation for a branch it did not feed; an unrelated
   observation changed the model route during `replan`; and a shared fusion
   key claimed execution and reduced the cost of separate invocations.
2. Removed the planner-wide rolling row estimate. A typed binding of
   `input_key.rows` to a predicate filter's `/kept` relation is the only
   supported propagation rule; an ordering edge or scalar binding does not
   count. Static planning uses that producer's estimate, while a revision
   uses the materialized row count. Other inputs keep their declared estimate.
3. Kept fusion proposals visible without applying hypothetical discounts.
   The proposal names both same-route operations. Budget admission uses the
   undiscounted estimates until a real combined invocation is implemented.
4. Added a failing public continuation test proving that a forecast of two
   kept rows would admit a synthesis request against a 60-token allowance even
   though the bound filter retained eight. The ready frontier now revises the
   synthesis cost before reservation and records the producing receipt hash.
   Resume preserves the completed filter receipt instead of replaying it.

## Evidence and remaining gates

- [Runtime regressions](../../../tests/measured_planning.rs) exercise admission
  and continuation with real predicate filtering and a controlled host reply.
  They verify that the model request estimated at 80 (not 20) tokens is
  refused under a 60-token cap, and that a 150-token cap cannot buy two
  separately reserved requests estimated at 100 tokens each.
- These are cost estimates, not tokenizer counts. The revision changes
  unstarted synthesis planning and does not alter task acceptance conditions.
  The public legacy `replan_with_policy` API retains its advisory floor only
  when no explicit quality policy was provided.
- General per-operator feedback, authoritative cross-process plan revision
  admission, scheduling leases, and real provider batching with exact output
  and cost correlation remain open.

Validation on Linux with Rust 1.96.1: exact-only and Aries `--all-targets`
suites passed after a shared lock-lifetime fix; the subsequent focused suite
added a no-op revision case and passed all three tests. The benchmark suite
passed seven tests, the architecture ledger audit and Aries Clippy passed,
and `src/replan.rs` had maximum CRAP 7.1 and no Dryer matches at 0.8.

## Review follow-up

- Added a public failing test for a binding that grows above the declared
  model baseline. Both one-shot and resumable execution now revise the
  estimate before reserving; an explicit candidate is scaled against its
  original estimate, not against an overwritten row count.
- Added a failing test where the cheapest candidate falls below an explicit
  quality requirement but a costlier route qualifies. Ranking now uses the
  explicit floor alongside the legacy advisory estimate. This aligns selection
  with admission; it does not establish calibration authenticity.
- All five measured-planning tests, the 29 W1 execution tests, the ten
  learned-executor tests, and the three focused replanning unit tests passed
  after the follow-up. Six selected revision mutations were killed in the
  preceding slice; this is not a full-file mutation score.

## Undispatched holds

The W1 frontier test exposed a bookkeeping error: when a sibling reservation
failed, the coordinator reported unknown provider exposure for a request it
never sent. Its prepared prompt could also appear as committed run state.
Failed admission now releases the undispatched holds and leaves prepared
prompts and injection estimates uncommitted. A possibly sent provider
request still retains its uncertainty.

Budget reporting now exposes active estimated dollars and unresolved cancelled
completion-token and GPU-second estimates. These totals describe existing
holds; admission arithmetic and the portable snapshot format are unchanged.

With a dollar limit configured, a model invocation needs an admitted model
price before reserve; an unknown model, missing model identity, or missing
price table no longer bypasses the cap. Provider-free exact work without any
token or GPU use can still reserve at zero dollars.

MCP `execute_plan` accepts per-run `budget.max_calls` and
`budget.max_concurrent`. The durable stdio regression restores the original
limit when resuming in a new process: a client cannot widen it on resume.
These limits count the run's dispatch reservations, not provider requests a
host makes on its own.

A measured receipt must match the reserved operation, pass its integrity
check, and contain finite nonnegative meter values before settling a live
hold. A broken executor receipt becomes an unresolved result in both Rust
execution paths, with the estimated exposure retained rather than reported
as measured zero. The reservation remains eligible for a valid late receipt.

## Strict context fit

`StrictPacket` checks the exact rendered prompt and host-declared stable
prefix, tool overhead and reserved output. A Rust host can supply the target
tokenizer; an MCP host can supply its token limit and explicitly attest the
one-token-per-original-byte bound and framing assumptions. Missing attestation
reports unverified fit rather than claiming the limit holds. The wire returns
the counted text separately from the legacy fact block. Mandatory material
that does not fit returns an unmet constraint, and optional caller-declared
bundles are kept or omitted as a unit.

The Rust runtime also offers `PlannerConfig::prompt_policy` for new
`NeuralSynthesis` dispatches. It checks the rendered prompt and declared
framing before reserving budget. A strict exact policy persists the tokenizer
identity, not its implementation, and refuses new work after restart unless
the host re-injects the named counter. Integrations must use those prompt bytes
and account for any provider-specific framing. MCP `execute_plan` admits native
sampling under the same opt-in attested bound, counting the actual schema
instruction before dispatch. Native sampling requests no more output than
reserved; fallback clients receive the reservation. Retry reads the policy from
the checkpoint, not from replayed arguments.

Rust callers can declare explicit support, qualification and disconfirmation
links. Overlapping links form one atomic
group; dangling or ambiguous references are refused. Tests sweep the token
limit to check that claims cannot travel without their declared evidence.
Inferring these links remains a separate acceptance gate.

## Recoverable source omissions

Rust hosts can append a cited source range to `ResolvedContext`. The context
builder obtains the UTF-8 bytes from `FileCorpus` under the live grant and
labels them as a source assertion, not a verified claim. Both packers preserve
the citation when they omit that fact. The serialized omission carries the
handle, not the text. Derived facts retain their producer pointers and an
omitted literal is not advertised as recoverable.

The `co_context` tests reopen the same bytes after reopening the store,
exercise stale and denied grants, and check that forged or non-text ranges
cannot enter the prompt. `file_corpus` covers the underlying persisted
snapshot and range reads. Host and MCP retrieval workflows are not qualified
by these tests.

## Declared context ranking

Rust hosts may score optional evidence groups with declared relevance,
producer and coverage preferences and a weight for disconfirmation. The
packer exposes score components and keeps mandatory groups and linked
evidence intact. Without a policy, the existing selection order is unchanged. The
`context_ranking` fixture compares results across a range of limits: ranking
can keep a relevant fact an order-only prefix omits, but can also omit exact
and more complete material to honor the host's preference. This establishes
selection behavior, not retrieval or answer quality.

## CPU timing observations

Native work counts (rows, graph edges, SMT assertions, CP work units) do not
replace a planning CPU estimate with an observation. Wall latency for learned
and entity-check execution is also not CPU time. These paths mark CPU time
unobserved; receipts from hosts with a real meter still update the ledger.
MCP `route_ledger` sums only observed CPU and labels the result as complete,
partial, or unobserved, so an unmetered route does not report a measured zero.

## Mixed benchmark timing

The benchmark's mixed route evaluates Datalog once, calls the provider with
the bound prompt once, and resumes that same plan. Correctness for the exact
leg comes from the completed run and an independent oracle. Elapsed time is
measured at the host across each route, rather than added up from receipts.
New artifacts state their timing basis; historical tables retain their
original numbers and rendering. The mock verifies call counts, bindings and
unobserved CPU reporting. Synthesis is not graded and its reply records usage
only. Neither the mock timings nor the completed runtime status establish
end-to-end answer quality.
