# Semantic worker protocol v1

The public Rust entry point is
`compute_offload::workers::execute_semantic_filter`. It accepts a validated
[v1 plan](SPEC-PLANNER-CONTRACT-v1.md), a scoped row materialization, a
host-installed worker profile, the parent `BudgetLedger`, and a host
`WorkerInference` implementation. The exact-only crate and MCP server can
run with neither Python environment installed.

## Filter fragment

- Declare one materialized `compute_offload/semantic_filter` operation at
  operator version 1 with the `scoped_read` effect and `inference.chat`
  capability. Its input is the input `RelationHandle` and its parameters
  contain one `predicate` string.
- Send the same input relation, with the original snapshot and scope, in
  `FilterRequest`. A host materializes the authorized rows before dispatch.
  Each row has a stable ID, text, and any declared source references. The
  worker sees only ID and text. The coordinator copies values and lineage
  from the authorized materialization after validating the returned IDs.
- The output is an array of `{"id":"…","text":"…"}` rows in input order. Full
  coverage applies to the supplied relation snapshot. Use
  `candidate_subset` if the materialization was restricted upstream.
- Exploratory results have semantic-judgment evidence. A strict quality
  threshold requires calibration beyond this profile. Explicit
  `permit_degraded` returns a degraded result.
- The profile supports up to 128 rows, up to 32 KiB of text per row, a
  predicate up to 4 KiB, 1 MiB per control frame and 1,024 nested calls.
  The parent ledger may enforce lower call, token, dollar and concurrency
  limits. Unsupported operations are refused before inference.

## Worker lifecycle

Each worker executes one invocation over UTF-8 JSON lines. The host
launches the configured absolute executable and arguments with an empty
environment. The worker sends a `hello` with protocol `1`, backend ID and
revision, installed library version, adapter version `"1"`, supported
operators, and its minimum and maximum model count. The coordinator
matches this declaration against the admitted profile before sending rows.

The host sends a `run` with its invocation ID, `semantic_filter` operator,
predicate, rows containing ID and text, and allowed model aliases. Each
`infer` frame has a unique child call ID, a purpose, and this chat subset.

| Field | Supported value |
| --- | --- |
| `model` | An alias from the run's model grant |
| `messages` | Up to 64 plain text messages with system, user or assistant roles |
| `max_tokens` | Positive completion limit, at most 2,048 |
| `temperature` | Optional number from 0 to 2 |

The call purpose distinguishes semantic execution, optimizer sampling,
calibration and judging. The host maps aliases to the admitted provider
model and its token price. It reserves the host-estimated bounds before
dispatch and reconciles provider-reported prompt and completion usage.
Routes under a dollar cap need an admitted token price. GPU-time metering
requires a different profile. Provider failures or absent usage leave
unresolved exposure and prevent a completed result. The inference interface
receives a deadline and the host is responsible for enforcing it at the
provider.

The `inference_result` correlates by call ID and carries either the chat
response or an error. The final frame is `result` with the invocation ID,
kept IDs and backend details, or `failed` with the invocation ID and a
reason. The coordinator verifies IDs, output schema, lineage, clean worker
exit, and closure of the output stream before returning completion. The
report retains call receipts and unresolved reservations on failure. The
coordinator supervises the direct child process. The launcher owns OS
permissions and the separately dispatched provider call.

## Durable attempts

Use `execute_semantic_filter_durable` with a `FileWorkerAttemptStore` when
the host needs recovery across coordinator processes. The caller supplies a
stable authenticated run scope and a host-private filesystem directory.
Within that scope, the plan identity, fragment and invocation identify the
attempt. The store binds the attempt to the validated plan, row
materialization, worker command, backend revision, model grant and timeout.

The coordinator synchronizes each reservation to disk before contacting the
provider. When usage is reported, it persists the receipt before responding
to the worker. Lost responses can be recovered from a committed result.
A concurrent retry is refused while the attempt holds its lock. Following
process loss, the same identity cannot dispatch again. The store reports
previous receipts and any reservations whose outcome is uncertain.

The host enforces active plan revisions and restores run-wide accounting
before starting a distinct attempt. The store returns accounting evidence
and does not automatically apply it to a new budget or settle late provider
charges. Stored results can contain authorized row text and diagnostics.
Worker and host diagnostics must be safe to persist.

## Installed profiles

Use Python 3.12 and independent environments for the two lockfiles.

```sh
UV_PROJECT_ENVIRONMENT=/absolute/path/lotus-env uv sync --locked --project workers/lotus --python 3.12
UV_PROJECT_ENVIRONMENT=/absolute/path/palimpzest-env uv sync --locked --project workers/palimpzest --python 3.12
```

Launch the selected environment's Python with `-I -B` and the absolute
path to that worker's `worker.py`. Each adapter verifies its installed Git
revision through the package's origin metadata. The adapters route
completions through the host and reject Python socket connection and lookup
operations at runtime.

- **LOTUS 1.2.4** executes the filter through its real LazyFrame using one
  allowed model. This profile uses direct execution with scoped LOTUS
  settings and strict boolean answers.
- **Palimpzest 1.5.3** calls the real Abacus optimizer, compares sampled
  candidates against a judge and executes the chosen plan. The result
  retains per-route measurements and the selected plan ID. See the
  [Abacus worker notes](../workers/palimpzest/README.md) for model admission
  and sample selection.

Run the installed-worker checks from the checkout using the locked
interpreters. These tests run the actual engines with a controlled host
provider and exercise held-out fixture rows.

```sh
OFFLOAD_LOTUS_PYTHON=/absolute/path/lotus-env/bin/python \
OFFLOAD_PALIMPZEST_PYTHON=/absolute/path/palimpzest-env/bin/python \
cargo test --locked --no-default-features --test semantic_workers -- --ignored --test-threads=1
```
