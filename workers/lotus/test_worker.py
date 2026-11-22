import unittest

from worker import execute, library_version


def completion(content, finish_reason="stop"):
    return {
        "choices": [
            {
                "message": {"role": "assistant", "content": content},
                "finish_reason": finish_reason,
            }
        ]
    }


def fragment(rows):
    return {
        "predicate": "The topic is {solar} funding.",
        "models": ["test-model"],
        "rows": rows,
    }


class LotusFilterTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        library_version()

    def test_filter_preserves_row_identity_and_mediates_every_prompt(self):
        rows = [
            {"id": "first", "text": "A grant for solar panels."},
            {"id": "second", "text": "A grant for solar panels."},
            {"id": "third", "text": "No grant for a wind farm."},
        ]
        answers = iter(["Answer: True", "true", "False"])
        calls = []

        def infer(request, purpose):
            self.assertEqual(purpose, "semantic_work")
            self.assertEqual(request["model"], "test-model")
            self.assertEqual(request["max_tokens"], 64)
            user = request["messages"][-1]["content"]
            self.assertIn("The topic is {solar} funding.", user)
            calls.append(user)
            return completion(next(answers))

        kept, details = execute(fragment(rows), infer)
        self.assertEqual(kept, ["first", "second"])
        self.assertEqual(len(calls), len(rows))
        self.assertIn(rows[2]["text"], calls[2])
        self.assertEqual(details["execution"], "lazy_frame")

    def test_no_rows_no_model_request(self):
        def unexpected(*_args):
            self.fail("LOTUS attempted inference on an empty relation")

        kept, _ = execute(fragment([]), unexpected)
        self.assertEqual(kept, [])

    def test_failed_inference_and_malformed_or_truncated_output_fail_the_filter(self):
        run = fragment([{"id": "test-row", "text": "Undetermined."}])

        def unavailable(*_args):
            raise RuntimeError("host inference failed")

        with self.assertRaisesRegex(RuntimeError, "inference failed"):
            execute(run, unavailable)

        with self.assertRaisesRegex(RuntimeError, "must answer True or False"):
            execute(run, lambda *_args: completion("This could be true or false"))

        with self.assertRaisesRegex(RuntimeError, "did not finish normally"):
            execute(run, lambda *_args: completion("Answer: True", "length"))
