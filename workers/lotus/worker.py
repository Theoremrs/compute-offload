"""The pinned LOTUS worker for one bounded semantic filter."""

import json
import os
import sys
from importlib import import_module
from importlib.metadata import distribution
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _protocol import serve

LOTUS_REVISION = "aa81339c813e828bc2e4f51d4209a853c81ce7a2"


def library_version():
    package = distribution("lotus-ai")
    direct_url = json.loads(package.read_text("direct_url.json") or "{}")
    if direct_url.get("vcs_info", {}).get("commit_id") != LOTUS_REVISION:
        raise RuntimeError(
            "installed LOTUS library does not match the pinned git revision"
        )
    # Prevent dependency catalog and model downloads during worker startup.
    # The supported model path goes through the host callback below.
    os.environ["LITELLM_OFFLINE_MODE"] = "true"
    os.environ["HF_HUB_OFFLINE"] = "1"
    import_module("lotus")
    return package.version


def filter_answer(response):
    # LOTUS accepts substring matches and otherwise falls back to a boolean.
    # Reject malformed or truncated responses before they reach that fallback.
    choices = response.get("choices")
    if not isinstance(choices, list) or len(choices) != 1:
        raise RuntimeError("LOTUS filter requires exactly one completion choice")
    choice = choices[0]
    if not isinstance(choice, dict) or choice.get("finish_reason") != "stop":
        raise RuntimeError("LOTUS filter completion did not finish normally")
    message = choice.get("message")
    if (
        not isinstance(message, dict)
        or message.get("role") != "assistant"
        or message.get("refusal")
        or message.get("tool_calls")
        or message.get("function_call")
    ):
        raise RuntimeError("LOTUS filter completion must be an assistant text answer")
    answer = message.get("content")
    if not isinstance(answer, str):
        raise RuntimeError("LOTUS filter completion must be an assistant text answer")
    label = answer.strip().lower().removeprefix("answer:").strip()
    if label not in {"true", "false"}:
        raise RuntimeError("LOTUS filter completion must answer True or False")
    return "True" if label == "true" else "False"


def execute(run, infer):
    import lotus
    import pandas as pd
    from lotus.types import LMOutput

    if len(run["models"]) != 1:
        raise RuntimeError("LOTUS filter requires exactly one admitted model")

    class BrokeredLM(lotus.models.LM):
        def __call__(
            self,
            messages,
            show_progress_bar=False,
            progress_bar_desc="",
            logprobs=False,
            **kwargs,
        ):
            if logprobs or kwargs:
                raise RuntimeError("unsupported LOTUS filter model options")
            outputs = []
            for prompt in messages:
                reply = infer(
                    {
                        "model": self.model,
                        "messages": prompt,
                        "temperature": 0.0,
                        "max_tokens": self.max_tokens,
                    },
                    "semantic_work",
                )
                outputs.append(filter_answer(reply))
            return LMOutput(outputs=outputs)

    # Only the text column is visible in the model prompt. LOTUS escapes
    # double braces in its column-expression grammar, so the predicate is
    # copied literally even if it contains braces.
    frame = pd.DataFrame.from_records(run["rows"], columns=["id", "text"])
    predicate = run["predicate"].replace("{", "{{").replace("}", "}}")
    instruction = "Evaluate this predicate for the {text} document: " + predicate
    model = BrokeredLM(model=run["models"][0], max_tokens=64, max_batch_size=1)

    with lotus.settings.context(lm=model, enable_cache=False):
        pipeline = lotus.LazyFrame().sem_filter(instruction)
        kept = pipeline.execute(frame)

    return kept["id"].tolist(), {
        "execution": "lazy_frame",
        "optimizer": "direct_filter",
    }


if __name__ == "__main__":
    serve(
        backend="lotus",
        revision=LOTUS_REVISION,
        library_version=library_version,
        model_limits=(1, 1),
        execute=execute,
    )
