//! Pins the exact refusal each semantic worker entry point reports, both when
//! a fragment is admitted and when the worker answers.

#![cfg(unix)]

use std::time::Duration;

use compute_offload::budget::{BudgetLedger, BudgetLimits};
use compute_offload::contracts::{validate_request, BackendRef, ValidatedPlan};
use compute_offload::workers::{
    execute_semantic_filter, execute_semantic_map, CompletionRequest, FilterExecution,
    FilterRequest, WorkerCommand, WorkerError, WorkerInference, WorkerModel, WorkerProfile,
};
use compute_offload::CostEstimate;
use serde_json::{json, Value};

const FILTER: &str = "semantic_filter";
const MAP: &str = "semantic_map";

struct Answering;

impl WorkerInference for Answering {
    fn estimate(&self, _: &WorkerModel, _: &CompletionRequest) -> Result<CostEstimate, String> {
        Ok(CostEstimate {
            prompt_tokens: 10.0,
            completion_tokens: 10.0,
            ..CostEstimate::default()
        })
    }

    fn complete(
        &self,
        model: &WorkerModel,
        _: &CompletionRequest,
        _: Duration,
    ) -> Result<Value, String> {
        Ok(json!({
            "id": "completion", "object": "chat.completion", "created": 1, "model": model.alias,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "True"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
        }))
    }
}

fn relation(id: &str) -> Value {
    json!({"id":id,"scope":"fixture","snapshot":"snapshot-a","adapter":"fixture","schema":"rows"})
}

fn source() -> Value {
    json!({"id":"collection","revision":"immutable","extraction":"text-v1","locator":{"kind":"whole"}})
}

/// A one-operation plan for `operator`; `adjust` edits the raw declaration.
fn declaration(operator: &str, parameters: Value, adjust: impl FnOnce(&mut Value)) -> Value {
    let name = json!({"namespace":"compute_offload","name":operator,"version":1});
    let mut plan = json!({
        "plan": {
            "version": "1", "identity": {"run":"run","plan":"plan","revision":1}, "scope":"fixture",
            "schemas": [
                {"id":"handle","document":{"type":"object"}},
                {"id":"rows","document":{"type":"array","items":{
                    "type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"}},
                    "required":["id","text"],"additionalProperties":false
                }}}
            ],
            "sources":[source()],"relations":[relation("in"), relation("other")],
            "operations":[{
                "id":"op","operator":name,"input":relation("in"),"input_schema":"handle",
                "output_schema":"rows",
                "output_relation":{"id":"out","scope":"fixture","snapshot":"snapshot-b","adapter":"fixture","schema":"rows"},
                "output_shape":"rows","parameters":parameters,
                "dependencies":[],"effect":"scoped_read","capabilities":["inference.chat"],
                "quality":{"mode":"exploratory"},"coverage":"full"
            }],
            "fragments":[{
                "id":"semantic","backend":{"id":"fixture","version":"local"},
                "operations":["op"],"materialized_outputs":["op"]
            }]
        },
        "operators":[{
            "operator":name,"parameter_schema":{"type":"object"},"effects":["scoped_read"],
            "required_capabilities":["inference.chat"]
        }]
    });
    adjust(&mut plan);
    plan
}

fn validated(plan: Value) -> ValidatedPlan {
    validate_request(serde_json::from_value(plan).expect("plan parses")).expect("plan validates")
}

fn request(relation_id: &str, rows: usize) -> FilterRequest {
    let rows: Vec<Value> = (0..rows)
        .map(|index| json!({"id":format!("row-{index}"),"text":"alpha","sources":[source()]}))
        .collect();
    serde_json::from_value(json!({
        "invocation":"attempt","fragment":"semantic","relation":relation(relation_id),"rows":rows
    }))
    .expect("request parses")
}

/// A worker that may broker one inference of `purpose`, then sends `last`.
fn worker(operators: &str, purpose: Option<&str>, last: &str) -> WorkerProfile {
    let infer = purpose.map_or(String::new(), |purpose| {
        format!(
            r#"printf '%s\n' '{{"type":"infer","id":"call-1","purpose":"{purpose}","request":{{"model":"accurate","messages":[{{"role":"user","content":"alpha"}}],"max_tokens":8}}}}'
            IFS= read -r reply || exit 1"#
        )
    });
    let script = format!(
        r#"
        printf '%s\n' '{{"type":"hello","protocol":1,"backend":"fixture","backend_version":"local","adapter_version":"1","library_version":"1.0","min_models":1,"max_models":1,"operators":[{operators}]}}'
        IFS= read -r command || exit 1
        {infer}
        printf '%s\n' '{last}'
    "#
    );
    profile(
        "fixture",
        WorkerCommand::new("/bin/sh").arg("-c").arg(script),
    )
}

fn profile(backend: &str, command: WorkerCommand) -> WorkerProfile {
    WorkerProfile {
        command,
        timeout: Duration::from_secs(30),
        backend: serde_json::from_value::<BackendRef>(json!({"id":backend,"version":"local"}))
            .expect("backend parses"),
        models: vec![WorkerModel {
            alias: "accurate".into(),
            model_id: "local/accurate".into(),
        }],
    }
}

