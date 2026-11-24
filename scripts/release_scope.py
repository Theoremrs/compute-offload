"""CO-VAL-05 release-scope report, derived from the requirements ledger.

    python3 scripts/release_scope.py                                   # current ledger
    python3 scripts/release_scope.py --baseline PRIOR.json             # classify changes
    python3 scripts/release_scope.py --baseline PRIOR.json --changes CHANGES.json
    python3 scripts/release_scope.py --output scope.txt                # write to a file

The report lists fulfilled requirements, open requirements with their retained
dependencies, rationale, owner and next decision gate, capability dispositions and
retained extensions with owner, gate and recorded evidence, plus a count of the
evidence classes the ledger names. Given a prior ledger it also classifies
requirement changes: identifiers added, identifiers that left the ledger,
requirement text rewritten, and delivery disposition moves. An identifier that
leaves, or whose text is rewritten, owes a reason - in the ledger's own `revision`
block or in a `--changes` record - so scope cannot be lost silently (CO-VAL-01,
CO-VAL-05). Without a baseline the report says changes were not compared, rather
than reporting nothing changed.

Evidence classes are inventory: a class name records only where the ledger points.
This script copies ledger statuses and evidence links, never upgrades one, and
satisfies no acceptance gate.

This is a report, not a ledger validator: architecture-to-ledger parity and
field-level ledger checks belong to tests/planner_contracts.rs.

Exit codes: 0 no blocking finding, 1 blocking findings a release owner must
resolve, 2 an input is not a readable ledger.

Standard library only. Tests: python3 -B -m unittest discover -s scripts -p 'test_*.py'
"""

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_LEDGER = REPOSITORY_ROOT / "docs" / "requirements.json"

# One entry per ledger collection the report reads. `scope` fields restate the
# obligation, so changing one is an intentional requirement change that owes a
# recorded reason; every other field describes delivery and moves as work lands.
COLLECTIONS = (
    ("requirements", "requirement", ("requirement_version", "title", "text")),
    ("acceptance_cases", "acceptance case", ("title", "required_evidence")),
    ("work_packages", "work package", ("title", "exit_gate")),
    ("capability_catalog", "capability profile", ("title", "implementation_options", "boundary")),
    ("retained_extensions", "retained extension", ("boundary",)),
)
LABELS = {name: label for name, label, _scope in COLLECTIONS}
TEXT_FIELDS = (
    "title",
    "requirement_version",
    "text",
    "status",
    "disposition",
    "owner",
    "work_package",
    "remaining",
    "next_gate",
    "boundary",
    "implementation_options",
    "required_evidence",
    "exit_gate",
)
LIST_FIELDS = (
    "dependencies",
    "acceptance_cases",
    "implementation",
    "acceptance_tests",
    "owners",
    "work_packages",
)
IMPLEMENTED = "implemented"
# Catalog dispositions that describe capability a release intends to ship, so an
# empty evidence inventory is worth a review note. Alternatives and specialist
# profiles carry only a retained-scope obligation and are not charged for it.
SHIPPING_DISPOSITIONS = ("committed", "selected")
CANONICAL = re.compile(r"(?:CO-[A-Z]+-[0-9]+|T[0-9]+|W[0-9]+|EXT-[0-9]+)\Z")
NOT_COMPARED = (
    "No prior ledger was supplied, so requirement changes are not compared. This report "
    "does not assert that scope held: additions, rewrites and departures stay unclassified "
    "until a baseline is supplied."
)


class LedgerError(Exception):
    """An input cannot be read as a scope ledger, so no report can be built."""


def sort_key(identifier):
    """Order identifiers by family then number, so W2 precedes W10."""
    match = re.match(r"(.*?)([0-9]+)\Z", identifier)
    if not match:
        return (identifier, 0, identifier)
    return (match.group(1), int(match.group(2)), identifier)


def load_ledger(path):
    """Read one scope ledger, rejecting only inputs the report cannot enumerate."""
    document = _load_object(path)
    version = document.get("architecture_version")
    if not isinstance(version, str) or not version.strip():
        raise LedgerError(f"{path} has no architecture_version")
    entries = {}
    for name, _label, _scope in COLLECTIONS:
        items = document.get(name)
        if not isinstance(items, dict):
            raise LedgerError(f"{path} has no {name} object")
        for identifier, entry in items.items():
            if not isinstance(entry, dict):
                raise LedgerError(f"{path} entry {identifier} is not an object")
        entries[name] = _views(items)
    return {"path": _display(path), "architecture_version": version, "entries": entries}


