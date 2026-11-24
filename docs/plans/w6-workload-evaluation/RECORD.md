# W6: Offline scoring and qualification foundation

This slice builds the measurement half of [T17 End-to-end research](../../architecture.md#acceptance-suite)
for [CO-VAL-03](../../architecture.md#19-delivery-ledger-and-release-gates) and
[CO-PLAN-06](../../architecture.md#8-planning-capability-cost-and-quality): a
standalone scorer that turns a predeclared profile, per-route observations and a
digest-sealed label set into a qualified JSON report. Definitions and usage live
in [OFFLINE-SCORING.md](OFFLINE-SCORING.md).

It is deliberately **not** a provider runner. No route is executed, no model is
called, nothing is priced, and no live evaluation was attempted.

## Work log

1. Split the inputs into three documents with one owner each: a profile that
   predeclares the split, the instance denominator, the routes, the pinned
   label/model/corpus identities and the gates; per-route observations holding
   only what a route produced; and the label set. The profile is itself digested
   into the report, so a later reader can tell whether the thresholds in an
   artifact are the ones that existed before the routes ran.
2. Made label exclusion mechanical rather than procedural. Observations are
   validated against a closed field set that admits no gold field, and every
   route input validates before the label file is opened, so gold material in
   route output is refused (`leakage`) instead of absorbed. A test corrupts both
   the leak and the digest at once and still reports the leak, which is what
   proves the ordering.
3. Pinned the label set by a digest over its canonical bytes (`--print-digest`
   seals it, the profile records it). Digest checking runs before shape
   checking, so an edited label set is a provenance refusal rather than a
   formatting problem however small the edit looks. Changed model or corpus ids
   refuse as well: a new version invalidates a predeclared comparison instead of
   silently reusing its thresholds.
4. Separated candidate recall from final supported quality and gave each metric
   one honest denominator and unit, published next to its exact counts: micro
   recall over gold candidates, full recall over candidate-bearing instances,
   exact supported and exact supported-plus-cited rates, clean composition and
   the unresolved-outcome share over the declared instances. Exactness is
   all-or-nothing, and answering where the held-out expectation is not
   `supported` is an over-claim rather than credit.
5. Kept `failed` and `unavailable` as typed unresolved outcomes inside the
   declared denominator, each with a reason, so skipping hard instances cannot
   raise a rate and a pre-expenditure decline cannot read as a paid failure. An
   unresolved row claims no composition loss, because it produced nothing to
   attribute.
6. Published per-instance composition gaps with the offending ids: missed and
   unsupported candidates, missed and unsupported answers, missing and
   unsupported citations, over-claims and unresolved outcomes. This is where an
   end-to-end run fails in ways independent per-operator scores miss.
7. Kept descriptive evidence and uncertainty evidence distinct. Wilson intervals
   attach only to instance-level rates and only when the profile predeclares a
   confidence level; micro recall carries an explicit clustering note instead,
   because candidates inside one instance are not independent draws. A gate over
   an empty denominator is `indeterminate`, never a pass.
8. Distinguished controlled fixtures from held-out input through
   `evidence_class`, recorded in the report along with `live_evaluation: false`.
   The scorer issues no acceptance credit and no signoff: `acceptance_credit` is
   constant `false` in every report, so nothing a route owner controls can turn
   a run into acceptance, and a held-out report remains input to a separate
   human record.
9. Left route comparison out. An honest paired comparison needs a split sized and
   designed for it; on a six-instance denominator it would invite reading a
   p-value as a finding. The report shows overlapping intervals instead, which
   says what the split can and cannot distinguish.

## Evidence and remaining gates

- [bench/offline/test_score.py](../../../bench/offline/test_score.py) holds 22
  tests over tiny synthetic fixtures: metric arithmetic and denominator/unit
  honesty, recall reported apart from answer quality, all-or-nothing exactness
  with citations, over-claims, unresolved outcomes staying in the denominator,
  composition gaps, gate resolution and roll-up, interval scope, digest pinning
  and reorder behaviour, label-leakage ordering, missing/extra/invented
  instances for both labels and routes, identity drift, unpinned profile or route,
  unknown fields and metrics, malformed failure rows, an empty denominator
  staying indeterminate, and the CLI's exit statuses with its written report.
- The [fixture profile](../../../bench/offline/fixtures/profile.synthetic.json),
  [label set](../../../bench/offline/fixtures/labels.synthetic.json) and
  [two observations](../../../bench/offline/fixtures/observation.direct.json)
  demonstrate a passing route and a failing one on the same denominator, tied on
  candidate full recall and separated by answer exactness, citations and
  composition — the separation the requirement asks for is visible in the report
  rather than asserted by it.
- These are fixtures: evidence about the scorer, not about any model, route,
  engine or corpus, and they satisfy no held-out gate.
- Still open for T17 and CO-VAL-03: running the common task across real direct,
  retrieval, exact-preparation, LOTUS and Abacus routes; producing observations
  from those runs; sealing labels independently of the routes; recording real
  cost and latency (out of this scorer's scope by design); choosing a split
  large enough to compare routes; and a human held-out signoff record. Wiring a
  real split in is a new profile plus real documents, not a code change.
- The requirements ledger was intentionally not touched: `CO-VAL-03` and
  `CO-PLAN-06` remain `specified`, because this slice supplies tooling rather
  than the evaluated-workload evidence those entries need. Their status belongs
  with the held-out run.

## Validation

On the Cloud Runner with Python 3.11.6, from the repository root:

- `python3 -m unittest discover -s bench/offline -t bench/offline -p 'test_*.py'`
  ran 22 tests, all passing.
- Scoring the shipped fixture pair exits `1` with `qualification.status: fail`
  (`direct` passed all six gates, `retrieval` failed four), and writes a report
  whose `inputs` records the canonical digest of the profile, the label set and
  both observations, and whose `binding` records the pinned label digest,
  instance count and model/corpus ids.
- Re-scoring the same inputs with a fixed `--stamp` produced a byte-identical
  report.
- At the CLI boundary: supplying one of two declared routes exits `2` with
  `refused (coverage)` and writes nothing; a narrowed profile that declares only
  the passing route exits `0`; `--print-digest` output round-trips into
  `label_digest`; and an unreadable `--out` path exits `2` with `refused
  (output)`.
- No Rust, `bench/` Cargo, CI or `docs/requirements.json` file changed, so the
  Cargo suites were not re-run; the diff adds only `bench/offline/`, this
  directory, and a `__pycache__/` ignore entry for the Python trees the
  repository already carries. Nothing was installed and nothing was pushed.
