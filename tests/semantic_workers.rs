//! Public Rust entry-point tests. The default suite uses a protocol fixture;
//! ignored profiles require the real independently installed Python engines.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use compute_offload::budget::{BudgetLedger, BudgetLimits, ReservationState, SpendKind};
use compute_offload::contracts::{
    validate_request, BackendRef, ResultOutcome, ScopeId, ValidatedPlan,
};
use compute_offload::workers::{
    execute_semantic_filter, execute_semantic_map, execute_semantic_map_durable, CompletionRequest,
    FilterExecution, FilterRequest, MapExecution, MapRequest, WorkerCommand, WorkerError,
    WorkerInference, WorkerModel, WorkerProfile,
};
use compute_offload::CostEstimate;
use serde_json::{json, Value};

const LOTUS: &str = "aa81339c813e828bc2e4f51d4209a853c81ce7a2";
const PALIMPZEST: &str = "807ed301c4d2457ef304647e6095184556bd1e83";

struct FixtureInference {
    calls: AtomicUsize,
    outage: bool,
}

impl FixtureInference {
    fn new(outage: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outage,
        }
    }
}

impl WorkerInference for FixtureInference {
    fn estimate(
        &self,
        _: &WorkerModel,
        request: &CompletionRequest,
    ) -> Result<CostEstimate, String> {
        Ok(CostEstimate {
            prompt_tokens: 3_000.0,
            completion_tokens: request.max_tokens as f64,
            ..CostEstimate::default()
        })
    }

    fn complete(
        &self,
        model: &WorkerModel,
        request: &CompletionRequest,
        remaining: Duration,
    ) -> Result<Value, String> {
        assert!(!remaining.is_zero());
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.outage {
            return Err("fixture provider unavailable".into());
        }
        let prompt = &request.messages.last().unwrap().content;
        if model.alias == "lotus-map-fixture" {
            let marker = ["alpha-keep", "beta-drop", "gamma-drop", "delta-keep"]
                .iter()
                .find(|marker| prompt.contains(**marker))
                .expect("a fixture row text is always one of the known markers");
            return Ok(json!({
                "id": "fixture-completion", "object": "chat.completion", "created": 1,
                "model": model.alias,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": format!("mapped-{marker}")}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25}
            }));
        }
        let keep = prompt.contains("alpha-keep") || prompt.contains("delta-keep");
        let answer = if keep ^ (model.alias == "inverted") {
            "True"
        } else {
            "False"
        };
        let content = if model.alias == "lotus-fixture" {
            format!("Answer: {answer}")
        } else {
            format!("ANSWER: {}\n---", answer.to_uppercase())
        };
        Ok(json!({
            "id": "fixture-completion", "object": "chat.completion", "created": 1,
            "model": model.alias,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25}
        }))
    }
}

fn fixture(backend: &str, revision: &str) -> (ValidatedPlan, FilterRequest) {
    let source = json!({"id":"collection","revision":"immutable","extraction":"text-v1","locator":{"kind":"whole"}});
    let input = json!({"id":"in","scope":"fixture","snapshot":"snapshot-a","adapter":"fixture","schema":"rows"});
    let output = json!({"id":"out","scope":"fixture","snapshot":"snapshot-b","adapter":"fixture","schema":"rows"});
    let operator = json!({"namespace":"compute_offload","name":"semantic_filter","version":1});
    let plan = json!({
        "plan": {
            "version": "1", "identity": {"run":"run","plan":"plan","revision":1}, "scope":"fixture",
            "schemas": [
                {"id":"handle","document":{"type":"object"}},
                {"id":"rows","document":{"type":"array","items":{
                    "type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"}},
                    "required":["id","text"],"additionalProperties":false
                }}}
            ],
            "sources":[source],"relations":[input],
            "operations":[{
                "id":"filter","operator":operator,"input":input,"input_schema":"handle","output_schema":"rows",
                "output_relation":output,"output_shape":"rows",
                "parameters":{"predicate":"Filter for records ending in -keep."},
                "dependencies":[],"effect":"scoped_read","capabilities":["inference.chat"],
                "quality":{"mode":"exploratory"},"coverage":"full"
            }],
            "fragments":[{
                "id":"semantic","backend":{"id":backend,"version":revision},
                "operations":["filter"],"materialized_outputs":["filter"]
            }]
        },
        "operators":[{
            "operator":operator,"parameter_schema":{"type":"object"},"effects":["scoped_read"],
            "required_capabilities":["inference.chat"]
        }]
    });
    let request = json!({
        "invocation":"attempt","fragment":"semantic","relation":input,
        "rows":[
            {"id":"row-0","text":"alpha-keep","sources":[source]},
            {"id":"row-1","text":"beta-drop","sources":[source]},
            {"id":"row-2","text":"gamma-drop","sources":[source]},
            {"id":"row-3","text":"delta-keep","sources":[source]}
        ]
    });
    (
        validate_request(serde_json::from_value(plan).unwrap()).unwrap(),
        serde_json::from_value(request).unwrap(),
    )
}

fn profile(
    backend: &str,
    revision: &str,
    command: WorkerCommand,
    models: &[&str],
) -> WorkerProfile {
    WorkerProfile {
        command,
        timeout: Duration::from_secs(90),
        backend: serde_json::from_value::<BackendRef>(json!({"id":backend,"version":revision}))
            .unwrap(),
        models: models
            .iter()
            .map(|name| WorkerModel {
                alias: (*name).into(),
                model_id: format!("local/{name}"),
            })
            .collect(),
    }
}