def load_changes(path):
    """Read reasons for changes the ledger itself does not record.

    Every entry needs a `reason`; `replacement` and `recorded_in` are optional.
    """
    items = _load_object(path).get("changes")
    if not isinstance(items, dict):
        raise LedgerError(f"{path} has no changes object")
    changes = {}
    for identifier in sorted(items, key=sort_key):
        entry = items[identifier]
        if not isinstance(entry, dict):
            raise LedgerError(f"{path} entry {identifier} is not an object")
        record = {"reason": "", "replacement": "", "recorded_in": "", "used": False}
        for field in ("reason", "replacement", "recorded_in"):
            value = entry.get(field, "")
            if not isinstance(value, str):
                raise LedgerError(f"{path} entry {identifier} {field} is not a string")
            record[field] = value
        if not record["reason"].strip():
            raise LedgerError(f"{path} entry {identifier} has no reason")
        changes[identifier] = record
    return {"path": _display(path), "changes": changes}


def _load_object(path):
    try:
        text = Path(path).read_text(encoding="utf-8")
    except OSError as error:
        raise LedgerError(f"{path} is unreadable: {error}") from error

    def unique(pairs):
        seen = {}
        for key, value in pairs:
            if key in seen:
                # A repeated key silently replaces scope with the last value.
                raise LedgerError(f"{path} repeats the key {key!r}")
            seen[key] = value
        return seen

    try:
        document = json.loads(text, object_pairs_hook=unique)
    except json.JSONDecodeError as error:
        raise LedgerError(f"{path} is not valid JSON: {error}") from error
    if not isinstance(document, dict):
        raise LedgerError(f"{path} must hold a JSON object")
    return document


def _display(path):
    """Prefer a repository-root-relative path, so a report compares between machines
    instead of carrying one checkout's absolute location."""
    resolved = Path(path).resolve()
    try:
        return str(resolved.relative_to(REPOSITORY_ROOT))
    except ValueError:
        return str(resolved)


def _views(entries):
    """Normalize one collection into ordered entries holding only reported fields."""
    views = {}
    for identifier in sorted(entries, key=sort_key):
        entry = entries[identifier]
        view = {"id": identifier}
        for field in TEXT_FIELDS:
            value = entry.get(field, "")
            view[field] = value if isinstance(value, str) else ""
        for field in LIST_FIELDS:
            listed = entry.get(field, [])
            strings = listed if isinstance(listed, list) else []
            view[field] = [item for item in strings if _named(item)]
        view["evidence"] = _evidence(entry.get("evidence", []))
        view["revision"] = _revision(entry.get("revision"))
        views[identifier] = view
    return views


def _revision(value):
    """Read the ledger's own record of an intentional change, if it carries one."""
    fields = {}
    if isinstance(value, dict):
        for field in ("previous_version", "previous_text", "reason", "replacement"):
            item = value.get(field, "")
            fields[field] = item if isinstance(item, str) else ""
    return fields


def _evidence(value):
    """Keep only evidence records that name both a class and a place to look."""
    records = []
    for item in value if isinstance(value, list) else []:
        if not isinstance(item, dict):
            continue
        klass, location = item.get("class"), item.get("path")
        if _named(klass) and _named(location):
            records.append({"class": klass, "path": location})
    return records


def _named(value):
    return isinstance(value, str) and bool(value.strip())


def _finding(findings, kind, rule, where, detail):
    """Record one finding. `blockers` change the exit code, `notes` do not."""
    findings[kind].append({"rule": rule, "where": where, "detail": detail})


