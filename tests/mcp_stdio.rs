//! Scripted stdio session against the real offload-mcp binary (D7 acceptance,
//! extended for the W2 compact route and the W4 ledger tap).

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use serde_json::Value;
use wait_timeout::ChildExt;

const MCP_CHILD_TIMEOUT: Duration = Duration::from_secs(15);

fn wait_with_output_bounded(mut child: Child) -> Output {
    match child
        .wait_timeout(MCP_CHILD_TIMEOUT)
        .expect("wait for offload-mcp")
    {
        Some(_) => child
            .wait_with_output()
            .expect("collect offload-mcp output"),
        None => {
            let _ = child.kill();
            let output = child
                .wait_with_output()
                .expect("reap timed-out offload-mcp");
            panic!(
                "offload-mcp did not exit within {:?}; stdout: {}",
                MCP_CHILD_TIMEOUT,
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
}

fn wait_bounded(child: &mut Child) -> ExitStatus {
    match child
        .wait_timeout(MCP_CHILD_TIMEOUT)
        .expect("wait for offload-mcp")
    {
        Some(status) => status,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("offload-mcp did not exit within {MCP_CHILD_TIMEOUT:?}");
        }
    }
}

#[test]
fn stdio_session_covers_all_tools() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn offload-mcp");

    let session = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"plan","arguments":{"operations":[{"operation_id":"r","kind":"graph_page_rank","estimated_rows":3}]}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"decompose_and_plan","arguments":{"emission":{"operations":[{"operation_id":"filter","kind":"predicate_filter"},{"operation_id":"write","kind":"neural_synthesis","input_key":{"rows":{"$from":"filter","path":"/kept"}}}]}}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"execute_plan","arguments":{"operations":[{"operation_id":"filter","kind":"predicate_filter","input_key":{"rows":[["a","b",2],["b","c",3],["x","y",0]],"predicate":{"op":">","value":1,"field":"/2"}}},{"operation_id":"d","kind":"datalog_derivation","input_key":{"edges":{"$from":"filter","path":"/kept"}}}]}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ledger_totals","arguments":{"operations":[{"operation_id":"r","kind":"graph_page_rank","estimated_rows":3}]}}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"route_operation","arguments":{"operations":[{"operation_id":"reach","kind":"datalog_derivation","input_key":{"edges":[["a","b"],["b","c"]]}}],"caller_surface":"stdio"}}}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"route_ledger","arguments":{}}}"#,
    ];

    {
        let mut stdin = child.stdin.take().expect("stdin");
        for line in session {
            writeln!(stdin, "{line}").expect("write line");
        }
        // Drop stdin to signal EOF so the server loop ends.
    }

    let output = wait_with_output_bounded(child);
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid json response"))
        .collect();

    // Eight requests carried an id; the notification produced no response.
    assert_eq!(responses.len(), 8, "one response per id-bearing request");

    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "compute-offload"
    );

    let tool_names: Vec<&str> = responses[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tool_names,
        [
            "plan",
            "decompose_and_plan",
            "execute_plan",
            "resume_plan",
            "ledger_totals",
            "route_operation",
            "route_ledger",
            "validate_plan_v1",
            "structured_problem_profile",
            "prepare_structured_problem"
        ]
    );

    // plan
    assert!(responses[2]["result"]["structuredContent"]["steps"].is_array());
    // decompose_and_plan
    assert!(responses[3]["result"]["structuredContent"]["plan"].is_object());
    let steps = responses[3]["result"]["structuredContent"]["plan"]["steps"]
        .as_array()
        .unwrap();
    let write = steps
        .iter()
        .find(|step| step["operation"]["operation_id"] == "write")
        .unwrap();
    assert_eq!(
        write["operation"]["dependencies"],
        serde_json::json!(["filter"])
    );
    // execute_plan
    assert_eq!(responses[4]["result"]["isError"], false);
    let receipts = responses[4]["result"]["structuredContent"]["receipts"]
        .as_array()
        .unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["operation_id"], "filter");
    assert_eq!(receipts[1]["operation_id"], "d");
    assert_eq!(
        responses[4]["result"]["structuredContent"]["resolved_inputs"]["d"]["edges"],
        serde_json::json!([["a", "b", 2], ["b", "c", 3]])
    );
    assert!(receipts[1]["output"]["closure"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!(["a", "c"])));
    // ledger_totals
    assert!(responses[5]["result"]["structuredContent"]["tokens_saved"].is_number());

    // route_operation: compact facts + receipt digest + residual instruction (W2).
    let route = &responses[6]["result"]["structuredContent"];
    assert_eq!(responses[6]["result"]["isError"], false);
    assert!(route["facts"].as_str().unwrap().contains("a,c"));
    assert!(route["receipt_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert!(!route["receipt_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:sha256:"));
    assert!(route["injected_token_estimate"].is_number());
    assert!(!route["residual_instruction"].as_str().unwrap().is_empty());

    // route_ledger: the call above tapped a row with every field (W4).
    let entries = responses[7]["result"]["structuredContent"]["entries"]
        .as_array()
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["caller_surface"], "stdio");
    assert!(entries[0]["operation_kinds"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("datalog_derivation")));
    assert!(entries[0]["cpu_ms"].is_number());
}