fn protocol_fixture(final_frame: &str, alias: &str) -> WorkerCommand {
    let script = format!(
        r#"
        printf '%s\n' '{{"type":"hello","protocol":1,"backend":"fixture","backend_version":"local","adapter_version":"1","library_version":"1.0","min_models":1,"max_models":1,"operators":["semantic_filter"]}}'
        IFS= read -r command || exit 1
        printf '%s\n' '{{"type":"infer","id":"call-1","purpose":"semantic_work","request":{{"model":"{alias}","messages":[{{"role":"user","content":"alpha-keep"}}],"max_tokens":64}}}}'
        IFS= read -r reply || exit 1
        printf '%s\n' '{final_frame}'
    "#
    );
    WorkerCommand::new("/bin/sh").arg("-c").arg(script)
}

const RESULT: &str =
    r#"{"type":"result","invocation":"attempt","kept_ids":["row-3","row-0"],"details":{}}"#;

fn assert_success(plan: &ValidatedPlan, run: &FilterExecution) {
    assert!(run.error.is_none(), "{:?}", run.error);
    plan.validate_result(&run.result).unwrap();
    assert_eq!(
        run.result.outcome.value().unwrap(),
        &json!([{"id":"row-0","text":"alpha-keep"},{"id":"row-3","text":"delta-keep"}])
    );
    assert_eq!(run.result.coverage.evaluated, 4);
    let lineage = &run.result.lineage;
    assert_eq!(lineage[0].parents[0].row.as_str(), "row-0");
    assert_eq!(lineage[1].parents[0].row.as_str(), "row-3");
    assert_eq!(lineage[1].sources[0].revision.as_str(), "immutable");
    assert!(run.calls.iter().all(|call| call
        .receipt
        .as_ref()
        .is_some_and(|receipt| receipt.verify_hash())));
}

fn map_fixture(backend: &str, revision: &str) -> (ValidatedPlan, MapRequest) {
    map_declaration_with("full", &json!({"mode": "exploratory"}), backend, revision)
}

fn map_declaration(coverage: &str, quality: &Value) -> (ValidatedPlan, MapRequest) {
    map_declaration_with(coverage, quality, "fixture", "local")
}

fn map_declaration_with(
    coverage: &str,
    quality: &Value,
    backend: &str,
    revision: &str,
) -> (ValidatedPlan, MapRequest) {
    let source = json!({"id":"collection","revision":"immutable","extraction":"text-v1","locator":{"kind":"whole"}});
    let input = json!({"id":"in","scope":"fixture","snapshot":"snapshot-a","adapter":"fixture","schema":"rows"});
    let output = json!({"id":"out","scope":"fixture","snapshot":"snapshot-b","adapter":"fixture","schema":"rows"});
    let operator = json!({"namespace":"compute_offload","name":"semantic_map","version":1});
    let plan = json!({
        "plan": {
            "version": "1", "identity": {"run":"run","plan":"plan","revision":1}, "scope":"fixture",
            "schemas": [
                {"id":"handle","document":{"type":"object"}},
                {"id":"rows","document":{"type":"array","items":{
                    "type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"}},
                    "required":["id","text"],"additionalProperties":false
                }}}
            ],
            "sources":[source],"relations":[input],
            "operations":[{
                "id":"map","operator":operator,"input":input,"input_schema":"handle","output_schema":"rows",
                "output_relation":output,"output_shape":"rows",
                "parameters":{"instruction":"Quote the topic of the record."},
                "dependencies":[],"effect":"scoped_read","capabilities":["inference.chat"],
                "quality":quality,"coverage":coverage
            }],
            "fragments":[{
                "id":"semantic","backend":{"id":backend,"version":revision},
                "operations":["map"],"materialized_outputs":["map"]
            }]
        },
        "operators":[{
            "operator":operator,"parameter_schema":{"type":"object"},"effects":["scoped_read"],
            "required_capabilities":["inference.chat"]
        }]
    });
    let request = json!({
        "invocation":"attempt","fragment":"semantic","relation":input,
        "rows":[
            {"id":"row-0","text":"alpha-keep","sources":[source]},
            {"id":"row-1","text":"beta-drop","sources":[source]},
            {"id":"row-2","text":"gamma-drop","sources":[source]},
            {"id":"row-3","text":"delta-keep","sources":[source]}
        ]
    });
    (
        validate_request(serde_json::from_value(plan).unwrap()).unwrap(),
        serde_json::from_value(request).unwrap(),
    )
}

fn map_protocol_fixture(final_frame: &str, alias: &str, operators: &[&str]) -> WorkerCommand {
    let operators = operators
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        r#"
        printf '%s\n' '{{"type":"hello","protocol":1,"backend":"fixture","backend_version":"local","adapter_version":"1","library_version":"1.0","min_models":1,"max_models":1,"operators":[{operators}]}}'
        IFS= read -r command || exit 1
        printf '%s\n' '{{"type":"infer","id":"call-1","purpose":"semantic_work","request":{{"model":"{alias}","messages":[{{"role":"user","content":"alpha-keep"}}],"max_tokens":64}}}}'
        IFS= read -r reply || exit 1
        printf '%s\n' '{final_frame}'
    "#
    );
    WorkerCommand::new("/bin/sh").arg("-c").arg(script)
}

const MAPPED: &str = r#"{"type":"mapped","invocation":"attempt","mappings":[{"id":"row-0","text":"mapped-alpha-keep"},{"id":"row-1","text":"mapped-beta-drop"},{"id":"row-2","text":"mapped-gamma-drop"},{"id":"row-3","text":"mapped-delta-keep"}],"details":{}}"#;

