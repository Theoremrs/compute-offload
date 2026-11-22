"""Exercise the locked engine through its real process and synthetic host inference."""

import json
import select
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from pathlib import Path

WORKER = Path(__file__).with_name("worker.py")
ROWS = [
    {"id": "first", "text": "alpha-keep"},
    {"id": "second", "text": "beta-drop"},
    {"id": "third", "text": "gamma-drop"},
    {"id": "fourth", "text": "delta-keep"},
]


def receive(stream, timeout=30):
    if not select.select([stream], [], [], timeout)[0]:
        raise TimeoutError("Palimpzest worker produced no protocol frame")
    return json.loads(stream.readline())


def send(stream, frame):
    print(json.dumps(frame), file=stream, flush=True)


def label(frame, bad_content=None):
    model = frame["request"]["model"]
    user = frame["request"]["messages"][-1]["content"]
    keep = any(marker in user for marker in ("alpha-keep", "delta-keep"))
    if model == "inverted":
        keep = not keep
    boolean = str(keep).upper()
    return {
        "id": frame["id"],
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [
            {
                "index": 0,
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": bad_content
                    or f"Consider both TRUE and FALSE.\nANSWER: {boolean}\n---",
                },
            }
        ],
        "usage": {"prompt_tokens": 16, "completion_tokens": 4, "total_tokens": 20},
    }


class PalimpzestWorkerTest(unittest.TestCase):
    def run_worker(self, *, failure=None):
        calls = []
        with (
            tempfile.TemporaryFile(mode="w+") as diagnostics,
            subprocess.Popen(
                [sys.executable, "-B", WORKER],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=diagnostics,
                text=True,
            ) as process,
        ):
            try:
                hello = receive(process.stdout)
                self.assertEqual(hello["backend"], "palimpzest")
                self.assertEqual(hello["library_version"], "1.5.3")
                self.assertEqual(hello["operators"], ["semantic_filter"])
                send(
                    process.stdin,
                    {
                        "type": "run",
                        "protocol": 1,
                        "invocation": "fixture",
                        "operator": "semantic_filter",
                        "predicate": "Keep rows whose source text ends with keep.",
                        "rows": ROWS,
                        "models": ["accurate", "inverted", "judge"],
                    },
                )
                while True:
                    # The engine imports its locked dependencies before
                    # the first callback. Keep subsequent frame waits short.
                    frame = receive(process.stdout, timeout=30 if calls else 90)
                    if frame["type"] != "infer":
                        self.assertEqual(frame["invocation"], "fixture")
                        self.assertEqual(process.wait(timeout=10), 0)
                        return frame, calls
                    calls.append((frame["purpose"], frame["request"]["model"]))
                    outage = failure == "outage"
                    bad_content = (
                        "It could be true or false." if failure == "malformed" else None
                    )
                    send(
                        process.stdin,
                        {
                            "type": "inference_result",
                            "id": frame["id"],
                            "response": None if outage else label(frame, bad_content),
                            "error": "simulated outage" if outage else None,
                        },
                    )
            finally:
                if process.poll() is None:
                    process.kill()

    def test_abacus_samples_competing_routes_and_executes_selected_plan(self):
        result, calls = self.run_worker()
        self.assertEqual(result["type"], "result", result)
        self.assertEqual(result["kept_ids"], ["first", "fourth"])
        details = result["details"]
        self.assertEqual(details["selected_model"], "accurate")
        self.assertEqual(details["optimization_mode"], "sampled")
        self.assertEqual(details["optimization_input_ids"], ["first", "third"])
        self.assertTrue(details["judge_independent_of_candidates"])
        self.assertEqual(details["evaluated_rows"], 4)
        measured = {
            route["model"]: route["judge_agreement"]
            for route in details["sampled_routes"]
        }
        self.assertEqual(measured, {"accurate": 1.0, "inverted": 0.0})
        self.assertEqual(
            Counter(calls),
            {
                ("optimizer_sampling", "accurate"): 2,
                ("optimizer_sampling", "inverted"): 2,
                ("judge", "judge"): 2,
                ("semantic_work", "accurate"): 4,
            },
        )

    def test_engine_does_not_return_false_for_provider_failures(self):
        for failure in ("outage", "malformed"):
            with self.subTest(failure=failure):
                result, calls = self.run_worker(failure=failure)
                self.assertEqual(result["type"], "failed", result)
                self.assertNotIn("kept_ids", result)
                self.assertEqual(len(calls), 1)


if __name__ == "__main__":
    unittest.main()