#[test]
fn v1_validation_has_the_same_typed_outcome_over_library_and_stdio() {
    use compute_offload::contracts::inspect_json;
    use serde_json::json;

    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/planner_contract.json")).unwrap();
    let mut invalid = fixture.clone();
    invalid["plan"]["version"] = json!("future-version");
    for request in [fixture, invalid] {
        let expected =
            serde_json::to_value(inspect_json(&serde_json::to_vec(&request).unwrap())).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let rpc = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"validate_plan_v1","arguments":request}});
        writeln!(child.stdin.take().unwrap(), "{rpc}").unwrap();
        let output = wait_with_output_bounded(child);
        assert!(output.status.success());
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["result"]["structuredContent"], expected);
    }
}

#[test]
fn execute_plan_runs_constraint_check_through_real_mcp_binary_when_solver_is_present() {
    if !compute_offload::executors::smt_backend_available() {
        return;
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn offload-mcp");
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "execute_plan",
            "arguments": {
                "operations": [{
                    "operation_id": "prove",
                    "kind": "constraint_check",
                    "input_key": {
                        "script": "(set-logic QF_UF) (declare-const p Bool) (assert (! p :named positive)) (assert (! (not p) :named negative))"
                    }
                }]
            }
        }
    });
    {
        let mut stdin = child.stdin.take().expect("stdin");
        writeln!(stdin, "{request}").expect("write execute_plan request");
    }

    let output = wait_with_output_bounded(child);
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).expect("valid JSON response");
    let receipt = &response["result"]["structuredContent"]["receipts"][0];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(receipt["output"]["status"], "unsat");
    let mut core = receipt["output"]["core"]
        .as_array()
        .expect("unsat core array")
        .iter()
        .map(|value| value.as_str().expect("unsat core claim name"))
        .collect::<Vec<_>>();
    core.sort_unstable();
    assert_eq!(core, ["negative", "positive"]);
    assert!(receipt["output"]["backend_version"].is_string());
}

fn live_call(stdin: &mut impl Write, stdout: &mut impl BufRead, request: &Value) -> Value {
    writeln!(stdin, "{request}").expect("write request");
    stdin.flush().expect("flush request");
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read response");
    serde_json::from_str(&line).expect("valid JSON-RPC response")
}

#[test]
fn real_binary_supports_pre_mrtr_resume_plan_fallback() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn offload-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let _init = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05"}
        }),
    );
    let pending = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "execute_plan", "arguments": {
                "operations": [{
                    "operation_id": "write", "kind": "neural_synthesis",
                    "quality_floor": 0.7, "input_key": {"prompt": "summarize"}
                }]
            }}
        }),
    );
    let pending = &pending["result"]["structuredContent"];
    assert_eq!(pending["status"], "pending_synthesis");

    let resumed = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "resume_plan", "arguments": {
                "request_state": pending["request_state"],
                "results": [{
                    "operation_id": "write",
                    "output": {"text": "done"},
                    "raw_confidence": 0.9,
                    "observed_success": true
                }]
            }}
        }),
    );
    assert_eq!(resumed["result"]["isError"], false);
    assert_eq!(
        resumed["result"]["structuredContent"]["receipts"][0]["operation_id"],
        "write"
    );
    drop(stdin);
    assert!(wait_bounded(&mut child).success());
}