def build_report(ledger, baseline=None, changes=None):
    """Assemble the report as plain data; rendering is a separate projection.

    The only blocking findings are the CO-VAL-05 rule this report exists to
    enforce: scope that left or was rewritten without a recorded reason.
    """
    if changes is not None and baseline is None:
        raise LedgerError("a change record explains a difference; supply --baseline too")
    findings = {"blockers": [], "notes": []}
    requirements = ledger["entries"]["requirements"]
    report = {
        "ledger": {"path": ledger["path"], "architecture_version": ledger["architecture_version"]},
        "counts": {name: len(entries) for name, entries in ledger["entries"].items()},
        "fulfilled": [view for view in requirements.values() if view["status"] == IMPLEMENTED],
        "packages": _open_groups(ledger),
        "catalog": _catalog(ledger, findings),
        "extensions": list(ledger["entries"]["retained_extensions"].values()),
        "evidence": _inventory(ledger),
        "changes": _compare(ledger, baseline, changes, findings) if baseline else _uncompared(),
        "findings": findings,
    }
    report["exit_code"] = 1 if findings["blockers"] else 0
    return report


def _open_groups(ledger):
    """Group open requirements under their declared work package. A requirement
    naming a package the ledger does not declare still gets a group, so the report
    cannot lose scope while reporting on it."""
    packages = ledger["entries"]["work_packages"]
    grouped = {
        name: _group(name, package["title"], package["exit_gate"])
        for name, package in packages.items()
    }
    for view in ledger["entries"]["requirements"].values():
        if view["status"] == IMPLEMENTED:
            continue
        name = view["work_package"]
        if name not in grouped:
            grouped[name] = _group(name, "", "", declared=False)
        grouped[name]["open"].append(view)
    return sorted(grouped.values(), key=lambda item: sort_key(item["id"]))


def _group(identifier, title, exit_gate, declared=True):
    return {
        "id": identifier,
        "title": title,
        "exit_gate": exit_gate,
        "declared": declared,
        "open": [],
    }


def _uncompared():
    """A report without a baseline states that changes were not compared."""
    return {"compared": False, "note": NOT_COMPARED}


def _catalog(ledger, findings):
    groups = {}
    for view in ledger["entries"]["capability_catalog"].values():
        groups.setdefault(view["disposition"], []).append(view)
        if view["disposition"] in SHIPPING_DISPOSITIONS and not view["evidence"]:
            _finding(
                findings,
                "notes",
                "inventory_gap",
                view["id"],
                f"disposition {view['disposition']} with no recorded evidence",
            )
    return [{"disposition": name, "entries": groups[name]} for name in sorted(groups)]


def _inventory(ledger):
    counts = Counter(
        record["class"]
        for entries in ledger["entries"].values()
        for view in entries.values()
        for record in view["evidence"]
    )
    return [{"class": klass, "count": counts[klass]} for klass in sorted(counts)]


def _compare(ledger, baseline, changes, findings):
    """Classify every identifier difference between two ledgers."""
    report = {
        "compared": True,
        "baseline": {"path": baseline["path"], "architecture_version": baseline["architecture_version"]},
        "change_record": changes["path"] if changes else "",
        "additions": [],
        "rewrites": [],
        "departures": [],
        "dispositions": [],
    }
    for name, _label, scope in COLLECTIONS:
        current, prior = ledger["entries"][name], baseline["entries"][name]
        for identifier in sorted(set(current) | set(prior), key=sort_key):
            if identifier not in prior:
                report["additions"].append({"label": LABELS[name], "view": current[identifier]})
            elif identifier not in current:
                report["departures"].append(_departure(findings, name, prior[identifier], changes))
            else:
                _classify(findings, report, name, scope, current[identifier], prior[identifier], changes)
    report["newly_fulfilled"] = _moves(report, "to")
    report["no_longer_fulfilled"] = _moves(report, "from")
    _settle(findings, report, changes, ledger)
    return report


def _classify(findings, report, name, scope, current, prior, changes):
    changed = [field for field in scope if current[field] != prior[field]]
    if changed:
        explanation = _from_ledger(current) or _from_record(changes, current["id"])
        if explanation is None:
            _finding(
                findings,
                "blockers",
                "unexplained_rewrite",
                current["id"],
                f"scope field(s) {', '.join(changed)} changed with no recorded reason (CO-VAL-01)",
            )
            explanation = _explanation(None)
        report["rewrites"].append(
            {
                "label": LABELS[name],
                "view": current,
                "changed": changed,
                "prior": {field: prior[field] for field in changed},
                "explanation": explanation,
            }
        )
    moved = [
        field
        for field in (*TEXT_FIELDS, *LIST_FIELDS)
        if field not in scope and current[field] != prior[field]
    ]
    if current["evidence"] != prior["evidence"]:
        moved.append("evidence")
    if moved:
        report["dispositions"].append(
            {
                "label": LABELS[name],
                "id": current["id"],
                "fields": moved,
                "from": prior["status"],
                "to": current["status"],
            }
        )


