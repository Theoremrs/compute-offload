# CO-MIG-04 fixture-contract slice (domain packs over public stdio MCP)

Two synthetic domain packs and one stdlib Python driver that runs both through a
single already-built `offload-mcp` binary over the public stdio MCP protocol.
The point is the CO-MIG-04 acceptance shape — research-specific labels, prompts
and criteria live outside the core, and two different domains ride the same
unmodified core — checked as a *fixture contract*. It is deliberately separate
from the offline held-out scorer child's `bench/` work: nothing here reads,
builds or influences `bench/`, `docs/requirements.json`, or any shared Rust file.

## Layout

```
examples/domain_packs/
  grant_research/pack.json   # Pack A - funding/partnership research
  session_context/pack.json  # Pack B - engineering-session context
  run_domain_packs.py        # driver (stdlib only)
  NOTES.md                   # this file
```

Every identifier, organisation, program, source id and number in the packs is
fabricated fixture data. No secrets, no real grant or customer records, no
network, no installs.

* **Pack A** narrows funding programs with an exact eligibility filter
  (`predicate_filter` over `min_award >= 500000`), carries per-row `source_id`
  provenance (`src_registry_v1`, `src_bulletin_3`, `src_blog_2`), models two
  sources that disagree about one collaboration (a `supports` edge at
  confidence 0.9 from the registry against a `contradicts` edge at 0.35 from an
  unreviewed scrape), prices that disagreement with `probabilistic_reliability`,
  and states an explicit missing-evidence case: `claim_vantage_funded` requires
  a node (`org_vantage`) and an edge (`funder_aurora -awards_to-> org_vantage`)
  that the corpus does not contain, so `verification_check` must name both gaps.
* **Pack B** recovers pending requirements exactly (`status_code == 0` keeps
  `REQ-14`/`REQ-16`, drops the satisfied and deferred rows), holds two
  contradictory records against one decision (`rec_baseline -attests->
  decision_417` at 0.95 versus `rec_amended` claiming the same decision with a
  `contradicts` edge at 0.30 and no ratification edge), carries one omission
  referent by construction — a bounded routing that drops facts and must hand
  back reopenable handles — and one unusable export row (`d_stale_export`, a
  one-ended edge) that the Datalog arm refuses and the protocol must keep typed
  as `unresolved` rather than lose.

## Usage

```
python3 examples/domain_packs/run_domain_packs.py [path/to/offload-mcp]
```

Binary resolution: the argument, else `$OFFLOAD_MCP_BIN`, else
`<repo>/target/debug/offload-mcp`, else `<repo>/target/release/offload-mcp`.
The driver never builds: if no binary exists it reports it unavailable and exits
2. Exit 0 = contract held, 1 = a contract check failed (each failure is printed
with the pack/call that produced it).

A pack is neutral wire material only: `pack.json` declares operations and a
graph snapshot, and its `calls` name them indirections (`operations_from`,
`snapshot_from`, `reopen_of`). The driver substitutes the declarations and sends
plain `tools/call` requests — `route_operation`, then one `route_ledger` — over
one stdin/stdout session. There is no domain-specific code path, flag, tool or
registry entry anywhere in the request.

## What the driver holds down

* **Typed envelope** — `structuredContent` carries `facts`, `receipt_digest`
  (`sha256:<64 hex>`), `residual_instruction`, `injected_token_estimate`,
  `token_accounting`, `truncated`, `total_available`, `evidence`, `omissions`,
  and the text block is the same JSON the structured result reports.
* **Evidence as available** — `evidence` runs one entry per raw fact line (a
  relation-valued producer emits several lines under one label), each entry
  names a declared `operation_id` as its label and producer, its class is one of
  the seven wire classes, and `quality` is null or in [0,1]. The core-authored
  residual instruction names exactly the class set the kept facts carry, and
  claims all-exact only when that is true.
* **Coverage as available** — annotations live only in the counted
  `rendered_prompt`, where an exact line carries no qualifier, a non-exact claim
  carries `(q=..)` matching its evidence entry, and `cov=` appears only for a
  producer that recorded coverage. The default CPU arms record none, so no line
  in this slice may claim any — the driver asserts that rather than assuming it.
* **Unknowns as available** — a refused operation stays a fact typed
  `unresolved`; every omission is a handle with `label`, `producer`, `path`,
  `evidence` and `reason`, is disclosed by the `(n of m facts shown; k omitted,
  reopenable by handle)` line in the counted text, never also rendered, and is
  proven against the sibling full routing: kept ∪ omitted reproduces it exactly,
  and kept lines are byte-identical to it. (Pairing is declared by `reopen_of`,
  not inferred from `receipt_digest`, because that digest covers measured latency
  and legitimately differs between two runs.)
* **Limit honesty** — the legacy heuristic path never claims a fit and never
  reports `rendered_prompt`; the bounded call is checked end to end (byte bound
  = UTF-8 bytes + 1, total = envelope + reserved output + bound, verdict against
  the requested limit) with `fit: verified` and both attestation flags set.
* **Ledger tap** — exactly one `route_ledger` row per routed call, each row with
  the full tap shape, its digest and `operation_kinds` matching a real call and
  its `caller_surface` carrying the pack identity.
* **Domain neutrality** — each pack's own words must appear in its fact payload
  and must never appear in any core-authored string (residual instruction,
  evidence class names, omission reasons, accounting, tool and server names).
  Both directions are checked, so a probe that never reaches the payload fails
  instead of letting the leak check pass vacuously.

## Evidence observed

Run in this slice's worktree (`fc0fd3f`, branch `w9-equality-profile`) with
Python 3.11.6 and no cargo on PATH, against two prebuilt debug binaries taken as
found — nothing was rebuilt for this slice:

| binary | core commit built from | result |
| --- | --- | --- |
| `/home/user/compute-offload/target/debug/offload-mcp` | `afa42d4` | PASS, 3 routed calls |
| `/home/user/compute-offload-6/target/debug/offload-mcp` | `484bdc7` "Keep declared evidence with its claim under budget pressure" | PASS, 3 routed calls |

Both are contemporaneous checkouts of the same line; `484bdc7` does not descend
from `fc0fd3f`, and neither binary was verified byte-for-byte against its
checkout's source beyond "no tracked source file newer than the binary". Passing
on two builds that straddle the context/packing commits is the useful signal:
the fixture contract is a property of the public protocol, not of one build.

Non-vacuity was probed by mutation, each against a copy of the packs in `/tmp`
(never the committed ones): an impossible `token_limit` failed
`fit needs_more_budget != expected verified` and the minimum-facts floor;
dropping the refused operation while keeping its declared class failed the
evidence-class set; an unreachable `reopen_of` sibling failed the pairing check;
a neutrality probe that never reaches the payload failed loudly. Changing only
the graph corpus's edge provenance correctly did *not* fail — snapshot
provenance is input to the graph arms and never surfaces as a routed fact, which
is a limit of this slice, not of the core.

## Scope and limits

* Contract evidence only. No real workload quality, savings, latency or accuracy
  is measured, and nothing here supports a provider or model claim: the
  attestation string exercised is a host-declared counting bound, and the driver
  checks that the core reports it honestly, not that any provider fits it.
* No core change. The slice adds files under `examples/domain_packs/` only; the
  driver reads the binary and the packs and writes nothing else.
* Not a substitute for W6 acceptance: `docs/requirements.json` still records
  CO-MIG-04 as `specified` with an empty `evidence` list, and updating that
  ledger (and `docs/architecture.md`) is a separate, explicitly excluded step.