#[test]
fn real_binary_supports_native_mrtr_input_required_and_retry() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn offload-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2026-07-28"}
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2026-07-28");

    let pending = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "execute_plan", "arguments": {
                "session_id": "native-mrtr-session",
                "operations": [{
                    "operation_id": "write", "kind": "neural_synthesis",
                    "quality_floor": 0.7, "input_key": {"prompt": "summarize"}
                }]
            }}
        }),
    );
    assert_eq!(pending["result"]["resultType"], "input_required");
    assert!(pending["result"]["inputRequests"]["write"].is_object());

    let resumed = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "execute_plan",
                "arguments": {},
                "requestState": pending["result"]["requestState"],
                "inputResponses": {
                    "write": {
                        "role": "assistant",
                        "content": {"type": "text", "text": "false"},
                        "model": "fixture"
                    }
                }
            }
        }),
    );
    assert_eq!(resumed["result"]["isError"], false);
    assert_eq!(
        resumed["result"]["structuredContent"]["receipts"][0]["output"]["content"]["text"],
        "false"
    );
    let totals = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "ledger_totals", "arguments": {
                "session_id": "native-mrtr-session"
            }}
        }),
    );
    assert_eq!(
        totals["result"]["structuredContent"]["session_id"],
        "native-mrtr-session"
    );
    assert_eq!(
        totals["result"]["structuredContent"]["calibration_sample_count"],
        0
    );
    drop(stdin);
    assert!(wait_bounded(&mut child).success());
}

#[test]
fn real_binary_mixed_parents_quality_block_and_evidence_labels_match_library() {
    use compute_offload::resumable::{execute_until_synthesis, ExecutionOutcome};
    use compute_offload::{Operation, PlannerConfig};
    use serde_json::json;

    let operations = json!([
        {"operation_id": "reach", "kind": "datalog_derivation", "input_key": {"edges": [["a","b"],["b","c"]]}},
        {"operation_id": "earlier", "kind": "neural_synthesis", "input_key": {"instruction": "name the failing service"}},
        {"operation_id": "write", "kind": "neural_synthesis", "input_key": {
            "instruction": "Write the note.",
            "pairs": {"$from": "reach", "path": "/derived_count"},
            "earlier_note": {"$from": "earlier", "path": "/text"}
        }}
    ]);
    let typed: Vec<Operation> = serde_json::from_value(operations.clone()).unwrap();
    let ExecutionOutcome::PendingSynthesis(expected) =
        execute_until_synthesis(typed, None, PlannerConfig::default())
    else {
        panic!("library must pend");
    };

    let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn offload-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let pending = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "execute_plan", "arguments": {"operations": operations}}
        }),
    );
    let structured = &pending["result"]["structuredContent"];
    assert_eq!(structured["status"], "pending_synthesis");
    let requests = structured["requests"].as_array().unwrap();
    assert_eq!(requests.len(), expected.requests.len());
    for (wire, library) in requests.iter().zip(&expected.requests) {
        assert_eq!(wire["prompt"].as_str().unwrap(), library.prompt);
    }
    let earlier = requests
        .iter()
        .find(|request| request["operation_id"] == "earlier")
        .unwrap();
    assert_eq!(
        earlier["prompt"].as_str().unwrap(),
        expected
            .requests
            .iter()
            .find(|r| r.operation_id == "earlier")
            .unwrap()
            .prompt
    );
    let resumed = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "resume_plan", "arguments": {
                "request_state": structured["request_state"],
                "results": [{"operation_id": "earlier", "output": {"text": "payments is failing"}, "cost": {"quality": 0.9}}]
            }}
        }),
    );
    let write = &resumed["result"]["structuredContent"]["requests"][0];
    assert_eq!(write["operation_id"], "write");
    let prompt = write["prompt"].as_str().unwrap();
    assert!(prompt.contains("payments is failing"), "{prompt}");
    assert!(prompt.contains("model_hypothesis"), "{prompt}");
    assert!(prompt.contains("exact_computation"), "{prompt}");
    assert!(prompt.contains("pairs: 3"), "{prompt}");

    // Explicit require policy with no qualifying route: typed tool failure, no dispatch.
    let blocked = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "execute_plan", "arguments": {"operations": [{
                "operation_id": "hard", "kind": "neural_synthesis", "quality_floor": 0.99,
                "quality_policy": {"mode": "require", "metric": "precision", "minimum": 0.99},
                "input_key": {"prompt": "answer"},
                "candidates": [{"executor": "cheap_model", "model_id": "small", "cost": {"quality": 0.5, "prompt_tokens": 10.0}, "notes": []}]
            }]}}
        }),
    );
    assert_eq!(blocked["result"]["isError"], true);
    assert_eq!(
        blocked["result"]["structuredContent"]["error"]["error"],
        "quality_policy"
    );
    assert_eq!(
        blocked["result"]["structuredContent"]["error"]["detail"]["blocked_operations"][0]
            ["operation_id"],
        "hard"
    );

    // route_operation labels evidence and never calls a hypothesis exact.
    let route = live_call(
        &mut stdin,
        &mut stdout,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "route_operation", "arguments": {"operations": [
                {"operation_id": "reach", "kind": "datalog_derivation", "input_key": {"edges": [["a","b"],["b","c"]]}}
            ]}}
        }),
    );
    let route = &route["result"]["structuredContent"];
    assert!(route["residual_instruction"]
        .as_str()
        .unwrap()
        .contains("exact over their inputs"));
    assert_eq!(route["evidence"][0]["evidence"], "exact_computation");
    assert_eq!(route["evidence"][0]["producer"], "reach");
    assert_eq!(route["omissions"].as_array().unwrap().len(), 0);
    drop(stdin);
    assert!(wait_bounded(&mut child).success());
}

