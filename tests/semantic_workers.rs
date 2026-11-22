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
    execute_semantic_filter, CompletionRequest, FilterExecution, FilterRequest, WorkerCommand,
    WorkerError, WorkerInference, WorkerModel, WorkerProfile,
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
    let run = execute_semantic_filter(&plan, &request, &profile, &budget, &provider).unwrap();
    assert_success(&plan, &run);
    run
}
