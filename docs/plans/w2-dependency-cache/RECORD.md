# W2 — Durable dependency cache

`FileDependencyCache` records an execution under a scope and invocation ID,
with its receipt and declared source revisions and procedure versions.
Repeated delivery of the same invocation converges on its original record;
different invocations stay distinct even when their receipts match. Lookup
checks a caller-supplied authoritative dependency view without rewriting
history. Replay reopens the recorded bytes even if the artifact was
invalidated or superseded; it never reruns inference.

Selective maintenance settles only records with the matching dependency.
The original dependency metadata remains available for historical replay.
Cross-process tests reopen these records; other regressions check that
fabricated retraction causes, corrupted records, and supersession cycles
are refused. Receipt digests check integrity, not authenticity.

Retractions first publish a durable marker scoped to one exact source
revision or procedure version. A scan can be interrupted or encounter
contention without making a retracted revision fresh again. Late records
remain inspectable, but lookup denies them as reusable even against an
obsolete view. Lookup and replay can deliver an already-committed
invalidation under the run lock without rewriting the recorded answer.

This host-facing store is not the planner's in-memory cache. It does not
choose a current result among distinct executions. The host still supplies
the current dependency view. Automatic corpus integration, cross-scope
maintenance, and validated incremental update rules are separate
qualification gates for CO-CACHE-03/04 and W10.
