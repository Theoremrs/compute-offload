# W6: Release-scope report slice (CO-VAL-05)

[Architecture §19](../../architecture.md#19-delivery-ledger-and-release-gates)
requires each release to report fulfilled, remaining and intentionally changed
requirements while deferred scope stays in the ledger with its dependencies,
rationale, next decision gate and owner. This slice delivers that report: one
standard-library script that derives a deterministic release-scope report
directly from [the requirements ledger](../../requirements.json), plus focused
tests and small fixtures.

Delivered:

- [`scripts/release_scope.py`](../../../scripts/release_scope.py) - 716 lines:
  report build, baseline comparison and text rendering.
- [`scripts/test_release_scope.py`](../../../scripts/test_release_scope.py) - 35
  stdlib `unittest` cases.
- [`scripts/fixtures/release_scope/`](../../../scripts/fixtures/release_scope/)
  - `baseline.json` and `current.json`, two short ledgers that differ in exactly
  the six ways a release has to report, and `changes.json`, the change record that
  explains one of them.
- This record.

Out of scope, deliberately: no ledger or architecture edit (the status wiring for
`CO-VAL-05` stays with the owner after review), no GitHub release or publication
automation, no dependency or lockfile change, no Rust build or test touched.
Architecture-to-ledger parity remains the job of the existing
[`planner_contracts` test](../../../tests/planner_contracts.rs); this slice reads
the ledger as committed and never writes it.

## Exact usage

All commands run from the repository root. Nothing is installed; `python3` only.
`-B` keeps `__pycache__` out of the working tree.

Report the current ledger with no baseline:

```sh
python3 -B scripts/release_scope.py
```

Write the report to a file instead of stdout:

```sh
python3 -B scripts/release_scope.py --output /tmp/release-scope.txt
```

Classify requirement changes against a prior ledger. Any revision that still
exists in Git can supply the baseline; the release owner picks the revision the
release is being compared with:

```sh
git show <revision>:docs/requirements.json > /tmp/prior-requirements.json
python3 -B scripts/release_scope.py --baseline /tmp/prior-requirements.json
```

Explain a change that the ledger itself does not carry a reason for, using a
change record:

```sh
python3 -B scripts/release_scope.py \
  --baseline /tmp/prior-requirements.json \
  --changes /tmp/scope-changes.json
```

Report a ledger from another tree or worktree:

```sh
python3 -B scripts/release_scope.py --ledger path/to/requirements.json
```

Run the tests:

```sh
python3 -B -m unittest discover -s scripts -p 'test_*.py' -v
```

Exit codes separate a report from a verdict: `0` built with no blocking finding,
`1` built but carrying blocking findings a release owner has to resolve, `2` an
input could not be read as a ledger (unreadable, invalid JSON, a repeated key, a
missing collection, an entry that is not an object, no `architecture_version`) or
a flag combination that has nothing to compare. A `--changes` record without
`--baseline` is the latter: without a second ledger there is no difference for its
entries to explain.

## What the report states

The five ledger collections are read as committed: `requirements`,
`acceptance_cases`, `work_packages`, `capability_catalog` and
`retained_extensions`. One text document follows a fixed order: a header naming
the ledger, architecture version, baseline and change record; `FULFILLED` with
each requirement's owner, package, version, text, gate, implementation, tests,
cases and evidence; `OPEN REQUIREMENTS` grouped by work package, each obligation
showing retained dependencies, cases, why it is still open and its next gate;
`CAPABILITY CATALOG BY DISPOSITION` with owner, package, boundary, options, gate,
cases and evidence; `RETAINED EXTENSIONS` with owners, packages, boundary, gate,
cases and evidence; `REQUIREMENT CHANGES`; `EVIDENCE INVENTORY`; `FINDINGS`; and
a closing `RESULT` line. Output carries no timestamp and sorts identifiers by
family then number, so two runs over the same ledgers compare byte-identical and
reports diff across releases.

No identifier is dropped on the floor. Every key in every collection appears in
the rendered report (a test asserts it), a requirement naming a work package the
ledger does not declare is still grouped under that package name, flagged `(not
declared in the ledger)`, and fields outside the reported set are simply not read.
Field-level ledger checking - requirement text parity against the architecture,
owner and gate presence, reference resolution - stays with the existing Rust
parity test rather than being rebuilt here; this script refuses only input it
cannot enumerate at all (invalid JSON, a repeated key, a missing collection, a
non-object entry, no `architecture_version`), which exits as code 2 rather than
producing a partial report.

The report is scope inventory. Its header and closing lines say so, statuses and
evidence links are copied rather than assessed, and an absent list prints as
`none recorded` instead of being omitted. It does not qualify a release and
cannot widen the capability a test suite or document may claim.

## Scope change versus delivery progress

The comparison treats only the fields that restate the obligation as a scope
change, so normal progress never needs an explanation and never hides a rewrite:

| Collection | Scope fields |
| --- | --- |
| `requirements` | `requirement_version`, `title`, `text` |
| `acceptance_cases` | `title`, `required_evidence` |
| `work_packages` | `title`, `exit_gate` |
| `capability_catalog` | `title`, `implementation_options`, `boundary` |
| `retained_extensions` | `boundary` |

Everything else - `status`, `owner`, `work_package`, `dependencies`,
`implementation`, `acceptance_tests`, `acceptance_cases`, `remaining`,
`next_gate`, `disposition`, `evidence` - is delivery disposition and is reported
as a field list with the status transition. The section also names
`newly fulfilled` and `no longer fulfilled` identifiers, so a regraded
requirement is visible in both directions. Comparison is symmetric: reversing
baseline and current turns additions into departures, so new scope cannot mask
lost scope.

An identifier that leaves the ledger, or whose scope fields change, owes a
reason. Two places can carry it, and the report names which one it used:

1. The ledger's own `revision` block (`previous_version`, `previous_text`,
   `reason`, optional `replacement`), the shape `CO-OWN-03` and `CO-SEM-03`
   already use. Such a block describes a change relative to the release before it,
   so comparing against any later baseline can legitimately show no scope
   difference for an entry that still carries one; the report never infers a
   mismatch from a retained block alone.