fn run(
    operator: &str,
    plan: &ValidatedPlan,
    request: &FilterRequest,
    profile: &WorkerProfile,
) -> Result<FilterExecution, WorkerError> {
    let budget = BudgetLedger::new(BudgetLimits::default());
    if operator == MAP {
        execute_semantic_map(plan, request, profile, &budget, &Answering)
    } else {
        execute_semantic_filter(plan, request, profile, &budget, &Answering)
    }
}

fn filter_plan() -> ValidatedPlan {
    plan_with(FILTER, json!({"predicate":"keep alpha"}))
}

fn map_plan() -> ValidatedPlan {
    plan_with(MAP, json!({"instruction":"quote alpha"}))
}

fn plan_with(operator: &str, parameters: Value) -> ValidatedPlan {
    validated(declaration(operator, parameters, |_| {}))
}

const FILTER_ONLY: &str = r#""semantic_filter""#;
const MAP_ONLY: &str = r#""semantic_map""#;
const BOTH: &str = r#""semantic_filter","semantic_map""#;

fn result(invocation: &str) -> String {
    frame("result", invocation, r#""kept_ids":["row-0"],"details":{}"#)
}

fn mapped(invocation: &str) -> String {
    frame(
        "mapped",
        invocation,
        r#""mappings":[{"id":"row-0","text":"quoted"}],"details":{}"#,
    )
}

fn failed(invocation: &str) -> String {
    frame("failed", invocation, r#""reason":"engine broke""#)
}

fn frame(kind: &str, invocation: &str, fields: &str) -> String {
    format!(r#"{{"type":"{kind}","invocation":"{invocation}",{fields}}}"#)
}

fn error_of(execution: Result<FilterExecution, WorkerError>) -> Option<WorkerError> {
    execution.expect("the fragment is admitted").error
}

#[test]
fn admission_refuses_an_undeclared_fragment_or_another_backend() {
    let plan = filter_plan();
    let profile_for = |backend| profile(backend, WorkerCommand::new("/bin/false"));
    let mut undeclared = request("in", 1);
    undeclared.fragment = serde_json::from_value(json!("missing")).expect("fragment id");
    assert_eq!(
        run(FILTER, &plan, &undeclared, &profile_for("fixture")).unwrap_err(),
        WorkerError::InvalidInput("fragment is not declared".into())
    );
    assert_eq!(
        run(FILTER, &plan, &request("in", 1), &profile_for("elsewhere")).unwrap_err(),
        WorkerError::Unsupported("fragment backend does not match the installed profile".into())
    );
}

#[test]
fn admission_refuses_a_materialization_of_another_declared_relation() {
    let profile = profile("fixture", WorkerCommand::new("/bin/false"));
    for (operator, plan) in [(FILTER, filter_plan()), (MAP, map_plan())] {
        assert_eq!(
            run(operator, &plan, &request("other", 1), &profile).unwrap_err(),
            WorkerError::InvalidInput("materialization does not match the declared input".into())
        );
    }
}

#[test]
fn admission_bounds_the_predicate_and_the_instruction() {
    let profile = profile("fixture", WorkerCommand::new("/bin/false"));
    let at_limit = "p".repeat(4_096);
    let over_limit = "p".repeat(4_097);
    let cases = [
        (
            FILTER,
            "predicate",
            "filter predicate is empty or oversized",
        ),
        (MAP, "instruction", "map instruction is empty or oversized"),
    ];
    for (operator, field, refusal) in cases {
        for text in ["", " \t ", over_limit.as_str()] {
            let plan = validated(declaration(operator, json!({ field: text }), |_| {}));
            assert_eq!(
                run(operator, &plan, &request("in", 1), &profile).unwrap_err(),
                WorkerError::InvalidInput(refusal.into()),
                "{operator} {}",
                text.len()
            );
        }
        // A bounded expression is admitted; the absent worker then fails to start.
        let plan = validated(declaration(operator, json!({ field: at_limit }), |_| {}));
        assert!(run(operator, &plan, &request("in", 1), &profile).is_ok());
        let plan = validated(declaration(
            operator,
            json!({ field: "x", "extra": 1 }),
            |_| {},
        ));
        assert!(matches!(
            run(operator, &plan, &request("in", 1), &profile),
            Err(WorkerError::InvalidInput(detail)) if detail.starts_with("unknown field `extra`")
        ));
    }
}

type Adjustment = fn(&mut Value);

#[test]
fn admission_requires_one_materialized_scoped_v1_operation() {
    let profile = profile("fixture", WorkerCommand::new("/bin/false"));
    let shape = |operator: &str| {
        WorkerError::Unsupported(format!(
            "expected one materialized scoped {operator} v1 over a declared input relation"
        ))
    };
    let adjustments: [(&str, Adjustment); 4] = [
        ("unmaterialized", |plan| {
            plan["plan"]["fragments"][0]["materialized_outputs"] = json!([]);
        }),
        ("sampled", |plan| {
            plan["plan"]["operations"][0]["coverage"] = json!("sampled");
        }),
        ("version 2", |plan| {
            plan["plan"]["operations"][0]["operator"]["version"] = json!(2);
            plan["operators"][0]["operator"]["version"] = json!(2);
        }),
        ("another namespace", |plan| {
            plan["plan"]["operations"][0]["operator"]["namespace"] = json!("elsewhere");
            plan["operators"][0]["operator"]["namespace"] = json!("elsewhere");
        }),
    ];
    for (label, adjust) in adjustments {
        let plan = validated(declaration(FILTER, json!({"predicate":"keep"}), adjust));
        assert_eq!(
            run(FILTER, &plan, &request("in", 1), &profile).unwrap_err(),
            shape(FILTER),
            "{label}"
        );
    }
    // A filter may cover a candidate subset; a map may not.
    let subset = |plan: &mut Value| {
        plan["plan"]["operations"][0]["coverage"] = json!("candidate_subset");
    };
    let plan = validated(declaration(FILTER, json!({"predicate":"keep"}), subset));
    assert!(run(FILTER, &plan, &request("in", 1), &profile).is_ok());
    let plan = validated(declaration(MAP, json!({"instruction":"quote"}), subset));
    assert_eq!(
        run(MAP, &plan, &request("in", 1), &profile).unwrap_err(),
        shape(MAP)
    );
    // A filter fragment is not a map, and a map fragment is not a filter.
    assert_eq!(
        run(MAP, &filter_plan(), &request("in", 1), &profile).unwrap_err(),
        shape(MAP)
    );
    assert_eq!(
        run(FILTER, &map_plan(), &request("in", 1), &profile).unwrap_err(),
        shape(FILTER)
    );
    let required = |plan: &mut Value| {
        plan["plan"]["operations"][0]["quality"] =
            json!({"mode": "require", "metric": "precision", "minimum": 0.9});
    };
    let plan = validated(declaration(FILTER, json!({"predicate":"keep"}), required));
    assert_eq!(
        run(FILTER, &plan, &request("in", 1), &profile).unwrap_err(),
        WorkerError::Unsupported(
            "worker has no calibrated estimate for the required quality policy".into()
        )
    );
}

#[test]
fn an_answer_of_the_other_operator_is_refused() {
    let cases = [
        (
            FILTER,
            filter_plan(),
            mapped("attempt"),
            "a filter worker answered with a map result",
        ),
        (
            MAP,
            map_plan(),
            result("attempt"),
            "a map worker answered with a filter result",
        ),
    ];
    for (operator, plan, answer, refusal) in cases {
        let profile = worker(BOTH, Some("semantic_work"), &answer);
        assert_eq!(
            error_of(run(operator, &plan, &request("in", 1), &profile)),
            Some(WorkerError::InvalidOutput(refusal.into())),
            "{operator}"
        );
    }
}

#[test]
fn an_answer_for_another_invocation_is_refused() {
    let cases = [
        (FILTER, filter_plan(), FILTER_ONLY, result("stale")),
        (MAP, map_plan(), MAP_ONLY, mapped("stale")),
        (FILTER, filter_plan(), FILTER_ONLY, failed("stale")),
    ];
    for (operator, plan, operators, answer) in cases {
        let profile = worker(operators, Some("semantic_work"), &answer);
        assert_eq!(
            error_of(run(operator, &plan, &request("in", 1), &profile)),
            Some(WorkerError::InvalidOutput(
                "result belongs to a different invocation".into()
            )),
            "{answer}"
        );
    }
}

#[test]
fn an_answer_needs_accounted_semantic_work_for_any_row() {
    let cases = [
        (
            FILTER,
            filter_plan(),
            FILTER_ONLY,
            result("attempt"),
            "filter did not account for any semantic execution",
        ),
        (
            MAP,
            map_plan(),
            MAP_ONLY,
            mapped("attempt"),
            "map did not account for any semantic execution",
        ),
    ];
    for (operator, plan, operators, answer, refusal) in cases {
        for purpose in [None, Some("optimizer_sampling")] {
            let profile = worker(operators, purpose, &answer);
            assert_eq!(
                error_of(run(operator, &plan, &request("in", 1), &profile)),
                Some(WorkerError::InvalidOutput(refusal.into())),
                "{operator} {purpose:?}"
            );
        }
        let profile = worker(operators, Some("semantic_work"), &answer);
        assert_eq!(
            error_of(run(operator, &plan, &request("in", 1), &profile)),
            None,
            "{operator}"
        );
    }
    // With no rows to judge, an answer needs no semantic execution.
    let profile = worker(
        FILTER_ONLY,
        None,
        r#"{"type":"result","invocation":"attempt","kept_ids":[],"details":{}}"#,
    );
    assert_eq!(
        error_of(run(FILTER, &filter_plan(), &request("in", 0), &profile)),
        None
    );
}

#[test]
fn a_failed_frame_reports_the_engine_reason() {
    let profile = worker(FILTER_ONLY, Some("semantic_work"), &failed("attempt"));
    assert_eq!(
        error_of(run(FILTER, &filter_plan(), &request("in", 1), &profile)),
        Some(WorkerError::EngineFailed("engine broke".into()))
    );
}
