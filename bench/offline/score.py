#!/usr/bin/env python3
"""Offline scoring and qualification for held-out semantic evaluation (CO-VAL-03,
CO-PLAN-06, T17). A scorer, not a runner: it contacts no provider, executes no
route and prices nothing. It reads three documents a completed run already wrote,
and refuses rather than inferring anything they leave unstated:

- a profile predeclaring the split, the instance denominator, the route ids, the
  pinned label/model/corpus identities and the gates, before any outcome;
- one observation per route, holding only what that route produced;
- the label set, which lives only in the label file.

Separation is mechanical: an observation admits no gold field and every route
input validates before the label file is opened. Labels are pinned to the profile
by a digest over their canonical bytes, so an edit after the routes ran is a
provenance refusal; seal them with `--print-digest` first.

Every metric states its own denominator and unit. Candidate micro recall is a
candidate-level count and never gets an interval, because candidates cluster
inside instances; instance-level rates may get a descriptive Wilson interval when
the profile predeclares a confidence level. Unresolved (`failed`/`unavailable`)
instances stay in the denominator and earn no credit, so skipping hard instances
cannot raise a rate. Route comparison is absent by design: an honest one needs a
split sized and designed for it. The report issues no acceptance credit and no
signoff; `held_out` is a workload owner's declaration the scorer records and
checks what it can (digest, coverage, identity, no gold leakage), not a guarantee.

See docs/plans/w6-workload-evaluation/OFFLINE-SCORING.md for inputs, metrics,
gates, exit statuses and refusals.
"""

import argparse
import hashlib
import json
import math
import statistics
import sys
from datetime import datetime, timezone

SCORER_VERSION = "0.2.0"
REPORT_SCHEMA = "co-offline-report/1"
RATE_PRECISION = 6
"""Rounded rates are display values; each one ships with its exact counts."""

PROFILE_FIELDS = ("profile_id", "split_id", "evidence_class", "instances", "routes",
                  "label_digest", "label_instance_count", "model_ids", "corpus_ids",
                  "gates", "confidence", "notes")
PROFILE_REQUIRED = PROFILE_FIELDS[:-2]
OBSERVATION_FIELDS = ("profile_id", "route_id", "model_ids", "corpus_ids", "instances", "notes")
LABELS_FIELDS = ("split_id", "instances", "notes")
LABELS_REQUIRED = LABELS_FIELDS[:-1]
INSTANCE_FIELDS = ("instance_id", "expected_outcome", "gold_candidates", "gold_answers",
                   "gold_sources")
REPORTED_FIELDS = ("instance_id", "status", "candidates", "answers", "reason")
ANSWER_FIELDS = ("answer_id", "citations")
GATE_FIELDS = ("gate_id", "metric", "op", "threshold", "denominator")

# Label-side fields. Seeing one in route output means label material reached a
# route invocation, so that output cannot be scored as route work.
LABEL_FIELDS = frozenset({"expected_outcome", "gold_answers", "gold_candidates", "gold_sources"})
EVIDENCE_CLASSES = frozenset({"fixture", "held_out"})
STATUSES = frozenset({"observed", "failed", "unavailable"})
OUTCOMES = frozenset({"supported", "insufficient_evidence", "contradictory"})

# metric -> (family, direction, denominator name, unit). One honest denominator
# and one direction each; a gate naming anything else disagrees about what was
# measured, so it is refused rather than reinterpreted.
METRICS = {
    "candidate_micro_recall": ("candidate", ">=", "gold_candidates", "candidate"),
    "candidate_full_recall_rate": ("candidate", ">=", "candidate_bearing_instances", "instance"),
    "exact_supported_rate": ("answer", ">=", "declared_instances", "instance"),
    "exact_supported_cited_rate": ("answer", ">=", "declared_instances", "instance"),
    "clean_composition_rate": ("composition", ">=", "declared_instances", "instance"),
    "unresolved_outcome_share": ("outcome", "<=", "declared_instances", "instance"),
}
# CO-VAL-03 wants candidate recall apart from final supported quality, so a
# profile that predeclares only one of the two has not gated what T17 compares.
REQUIRED_FAMILIES = frozenset({"candidate", "answer"})

