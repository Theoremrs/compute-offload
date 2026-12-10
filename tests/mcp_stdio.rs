//! Scripted stdio session against the real offload-mcp binary (D7 acceptance,
//! extended for the W2 compact route and the W4 ledger tap).

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use serde_json::Value;
use wait_timeout::ChildExt;

const MCP_CHILD_TIMEOUT: Duration = Duration::from_secs(15);

fn drain_pipe(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut reader) = pipe {
            reader
                .read_to_end(&mut bytes)
                .expect("read offload-mcp pipe");
        }
        bytes
    })
}

fn wait_with_output_bounded(mut child: Child) -> Output {
    // Drain stdout/stderr concurrently so responses exceeding the OS pipe
    // capacity (64 KiB on Linux) never block the child before it can exit.
    let stdout = drain_pipe(child.stdout.take());
    let stderr = drain_pipe(child.stderr.take());
    match child
        .wait_timeout(MCP_CHILD_TIMEOUT)
        .expect("wait for offload-mcp")
    {
        Some(status) => Output {
            status,
            stdout: stdout.join().expect("join offload-mcp stdout reader"),
            stderr: stderr.join().expect("join offload-mcp stderr reader"),
        },
        None => {
            let _ = child.kill();
            let _ = child.wait();
            let stdout = stdout.join().expect("join timed-out offload-mcp stdout");
            let _ = stderr.join();
            panic!(
                "offload-mcp did not exit within {:?}; stdout: {}",
                MCP_CHILD_TIMEOUT,
                String::from_utf8_lossy(&stdout)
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
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"offload","arguments":{"text":"which items are in both lists","structured":{"operations":[{"operation_id":"both","kind":"set_intersection","input_key":{"left":["a","b"],"right":["b","c"]}}]}}}}"#,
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

    // Nine requests carried an id; the notification produced no response.
    assert_eq!(responses.len(), 9, "one response per id-bearing request");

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
            "offload",
            "offload_resume",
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
    assert_eq!(entries[0]["cpu_ms"], 0.0);
    assert_eq!(entries[0]["cpu_measurement"], "unobserved");

    // offload: an explicit DAG runs to evidence and a context block.
    let offload = &responses[8]["result"]["structuredContent"];
    assert_eq!(offload["status"], "executed", "{offload}");
    assert_eq!(
        offload["outcomes"][0]["evidence"][0]["operation_id"],
        "both"
    );
    assert!(offload["context"]
        .as_str()
        .unwrap()
        .contains("which items are in both lists"));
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
fn durable_mcp_budget_caps_dispatches_and_cannot_be_widened_on_resume() {
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let operations = json!([
        {"operation_id": "write", "kind": "neural_synthesis"},
        {"operation_id": "review", "kind": "neural_synthesis", "dependencies": ["write"]}
    ]);
    for budget in [
        json!({"max_call": 1}),
        json!({"max_calls": -1}),
        json!(null),
    ] {
        let invalid = checkpoint_call(
            root,
            "execute_plan",
            json!({"operations": operations, "budget": budget}),
        );
        assert_eq!(invalid["isError"], true, "{invalid}");
        assert!(invalid["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("budget"));
    }

    let pending = checkpoint_call(
        root,
        "execute_plan",
        json!({
            "session_id": "limited", "operations": operations,
            "budget": {"max_calls": 1, "max_concurrent": 1}
        }),
    );
    let pending = &pending["structuredContent"];
    assert_eq!(pending["requests"][0]["operation_id"], "write");
    let result = checkpoint_call(
        root,
        "resume_plan",
        json!({
            "session_id": "limited",
            "request_state": pending["request_state"],
            "results": [{"operation_id": "write", "output": "first reply"}],
            "budget": {"max_calls": 2}
        }),
    );
    assert_eq!(result["isError"], true, "{result}");
    let failure = &result["structuredContent"];
    assert_eq!(failure["error"]["error"], "budget");
    assert_eq!(failure["error"]["detail"]["operation_id"], "review");
    assert_eq!(failure["run"]["budget"]["limits"]["max_calls"], 1);
    assert_eq!(
        failure["run"]["budget"]["reservations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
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
fn temporal_schedule_has_the_same_solver_outcome_through_stdio_and_the_library() {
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
        assert_eq!(
            receipt["output"]["solver_fidelity"],
            json!({
                "termination": {"kind": "optimal"},
                "solution_availability": "available",
                "gap": {"state": "exact", "absolute": 0, "unit": "relative_time"},
                "residuals": "validation_only",
                "certificate": "absent",
            })
        );
    } else {
        assert_eq!(receipt["output"]["status"], "unavailable");
        assert_eq!(
            receipt["output"]["solver_fidelity"],
            json!({
                "termination": {"kind": "not_run", "reason": "backend_unavailable"},
                "solution_availability": "not_searched",
                "gap": {"state": "not_applicable"},
                "residuals": "not_applicable",
                "certificate": "absent",
            })
        );
    }
}

#[test]
fn equality_rewrite_executes_the_same_profile_through_stdio_and_the_library() {
    use compute_offload::executors::{execute_operations, ExecutionReceipt};
    use compute_offload::{Operation, PlannerConfig};
    use serde_json::json;

    let operation = json!({
        "operation_id": "rewrite",
        "kind": "equality_rewrite",
        "input_key": {
            "profile": "i64_add_zero_v1",
            "expression": {"add": [{"integer": "9007199254740993"}, {"integer": "0"}]},
            "max_iterations": 4
        }
    });
    let run = execute_operations(
        vec![serde_json::from_value::<Operation>(operation.clone()).unwrap()],
        None,
        PlannerConfig::default(),
    );
    let result = stdio_call(
        None,
        json!({
            "name": "execute_plan",
            "arguments": {"operations": [operation]}
        }),
    );
    assert_eq!(result["isError"], false, "{result}");
    let wire: ExecutionReceipt =
        serde_json::from_value(result["structuredContent"]["receipts"][0].clone()).unwrap();
    assert!(wire.verify_hash());
    assert_eq!(wire.output["status"], "candidate");
    assert_eq!(
        wire.output["candidate"],
        json!({"integer": "9007199254740993"})
    );
    for field in ["profile", "candidate", "assurance"] {
        assert_eq!(wire.output[field], run.receipts[0].output[field]);
    }
    assert_eq!(
        wire.output["extraction"]["term_hash"],
        run.receipts[0].output["extraction"]["term_hash"]
    );
    assert_eq!(wire.evidence, run.receipts[0].evidence);
    assert_eq!(wire.executor_version, run.receipts[0].executor_version);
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

/// CO-CTX-02 over MCP: `execute_plan` admits a synthesis prompt against a
/// host-declared strict limit before it holds budget or hands the prompt to a
/// client. No target tokenizer can cross JSON, so the limit rides the same
/// attested one-token-per-original-byte bound, envelope keys and attestation
/// string `route_operation` already uses, and it is counted by the shared
/// `PromptPolicy` in `src/context.rs` — the server adds no calculator of its own.
mod prompt_admission {
    use std::num::NonZeroU32;

    use compute_offload::context::{
        byte_bound, Admission, PackBasis, PromptEnvelope, PromptPolicy, StrictBasis, TokenCounters,
    };
    use compute_offload::resumable::SynthesisRequest;
    use serde_json::json;

    use super::{
        checkpoint_call, checkpoint_rpc, live_call, stdio_call, wait_bounded, BufReader, Command,
        Stdio, Value,
    };

    /// The policy the wire declares: the byte bound, attested, with the host
    /// framing charged inside the limit and this server's schema instruction
    /// counted as part of the prompt.
    fn policy(limit: u64, envelope: PromptEnvelope) -> PromptPolicy {
        PromptPolicy::strict(limit, StrictBasis::bound(NonZeroU32::MIN, true))
            .with_envelope(envelope)
            .with_schema_projection()
    }

    /// The instruction the transport appends to a schema-constrained prompt.
    /// Spelled out here, rather than borrowed, so this file pins the wire wording
    /// from outside the library: if the formatter drifts, the arithmetic below
    /// stops matching what the host is handed.
    const V0_INSTRUCTION: &str = "\n\nReturn one JSON value matching this schema in a single text block without Markdown fences.\n";

    fn projected(prompt: &str, schema: &Value) -> String {
        format!("{prompt}{V0_INSTRUCTION}{schema}")
    }

    /// The whole message a native client is billed for: the projected prompt plus
    /// the host's own declared framing, which stays in the envelope.
    fn billed(prompt: &str, schema: &Value, envelope: &PromptEnvelope) -> u64 {
        let framing = envelope.overhead().expect("no overflow") + envelope.reserved_output_tokens;
        byte_bound(&projected(prompt, schema)) + framing
    }

    fn framing() -> PromptEnvelope {
        PromptEnvelope {
            stable_prefix_tokens: 120,
            tool_overhead_tokens: 100,
            reserved_output_tokens: 200,
        }
    }

    /// The token options every strict call carries, matching `framing()`.
    fn strict_options(limit: u64) -> Value {
        json!({
            "token_limit": limit,
            "stable_prefix_tokens": 120,
            "tool_overhead_tokens": 100,
            "reserved_output_tokens": 200,
            "tokenizer_attestation": "one_token_per_original_byte_with_framing_included"
        })
    }

    fn attested_execution(limit: u64, operations: Value) -> Value {
        let mut arguments = json!({
            "session_id": "strict-session",
            "operations": operations
        });
        for (key, value) in strict_options(limit).as_object().unwrap() {
            arguments[key] = value.clone();
        }
        stdio_call(
            None,
            json!({"name": "execute_plan", "arguments": arguments}),
        )
    }

    /// The same opt-in declaration, on a native 2026-07-28 client, so the answer
    /// to an admitted frontier is an `input_required` result rather than a
    /// pending fallback.
    fn attested_native(limit: u64, operations: Value) -> Value {
        let mut arguments = json!({
            "session_id": "native-strict",
            "budget": {"max_calls": 4},
            "operations": operations
        });
        for (key, value) in strict_options(limit).as_object().unwrap() {
            arguments[key] = value.clone();
        }
        stdio_call(
            None,
            json!({"name": "execute_plan", "_meta": {"protocolVersion": "2026-07-28"},
                   "arguments": arguments}),
        )
    }

    fn synthesis_chain() -> Value {
        json!([
            {"operation_id": "reach", "kind": "datalog_derivation",
             "input_key": {"edges": [["a", "b"], ["b", "c"]]}},
            {"operation_id": "note", "kind": "neural_synthesis", "dependencies": ["reach"],
             "input_key": {"instruction": "Name the reachable pair.",
                           "closure": {"$from": "reach", "path": "/closure"}}}
        ])
    }

    /// Below the bound: the frontier pends, the prompt the client is handed is
    /// the prompt the shared calculator admitted, and the policy travels with
    /// the resume state as data. Absent options leave the legacy default.
    #[test]
    fn execute_plan_admits_a_prompt_that_fits_the_attested_bound() {
        let mut child = Command::new(env!("CARGO_BIN_EXE_offload-mcp"))
            .env_remove("OFFLOAD_CHECKPOINT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn offload-mcp");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        let _init = live_call(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": "2024-11-05"}}),
        );
        let mut arguments = json!({
            "session_id": "strict-session",
            "operations": synthesis_chain()
        });
        for (key, value) in strict_options(4_000).as_object().unwrap() {
            arguments[key] = value.clone();
        }
        let pending = live_call(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {"name": "execute_plan", "arguments": arguments}}),
        );
        let structured = &pending["result"]["structuredContent"];
        assert_eq!(pending["result"]["isError"], false, "{pending}");
        assert_eq!(structured["status"], "pending_synthesis");
        let prompt = structured["requests"][0]["prompt"]
            .as_str()
            .expect("the synthesis prompt");
        assert!(prompt.contains("[exact_computation]"), "{prompt}");

        // The client was handed exactly the bytes the shared calculator fitted:
        // the bound over the prompt plus the declared envelope, inside the limit.
        assert_eq!(
            policy(4_000, framing()).admit(&TokenCounters::new(), prompt),
            Admission::Fitted {
                tokens: byte_bound(prompt),
                limit: 4_000,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                },
            },
            "the admitted prompt is the dispatched prompt"
        );

        // The policy is data on the resume state, so a restart carries the same
        // limit, basis and envelope without any host closure crossing JSON.
        let state: Value =
            serde_json::from_str(structured["request_state"].as_str().unwrap()).unwrap();
        assert_eq!(
            state["state"]["config"]["prompt_policy"],
            json!({
                "policy": "strict",
                "limit": 4_000,
                "basis": {"basis": "bound", "bytes_per_token": 1, "attested": true},
                "envelope": {
                    "stable_prefix_tokens": 120,
                    "tool_overhead_tokens": 100,
                    "reserved_output_tokens": 200
                },
                "schema_projection": true
            }),
            "{}",
            state["state"]["config"]
        );

        let resumed = live_call(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "resume_plan", "arguments": {
                "session_id": "strict-session",
                "request_state": structured["request_state"],
                "results": [{"operation_id": "note", "output": {"text": "a,c"}}]
            }}}),
        );
        assert_eq!(resumed["result"]["isError"], false, "{resumed}");
        assert_eq!(
            resumed["result"]["structuredContent"]["receipts"][1]["operation_id"],
            "note"
        );

        // No options is still the legacy default: the config carries no policy
        // key at all, so an old checkpoint and an old call decode unchanged.
        let plain = live_call(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "execute_plan", "arguments": {
                "operations": [{"operation_id": "write", "kind": "neural_synthesis",
                                "input_key": "summarize"}]
            }}}),
        );
        let plain_state: Value = serde_json::from_str(
            plain["result"]["structuredContent"]["request_state"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(
            plain_state["state"]["config"]["prompt_policy"].is_null(),
            "{}",
            plain_state["state"]["config"]
        );

        drop(stdin);
        assert!(wait_bounded(&mut child).success());
    }

    /// Above the bound: a typed refusal names what the host must change, it
    /// happens before any dispatch, and the sibling hold this frontier already
    /// took is released rather than recorded as exposure.
    #[test]
    fn execute_plan_refuses_a_prompt_above_the_bound_before_dispatch_or_hold() {
        // The declared envelope is charged inside the limit, so the limit has to
        // cover the small request's framing too before it can admit it.
        let framing = framing();
        let envelope = framing.overhead().expect("no overflow") + framing.reserved_output_tokens;
        let short_prompt = json!({"prompt": "one"}).to_string();
        let long_prompt = json!({"prompt": "x".repeat(400)}).to_string();
        let limit = byte_bound(&short_prompt) + envelope;
        let mut arguments = json!({
            "operations": [
                {"operation_id": "short", "kind": "neural_synthesis",
                 "input_key": {"prompt": "one"}},
                {"operation_id": "long", "kind": "neural_synthesis",
                 "input_key": {"prompt": "x".repeat(400)}}
            ],
            "budget": {"max_calls": 4}
        });
        for (key, value) in strict_options(limit).as_object().unwrap() {
            arguments[key] = value.clone();
        }
        let result = stdio_call(
            None,
            json!({"name": "execute_plan", "arguments": arguments}),
        );
        assert_eq!(result["isError"], true, "{result}");
        let failure = &result["structuredContent"];
        assert_eq!(failure["error"]["error"], "prompt_refused");
        assert_eq!(failure["error"]["detail"]["operation_id"], "long");
        assert_eq!(
            failure["error"]["detail"]["refusal"],
            json!({
                "reason": "needs_more_budget",
                "limit": limit,
                "shortfall": byte_bound(&long_prompt) - byte_bound(&short_prompt)
            })
        );

        let run = &failure["run"];
        let receipts = run["receipts"].as_array().unwrap();
        assert_eq!(
            receipts.len(),
            1,
            "only the refusal is recorded: {receipts:?}"
        );
        assert_eq!(receipts[0]["operation_id"], "long");
        assert_eq!(receipts[0]["evidence"], json!(["unresolved"]));
        assert_eq!(receipts[0]["cost"]["prompt_tokens"], 0.0);
        assert_eq!(receipts[0]["cost"]["completion_tokens"], 0.0);
        assert!(
            run["resolved_inputs"].as_object().unwrap().is_empty(),
            "no prompt reached a client: {}",
            run["resolved_inputs"]
        );
        assert_eq!(
            run["budget"]["reservations"].as_array().unwrap().len(),
            0,
            "the released sibling hold left the books, so a pre-dispatch refusal is not exposure"
        );
        assert_eq!(run["budget"]["limits"]["max_calls"], 4);
    }

    /// Unusable token options are typed tool errors raised before the
    /// operations execute — including on a resume call, where the policy belongs
    /// to the checkpoint and cannot be replaced from the arguments.
    #[test]
    fn execute_plan_rejects_invalid_token_options_before_any_operation_runs() {
        let invalid = [
            ("token_limit", json!(null)),
            ("token_limit", json!(-1)),
            ("token_limit", json!("4000")),
            ("token_limit", json!(1.5)),
            ("token_limit", json!([4000])),
            ("stable_prefix_tokens", json!(null)),
            ("stable_prefix_tokens", json!(-5)),
            ("tool_overhead_tokens", json!(1.5)),
            ("reserved_output_tokens", json!("many")),
            ("tokenizer_attestation", json!(null)),
            ("tokenizer_attestation", json!("all_providers_fit")),
            ("tokenizer_attestation", json!(true)),
        ];
        for (field, value) in invalid {
            // A valid declaration, then one option broken: the rest must not
            // rescue it, and no operation may run on a half-trusted request.
            let mut arguments = json!({
                "operations": [{"operation_id": "reach", "kind": "datalog_derivation",
                                "input_key": {"edges": [["a", "b"], ["b", "c"]]}}]
            });
            for (key, option) in strict_options(4_000).as_object().unwrap() {
                arguments[key] = option.clone();
            }
            arguments[field] = value.clone();
            let result = stdio_call(
                None,
                json!({"name": "execute_plan", "arguments": arguments}),
            );
            assert_eq!(result["isError"], true, "{field}={value}");
            assert!(
                result["structuredContent"].is_null(),
                "{field}={value} must fail as a tool error, not a run: {result}"
            );
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(field), "{text} names {field}");
        }

        // An attestation with no limit attests a bound nobody asked to check.
        let orphan = stdio_call(
            None,
            json!({"name": "execute_plan", "arguments": {
                "operations": [],
                "tokenizer_attestation": "one_token_per_original_byte_with_framing_included"
            }}),
        );
        assert_eq!(orphan["isError"], true);
        assert!(orphan["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("token_limit"));

        // A limit without attestation asks for a strict limit the transport
        // cannot verify: refused rather than dispatched unchecked.
        let unattested = stdio_call(
            None,
            json!({"name": "execute_plan", "arguments": {
                "operations": synthesis_chain(),
                "token_limit": 4000
            }}),
        );
        assert_eq!(unattested["isError"], true, "{unattested}");
        assert!(unattested["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("tokenizer_attestation"));

        // On resume the options are not ignored: the policy is the checkpoint's,
        // so a caller cannot widen, narrow or replace it from the arguments. The
        // refusal names the option and comes before the store is consulted, so
        // even an unknown handle reports the option, not the handle.
        let resume = stdio_call(
            None,
            json!({"name": "resume_plan", "arguments": {
                "session_id": "strict-session",
                "request_state": "offload-checkpoint:1:not-a-real-run:0",
                "results": [],
                "token_limit": 8000,
                "tokenizer_attestation": "one_token_per_original_byte_with_framing_included"
            }}),
        );
        assert_eq!(resume["isError"], true, "{resume}");
        let text = resume["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("token_limit"), "{text}");
        assert!(text.contains("checkpoint"), "{text} says why");
    }

    /// A reservation above the server's sampling ceiling is charged in full but
    /// never asks native sampling for more than that ceiling.
    #[test]
    fn native_sampling_caps_a_large_reservation_at_the_server_ceiling() {
        let mut arguments = json!({
            "session_id": "native-cap",
            "operations": [{"operation_id": "plain", "kind": "neural_synthesis",
                            "input_key": "Does a reach c?"}]
        });
        for (key, value) in strict_options(100_000).as_object().unwrap() {
            arguments[key] = value.clone();
        }
        arguments["reserved_output_tokens"] = json!(4096);
        let pending = stdio_call(
            None,
            json!({"name": "execute_plan", "_meta": {"protocolVersion": "2026-07-28"},
                   "arguments": arguments}),
        );
        assert_eq!(pending["resultType"], "input_required", "{pending}");
        assert_eq!(
            pending["inputRequests"]["plain"]["params"]["maxTokens"], 2048,
            "{pending}"
        );
    }

    /// Native MCP sampling hands the client exactly the bytes admission counted,
    /// including this server's schema instruction, so a host never has to price a
    /// string only the transport can measure. The host's own framing stays in the
    /// envelope it declared, and is charged once.
    #[test]
    fn native_sampling_sends_exactly_the_admitted_message() {
        let plain_text = "Does a reach c?";
        let schema_text = "Is the graph connected?";
        let schema = json!({"type": "boolean"});
        let envelope = framing();
        let host_framing =
            envelope.overhead().expect("no overflow") + envelope.reserved_output_tokens;
        // The limit is set from what the host will actually be billed for.
        let limit = billed(schema_text, &schema, &envelope);
        let operations = json!([
            {"operation_id": "plain", "kind": "neural_synthesis", "input_key": plain_text},
            {"operation_id": "boolean", "kind": "neural_synthesis",
             "input_key": schema_text,
             "interpretation": {"synthesis_output_schema": schema}}
        ]);
        let pending = attested_native(limit, operations.clone());
        assert_eq!(pending["resultType"], "input_required", "{pending}");
        for operation_id in ["plain", "boolean"] {
            assert_eq!(
                pending["inputRequests"][operation_id]["params"]["maxTokens"],
                envelope.reserved_output_tokens,
                "the sampling request cannot authorize more output than was reserved"
            );
        }

        // The unconstrained message is byte-for-byte the admitted prompt.
        let plain = pending["inputRequests"]["plain"]["params"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("a sampling message");
        assert_eq!(plain, plain_text);
        assert_eq!(
            policy(limit, envelope).admit(&TokenCounters::new(), plain),
            Admission::Fitted {
                tokens: byte_bound(plain_text),
                limit,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            },
            "a schema-free request is admitted on its own bytes"
        );

        // The schema message carries the instruction, and the emitted text is
        // exactly the projection — audited the way a host would, by re-measuring
        // the bytes it was handed rather than trusting an internal figure.
        let boolean = pending["inputRequests"]["boolean"]["params"]["messages"][0]["content"]
            ["text"]
            .as_str()
            .expect("a sampling message");
        assert_eq!(boolean, projected(schema_text, &schema));
        assert_ne!(
            boolean, schema_text,
            "the counted message is the whole message"
        );
        assert_eq!(
            pending["inputRequests"]["boolean"]["params"]["_meta"]["outputSchema"], schema,
            "the client is still told what its reply is validated against"
        );
        assert_eq!(
            policy(limit, envelope).admit(&TokenCounters::new(), boolean),
            Admission::Fitted {
                tokens: byte_bound(boolean),
                limit,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            },
            "the emitted message itself fits the declared limit, instruction included"
        );
        assert_eq!(
            byte_bound(boolean) + host_framing,
            limit,
            "the instruction is not charged a second time inside the envelope"
        );

        // One byte less and the same message no longer fits: the refusal lands
        // before any sampling request is issued at all.
        let short = attested_native(limit - 1, operations);
        assert_eq!(short["isError"], true, "{short}");
        assert_eq!(
            short["structuredContent"]["error"]["error"],
            "prompt_refused"
        );
        assert_eq!(
            short["structuredContent"]["error"]["detail"]["refusal"]["reason"],
            "needs_more_budget"
        );
        assert!(
            short["structuredContent"].get("inputRequests").is_none(),
            "no message left the admission boundary: {}",
            short["structuredContent"]
        );
        assert!(
            short["structuredContent"]["run"]["budget"]["reservations"]
                .as_array()
                .unwrap()
                .is_empty(),
            "the plain sibling's hold was released, not recorded as exposure"
        );
    }

    /// The projection is per operation, not a run-wide pad: every figure tracks
    /// the operation's own schema, and a plain request in the same frontier is
    /// never charged for another operation's schema bytes.
    #[test]
    fn mixed_schemas_are_admitted_per_operation_without_a_run_wide_pad() {
        let plain_text = "summarize";
        let plain_prompt = json!({"prompt": plain_text}).to_string();
        let schema_text = "Is the graph connected?";
        let small = json!({"type": "boolean"});
        let wide = json!({
            "type": "object",
            "properties": {"note": {"type": "string", "description": "x".repeat(400)}}
        });
        let envelope = framing();
        let host_framing =
            envelope.overhead().expect("no overflow") + envelope.reserved_output_tokens;
        // A limit with exactly the plain request's own room: prompt bytes plus the
        // host framing, nothing borrowed from another operation's schema.
        let limit = byte_bound(&plain_prompt) + host_framing;

        // A frontier holding one request that fits and one that cannot is refused
        // on the schema-bearing operation only.
        let mixed = attested_native(
            limit,
            json!([
                {"operation_id": "plain", "kind": "neural_synthesis",
                 "input_key": {"prompt": plain_text}},
                {"operation_id": "wide", "kind": "neural_synthesis",
                 "input_key": schema_text,
                 "interpretation": {"synthesis_output_schema": wide}}
            ]),
        );
        assert_eq!(mixed["isError"], true, "{mixed}");
        let mixed_refusal = &mixed["structuredContent"]["error"]["detail"];
        assert_eq!(mixed_refusal["operation_id"], "wide", "{mixed_refusal}");
        assert_eq!(mixed_refusal["refusal"]["reason"], "needs_more_budget");

        // The same operation alone refuses with the identical figure, so the
        // plain sibling's presence neither padded nor changed it: there is no
        // run-wide maximum in the count.
        let alone = attested_native(
            limit,
            json!([{"operation_id": "wide", "kind": "neural_synthesis",
                    "input_key": schema_text,
                    "interpretation": {"synthesis_output_schema": wide}}]),
        );
        assert_eq!(
            alone["structuredContent"]["error"]["detail"]["refusal"], mixed_refusal["refusal"],
            "the shortfall belongs to the operation's own schema"
        );

        // The plain request alone is admissible at that same limit: it pays for
        // its own bytes and its envelope, never for the wide schema.
        let plain = attested_native(
            limit,
            json!([{"operation_id": "plain", "kind": "neural_synthesis",
                    "input_key": {"prompt": plain_text}}]),
        );
        assert_eq!(plain["resultType"], "input_required", "{plain}");
        let emitted = plain["inputRequests"]["plain"]["params"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("a sampling message");
        assert_eq!(emitted, plain_prompt);
        assert_eq!(byte_bound(emitted) + host_framing, limit);
        assert_eq!(
            policy(limit, envelope).admit(&TokenCounters::new(), emitted),
            Admission::Fitted {
                tokens: byte_bound(&plain_prompt),
                limit,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            },
            "the plain request fits the limit it was sized for"
        );

        // Each schema needs exactly its own room: the difference between two
        // refusals under one limit is the difference between the two projected
        // messages, to the byte.
        let small_refused = attested_native(
            1,
            json!([{"operation_id": "boolean", "kind": "neural_synthesis",
                    "input_key": schema_text,
                    "interpretation": {"synthesis_output_schema": small}}]),
        );
        let wide_refused = attested_native(
            1,
            json!([{"operation_id": "boolean", "kind": "neural_synthesis",
                    "input_key": schema_text,
                    "interpretation": {"synthesis_output_schema": wide}}]),
        );
        let gap = |response: &Value| {
            response["structuredContent"]["error"]["detail"]["refusal"]["shortfall"]
                .as_u64()
                .expect("a shortfall")
        };
        assert_eq!(
            gap(&wide_refused) - gap(&small_refused),
            byte_bound(&projected(schema_text, &wide))
                - byte_bound(&projected(schema_text, &small)),
            "{small_refused} / {wide_refused}"
        );
    }

    /// A pre-MRTR client is admitted against the projected message, so opting in
    /// protects a later transport upgrade, while the string it is handed stays the
    /// unchanged v0 text.
    #[test]
    fn a_pre_mrtr_reply_is_admitted_on_the_projection_but_sent_the_v0_string() {
        let schema_text = "Is the graph connected?";
        let schema = json!({"type": "boolean"});
        let envelope = framing();
        let host_framing =
            envelope.overhead().expect("no overflow") + envelope.reserved_output_tokens;
        let operations = json!([{"operation_id": "boolean", "kind": "neural_synthesis",
                                 "input_key": schema_text,
                                 "interpretation": {"synthesis_output_schema": schema}}]);

        // A limit with room for the bare prompt and the host's framing, but not
        // for the instruction, is refused — even though this transport would have
        // sent the shorter text: the run guards the upgrade.
        let bare_room = byte_bound(schema_text) + host_framing;
        let refused = attested_execution(bare_room, operations.clone());
        assert_eq!(refused["isError"], true, "{refused}");
        let refusal = &refused["structuredContent"]["error"]["detail"]["refusal"];
        assert_eq!(refusal["reason"], "needs_more_budget");
        assert_eq!(
            refusal["limit"], bare_room,
            "the bare-prompt limit is the one that was declared"
        );
        assert_eq!(
            refusal["shortfall"],
            byte_bound(&projected(schema_text, &schema)) - byte_bound(schema_text),
            "the gap is exactly the instruction the transport appends"
        );

        // With the projected room it pends, and the fallback request keeps the
        // bare prompt plus a separate output_schema, exactly as before.
        let pending = attested_execution(billed(schema_text, &schema, &envelope), operations);
        let structured = &pending["structuredContent"];
        assert_eq!(structured["status"], "pending_synthesis", "{pending}");
        let request = &structured["requests"][0];
        assert_eq!(request["prompt"], schema_text, "the v0 string is unchanged");
        assert_eq!(request["output_schema"], schema);
        assert_eq!(
            request["reserved_output_tokens"],
            envelope.reserved_output_tokens
        );
        let decoded: SynthesisRequest =
            serde_json::from_value(request.clone()).expect("a v0 request decodes");
        assert_eq!(
            decoded.sampling_prompt(),
            projected(schema_text, &schema),
            "the same formatter produces the native message from these very bytes"
        );
    }

    /// A native retry replays the original call's arguments, prompt options
    /// included. Those options are ignored rather than refused — refusing would
    /// break every legitimate retry — and the checkpointed limit still governs, so
    /// a replayed wider limit cannot widen the run. An explicit `resume_plan` call
    /// is refused instead, and leaves the frontier usable.
    #[test]
    fn a_native_retry_replays_its_options_and_still_cannot_widen_the_run() {
        let directory = tempfile::tempdir().expect("new checkpoint fixture");
        let root = directory.path();
        let schema = json!({"type": "boolean"});
        let first_prompt = "Is the graph connected?";
        // Sized to the first projected message plus the host framing, and nothing
        // more, so the second frontier — which carries a 600-byte reply payload —
        // cannot fit under it.
        let envelope = framing();
        let limit = billed(first_prompt, &schema, &envelope);
        let mut arguments = json!({
            "session_id": "retry-session",
            "budget": {"max_calls": 4},
            "operations": [
                {"operation_id": "boolean", "kind": "neural_synthesis",
                 "input_key": first_prompt,
                 "interpretation": {"synthesis_output_schema": schema}},
                {"operation_id": "review", "kind": "neural_synthesis",
                 "dependencies": ["boolean"],
                 "input_key": {"answer": {"$from": "boolean", "path": ""},
                               "padding": "z".repeat(600)}}
            ]
        });
        for (key, value) in strict_options(limit).as_object().unwrap() {
            arguments[key] = value.clone();
        }
        let opened = checkpoint_rpc(
            root,
            json!({"name": "execute_plan", "_meta": {"protocolVersion": "2026-07-28"},
                   "arguments": arguments}),
        );
        assert_eq!(opened["resultType"], "input_required", "{opened}");
        let handle = &opened["requestState"];
        assert_eq!(
            opened["inputRequests"]["boolean"]["params"]["messages"][0]["content"]["text"]
                .as_str()
                .expect("a sampling message"),
            projected(first_prompt, &schema)
        );
        assert_eq!(
            policy(limit, envelope).admit(
                &TokenCounters::new(),
                projected(first_prompt, &schema).as_str()
            ),
            Admission::Fitted {
                tokens: byte_bound(&projected(first_prompt, &schema)),
                limit,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            },
            "the first frontier fits the limit it declared, instruction included"
        );

        // An explicit resume with prompt options is a typed tool error, raised
        // before the store is consulted, so it costs no revision.
        let explicit = checkpoint_call(
            root,
            "resume_plan",
            json!({
                "session_id": "retry-session", "request_state": handle,
                "token_limit": 100_000,
                "results": [{"operation_id": "boolean", "output": true}]
            }),
        );
        assert_eq!(explicit["isError"], true, "{explicit}");
        assert!(explicit["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("token_limit"));
        let still_pending = checkpoint_call(
            root,
            "checkpoint_status",
            json!({"session_id": "retry-session", "request_state": handle}),
        );
        assert_eq!(
            still_pending["structuredContent"]["status"], "pending",
            "the refused attempt left the frontier usable: {still_pending}"
        );

        // The retry replays the original arguments, widened in hope. A fresh
        // process stands in for a restart, so the policy has to come back off the
        // checkpoint rather than off these arguments.
        let mut replayed = arguments.clone();
        replayed["token_limit"] = json!(100_000);
        let retried = checkpoint_rpc(
            root,
            json!({
                "name": "execute_plan",
                "_meta": {"protocolVersion": "2026-07-28"},
                "arguments": replayed,
                "requestState": handle,
                "inputResponses": {"boolean": {
                    "model": "test-model", "role": "assistant",
                    "content": {"type": "text", "text": "true"}
                }}
            }),
        );
        let failure = &retried["structuredContent"];
        assert_eq!(retried["isError"], true, "{retried}");
        assert_eq!(failure["error"]["error"], "prompt_refused", "{failure}");
        assert_eq!(failure["error"]["detail"]["operation_id"], "review");
        assert_eq!(
            failure["error"]["detail"]["refusal"]["limit"], limit,
            "the checkpointed limit refused the retry, not the 100_000 it replayed"
        );
        assert_eq!(
            failure["error"]["detail"]["refusal"]["reason"],
            "needs_more_budget"
        );
        let reservations = failure["run"]["budget"]["reservations"].as_array().unwrap();
        assert_eq!(reservations.len(), 1, "{reservations:?}");
        assert_eq!(
            reservations[0]["state"], "reconciled",
            "the answered request was paid"
        );
        assert_eq!(reservations[0]["reservation"]["operation_id"], "boolean");
        assert_eq!(
            failure["run"]["budget"]["limits"]["max_calls"], 4,
            "the retry's replayed arguments changed nothing about the run"
        );

        // The refusal is terminal for the run, and it is recorded as a refusal,
        // not as a dispatch that produced no value.
        let stored = checkpoint_call(
            root,
            "checkpoint_status",
            json!({"session_id": "retry-session", "request_state": handle}),
        );
        assert_eq!(stored["structuredContent"]["status"], "finished");
        assert_eq!(
            stored["structuredContent"]["value"]["value"]["error"]["error"],
            "prompt_refused"
        );
        assert!(
            stored["structuredContent"]["value"]["value"]["run"]["receipts"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|receipt| receipt["output"].get("prompt_refused").is_some())
                .all(|receipt| receipt["operation_id"] == "review"),
            "only the refused frontier carries a refusal receipt"
        );
    }
    /// The checkpointed policy governs every later frontier: the reply that
    /// widens a prompt past the declared limit is refused on resume, before
    /// dispatch and without exposure, and the run cannot be resumed again past
    /// that boundary.
    #[test]
    fn the_checkpointed_policy_admits_the_resumed_frontier_and_refuses_a_wider_one() {
        let directory = tempfile::tempdir().expect("new checkpoint fixture");
        let root = directory.path();
        let pending = checkpoint_call(
            root,
            "execute_plan",
            json!({
                "session_id": "strict-durable",
                "budget": {"max_calls": 4},
                "token_limit": 64,
                "tokenizer_attestation": "one_token_per_original_byte_with_framing_included",
                "reserved_output_tokens": 1,
                "operations": [
                    {"operation_id": "write", "kind": "neural_synthesis"},
                    {"operation_id": "review", "kind": "neural_synthesis",
                     "dependencies": ["write"],
                     "input_key": {"first_reply": {"$from": "write", "path": ""}}}
                ]
            }),
        );
        let pending = &pending["structuredContent"];
        assert_eq!(pending["requests"][0]["operation_id"], "write");
        let first_prompt = pending["requests"][0]["prompt"].as_str().unwrap();
        let envelope = PromptEnvelope {
            reserved_output_tokens: 1,
            ..PromptEnvelope::default()
        };
        assert_eq!(
            policy(64, envelope).admit(&TokenCounters::new(), first_prompt),
            Admission::Fitted {
                tokens: byte_bound(first_prompt),
                limit: 64,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            },
            "the first frontier was admitted under the declared bound"
        );
        let handle = &pending["request_state"];

        // A resume cannot swap the checkpointed policy for a wider one, and the
        // rejected call leaves the frontier usable.
        let widened = checkpoint_call(
            root,
            "resume_plan",
            json!({
                "session_id": "strict-durable", "request_state": handle,
                "token_limit": 100_000,
                "tokenizer_attestation": "one_token_per_original_byte_with_framing_included",
                "results": [{"operation_id": "write", "output": {"text": "z".repeat(300)}}]
            }),
        );
        assert_eq!(widened["isError"], true, "{widened}");
        assert!(widened["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("token_limit"));

        let resumed = checkpoint_call(
            root,
            "resume_plan",
            json!({
                "session_id": "strict-durable", "request_state": handle,
                "results": [{"operation_id": "write", "output": {"text": "z".repeat(300)}}]
            }),
        );
        assert_eq!(resumed["isError"], true, "{resumed}");
        assert_eq!(
            resumed["structuredContent"]["error"]["error"],
            "prompt_refused"
        );
        assert_eq!(
            resumed["structuredContent"]["error"]["detail"]["operation_id"],
            "review"
        );
        assert_eq!(
            resumed["structuredContent"]["error"]["detail"]["refusal"]["reason"],
            "needs_more_budget",
            "the persisted limit, not a fresh one, refused the resumed frontier"
        );
        let run = &resumed["structuredContent"]["run"];
        let receipts = run["receipts"].as_array().unwrap();
        let refusal = receipts
            .iter()
            .find(|receipt| receipt["output"].get("prompt_refused").is_some())
            .expect("a refusal receipt");
        assert_eq!(refusal["operation_id"], "review");
        assert_eq!(refusal["evidence"], json!(["unresolved"]));
        assert_eq!(refusal["cost"]["prompt_tokens"], 0.0);
        assert_eq!(
            receipts.len(),
            2,
            "the correlated reply plus the refusal, and no further dispatch: {receipts:?}"
        );
        let reservations = run["budget"]["reservations"].as_array().unwrap();
        assert!(
            reservations
                .iter()
                .all(|record| record["reservation"]["operation_id"] == "write"
                    && record["state"] == "reconciled"),
            "{reservations:?} the refused frontier took no hold, so it leaves no exposure"
        );

        // The refusal is terminal for that run: the checkpoint records the
        // blocked outcome rather than an resumable frontier or a paid dispatch.
        let stored = checkpoint_call(
            root,
            "checkpoint_status",
            json!({"session_id": "strict-durable", "request_state": handle}),
        );
        assert_eq!(stored["structuredContent"]["status"], "finished");
        assert_eq!(stored["structuredContent"]["value"]["status"], "blocked");
        assert_eq!(
            stored["structuredContent"]["value"]["value"]["error"]["error"],
            "prompt_refused"
        );
    }
}

/// One call to a fresh store-less server, with or without a state key.
fn keyed_call(state_key: Option<&str>, params: Value) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_offload-mcp"));
    command.env_remove("OFFLOAD_CHECKPOINT_DIR");
    match state_key {
        Some(key) => command.env("OFFLOAD_STATE_KEY", key),
        None => command.env_remove("OFFLOAD_STATE_KEY"),
    };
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
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})
        )
        .unwrap();
    }
    let output = wait_with_output_bounded(child);
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    response["result"].clone()
}

/// Without a durable store the caller holds the whole resume state. Its digest
/// only detects corruption, so a caller can lower a quality floor and
/// re-digest. A server given `OFFLOAD_STATE_KEY` signs the token it hands out
/// and refuses any token it did not sign, edited or not.
#[test]
fn a_keyed_server_refuses_a_portable_request_state_it_did_not_sign() {
    const KEY: &str = "a host secret of at least thirty-two bytes";
    let execute = serde_json::json!({"name": "execute_plan", "arguments": {
        "operations": [{
            "operation_id": "write", "kind": "neural_synthesis",
            "quality_floor": 0.7, "input_key": {"prompt": "summarize"}
        }]
    }});
    let resume = |key: Option<&str>, request_state: &str| {
        keyed_call(
            key,
            serde_json::json!({"name": "resume_plan", "arguments": {
                "request_state": request_state,
                "results": [{
                    "operation_id": "write", "output": {"text": "done"},
                    "raw_confidence": 0.9, "observed_success": true
                }]
            }}),
        )
    };
    // Lower every quality floor in the state and re-digest it, as a caller can.
    let edit = |portable: &str| {
        fn lower(value: &mut Value) -> usize {
            match value {
                Value::Object(map) => map
                    .iter_mut()
                    .map(|(key, child)| {
                        if key == "quality_floor" && child.is_number() {
                            *child = serde_json::json!(0.0);
                            1
                        } else {
                            lower(child)
                        }
                    })
                    .sum(),
                Value::Array(items) => items.iter_mut().map(lower).sum(),
                _ => 0,
            }
        }
        let mut envelope: Value = serde_json::from_str(portable).unwrap();
        assert!(
            lower(&mut envelope["state"]) > 0,
            "the state carries a floor"
        );
        envelope["digest"] =
            serde_json::json!(compute_offload::graph::stable_hash(&envelope["state"]));
        envelope.to_string()
    };

    // The unkeyed server accepts the edited, re-digested state: the gap.
    let unsigned = keyed_call(None, execute.clone());
    let unsigned = unsigned["structuredContent"]["request_state"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!unsigned.starts_with("offload-signed:"));
    assert_eq!(resume(None, &edit(&unsigned))["isError"], false);

    // The keyed server signs, and resumes what it signed.
    let signed = keyed_call(Some(KEY), execute.clone());
    let signed = signed["structuredContent"]["request_state"]
        .as_str()
        .unwrap()
        .to_string();
    let (mac, inner) = signed
        .strip_prefix("offload-signed:1:")
        .and_then(|rest| rest.split_once(':'))
        .expect("a keyed server hands out a signed token");
    assert_eq!(mac.len(), 64);
    assert_eq!(resume(Some(KEY), &signed)["isError"], false);

    // Edited under the old signature, stripped of it, or signed by another key.
    for (token, why) in [
        (format!("offload-signed:1:{mac}:{}", edit(inner)), "edited"),
        (inner.to_string(), "unsigned"),
        (
            signed.replace(mac, &format!("０{}", "0".repeat(61))),
            "non-ASCII tag",
        ),
        (signed.replace(mac, &"g".repeat(64)), "non-hex tag"),
        (signed.replace(mac, &"0".repeat(64)), "wrong signature"),
    ] {
        let refused = resume(Some(KEY), &token);
        assert_eq!(refused["isError"], true, "{why}: {refused}");
        assert!(
            refused.to_string().contains("not signed by this server"),
            "{why}: {refused}"
        );
    }
    let refused = resume(Some("another host secret, also thirty-two bytes"), &signed);
    assert_eq!(refused["isError"], true, "{refused}");

    // A key too short to be a secret is refused rather than used.
    let weak = keyed_call(Some("short"), execute);
    assert_eq!(weak["isError"], true, "{weak}");
    assert!(weak.to_string().contains("at least 32 bytes"), "{weak}");
}

#[test]
fn portable_resume_returns_structured_evidence_for_rejected_metering() {
    use serde_json::json;

    let pending = keyed_call(
        None,
        json!({"name": "execute_plan", "arguments": {
            "operations": [{"operation_id": "write", "kind": "neural_synthesis"}],
            "budget": {"max_calls": 1}
        }}),
    );
    let token = pending["structuredContent"]["request_state"]
        .as_str()
        .unwrap();
    let state: Value = serde_json::from_str(token).unwrap();
    let refused = keyed_call(
        None,
        json!({"name": "resume_plan", "arguments": {
            "request_state": token,
            "results": [{
                "operation_id": "write",
                "output": "not an accepted result",
                "cost": {"prompt_tokens": 100, "cpu_ms": -1}
            }]
        }}),
    );
    assert_eq!(refused["isError"], true);
    let error = &refused["structuredContent"]["error"];
    assert_eq!(error["error"], "rejected_metering");
    let evidence = &error["detail"]["accounting_evidence"];
    assert_eq!(
        evidence["reservation_id"],
        state["state"]["pending_reservations"][0]["reservation_id"]
    );
    assert_eq!(evidence["reported_cost"]["prompt_tokens"], 100.0);
    assert!(!refused.to_string().contains("not an accepted result"));
}

#[test]
fn frontend_frontiers_use_the_existing_signed_or_durable_mcp_resume_route() {
    use serde_json::json;

    let arguments = json!({
        "text": "Compute the overlap and explain it.",
        "session_id": "mixed-frontend",
        "structured": {"operations": [
            {"operation_id": "overlap", "kind": "set_intersection",
             "input_key": {"left": ["x", "y"], "right": ["y"]}},
            {"operation_id": "explain", "kind": "neural_synthesis", "dependencies": ["overlap"]}
        ]}
    });
    let replies = json!([{"operation_id": "explain", "output": {"text": "y appears in both"}}]);
    let key = Some("a frontend key of at least thirty-two bytes");
    let temp = tempfile::tempdir().unwrap();
    for (durable, prefix) in [(false, "offload-signed:"), (true, "offload-checkpoint:")] {
        let call = |name, arguments| {
            if durable {
                checkpoint_call(temp.path(), name, arguments)
            } else {
                keyed_call(key, json!({"name": name, "arguments": arguments}))
            }
        };
        let started = call("offload", arguments.clone());
        assert_eq!(started["isError"], false, "{started}");
        let outcome = &started["structuredContent"]["outcomes"][0];
        assert_eq!(
            outcome["evidence"][0]["value"]["intersection"],
            json!(["y"])
        );
        let frontier = &outcome["pending_synthesis"];
        assert_eq!(frontier["requests"][0]["operation_id"], "explain");
        let state = frontier["request_state"]
            .as_str()
            .expect("protected continuation");
        assert!(state.starts_with(prefix));
        if durable {
            let wrong_scope = call(
                "resume_plan",
                json!({
                    "session_id": "different-frontend", "request_state": state, "results": replies
                }),
            );
            assert_eq!(
                wrong_scope["structuredContent"]["error"]["code"],
                "scope_mismatch"
            );
        }
        let finished = call(
            "resume_plan",
            json!({
                "session_id": "mixed-frontend", "request_state": state, "results": replies
            }),
        );
        assert_eq!(finished["isError"], false, "{finished}");
        let receipts = finished["structuredContent"]["receipts"]
            .as_array()
            .unwrap();
        assert_eq!(receipts.len(), 2);
        assert_eq!(
            receipts[0]["receipt_hash"],
            outcome["run"]["receipts"][0]["receipt_hash"]
        );
    }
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
            {"id": "overflow-room", "kind": "text"},
            {"id": "reserve", "kind": "integer", "default": {"value": {"kind": "integer", "value": "5"}}},
            {
                "id": "demand",
                "kind": "integer",
                "default": {"value": {"kind": "integer", "value": "5"}},
                "observations": [{"basis": "uncertain", "value": {"kind": "integer", "value": "12"}}]
            }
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

    let profile = structured_problem_call(
        None,
        "structured_problem_profile",
        json!({"worker_path": "/usr/bin/false"}),
    );
    assert_eq!(profile["isError"], true, "{profile}");
    assert!(profile["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("takes no arguments"));
}

#[test]
fn structured_problem_refuses_relative_worker_env_path() {
    use serde_json::json;

    let reply = structured_problem_call(
        Some(std::path::Path::new("compute-offload-cue-worker")),
        "structured_problem_profile",
        json!({}),
    );
    assert_eq!(reply["isError"], true, "{reply}");
    assert_eq!(
        reply["structuredContent"],
        json!({
            "status": "error",
            "error": {"code": "transport", "detail": {"code": "invalid_command"}}
        }),
        "{reply}"
    );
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
    assert_eq!(fields[2]["state"], "defaulted");
    assert_eq!(fields[2]["value"], json!({"kind": "integer", "value": "5"}));
    assert_eq!(fields[3]["state"], "uncertain");
    assert!(fields[3]["value"].is_null());
}
