# W10: in-process positive reachability

The Rust view maintains one pinned positive reachability rule pack over
host-supplied versioned edges. It shares the rule text with the shipped
Datalog executor; the maintenance algorithm is separately checked against
fresh evaluation. On retraction it removes and re-derives the affected region
so a positive cycle cannot keep conclusions alive solely by referring to itself.
A conclusion that still has an independent derivation survives; dependent
context handles are invalidated when a conclusion disappears.

The view distinguishes completed, pending and superseded revisions. Applied
update identities are retained up to an explicit cap, and out-of-order
deliveries do not advance over gaps. Ceiling violations do not publish a
partial snapshot. Changes to learned or interpretive state are declined rather
than applied to the exact view.

The per-revision work budget counts worklist events and support visits,
including unlinking supports and checking whether their premises remain.
It is not a CPU or wall-time measurement; the separate shape limits bound
the retained maps the view copies for rollback.

`incremental_view` compares complete outputs and rule/fact identity against
fresh Datalog across inserts, corrections, retractions and cyclic graphs.
It exercises affected support, dependent context handles, duplicate and
out-of-order deliveries, and cap refusal. This is in-process only: the host
maps its source revisions to ordered deliveries. Durable snapshots,
restart/checkpoint recovery, retained history, cache integration and
general negation or aggregation are not implemented here.

## Historical replay after live replacement

Separately, `historical_evidence` joins the existing filesystem cache and
corpus APIs. After a revision becomes stale or a run is superseded, a host
can replay the original receipt and reopen the precise bytes with a grant
for the retained snapshot. The restart fixture passes identifiers only to
the new process; it re-derives the original answer from the reopened bytes.
A dependency absent from the retained snapshot cannot resolve to the
current revision instead.

This is not compaction or evidence discovery. A host retains the snapshot
and citation and declares each cache dependency. The cache does not attest
that a receipt was derived from those source bytes, nor does a cache
dependency alone identify the scope or grant needed to reopen them.
