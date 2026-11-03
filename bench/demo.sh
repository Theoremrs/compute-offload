#!/usr/bin/env bash
# Offload benchmark demo.
#
# Runs Configuration A (pure LLM) against Configuration B (planner + CPU
# executors) over the three buckets with the deterministic mock provider, then
# prints the A-vs-B table. No network and no API keys. Point the same harness at
# a real endpoint with `--provider openai|anthropic` for a real measurement.
set -euo pipefail
cd "$(dirname "$0")"

cargo run --quiet --bin bench -- run --provider mock --date demo

cat <<'NOTE'

This run used the mock provider. Its model accuracy and token counts are
programmed, so it exercises the harness and says nothing about a real model.

  Bucket 1 (symbolic): B answers with the CPU executor and no model call.
  Bucket 2 (control):  nothing to offload; both configs send identical prompts.
  Bucket 3 (mixed):    both configs call the model; B sends a smaller prompt with
                       the exact result bound in.
NOTE
