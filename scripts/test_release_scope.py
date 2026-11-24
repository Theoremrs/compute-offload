"""Tests for the CO-VAL-05 release-scope report.

Run from the repository root:

    python3 -B -m unittest discover -s scripts -p 'test_*.py' -v

Standard library only. The fixtures under `fixtures/release_scope/` are two small
ledgers that differ in exactly the ways a release has to report: one rewritten
requirement, one added requirement and case, one departed extension, one status
move and one new evidence link.
"""

import contextlib
import io
import json
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
REPOSITORY = SCRIPTS.parent
sys.path.insert(0, str(SCRIPTS))

import release_scope  # noqa: E402  (the module under test lives beside these tests)

FIXTURES = SCRIPTS / "fixtures" / "release_scope"
CURRENT = FIXTURES / "current.json"
BASELINE = FIXTURES / "baseline.json"
CHANGES = FIXTURES / "changes.json"


class ReportTestCase(unittest.TestCase):
    """Fixture loading plus a scratch directory for mutated ledgers."""

    maxDiff = None

    def setUp(self):
        self.scratch = Path(tempfile.mkdtemp(prefix="release-scope-"))
        self.addCleanup(shutil.rmtree, self.scratch, True)

    def mutate(self, path, name, change):
        """Copy a fixture, apply `change(document)`, and return the new ledger path."""
        document = json.loads(Path(path).read_text(encoding="utf-8"))
        change(document)
        target = self.scratch / name
        target.write_text(json.dumps(document, indent=2), encoding="utf-8")
        return target

    def record(self, *identifiers, replacement="", reason=None, recorded_in=None):
        """Build a change record explaining each named identifier, and return its path."""
        entries = {}
        for identifier in identifiers:
            entry = {"reason": reason or f"the release owner recorded why {identifier} changed"}
            if replacement:
                entry["replacement"] = replacement
            if recorded_in:
                entry["recorded_in"] = recorded_in
            entries[identifier] = entry
        path = self.scratch / ("changes-" + "-".join(sorted(identifiers)) + ".json")
        path.write_text(json.dumps({"changes": entries}, indent=2), encoding="utf-8")
        return path

    def report(self, current=CURRENT, baseline=None, changes=None):
        return release_scope.build_report(
            release_scope.load_ledger(current),
            release_scope.load_ledger(baseline) if baseline else None,
            release_scope.load_changes(changes) if changes else None,
        )

    def rules(self, report, kind="blockers"):
        return sorted((item["rule"], item["where"]) for item in report["findings"][kind])

    def cli(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = release_scope.main(list(argv))
        return code, out.getvalue(), err.getvalue()

    def text(self, report=None):
        return release_scope.render_text(report or self.report())


class ScopeTests(ReportTestCase):
    def test_fulfilled_requirements_carry_owner_gate_and_evidence(self):
        report = self.report()
        self.assertEqual([view["id"] for view in report["fulfilled"]], ["CO-CTX-01", "CO-DATA-01"])
        fulfilled = report["fulfilled"][1]
        self.assertEqual(fulfilled["work_package"], "W2")
        self.assertEqual(fulfilled["owner"], "corpus adapter maintainers")
        self.assertEqual(fulfilled["acceptance_cases"], ["T04"])
        self.assertEqual(
            fulfilled["evidence"],
            [
                {"class": "local_runtime_tests", "path": "docs/plans/w1-execution/RECORD.md"},
                {"class": "filesystem_restart_integration", "path": "docs/plans/offload-v2-runtime/RECORD.md"},
            ],
        )

    def test_open_requirements_retain_dependencies_rationale_owner_and_gate(self):
        report = self.report()
        self.assertEqual(sorted(view["id"] for package in report["packages"] for view in package["open"]), ["CO-PLAN-01", "CO-VAL-04"])
        package = next(item for item in report["packages"] if item["id"] == "W2")
        self.assertEqual(package["exit_gate"], "Prove bounded source access and persistence across restart.")
        obligation = next(view for view in package["open"] if view["id"] == "CO-VAL-04")
        self.assertEqual(obligation["status"], "specified")
        self.assertEqual(obligation["owner"], "core maintainer")
        self.assertEqual(obligation["dependencies"], [])
        self.assertEqual(obligation["remaining"], "No feature-combination matrix or platform list exists yet.")
        self.assertEqual(obligation["next_gate"], "W6 acceptance in docs/architecture.md")
        rendered = self.text(report)
        self.assertIn("      open because: No feature-combination matrix or platform list exists yet.", rendered)
        self.assertIn("      next gate: W6 acceptance in docs/architecture.md", rendered)

    def test_a_requirement_naming_an_undeclared_package_stays_visible(self):
        stray = self.mutate(CURRENT, "stray.json", lambda d: d["requirements"]["CO-VAL-04"].update(work_package="W9"))
        report = self.report(stray)
        group = next(item for item in report["packages"] if item["id"] == "W9")
        self.assertFalse(group["declared"])
        self.assertEqual([view["id"] for view in group["open"]], ["CO-VAL-04"])
        self.assertIn("(package not declared in the ledger)", self.text(report))

    def test_retained_extensions_report_owner_gate_and_evidence(self):
        report = self.report()
        extension = report["extensions"][0]
        self.assertEqual(extension["id"], "EXT-01")
        self.assertEqual(extension["disposition"], "retained")
        self.assertEqual(extension["owners"], ["semantic adapter maintainers"])
        self.assertEqual(extension["work_packages"], ["W2"])
        self.assertEqual(extension["next_gate"], "Compare independent worker routes once both pass their own gates.")
        self.assertEqual(extension["evidence"], [])
        rendered = self.text(report)
        self.assertIn("RETAINED EXTENSIONS (1 extension)", rendered)
        self.assertIn("    owners: semantic adapter maintainers    packages: W2", rendered)
        self.assertIn("    evidence inventory: none recorded", rendered)

    def test_capability_profiles_group_by_disposition_with_owner_and_gate(self):
        report = self.report()
        self.assertEqual([group["disposition"] for group in report["catalog"]], ["selected"])
        profile = report["catalog"][0]["entries"][0]
        self.assertEqual(profile["id"], "relational_queries")
        self.assertEqual(profile["owner"], "adapter maintainer")
        self.assertEqual(profile["boundary"], "Selected for one qualified fragment; no other relational backend is implied.")
        self.assertEqual(profile["next_gate"], "Qualify the fragment against a real corpus before advertising it.")
        self.assertIn("selected (1 profile, ships capability)", self.text(report))


class EvidenceInventoryTests(ReportTestCase):
    def test_evidence_classes_are_counted_across_collections(self):
        self.assertEqual(
            self.report()["evidence"],
            [
                {"class": "filesystem_restart_integration", "count": 2},
                {"class": "fixture_contract", "count": 1},
                {"class": "local_runtime_tests", "count": 1},
            ],
        )

    def test_inventory_is_stated_as_inventory_and_nothing_more(self):
        rendered = self.text()
        self.assertIn("Evidence classes are inventory", rendered)
        self.assertIn("satisfies no", rendered)
        self.assertIn("This report is scope inventory", rendered)
        self.assertIn("needs the T20 scope and release audit", rendered)
        for claim in ("satisfied", "gate passed", "verified", "complete", "approved"):
            self.assertNotIn(claim, rendered.lower())

    def test_a_shipping_profile_without_evidence_is_a_note_never_a_finding(self):
        thin = self.mutate(CURRENT, "thin.json", lambda d: d["capability_catalog"]["relational_queries"].update(evidence=[]))
        report = self.report(thin)
        self.assertEqual(report["findings"]["blockers"], [])
        self.assertEqual(self.rules(report, "notes"), [("inventory_gap", "relational_queries")])
        self.assertEqual(report["exit_code"], 0)

    def test_alternative_and_specialist_dispositions_are_not_charged_for_evidence(self):
        deferred = self.mutate(CURRENT, "deferred.json", lambda d: d["capability_catalog"]["relational_queries"].update(disposition="alternative", evidence=[]))
        self.assertEqual(self.rules(self.report(deferred), "notes"), [])

    def test_an_evidence_record_missing_class_or_path_is_not_reported_as_a_link(self):
        partial = self.mutate(
            CURRENT,
            "partial_evidence.json",
            lambda d: d["requirements"]["CO-DATA-01"]["evidence"].append({"class": "static_inspection"}),
        )
        report = self.report(partial)
        self.assertEqual(len(report["fulfilled"][1]["evidence"]), 2)
        self.assertEqual(report["findings"]["blockers"], [])


class ChangeTests(ReportTestCase):
    def test_without_a_baseline_the_report_declines_to_claim_no_change(self):
        report = self.report()
        self.assertEqual(report["changes"], {"compared": False, "note": release_scope.NOT_COMPARED})
        rendered = self.text(report)
        self.assertIn("baseline      not supplied", rendered)
        self.assertIn("requirement changes are not compared", rendered)
        self.assertIn("does not assert that scope held", rendered)
        for forbidden in ("nothing changed", "no changes", "departures (0)", "additions (0)", "scope held"):
            self.assertNotIn(forbidden, rendered.replace("does not assert that scope held", "").lower())

    def test_a_rewritten_requirement_is_reported_with_its_recorded_reason(self):
        report = self.report(CURRENT, BASELINE, CHANGES)
        self.assertEqual(report["findings"]["blockers"], [])
        rewrite = report["changes"]["rewrites"][0]
        self.assertEqual(rewrite["view"]["id"], "CO-VAL-04")
        self.assertEqual(rewrite["changed"], ["requirement_version", "text"])
        self.assertEqual(rewrite["explanation"]["source"], "ledger revision")
        self.assertTrue(rewrite["explanation"]["reason"].startswith("Name the failure semantics"))
        self.assertEqual(rewrite["prior"]["requirement_version"], "1.0")
        self.assertEqual(rewrite["view"]["requirement_version"], "2.0")
        self.assertIn("CO-VAL-04 requirement_version, text changed (ledger revision)", self.text(report))

    def test_a_rewrite_without_any_recorded_reason_blocks(self):
        unreasoned = self.mutate(CURRENT, "unreasoned.json", lambda d: d["requirements"]["CO-VAL-04"].pop("revision"))
        report = self.report(unreasoned, BASELINE, CHANGES)
        self.assertEqual(self.rules(report), [("unexplained_rewrite", "CO-VAL-04")])
        self.assertEqual(report["exit_code"], 1)
        # The change record can supply the reason the ledger lacks.
        repaired = self.report(unreasoned, BASELINE, self.record("CO-VAL-04", recorded_in="docs/plans/w6-release-scope/RECORD.md"))
        rewrite = next(item for item in repaired["changes"]["rewrites"] if item["view"]["id"] == "CO-VAL-04")
        self.assertEqual(rewrite["explanation"]["source"], "change record")
        self.assertEqual(rewrite["explanation"]["recorded_in"], "docs/plans/w6-release-scope/RECORD.md")
        self.assertEqual(self.rules(repaired), [("unexplained_departure", "EXT-02")])

    def test_a_departure_without_a_reason_blocks_as_silent_scope_loss(self):
        report = self.report(CURRENT, BASELINE)
        self.assertEqual(self.rules(report), [("unexplained_departure", "EXT-02")])
        departure = report["changes"]["departures"][0]
        self.assertEqual(departure["explanation"]["reason"], "")
        self.assertEqual(departure["explanation"]["source"], "none")
        rendered = self.text(report)
        self.assertIn("reason: NONE RECORDED", rendered)
        self.assertIn("CO-VAL-05 forbids silent scope loss", rendered)

    def test_a_recorded_departure_names_an_optional_replacement(self):
        report = self.report(CURRENT, BASELINE, self.record("EXT-02", replacement="CO-PLAN-01"))
        self.assertEqual(report["findings"]["blockers"], [])
        departure = report["changes"]["departures"][0]
        self.assertEqual(departure["explanation"]["source"], "change record")
        self.assertEqual(departure["explanation"]["replacement"], "CO-PLAN-01")
        self.assertIn("      replacement: CO-PLAN-01", self.text(report))
        # Replacement stays optional, and the report says so instead of guessing.
        bare = self.report(CURRENT, BASELINE, self.record("EXT-02"))
        self.assertEqual(bare["findings"]["blockers"], [])
        self.assertIn("      replacement: none recorded", self.text(bare))

    def test_a_replacement_must_resolve_in_the_current_ledger(self):
        for replacement, expectation in (("CO-NOPE-01", "absent from the current ledger"), ("EXT-02", "also left the ledger")):
            with self.subTest(replacement=replacement):
                report = self.report(CURRENT, BASELINE, self.record("EXT-02", replacement=replacement))
                self.assertEqual(self.rules(report), [("dangling_replacement", "EXT-02")])
                self.assertIn(expectation, report["findings"]["blockers"][0]["detail"])

    def test_a_change_record_entry_that_explains_nothing_blocks(self):
        report = self.report(CURRENT, BASELINE, self.record("CO-CTX-01"))
        self.assertEqual(
            self.rules(report),
            [("unexplained_departure", "EXT-02"), ("unused_change_record", "CO-CTX-01")],
        )

    def test_identifiers_unique_to_the_current_ledger_are_additions(self):
        report = self.report(CURRENT, BASELINE, CHANGES)
        self.assertEqual(
            [(item["view"]["id"], item["label"]) for item in report["changes"]["additions"]],
            [("CO-PLAN-01", "requirement"), ("T05", "acceptance case")],
        )

    def test_comparison_is_symmetric_so_additions_cannot_hide_departures(self):
        report = self.report(BASELINE, CURRENT)
        self.assertEqual(sorted(item["view"]["id"] for item in report["changes"]["departures"]), ["CO-PLAN-01", "T05"])
        self.assertEqual([item["view"]["id"] for item in report["changes"]["additions"]], ["EXT-02"])
        self.assertEqual(
            self.rules(report),
            [
                ("unexplained_departure", "CO-PLAN-01"),
                ("unexplained_departure", "T05"),
                ("unexplained_rewrite", "CO-VAL-04"),
            ],
        )
        self.assertEqual(report["changes"]["no_longer_fulfilled"], ["CO-DATA-01"])
        self.assertEqual(report["changes"]["newly_fulfilled"], [])

    def test_a_delivery_move_is_disposition_not_scope(self):
        progressed = self.mutate(BASELINE, "progressed.json", lambda d: d["requirements"]["CO-DATA-01"].update(status="implemented", remaining=""))
        report = self.report(progressed, BASELINE)
        self.assertEqual(report["findings"]["blockers"], [])
        self.assertEqual(report["changes"]["rewrites"], [])
        self.assertEqual(report["changes"]["newly_fulfilled"], ["CO-DATA-01"])
        moved = next(item for item in report["changes"]["dispositions"] if item["id"] == "CO-DATA-01")
        self.assertEqual((moved["from"], moved["to"]), ("partial", "implemented"))

    def test_evidence_link_changes_are_disposition_not_scope(self):
        evidenced = self.mutate(
            BASELINE,
            "evidenced.json",
            lambda d: d["capability_catalog"]["relational_queries"]["evidence"].append(
                {"class": "real_native_backend_integration", "path": "docs/plans/offload-v2-runtime/RECORD.md"}
            ),
        )
        report = self.report(evidenced, BASELINE)
        self.assertEqual(report["findings"]["blockers"], [])
        self.assertEqual(report["changes"]["rewrites"], [])
        self.assertEqual([(item["id"], item["fields"]) for item in report["changes"]["dispositions"]], [("relational_queries", ["evidence"])])

    def test_comparing_a_ledger_with_itself_measures_zero_changes(self):
        report = self.report(CURRENT, CURRENT)
        for field in ("additions", "rewrites", "departures", "dispositions", "newly_fulfilled", "no_longer_fulfilled"):
            self.assertEqual(report["changes"][field], [])
        rendered = self.text(report)
        self.assertIn("departures (0)", rendered)
        self.assertNotIn("requirement changes are not compared", rendered)


class SurfaceTests(ReportTestCase):
    def test_two_runs_over_the_same_ledgers_compare_equal(self):
        self.assertEqual(self.text(self.report(CURRENT, BASELINE, CHANGES)), self.text(self.report(CURRENT, BASELINE, CHANGES)))

    def test_the_report_carries_no_generation_time(self):
        self.assertNotRegex(self.text(), r"(?i)\b(utc|timestamp|generated|dated)\b")

    def test_identifiers_sort_by_family_then_number(self):
        self.assertEqual(sorted(["W10", "W2", "W1"], key=release_scope.sort_key), ["W1", "W2", "W10"])
        self.assertEqual(sorted(["CO-IR-05", "CO-IR-10"], key=release_scope.sort_key), ["CO-IR-05", "CO-IR-10"])

    def test_rendered_report_shows_every_identifier_the_ledger_holds(self):
        rendered = self.text(self.report(CURRENT, BASELINE, CHANGES))
        for collection, entries in json.loads(CURRENT.read_text(encoding="utf-8")).items():
            if collection == "architecture_version":
                continue
            for identifier in entries:
                self.assertIn(identifier, rendered)

    def test_inputs_that_are_not_readable_ledgers_are_refused(self):
        rest = '"acceptance_cases": {}, "work_packages": {}, "capability_catalog": {}, "retained_extensions": {}'
        bodies = {
            "empty.json": "{}",
            "versionless.json": '{"requirements": {}, %s}' % rest,
            "blank_version.json": '{"architecture_version": "  ", "requirements": {}, %s}' % rest,
            "no_collection.json": '{"architecture_version": "1.0", "requirements": {}}',
            "list.json": "[1, 2]",
            "broken.json": "{not json",
            "entry.json": '{"architecture_version": "1.0", "requirements": {"CO-CTX-01": "implemented"}, %s}' % rest,
        }
        for name, body in bodies.items():
            with self.subTest(name=name):
                path = self.scratch / name
                path.write_text(body, encoding="utf-8")
                with self.assertRaises(release_scope.LedgerError):
                    release_scope.load_ledger(path)

    def test_a_repeated_json_key_is_refused_rather_than_losing_scope(self):
        path = self.scratch / "duplicate.json"
        path.write_text('{"architecture_version": "1.0", "requirements": {"CO-CTX-01": {}}, "requirements": {"CO-DATA-01": {}}}', encoding="utf-8")
        with self.assertRaises(release_scope.LedgerError) as error:
            release_scope.load_ledger(path)
        self.assertIn("repeats the key", str(error.exception))

    def test_every_change_record_entry_owes_a_reason(self):
        for body in ('{"changes": {"EXT-02": {"replacement": "CO-PLAN-01"}}}', '{"changes": {"EXT-02": {"reason": "  "}}}', '{"no": {}}'):
            with self.subTest(body=body):
                path = self.scratch / "record.json"
                path.write_text(body, encoding="utf-8")
                with self.assertRaises(release_scope.LedgerError):
                    release_scope.load_changes(path)

    def test_exit_codes_separate_scope_findings_from_unreadable_input(self):
        code, rendered, _ = self.cli("--ledger", str(CURRENT))
        self.assertEqual((code, "RESULT: exit 0, no blocking finding." in rendered), (0, True))
        code, rendered, _ = self.cli("--ledger", str(CURRENT), "--baseline", str(BASELINE))
        self.assertEqual((code, "unexplained_departure EXT-02" in rendered), (1, True))
        code, _, _ = self.cli("--ledger", str(CURRENT), "--baseline", str(BASELINE), "--changes", str(CHANGES))
        self.assertEqual(code, 0)
        code, rendered, err = self.cli("--ledger", str(self.scratch / "absent.json"))
        self.assertEqual((code, rendered), (2, ""))
        self.assertIn("release scope:", err)
        self.assertIn("unreadable", err)
        code, _, _ = self.cli("--ledger", str(CURRENT), "--baseline", str(self.scratch / "absent.json"))
        self.assertEqual(code, 2)

    def test_a_change_record_without_a_baseline_is_a_usage_error(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            release_scope.main(["--ledger", str(CURRENT), "--changes", str(CHANGES)])
        self.assertEqual(error.exception.code, 2)
        with self.assertRaises(release_scope.LedgerError):
            release_scope.build_report(release_scope.load_ledger(CURRENT), None, release_scope.load_changes(CHANGES))

    def test_output_writes_the_report_to_a_file_and_prints_nothing(self):
        target = self.scratch / "scope.txt"
        code, printed, err = self.cli("--ledger", str(CURRENT), "--output", str(target))
        self.assertEqual((code, printed), (0, ""))
        self.assertIn(str(target), err)
        self.assertEqual(target.read_text(encoding="utf-8"), self.text(self.report(CURRENT)))

    def test_a_repository_ledger_path_is_reported_relative_to_the_root(self):
        self.assertEqual(self.report(REPOSITORY / "docs" / "requirements.json")["ledger"]["path"], "docs/requirements.json")


class ShippedLedgerTests(ReportTestCase):
    """The repository ledger has to stay reportable by the report that cites it."""

    def ledger(self):
        return json.loads((REPOSITORY / "docs" / "requirements.json").read_text(encoding="utf-8"))

    def test_the_shipped_ledger_reports_no_blocking_findings(self):
        report = self.report(REPOSITORY / "docs" / "requirements.json")
        self.assertEqual(report["findings"]["blockers"], [])
        self.assertEqual(report["exit_code"], 0)
        rendered = self.text(report)
        self.assertIn("baseline      not supplied", rendered)
        self.assertIn("requirement changes are not compared", rendered)

    def test_every_requirement_id_is_accounted_for_exactly_once(self):
        ledger = self.ledger()
        report = self.report(REPOSITORY / "docs" / "requirements.json")
        self.assertEqual(report["counts"]["requirements"], len(ledger["requirements"]))
        listed = sorted(
            [view["id"] for view in report["fulfilled"]]
            + [view["id"] for package in report["packages"] for view in package["open"]]
        )
        self.assertEqual(listed, sorted(ledger["requirements"]), "no requirement is listed twice or lost")
        for name in ("acceptance_cases", "work_packages", "capability_catalog", "retained_extensions"):
            self.assertEqual(report["counts"][name], len(ledger[name]))
        recorded = sum(
            len(entry.get("evidence", []))
            for name, _label, _scope in release_scope.COLLECTIONS
            for entry in ledger[name].values()
        )
        self.assertEqual(sum(entry["count"] for entry in report["evidence"]), recorded)


if __name__ == "__main__":
    unittest.main()