def _departure(findings, name, prior, changes):
    explanation = _from_record(changes, prior["id"])
    if explanation is None:
        _finding(
            findings,
            "blockers",
            "unexplained_departure",
            prior["id"],
            f"{LABELS[name]} left the ledger with no recorded reason or replacement; "
            "CO-VAL-05 forbids silent scope loss",
        )
        explanation = _explanation(None)
    return {"label": LABELS[name], "view": prior, "explanation": explanation}


def _from_ledger(view):
    """Read a reason the ledger records itself, in its own `revision` block."""
    reason = view["revision"].get("reason", "")
    if not reason:
        return None
    return {
        "reason": reason,
        "replacement": view["revision"].get("replacement", ""),
        "recorded_in": "",
        "source": "ledger revision",
    }


def _from_record(changes, identifier):
    record = _consume(changes, identifier)
    return None if record is None else _explanation(record)


def _explanation(record):
    """Shape one change explanation, naming where the reason was recorded."""
    if record is None:
        return {"reason": "", "replacement": "", "recorded_in": "", "source": "none"}
    return {
        "reason": record["reason"],
        "replacement": record["replacement"],
        "recorded_in": record["recorded_in"],
        "source": "change record",
    }


def _consume(changes, identifier):
    """Take a change-record entry once, so an unused entry stays detectable."""
    record = changes["changes"].get(identifier) if changes else None
    if record is None or record["used"]:
        return None
    record["used"] = True
    return record


def _moves(report, side):
    """Identifiers that reached, or left, implemented status between the ledgers."""
    other = "from" if side == "to" else "to"
    return sorted(
        (
            item["id"]
            for item in report["dispositions"]
            if item[side] == IMPLEMENTED and item[other] != IMPLEMENTED
        ),
        key=sort_key,
    )


def _settle(findings, report, changes, ledger):
    """Check the explanations themselves: a replacement that resolves nowhere
    retains no scope, and an unused entry means the record and the ledgers drifted.
    """
    lost = {item["view"]["id"] for item in report["departures"]}
    for item in report["departures"] + report["rewrites"]:
        replacement = item["explanation"]["replacement"]
        if not replacement or not CANONICAL.match(replacement):
            continue
        where = item["view"]["id"]
        if replacement in lost:
            detail = f"replacement {replacement} also left the ledger"
        elif any(replacement in entries for entries in ledger["entries"].values()):
            continue
        else:
            detail = f"replacement {replacement} is absent from the current ledger"
        _finding(findings, "blockers", "dangling_replacement", where, detail)
    for identifier, record in changes["changes"].items() if changes else ():
        if not record["used"]:
            _finding(
                findings,
                "blockers",
                "unused_change_record",
                identifier,
                "the record explains nothing observable; drop the entry or fix the identifier",
            )