CLUSTERING_NOTE = ("candidates cluster inside instances, so this is a count over the scored "
                   "sample; a binomial interval over it would understate uncertainty")

# The closed vocabulary of per-instance composition gaps. The first seven name what
# an observed route lost or invented; the `unresolved_*` pair is derived from a
# reported status, so it names a typed outcome rather than a composition fault, and
# an unresolved row carries only that.
GAPS = ("candidate_missed", "unsupported_candidate", "answer_missed", "answer_unsupported",
        "citation_missed", "citation_unsupported", "over_claim", "unresolved_failed",
        "unresolved_unavailable")
EVIDENCE_NOTES = {
    "fixture": ("controlled synthetic fixtures: evidence about this scorer's arithmetic, "
                "refusals and provenance recording, not about any model, route or corpus"),
    "held_out": ("sealed held-out split pinned by label digest: measured behaviour of the scored "
                 "routes on that split, as declared by the workload owner"),
}


class Refusal(Exception):
    """Scoring refused: `code` names the category, `detail` the site."""

    def __init__(self, code, detail):
        super().__init__(f"{code}: {detail}")
        self.code = code
        self.detail = detail


def refuse(code, *parts):
    """Stop scoring with a category and a specific, human-readable detail."""
    raise Refusal(code, " ".join(str(part) for part in parts))


def read_document(path, role):
    try:
        with open(path, "rb") as handle:
            raw = handle.read()
        # parse_constant rejects Infinity/NaN literals rather than coercing them.
        document = json.loads(
            raw.decode("utf-8"),
            parse_constant=lambda token: refuse("input", f"{role} at {path} contains {token}"),
        )
    except (OSError, UnicodeDecodeError, ValueError) as error:
        raise Refusal("input", f"{role} at {path}: {error}") from error
    if not isinstance(document, dict):
        refuse("shape", f"{role} at {path} must be a JSON object")
    return document


def canonical_digest(document):
    """Digest the canonical bytes: sorted keys, no insignificant whitespace.

    Reformatting a sealed file or moving its fields around keeps the digest; any
    value change, including a list reorder, does not.
    """
    payload = json.dumps(document, sort_keys=True, separators=(",", ":"),
                         ensure_ascii=False, allow_nan=False).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def fields(node, where, allowed, required=None):
    """Enforce a closed field set, so a document cannot smuggle anything in."""
    if not isinstance(node, dict):
        refuse("shape", f"{where} must be a JSON object")
    unknown = sorted(name for name in node if name not in allowed)
    if unknown:
        refuse("fields", f"{where} carries undeclared fields {unknown}")
    missing = sorted(name for name in (required or allowed) if name not in node)
    if missing:
        refuse("fields", f"{where} omits required fields {missing}")
    return node


def text(value, where):
    if not isinstance(value, str) or not value.strip():
        refuse("shape", f"{where} must be a non-empty string")
    return value


def id_list(value, where):
    """Read a set carried as a list: no empty member, no repeat."""
    if not isinstance(value, list):
        refuse("shape", f"{where} must be a list of strings")
    items = [text(entry, f"{where}[{index}]") for index, entry in enumerate(value)]
    if len(set(items)) != len(items):
        refuse("shape", f"{where} repeats a member")
    return items


def threshold(value, where):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not 0.0 <= value <= 1.0:
        refuse("shape", f"{where} must be a number within [0, 1]")
    return float(value)


def digest_value(value, where):
    """Accept bare hex or the `sha256:` form `--print-digest` emits."""
    digits = text(value, where).strip().lower().rpartition("sha256:")[2]
    width = hashlib.sha256().digest_size * 2
    if len(digits) != width or any(char not in "0123456789abcdef" for char in digits):
        refuse("provenance", f"{where} is not a {width}-character sha256 digest")
    return digits


def coverage(declared, supplied, what):
    """Demand exact membership both ways; an omission is never a silence."""
    absent, extra = sorted(declared - supplied), sorted(supplied - declared)
    if absent or extra:
        refuse("coverage", f"{what} does not match the declared set:",
               f"missing {absent}, undeclared {extra}")


