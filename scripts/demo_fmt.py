"""Pretty-print an offload-mcp tools/call response for the demo. Reads the JSON
response on stdin; the mode arg selects plan or exec formatting."""

import json
import sys

mode = sys.argv[1] if len(sys.argv) > 1 else "plan"
content = json.load(sys.stdin)["result"]["structuredContent"]

if mode == "plan":
    plan = content["plan"]
    for step in plan["steps"]:
        print(f"  {step['operation']['operation_id']:6} -> {step['selected']['executor']}")
    print(f"  tokens saved vs pure-LLM baseline: {plan['totals']['tokens_saved']:.0f}")
elif content.get("status") == "pending_synthesis":
    for request in content["requests"]:
        print(f"  waiting on a model for {request['operation_id']}; its prompt is:")
        for line in request["prompt"].splitlines():
            print(f"    {line}")
else:
    for receipt in content["receipts"]:
        print(
            f"  receipt {receipt['operation_id']:6} "
            f"{receipt['executor']:22} hash={receipt['receipt_hash'][:16]}..."
        )
    print(f"  ledger entries: {len(content['ledger']['entries'])}")