def render_text(report):
    """Project the report data into one deterministic, timestamp-free document."""
    changes = report["changes"]
    baseline = changes.get("baseline", {})
    header = [
        "COMPUTE OFFLOAD RELEASE SCOPE REPORT",
        "",
        f"ledger        {report['ledger']['path']}",
        f"architecture  {report['ledger']['architecture_version']}",
        f"baseline      {baseline.get('path', 'not supplied')}",
        f"change record {changes.get('change_record') or 'not supplied'}",
        f"scope         {_scope(report['counts'])}",
        "",
        "Evidence classes are inventory: a class name records only where the ledger points, satisfies no",
        "acceptance gate, and this report declares nothing delivered.",
        "",
    ]
    total = _count(report["counts"]["requirements"], "requirement")
    lines = header
    _section(lines, f"FULFILLED ({len(report['fulfilled'])} of {total})")
    for view in report["fulfilled"]:
        _entry(
            lines,
            "  ",
            f"{view['id']} {view['title']} [{view['work_package']}, owner {view['owner']}, v{view['requirement_version']}]",
            [
                view["text"],
                f"gate: {view['next_gate']}",
                f"cases: {_values(view['acceptance_cases'])}    tests: {_values(view['acceptance_tests'])}",
                f"implementation: {_values(view['implementation'])}",
            ],
            view,
        )
        lines.append("")
    if not report["fulfilled"]:
        lines += ["  none", ""]

    open_total = sum(len(package["open"]) for package in report["packages"])
    _section(lines, f"OPEN REQUIREMENTS ({open_total} of {total})")
    for package in report["packages"]:
        title = f" {package['title']}" if package["title"] else ""
        note = "" if package["declared"] else " (package not declared in the ledger)"
        lines.append(f"  {package['id']}{title} - {len(package['open'])} open{note}")
        if package["exit_gate"]:
            lines.append(f"    exit gate: {package['exit_gate']}")
        for view in package["open"]:
            _entry(
                lines,
                "    ",
                f"{view['id']} {view['title']} [{view['status']}, owner {view['owner']}]",
                [
                    f"dependencies: {_values(view['dependencies'])}    cases: {_values(view['acceptance_cases'])}",
                    f"open because: {view['remaining'] or 'not recorded'}",
                    f"next gate: {view['next_gate'] or 'not recorded'}",
                ],
                view,
            )
        lines.append("")

    _section(lines, "CAPABILITY CATALOG BY DISPOSITION")
    for group in report["catalog"]:
        intent = "ships capability" if group["disposition"] in SHIPPING_DISPOSITIONS else "retained scope"
        lines.append(f"  {group['disposition']} ({_count(len(group['entries']), 'profile')}, {intent})")
        for view in group["entries"]:
            _entry(
                lines,
                "    ",
                f"{view['id']} {view['title']} [owner {view['owner']}, package {view['work_package']}]",
                [
                    f"boundary: {view['boundary']}",
                    f"options: {view['implementation_options']}",
                    f"next gate: {view['next_gate']}",
                    f"cases: {_values(view['acceptance_cases'])}",
                ],
                view,
            )
        lines.append("")

    _section(lines, f"RETAINED EXTENSIONS ({_count(len(report['extensions']), 'extension')})")
    for view in report["extensions"]:
        _entry(
            lines,
            "  ",
            f"{view['id']} {view['disposition']}",
            [
                f"boundary: {view['boundary']}",
                f"owners: {_values(view['owners'])}    packages: {_values(view['work_packages'])}",
                f"next gate: {view['next_gate']}",
                f"cases: {_values(view['acceptance_cases'])}",
            ],
            view,
        )
        lines.append("")

    _changes(lines, changes)

    _section(lines, "EVIDENCE INVENTORY")
    lines += [
        "  Copied from the ledger. Each pointer still needs the T20 scope and release audit before it",
        "  can support a release claim, and no class substitutes for a real-backend gate (CO-VAL-02).",
    ]
    lines += [f"  {entry['class']} {entry['count']}" for entry in report["evidence"]] or ["  none recorded"]
    lines.append("")

    blockers, notes = report["findings"]["blockers"], report["findings"]["notes"]
    _section(lines, "FINDINGS")
    lines.append(f"  blocking ({len(blockers)})")
    lines += [f"    {item['rule']} {item['where']}: {item['detail']}" for item in blockers]
    lines.append(f"  review notes ({len(notes)})")
    lines += [f"    {item['rule']} {item['where']}: {item['detail']}" for item in notes]
    lines.append("")
    verdict = (
        "exit 1, resolve the blocking findings before reporting this scope."
        if blockers
        else "exit 0, no blocking finding."
    )
    lines += [
        "RESULT: " + verdict,
        "This report is scope inventory. It qualifies no release and cannot widen the capability a test",
        "suite or document may claim (CO-VAL-05).",
    ]
    return "\n".join(lines) + "\n"


