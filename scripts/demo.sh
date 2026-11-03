#!/usr/bin/env bash
#
# Demo: decompose a Bucket 3 task into an operation DAG, plan it, then
# run the exact steps on CPU until the model step. Drives the real
# offload-mcp binary. Set OFFLOAD_MCP to its path, or have it on PATH.
#
set -euo pipefail
MCP="${OFFLOAD_MCP:-offload-mcp}"
FMT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/demo_fmt.py"

# Single line: the MCP protocol is one JSON-RPC request per line.
DAG='{"operations":[{"operation_id":"flt","kind":"predicate_filter","estimated_rows":1000,"selectivity":0.1,"input_key":{"rows":[1,2,3,4,5],"predicate":{"op":">","value":2}}},{"operation_id":"reach","kind":"datalog_derivation","input_key":{"edges":[["a","b"],["b","c"]]},"dependencies":["flt"]},{"operation_id":"synth","kind":"neural_synthesis","quality_floor":0.7,"dependencies":["reach"],"input_key":{"instruction":"Summarize what reaches what."}}]}'

echo "# compute-offload demo: one task, routed operation by operation"
echo
echo "> decompose_and_plan  (filter -> datalog -> synthesis)"
printf '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"decompose_and_plan","arguments":{"emission":%s}}}\n' "$DAG" \
  | "$MCP" | python3 "$FMT" plan
echo
echo "> execute_plan  (CPU steps run exactly, then the plan pauses at the model step)"
printf '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"execute_plan","arguments":%s}}\n' "$DAG" \
  | "$MCP" | python3 "$FMT" exec
echo
echo "# the filter and datalog steps never touched a model. Call resume_plan with the reply to finish."
