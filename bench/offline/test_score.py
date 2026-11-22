"""Tests for the offline scoring and qualification foundation.

These cover `CO-VAL-03`, `CO-PLAN-06` and case `T17` at the scorer boundary only:
metric arithmetic, denominator choice, pinned provenance, refusal behaviour and
the fixture-versus-held-out distinction. They say nothing about any model or
route, and they contact no provider.

Run from the repository root:

    python3 -m unittest discover -s bench/offline -t bench/offline -p 'test_*.py'
"""

import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import score

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURES = os.path.join(HERE, "fixtures")
LABELS = os.path.join(FIXTURES, "labels.synthetic.json")
PROFILE = os.path.join(FIXTURES, "profile.synthetic.json")
DIRECT = os.path.join(FIXTURES, "observation.direct.json")
RETRIEVAL = os.path.join(FIXTURES, "observation.retrieval.json")
STAMP = "2026-11-22T00:00:00Z"


def load(path):
    with open(path, encoding="utf-8") as handle:
        return json.load(handle)


def scenario():
    """A three-instance scenario in memory: supported, abstention, and declined.

    The label digest is computed from the label document, so the scenario starts
    honest and tests break it on purpose.
    """
    labels = {
        "split_id": "tiny",
        "instances": [
            {"instance_id": "ok", "expected_outcome": "supported",
             "gold_candidates": ["c1", "c2"],
             "gold_answers": [{"answer_id": "a1", "citations": ["s1"]}],
             "gold_sources": ["s1"]},
            {"instance_id": "abstain", "expected_outcome": "insufficient_evidence",
             "gold_candidates": ["c3"], "gold_answers": [], "gold_sources": ["s2"]},
            {"instance_id": "skip", "expected_outcome": "supported",
             "gold_candidates": [], "gold_answers": [{"answer_id": "a2", "citations": []}],
             "gold_sources": []},
        ],
    }
    profile = {
        "profile_id": "tiny-1", "split_id": "tiny", "evidence_class": "fixture",
        "instances": ["ok", "abstain", "skip"], "routes": ["solo"],
        "label_digest": score.canonical_digest(labels), "label_instance_count": 3,
        "model_ids": ["m1"], "corpus_ids": ["k1"],
        "gates": [
            {"gate_id": "micro", "metric": "candidate_micro_recall", "op": ">=",
             "threshold": 0.5, "denominator": "gold_candidates"},
            {"gate_id": "answer", "metric": "exact_supported_rate", "op": ">=",
             "threshold": 0.9, "denominator": "declared_instances"},
        ],
        "confidence": 0.95,
    }
    observation = {
        "profile_id": "tiny-1", "route_id": "solo", "model_ids": ["m1"], "corpus_ids": ["k1"],
        "instances": [
            {"instance_id": "ok", "status": "observed", "candidates": ["c1", "c2"],
             "answers": [{"answer_id": "a1", "citations": ["s1"]}]},
            {"instance_id": "abstain", "status": "observed", "candidates": [], "answers": []},
            {"instance_id": "skip", "status": "unavailable", "reason": "feature not installed"},
        ],
    }
    return profile, labels, observation


def scored(profile, labels, *observations):
    """Run the real load-and-score path on documents written to disk."""
    with tempfile.TemporaryDirectory() as directory:
        paths = {}
        for name, document in [("profile", profile), ("labels", labels)] + [
            (f"observation{index}", extra) for index, extra in enumerate(observations, 1)
        ]:
            paths[name] = os.path.join(directory, f"{name}.json")
            with open(paths[name], "w", encoding="utf-8") as handle:
                json.dump(document, handle)
        loaded = score.load_profile(paths["profile"])
        observations = [
            score.load_observation(path, loaded)
            for key, path in sorted(paths.items())
            if key.startswith("observation")
        ]
        return score.build_report(
            loaded, score.load_labels(paths["labels"], loaded), observations, STAMP)


def refused(code, callable_, *args):
    """Assert a refusal, checking its category as well as its occurrence."""
    try:
        callable_(*args)
    except score.Refusal as failure:
        if failure.code != code:
            raise AssertionError(f"expected {code}, got {failure.code}: {failure.detail}") from None
        return failure
    raise AssertionError(f"expected refusal {code}, none raised")