#[test]
fn durable_mcp_frontier_reopens_and_rejects_wrong_scope_invalid_replies_and_replays() {
    use serde_json::json;

    let directory = tempfile::tempdir().expect("new checkpoint fixture");
    let root = directory.path();
    let pending = checkpoint_call(
        root,
        "execute_plan",
        json!({
            "session_id": "durable-session",
            "operations": [
                {"operation_id": "write", "kind": "neural_synthesis",
                 "interpretation": {"synthesis_output_schema": {"type": "boolean"}}},
                {"operation_id": "review", "kind": "neural_synthesis",
                 "input_key": {"first_reply": {"$from": "write", "path": ""}}}
            ]
        }),
    );
    let pending = &pending["structuredContent"];
    assert!(pending["instructions"]
        .as_str()
        .unwrap()
        .contains("original session_id"));
    assert_eq!(
        pending["requests"][0]["output_schema"],
        json!({"type": "boolean"})
    );
    let first_handle = &pending["request_state"];
    assert!(first_handle
        .as_str()
        .unwrap()
        .starts_with("offload-checkpoint:1:"));

    let wrong_scope = checkpoint_call(
        root,
        "checkpoint_status",
        json!({"session_id": "another-session", "request_state": first_handle}),
    );
    assert_eq!(
        wrong_scope["structuredContent"]["error"]["code"],
        "scope_mismatch"
    );

    let invalid = checkpoint_call(
        root,
        "resume_plan",
        json!({
            "session_id": "durable-session", "request_state": first_handle,
            "results": [{"operation_id": "write", "output": "wrong shape"}]
        }),
    );
    assert_eq!(invalid["isError"], true);
    assert_eq!(
        invalid["structuredContent"]["error"]["detail"]["error"],
        "invalid_output"
    );

    let next = checkpoint_call(
        root,
        "resume_plan",
        json!({
            "session_id": "durable-session", "request_state": first_handle,
            "results": [{"operation_id": "write", "output": false}]
        }),
    );
    let next = &next["structuredContent"];
    assert_eq!(next["requests"][0]["operation_id"], "review");
    let next_handle = &next["request_state"];
    assert_ne!(first_handle, next_handle);

    let recovered = checkpoint_call(
        root,
        "checkpoint_status",
        json!({"session_id": "durable-session", "request_state": first_handle}),
    );
    assert_eq!(
        recovered["structuredContent"]["value"]["request_state"],
        *next_handle
    );

    let replay = checkpoint_call(
        root,
        "resume_plan",
        json!({
            "session_id": "durable-session", "request_state": first_handle,
            "results": [{"operation_id": "write", "output": true}]
        }),
    );
    assert_eq!(replay["structuredContent"]["error"]["code"], "stale");

    let finished = checkpoint_rpc(
        root,
        json!({
            "name": "execute_plan",
            "_meta": {"protocolVersion": "2026-07-28"},
            "arguments": {"session_id": "durable-session"},
            "requestState": next_handle,
            "inputResponses": {"review": {
                "model": "test-model", "role": "assistant",
                "content": {"type": "text", "text": "reviewed"}
            }}
        }),
    );
    let run = &finished["structuredContent"];
    assert_eq!(run["receipts"][0]["output"], false);
    assert_eq!(run["receipts"][1]["output"]["content"]["text"], "reviewed");

    let stored = checkpoint_call(
        root,
        "checkpoint_status",
        json!({"session_id": "durable-session", "request_state": first_handle}),
    );
    assert_eq!(stored["structuredContent"]["status"], "finished");
    assert_eq!(stored["structuredContent"]["value"]["value"], *run);
}

