use compute_offload::budget::BudgetLimits;
use compute_offload::resumable::{execute_until_synthesis, resume_plan, ExecutionOutcome};
use compute_offload::{OffloadAxis, Operation, PlannerConfig};
use serde_json::json;

#[test]
fn replan_prices_growth_above_the_model_baseline_in_both_runtimes() {
    use compute_offload::executors::execute_operations;

    let operations: Vec<Operation> = serde_json::from_value(json!([
        {
            "operation_id": "filter", "kind": "predicate_filter", "estimated_rows": 2,
            "input_key": {"rows": [1, 2, 3, 4], "predicate": {"op": ">", "value": 0}}
        },
        {
            "operation_id": "write", "kind": "neural_synthesis", "estimated_rows": 2,
            "input_key": {"rows": {"$from": "filter", "path": "/kept"}},
            "candidates": [{"executor": "cheap_model", "model_id": "brief",
                            "cost": {"prompt_tokens": 20, "quality": 0.8}}]
        }
    ]))
    .unwrap();
    let config = PlannerConfig {
        budget: Some(BudgetLimits {
            max_prompt_tokens: Some(30.0),
            ..BudgetLimits::default()
        }),
        ..PlannerConfig::default()
    };
    let run = execute_operations(operations.clone(), None, config.clone());
    assert_eq!(run.plan.steps[1].selected.cost.prompt_tokens, 40.0);
    assert!(run.receipts[1].output["budget_refused"].is_object());
    let ExecutionOutcome::Blocked(failure) = execute_until_synthesis(operations, None, config)
    else {
        panic!("the resumed runtime must also reserve 40 before dispatch");
    };
    assert_eq!(failure.run.plan.steps[1].selected.cost.prompt_tokens, 40.0);
}

#[test]
fn a_qualifying_route_beats_the_cheapest_below_policy_minimum() {
    use compute_offload::{ExecutorKind, OperationPlanner};

    let operation = serde_json::from_value(json!({
        "operation_id": "write", "kind": "neural_synthesis",
        "quality_policy": {"mode": "require", "metric": "accuracy", "minimum": 0.9},
        "candidates": [
            {"executor": "cheap_model", "model_id": "cheap",
                "cost": {"prompt_tokens": 20, "quality": 0.8}},
            {"executor": "expensive_model", "model_id": "qualified",
                "cost": {"prompt_tokens": 80, "quality": 0.95}}
        ]
    }))
    .unwrap();
    let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![operation]);
    let step = &plan.steps[0];
    assert_eq!(step.selected.executor, ExecutorKind::ExpensiveModel);
    assert!(step.blocked.is_none());
}

#[test]
fn replan_uses_measured_bound_rows_without_replaying_the_filter() {
    let operations: Vec<Operation> = serde_json::from_value(json!([
        {
            "operation_id": "filter",
            "kind": "predicate_filter",
            "estimated_rows": 10,
            "selectivity": 0.2,
            "input_key": {"rows": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
                          "predicate": {"op": ">", "value": 2}}
        },
        {
            "operation_id": "write",
            "kind": "neural_synthesis",
            "estimated_rows": 10,
            "input_key": {"rows": {"$from": "filter", "path": "/kept"}},
            "candidates": [{"executor": "cheap_model", "model_id": "brief",
                            "cost": {"prompt_tokens": 100, "quality": 0.8}}]
        }
    ]))
    .unwrap();

    let config = PlannerConfig {
        budget: Some(BudgetLimits {
            max_prompt_tokens: Some(60.0),
            ..BudgetLimits::default()
        }),
        ..PlannerConfig::default()
    };
    let ExecutionOutcome::Blocked(refusal) =
        execute_until_synthesis(operations.clone(), None, config)
    else {
        panic!("8 observed rows require a reservation of 80 tokens, not 20");
    };
    assert_eq!(refusal.run.receipts[0].output["output_count"], 8);
    assert!(refusal.run.receipts[1].output["budget_refused"].is_object());

    let ExecutionOutcome::PendingSynthesis(pending) =
        execute_until_synthesis(operations, None, PlannerConfig::default())
    else {
        panic!("without the budget limit the revised request should pend");
    };
    let ExecutionOutcome::Complete(run) = resume_plan(
        &pending.request_state,
        vec![serde_json::from_value(json!({
            "operation_id": "write", "output": {"summary": "eight kept"}
        }))
        .unwrap()],
    )
    .unwrap() else {
        panic!("the valid reply must finish the run");
    };
    assert_eq!(run.receipts.len(), 2);
    assert_eq!(run.receipts[0].operation_id, "filter");
    assert_eq!(run.plan.steps[1].selected.cost.prompt_tokens, 80.0);
    assert_eq!(run.plan.totals.selected_prompt_tokens, 80.0);
    assert_eq!(
        run.ledger.entries[1].ledger_id,
        run.plan.steps[1].ledger_entry.ledger_id
    );
    let revision = run
        .plan
        .rewrites
        .iter()
        .find(|rewrite| rewrite.axis == OffloadAxis::OnlineReplan)
        .expect("recorded measured revision");
    assert_eq!(revision.operation_ids, ["write"]);
    assert!(revision.description.contains("filter/kept"));
}