def measure(successes, denominator, name, unit):
    """A rate published next to the exact counts and the unit it divides."""
    value = None if not denominator else round(successes / denominator, RATE_PRECISION)
    return {"value": value, "successes": successes, "denominator": denominator,
            "denominator_name": name, "unit": unit}


def load_profile(path):
    """Read the predeclared profile: denominator, pinned identities and gates."""
    document = read_document(path, "profile")
    fields(document, "profile", PROFILE_FIELDS, PROFILE_REQUIRED)
    instances = id_list(document["instances"], "profile.instances")
    routes = id_list(document["routes"], "profile.routes")
    if not instances or not routes:
        refuse("coverage", "a profile must declare at least one instance and one route")
    if document["evidence_class"] not in EVIDENCE_CLASSES:
        refuse("shape", f"profile.evidence_class must be one of {sorted(EVIDENCE_CLASSES)}")
    confidence = None
    if document.get("confidence") is not None:
        confidence = threshold(document["confidence"], "profile.confidence")
        if not 0.5 < confidence < 1.0:
            refuse("shape", "profile.confidence must lie strictly between 0.5 and 1")
    count = document["label_instance_count"]
    if isinstance(count, bool) or not isinstance(count, int) or count <= 0:
        refuse("shape", "profile.label_instance_count must be a positive integer")
    return {
        "path": path, "digest": canonical_digest(document),
        "profile_id": text(document["profile_id"], "profile.profile_id"),
        "split_id": text(document["split_id"], "profile.split_id"),
        "evidence_class": document["evidence_class"],
        "instances": instances, "routes": routes,
        "label_digest": digest_value(document["label_digest"], "profile.label_digest"),
        "label_instance_count": count,
        "model_ids": sorted(id_list(document["model_ids"], "profile.model_ids")),
        "corpus_ids": sorted(id_list(document["corpus_ids"], "profile.corpus_ids")),
        "notes": document.get("notes"), "confidence": confidence,
        "gates": load_gates(document["gates"]),
    }


def load_gates(node):
    if not isinstance(node, list) or not node:
        refuse("gates", "a profile must predeclare at least one gate")
    gates, families = [], set()
    for index, entry in enumerate(node):
        where = f"profile.gates[{index}]"
        fields(entry, where, GATE_FIELDS)
        gate_id = text(entry["gate_id"], f"{where}.gate_id")
        metric = entry["metric"]
        if metric not in METRICS:
            refuse("gates", f"gate {gate_id!r} names unknown metric {metric!r}")
        family, op, denominator, _ = METRICS[metric]
        if entry["op"] != op or entry["denominator"] != denominator:
            refuse("gates", f"gate {gate_id!r} on {metric} must read {op!r} over {denominator!r}",
                   f"not {entry['op']!r} over {entry['denominator']!r}")
        gates.append({"gate_id": gate_id, "metric": metric, "op": op, "denominator": denominator,
                      "threshold": threshold(entry["threshold"], f"{where}.threshold")})
        families.add(family)
    if REQUIRED_FAMILIES - families:
        refuse("gates", f"no gate covers {sorted(REQUIRED_FAMILIES - families)}",
               "so candidate recall and final supported quality are not both predeclared")
    if len({gate["gate_id"] for gate in gates}) != len(gates):
        refuse("gates", "a gate id is declared twice")
    return gates


