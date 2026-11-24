# W11: typed Boolean verification

`verification::VerificationController` checks an immutable Boolean
acceptance formula under recorded Boolean assignments. Admission bounds the
formula, rejects conflicting assignments, and prevents callers from
providing raw solver commands. The controller selects a locally discovered
Z3 or cvc5 backend and correlates the result to the exact submitted problem.

An unsatisfiable refutation means the formula holds under the recorded
assignments; named support is attributed to the solver's core, not reported as
a proof or as minimum support. Recorded and candidate assumptions are reported
separately. A satisfiable refutation gives a violation
only if its model, together with the submitted assignments, actually
falsifies the formula. Missing bindings remain visible as partial witness
scope. Unknown, timeout, unserved backend, invalid witness, and refusal
remain unresolved, distinct from both domain verdicts.

A host-proposed candidate can add assignments to free variables for a second
check, without replacing the primary verdict, changing the acceptance formula
or dropping recorded inputs. The two checks share one dialogue allowance.
Elapsed time is measured locally; the run's clock governs admission of new
dialogues. The version probe and the solver dialogue have separate timeouts.

The `verification::tests` suite exercises the attribution and budget rules
with controlled replies, and real Boolean checking with local solvers. The CI
command sets `OFFLOAD_REQUIRE_VERIFICATION_SOLVERS=1` to require both Z3 and
cvc5 for the backend attribution test. This is a Rust library profile, not
an automatic repair loop or an MCP route. Candidate generation, repeated
failure detection, parent-runtime budgeting, durable artifact recovery, and
textual support and retrieval judgments remain open.

## Verbatim citation checking

`grounding::check_quote` compares a host's quote with the bytes returned by
`FileCorpus::reopen` for its revision-pinned citation under the current grant.
The constructor rejects empty quotes and quotes over 1 MiB before copying or
hashing them. The grant separately bounds the source read.

Reproduction establishes byte fidelity, not entailment or truth. A mismatch
reports both lengths and the first differing byte position, not a contradiction
between claims. If no comparison ran, the report retains the corpus error and
names the omitted locator. The outcome directs the host to record the
reproduction, revise the quote, gather evidence, or report a verifier fault.
Expired or out-of-scope reads and broken corpus objects never count as
negative observations.

`tests/grounded_quotes.rs` uses real filesystem storage, including expired and
retargeted grants, malformed locators, tampered and missing chunks, and the
same citation first used to populate a context fact. The profile is in-process
only: it neither rewrites an answer nor establishes semantic support,
cross-source contradiction, or retrieval sufficiency.