fn assert_map_success(plan: &ValidatedPlan, request: &MapRequest, run: &MapExecution) {
    assert!(run.error.is_none(), "{:?}", run.error);
    plan.validate_result(&run.result).unwrap();
    assert_eq!(
        run.result.outcome.value().unwrap(),
        &json!([
            {"id":"row-0","text":"mapped-alpha-keep"},
            {"id":"row-1","text":"mapped-beta-drop"},
            {"id":"row-2","text":"mapped-gamma-drop"},
            {"id":"row-3","text":"mapped-delta-keep"}
        ])
    );
    assert_eq!(run.result.coverage.evaluated, request.rows.len() as u64);
    assert_eq!(run.result.coverage.total, Some(request.rows.len() as u64));
    let lineage = &run.result.lineage;
    assert_eq!(lineage.len(), request.rows.len());
    for (index, record) in lineage.iter().enumerate() {
        assert_eq!(record.pointer, format!("/{index}"));
        assert_eq!(record.parents[0].row, request.rows[index].id);
        assert_eq!(record.sources, request.rows[index].sources);
    }
    assert!(run
        .calls
        .iter()
        .all(|call| call.reservation.kind == SpendKind::SemanticWork));
    assert!(run.calls.iter().all(|call| call
        .receipt
        .as_ref()
        .is_some_and(|receipt| receipt.verify_hash())));
}

#[test]
fn maps_every_authorized_row_one_to_one_and_preserves_source_lineage() {
    let (plan, request) = map_fixture("fixture", "local");
    let profile = profile(
        "fixture",
        "local",
        map_protocol_fixture(MAPPED, "accurate", &["semantic_map"]),
        &["accurate"],
    );
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    let run = execute_semantic_map(&plan, &request, &profile, &budget, &provider).unwrap();
    assert_map_success(&plan, &request, &run);
    assert_eq!(run.calls.len(), 1);
    assert_eq!(
        budget.state(&run.calls[0].reservation),
        Some(ReservationState::Reconciled)
    );
}

