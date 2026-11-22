"""Pinned Palimpzest Abacus worker for one mediated text filter."""

import json
import os
import re
import sys
from collections import defaultdict
from importlib.metadata import distribution
from pathlib import Path
from statistics import fmean
from threading import local
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _protocol import serve

REVISION = "807ed301c4d2457ef304647e6095184556bd1e83"
MODEL_LIMITS = (2, 8)
STOCK_CATALOG_URL = (
    "https://palimpzest-research.s3.us-east-1.amazonaws.com/pz_models_information.json"
)
MAX_COMPLETION_TOKENS = 128
FINAL_ANSWER = re.compile(
    r"(?im)(?:^|\n)[ \t]*ANSWER:[ \t]*(true|false)\s*(?:---)?\s*\Z"
)
PLAIN_BOOLEAN = re.compile(r"(true|false)\s*(?:---)?", re.IGNORECASE)


def library_version():
    package = distribution("palimpzest")
    origin = json.loads(package.read_text("direct_url.json") or "{}")
    if (
        package.version != "1.5.3"
        or origin.get("url") != "https://github.com/mitdbg/palimpzest"
        or origin.get("vcs_info", {}).get("commit_id") != REVISION
    ):
        raise RuntimeError("Palimpzest worker requires its locked upstream revision")
    return package.version


class FilterCompletion:
    """Bridge the pinned text path and remember failures swallowed by PZ."""

    def __init__(self, infer, model_response, aliases):
        self.infer = infer
        self.model_response = model_response
        self.aliases = aliases
        self.phase = "optimizer_sampling"
        self.local = local()
        self.failure = None

    def __call__(self, *, model, messages, **kwargs):
        if self.failure:
            raise RuntimeError(self.failure)
        try:
            return self.complete(model, messages, kwargs)
        except Exception as error:  # noqa: BLE001 - upstream swallows these callback failures
            self.failure = (
                str(error)
                if isinstance(error, FilterError)
                else "host inference did not complete"
            )
            raise RuntimeError(self.failure) from None

    def complete(self, model, messages, kwargs):
        if model not in self.aliases or set(kwargs) - {"temperature"}:
            raise FilterError(
                "unsupported Palimpzest inference route or completion parameters"
            )
        plain_messages = [plain_message(message) for message in messages]
        purpose = "judge" if getattr(self.local, "judging", False) else self.phase
        response = self.infer(
            {
                "model": self.aliases[model],
                "messages": plain_messages,
                "temperature": kwargs.get("temperature", 0.0),
                "max_tokens": MAX_COMPLETION_TOKENS,
            },
            purpose,
        )
        choices = response.get("choices")
        if not isinstance(choices, list) or len(choices) != 1:
            raise FilterError("Palimpzest filter needs one completed choice")
        choice = choices[0]
        message = choice.get("message", {})
        answer = message.get("content")
        if choice.get("finish_reason") != "stop" or not isinstance(answer, str):
            raise FilterError("Palimpzest filter answer was incomplete")
        boolean = FINAL_ANSWER.search(answer) or PLAIN_BOOLEAN.fullmatch(answer.strip())
        if boolean is None:
            raise FilterError(
                "Palimpzest filter requires a terminal TRUE or FALSE answer"
            )

        # The pinned parser uses substring matching. Pass a validated decision
        # without the free-form reasoning so an earlier mention cannot invert it.
        choice = {**choice, "message": {**message, "content": boolean[1].upper()}}
        return self.model_response(**{**response, "choices": [choice]})


class FilterError(Exception):
    """Failure safe to return without source or provider data."""


class UnavailableStockModels:
    def get(self, _model, _default=None):
        # Palimpzest instantiates built-in models at import using its remote
        # catalog. Leave these entries inert. The worker exclusively admits
        # explicit, unpriced MediatedModel instances from the host.
        return {"is_text_model": False}


def offline_catalog(url, *args, **kwargs):
    if url != STOCK_CATALOG_URL:
        raise FilterError("unexpected Palimpzest catalog dependency")
    return SimpleNamespace(json=UnavailableStockModels)


def plain_message(message):
    if (
        set(message) - {"role", "content", "type"}
        or message.get("role") not in {"system", "user", "assistant"}
        or message.get("type", "text") != "text"
        or not isinstance(message.get("content"), str)
    ):
        raise FilterError("Palimpzest supports only plain text chat messages")
    return {"role": message["role"], "content": message["content"]}