def load_labels(path, profile):
    """Open the label set, refusing anything that is not the sealed one.

    The digest is checked before any structural reading, so an edited label set
    is a provenance refusal however small the edit looks.
    """
    document = read_document(path, "labels")
    digest = canonical_digest(document)
    if digest != profile["label_digest"]:
        refuse("provenance", f"labels at {path} digest {digest}",
               f"but profile {profile['profile_id']!r} predeclared {profile['label_digest']}",
               "so the label set changed after the gates were declared")
    fields(document, "labels", LABELS_FIELDS, LABELS_REQUIRED)
    if document["split_id"] != profile["split_id"]:
        refuse("provenance", f"labels are split {document['split_id']!r}",
               f"but profile declares {profile['split_id']!r}")
    entries = document["instances"]
    if not isinstance(entries, list):
        refuse("shape", "labels.instances must be a list")
    labels = {}
    for index, entry in enumerate(entries):
        where = f"labels.instances[{index}]"
        fields(entry, where, INSTANCE_FIELDS)
        instance_id = text(entry["instance_id"], f"{where}.instance_id")
        if instance_id in labels:
            refuse("coverage", f"labels repeat instance {instance_id!r}")
        outcome = entry["expected_outcome"]
        if outcome not in OUTCOMES:
            refuse("shape", f"{where} has unknown expected outcome {outcome!r}")
        sources = set(id_list(entry["gold_sources"], f"{where}.gold_sources"))
        answers, citations = [], {}
        for position, answer in enumerate(entry["gold_answers"]):
            answer_where = f"{where}.gold_answers[{position}]"
            fields(answer, answer_where, ANSWER_FIELDS)
            answer_id = text(answer["answer_id"], f"{answer_where}.answer_id")
            if answer_id in citations:
                refuse("coverage", f"{where} repeats gold answer {answer_id!r}")
            held = id_list(answer["citations"], f"{answer_where}.citations")
            if set(held) - sources:
                refuse("provenance", f"{answer_where} cites {sorted(set(held) - sources)}",
                       f"which {where}.gold_sources does not list")
            answers.append(answer_id)
            citations[answer_id] = sorted(held)
        if bool(answers) != (outcome == "supported"):
            refuse("provenance", f"{where} expects {outcome!r} but lists {len(answers)} answers",
                   "so only 'supported' may carry one")
        labels[instance_id] = {
            "expected_outcome": outcome,
            "gold_candidates": id_list(entry["gold_candidates"], f"{where}.gold_candidates"),
            "gold_answers": sorted(answers), "gold_citations": citations}
    if len(labels) != profile["label_instance_count"]:
        refuse("provenance", f"labels carry {len(labels)} instances",
               f"but the profile predeclared {profile['label_instance_count']}")
    coverage(set(profile["instances"]), set(labels), "the sealed label set")
    return {"path": path, "digest": digest, "instances": labels}


def load_observation(path, profile):
    """Read one route's produced sets, with the label vocabulary excluded."""
    document = read_document(path, "observation")
    fields(document, "observation", OBSERVATION_FIELDS, OBSERVATION_FIELDS[:-1])
    if document["profile_id"] != profile["profile_id"]:
        refuse("provenance", f"observation at {path} names profile {document['profile_id']!r}",
               f"but scoring runs profile {profile['profile_id']!r}")
    route_id = text(document["route_id"], "observation.route_id")
    if route_id not in profile["routes"]:
        refuse("coverage", f"observation reports route {route_id!r}",
               f"which profile {profile['profile_id']!r} does not declare")
    for kind in ("model", "corpus"):
        reported = sorted(id_list(document[f"{kind}_ids"], f"observation.{kind}_ids"))
        if reported != profile[f"{kind}_ids"]:
            refuse("provenance", f"route {route_id!r} ran with {kind} ids {reported}",
                   f"instead of the pinned {profile[f'{kind}_ids']}",
                   "so changed identities invalidate the predeclared gates")
    entries = document["instances"]
    if not isinstance(entries, list):
        refuse("shape", "observation.instances must be a list")
    reported = {}
    for index, entry in enumerate(entries):
        where = f"observation[{route_id}].instances[{index}]"
        # Checked before fields(): a row carrying gold material is a leakage
        # refusal, not an unknown-field refusal, whichever else it also gets wrong.
        if isinstance(entry, dict):
            leaked = sorted(name for name in entry if name in LABEL_FIELDS)
            if leaked:
                refuse("leakage", f"{where} carries label fields {leaked}",
                       "so held-out labels reached a route invocation")
        fields(entry, where, REPORTED_FIELDS, ("instance_id", "status"))
        instance_id = text(entry["instance_id"], f"{where}.instance_id")
        if instance_id in reported:
            refuse("coverage", f"route {route_id!r} reports {instance_id!r} twice")
        status = entry["status"]
        if status not in STATUSES:
            refuse("shape", f"{where} status {status!r} is not one of {sorted(STATUSES)}")
        record = {"status": status, "reason": None, "candidates": [], "citations": {}}
        if status == "observed":
            if "reason" in entry:
                refuse("shape", f"{where} reports an outcome and a failure reason")
            record["candidates"] = id_list(entry.get("candidates", []), f"{where}.candidates")
            for position, answer in enumerate(entry.get("answers", [])):
                answer_where = f"{where}.answers[{position}]"
                fields(answer, answer_where, ANSWER_FIELDS)
                answer_id = text(answer["answer_id"], f"{answer_where}.answer_id")
                if answer_id in record["citations"]:
                    refuse("coverage", f"{where} reports answer {answer_id!r} twice")
                record["citations"][answer_id] = id_list(
                    answer["citations"], f"{answer_where}.citations")
        else:
            if any(name in entry for name in ("candidates", "answers")):
                refuse("shape", f"{where} reported {status!r} and still carries produced sets",
                       "so an unresolved outcome also claims relevance")
            record["reason"] = text(entry.get("reason"), f"{where}.reason")
        reported[instance_id] = record
    coverage(set(profile["instances"]), set(reported), f"route {route_id!r}'s output")
    return {"path": path, "digest": canonical_digest(document), "route_id": route_id,
            "instances": reported}


