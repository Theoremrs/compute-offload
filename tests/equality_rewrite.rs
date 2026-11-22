use compute_offload::executors::{execute_operations, ExecutionReceipt};
use compute_offload::{ExecutorKind, Operation, PlannerConfig};
use serde_json::{json, Value};

// Exact program bytes of the pinned upstream saturation/extraction fixture.
const UPSTREAM_PACK: &str =
    "sha256:2806313d69c6c26e0e0a53d2eac1561131b36dffb444f397bb67bc621b4744ec";

fn operation(input: Value) -> Operation {
    serde_json::from_value(json!({
        "operation_id": "rewrite",
        "kind": "equality_rewrite",
        "input_key": input,
        "candidates": [{"executor": "expensive_model", "cost": {}}]
    }))
    .expect("the public operation kind must be recognized")
}

fn rewrite(input: Value) -> ExecutionReceipt {
    let run = execute_operations(vec![operation(input)], None, PlannerConfig::default());
    assert_eq!(
        run.plan.steps[0].selected.executor,
        ExecutorKind::CpuAffordance
    );
    let [receipt]: [_; 1] = run.receipts.try_into().expect("one operation receipt");
    assert!(receipt.verify_hash());
    receipt
}

#[test]
fn real_engine_extracts_and_checks_the_upstream_add_zero_rewrite() {
    let expression = json!({"add": [{"integer": "7"}, {"integer": "0"}]});
    let receipt = rewrite(json!({
        "profile": "i64_add_zero_v1",
        "expression": expression,
        "expected_rule_pack": UPSTREAM_PACK,
        "max_iterations": 4
    }));
    let result = &receipt.output;
    assert_eq!(result["status"], "candidate");
    assert_eq!(result["input"], expression);
    assert_eq!(result["candidate"], json!({"integer": "7"}));
    assert_eq!(result["saturation"]["stop_reason"], "FixedPoint");
    assert!(result["saturation"]["matches"].as_u64().unwrap() > 0);
    assert_eq!(result["extraction"]["rule_pack"], UPSTREAM_PACK);
    assert_eq!(result["saturation"]["rule_pack"], UPSTREAM_PACK);
    assert_eq!(result["extraction"]["term"], "(Num 7)");
    assert_eq!(result["assurance"], "same_engine_equality_check");
    let saturation_ms = result["saturation"]["wall_time_ns"].as_f64().unwrap() / 1_000_000.0;
    assert!(receipt.cost.latency_ms >= saturation_ms);
    assert!(!receipt.cpu_time_observation.is_observed());
}

#[test]
fn only_the_admitted_rule_changes_the_candidate() {
    let unchanged = json!({"add": [{"integer": "9223372036854775807"}, {"integer": "1"}]});
    let result = rewrite(json!({
        "profile": "i64_add_zero_v1",
        "expression": {"add": [unchanged, {"integer": "0"}]},
        "max_iterations": 4
    }))
    .output;
    assert_eq!(result["candidate"], unchanged);
    assert_eq!(result["saturation"]["stop_reason"], "FixedPoint");
}

#[test]
fn bounded_search_distinguishes_iteration_limit_from_fixed_point() {
    let result = rewrite(json!({
        "profile": "i64_add_zero_v1",
        "expression": {"add": [{"integer": "-9223372036854775808"}, {"integer": "0"}]},
        "max_iterations": 1
    }))
    .output;
    assert_eq!(
        result["candidate"],
        json!({"integer": "-9223372036854775808"})
    );
    assert_eq!(result["saturation"]["stop_reason"], "IterationLimit");
    assert_eq!(result["saturation"]["iterations"], 1);
}

