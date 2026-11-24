# Semantic worker protocol v1

The public Rust entry points are
`compute_offload::workers::execute_semantic_filter` and
`compute_offload::workers::execute_semantic_map`. They accept a validated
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

## Map fragment

- Declare one materialized `compute_offload/semantic_map` operation at
  operator version 1 with the `scoped_read` effect and `inference.chat`
  capability. Its input is the input `RelationHandle` and its parameters
  contain one `instruction` string, up to 4 KiB and not blank.
- A map transforms every authorized row, so it is admitted only with
  `full` coverage: a narrowed claim would let an untransformed input pass
  as output. `candidate_subset`, `sampled` and `unknown` declarations are
  refused before inference, as is a `require` quality policy the profile
  has no calibrated estimate for.
- Send the same input relation, snapshot, scope and rows as `MapRequest`,
  which is the same typed materialization a filter takes.
- The output is `mappings`: one `{"id":"…","text":"…"}` object per input
  row, in input order, with the original row ID and the mapped text. The
  coordinator requires the count to match and each ID to agree with the
  row at that position, so a dropped, reordered, duplicated, blank or
  oversized mapping fails the fragment rather than shifting lineage. Each
  output row keeps the mapped text and inherits the input row's source
  references, with one parent reference to its own input row.
- Mapped text is a model judgment, not a transcription of the source. It
  carries semantic-judgment evidence, is bounded by the same 32 KiB row
  text limit, and a strict quality threshold still requires calibration
  beyond this profile; `permit_degraded` returns a degraded result.
- One-to-one means exactly one output value per authorized input row over
  the supplied materialization. It does not claim one-to-many expansion,
  aggregation, joins, deduplication or any numeric fidelity between the
  engine's value types and the host's.
- The row, control-frame and nested-call limits in the filter fragment
  apply unchanged, and the parent ledger may enforce lower limits. An
  unsupported operation is refused before inference.

## Worker lifecycle

Each worker executes one invocation over UTF-8 JSON lines. The host
launches the configured absolute executable and arguments with an empty
environment. The worker sends a `hello` with protocol `1`, backend ID and
revision, installed library version, adapter version `"1"`, supported
operators, and its minimum and maximum model count. The coordinator
matches the protocol, backend, revision, adapter and model-count
declaration against the admitted profile, then checks that the supported
operator set contains the operator this fragment declares. Either check
failing is a typed refusal before any row, model call or reservation is
dispatched: a manifest that does not match the profile at all reports
`incompatible_manifest`, and a manifest that matches the profile but omits
the requested operator reports `operator_unsupported` with the operator
name. A filter-only worker therefore refuses a map without starting
inference, and the same adapter advertising both operators is negotiated
per invocation.

The host sends a `run` with its invocation ID, the operator, rows
containing ID and text, allowed model aliases, and either `predicate` for
a filter or `instruction` for a map. Each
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
kept IDs and backend details for a filter, `mapped` with the invocation
ID, per-row mappings and backend details for a map, or `failed` with the
invocation ID and a reason. The frame shape follows the operator the host
already negotiated; answering the wrong shape is an invalid output, so a
worker cannot substitute a filter's row selection for a map's per-row
values or the reverse. The coordinator verifies IDs, output schema,
lineage, clean worker exit, and closure of the output stream before
returning completion. The report retains call receipts and unresolved
reservations on failure. The coordinator supervises the direct child
process. The launcher owns OS permissions and the separately dispatched
provider call.

## Durable attempts

Use `execute_semantic_filter_durable` with a `FileWorkerAttemptStore` when
the host needs recovery across coordinator processes; `execute_semantic_map_durable`
applies the same journal to a map fragment. The caller supplies a
stable authenticated run scope and a host-private filesystem directory.
Within that scope, the plan identity, fragment and invocation identify the
attempt, so a filter and a map declared in different fragments of the same
run never reuse each other's committed result. The store binds the attempt
to the validated plan, row materialization, worker command, backend
revision, model grant and timeout.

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

- **LOTUS 1.2.4** executes the filter and the map through its real
  LazyFrame using one allowed model. This profile uses direct execution
  with scoped LOTUS settings, a disabled LOTUS cache so no invocation can
  reuse an earlier result or its usage, and strict boolean answers for a
  filter. A map answer must be one non-empty text value within the row
  text limit; LOTUS's own postprocessor passes the completion through
  unparsed, so the adapter rejects a malformed, truncated or oversized
  completion before it becomes output text. Brace characters in a
  predicate or instruction are escaped for LOTUS's column-expression
  grammar and otherwise copied literally, so only the adapter's own
  `{text}` column reference is interpreted.
- **Palimpzest 1.5.3** calls the real Abacus optimizer, compares sampled
  candidates against a judge and executes the chosen plan. The result
  retains per-route measurements and the selected plan ID. See the
  [Abacus worker notes](../workers/palimpzest/README.md) for model admission
  and sample selection. This adapter advertises the filter operator only;
  its Abacus map route is unqualified and a map fragment against it is
  refused as `operator_unsupported` before inference.

Neither adapter is a sandbox. The worker process runs with the OS identity
and permissions of the host, and the stdio boundary only brokers its data
and model calls; the launcher owns OS permissions.

Run the installed-worker checks from the checkout using the locked
interpreters. These tests run the actual engines with a controlled host
provider and exercise held-out fixture rows.

```sh
OFFLOAD_LOTUS_PYTHON=/absolute/path/lotus-env/bin/python \
OFFLOAD_PALIMPZEST_PYTHON=/absolute/path/palimpzest-env/bin/python \
cargo test --locked --no-default-features --test semantic_workers -- --ignored --test-threads=1
```