def run_optimized(pz, run, bridge):
    from palimpzest.query.processor import query_processor_factory
    from palimpzest.query.processor.query_processor import QueryProcessor
    from pydantic import BaseModel, Field

    class MediatedModel(pz.Model):
        def __init__(self, model_id):
            self.model_id = model_id
            self.model_specs = {"is_text_model": True}
            self.api_base = None
            self.vllm_kwargs = {}

        def supports_prompt_caching(self):
            return False

    class FilterRow(BaseModel):
        row_id: str
        text: str = Field(description="Source text to evaluate")

    class MediatedValidator(pz.Validator):
        def _default_filter_score_fn(self, op, filter_str, input_record, output):
            # The upstream copy updates the model field but retains a
            # generator built with the candidate model. Rebuild from the judge
            # model so the recorded judge is the model actually invoked.
            judge_op = type(op)(**{**op.get_op_params(), "model": self.model})
            bridge.local.judging = True
            try:
                return super()._default_filter_score_fn(
                    judge_op, filter_str, input_record, output
                )
            finally:
                bridge.local.judging = False

    original_execute = QueryProcessor._execute_best_plan

    def execute_selected(processor, dataset, optimizer):
        if bridge.failure:
            raise FilterError(bridge.failure)
        bridge.phase = "semantic_work"
        return original_execute(processor, dataset, optimizer)

    models = [MediatedModel(route) for route in bridge.aliases]
    candidates = models[:-1] if len(models) > 2 else models
    judge = models[-1]
    rows = [{"row_id": row["id"], "text": row["text"]} for row in run["rows"]]
    training = rows[::2][:4]
    dataset = pz.MemoryDataset(id="scoped", vals=rows, schema=FilterRow)
    calibration = pz.MemoryDataset(id="scoped", vals=training, schema=FilterRow)
    config = pz.QueryProcessorConfig(
        execution_strategy="sequential",
        sentinel_execution_strategy="mab",
        policy=pz.MaxQuality(),
        available_models=candidates,
        allow_model_selection=True,
        allow_rag_reduction=False,
        allow_mixtures=False,
        allow_critic=False,
        allow_split_merge=False,
        enforce_types=True,
        max_workers=1,
        progress=False,
        k=len(candidates),
        j=len(training),
        sample_budget=len(candidates) * len(training),
        dont_use_priors=True,
    )
    query = dataset.sem_filter(run["predicate"], depends_on="text")
    with (
        patch.object(query_processor_factory, "load_dotenv", return_value=False),
        patch.object(QueryProcessor, "_execute_best_plan", execute_selected),
    ):
        result = query.optimize_and_run(
            config=config,
            train_dataset=calibration,
            validator=MediatedValidator(model=judge),
        )
    return result, [row["row_id"] for row in training], bridge.aliases[judge.value]


def filter_stats(executions):
    for execution in executions:
        for group in execution.operator_stats.values():
            ops = group.values() if isinstance(group, dict) else (group,)
            for op in ops:
                if op.op_name == "LLMFilter":
                    yield from op.record_op_stats_lst


def summarize(result, training_ids, judge, aliases, row_ids):
    stats = result.execution_stats
    samples = defaultdict(list)
    for sample in filter_stats(stats.sentinel_plan_stats.values()):
        samples[aliases[sample.model_name]].append(sample)
    if len(samples) < 2 or any(
        sample.quality is None for group in samples.values() for sample in group
    ):
        raise FilterError(
            "Abacus did not measure two candidate routes with judge labels"
        )
    routes = [
        {
            "model": model,
            "sample_count": len(group),
            "judge_agreement": fmean(sample.quality for sample in group),
            "input_text_tokens": sum(sample.input_text_tokens for sample in group),
            "output_text_tokens": sum(sample.output_text_tokens for sample in group),
            "mean_wall_ms": fmean(sample.time_per_record for sample in group) * 1000.0,
        }
        for model, group in sorted(samples.items())
    ]
    executed = list(filter_stats(stats.plan_stats.values()))
    evaluated = [record.record_state["row_id"] for record in executed]
    selected = {aliases[record.model_name] for record in executed}
    if (
        sorted(evaluated) != sorted(row_ids)
        or len(selected) != 1
        or len(stats.plan_stats) != 1
    ):
        raise FilterError(
            "Abacus did not evaluate every input once with the selected route"
        )
    returned_ids = [record.to_dict()["row_id"] for record in result]
    kept = set(returned_ids)
    if len(kept) != len(returned_ids) or kept != {
        record.record_state["row_id"] for record in executed if record.passed_operator
    }:
        raise FilterError("Palimpzest output identities disagree with filter decisions")
    return [row for row in row_ids if row in kept], {
        "optimizer": "abacus",
        "optimization_mode": "sampled",
        "objective": "judge_agreement",
        "judge_model": judge,
        "judge_independent_of_candidates": judge not in samples,
        "optimization_input_ids": training_ids,
        "sampled_routes": routes,
        "selected_plan_id": next(iter(stats.plan_stats)),
        "selected_model": selected.pop(),
        "optimization_wall_ms": stats.optimization_time * 1000.0,
        "execution_wall_ms": stats.plan_execution_time * 1000.0,
        "evaluated_rows": len(evaluated),
    }


def execute(run, infer):
    if not run["rows"]:
        return [], {
            "optimizer": "abacus",
            "optimization_mode": "empty_input",
            "evaluated_rows": 0,
        }
    model_aliases = run["models"]
    minimum, maximum = MODEL_LIMITS
    if not minimum <= len(model_aliases) <= maximum or len(set(model_aliases)) != len(
        model_aliases
    ):
        raise FilterError(
            "sampled Abacus filtering requires distinct approved candidate models"
        )
    row_ids = [row["id"] for row in run["rows"]]
    if len(set(row_ids)) != len(row_ids):
        raise FilterError("Palimpzest filter requires distinct row identities")

    os.environ["LITELLM_LOCAL_MODEL_COST_MAP"] = "True"
    os.environ["PYTHON_DOTENV_DISABLED"] = "1"
    import litellm
    import requests

    with patch.object(requests, "get", offline_catalog):
        import palimpzest as pz

    aliases = {
        f"offload-route-{index}": alias for index, alias in enumerate(model_aliases)
    }
    bridge = FilterCompletion(infer, litellm.ModelResponse, aliases)
    try:
        with patch.object(litellm, "completion", bridge):
            result, training_ids, judge = run_optimized(pz, run, bridge)
        if bridge.failure:
            raise FilterError(bridge.failure)
        return summarize(result, training_ids, judge, aliases, row_ids)
    except FilterError:
        raise
    except Exception as error:  # noqa: BLE001 - keep upstream diagnostics from exposing inputs
        if bridge.failure:
            raise FilterError(bridge.failure) from None
        raise FilterError(
            f"Palimpzest execution failed ({type(error).__name__})"
        ) from None


if __name__ == "__main__":
    serve(
        backend="palimpzest",
        revision=REVISION,
        library_version=library_version,
        model_limits=MODEL_LIMITS,
        execute=execute,
    )