#[test]
fn invalid_or_stale_requests_never_produce_a_candidate() {
    for (field, value, status) in [
        ("effect", json!("external_action"), "invalid_input"),
        ("profile", json!("future_profile"), "invalid_input"),
        ("max_iterations", json!(0), "invalid_input"),
        ("max_iterations", json!(17), "invalid_input"),
        ("expression", json!({"integer": "01"}), "invalid_input"),
        (
            "expression",
            json!({"integer": "9223372036854775808"}),
            "invalid_input",
        ),
        ("expression", json!({"integer": 7}), "invalid_input"),
        ("expression", json!({"call_model": "x"}), "invalid_input"),
        (
            "expected_rule_pack",
            json!(format!("sha256:{}", "0".repeat(64))),
            "stale_rule_pack",
        ),
    ] {
        let mut input = json!({
            "profile": "i64_add_zero_v1",
            "expression": {"integer": "7"},
            "max_iterations": 2
        });
        input[field] = value;
        let receipt = rewrite(input);
        assert!(!receipt.cpu_time_observation.is_observed(), "{field}");
        assert_eq!(receipt.executor_id.as_deref(), Some("rustyred-egraph"));
        let result = receipt.output;
        assert_eq!(result["status"], status, "{field}: {result}");
        assert!(result.get("error").is_some());
        assert!(result.get("candidate").is_none());
        if status == "stale_rule_pack" {
            assert_eq!(result["installed_rule_pack"], UPSTREAM_PACK);
        }
    }
}

#[test]
fn rejects_oversized_expressions_and_does_not_substitute_for_missing_executor() {
    use compute_offload::executors::{
        execute_operations_with_registry, EqualityExecutor, ExecutorRegistry,
    };

    let mut expression = json!({"integer": "0"});
    // 127 nodes, shallow enough to pass the generic control-message limits.
    for _ in 0..6 {
        expression = json!({"add": [expression, expression]});
    }
    let admitted = rewrite(json!({
        "profile": "i64_add_zero_v1",
        "expression": expression,
        "max_iterations": 16
    }));
    assert_eq!(admitted.output["candidate"], json!({"integer": "0"}));

    let leaf = json!({"integer": "0"});
    for children in [[expression.clone(), leaf.clone()], [leaf, expression]] {
        let result = rewrite(json!({
            "profile": "i64_add_zero_v1",
            "expression": {"add": children},
            "max_iterations": 1
        }))
        .output;
        assert_eq!(result["status"], "invalid_input");
        assert!(result["error"].as_str().unwrap().contains("127 nodes"));
    }

    let op = operation(json!({
        "profile": "i64_add_zero_v1",
        "expression": {"integer": "7"},
        "max_iterations": 1
    }));
    let mut registry = ExecutorRegistry::new();
    let run = execute_operations_with_registry(
        vec![op.clone()],
        None,
        PlannerConfig::default(),
        &registry,
    );
    assert_eq!(run.receipts[0].output["status"], "unavailable");
    assert!(!run.receipts[0].cpu_time_observation.is_observed());
    assert_eq!(run.receipts[0].executor_id, None);

    registry.register(Box::new(EqualityExecutor));
    let run = execute_operations_with_registry(vec![op], None, PlannerConfig::default(), &registry);
    assert_eq!(run.receipts[0].output["candidate"], json!({"integer": "7"}));
}

#[test]
fn historical_timing_cannot_admit_a_rewrite_under_a_quality_floor() {
    use compute_offload::contracts::{OperatorName, QualityPolicy, UnitInterval};
    use compute_offload::costs::ObservedCostStore;
    use compute_offload::resumable::{execute_until_synthesis, ExecutionOutcome};
    use compute_offload::{CostEstimate, OperationPlanner};

    let mut op = operation(json!({
        "profile": "i64_add_zero_v1",
        "expression": {"integer": "7"},
        "max_iterations": 1
    }));
    op.quality_policy = Some(QualityPolicy::Require {
        metric: OperatorName::new("observed_accuracy").unwrap(),
        minimum: UnitInterval::try_from(0.5).unwrap(),
    });
    let mut observed_costs = ObservedCostStore {
        min_samples: 1,
        ..ObservedCostStore::default()
    };
    observed_costs.record(&ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CpuAffordance,
        None,
        CostEstimate {
            prompt_tokens: 10.0,
            cpu_ms: 17.0,
            latency_ms: 40.0,
            quality: 0.9,
            ..CostEstimate::default()
        },
        json!({}),
    ));
    let config = PlannerConfig {
        observed_costs: Some(observed_costs),
        ..PlannerConfig::default()
    };
    let plan = OperationPlanner::new(config.clone()).plan(vec![op.clone()]);
    assert_eq!(
        plan.steps[0].selected.cost,
        CostEstimate {
            cpu_ms: 17.0,
            latency_ms: 40.0,
            ..CostEstimate::default()
        }
    );
    assert!(plan.steps[0].blocked.is_some());
    assert!(matches!(
        execute_until_synthesis(vec![op], None, config),
        ExecutionOutcome::Blocked(_)
    ));
}
