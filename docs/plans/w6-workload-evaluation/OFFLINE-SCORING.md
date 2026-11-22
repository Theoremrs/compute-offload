# Offline scoring and qualification for held-out semantic evaluation

This directory records the measurement foundation behind [CO-VAL-03](../../architecture.md#19-delivery-ledger-and-release-gates)
(held-out results report sample size, uncertainty, model/corpus versions and
failures, with candidate recall measured separately from final supported-answer
quality) and [CO-PLAN-06](../../architecture.md#8-planning-capability-cost-and-quality)
(calibration scope, reference labels, versions and identity recorded before
acceptance comparisons) for acceptance case **T17 End-to-end research**.

It is a **scorer, not a runner**. Nothing here contacts a provider, executes a
route, prices a model call or measures latency. It reads three documents a
separate, already-completed run wrote, and refuses rather than inferring anything
they leave unstated.

- Scorer: `bench/offline/score.py` — standalone, standard library only, no
  install, no dependency on the Rust workspace or the `bench/` Cargo project.
- Fixtures: `bench/offline/fixtures/` — one sealed label set, one predeclared
  profile, two route observations.
- Tests: `bench/offline/test_score.py`.

## The three inputs

| Input | Owns | Must not contain |
| --- | --- | --- |
| profile | split id, declared instance denominator, route ids, pinned label digest/count and model/corpus ids, gates, optional confidence level | any route outcome |
| labels | per-instance expected outcome, gold candidates, gold answers with their citations, gold sources | route output |
| observation (one per route) | per-instance status, surfaced candidates, produced answers with citations, failure reason, reported model/corpus ids | gold material |

Field sets are closed on all three: an unknown field is refused, so a document
cannot smuggle in a label, a spare denominator or a threshold the profile never
declared. Instance coverage is exact in both directions for the label set and for
every route — a declared instance with no sealed label, a route that drops an
instance, a route that invents one, or a label for an undeclared instance is all
a refusal, never a silently rescaled denominator.

Label exclusion is mechanical, not procedural. An observation is validated against
a field set that admits no gold field (`label_leakage`), and every route input
validates **before** the label file is opened, so nothing on the route path can
reach label bytes.

## Sealing and pinning

Digests are taken over canonical bytes: sorted keys, no insignificant whitespace,
UTF-8. Reformatting a sealed file or reordering its object fields keeps the same
digest; changing any value, including reordering a list, does not.

Seal the labels first, then bind the profile to them:

```sh
python3 bench/offline/score.py --print-digest bench/offline/fixtures/labels.synthetic.json
# sha256:2ddbcbb3e2ff14bea7b937bf040743248075fd4871b067d74103e4251a6922eb
```

`label_digest` accepts that prefixed form or bare hex. An edited label set is
refused as a provenance failure before its shape is even examined, so post-run
label edits cannot masquerade as a re-score. `label_instance_count` must match
the sealed set's membership, and reported model/corpus ids must equal the pinned
ones or scoring refuses (`provenance`): changed identities invalidate a
predeclared comparison rather than reusing it, which is what CO-PLAN-06 asks for.

## Running it

```sh
python3 bench/offline/score.py \
  --profile bench/offline/fixtures/profile.synthetic.json \
  --labels  bench/offline/fixtures/labels.synthetic.json \
  --observation bench/offline/fixtures/observation.direct.json \
  --observation bench/offline/fixtures/observation.retrieval.json \
  --out bench/out/t17-fixture.json \
  --stamp 2026-11-22T00:00:00Z
```

- One `--observation` per declared route, and no more: a declared route with no
  observation, an undeclared route, or the same route twice all refuse.
- The only output is the JSON report: on stdout, and at `--out` when given.
- `--stamp` fixes `generated_utc`, so re-scoring identical inputs reproduces
  byte-identical JSON. Omit it for the current UTC time.
- Exit status: `0` every gate passed, `1` a report was produced but a gate failed
  or stayed indeterminate, `2` scoring refused (nothing written).
- Reports land in `bench/out/`, which is git-ignored. Every input digest is inside
  the report, so the inputs — not the artifact — remain the source of truth.

Tests:

```sh
python3 -m unittest discover -s bench/offline -t bench/offline -p 'test_*.py'
```

## Metrics, denominators and units

Each metric carries its own denominator and unit in the report, next to its exact
counts, so a reader never has to guess what a rate divided. A rate over an empty
denominator is `null`, never zero.

| Metric | Definition | Denominator | Unit |
| --- | --- | --- | --- |
| `candidate_micro_recall` | gold candidates surfaced, summed over instances | `gold_candidates` | candidate |
| `candidate_full_recall_rate` | instances where every gold candidate was surfaced | `candidate_bearing_instances` | instance |
| `exact_supported_rate` | reported answer set equals the gold answer set exactly | `declared_instances` | instance |
| `exact_supported_cited_rate` | as above, and every answer's citation set equals the gold citation set | `declared_instances` | instance |
| `clean_composition_rate` | instances carrying no composition gap | `declared_instances` | instance |
| `unresolved_outcome_share` | instances the route did not produce an outcome for | `declared_instances` | instance |

Recall and answer quality are computed independently: a route that found every
candidate but answered wrongly banks no credit from its recall, and vice versa.
That separation is the point — per-operator scores miss end-to-end failure.

Exactness is all-or-nothing. A superset of the gold answers fails, because a
reader downstream cannot tell a padded answer from a wrong one. An instance whose
held-out expectation is `insufficient_evidence` or `contradictory` is answered
correctly by producing no answer; producing one is an over-claim, reported as
`over_claim` with the invented ids and never as credit.

### Unresolved outcomes

Each instance reports `observed`, `failed` or `unavailable`, with a reason for the
latter two. Both stay inside the declared denominator and earn no quality credit,
so skipping hard instances cannot raise a rate. `unavailable` is a decline before
expenditure (the typed pre-dispatch rejection the runtime already produces);
`failed` is work that happened and did not complete, including a worker outage
after a paid call. A row reporting an unresolved outcome cannot also carry
candidates or answers (`shape`), and it claims no composition loss: with nothing
produced, there is nothing to attribute to its composition. Each is listed per
instance in `unresolved`.

### Per-instance composition gaps

Every instance lists what it lost or invented: `candidate_missed`,
`unsupported_candidate`, `answer_missed`, `answer_unsupported`,
`citation_missed`, `citation_unsupported`, `over_claim`, `unresolved_failed`,
`unresolved_unavailable`, with the offending ids alongside in the `candidate` and
`answer` blocks. `citation_unsupported` covers a citation outside the gold
citation set, including a source the corpus does not list at all. This is the
surface a single aggregate hides: two routes with the same answer rate can differ
entirely in whether they lose evidence or invent it.

## Gates

Gates live in the profile, declared before any observation is scored. Each names
a metric, an operator, a threshold and the denominator that metric is defined
over. A gate that disagrees about direction or denominator is refused (`gates`)
rather than reinterpreted, because that is a disagreement about what was measured.
A profile must predeclare at least one candidate-family and one answer-family
gate: CO-VAL-03 requires both sides visible, and a profile gating only recall has
not predeclared what T17 compares.

Observed values are the published rates, so a gate resolves from the artifact
alone. A metric with no applicable value leaves its gate `indeterminate`, never a
pass — a vacuous denominator is not evidence a threshold was met. Per route,
qualification is `fail` if any gate failed, else `indeterminate`, else `pass`;
the overall status is the worst across routes.

## Descriptive counts versus uncertainty evidence

A profile may predeclare `"confidence": 0.95`. Then each **instance-level** rate
gets a Wilson score interval — stable at `0/6` and `6/6`, where a normal
approximation collapses. Intervals are descriptive evidence about the scored
sample, not a claim about any wider population.

`candidate_micro_recall` never gets one: candidates cluster inside instances, so
8 candidates from 6 instances are not 8 independent draws, and a binomial interval
over them would understate uncertainty. The report publishes the count with an
explicit clustering note instead, whatever else is predeclared.

Small denominators make this concrete. In the shipped fixture report,
`exact_supported_rate` is `0.833333` for `direct` with a 95% interval of
`0.436497..0.969947`, and `0.5` for `retrieval` with `0.187616..0.812384`. The
intervals overlap almost entirely, so **these two routes are not distinguished by
this split** even though one passes every gate and the other fails four. A delta
without an interval is not evidence of a difference, and a gate outcome on a
synthetic split is not evidence about a model.

**Route comparison is deliberately not part of this scorer.** A paired test on a
handful of instances invites reading a p-value as a finding when the denominator
cannot support it; an honest comparison needs a split sized and designed for it,
declared before the routes run. When such a split exists, the comparison belongs
beside this scorer with its own predeclared design, not bolted onto a fixture
report.

## Controlled fixtures versus held-out evidence

`evidence_class` says what the inputs are, and the report records it in `evidence`
with `note`, `live_evaluation: false`, `acceptance_credit: false` and a `signoff`
line stating that no signoff is issued here.

- `fixture` — the synthetic files in `fixtures/`. Evidence about this scorer's
  arithmetic, refusals and provenance recording only. It claims no quality of any
  model, route, engine or corpus, and no held-out acceptance.
- `held_out` — a real sealed split, declared as such by the workload owner. The
  scorer verifies what it can: labels are pinned by digest, no gold material may
  reach route output, coverage must be exact, and identities must match the
  pinned ones. It cannot verify that a claimed held-out split was genuinely
  independent of the routes, so the class is a declaration the report carries,
  not a guarantee it manufactures.

**The scorer issues no acceptance credit and no signoff.** Both are absent by
construction: `acceptance_credit` is constant `false`, and a held-out report is
input to a separate human signoff record, never that record. Nothing a route
owner controls can flip either flag.

## Provenance the report always carries

`profile.digest` pins the exact gate set and denominator that existed before the
routes ran; `binding` records the label digest, declared label instance count and
pinned model/corpus ids; `inputs` lists the canonical digest of the profile, the
label set and every observation; and each scored route carries its own
observation digest, so a later reader can tell precisely which bytes were scored.
Reported model/corpus ids and per-route notes travel through as recorded, with no
aggregation: the scorer sums nothing it did not score, and no cost or latency
figure appears anywhere in the report.

## Refusals

Scoring exits `2`, prints `refused (<category>): <detail>` and writes nothing.
There are eight categories, each naming a kind of problem rather than a site:

| Category | Covers |
| --- | --- |
| `input` | unreadable, non-UTF-8, unparsable, non-finite numbers, missing CLI arguments, bad `--stamp` |
| `shape` | a value where a document belongs, an unknown status or expected outcome, a failure row carrying candidates, a non-numeric threshold |
| `fields` | an undeclared field, or a required one missing |
| `provenance` | label digest mismatch, wrong split, label/internal contradiction, unpinned profile id, changed model or corpus ids, a malformed digest |
| `coverage` | instances or routes missing, extra or duplicated; a declared route with no observation; the same observation twice |
| `gates` | unknown metric, disagreed direction or denominator, duplicated gate id, a family left ungated |
| `leakage` | gold material present in route output |
| `output` | the report could not be written (raised by the CLI's write step, not by validation) |

## Boundaries of this slice

Not built here, and deliberately not faked: a route runner, provider contact,
worker-protocol changes, cost or latency aggregation, route comparison,
acceptance credit, signoff, and any edit to `docs/requirements.json` or the
Rust/benchmark main. Because this report carries no cost or latency figure, T17's
"full cost and latency" evidence stays in the run's own artifact and is read
alongside this one, matched by the observation digests this report records.
Wiring a real T17 run to this scorer means producing the three documents from an
actual execution, sealing labels before the routes see them, and recording the
report as held-out evidence — a new profile plus real files, not a code change.
