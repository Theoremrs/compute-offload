#!/usr/bin/env python3
"""CO-POLY-02 non-Rust value host: the Python half of the cross-language fixture.

`tests/polyglot_values.rs` starts this driver as a subprocess, writes one JSON request
on stdin and reads one JSON response on stdout. Standard library only (`json`,
`fractions`, `sys`): no installs, no network, no clock, no file reads, and nothing
shared with the Rust crate - `fractions.Fraction` here, the declared `i128` rational
domain there.

This host is not a second model of the numerical profile: the declared bounds, the
exact-text spelling and every expectation live in the Rust fixture, which sends what
this driver needs as data, and the declarations it receives are already admitted text,
so `Fraction(text)` reproduces the profile's grammar without re-stating its rules. It
owns what the Rust side cannot supply - an independent check of the values (`oracle`,
which also names what an IEEE-754 double would rename a large integer to, the loss a
generic JSON number takes), a literal audit of the core's wire text (`numbers`), and
the result-contract bytes rendered from this host's own arithmetic (`envelopes`).

Standalone (the Rust test is the normal caller); exit 1 with one `host_error` line on a
host defect: `python3 -B tests/polyglot_value_host.py < request.json > response.json`
"""

import json
import sys
from fractions import Fraction

PROTOCOL = "co-poly-02-v1"
RUN = {"add": lambda a, b: a + b, "subtract": lambda a, b: a - b,
       "multiply": lambda a, b: a * b, "divide": lambda a, b: a / b}


class Literal:
    """A JSON number token, kept as the exact text this host received it in."""

    __slots__ = ("text",)

    def __init__(self, text):
        self.text = text


def decode(text):
    """Parse core wire text, keeping every number token as the text it arrived in."""
    return json.loads(text, parse_int=Literal, parse_float=Literal)


def unwrap(value):
    """A number token as a Python int, which is exact, so nothing here is rounded."""
    return int(value.text) if isinstance(value, Literal) else value


def numbers(value, path="", found=None):
    """Every number token in a decoded document, with its location."""
    found = [] if found is None else found
    if isinstance(value, Literal):
        found.append({"path": path, "literal": value.text})
    elif isinstance(value, (dict, list)):
        children = value.items() if isinstance(value, dict) else enumerate(value)
        for key, item in children:
            numbers(item, f"{path}/{key}", found)
    return found


def double(text):
    """What an IEEE-754 double would rename this integer to, or None if it names it exactly."""
    integer = int(text) if text.lstrip("-").isdigit() else None
    as_double = float(integer) if integer is not None else 0.0
    return None if integer is None or int(as_double) == integer else repr(as_double)


def report(emitted, value):
    """The properties a bounded report owes whoever produced it: it recovers the exact
    value with its residual, carries the declared digit count, and its residual stays
    within half a unit. These test the value, not one implementation's rounding rule."""
    scale = unwrap(emitted["scale"])
    decimal, residual = Fraction(emitted["decimal"]), Fraction(emitted["residual"])
    spelled = emitted["decimal"]
    return {"scale": scale, "decimal": spelled,
            "recovers_exact": decimal + residual == value,
            "digits_declared": len(spelled.partition(".")[2]) == (scale if "." in spelled else 0),
            "within_half_unit": abs(residual) <= Fraction(1, 2 * 10**scale)}


def oracle(case):
    """This host's own arithmetic for one declaration, beside what the core reported."""
    declaration = case["declaration"]
    operands = [declaration[side]["value"] for side in ("lhs", "rhs")]
    if not all(isinstance(text, str) for text in operands):
        raise ValueError(f"an operand arrived as {operands!r}, not admitted exact text")
    value = RUN[declaration["operation"]](Fraction(operands[0]), Fraction(operands[1]))
    core = decode(case["core_result"])  # status, exact and the report are JSON strings here
    return {"id": case["id"], "status": core.get("status"),
            "exact": str(value),  # Fraction reduces, to a positive denominator
            "core_exact": core.get("exact"),
            "report": report(core["reported"], value) if core.get("reported") else None,
            "numbers": numbers(core), "double": double(str(value))}


def amount(spec, texts):
    if "number" in spec:
        return int(spec["number"])  # a generic JSON number, written as a bare token on purpose
    if "text" in spec:
        return spec["text"]
    return texts[(spec["case"], spec["slot"])]  # this host computed it, not copied from the core


def envelope(contract, authored, texts):
    rows = []
    for row in authored["rows"]:
        cells = {"amount": amount(row["amount"], texts)}
        for field in ("note", "flag"):
            if field in row:
                cells[field] = row[field]  # an explicit null stays null; an absent key stays absent
        rows.append(cells)
    fields = {key: value for key, value in contract.items() if key != "coverage_scope"}
    return dict(fields, invocation=authored["invocation"],
                outcome={"status": "complete", "value": rows}, quality=[],
                coverage={"scope": contract["coverage_scope"], "evaluated": len(rows),
                          "total": len(rows), "omissions": []},
                lineage=[{"row": f"row-{index + 1}", "pointer": f"/{index}",
                          "parents": [], "sources": []} for index in range(len(rows))])


def build_response(request):
    if request.get("protocol") != PROTOCOL:
        raise ValueError(f"unexpected protocol {request.get('protocol')!r}")
    checked = [oracle(case) for case in request["cases"]]
    texts = {(case["id"], "exact"): case["exact"] for case in checked if case["status"] == "evaluated"}
    return {"protocol": PROTOCOL, "oracle": checked,
            "envelopes": [{"id": authored["id"],
                            "bytes": json.dumps(envelope(request["contract"], authored, texts),
                                                ensure_ascii=False)}
                           for authored in request["envelopes"]]}


def main():
    try:
        payload, code = build_response(json.loads(sys.stdin.buffer.read().decode("utf-8"))), 0
    except Exception as error:  # a host defect must be visible, not silent
        payload, code = {"protocol": PROTOCOL, "host_error": f"{type(error).__name__}: {error}"}, 1
    sys.stdout.buffer.write(json.dumps(payload, ensure_ascii=False).encode("utf-8") + b"\n")
    sys.stdout.buffer.flush()
    return code


if __name__ == "__main__":
    sys.exit(main())