def score_instance(instance_id, gold, reported):
    """Compare one instance's produced sets against its sealed gold sets.

    Recall and answer exactness are computed independently, so a route that found
    every candidate but answered wrongly cannot bank credit on its recall.
    Answering is all-or-nothing: a superset of the gold answers is a failure, and
    an answer where the held-out expectation is not `supported` is an over-claim.
    """
    observed = reported["status"] == "observed"
    gold_candidates, gold_answers = set(gold["gold_candidates"]), set(gold["gold_answers"])
    surfaced = set(reported["candidates"]) if observed else set()
    produced = set(reported["citations"]) if observed else set()
    citation_gaps = {}
    for answer_id in sorted(gold_answers & produced):
        wanted = set(gold["gold_citations"][answer_id])
        claimed = set(reported["citations"][answer_id])
        if wanted ^ claimed:
            citation_gaps[answer_id] = {"missing": sorted(wanted - claimed),
                                        "unsupported": sorted(claimed - wanted)}
    missed = sorted(gold_candidates - surfaced) if observed else []
    invented = sorted(surfaced - gold_candidates) if observed else []
    lacking = sorted(gold_answers - produced) if observed else []
    surplus = sorted(produced - gold_answers) if observed else []
    over_claim = bool(produced) and gold["expected_outcome"] != "supported"
    composition = {
        "candidate_missed": bool(missed),
        "unsupported_candidate": bool(invented),
        "answer_missed": bool(lacking),
        "answer_unsupported": bool(surplus) and not over_claim,
        "citation_missed": any(gap["missing"] for gap in citation_gaps.values()),
        "citation_unsupported": any(gap["unsupported"] for gap in citation_gaps.values()),
        "over_claim": over_claim,
    }
    if observed:
        gaps = [name for name in GAPS if composition.get(name, False)]
    else:
        # It produced nothing, so there is no composition to fault; it still earns
        # no recall or answer credit and stays in every declared denominator.
        gaps = [f"unresolved_{reported['status']}"]

    exact = observed and produced == gold_answers
    return {"instance_id": instance_id, "status": reported["status"], "reason": reported["reason"],
            "expected_outcome": gold["expected_outcome"],
            "candidate": {"gold": len(gold_candidates), "surfaced": len(surfaced),
                          "hits": len(gold_candidates & surfaced), "missed": missed,
                          "unsupported": invented,
                          "full_recall": observed and not missed},
            "answer": {"gold": len(gold_answers), "produced": sorted(produced), "missing": lacking,
                       "unsupported": surplus, "exact": exact,
                       "exact_cited": exact and not citation_gaps,
                       "citation_gaps": citation_gaps, "over_claim": over_claim},
            "gaps": gaps}


