# W7 — Versioned feedback episodes

`compute_offload::episodes::export_episodes` prepares neutral, versioned
evaluation records from supplied execution runs. It reports route origin,
producer versions that the receipts actually carry, resolved inputs where
they can be attributed, coverage, cost, and separate externally supplied
labels. It never modifies the runtime, calibrator, or capability registry.

A receipt digest is an integrity check, not proof that the source ran. The host
supplies trusted run records and observer labels. An observation shared by
multiple attempts is refused rather than attached to the first one. Ordinals
count refused records, and neither a predecessor link nor a producer citation
is filled across a refusal. Producer citations use the preceding run order,
not a later receipt. Superseded or undelivered inputs and ambiguous confidence
joins remain explicitly unattributed.

The public fixtures use real planner runs with controlled inference and labels.
`tests/w7_learning_episodes.rs` exercises a learned-to-prior handoff, replay,
binding, wrong or ambiguous digest, changed record order, and no promotion on
an observed success. This is local runtime evidence for CO-LEARN-01/T19, not
an evaluated workload. The durable export/reload workflow, calibrator identity
in receipts, grounding tests for promotion, and cross-provider transfer are open.

The advisory isotonic calibrator now pools equal scores before enforcing
monotonicity. Reversing equal-score observations previously changed its answer,
and nonfinite samples could propagate a nonfinite estimate. The refit counts
only valid observations, and the cascade skips candidates with nonfinite
scores. These are numerical correctness checks, not live calibration evidence.

## Learned routing admission

Counting executors show that a learned estimate cannot bypass the host's
budget, authorize an unregistered head, or publish a result below a required
quality floor. Both runtimes settle the learned receipt before reserving the
fallback, which is charged only to its own hold. A resumable synthesis
checkpoint pends only model routes, including a model fallback selected
after a below-floor learned result. A checkpoint can retain prior attempts,
but only the terminal receipt supplies outputs to dependent operations.
If binding rules out the learned arm before it runs, its unused reservation
is released instead. When the last fallback is unavailable and produces no
receipt, the dependency remains unbound even after multiple handoffs.

The operation ledger sums tokens, GPU time, and elapsed time across
sequential attempts. It adds measured CPU time from earlier attempts and
preserves the plan estimate when the terminal attempt has no CPU timing.
When no terminal receipt exists, it records only attempted work, retaining
the planned route with zero result quality. Learned synthesis applies strict
prompt admission before its own hold and checks the declared output schema
before passing its result to another arm or a dependency.

Admitting a candidate on an estimate does not waive the check on its result;
`PermitDegraded` remains an explicit policy. These are runtime fixtures for
CO-LEARN-02, not model quality or artifact promotion evidence.