#[test]
fn replan_records_no_revision_when_the_observed_rows_match_the_plan() {
    let operations: Vec<Operation> = serde_json::from_value(json!([
        {
            "operation_id": "filter", "kind": "predicate_filter", "estimated_rows": 4,
            "selectivity": 0.5,
            "input_key": {"rows": [1, 2, 3, 4], "predicate": {"op": ">", "value": 2}}
        },
        {
            "operation_id": "dependent-filter", "kind": "predicate_filter", "estimated_rows": 4,
            "selectivity": 0.5,
            "input_key": {"rows": {"$from": "filter", "path": "/kept"},
                          "predicate": {"op": ">", "value": 0}}
        },
        {
            "operation_id": "write", "kind": "neural_synthesis", "estimated_rows": 4,
            "input_key": {"rows": {"$from": "filter", "path": "/kept"}}
        }
    ]))
    .unwrap();
    let ExecutionOutcome::PendingSynthesis(pending) =
        execute_until_synthesis(operations, None, PlannerConfig::default())
    else {
        panic!("expected the synthesis frontier");
    };
    let ExecutionOutcome::Complete(run) = resume_plan(
        &pending.request_state,
        vec![serde_json::from_value(json!({"operation_id": "write", "output": "done"})).unwrap()],
    )
    .unwrap() else {
        panic!("expected completed synthesis");
    };
    assert_eq!(run.receipts.len(), 3);
    assert!(!run
        .plan
        .rewrites
        .iter()
        .any(|rewrite| rewrite.axis == OffloadAxis::OnlineReplan));
}

#[test]
fn a_fusion_hint_cannot_reserve_two_calls_at_a_discount() {
    let operations = ["first", "second"]
        .map(|id| {
            serde_json::from_value::<Operation>(json!({
                "operation_id": id,
                "kind": "neural_synthesis",
                "fusion_key": "summaries",
                "candidates": [{"executor": "cheap_model", "model_id": "brief",
                                "cost": {"prompt_tokens": 100, "quality": 0.8}}]
            }))
            .unwrap()
        })
        .to_vec();
    let config = PlannerConfig {
        budget: Some(BudgetLimits {
            max_prompt_tokens: Some(150.0),
            ..BudgetLimits::default()
        }),
        ..PlannerConfig::default()
    };
    let ExecutionOutcome::Blocked(refusal) = execute_until_synthesis(operations, None, config)
    else {
        panic!("the hint must not admit two requests requiring 200 tokens");
    };
    assert!(refusal.run.receipts[0].output["budget_refused"].is_object());
    assert_eq!(refusal.run.plan.totals.selected_prompt_tokens, 200.0);
}