#[test]
fn native_mrtr_validates_the_json_value_after_reopening_the_frontier() {
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    for root in [None, Some(directory.path())] {
        let pending = stdio_call(
            root,
            json!({
                "name": "execute_plan",
                "_meta": {"protocolVersion": "2026-07-28"},
                "arguments": {
                    "session_id": "schema-sampling",
                    "operations": [
                        {"operation_id": "boolean", "kind": "neural_synthesis",
                         "interpretation": {"synthesis_output_schema": {"type": "boolean"}}},
                        {"operation_id": "object", "kind": "neural_synthesis",
                         "interpretation": {"synthesis_output_schema": {"type": "object"}}}
                    ],
                },
            }),
        );
        assert_eq!(pending["resultType"], "input_required");
        assert_eq!(
            pending["inputRequests"]["boolean"]["params"]["_meta"]["outputSchema"],
            json!({"type": "boolean"})
        );

        let mut retry = json!({
            "name": "execute_plan",
            "_meta": {"protocolVersion": "2026-07-28"},
            "arguments": {"session_id": "schema-sampling"},
            "requestState": pending["requestState"],
            "inputResponses": {
                "boolean": {
                    "model": "fixture", "role": "assistant",
                    "content": {"type": "text", "text": "not JSON"}
                },
                "object": {
                    "model": "fixture", "role": "assistant",
                    "content": [{"type": "text", "text": "{\"items\": []}"}]
                }
            },
        });
        assert_eq!(stdio_call(root, retry.clone())["isError"], true);
        retry["inputResponses"]["boolean"]["content"]["text"] = json!("false");

        let resumed = stdio_call(root, retry);
        assert_eq!(resumed["isError"], false, "{resumed}");
        let receipts = resumed["structuredContent"]["receipts"].as_array().unwrap();
        let output = |id: &str| {
            &receipts
                .iter()
                .find(|receipt| receipt["operation_id"] == id)
                .unwrap()["output"]
        };
        assert_eq!(output("boolean"), &json!(false));
        assert_eq!(output("object"), &json!({"items": []}));
    }
}

#[test]
fn temporal_schedule_has_the_same_status_through_stdio_and_the_library() {
    use compute_offload::executors::{execute_operations, temporal};
    use compute_offload::{Operation, PlannerConfig};
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    let operation = json!({
        "operation_id": "schedule",
        "kind": "constraint_optimize",
        "input_key": {
            "template": "temporal",
            "tasks": [{"id": "review", "duration": 2, "eligible_agents": ["local"], "pinned_start": 1}],
            "agents": [{"id": "local", "capacity": 1, "availability": [{"start": 1, "end": 5}]}],
            "horizon": 5
        }
    });
    let plan = execute_operations(
        vec![serde_json::from_value::<Operation>(operation.clone()).unwrap()],
        None,
        PlannerConfig::default(),
    );
    let result = checkpoint_call(
        directory.path(),
        "execute_plan",
        json!({"operations": [operation]}),
    );
    assert_eq!(result["isError"], false, "{result}");
    let receipt = &result["structuredContent"]["receipts"][0];
    assert_eq!(receipt["output"], plan.receipts[0].output);
    assert_eq!(receipt["evidence"], json!(plan.receipts[0].evidence));
    if temporal::ARIES_AVAILABLE {
        assert_eq!(receipt["output"]["status"], "optimal");
        assert_eq!(receipt["output"]["objective"]["makespan"], 3);
    } else {
        assert_eq!(receipt["output"]["status"], "unavailable");
    }
}

fn checkpoint_call(root: &std::path::Path, name: &str, arguments: Value) -> Value {
    checkpoint_rpc(
        root,
        serde_json::json!({"name": name, "arguments": arguments}),
    )
}

fn checkpoint_rpc(root: &std::path::Path, params: Value) -> Value {
    stdio_call(Some(root), params)
}