def of(route, instance_id):
    """One instance record from a scored route."""
    return next(entry for entry in route["instances"] if entry["instance_id"] == instance_id)


class Arithmetic(unittest.TestCase):
    """Metric values, denominators and units on the shipped fixture pair."""

    @classmethod
    def setUpClass(cls):
        cls.report = scored(
            load(PROFILE), load(LABELS), load(DIRECT), load(RETRIEVAL)
        )
        cls.direct = cls.report["routes"]["direct"]
        cls.retrieval = cls.report["routes"]["retrieval"]

    def test_recall_is_reported_apart_from_supported_answer_quality(self):
        # The two routes tie on per-instance candidate full recall...
        self.assertEqual(0.6, self.direct["metrics"]["candidate_full_recall_rate"]["value"])
        self.assertEqual(0.6, self.retrieval["metrics"]["candidate_full_recall_rate"]["value"])
        # ...while their final supported-answer rates differ, which is the
        # separation CO-VAL-03 asks a report to keep visible.
        self.assertEqual(0.833333, self.direct["metrics"]["exact_supported_rate"]["value"])
        self.assertEqual(0.5, self.retrieval["metrics"]["exact_supported_rate"]["value"])

    def test_candidate_micro_recall_divides_all_gold_candidates(self):
        self.assertEqual(
            {"value": 0.75, "successes": 6, "denominator": 8,
             "denominator_name": "gold_candidates", "unit": "candidate"},
            self.direct["metrics"]["candidate_micro_recall"],
        )
        self.assertEqual(4, self.retrieval["metrics"]["candidate_micro_recall"]["successes"])

    def test_an_answer_superset_gets_no_partial_credit_and_a_wrong_citation_loses_credit(self):
        gold = {"expected_outcome": "supported", "gold_candidates": [], "gold_answers": ["a1"],
                "gold_citations": {"a1": ["s1"]}}
        reported = {"status": "observed", "reason": None, "candidates": [],
                    "citations": {"a1": ["s1"], "a2": []}}
        record = score.score_instance("i", gold, reported)
        self.assertFalse(record["answer"]["exact"])
        self.assertEqual(["a2"], record["answer"]["unsupported"])
        short = score.score_instance(
            "i", gold, {"status": "observed", "reason": None, "candidates": [],
                        "citations": {"a1": ["other"]}})
        self.assertTrue(short["answer"]["exact"])
        self.assertFalse(short["answer"]["exact_cited"])
        self.assertEqual({"a1": {"missing": ["s1"], "unsupported": ["other"]}},
                         short["answer"]["citation_gaps"])

    def test_answering_where_held_out_support_is_absent_is_an_over_claim(self):
        record = of(self.retrieval, "ins-0003")
        self.assertEqual(["over_claim"], record["gaps"])
        self.assertFalse(record["answer"]["exact"])
        self.assertEqual([], [entry for entry in self.direct["instances"]
                              if entry["answer"]["over_claim"]])

    def test_unresolved_outcomes_stay_in_the_denominator_and_claim_no_composition_loss(self):
        unresolved = self.direct["metrics"]["unresolved_outcome_share"]
        self.assertEqual(0.166667, unresolved["value"])
        self.assertEqual({"successes": 1, "denominator": 6},
                         {key: unresolved[key] for key in ("successes", "denominator")})
        self.assertEqual(
            [{"instance_id": "ins-0006", "status": "unavailable",
              "reason": "declined before expenditure: predicate outside the declared feature profile"}],
            self.direct["unresolved"])
        declined = of(self.direct, "ins-0006")
        self.assertEqual(["unresolved_unavailable"], declined["gaps"])
        self.assertEqual([], declined["candidate"]["missed"])
        self.assertFalse(declined["candidate"]["full_recall"])
        self.assertFalse(declined["answer"]["exact"])
        # 6 declared instances, one unavailable: the answer rate is 5/6, not 5/5.
        self.assertEqual(6, self.direct["metrics"]["exact_supported_rate"]["denominator"])
        self.assertEqual(5, self.direct["metrics"]["exact_supported_rate"]["successes"])

    def test_every_metric_names_its_own_denominator_and_unit(self):
        for name, metric in self.direct["metrics"].items():
            family, _op, denominator, unit = score.METRICS[name]
            self.assertEqual(denominator, metric["denominator_name"], name)
            self.assertEqual(unit, metric["unit"], name)
            self.assertEqual(family in ("candidate", "answer", "composition", "outcome"), True, name)

    def test_composition_gaps_name_what_each_instance_lost_or_invented(self):
        gaps = {entry["instance_id"]: entry["gaps"] for entry in self.retrieval["instances"]}
        self.assertEqual(["candidate_missed"], gaps["ins-0001"])
        self.assertEqual(["unsupported_candidate"], gaps["ins-0002"])
        self.assertEqual(["answer_missed"], gaps["ins-0004"])
        self.assertEqual(["citation_unsupported"], gaps["ins-0006"])
        self.assertEqual(0.0, self.retrieval["metrics"]["clean_composition_rate"]["value"])
        self.assertEqual(0.5, self.direct["metrics"]["clean_composition_rate"]["value"])
        # direct ins-0002 answers exactly but cites one of the two held-out sources.
        self.assertEqual(["citation_missed"], of(self.direct, "ins-0002")["gaps"])
        self.assertTrue(of(self.direct, "ins-0002")["answer"]["exact"])
        # Vocabulary is closed: nothing outside GAPS appears, and an unresolved row
        # carries only its typed outcome.
        emitted = {gap for route in self.report["routes"].values()
                   for entry in route["instances"] for gap in entry["gaps"]}
        self.assertEqual(set(), emitted - set(score.GAPS))
        self.assertEqual(9, len(score.GAPS))
        for route in self.report["routes"].values():
            for entry in route["instances"]:
                if entry["status"] != "observed":
                    self.assertEqual([f"unresolved_{entry['status']}"], entry["gaps"])

    def test_gates_resolve_against_predeclared_thresholds_and_roll_up(self):
        passed = [gate for gate in self.direct["gates"] if gate["status"] != "pass"]
        self.assertEqual([], passed)
        failed = {gate["gate_id"]: gate for gate in self.retrieval["gates"] if gate["status"] == "fail"}
        self.assertEqual({"g-cand-micro", "g-answer-exact", "g-answer-cited", "g-composition"},
                         set(failed))
        self.assertIn("does not satisfy >= 0.75", failed["g-cand-micro"]["why"])
        self.assertEqual({"direct": "pass", "retrieval": "fail"},
                         self.report["qualification"]["routes"])
        self.assertEqual("fail", self.report["qualification"]["status"])

    def test_intervals_cover_instance_rates_only_and_the_report_never_issues_signoff(self):
        rates = self.direct["intervals"]["rates"]
        self.assertEqual([0.436497, 0.969947], rates["exact_supported_rate"]["interval"])
        self.assertEqual([0.230724, 0.882379], rates["candidate_full_recall_rate"]["interval"])
        self.assertIsNone(rates["candidate_micro_recall"]["interval"])
        self.assertIn("cluster", rates["candidate_micro_recall"]["why"])
        self.assertEqual(
            sorted(self.direct["metrics"]), sorted(rates), "every metric states its interval status"
        )
        evidence = self.report["evidence"]
        self.assertEqual("fixture", evidence["class"])
        self.assertFalse(evidence["acceptance_credit"])
        self.assertFalse(evidence["live_evaluation"])
        self.assertIn("not issued here", evidence["signoff"])