def _changes(lines, changes):
    _section(lines, "REQUIREMENT CHANGES")
    if not changes["compared"]:
        lines += [f"  {changes['note']}", ""]
        return
    lines += [
        f"  baseline {changes['baseline']['path']} (architecture {changes['baseline']['architecture_version']})",
        f"  change record {changes['change_record'] or 'not supplied'}",
        "",
        f"  additions ({len(changes['additions'])}) - identifiers the baseline did not hold",
    ]
    for item in changes["additions"]:
        lines.append(f"    {item['view']['id']} {_headline(item['view'])} [{item['label']}]")
    lines.append("")
    lines.append(f"  rewrites ({len(changes['rewrites'])}) - identifier kept, obligation restated")
    for item in changes["rewrites"]:
        lines.append(f"    {item['view']['id']} {', '.join(item['changed'])} changed ({item['explanation']['source']})")
        lines += _reason(item["explanation"])
        for field in item["changed"]:
            lines.append(f"      {field}: {item['prior'][field]} -> {item['view'][field]}")
    lines.append("")
    lines.append(f"  departures ({len(changes['departures'])}) - identifiers no longer in the ledger")
    for item in changes["departures"]:
        lines.append(f"    {item['view']['id']} {_headline(item['view'])} [{item['label']}] ({item['explanation']['source']})")
        lines += _reason(item["explanation"])
    lines.append("")
    lines.append(f"  disposition moves ({len(changes['dispositions'])}) - delivery, not scope")
    for item in changes["dispositions"]:
        move = f" {item['from']} -> {item['to']}" if item["to"] else ""
        lines.append(f"    {item['id']} [{item['label']}]{move}: {', '.join(item['fields'])}")
    lines.append("")
    lines.append(f"  newly fulfilled ({len(changes['newly_fulfilled'])}): {_values(changes['newly_fulfilled'])}")
    lines.append(f"  no longer fulfilled ({len(changes['no_longer_fulfilled'])}): {_values(changes['no_longer_fulfilled'])}")
    lines.append("")


def _reason(explanation):
    lines = [
        f"      reason: {explanation['reason'] or 'NONE RECORDED'}",
        f"      replacement: {explanation['replacement'] or 'none recorded'}",
    ]
    if explanation["recorded_in"]:
        lines.append(f"      recorded in: {explanation['recorded_in']}")
    return lines


def _headline(view):
    return view["title"] or (view["boundary"][:57] + "...")


def _count(total, noun):
    return f"{total} {noun if total == 1 or noun.endswith('s') else noun + 's'}"


def _scope(counts):
    return ", ".join(_count(counts[name], label) for name, label, _scope_fields in COLLECTIONS)


def _values(values):
    return "; ".join(values) if values else "none"


def _entry(lines, pad, heading, fields, view):
    """Print one ledger entry: a heading, its labelled fields, then its evidence links.

    Callers supply the field labels and choose where groups are separated, because
    obligations under a work package read as one block rather than a list of
    cards. A field the ledger leaves blank prints as `not recorded`, never omitted.
    """
    lines.append(f"{pad}{heading}")
    lines += [f"{pad}  {field}" for field in fields]
    lines += _evidence_lines(view, pad + "  ")


def _evidence_lines(view, pad):
    if not view["evidence"]:
        return [f"{pad}evidence inventory: none recorded"]
    return [f"{pad}{record['class']}: {record['path']}" for record in view["evidence"]]


def _section(lines, title):
    lines += [title, "=" * len(title), ""]


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="release_scope.py",
        description=(
            "Report CO-VAL-05 release scope from the requirements ledger. "
            "Evidence classes are inventory and satisfy no gate."
        ),
    )
    parser.add_argument("--ledger", type=Path, default=DEFAULT_LEDGER, help="requirements ledger to report")
    parser.add_argument("--baseline", type=Path, help="prior ledger to classify requirement changes against")
    parser.add_argument("--changes", type=Path, help="recorded reasons for changes; requires --baseline")
    parser.add_argument("--output", type=Path, help="write the report here instead of stdout")
    args = parser.parse_args(argv)
    if args.changes and not args.baseline:
        parser.error("--changes explains differences against a prior ledger; supply --baseline too")
    try:
        report = build_report(
            load_ledger(args.ledger),
            load_ledger(args.baseline) if args.baseline else None,
            load_changes(args.changes) if args.changes else None,
        )
    except LedgerError as error:
        print(f"release scope: {error}", file=sys.stderr)
        return 2
    text = render_text(report)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(text, encoding="utf-8")
        print(f"wrote {args.output}", file=sys.stderr)
    else:
        sys.stdout.write(text)
    return report["exit_code"]


if __name__ == "__main__":
    sys.exit(main())