# Structured problem preparation v1

This profile checks a flat set of scalar fields against an admitted
interpretation. It returns source-observed values, declared defaults, missing
fields, uncertainty and conflicts. The interpretation and its revision go back
to the caller so a downstream solver can see the original objective, field
domains, units, assumptions and provenance.

## Install and call

Build the separate worker with Go 1.25+. The module locks CUE v0.17.1.

```sh
cd workers/cue
go build -mod=readonly -trimpath -o /absolute/path/compute-offload-cue-worker .
```

A Rust host constructs a `WorkerCommand` with the absolute binary path and
passes it to `workers::structured_problem::prepare_problem`. Use
`discover_profile` to negotiate its manifest without sending data. For stdio
MCP, set `OFFLOAD_CUE_WORKER` in the server's environment, then use
`structured_problem_profile` or `prepare_structured_problem`. The latter takes a
`problem` argument.

```json
{
  "problem": {
    "version": 1,
    "id": "allocation",
    "objective": "Prepare the capacity constraint for allocation.",
    "fields": [{
      "id": "capacity",
      "kind": "integer",
      "unit": "kg",
      "minimum": "0",
      "observations": [{
        "basis": "observed",
        "value": {"kind":"integer","value":"9007199254740993"},
        "sources": [{
          "id": "capacity-register",
          "revision": "2026-11-22",
          "extraction": "column-v1",
          "locator": {"kind":"whole"}
        }]
      }]
    }]
  }
}
```

The field kinds are `boolean`, `text`, `integer` and `decimal`. A nullable
field additionally admits `{"kind":"null"}`. Integer and fixed-point decimal
values and bounds use strings. The result preserves the first compatible
observed spelling, including its scale. Bounds are inclusive and use the
field's numeric kind. A contradictory numeric range is reported even for a
nullable field. The profile supports up to 128 fields, 32 observations per field
and 1 MiB of serialized input. A request requires at least one field.

A field can carry `constraint_sources`, a `unit`, and a `default` containing a
tagged `value` and optional `sources`. Observed values require source
references. Explicit defaults are considered when a field has no observations.
Uncertain observations remain in the interpretation for review. A conflict in
the domain, observed values or declared default produces a field-level issue.
The profile retains units as stated and performs no unit conversions. Its
checks concern the supplied interpretation. Source verification, relations
between fields and solving the objective are separate operations.

## Worker protocol

The coordinator and worker exchange one UTF-8 JSON object per line. The
worker first sends a `hello` containing protocol version 1, operation
`structured_problem.prepare` version 1, adapter version 1, the pinned CUE
version and its field and observation limits. The host checks these before
sending a request. Closing stdin before a request completes discovery.

A normal `prepare` frame carries the interpretation digest as `request_id` and
an ordered array of identified scalar domains, exact observed values and declared defaults.
Objectives, provenance, unit labels and uncertain observations stay in the
coordinator. The Go worker checks each domain and unifies its observed values
using CUE. It sends a `result` with the digest, field identities and one set of domain,
observation and default flags per field. The coordinator verifies their order
and clean process exit before producing the report. Unexpected process failure,
invalid results and absent profiles return typed errors.

Each frame is limited to 1 MiB. The coordinator gives the direct worker
10 seconds to negotiate, exchange frames and exit. The worker accepts typed
scalar inputs and performs this check without host callbacks, external data
loads or user-supplied CUE programs.