class Refusals(unittest.TestCase):
    """Pinned identities, exact coverage and label separation on tiny fixtures."""

    def test_a_label_edit_after_sealing_is_a_provenance_refusal(self):
        profile, labels, observation = scenario()
        labels["instances"][0]["gold_answers"][0]["citations"] = []
        failure = refused("provenance", scored, profile, labels, observation)
        self.assertIn("changed after the gates were declared", failure.detail)

    def test_reformatting_a_sealed_file_keeps_its_digest_but_a_reorder_does_not(self):
        _profile, labels, _observation = scenario()
        digest = score.canonical_digest(labels)
        reshuffled = {"instances": labels["instances"], "split_id": labels["split_id"]}
        self.assertEqual(digest, score.canonical_digest(reshuffled))
        reordered = json.loads(json.dumps(labels))
        reordered["instances"] = list(reversed(reordered["instances"]))
        self.assertNotEqual(digest, score.canonical_digest(reordered))

    def test_a_route_row_with_a_gold_field_is_refused_before_labels_are_opened(self):
        profile, labels, observation = scenario()
        observation["instances"][0]["gold_answers"] = [{"answer_id": "a1", "citations": ["s1"]}]
        labels["instances"][0]["gold_candidates"] = ["c1"]  # also breaks the digest
        failure = refused("leakage", scored, profile, labels, observation)
        self.assertIn("reached a route invocation", failure.detail)

    def test_missing_or_invented_instances_are_refused_for_labels_and_for_routes(self):
        # A renamed label keeps the count honest but breaks membership both ways.
        profile, labels, observation = scenario()
        labels["instances"][1]["instance_id"] = "renamed"
        profile["label_digest"] = score.canonical_digest(labels)
        failure = refused("coverage", scored, profile, labels, observation)
        self.assertIn("missing ['abstain']", failure.detail)
        self.assertIn("undeclared ['renamed']", failure.detail)
        # A route that drops a declared instance is refused, not quietly rescaled.
        profile, labels, observation = scenario()
        observation["instances"].pop(2)
        failure = refused("coverage", scored, profile, labels, observation)
        self.assertIn("missing ['skip']", failure.detail)
        # So is one that invents an instance outside the declared denominator.
        profile, labels, observation = scenario()
        observation["instances"].append({"instance_id": "elsewhere", "status": "observed",
                                        "candidates": [], "answers": []})
        refused("coverage", scored, profile, labels, observation)
        # And a shrunken sealed label set that no longer matches the declared count.
        profile, labels, observation = scenario()
        labels["instances"].pop(1)
        profile["label_digest"] = score.canonical_digest(labels)
        refused("provenance", scored, profile, labels, observation)

    def test_changed_model_or_corpus_identity_invalidates_rather_than_reuses_the_gates(self):
        profile, labels, observation = scenario()
        observation["model_ids"] = ["m2"]
        failure = refused("provenance", scored, profile, labels, observation)
        self.assertIn("invalidate", failure.detail)

    def test_an_unpinned_profile_identity_or_route_cannot_borrow_an_observation(self):
        profile, labels, observation = scenario()
        observation["profile_id"] = "tiny-2"
        refused("provenance", scored, profile, labels, observation)
        profile, labels, observation = scenario()
        observation["route_id"] = "shadow"
        refused("coverage", scored, profile, labels, observation)
        profile, labels, observation = scenario()
        refused("coverage", scored, profile, labels)  # declared route has no observation

    def test_an_unknown_field_or_metric_is_refused_rather_than_ignored(self):
        profile, labels, observation = scenario()
        profile["fallback_labels"] = "/etc/labels.json"
        refused("fields", scored, profile, labels, observation)
        profile, labels, observation = scenario()
        profile["gates"][0]["metric"] = "precision_at_ten"
        refused("gates", scored, profile, labels, observation)
        profile, labels, observation = scenario()
        profile["gates"][0]["denominator"] = "declared_instances"
        refused("gates", scored, profile, labels, observation)
        profile, labels, observation = scenario()
        profile["gates"] = [profile["gates"][1]]  # answer quality only
        refused("gates", scored, profile, labels, observation)

    def test_a_failure_row_cannot_also_claim_relevance(self):
        profile, labels, observation = scenario()
        observation["instances"][2]["candidates"] = ["c9"]
        refused("shape", scored, profile, labels, observation)
        profile, labels, observation = scenario()
        observation["instances"][2]["status"] = "skipped"
        refused("shape", scored, profile, labels, observation)

    def test_a_gate_over_an_empty_denominator_is_indeterminate_never_a_pass(self):
        profile, labels, observation = scenario()
        profile["gates"][0].update(metric="candidate_full_recall_rate",
                                   denominator="candidate_bearing_instances")
        profile["gates"][1]["threshold"] = 0.6  # satisfiable, so the roll-up shows only this one
        for entry in labels["instances"]:
            entry["gold_candidates"] = []
        profile["label_digest"] = score.canonical_digest(labels)
        report = scored(profile, labels, observation)
        route = report["routes"]["solo"]
        gate = [entry for entry in route["gates"] if entry["gate_id"] == "micro"][0]
        self.assertIsNone(gate["observed"])
        self.assertEqual("indeterminate", gate["status"])
        self.assertEqual(
            "pass", next(g["status"] for g in route["gates"] if g["gate_id"] == "answer"))
        self.assertEqual("indeterminate", report["qualification"]["status"])
        self.assertIsNone(route["intervals"]["rates"]["candidate_full_recall_rate"]["interval"])