def score_route(profile, labels, observation):
    """Aggregate one route over the profile's declared denominator."""
    instances = [
        score_instance(instance_id, labels[instance_id], observation["instances"][instance_id])
        for instance_id in profile["instances"]
    ]
    bearing = [record for record in instances if record["candidate"]["gold"]]
    unresolved = [record for record in instances if record["status"] != "observed"]
    declared = len(instances)
    totals = {key: sum(record["candidate"][key] for record in instances) for key in ("hits", "gold")}

    def tally(field):
        return sum(1 for record in instances if record["answer"][field])

    metrics = {
        "candidate_micro_recall": measure(
            totals["hits"], totals["gold"], "gold_candidates", "candidate"),
        "candidate_full_recall_rate": measure(
            sum(1 for record in bearing if record["candidate"]["full_recall"]),
            len(bearing), "candidate_bearing_instances", "instance"),
        "exact_supported_rate": measure(
            tally("exact"), declared, "declared_instances", "instance"),
        "exact_supported_cited_rate": measure(
            tally("exact_cited"), declared, "declared_instances", "instance"),
        "clean_composition_rate": measure(
            sum(1 for record in instances if not record["gaps"]),
            declared, "declared_instances", "instance"),
        "unresolved_outcome_share": measure(
            len(unresolved), declared, "declared_instances", "instance"),
    }
    return {"route_id": observation["route_id"], "observation_digest": observation["digest"],
            "observation_path": observation["path"], "metrics": metrics,
            "intervals": intervals(metrics, profile["confidence"]),
            "gates": resolve_gates(profile["gates"], metrics),
            "unresolved": [{"instance_id": record["instance_id"], "status": record["status"],
                            "reason": record["reason"]} for record in unresolved],
            "instances": instances}


def wilson(successes, denominator, confidence):
    """Wilson score interval, stable at 0/n and n/n where a normal copy is not."""
    z = statistics.NormalDist().inv_cdf(1.0 - (1.0 - confidence) / 2.0)
    n, k = float(denominator), float(successes)
    centre = (k + z * z / 2.0) / (n + z * z)
    spread = z * math.sqrt((k * (n - k)) / n + z * z / 4.0) / (n + z * z)
    return [round(max(0.0, centre - spread), RATE_PRECISION),
            round(min(1.0, centre + spread), RATE_PRECISION)]


def intervals(metrics, confidence):
    """Descriptive intervals over instance-level rates only, or none at all."""
    if confidence is None:
        return {"confidence": None, "rates": {},
                "note": "no confidence level predeclared; rates are point estimates"}
    rates = {}
    for name, metric in metrics.items():
        successes, denominator = metric["successes"], metric["denominator"]
        if metric["unit"] == "candidate":
            rates[name] = {"interval": None, "why": CLUSTERING_NOTE}
        elif not denominator:
            rates[name] = {"interval": None, "why": "declared denominator is empty"}
        else:
            rates[name] = {"interval": wilson(successes, denominator, confidence)}
    return {"confidence": confidence, "rates": rates,
            "note": "descriptive intervals over instance-level rates on a small split"}


def resolve_gates(gates, metrics):
    """Compare predeclared thresholds with the published rates.

    A metric with no applicable value leaves its gate `indeterminate`, never a
    pass: a vacuous denominator is not evidence a threshold was met.
    """
    resolved = []
    for gate in gates:
        metric = metrics[gate["metric"]]
        entry = dict(gate, observed=metric["value"], numerator=metric["successes"],
                     denominator=metric["denominator"])
        value = metric["value"]
        if value is None:
            entry["status"] = "indeterminate"
            entry["why"] = (f"{gate['metric']} has no applicable value over "
                           f"{entry['denominator']} {gate['denominator']}")
        elif (value >= gate["threshold"]) if gate["op"] == ">=" else (value <= gate["threshold"]):
            entry["status"] = "pass"
        else:
            entry["status"] = "fail"
            entry["why"] = (f"{gate['metric']} = {value} ({entry['numerator']}/"
                           f"{entry['denominator']} {metric['unit']}s) does not satisfy "
                           f"{gate['op']} {gate['threshold']}")
        resolved.append(entry)
    return resolved


