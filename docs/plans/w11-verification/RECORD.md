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