class Interface(unittest.TestCase):
    """One JSON output, pinned digests, and exit statuses."""

    def cli(self, *argv):
        import contextlib
        import io

        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer), contextlib.redirect_stderr(buffer):
            return score.main(list(argv)), buffer.getvalue()

    def profile_narrowed_to(self, directory, name, route_ids):
        """A copy of the fixture profile declaring only the routes we supply."""
        profile = load(PROFILE)
        profile["routes"] = route_ids
        path = os.path.join(directory, name)
        with open(path, "w", encoding="utf-8") as handle:
            json.dump(profile, handle)
        return path

    def test_exit_status_follows_the_gates_and_the_report_is_written(self):
        with tempfile.TemporaryDirectory() as directory:
            out = os.path.join(directory, "report.json")
            single = self.profile_narrowed_to(directory, "direct.json", ["direct"])
            status, _text = self.cli("--profile", single, "--labels", LABELS, "--observation", DIRECT,
                                     "--out", out, "--stamp", STAMP)
            self.assertEqual(0, status)
            self.assertEqual("pass", load(out)["qualification"]["status"])
            status, _text = self.cli("--profile", PROFILE, "--labels", LABELS, "--observation", DIRECT,
                                     "--observation", RETRIEVAL, "--out", out, "--stamp", STAMP)
            self.assertEqual(1, status)
            self.assertEqual("fail", load(out)["qualification"]["status"])
            self.assertEqual("fail", load(out)["qualification"]["routes"]["retrieval"])

    def test_a_refusal_writes_no_report_and_names_its_category(self):
        with tempfile.TemporaryDirectory() as directory:
            out = os.path.join(directory, "report.json")
            status, text = self.cli("--profile", PROFILE, "--labels", LABELS,
                                    "--observation", RETRIEVAL, "--out", out, "--stamp", STAMP)
            self.assertEqual(2, status)
            self.assertIn("refused (coverage)", text)
            self.assertFalse(os.path.exists(out))

    def test_print_digest_round_trips_into_a_profile_binding(self):
        status, text = self.cli("--print-digest", LABELS)
        self.assertEqual(0, status)
        digest = text.strip()
        self.assertEqual(f"sha256:{score.canonical_digest(load(LABELS))}", digest)
        with tempfile.TemporaryDirectory() as directory:
            profile = load(PROFILE)
            profile["routes"] = ["direct"]
            profile["label_digest"] = digest  # the prefixed form the tool emits is accepted
            path = os.path.join(directory, "profile.json")
            with open(path, "w", encoding="utf-8") as handle:
                json.dump(profile, handle)
            status, text = self.cli("--profile", path, "--labels", LABELS, "--observation", DIRECT,
                                    "--stamp", STAMP)
            self.assertEqual(0, status)
            self.assertEqual(digest.split(":", 1)[1], json.loads(text)["binding"]["label_digest"])

    def test_inputs_and_bindings_are_recorded_in_the_report(self):
        report = scored(load(PROFILE), load(LABELS), load(DIRECT), load(RETRIEVAL))
        self.assertEqual(["labels", "observation", "observation", "profile"],
                         sorted(entry["role"] for entry in report["inputs"]))
        self.assertEqual(score.canonical_digest(load(LABELS)), report["binding"]["label_digest"])
        self.assertEqual(score.canonical_digest(load(PROFILE)), report["profile"]["digest"])
        self.assertEqual(6, report["binding"]["label_instance_count"])
        self.assertEqual(["synth-completion-a"], report["binding"]["model_ids"])
        self.assertEqual(64, len(report["routes"]["direct"]["observation_digest"]))



if __name__ == "__main__":
    unittest.main()