def build_report(profile, labels, observations, stamp):
    """Score every declared route and assemble the provenance-pinned report."""
    routes = {}
    for observation in observations:
        if observation["route_id"] in routes:
            refuse("coverage", f"route {observation['route_id']!r} supplied twice")
        routes[observation["route_id"]] = score_route(profile, labels["instances"], observation)
    coverage(set(profile["routes"]), set(routes), "the supplied route observations")
    ordered = {route_id: routes[route_id] for route_id in profile["routes"]}

    def verdict(route):
        statuses = {gate["status"] for gate in route["gates"]}
        return ("fail" if "fail" in statuses
                else "indeterminate" if "indeterminate" in statuses
                else "pass")

    verdicts = {route_id: verdict(route) for route_id, route in ordered.items()}
    overall = ("fail" if "fail" in verdicts.values()
               else "indeterminate" if "indeterminate" in verdicts.values()
               else "pass")
    return {
        "schema": REPORT_SCHEMA, "scorer_version": SCORER_VERSION, "generated_utc": stamp,
        "profile": {"profile_id": profile["profile_id"], "digest": profile["digest"],
                    "split_id": profile["split_id"], "instances": profile["instances"],
                    "routes": profile["routes"], "gates": profile["gates"],
                    "notes": profile["notes"]},
        "binding": {"label_digest": profile["label_digest"],
                    "label_instance_count": profile["label_instance_count"],
                    "model_ids": profile["model_ids"], "corpus_ids": profile["corpus_ids"]},
        "inputs": [{"role": "profile", "digest": profile["digest"]},
                   {"role": "labels", "digest": labels["digest"]}]
                  + [{"role": "observation", "digest": observation["digest"]}
                     for observation in observations],
        "evidence": {"class": profile["evidence_class"],
                     "note": EVIDENCE_NOTES[profile["evidence_class"]],
                     "live_evaluation": False, "acceptance_credit": False,
                     "signoff": "not issued here; a held-out signoff is a separate human record"},
        "qualification": {"status": overall, "routes": verdicts},
        "routes": ordered,
    }


def parse_arguments(argv):
    parser = argparse.ArgumentParser(
        description="Score predeclared held-out evaluation offline: no provider call, no route "
                    "execution. Refuses rather than inferring a denominator, a binding or a gate.")
    parser.add_argument("--profile", help="predeclared gate/denominator profile JSON")
    parser.add_argument("--labels", help="label set JSON, pinned to the profile by digest")
    parser.add_argument("--observation", action="append", default=[], metavar="PATH",
                        help="one route's produced sets; repeat per route")
    parser.add_argument("--out", help="write the JSON report here (e.g. bench/out/t17.json)")
    parser.add_argument("--stamp",
                        help="fix generated_utc (YYYY-MM-DDTHH:MM:SSZ) for reproducibility")
    parser.add_argument("--print-digest", metavar="FILE",
                        help="print the canonical digest of FILE and stop; use it to seal labels")
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_arguments(sys.argv[1:] if argv is None else argv)
    try:
        if args.print_digest:
            digest = canonical_digest(read_document(args.print_digest, "input"))
            sys.stdout.write(f"sha256:{digest}\n")
            return 0
        if not args.profile or not args.labels:
            refuse("input", "--profile and --labels are required for scoring")
        if not args.observation:
            refuse("input", "at least one --observation is required")
        stamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        if args.stamp:
            try:
                datetime.strptime(args.stamp, "%Y-%m-%dT%H:%M:%SZ")
            except ValueError as error:
                refuse("input", f"--stamp must be UTC as YYYY-MM-DDTHH:MM:SSZ: {error}")
            stamp = args.stamp
        profile = load_profile(args.profile)
        # Route inputs are validated before the label file is opened, so nothing
        # on the route path can reach label bytes.
        observations = [load_observation(path, profile) for path in args.observation]
        labels = load_labels(args.labels, profile)
        report = build_report(profile, labels, observations, stamp)
        payload = json.dumps(report, ensure_ascii=False, indent=2, sort_keys=True, allow_nan=False)
        if args.out:
            with open(args.out, "w", encoding="utf-8") as handle:
                handle.write(payload + "\n")
        sys.stdout.write(payload + "\n")
        return 0 if report["qualification"]["status"] == "pass" else 1
    except (Refusal, OSError) as error:
        if isinstance(error, Refusal):
            sys.stderr.write(f"refused ({error.code}): {error.detail}\n")
        else:
            sys.stderr.write(f"refused (output): {error}\n")
        return 2


if __name__ == "__main__":
    sys.exit(main())