fn stdio_call(checkpoint_root: Option<&std::path::Path>, params: Value) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_offload-mcp"));
    if let Some(root) = checkpoint_root {
        command.env("OFFLOAD_CHECKPOINT_DIR", root);
    } else {
        command.env_remove("OFFLOAD_CHECKPOINT_DIR");
    }
    stdio_tool_rpc(command, params)
}

fn stdio_tool_rpc(mut command: Command, params: Value) -> Value {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn fresh offload-mcp process");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": params
            })
        )
        .unwrap();
    }
    let output = wait_with_output_bounded(child);
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(response["result"].is_object(), "{response}");
    response["result"].clone()
}

fn structured_problem_fixture() -> Value {
    serde_json::json!({
        "version": 1,
        "id": "library-capacity",
        "objective": "Prepare the proposed library capacity",
        "fields": [
            {
                "id": "books",
                "kind": "integer",
                "minimum": "1",
                "observations": [{
                    "basis": "observed",
                    "value": {"kind": "integer", "value": "9007199254740993"},
                    "sources": [{
                        "id": "inventory",
                        "revision": "r1",
                        "extraction": "e1",
                        "locator": {"kind": "whole"}
                    }]
                }]
            },
            {"id": "overflow-room", "kind": "text"}
        ]
    })
}

fn structured_problem_call(
    worker: Option<&std::path::Path>,
    name: &str,
    arguments: Value,
) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_offload-mcp"));
    match worker {
        Some(worker) => command.env("OFFLOAD_CUE_WORKER", worker),
        None => command.env_remove("OFFLOAD_CUE_WORKER"),
    };
    stdio_tool_rpc(
        command,
        serde_json::json!({"name": name, "arguments": arguments}),
    )
}

#[test]
fn structured_problem_reports_unavailable_when_no_worker_is_configured() {
    use serde_json::json;

    for (name, arguments) in [
        ("structured_problem_profile", json!({})),
        (
            "prepare_structured_problem",
            json!({"problem": structured_problem_fixture()}),
        ),
    ] {
        let reply = structured_problem_call(None, name, arguments);
        assert_eq!(reply["isError"], true, "{reply}");
        assert_eq!(
            reply["structuredContent"],
            json!({"status": "error", "error": {"code": "unavailable"}}),
            "{reply}"
        );
    }
}

#[test]
fn structured_problem_call_cannot_supply_a_worker_path() {
    use serde_json::json;

    let reply = structured_problem_call(
        None,
        "prepare_structured_problem",
        json!({"problem": structured_problem_fixture(), "worker_path": "/usr/bin/false"}),
    );
    assert_eq!(reply["isError"], true, "{reply}");
    assert!(reply["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("worker_path"));
}

#[test]
#[ignore = "requires the built CUE executable in OFFLOAD_CUE_WORKER"]
fn installed_cue_profile_has_library_and_mcp_parity() {
    use compute_offload::workers::structured_problem::{
        discover_profile, prepare_problem, StructuredProblem,
    };
    use compute_offload::workers::WorkerCommand;
    use serde_json::json;

    let worker = std::path::PathBuf::from(
        std::env::var_os("OFFLOAD_CUE_WORKER").expect("configure the CUE worker executable"),
    );
    let command = WorkerCommand::new(&worker);
    let fixture = structured_problem_fixture();
    let problem: StructuredProblem = serde_json::from_value(fixture.clone()).unwrap();
    let manifest = discover_profile(Some(&command)).unwrap();
    let preparation = prepare_problem(&problem, Some(&command)).unwrap();

    let advertised =
        structured_problem_call(Some(&worker), "structured_problem_profile", json!({}));
    assert_eq!(advertised["isError"], false, "{advertised}");
    assert_eq!(
        advertised["structuredContent"],
        json!({"status": "available", "manifest": manifest}),
        "{advertised}"
    );
    let reply = structured_problem_call(
        Some(&worker),
        "prepare_structured_problem",
        json!({"problem": fixture}),
    );
    assert_eq!(reply["isError"], false, "{reply}");
    assert_eq!(
        reply["structuredContent"],
        json!({"status": "prepared", "preparation": preparation}),
        "{reply}"
    );
    let fields = &reply["structuredContent"]["preparation"]["fields"];
    assert_eq!(fields[0]["state"], "observed");
    assert_eq!(
        fields[0]["value"],
        json!({"kind": "integer", "value": "9007199254740993"})
    );
    assert_eq!(fields[1]["state"], "missing");
}
