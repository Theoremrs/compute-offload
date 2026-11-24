#!/usr/bin/env python3
"""CO-MIG-04 fixture-contract slice: portable domain packs over the public stdio MCP protocol.

Drives two synthetic domain packs (examples/domain_packs/*/pack.json) through ONE
already-built offload-mcp binary in a single stdio session, and verifies that the
same unmodified core answers both domains through neutral MCP calls only:

  * typed envelope of every route_operation result (facts, receipt_digest,
    evidence, omissions, token_accounting, residual_instruction);
  * evidence/coverage/unknowns exactly as the protocol makes them available:
    per-fact evidence class parallel to the fact lines, recorded quality, reopen
    handles for omitted facts, `unresolved` for refused work, no `cov=` claim on
    producers that recorded no coverage, no `rendered_prompt` on the legacy path;
  * domain neutrality: each pack's own words appear in its fact payload and
    never in any core-authored string (residual instruction, evidence classes,
    omission reasons, accounting, tool/server names);
  * one ledger tap row per routed call, digest-locked to the calls themselves.

It measures no workload quality and claims nothing about any provider or model.
Stdlib only; no installs. Usage:

    python3 examples/domain_packs/run_domain_packs.py [path/to/offload-mcp]

Binary resolution: first argument, else $OFFLOAD_MCP_BIN, else
<repo>/target/debug/offload-mcp, else <repo>/target/release/offload-mcp. If none
exists the driver reports it unavailable (exit 2) rather than building.
Exit 0 = contract held; 1 = a contract check failed; 2 = binary unavailable.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent
EVIDENCE_CLASSES = {
    "exact_computation",
    "structural_validation",
    "solver_result",
    "source_assertion",
    "semantic_judgment",
    "model_hypothesis",
    "unresolved",
}
# The counted prompt annotates each raw line as `label: value [class]`, with an
# optional `(q=..[, cov=..])` claim qualifier.
ANNOTATION_RE = re.compile(r"^\(q=(?P<quality>[0-9.]+)(?:, cov=(?P<cov>[a-z_]+))?\)$")
DIGEST_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
TOOL_TIMEOUT_SECONDS = 30

failures = []


def check(condition, message):
    if not condition:
        failures.append(message)
    return bool(condition)


def resolve_binary(argv):
    candidates = []
    if argv:
        candidates.append(Path(argv[0]))
    if os.environ.get("OFFLOAD_MCP_BIN"):
        candidates.append(Path(os.environ["OFFLOAD_MCP_BIN"]))
    candidates.append(REPO_ROOT / "target" / "debug" / "offload-mcp")
    candidates.append(REPO_ROOT / "target" / "release" / "offload-mcp")
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def load_pack(pack_file):
    pack = json.loads(pack_file.read_text(encoding="utf-8"))
    for call in pack["calls"]:
        arguments = dict(call["params"]["arguments"])
        for wire, definition, key in (
            ("operations", "definitions", "operations_from"),
            ("snapshot", "definitions", "snapshot_from"),
        ):
            if key in arguments:
                arguments[wire] = pack[definition][arguments.pop(key)]
        call["arguments"] = arguments
        call["operation_ids"] = {op["operation_id"] for op in arguments["operations"]}
        call["kinds"] = sorted(op["kind"] for op in arguments["operations"])
    return pack


def run_session(binary, packs):
    """One process, one stdio session, every pack. Returns responses by request id."""
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2024-11-05", "capabilities": {}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    call_index = []  # (pack, call, request id) in send order
    next_id = 10
    for pack in packs:
        for call in pack["calls"]:
            requests.append({"jsonrpc": "2.0", "id": next_id, "method": "tools/call",
                             "params": {"name": call["params"]["name"],
                                        "arguments": call["arguments"]}})
            call_index.append((pack, call, next_id))
            next_id += 1
    ledger_id = next_id
    requests.append({"jsonrpc": "2.0", "id": ledger_id, "method": "tools/call",
                     "params": {"name": "route_ledger", "arguments": {}}})

    stdin = "\n".join(json.dumps(request) for request in requests) + "\n"
    try:
        proc = subprocess.run([str(binary)], input=stdin, capture_output=True,
                              text=True, timeout=TOOL_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        check(False, f"offload-mcp did not finish the scripted session within {TOOL_TIMEOUT_SECONDS}s")
        return {}, call_index, ledger_id
    check(proc.returncode == 0, f"offload-mcp exited {proc.returncode}: {proc.stderr[:400]}")
    responses = {}
    for line in proc.stdout.splitlines():
        if line.strip():
            response = json.loads(line)
            responses[response["id"]] = response
    return responses, call_index, ledger_id


def verify_handshake(responses):
    init = responses[1]["result"]
    check(init["serverInfo"]["name"] == "compute-offload", "serverInfo.name changed")
    check(isinstance(init["protocolVersion"], str), "protocolVersion not a string")
    tools = [tool["name"] for tool in responses[2]["result"]["tools"]]
    for required in ("route_operation", "route_ledger", "plan", "execute_plan"):
        check(required in tools, f"public tool '{required}' missing from tools/list")
    return tools


def core_authored_text(packet):
    """Everything in a route_operation result that the core authored, never payload."""
    bits = [packet["residual_instruction"]]
    bits.extend(entry["evidence"] for entry in packet["evidence"])
    bits.extend(omission["evidence"] for omission in packet["omissions"])
    bits.extend(omission["reason"] for omission in packet["omissions"])
    bits.append(json.dumps(packet["token_accounting"], sort_keys=True))
    return "\n".join(bits).lower()


def parse_facts(packet, call, label):
    """The raw fact lines and the typed evidence entry parallel to each one.

    `facts` is the v0 one-line-per-fact block: `label: value`, where `label` is
    the producing operation. A relation-valued producer contributes several
    lines under the same label, so `evidence` runs one entry per line, not per
    operation.
    """
    lines = packet["facts"].split("\n") if packet["facts"] else []
    entries = packet["evidence"]
    check(isinstance(packet["facts"], str), f"{label}: facts not a one-per-line string")
    check(len(entries) == len(lines),
          f"{label}: evidence not parallel to fact lines ({len(entries)} entries vs {len(lines)} lines)")
    facts = []
    for index, line in enumerate(lines):
        head, sep, value = line.partition(": ")
        check(sep == ": " and value, f"{label}: fact line not 'label: value': {line[:120]}")
        if index >= len(entries):
            continue
        entry = entries[index]
        check(entry["label"] == head, f"{label}: evidence entry not parallel to its line: {entry['label']} vs {head}")
        check(head in call["operation_ids"], f"{label}: fact label not a declared operation: {head}")
        check(entry["producer"] in call["operation_ids"],
              f"{label}: producer not a declared operation: {entry['producer']}")
        check(entry["evidence"] in EVIDENCE_CLASSES,
              f"{label}: unknown evidence class '{entry['evidence']}'")
        quality = entry.get("quality")
        check(quality is None or (isinstance(quality, (int, float)) and 0.0 <= quality <= 1.0),
              f"{label}: quality not null or in [0,1] for '{entry['label']}'")
        facts.append({"line": line, "label": head, "entry": entry})
    return lines, facts


def verify_render(packet, facts, label):
    """The counted prompt is the annotated form of exactly the facts kept.

    Annotations are the protocol's evidence/coverage disclosure: `[class]` on
    every line, plus `(q=..)` on a non-exact claim and `cov=` only when its
    producer recorded coverage. The default CPU arms record none, so no line may
    claim any.
    """
    render_lines = packet["rendered_prompt"].split("\n")
    for fact in facts:
        entry, quality = fact["entry"], fact["entry"].get("quality")
        expected = f"{fact['line']} [{entry['evidence']}]"
        rendered = next((line for line in render_lines if line.startswith(expected)), None)
        check(rendered is not None,
              f"{label}: kept fact not rendered with its evidence class: {fact['line'][:120]}")
        if rendered is None:
            continue
        annotation = rendered[len(expected):]
        if entry["evidence"] == "exact_computation":
            check(annotation == "",
                  f"{label}: exact fact carries an annotation its producer never recorded: {annotation[:80]}")
        else:
            ann = ANNOTATION_RE.match(annotation)
            check(ann is not None,
                  f"{label}: non-exact fact without a (q=...) annotation: {rendered[:160]}")
            if ann:
                check(quality is not None and abs(float(ann.group("quality")) - quality) < 0.005,
                      f"{label}: line quality annotation disagrees with the evidence entry")
                check(ann.group("cov") is None,
                      f"{label}: coverage claimed on a fact whose producer recorded none")
    # Omissions are disclosed in the counted text, not silently dropped.
    summary = (f"({len(facts)} of {packet['total_available']} facts shown; "
               f"{len(packet['omissions'])} omitted, reopenable by handle)")
    if packet["truncated"]:
        check(summary in render_lines, f"{label}: truncated render without its omission disclosure line")
        for omission in packet["omissions"]:
            check(not any(line.startswith(f"{omission['label']}: ") for line in render_lines),
                  f"{label}: omitted fact {omission['label']} still rendered")
    else:
        check("omitted" not in packet["rendered_prompt"],
              f"{label}: untruncated render claims omissions")
    check(packet["rendered_prompt"].endswith(packet["residual_instruction"]),
          f"{label}: counted render does not carry the residual instruction it reports")


def verify_residual_classes(packet, facts, label):
    """The core-authored residual names exactly the classes the kept facts carry."""
    residual = packet["residual_instruction"]
    kept = {fact["entry"]["evidence"] for fact in facts}
    prefix = "Facts are labeled by evidence class: "
    if residual.startswith(prefix):
        listed = residual[len(prefix):].split(".", 1)[0].strip()
        named = set(listed.split(", ")) - {""}
        check(named == kept, f"{label}: residual names {sorted(named)} but facts carry {sorted(kept)}")
        if not kept:
            check("No facts were supplied." in residual,
                  f"{label}: empty routing did not disclose that no facts were supplied")
        if packet["omissions"]:
            check("Omitted facts keep producer handles" in residual,
                  f"{label}: omissions present without the residual's reopen disclosure")
    else:
        check(residual.startswith("The facts above are exact over their inputs.")
              and kept == {"exact_computation"} and not packet["omissions"],
              f"{label}: residual claims all-exact for material that is not: {residual[:120]}")


def verify_route_result(pack, call, result, tools):
    label = f"{pack['pack_id']}/{call['call_id']}"
    check(result.get("isError") is False, f"{label}: isError not false")
    content = result.get("content")
    packet = result.get("structuredContent")
    check(isinstance(content, list) and content and content[0]["type"] == "text",
          f"{label}: missing text content block")
    check(isinstance(packet, dict), f"{label}: missing structuredContent")
    if not isinstance(packet, dict):
        return None
    check(isinstance(content, list) and content
          and content[0].get("text") == json.dumps(packet, separators=(",", ":")),
          f"{label}: text block is not the structured result it reports")
    required_keys = {
        "facts", "receipt_digest", "residual_instruction",
        "injected_token_estimate", "token_accounting", "truncated",
        "total_available", "evidence", "omissions",
    }
    missing = required_keys - set(packet)
    check(not missing, f"{label}: structuredContent missing {sorted(missing)}")
    check(DIGEST_RE.match(packet["receipt_digest"]),
          f"{label}: receipt_digest not a sha256 hex digest")

    lines, facts = parse_facts(packet, call, label)
    if "rendered_prompt" in packet:
        verify_render(packet, facts, label)

    # Unknowns as available: refused work stays typed, omissions stay reopenable.
    for omission in packet["omissions"]:
        check(set(omission) >= {"label", "producer", "path", "evidence", "reason"},
              f"{label}: omission without reopen handle: {omission}")
        check(omission["evidence"] in EVIDENCE_CLASSES and omission["label"] in call["operation_ids"],
              f"{label}: omission handle not typed against a declared operation")
        check(isinstance(omission["producer"], str) and isinstance(omission["path"], str),
              f"{label}: omission handle without a producer/path pointer")
        check(isinstance(omission["reason"], str) and omission["reason"],
              f"{label}: omission without a reason")
    check(packet["truncated"] == bool(packet["omissions"]),
          f"{label}: truncated flag disagrees with the omission list")
    check(packet["total_available"] == len(lines) + len(packet["omissions"]),
          f"{label}: total_available not facts+omissions")
    verify_residual_classes(packet, facts, label)

    obs = {"packet": packet, "lines": lines, "facts": facts, "label": label,
           "call_id": call["call_id"], "reopen_of": call.get("reopen_of")}

    # Token accounting: legacy never claims a fit; strict paths disclose their basis.
    accounting = packet["token_accounting"]
    basis = accounting.get("basis", {}).get("basis")
    fit = accounting.get("fit", {}).get("fit")
    check(basis in ("heuristic", "conservative", "exact"), f"{label}: unknown pack basis {basis}")
    check(fit in ("verified", "needs_more_budget", "unverified"), f"{label}: unknown fit {fit}")
    check(isinstance(packet["injected_token_estimate"], int) and packet["injected_token_estimate"] >= 0,
          f"{label}: injected_token_estimate not a non-negative integer")
    if basis == "heuristic":
        check(accounting["verified"] is False and fit == "unverified"
              and accounting["limit"] is None and accounting["render_tokens"] is None,
              f"{label}: legacy heuristic claimed a fit or a limit")
        check("rendered_prompt" not in packet,
              f"{label}: legacy path reported counted text it never measured")
    expectation = call.get("expect", {})
    if "truncated" in expectation:
        check(packet["truncated"] is expectation["truncated"],
              f"{label}: truncated {packet['truncated']} != expected {expectation['truncated']}")
    if "omissions" in expectation:
        check(len(packet["omissions"]) == expectation["omissions"],
              f"{label}: {len(packet['omissions'])} omissions != expected {expectation['omissions']}")
    if "min_facts" in expectation:
        check(len(lines) >= expectation["min_facts"],
              f"{label}: fewer than {expectation['min_facts']} facts kept")
    if "min_omissions" in expectation:
        check(len(packet["omissions"]) >= expectation["min_omissions"],
              f"{label}: fewer than {expectation['min_omissions']} omissions")
    if "rendered_prompt" in expectation:
        check(("rendered_prompt" in packet) is expectation["rendered_prompt"],
              f"{label}: rendered_prompt presence != expected {expectation['rendered_prompt']}")
    if expectation.get("fit"):
        check(fit == expectation["fit"], f"{label}: fit {fit} != expected {expectation['fit']}")
    else:
        check(fit == "unverified", f"{label}: unbounded call drew a fit verdict: {fit}")
    if fit == "verified":
        check(accounting["verified"] is True and accounting["attested"] is True,
              f"{label}: verified fit without attestation flags set")
        # One rule, one place: the verdict is drawn on the same counted text.
        bound = len(packet["rendered_prompt"].encode("utf-8")) + 1
        check(basis == "conservative" and accounting["basis"]["bytes_per_token"] == 1,
              f"{label}: verified fit on a basis that is not the declared byte bound")
        check(accounting["render_tokens"] == bound,
              f"{label}: render_tokens {accounting['render_tokens']} != byte bound {bound}")
        total = (accounting["header_tokens"] or 0) + accounting["reserved_output_tokens"] + bound
        check(accounting["total_request_tokens"] == total,
              f"{label}: total_request_tokens {accounting['total_request_tokens']} != {total}")
        check(total <= accounting["limit"],
              f"{label}: verified fit {total} over its limit {accounting['limit']}")

    classes = pack["expected_evidence_classes"]
    seen = {fact["entry"]["evidence"] for fact in facts}
    if packet["truncated"]:
        # A trimmed routing keeps only some facts, so it may legitimately show a
        # subset of the classes; the full routing pins the exact set.
        check(seen <= set(classes),
              f"{label}: evidence classes {sorted(seen)} outside declared {sorted(classes)}")
    else:
        check(sorted(seen) == sorted(classes),
              f"{label}: evidence classes {sorted(seen)} != declared {sorted(classes)}")
    return obs


def verify_neutrality(pack, observations, tools):
    core_text = "\n".join([core_authored_text(obs["packet"]) for obs in observations] + list(tools))
    payload_text = "\n".join("\n".join(obs["lines"]) for obs in observations).lower()
    for probe in pack["core_neutral_probes"]:
        check(probe.lower() not in core_text,
              f"{pack['pack_id']}: domain word '{probe}' leaked into core-authored text")
        check(probe.lower() in payload_text,
              f"{pack['pack_id']}: domain word '{probe}' never reached the fact payload "
              "(neutrality check would pass vacuously)")
    for probe in pack["fact_payload_probes"]:
        check(probe.lower() in payload_text, f"{pack['pack_id']}: payload probe '{probe}' missing from facts")


def verify_reopen_pair(pack_observations):
    """A call declaring `reopen_of` must omit only facts its sibling kept, byte-for-byte.

    The omission handle (label, producer, path) is the referent; the sibling full
    routing proves that referent is the exact typed fact that was dropped.
    (Pairing is declared, not inferred from receipt_digest: the digest covers
    measured latency, which legitimately differs between two runs.)
    """
    by_call = {obs["call_id"]: obs for obs in pack_observations}
    for obs in pack_observations:
        sibling_id = obs["reopen_of"]
        if not sibling_id:
            continue
        full = by_call.get(sibling_id)
        if not check(full is not None, f"{obs['label']}: reopen_of '{sibling_id}' has no response"):
            continue
        limited_packet, full_packet = obs["packet"], full["packet"]
        check(limited_packet["truncated"] is True and not full_packet["truncated"],
              f"{obs['label']}: reopen pair is not (truncated, full)")
        check(limited_packet["total_available"] == full_packet["total_available"],
              f"{obs['label']}: sibling routings disagree on total_available")
        full_lines = {fact["line"] for fact in full["facts"]}
        for line in obs["lines"]:
            check(line in full_lines,
                  f"{obs['label']}: kept fact not present in the sibling routing: {line[:120]}")
        for omission in limited_packet["omissions"]:
            matches = [fact for fact in full["facts"] if fact["label"] == omission["label"]]
            check(matches, f"{obs['label']}: omission handle '{omission['label']}' names no fact the sibling kept")
            check(all(match["entry"]["producer"] == omission["producer"]
                      and match["entry"]["evidence"] == omission["evidence"] for match in matches),
                  f"{obs['label']}: omission {omission['label']} not the sibling fact it names")
            check(isinstance(omission["path"], str),
                  f"{obs['label']}: omission path not a string handle")
        # kept and omitted partition the sibling's material
        kept_labels = {fact["label"] for fact in obs["facts"]}
        omitted_labels = {o["label"] for o in limited_packet["omissions"]}
        check(not kept_labels & omitted_labels,
              f"{obs['label']}: a label is both kept and omitted")
        check(kept_labels | omitted_labels == {f["label"] for f in full["facts"]},
              f"{obs['label']}: kept plus omitted does not reproduce the sibling routing")


def verify_ledger(responses, ledger_id, observations, routed_calls):
    result = responses[ledger_id]["result"]
    check(result.get("isError") is False, "route_ledger: isError not false")
    entries = result["structuredContent"]["entries"]
    check(len(entries) == len(routed_calls),
          f"route_ledger: {len(entries)} rows for {len(routed_calls)} routed calls")
    digests = {obs["packet"]["receipt_digest"] for obs in observations}
    surfaces = {call["arguments"]["caller_surface"] for _, call in routed_calls}
    kinds = {tuple(sorted(call["kinds"])) for _, call in routed_calls}
    for entry in entries:
        check(set(entry) >= {"operation_kinds", "cpu_ms", "injected_tokens",
                             "receipt_digest", "caller_surface", "accounting_basis"},
              f"route_ledger: row without the full tap shape: {sorted(entry)}")
        check(entry["receipt_digest"] in digests, "route_ledger: row digest matches no routed call")
        check(entry["caller_surface"] in surfaces, f"route_ledger: unexpected caller_surface {entry['caller_surface']}")
        check(tuple(sorted(entry["operation_kinds"])) in kinds,
              f"route_ledger: operation_kinds {entry['operation_kinds']} match no routed call")
        check(isinstance(entry["cpu_ms"], (int, float)) and isinstance(entry["injected_tokens"], int),
              "route_ledger: tap figures not typed")


def main():
    binary = resolve_binary(sys.argv[1:])
    if binary is None:
        print("offload-mcp unavailable: no built binary at the given path, $OFFLOAD_MCP_BIN, "
              f"{REPO_ROOT}/target/debug/offload-mcp or target/release/offload-mcp. "
              "This driver never builds; point it at an already-built binary.", file=sys.stderr)
        return 2

    packs = [load_pack(pack_file) for pack_file in sorted(HERE.glob("*/pack.json"))]
    check(len(packs) == 2, f"expected exactly two domain packs beside the driver, found {len(packs)}")

    responses, call_index, ledger_id = run_session(binary, packs)
    tools = verify_handshake(responses)

    observations, routed = [], []
    for pack, call, request_id in call_index:
        response = responses.get(request_id)
        check(response is not None, f"{pack['pack_id']}/{call['call_id']}: no response for request id")
        if response is None:
            continue
        if "error" in response:
            check(False, f"{pack['pack_id']}/{call['call_id']}: JSON-RPC error {response['error']}")
            continue
        obs = verify_route_result(pack, call, response["result"], tools)
        if obs:
            observations.append(obs)
        routed.append((pack, call))

    for pack in packs:
        pack_obs = [o for o in observations if o["label"].startswith(pack["pack_id"])]
        verify_neutrality(pack, pack_obs, tools)
        verify_reopen_pair(pack_obs)
    verify_ledger(responses, ledger_id, observations, routed)

    if failures:
        print(f"FAIL: {len(failures)} contract check(s) failed", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    routed_sum = ", ".join(f"{pack['pack_id']}/{call['call_id']}" for pack, call in routed)
    print(f"PASS: {len(packs)} domain packs, one unmodified offload-mcp "
          f"({binary}) in one stdio session: {routed_sum}.")
    print("Contract only: typed envelopes, evidence/coverage/unknowns as available, "
          "reopenable omissions, ledger taps, domain-neutral core wording. "
          "No workload quality or provider claims are measured here.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
