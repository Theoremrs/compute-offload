import unittest

from worker import MAX_MAPPED_BYTES, execute, execute_map, library_version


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


class LotusMapTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        library_version()

    def fragment(self, rows):
        return {
            "operator": "semantic_map",
            "instruction": "Quote the {grant} amount from the text.",
            "models": ["test-model"],
            "rows": rows,
        }

    def test_map_returns_one_value_per_row_in_input_order(self):
        rows = [
            {"id": "first", "text": "A grant for solar panels."},
            {"id": "second", "text": "A grant for solar panels."},
            {"id": "third", "text": "No grant for a wind farm."},
        ]
        answers = iter(["solar panels", "  solar panels  ", "wind farm"])
        calls = []

        def infer(request, purpose):
            self.assertEqual(purpose, "semantic_work")
            self.assertEqual(request["model"], "test-model")
            self.assertEqual(request["max_tokens"], 64)
            user = request["messages"][-1]["content"]
            self.assertIn("Quote the {grant} amount from the text.", user)
            calls.append(user)
            return completion(next(answers))

        mapped, details = execute_map(self.fragment(rows), infer)
        self.assertEqual(
            mapped,
            [
                {"id": "first", "text": "solar panels"},
                {"id": "second", "text": "solar panels"},
                {"id": "third", "text": "wind farm"},
            ],
        )
        self.assertEqual(len(calls), len(rows))
        self.assertIn(rows[2]["text"], calls[2])
        self.assertEqual(details["execution"], "lazy_frame")
        self.assertEqual(details["optimizer"], "direct_map")

    def test_no_rows_no_model_request(self):
        def unexpected(*_args):
            self.fail("LOTUS attempted inference on an empty relation")

        mapped, _ = execute_map(self.fragment([]), unexpected)
        self.assertEqual(mapped, [])

    def test_outage_malformed_truncated_empty_or_oversized_output_fail_the_map(self):
        run = self.fragment([{"id": "test-row", "text": "Undetermined."}])

        def unavailable(*_args):
            raise RuntimeError("host inference failed")

        with self.assertRaisesRegex(RuntimeError, "inference failed"):
            execute_map(run, unavailable)

        with self.assertRaisesRegex(RuntimeError, "did not finish normally"):
            execute_map(run, lambda *_args: completion("Summary", "length"))

        for content in ["", "   \n  ", None]:
            with self.assertRaises(RuntimeError):
                execute_map(run, lambda *_args, content=content: completion(content))

        with self.assertRaises(RuntimeError):
            execute_map(
                run,
                lambda *_args: completion({"nested": "not text"}),
            )

        oversized = "x" * (MAX_MAPPED_BYTES + 1)
        with self.assertRaisesRegex(RuntimeError, "exceeds the row text limit"):
            execute_map(run, lambda *_args: completion(oversized))

    def test_map_requires_one_admitted_model(self):
        run = self.fragment([{"id": "test-row", "text": "Undetermined."}])
        run["models"] = ["test-model", "another-model"]

        def unexpected(*_args):
            self.fail("LOTUS began a map with more than one admitted model")

        with self.assertRaisesRegex(RuntimeError, "exactly one admitted model"):
            execute_map(run, unexpected)