2. A change record supplied with `--changes`, for changes the ledger does not
   describe:

```json
{
  "changes": {
    "EXT-02": {
      "reason": "Joint placement folds into the Aries model work.",
      "replacement": "CO-PLAN-01",
      "recorded_in": "docs/plans/w6-release-scope/RECORD.md"
    }
  }
}
```

`reason` is required for every entry. `replacement` and `recorded_in` are
optional; a `replacement` must be a canonical identifier that is present in the
current ledger and did not itself depart, so a chain of renamed-away IDs cannot
pass as an explanation. Only departures and rewrites read the record, so an entry
that explains nothing observable is a blocking finding rather than dead text - it
means the record and the two ledgers have drifted apart. Additions need no
reason to be reported honestly: listing them is the disclosure.

Without a baseline the report says so in the requirement-change section and lists
nothing: it does not assert that scope held. This is why `--baseline` is opt-in
and never defaulted to an empty comparison - a missing baseline has to read as
"not compared", not as "nothing changed".

## Findings

Blocking findings are CO-VAL-05 scope-loss rules, not capability verdicts and not
a schema check. There are four:

| Rule | Meaning |
| --- | --- |
| `unexplained_departure` | An identifier left the ledger with no recorded reason or replacement |
| `unexplained_rewrite` | A scope field changed with no recorded reason (CO-VAL-01) |
| `dangling_replacement` | A recorded replacement identifier is absent from the current ledger, or itself departed |
| `unused_change_record` | A change record entry matches no observable change between the two ledgers |

All four need a second ledger, so a no-baseline report produces none of them and
its blocker list is empty by construction. That is a property of the comparison,
not a statement about scope: which is why the requirement-change section says
changes were not compared instead of leaving the empty list to be read as
"nothing changed".

One review note exists - `inventory_gap`, a `committed` or `selected` capability
profile with no recorded evidence link. Alternatives and specialist profiles
carry only retained scope and are not charged for evidence. Notes never change
the exit code, because thin inventory is a fact to report, not a gate this script
can pass or fail.

## Evidence classes are inventory

The report counts evidence classes across all collections and prints each link
next to the entry that carries it. A class name records only where the ledger
points. It satisfies no acceptance gate: `local_runtime_tests` does not pass
`T05`, `fixture_contract` does not satisfy `CO-SEM-01`, and no class substitutes
for the real-backend and evaluated-workload distinctions `CO-VAL-02` requires.
The checked-in ledger declares those evidence families and their concrete
labels. The Rust ledger audit rejects unknown labels and dangling references;
it does not certify that a linked command ran or that its result met a gate.
`CO-VAL-05`'s second clause - tests and documentation must not imply broader
capability than the evidence supports - is honored by construction: this script
adds no capability claim anywhere, and its closing lines repeat that the report
is inventory pending the `T20` scope and release audit.

## Fixtures and coverage

`current.json` (architecture `2.0`) holds four requirements, three acceptance
cases, two work packages, one capability profile and one retained extension;
`baseline.json` (architecture `1.0`) is the same scope one release earlier -
three requirements, two cases, two packages, one profile, two extensions and the
older obligation text. Together they differ in exactly six ways: one requirement
rewritten with a ledger `revision` reason, one added requirement, one added case,
one departed extension explainable only through a change record, one `partial` to
`implemented` move, and one new evidence link. `changes.json` explains the
departure with a reason, replacement and record path - 253 lines of JSON in
total.

