"""The pinned LOTUS worker for bounded semantic filter and map fragments."""

import json
import os
import sys
from importlib import import_module
from importlib.metadata import distribution
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _protocol import serve

LOTUS_REVISION = "aa81339c813e828bc2e4f51d4209a853c81ce7a2"
FILTER = "semantic_filter"
MAP = "semantic_map"
# Mirrors the coordinator's per-row text limit; the mapped value becomes
# output text, so the adapter must bound it before the host validates it.
MAX_MAPPED_BYTES = 32_768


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


def completion_answer(response, label):
    # Both supported operators require one cleanly finished assistant text
    # completion. Reject a malformed or truncated envelope before LOTUS's own
    # operators could reinterpret it (a filter falls back to a boolean default,
    # and a map would forward the raw value straight into output text).
    choices = response.get("choices")
    if not isinstance(choices, list) or len(choices) != 1:
        raise RuntimeError(f"LOTUS {label} requires exactly one completion choice")
    choice = choices[0]
    if not isinstance(choice, dict) or choice.get("finish_reason") != "stop":
        raise RuntimeError(f"LOTUS {label} completion did not finish normally")
    message = choice.get("message")
    if (
        not isinstance(message, dict)
        or message.get("role") != "assistant"
        or message.get("refusal")
        or message.get("tool_calls")
        or message.get("function_call")
    ):
        raise RuntimeError(f"LOTUS {label} completion must be an assistant text answer")
    answer = message.get("content")
    if not isinstance(answer, str):
        raise RuntimeError(f"LOTUS {label} completion must be an assistant text answer")
    return answer


def filter_answer(response):
    answer = completion_answer(response, "filter")
    # LOTUS accepts substring matches and otherwise falls back to a boolean.
    # Reject anything that is not an explicit answer before that fallback.
    label = answer.strip().lower().removeprefix("answer:").strip()
    if label not in {"true", "false"}:
        raise RuntimeError("LOTUS filter completion must answer True or False")
    return "True" if label == "true" else "False"


def map_answer(response):
    answer = completion_answer(response, "map").strip()
    # LOTUS's default map postprocessor forwards the raw completion without
    # parsing it, so the adapter owns the whole bound on mapped text.
    if not answer:
        raise RuntimeError("LOTUS map completion must not be empty")
    if len(answer.encode("utf-8")) > MAX_MAPPED_BYTES:
        raise RuntimeError("LOTUS map completion exceeds the row text limit")
    return answer


def brokered_lm(run, infer, label, answer):
    import lotus
    from lotus.types import LMOutput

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
                raise RuntimeError(f"unsupported LOTUS {label} model options")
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
                outputs.append(answer(reply))
            return LMOutput(outputs=outputs)

    return BrokeredLM(model=run["models"][0], max_tokens=64, max_batch_size=1)


def require_one_model(run, label):
    if len(run["models"]) != 1:
        raise RuntimeError(f"LOTUS {label} requires exactly one admitted model")


def execute(run, infer):
    import lotus
    import pandas as pd

    require_one_model(run, "filter")

    # Only the text column is visible in the model prompt. LOTUS escapes
    # double braces in its column-expression grammar, so the predicate is
    # copied literally even if it contains braces.
    frame = pd.DataFrame.from_records(run["rows"], columns=["id", "text"])
    predicate = run["predicate"].replace("{", "{{").replace("}", "}}")
    instruction = "Evaluate this predicate for the {text} document: " + predicate
    model = brokered_lm(run, infer, "filter", filter_answer)

    with lotus.settings.context(lm=model, enable_cache=False):
        pipeline = lotus.LazyFrame().sem_filter(instruction)
        kept = pipeline.execute(frame)

    return kept["id"].tolist(), {
        "execution": "lazy_frame",
        "optimizer": "direct_filter",
    }


def execute_map(run, infer):
    import lotus
    import pandas as pd

    require_one_model(run, "map")

    # A map transforms every row, so unlike a filter it must return one value
    # per input row. The instruction is brace-escaped exactly like a predicate,
    # and only the {text} column reference the adapter adds is interpreted.
    frame = pd.DataFrame.from_records(run["rows"], columns=["id", "text"])
    instruction = run["instruction"].replace("{", "{{").replace("}", "}}")
    instruction = "Map the {text} document with this instruction: " + instruction
    model = brokered_lm(run, infer, "map", map_answer)

    with lotus.settings.context(lm=model, enable_cache=False):
        pipeline = lotus.LazyFrame().sem_map(instruction)
        mapped = pipeline.execute(frame)

    return [
        {"id": row["id"], "text": row["_map"]}
        for row in mapped.to_dict("records")
    ], {
        "execution": "lazy_frame",
        "optimizer": "direct_map",
    }


def dispatch(run, infer):
    if run["operator"] == MAP:
        return execute_map(run, infer)
    if run["operator"] == FILTER:
        return execute(run, infer)
    raise ValueError("unsupported worker request")


if __name__ == "__main__":
    serve(
        backend="lotus",
        revision=LOTUS_REVISION,
        library_version=library_version,
        model_limits=(1, 1),
        operators=(FILTER, MAP),
        execute=dispatch,
    )