#[test]
fn refuses_a_map_on_a_filter_only_worker_before_any_expenditure() {
    let (plan, request) = map_fixture("fixture", "local");
    let filter_only = profile(
        "fixture",
        "local",
        map_protocol_fixture(MAPPED, "accurate", &["semantic_filter"]),
        &["accurate"],
    );
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    let run = execute_semantic_map(&plan, &request, &filter_only, &budget, &provider).unwrap();
    assert!(
        matches!(&run.error, Some(WorkerError::OperatorUnsupported(operator)) if operator == "semantic_map"),
        "{run:?}"
    );
    assert!(matches!(run.result.outcome, ResultOutcome::Blocked { .. }));
    assert!(run.calls.is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    // Negotiation is per-operator in both directions: the same manifest cannot
    // answer a filter fragment it does not advertise.
    let (filter_plan, filter_request) = fixture("fixture", "local");
    let map_only = profile(
        "fixture",
        "local",
        map_protocol_fixture(RESULT, "accurate", &["semantic_map"]),
        &["accurate"],
    );
    let run = execute_semantic_filter(&filter_plan, &filter_request, &map_only, &budget, &provider)
        .unwrap();
    assert!(
        matches!(&run.error, Some(WorkerError::OperatorUnsupported(operator)) if operator == "semantic_filter"),
        "{run:?}"
    );
    assert!(matches!(run.result.outcome, ResultOutcome::Blocked { .. }));
    assert!(run.calls.is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn refuses_a_map_that_is_not_declared_as_a_full_one_to_one_pass() {
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    // A map replaces every row, so a narrowed coverage claim would let an
    // untransformed input pass as output, and the adapter has no calibrated
    // estimate to satisfy a required quality policy.
    for (declared, quality) in [
        ("candidate_subset", json!({"mode": "exploratory"})),
        ("sampled", json!({"mode": "exploratory"})),
        (
            "full",
            json!({"mode": "require", "metric": "precision", "minimum": 0.9}),
        ),
    ] {
        let (plan, request) = map_declaration(declared, &quality);
        let profile = profile(
            "fixture",
            "local",
            map_protocol_fixture(MAPPED, "accurate", &["semantic_map"]),
            &["accurate"],
        );
        assert!(
            matches!(
                execute_semantic_map(&plan, &request, &profile, &budget, &provider),
                Err(WorkerError::Unsupported(_))
            ),
            "{declared} / {quality}"
        );
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn rejects_a_map_that_drops_reorders_or_blanks_a_row() {
    let (plan, request) = map_fixture("fixture", "local");
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    for frame in [
        r#"{"type":"mapped","invocation":"attempt","mappings":[{"id":"row-0","text":"a"},{"id":"row-1","text":"b"},{"id":"row-2","text":"c"}],"details":{}}"#,
        r#"{"type":"mapped","invocation":"attempt","mappings":[{"id":"row-0","text":"a"},{"id":"row-0","text":"b"},{"id":"row-2","text":"c"},{"id":"row-3","text":"d"}],"details":{}}"#,
        r#"{"type":"mapped","invocation":"attempt","mappings":[{"id":"row-0","text":""},{"id":"row-1","text":"b"},{"id":"row-2","text":"c"},{"id":"row-3","text":"d"}],"details":{}}"#,
        r#"{"type":"mapped","invocation":"attempt","mappings":[{"id":"row-0","text":" \t "},{"id":"row-1","text":"b"},{"id":"row-2","text":"c"},{"id":"row-3","text":"d"}],"details":{}}"#,
    ] {
        let profile = profile(
            "fixture",
            "local",
            map_protocol_fixture(frame, "accurate", &["semantic_map"]),
            &["accurate"],
        );
        let run = execute_semantic_map(&plan, &request, &profile, &budget, &provider).unwrap();
        assert!(
            matches!(run.error, Some(WorkerError::InvalidOutput(_))),
            "{run:?}"
        );
        assert!(
            matches!(run.result.outcome, ResultOutcome::Failed { .. }),
            "{run:?}"
        );
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 4);
}

#[test]
fn rejects_an_oversized_mapped_value() {
    let (plan, request) = map_fixture("fixture", "local");
    let oversized = "x".repeat(32_769);
    let frame = json!({
        "type": "mapped",
        "invocation": "attempt",
        "mappings": [
            {"id": "row-0", "text": oversized},
            {"id": "row-1", "text": "b"},
            {"id": "row-2", "text": "c"},
            {"id": "row-3", "text": "d"}
        ],
        "details": {}
    })
    .to_string();
    let profile = profile(
        "fixture",
        "local",
        map_protocol_fixture(&frame, "accurate", &["semantic_map"]),
        &["accurate"],
    );
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    let run = execute_semantic_map(&plan, &request, &profile, &budget, &provider).unwrap();
    assert!(
        matches!(&run.error, Some(WorkerError::InvalidOutput(detail)) if detail == "mapped text is empty or oversized"),
        "{run:?}"
    );
}

#[test]
fn rejects_a_filter_result_frame_from_a_map_worker() {
    let (plan, request) = map_fixture("fixture", "local");
    let profile = profile(
        "fixture",
        "local",
        map_protocol_fixture(RESULT, "accurate", &["semantic_map"]),
        &["accurate"],
    );
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    let run = execute_semantic_map(&plan, &request, &profile, &budget, &provider).unwrap();
    assert!(
        matches!(run.error, Some(WorkerError::InvalidOutput(_))),
        "{run:?}"
    );
    assert!(
        matches!(run.result.outcome, ResultOutcome::Failed { .. }),
        "{run:?}"
    );
}

#[test]
fn commits_canonical_rows_in_input_order_and_charges_only_brokered_calls() {
    let (plan, request) = fixture("fixture", "local");
    let profile = profile(
        "fixture",
        "local",
        protocol_fixture(RESULT, "accurate"),
        &["accurate"],
    );
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits {
        pricing_version: Some("2026-07".into()),
        ..Default::default()
    });
    let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert_success(&plan, &run);
    assert_eq!(run.calls.len(), 1);
    let call = &run.calls[0];
    assert_eq!(call.reservation.estimated_dollars, None);
    assert_eq!(
        budget.state(&call.reservation),
        Some(ReservationState::Reconciled)
    );
    assert_eq!(call.receipt.as_ref().unwrap().cost.prompt_tokens, 20.0);
    assert_eq!(budget.totals().unpriced_events, 1);
}

#[test]
fn qualifies_the_manifest_and_prices_host_mapped_tokens() {
    let (plan, request) = fixture("fixture", "local");
    let mut profile = profile(
        "fixture",
        "local",
        protocol_fixture(RESULT, "accurate"),
        &["accurate"],
    );
    profile.models[0].model_id = "cheap-model".into();
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits {
        max_dollars: Some(0.001),
        pricing_version: Some("2026-07".into()),
        ..Default::default()
    });
    let manifest = json!({
        "type":"hello","protocol":2,"backend":"fixture","backend_version":"local",
        "adapter_version":"1","library_version":"1.0","min_models":1,"max_models":1,
        "operators":["semantic_filter"]
    });
    let mut wrong_profile = profile.clone();
    wrong_profile.command = WorkerCommand::new("/bin/sh")
        .arg("-c")
        .arg(format!("printf '%s\n' '{manifest}'"));
    let blocked =
        execute_semantic_filter(&plan, &request, &wrong_profile, &budget, &provider).unwrap();
    assert!(matches!(
        blocked.error,
        Some(WorkerError::IncompatibleManifest)
    ));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert_success(&plan, &run);
    let reserved = run.calls[0].reservation.estimated_dollars.unwrap();
    let observed = budget.totals().priced_dollars;
    assert!((reserved - 0.0003192).abs() < 1e-12);
    assert!((observed - 0.0000035).abs() < 1e-12);
}

#[test]
fn rejects_an_oversized_encoded_run_before_launch_or_attempt_claim() {
    use compute_offload::contracts::RowId;
    use compute_offload::workers::{
        execute_semantic_filter_durable, FileWorkerAttemptStore, TransportError,
    };

    let directory = tempfile::tempdir().unwrap();
    let launched = directory.path().join("launched");
    let command = WorkerCommand::new("/bin/sh")
        .arg("-c")
        .arg("printf 'launched' > \"$1\"")
        .arg("worker")
        .arg(launched.as_os_str());
    let worker = profile("fixture", "local", command, &["accurate"]);
    let (plan, mut request) = fixture("fixture", "local");
    let row = request.rows[0].clone();
    request.rows = (0..17)
        .map(|index| {
            let mut row = row.clone();
            row.id = RowId::new(format!("row-{index}")).unwrap();
            // Each row fits its text limit. JSON escaping takes the frame over 1 MiB.
            row.text = "\"".repeat(32_768);
            row
        })
        .collect();
    let budget = BudgetLedger::new(BudgetLimits::default());
    let provider = FixtureInference::new(false);

    let run = execute_semantic_filter(&plan, &request, &worker, &budget, &provider);
    assert!(matches!(
        run,
        Err(WorkerError::Transport(TransportError::FrameTooLarge))
    ));

    let store = FileWorkerAttemptStore::open(directory.path().join("attempts")).unwrap();
    let run = execute_semantic_filter_durable(
        &store, "fixture", &plan, &request, &worker, &budget, &provider,
    );
    assert!(matches!(
        run,
        Err(WorkerError::Transport(TransportError::FrameTooLarge))
    ));
    assert!(store.status("fixture", &plan, &request).unwrap().is_none());
    assert!(!launched.exists());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn distinguishes_missing_worker_from_early_eof_and_failed_startup() {
    use compute_offload::workers::TransportError;

    let directory = tempfile::tempdir().unwrap();
    let (plan, request) = fixture("fixture", "local");
    let budget = BudgetLedger::new(BudgetLimits::default());
    let provider = FixtureInference::new(false);
    let execute = |command| {
        let worker = profile("fixture", "local", command, &["accurate"]);
        execute_semantic_filter(&plan, &request, &worker, &budget, &provider).unwrap()
    };

    let missing = execute(WorkerCommand::new(directory.path().join("not-installed")));
    assert!(matches!(
        missing.error,
        Some(WorkerError::Unavailable(TransportError::Spawn(_)))
    ));
    assert!(matches!(
        missing.result.outcome,
        ResultOutcome::Blocked { .. }
    ));

    for (status, expected) in [
        (0, TransportError::UnexpectedEof),
        (7, TransportError::Exit(Some(7))),
    ] {
        let run = execute(
            WorkerCommand::new("/bin/sh")
                .arg("-c")
                .arg(format!("exit {status}")),
        );
        assert_eq!(run.error, Some(WorkerError::Transport(expected)));
        assert!(matches!(run.result.outcome, ResultOutcome::Failed { .. }));
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn enforces_snapshot_model_and_price_grants_before_spending() {
    let (plan, mut request) = fixture("fixture", "local");
    let profile = profile(
        "fixture",
        "local",
        protocol_fixture(RESULT, "forbidden"),
        &["accurate"],
    );
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    let original_scope = request.relation.scope.clone();
    request.relation.scope = ScopeId::new("other").unwrap();
    assert!(matches!(
        execute_semantic_filter(&plan, &request, &profile, &budget, &provider),
        Err(WorkerError::InvalidInput(_))
    ));
    request.relation.scope = original_scope;
    let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert!(matches!(run.error, Some(WorkerError::InferenceRejected(_))));
    assert!(matches!(run.result.outcome, ResultOutcome::Blocked { .. }));
    let budget = BudgetLedger::new(BudgetLimits {
        max_dollars: Some(1.0),
        pricing_version: Some("2026-07".into()),
        ..Default::default()
    });
    let mut profile = profile;
    profile.command = protocol_fixture(RESULT, "accurate");
    let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert!(matches!(run.error, Some(WorkerError::InferenceRejected(_))));
    assert!(run.calls.is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn retains_an_uncertain_provider_charge_without_creating_a_negative_result() {
    let (plan, request) = fixture("fixture", "local");
    let profile = profile(
        "fixture",
        "local",
        protocol_fixture(RESULT, "accurate"),
        &["accurate"],
    );
    let provider = FixtureInference::new(true);
    let budget = BudgetLedger::new(BudgetLimits {
        max_calls: Some(1),
        ..Default::default()
    });
    let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert!(matches!(run.result.outcome, ResultOutcome::Unknown { .. }));
    assert_eq!(run.calls.len(), 1);
    assert!(run.calls[0].receipt.is_none());
    assert_eq!(
        budget.state(&run.calls[0].reservation),
        Some(ReservationState::CancelledUnresolved)
    );
    let second = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert!(matches!(second.error, Some(WorkerError::Budget(_))));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn rejects_stale_output_unknown_rows_and_repeated_broker_call_ids() {
    let (plan, request) = fixture("fixture", "local");
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits::default());
    for frame in [
        r#"{"type":"result","invocation":"stale","kept_ids":[],"details":{}}"#,
        r#"{"type":"result","invocation":"attempt","kept_ids":["unknown"],"details":{}}"#,
        r#"{"type":"infer","id":"call-1","purpose":"semantic_work","request":{"model":"accurate","messages":[{"role":"user","content":"alpha-keep"}],"max_tokens":64}}"#,
    ] {
        let profile = profile(
            "fixture",
            "local",
            protocol_fixture(frame, "accurate"),
            &["accurate"],
        );
        let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
        assert!(
            matches!(run.result.outcome, ResultOutcome::Failed { .. }),
            "{run:?}"
        );
        assert_eq!(run.calls.len(), 1);
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
}

#[test]
#[ignore = "requires OFFLOAD_LOTUS_PYTHON in the separately locked environment"]
fn pinned_lotus_executes_through_the_rust_front_door() {
    let run = run_installed("lotus", LOTUS, "OFFLOAD_LOTUS_PYTHON", &["lotus-fixture"]);
    assert_eq!(run.manifest.as_ref().unwrap().library_version, "1.2.4");
    assert_eq!(run.calls.len(), 4);
    assert!(run
        .calls
        .iter()
        .all(|call| call.reservation.kind == SpendKind::SemanticWork));
}

#[test]
#[ignore = "requires OFFLOAD_LOTUS_PYTHON in the separately locked environment"]
fn pinned_lotus_maps_one_to_one_through_the_rust_front_door() {
    let run = run_installed_map();
    assert_eq!(run.manifest.as_ref().unwrap().library_version, "1.2.4");
    assert_eq!(run.calls.len(), 4);
    assert!(run
        .calls
        .iter()
        .all(|call| call.reservation.kind == SpendKind::SemanticWork));
    let rows = run.result.outcome.value().unwrap().as_array().unwrap();
    let texts: Vec<&str> = rows
        .iter()
        .map(|row| row["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "mapped-alpha-keep",
            "mapped-beta-drop",
            "mapped-gamma-drop",
            "mapped-delta-keep"
        ]
    );
}

#[test]
#[ignore = "requires OFFLOAD_PALIMPZEST_PYTHON in the separately locked environment"]
fn pinned_abacus_samples_competing_implementations_through_the_rust_front_door() {
    let run = run_installed(
        "palimpzest",
        PALIMPZEST,
        "OFFLOAD_PALIMPZEST_PYTHON",
        &["accurate", "inverted", "judge"],
    );
    assert_eq!(run.manifest.as_ref().unwrap().library_version, "1.5.3");
    let purposes = run
        .calls
        .iter()
        .map(|call| call.reservation.kind)
        .collect::<std::collections::BTreeSet<_>>();
    assert!(purposes.contains(&SpendKind::OptimizerSampling));
    assert!(purposes.contains(&SpendKind::Judge));
    assert!(purposes.contains(&SpendKind::SemanticWork));
    let details = run.backend_details.unwrap();
    assert_eq!(details["optimizer"], "abacus");
    assert_eq!(details["optimization_mode"], "sampled");
    assert_eq!(details["sampled_routes"].as_array().unwrap().len(), 2);
    assert_eq!(details["selected_model"], "accurate");
    assert_eq!(details["optimization_input_ids"], json!(["row-0", "row-2"]));
}

fn run_installed(
    backend: &str,
    revision: &str,
    python_variable: &str,
    aliases: &[&str],
) -> FilterExecution {
    let interpreter = PathBuf::from(
        std::env::var_os(python_variable).expect("set the worker's locked Python path"),
    );
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("workers")
        .join(backend)
        .join("worker.py");
    let command = WorkerCommand::new(interpreter)
        .arg("-I")
        .arg("-B")
        .arg(adapter);
    let profile = profile(backend, revision, command, aliases);
    let (plan, request) = fixture(backend, revision);
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits {
        max_calls: Some(32),
        ..Default::default()
    });
    let directory = tempfile::tempdir().unwrap();
    let store = compute_offload::workers::FileWorkerAttemptStore::open(directory.path()).unwrap();
    let run = compute_offload::workers::execute_semantic_filter_durable(
        &store,
        "installed-worker",
        &plan,
        &request,
        &profile,
        &budget,
        &provider,
    )
    .unwrap();
    assert_success(&plan, &run);
    let saved = store
        .status("installed-worker", &plan, &request)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved,
        compute_offload::workers::WorkerAttemptStatus::Completed(Box::new(run.clone())),
    );
    run
}

fn run_installed_map() -> MapExecution {
    let interpreter = PathBuf::from(
        std::env::var_os("OFFLOAD_LOTUS_PYTHON").expect("set the worker's locked Python path"),
    );
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("workers")
        .join("lotus")
        .join("worker.py");
    let command = WorkerCommand::new(interpreter)
        .arg("-I")
        .arg("-B")
        .arg(adapter);
    let aliases = ["lotus-map-fixture"];
    let profile = profile("lotus", LOTUS, command, &aliases);
    let (plan, request) = map_fixture("lotus", LOTUS);
    let provider = FixtureInference::new(false);
    let budget = BudgetLedger::new(BudgetLimits {
        max_calls: Some(32),
        ..Default::default()
    });
    let directory = tempfile::tempdir().unwrap();
    let store = compute_offload::workers::FileWorkerAttemptStore::open(directory.path()).unwrap();
    let run = execute_semantic_map_durable(
        &store,
        "installed-worker",
        &plan,
        &request,
        &profile,
        &budget,
        &provider,
    )
    .unwrap();
    assert_map_success(&plan, &request, &run);
    let saved = store
        .status("installed-worker", &plan, &request)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved,
        compute_offload::workers::WorkerAttemptStatus::Completed(Box::new(run.clone())),
    );
    run
}

mod durable_attempts {
    use super::*;
    use compute_offload::workers::{
        execute_semantic_filter_durable, FileWorkerAttemptStore, WorkerAttemptStatus,
    };
    use std::{fs, process::Command};
    use wait_timeout::ChildExt;

    const SCOPE: &str = "fixture";
    const CHILD_ROOT: &str = "OFFLOAD_WORKER_RECOVERY_TEST_ROOT";
    const INTERRUPTED_EXIT: i32 = 61;

    #[test]
    fn reopens_committed_result_without_a_second_provider_call() {
        let directory = tempfile::tempdir().unwrap();
        let (plan, request) = fixture("fixture", "local");
        let worker = profile(
            "fixture",
            "local",
            protocol_fixture(RESULT, "accurate"),
            &["accurate"],
        );
        let provider = FixtureInference::new(false);
        let budget = BudgetLedger::new(BudgetLimits::default());
        let committed = {
            let store = FileWorkerAttemptStore::open(directory.path()).unwrap();
            execute_semantic_filter_durable(
                &store, SCOPE, &plan, &request, &worker, &budget, &provider,
            )
            .unwrap()
        };
        assert_success(&plan, &committed);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        let reopened = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let WorkerAttemptStatus::Completed(saved) =
            reopened.status(SCOPE, &plan, &request).unwrap().unwrap()
        else {
            panic!("the committed result must survive reopening the store");
        };
        assert_eq!(saved.result, committed.result);
        assert_eq!(saved.calls, committed.calls);
        assert_eq!(reopened.status("unrelated", &plan, &request).unwrap(), None);

        let replacement_provider = FixtureInference::new(true);
        let replacement_budget = BudgetLedger::new(BudgetLimits::default());
        let replayed = execute_semantic_filter_durable(
            &reopened,
            SCOPE,
            &plan,
            &request,
            &worker,
            &replacement_budget,
            &replacement_provider,
        )
        .unwrap();
        assert_eq!(replayed, committed);
        assert_eq!(replacement_provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_committed_map_and_a_filter_keep_separate_attempt_identities() {
        let source = json!({"id":"collection","revision":"immutable","extraction":"text-v1","locator":{"kind":"whole"}});
        let input = json!({"id":"in","scope":"fixture","snapshot":"snapshot-a","adapter":"fixture","schema":"rows"});
        let filter_operator =
            json!({"namespace":"compute_offload","name":"semantic_filter","version":1});
        let map_operator = json!({"namespace":"compute_offload","name":"semantic_map","version":1});
        let plan = json!({
            "plan": {
                "version": "1", "identity": {"run":"run","plan":"plan","revision":1}, "scope":"fixture",
                "schemas": [
                    {"id":"handle","document":{"type":"object"}},
                    {"id":"rows","document":{"type":"array","items":{
                        "type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"}},
                        "required":["id","text"],"additionalProperties":false
                    }}}
                ],
                "sources":[source],"relations":[input],
                "operations":[
                    {
                        "id":"filter","operator":filter_operator,"input":input,"input_schema":"handle",
                        "output_schema":"rows","output_relation":{"id":"out","scope":"fixture","snapshot":"snapshot-b","adapter":"fixture","schema":"rows"},
                        "output_shape":"rows","parameters":{"predicate":"Filter for records ending in -keep."},
                        "dependencies":[],"effect":"scoped_read","capabilities":["inference.chat"],
                        "quality":{"mode":"exploratory"},"coverage":"full"
                    },
                    {
                        "id":"map","operator":map_operator,"input":input,"input_schema":"handle",
                        "output_schema":"rows","output_relation":{"id":"out-map","scope":"fixture","snapshot":"snapshot-c","adapter":"fixture","schema":"rows"},
                        "output_shape":"rows","parameters":{"instruction":"Quote the topic of the record."},
                        "dependencies":[],"effect":"scoped_read","capabilities":["inference.chat"],
                        "quality":{"mode":"exploratory"},"coverage":"full"
                    }
                ],
                "fragments":[
                    {"id":"semantic","backend":{"id":"fixture","version":"local"},"operations":["filter"],"materialized_outputs":["filter"]},
                    {"id":"semantic-map","backend":{"id":"fixture","version":"local"},"operations":["map"],"materialized_outputs":["map"]}
                ]
            },
            "operators":[
                {"operator":filter_operator,"parameter_schema":{"type":"object"},"effects":["scoped_read"],"required_capabilities":["inference.chat"]},
                {"operator":map_operator,"parameter_schema":{"type":"object"},"effects":["scoped_read"],"required_capabilities":["inference.chat"]}
            ]
        });
        let plan = validate_request(serde_json::from_value(plan).unwrap()).unwrap();
        let rows = ["row-0", "row-1", "row-2", "row-3"]
            .iter()
            .zip(["alpha-keep", "beta-drop", "gamma-drop", "delta-keep"])
            .map(|(id, text)| json!({"id": id, "text": text, "sources": [source]}))
            .collect::<Vec<_>>();
        let filter: FilterRequest = serde_json::from_value(json!({
            "invocation": "attempt", "fragment": "semantic", "relation": input, "rows": rows
        }))
        .unwrap();
        let map: MapRequest = serde_json::from_value(json!({
            "invocation": "attempt", "fragment": "semantic-map", "relation": input, "rows": rows
        }))
        .unwrap();

        let directory = tempfile::tempdir().unwrap();
        let store = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let provider = FixtureInference::new(false);
        let budget = BudgetLedger::new(BudgetLimits::default());
        let map_profile = profile(
            "fixture",
            "local",
            map_protocol_fixture(MAPPED, "accurate", &["semantic_map"]),
            &["accurate"],
        );
        let committed = execute_semantic_map_durable(
            &store,
            SCOPE,
            &plan,
            &map,
            &map_profile,
            &budget,
            &provider,
        )
        .unwrap();
        assert_map_success(&plan, &map, &committed);

        // The same invocation under a different fragment is a distinct attempt,
        // so a committed map can never answer a filter request.
        assert_eq!(store.status(SCOPE, &plan, &filter).unwrap(), None);
        let filter_profile = profile(
            "fixture",
            "local",
            protocol_fixture(RESULT, "accurate"),
            &["accurate"],
        );
        let filter_run = execute_semantic_filter_durable(
            &store,
            SCOPE,
            &plan,
            &filter,
            &filter_profile,
            &budget,
            &provider,
        )
        .unwrap();
        assert_success(&plan, &filter_run);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

        // Asking for the wrong operator on a declared fragment is refused
        // before the attempt is locked, so no binding is written.
        let misplaced = FileWorkerAttemptStore::open(directory.path().join("misplaced")).unwrap();
        assert!(matches!(
            execute_semantic_filter_durable(
                &misplaced,
                SCOPE,
                &plan,
                &map,
                &filter_profile,
                &budget,
                &provider
            ),
            Err(WorkerError::Unsupported(_))
        ));
        assert_eq!(misplaced.status(SCOPE, &plan, &map).unwrap(), None);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn refuses_a_duplicate_while_the_provider_call_is_active() {
        use std::sync::mpsc::{channel, Receiver, Sender};

        struct PausedProvider {
            started: Sender<()>,
            proceed: Receiver<()>,
            fixture: FixtureInference,
        }

        impl WorkerInference for PausedProvider {
            fn estimate(
                &self,
                model: &WorkerModel,
                request: &CompletionRequest,
            ) -> Result<CostEstimate, String> {
                self.fixture.estimate(model, request)
            }

            fn complete(
                &self,
                model: &WorkerModel,
                request: &CompletionRequest,
                remaining: Duration,
            ) -> Result<Value, String> {
                self.started.send(()).unwrap();
                self.proceed.recv_timeout(Duration::from_secs(15)).unwrap();
                self.fixture.complete(model, request, remaining)
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let reopened = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let (plan, request) = fixture("fixture", "local");
        let worker = profile(
            "fixture",
            "local",
            protocol_fixture(RESULT, "accurate"),
            &["accurate"],
        );
        let budget = BudgetLedger::new(BudgetLimits::default());
        let replacement = FixtureInference::new(false);
        let (started, active) = channel();
        let (resume, proceed) = channel();
        std::thread::scope(|scope| {
            let provider = PausedProvider {
                started,
                proceed,
                fixture: FixtureInference::new(false),
            };
            let first = scope.spawn({
                let (store, plan, request, worker, budget) =
                    (&store, &plan, &request, &worker, &budget);
                move || {
                    execute_semantic_filter_durable(
                        store, SCOPE, plan, request, worker, budget, &provider,
                    )
                }
            });
            active.recv_timeout(Duration::from_secs(15)).unwrap();
            let status = reopened.status(SCOPE, &plan, &request);
            let duplicate = execute_semantic_filter_durable(
                &reopened,
                SCOPE,
                &plan,
                &request,
                &worker,
                &budget,
                &replacement,
            );
            resume.send(()).unwrap();
            assert!(matches!(status, Err(WorkerError::AttemptBusy)));
            assert!(matches!(duplicate, Err(WorkerError::AttemptBusy)));
            assert_eq!(replacement.calls.load(Ordering::SeqCst), 0);
            assert_success(&plan, &first.join().unwrap().unwrap());
        });
    }

    #[test]
    fn reusing_an_attempt_with_changed_materialization_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let store = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let (plan, mut request) = fixture("fixture", "local");
        let worker = profile(
            "fixture",
            "local",
            protocol_fixture(RESULT, "accurate"),
            &["accurate"],
        );
        let provider = FixtureInference::new(false);
        let budget = BudgetLedger::new(BudgetLimits::default());
        let original = execute_semantic_filter_durable(
            &store, SCOPE, &plan, &request, &worker, &budget, &provider,
        )
        .unwrap();
        assert_success(&plan, &original);

        request.rows[0].text = "different but valid input".into();
        assert!(matches!(
            execute_semantic_filter_durable(
                &store, SCOPE, &plan, &request, &worker, &budget, &provider,
            ),
            Err(WorkerError::AttemptConflict)
        ));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn recovers_completed_and_uncertain_calls_after_coordinator_exit() {
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            exit_during_second_provider_call(Path::new(&root));
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "durable_attempts::recovers_completed_and_uncertain_calls_after_coordinator_exit",
            ])
            .env(CHILD_ROOT, root)
            .spawn()
            .unwrap();
        let status = child.wait_timeout(Duration::from_secs(20)).unwrap();
        if status.is_none() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(
            status.and_then(|status| status.code()),
            Some(INTERRUPTED_EXIT)
        );
        assert_eq!(
            fs::read_to_string(root.join("provider-dispatch")).unwrap(),
            "sent"
        );

        let (plan, request) = fixture("fixture", "local");
        let store = FileWorkerAttemptStore::open(root.join("attempts")).unwrap();
        let WorkerAttemptStatus::Interrupted { calls, .. } =
            store.status(SCOPE, &plan, &request).unwrap().unwrap()
        else {
            panic!("a vanished coordinator must leave an interrupted attempt");
        };
        assert_eq!(calls.len(), 2);
        let completed = calls.iter().find(|call| call.receipt.is_some()).unwrap();
        let receipt = completed.receipt.as_ref().unwrap();
        assert!(receipt.verify_hash());
        assert_eq!(receipt.cost.prompt_tokens, 20.0);
        let uncertain = calls.iter().find(|call| call.receipt.is_none()).unwrap();
        assert_eq!(uncertain.reservation.kind, SpendKind::SemanticWork);
        assert_eq!(uncertain.reservation.estimated.prompt_tokens, 3_000.0);
        assert_ne!(
            uncertain.reservation.invocation_id,
            completed.reservation.invocation_id
        );

        let provider = FixtureInference::new(false);
        let budget = BudgetLedger::new(BudgetLimits::default());
        assert!(matches!(
            execute_semantic_filter_durable(
                &store,
                SCOPE,
                &plan,
                &request,
                &two_call_worker(),
                &budget,
                &provider,
            ),
            Err(WorkerError::AttemptInterrupted)
        ));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    fn exit_during_second_provider_call(root: &Path) -> ! {
        let (plan, request) = fixture("fixture", "local");
        let store = FileWorkerAttemptStore::open(root.join("attempts")).unwrap();
        let result = execute_semantic_filter_durable(
            &store,
            SCOPE,
            &plan,
            &request,
            &two_call_worker(),
            &BudgetLedger::new(BudgetLimits::default()),
            &ExitDuringInference {
                fixture: FixtureInference::new(false),
                marker: root.join("provider-dispatch"),
            },
        );
        panic!("expected the provider to exit the process: {result:?}");
    }

    struct ExitDuringInference {
        fixture: FixtureInference,
        marker: PathBuf,
    }

    impl WorkerInference for ExitDuringInference {
        fn estimate(
            &self,
            model: &WorkerModel,
            request: &CompletionRequest,
        ) -> Result<CostEstimate, String> {
            self.fixture.estimate(model, request)
        }

        fn complete(
            &self,
            model: &WorkerModel,
            request: &CompletionRequest,
            remaining: Duration,
        ) -> Result<Value, String> {
            if self.fixture.calls.load(Ordering::SeqCst) == 1 {
                fs::write(&self.marker, "sent").unwrap();
                std::process::exit(INTERRUPTED_EXIT);
            }
            self.fixture.complete(model, request, remaining)
        }
    }

    fn two_call_worker() -> WorkerProfile {
        let script = r#"
            printf '%s\n' '{"type":"hello","protocol":1,"backend":"fixture","backend_version":"local","adapter_version":"1","library_version":"1.0","min_models":1,"max_models":1,"operators":["semantic_filter"]}'
            IFS= read -r command || exit 1
            for id in call-1 call-2; do
                printf '{"type":"infer","id":"%s","purpose":"semantic_work","request":{"model":"accurate","messages":[{"role":"user","content":"alpha-keep"}],"max_tokens":64}}\n' "$id"
                IFS= read -r reply || exit 1
            done
        "#;
        profile(
            "fixture",
            "local",
            WorkerCommand::new("/bin/sh").arg("-c").arg(script),
            &["accurate"],
        )
    }
}
