"""Process tests for the pinned ProbLog conjunction adapter.

Run from the repository root with the locked environment's interpreter:

    UV_PROJECT_ENVIRONMENT=/absolute/path/problog-env \
      uv sync --locked --project workers/problog
    /absolute/path/problog-env/bin/python -B -m unittest discover -s workers/problog

Each case starts one worker process, hands it one request frame and reads one
response frame back, which is the exchange the Rust host performs. Refusals are
expected outcomes: the adapter's value is that a model it cannot carry comes back
typed and exit-clean rather than as a number.
"""

import json
import struct
import subprocess
import sys
import unittest
from pathlib import Path

WORKER = Path(__file__).resolve().with_name("worker.py")
PROTOCOL = "compute-offload.problog-conjunction/v1"


def bits(value):
    return struct.pack(">d", value).hex()


def call(frame):
    """One frame in, exactly one frame out, clean exit."""
    process = subprocess.run(
        [sys.executable, "-I", "-B", str(WORKER)],
        input=(json.dumps(frame) + "\n").encode(),
        capture_output=True,
        timeout=120,
    )
    lines = process.stdout.decode().splitlines()
    if process.returncode != 0:
        raise AssertionError("exit %s: %s" % (process.returncode, process.stderr.decode()[-1500:]))
    assert len(lines) == 1, lines
    reply = json.loads(lines[0])
    assert reply["protocol"] == PROTOCOL, reply
    return reply


def assess(program, priors, assignments):
    return call(
        {
            "protocol": PROTOCOL,
            "program": program,
            "latents": [repr(prior) for prior in priors],
            "assignments": assignments,
        }
    )


class FixtureTest(unittest.TestCase):
    def test_one_shared_latent_over_two_propositions_is_the_prior_itself(self):
        reply = assess(
            "0.9::c0.\np0 :- c0.\np1 :- c0.\nq :- p0,p1.\nquery(q).\n", [0.9], [0, 0]
        )
        self.assertEqual(reply["status"], "ok", reply)
        self.assertEqual(reply["probability_bits"], bits(0.9))
        self.assertEqual(reply["latents"], 1)
        self.assertEqual(reply["sdd_variables"], 1)

    def test_explicit_independence_multiplies(self):
        reply = assess(
            "0.9::c0.\n0.9::c1.\np0 :- c0.\np1 :- c1.\nq :- p0,p1.\nquery(q).\n",
            [0.9, 0.9],
            [0, 1],
        )
        self.assertEqual(reply["status"], "ok", reply)
        self.assertEqual(reply["probability_bits"], bits(0.9 * 0.9))
        self.assertEqual(reply["latents"], 2)

    def test_independence_across_sources_multiplies_when_declared(self):
        reply = assess(
            "0.9::c0.\n0.8::c1.\np0 :- c0.\np1 :- c1.\nq :- p0,p1.\nquery(q).\n",
            [0.9, 0.8],
            [0, 1],
        )
        self.assertEqual(reply["status"], "ok", reply)
        self.assertEqual(reply["probability_bits"], bits(0.9 * 0.8))

    def test_a_repeated_fact_is_not_a_second_observation(self):
        # The host emits one fact per admitted latent, so a repeat of a key
        # cannot reach ProbLog as another weighted fact: a frame whose text
        # states a latent twice for one declared latent is refused, not
        # multiplied.
        reply = assess("0.9::c0.\n0.9::c0.\np0 :- c0.\nq :- p0.\nquery(q).\n", [0.9], [0])
        self.assertEqual(reply["status"], "indeterminate", reply)
        self.assertNotIn("probability", reply)


class RefusalTest(unittest.TestCase):
    def test_a_prior_the_backend_cannot_read_is_refused_not_underflowed(self):
        reply = assess("1e-300::c0.\np0 :- c0.\nq :- p0.\nquery(q).\n", [1e-300], [0])
        self.assertEqual(reply["status"], "indeterminate", reply)
        self.assertIn("admitted priors", reply["detail"], reply)
        self.assertNotIn("probability", reply)

    def test_program_and_declared_shape_must_agree(self):
        cases = [
            ("0.9::c0.\np0 :- c1.\nq :- p0.\nquery(q).\n", [0.9], [0]),
            ("0.9::c0.\np0 :- c0.\nq :- p0,p0.\nquery(q).\n", [0.9], [0]),
            ("0.9::heads.\nquery(heads).\n", [0.9], [0]),
            ("0.9::c0.\np0 :- c0.\nq :- p0.\nquery(q).\n", [0.8], [0]),
            ("0.9::c0.\np0 :- c0.\nq :- p0.\n", [0.9], [0]),
        ]
        for program, priors, assignments in cases:
            reply = assess(program, priors, assignments)
            self.assertEqual(reply["status"], "indeterminate", program)
            self.assertNotIn("probability", reply)

    def test_a_compiler_field_on_the_wire_is_refused_not_used(self):
        # There is no compiler-selection surface: an extra key is a malformed
        # request, so a caller cannot ask for ddnnf, nnf or kbest.
        for compiler in ("ddnnf", "sdd", "kbest"):
            reply = call(
                {
                    "protocol": PROTOCOL,
                    "compiler": compiler,
                    "program": "0.9::c0.\np0 :- c0.\nq :- p0.\nquery(q).\n",
                    "latents": ["0.9"],
                    "assignments": [0],
                }
            )
            self.assertEqual(reply["status"], "indeterminate", reply)
            self.assertIn("takes protocol", reply["detail"], reply)

    def test_bad_frames_and_an_unknown_protocol_are_typed_and_exit_clean(self):
        cases = [
            b'{"protocol":"x"}' + b"x" * 2_000_000 + b"\n",
            b'{"protocol":"' + PROTOCOL.encode() + b'"}',
            b"",
            b"not json\n",
            b"[]\n",
        ]
        for payload in cases:
            process = subprocess.run(
                [sys.executable, "-I", "-B", str(WORKER)],
                input=payload,
                capture_output=True,
                timeout=120,
            )
            self.assertEqual(process.returncode, 0, payload[:32])
            lines = process.stdout.decode().splitlines()
            self.assertEqual(len(lines), 1, payload[:32])
            reply = json.loads(lines[0])
            self.assertIn(reply["status"], ("indeterminate", "unavailable"), reply)
            self.assertNotIn("probability", reply)

    def test_a_representable_prior_below_the_emitted_floor_still_round_trips(self):
        # The refusal boundary is the backend's numeral read, not a rounding of
        # the admitted value: 1e-15 is read back exactly and is therefore
        # accepted, while 1e-16 is not.
        for prior, expected in ((1e-15, "ok"), (1e-16, "indeterminate")):
            reply = assess("%r::c0.\np0 :- c0.\nq :- p0.\nquery(q).\n" % prior, [prior], [0])
            self.assertEqual(reply["status"], expected, (prior, reply))


if __name__ == "__main__":
    unittest.main()