The 35 tests cover, in five groups:

- scope reporting: fulfilled and open entries with owner, package, gate,
dependencies, rationale, cases and evidence links; the undeclared-package group;
retained-extension owner/gate/evidence; catalog grouping by disposition.
- evidence inventory: class counts across collections, the wording that keeps
inventory from reading as proof, the `inventory_gap` note for shipping profiles
without evidence, no note for alternatives, and an unusable evidence record not
reported as a link.
- change classification: additions, rewrites with a ledger reason, rewrites with
no reason (blocking), a change record supplying that reason, departures with and
without a reason, optional replacement, replacement resolution both ways, an
unused record entry, symmetry when baseline and current swap, a delivery move
classified as disposition rather than scope, an evidence-link move, and
self-comparison measuring zero changes.
- surface: byte-identical reruns, no generation time in the text, identifier
ordering, every ledger identifier present in the rendered report, refusal of
unreadable or structurally wrong input including a repeated JSON key, a change
record entry without a reason, the three exit codes, `--output`, and
`--changes` without `--baseline` as a usage error both through `main` and
through `build_report`.
- the shipped ledger: `docs/requirements.json` reports with no blocking finding
and says changes were not compared, and every requirement ID lands exactly once
across fulfilled and open groups with all five collection counts and the
evidence total matching the ledger.

Each negative case asserts a specific rule name and identifier, so a finding
cannot be satisfied by an unrelated rule.

## Validation

Cloud Runner sandbox, Linux, Python 3.11.6, no virtualenv and no installed
packages. Every command below is the one printed in the usage section.

| Check | Result |
| --- | --- |
| `python3 -B -m unittest discover -s scripts -p 'test_*.py'` | 35 passed |
| `python3 -B scripts/release_scope.py` on the shipped ledger | exit 0, 881 lines, 0 blocking findings, 8 review notes |
| same report twice, byte-compared | identical |
| `--output /tmp/release-scope.txt` | exit 0, 881 lines written, nothing on stdout |
| `--baseline` at `ce5f32e` | exit 0, 0 additions, 0 rewrites, 0 departures, 11 disposition moves |
| `--baseline` at `b48f762` (branch root) | exit 1, one `unexplained_rewrite` |
| fixtures `current.json` vs `baseline.json`, with and without `changes.json` | exit 1, then exit 0 once `EXT-02` is explained |
| `python3 -m py_compile` on script and tests | clean |

No Rust command was run, so no build, Clippy or benchmark result is claimed here;
nothing in this slice touches compiled crates, and `.github/workflows/ci.yml` is
unchanged. The shipped ledger holds 111 requirements (5 implemented, 106 open),
35 acceptance cases, 12 work packages, 22 capability profiles and 8 retained
extensions; the eight review notes are `selected` profiles with no recorded
evidence, which is accurate inventory rather than a defect introduced here.

## One real finding, left for the owner

Comparing the current ledger against `b48f762` - the branch root, before any W9
work - reports `unexplained_rewrite equality_rewriting`. The W9 equality
slice (`ce5f32e`) rewrote that capability profile's `boundary` text and left no
recorded reason, which is exactly the CO-VAL-01 obligation this slice surfaces
rather than waives. Nothing here fixes it. Either remedy is an owner decision:
a `revision` block on the catalog entry, which the existing Rust parity test does
not compare (it matches profile titles, disposition, owner, gate and case links,
not boundary text), or a change record naming the reason at release time. This
slice ships the detection and both documented routes without choosing between
them.

The change-record route was run end to end against `b48f762`:

```sh
git show b48f762:docs/requirements.json > /tmp/prior-requirements.json
printf '%s' '{"changes":{"equality_rewriting":{"reason":"W9 qualified a bounded expression profile only; query rewriting stays a separate integration.","recorded_in":"docs/plans/w9-equality/RECORD.md"}}}' > /tmp/scope-changes.json
python3 -B scripts/release_scope.py --baseline /tmp/prior-requirements.json --changes /tmp/scope-changes.json
```

That run exits 0 and reports `equality_rewriting boundary changed (change record)`
with the supplied reason, so the finding is a gap in the record rather than a
gap in the report. Neither scratch file is committed: the ledger entry or the
release-time record is the owner's call.

## Next gate

`CO-VAL-05` remains partial until the release owner wires the status and this
report is actually produced for a release: pick the baseline revision per
release, keep a change record wherever the ledger has no `revision`, and run
`T20` against the report rather than treating it as evidence. Remaining
obligations this slice does not touch: publishing or attaching the report, the
supported-platform and worker-protocol coverage `CO-VAL-04` requires, and
semantic evaluation denominators under `CO-VAL-03`.
