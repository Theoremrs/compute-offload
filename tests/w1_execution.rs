//! W1 execution-gap acceptance: T02 mixed bindings, T03 quality enforcement,
//! T04 cache uncertainty, T05 restart with injected services, T10 budget.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use compute_offload::context::{ContextPacket, ResolvedContext};
use compute_offload::contracts::{CoverageScope, EvidenceClass, QualityPolicy};
use compute_offload::executors::{
    execute_operations_with_planner, execute_operations_with_registry,
    execute_operations_with_services, ExecutionContext, ExecutionReceipt, ExecutorRegistry,
    OperationExecutor,
};
use compute_offload::resumable::{
    execute_until_synthesis_with, resume_plan_with, ExecutionOutcome, SynthesisResult,
};
use compute_offload::{
    CostEstimate, ExecutorKind, InMemoryComputationCache, LearnedRegistry, Operation,
    OperationKind, OperationPlanner, PhysicalCandidate, PlannerConfig,
};
use serde_json::{json, Value};

/// Host synthesis executor that echoes what it actually received.
struct EchoSynthesis;
impl OperationExecutor for EchoSynthesis {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::NeuralSynthesis
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::CheapModel,
            Some("fixture-model".into()),
            CostEstimate {
                quality: 0.9,
                ..CostEstimate::default()
            },
            json!({"received": op.input_key}),
        )
    }
}

fn host_registry() -> ExecutorRegistry {
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(EchoSynthesis));
    registry
}

fn exact_producer() -> Operation {
    Operation {
        input_key: json!({"edges": [["a", "b"], ["b", "c"]]}),
        ..Operation::new("reach", OperationKind::DatalogDerivation)
    }
}

fn synthesis(id: &str, input: Value) -> Operation {
    Operation {
        input_key: input,
        ..Operation::new(id, OperationKind::NeuralSynthesis)
    }
}

fn mixed_parents() -> Vec<Operation> {
    let earlier = synthesis(
        "earlier",
        json!({"instruction": "name the failing service"}),
    );
    let write = synthesis(
        "write",
        json!({
            "instruction": "Write the note.",
            "pairs": {"$from": "reach", "path": "/derived_count"},
            "earlier_note": {"$from": "earlier", "path": "/received/instruction"},
            "flags": [false, 0, null, {"$from": "reach", "path": "/base_count"}],
        }),
    );
    vec![exact_producer(), earlier, write]
}

#[test]
fn t02_mixed_parents_survive_injection_truncation_and_persisted_resume() {
    let outcome = execute_until_synthesis_with(
        mixed_parents(),
        None,
        PlannerConfig::default(),
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("expected pending synthesis, got {outcome:?}");
    };
    let earlier = pending
        .requests
        .iter()
        .find(|request| request.operation_id == "earlier")
        .expect("earlier request");
    let resumed = resume_plan_with(
        &pending.request_state,
        vec![SynthesisResult {
            operation_id: "earlier".into(),
            output: json!({"received": {"instruction": "payments is failing"}}),
            cost: CostEstimate {
                quality: 0.9,
                ..CostEstimate::default()
            },
            raw_confidence: None,
            observed_success: None,
            model_id: Some("fixture-model".into()),
        }],
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    )
    .unwrap();
    let ExecutionOutcome::PendingSynthesis(pending) = resumed else {
        panic!("expected the write step to pend, got {resumed:?}");
    };
    let write = &pending.requests[0];
    assert_eq!(write.operation_id, "write");
    assert!(
        write.prompt.contains("payments is failing"),
        "earlier semantic output lost under injection: {}",
        write.prompt
    );
    assert!(write.prompt.contains("pairs: 3"), "{}", write.prompt);
    assert!(write.prompt.contains("false"), "{}", write.prompt);
    assert!(write.prompt.contains("null"), "{}", write.prompt);
    assert!(write.prompt.contains('0'), "{}", write.prompt);
    let _ = earlier;
}

#[test]
fn t02_resolved_context_keeps_semantic_values_and_typed_omission_handles() {
    let receipts = BTreeMap::from([
        (
            "reach".to_string(),
            ExecutionReceipt::finalize_with_model(
                &exact_producer(),
                ExecutorKind::CpuAffordance,
                None,
                CostEstimate {
                    quality: 1.0,
                    ..CostEstimate::default()
                },
                json!({"derived_count": 3, "closure": [["a","b"],["a","c"],["b","c"]]}),
            ),
        ),
        (
            "earlier".to_string(),
            ExecutionReceipt::finalize_with_model(
                &synthesis("earlier", Value::Null),
                ExecutorKind::CheapModel,
                Some("fixture-model".into()),
                CostEstimate {
                    quality: 0.6,
                    ..CostEstimate::default()
                },
                json!({"note": "payments is failing"}),
            ),
        ),
    ]);
    let resolved = ResolvedContext::from_resolved_input(
        &json!({
            "instruction": "Write the note.",
            "pairs": {"$from": "reach", "path": "/derived_count"},
            "earlier_note": {"$from": "earlier", "path": "/note"},
        }),
        &json!({
            "instruction": "Write the note.",
            "pairs": 3,
            "earlier_note": "payments is failing",
        }),
        &receipts,
    );
    assert_eq!(resolved.instruction.as_deref(), Some("Write the note."));
    let packet = ContextPacket::pack(&resolved, 12);
    assert!(packet.truncated);
    assert!(
        packet
            .facts
            .iter()
            .any(|fact| fact.evidence == EvidenceClass::ModelHypothesis),
        "{:?}",
        packet.facts
    );
    assert!(!packet.omissions.is_empty());
    for omission in &packet.omissions {
        assert!(!omission.producer.is_empty());
        assert!(receipts.contains_key(&omission.producer));
    }
    let rendered = packet.render();
    assert!(rendered.contains("semantic_judgment") || rendered.contains("model_hypothesis"));
    assert!(rendered.contains("exact_computation"));
    assert!(rendered.contains("omitted"));
}

#[test]
fn t03_require_blocks_before_dispatch_and_permit_degraded_is_explicit() {
    struct PanicExecutor;
    impl OperationExecutor for PanicExecutor {
        fn supports(&self, _: &OperationKind) -> bool {
            true
        }
        fn execute(&self, _: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
            panic!("blocked operation must not be dispatched");
        }
    }
    let mut registry = ExecutorRegistry::new();
    registry.register(Box::new(PanicExecutor));
    let mut op = synthesis("hard", json!({"prompt": "answer"}));
    op.quality_floor = 0.99;
    op.quality_policy = Some(QualityPolicy::Require {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.99).unwrap(),
    });
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "small",
        CostEstimate {
            quality: 0.5,
            prompt_tokens: 10.0,
            ..CostEstimate::default()
        },
    )];
    let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![op.clone()]);
    assert!(plan.steps[0].blocked.is_some(), "planner must mark blocked");
    let run = execute_operations_with_registry(
        vec![op.clone()],
        None,
        PlannerConfig::default(),
        &registry,
    );
    let receipt = &run.receipts[0];
    assert_eq!(receipt.evidence, vec![EvidenceClass::Unresolved]);
    assert!(receipt.output["blocked"].is_object(), "{}", receipt.output);

    let outcome = execute_until_synthesis_with(
        vec![op.clone()],
        None,
        PlannerConfig::default(),
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    );
    assert!(
        matches!(outcome, ExecutionOutcome::Blocked(_)),
        "{outcome:?}"
    );

    op.quality_policy = Some(QualityPolicy::PermitDegraded {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.99).unwrap(),
    });
    let outcome = execute_until_synthesis_with(
        vec![op],
        None,
        PlannerConfig::default(),
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("permit_degraded must still ask the model, got {outcome:?}");
    };
    let resumed = resume_plan_with(
        &pending.request_state,
        vec![SynthesisResult {
            operation_id: "hard".into(),
            output: json!({"text": "best effort"}),
            cost: CostEstimate {
                quality: 0.5,
                ..CostEstimate::default()
            },
            raw_confidence: Some(0.99),
            observed_success: None,
            model_id: None,
        }],
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    )
    .unwrap();
    let ExecutionOutcome::Complete(run) = resumed else {
        panic!("expected complete degraded run, got {resumed:?}");
    };
    let receipt = &run.receipts[0];
    assert_eq!(
        receipt.cost.quality, 0.5,
        "raw confidence must not become quality"
    );
    assert!(
        receipt.degraded.is_some(),
        "degraded outcome must be explicit"
    );
}

#[test]
fn t03_require_resume_rejects_unqualified_result_without_advancing() {
    let mut op = synthesis("hard", json!({"prompt": "answer"}));
    op.quality_floor = 0.9;
    op.quality_policy = Some(QualityPolicy::Require {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.9).unwrap(),
    });
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "frontier",
        CostEstimate {
            quality: 0.95,
            prompt_tokens: 100.0,
            ..CostEstimate::default()
        },
    )];
    let ExecutionOutcome::PendingSynthesis(pending) = execute_until_synthesis_with(
        vec![op],
        None,
        PlannerConfig::default(),
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    ) else {
        panic!("expected pending");
    };
    let result = SynthesisResult {
        operation_id: "hard".into(),
        output: json!({"text": "weak"}),
        cost: CostEstimate {
            quality: 0.4,
            ..CostEstimate::default()
        },
        raw_confidence: Some(0.99),
        observed_success: None,
        model_id: None,
    };
    let error = resume_plan_with(
        &pending.request_state,
        vec![result],
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            compute_offload::resumable::ResumeError::QualityPolicy { .. }
        ),
        "{error}"
    );
}

#[test]
fn t04_cache_hit_keeps_uncertainty_and_key_covers_interpretation_dependencies() {
    let mut op = synthesis("summarize", json!({"prompt": "summarize"}));
    op.quality_floor = 0.8;
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "m1",
        CostEstimate {
            quality: 0.95,
            prompt_tokens: 1000.0,
            ..CostEstimate::default()
        },
    )];
    op.interpretation =
        json!({"model": "m1", "prompt_version": "p1", "schema": "s1", "scope": "tenant-a"});
    let mut cache = InMemoryComputationCache::default();
    let receipt = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CheapModel,
        Some("m1".into()),
        CostEstimate {
            quality: 0.6,
            ..CostEstimate::default()
        },
        json!({"answer": "maybe"}),
    )
    .with_evidence(vec![EvidenceClass::SemanticJudgment])
    .with_coverage(
        CoverageScope::CandidateSubset,
        3,
        Some(10),
        vec!["sampled only".into()],
    );
    cache.put_receipt(&op, 7, &receipt);
    let planner = OperationPlanner::new(PlannerConfig {
        graph_version: 7,
        ..Default::default()
    })
    .with_cache(cache.clone());
    // Under the v0 advisory floor the below-floor hit loses to the model that
    // meets the floor; freshness never inflates the cached quality.
    let plan = planner.plan(vec![op.clone()]);
    let step = &plan.steps[0];
    assert_eq!(step.cache_status, compute_offload::CacheLookupStatus::Fresh);
    assert_eq!(step.selected.executor, ExecutorKind::ExpensiveModel);
    let cached_arm = compute_offload::cache_key_for_operation(&op);
    assert_eq!(cache.entries[&cached_arm].quality, Some(0.6));

    // The host explicitly accepts the cached estimate; the hit still carries
    // its original quality, evidence and coverage.
    let mut accepting = op.clone();
    accepting.quality_floor = 0.5;
    let plan = planner.plan(vec![accepting.clone()]);
    let step = &plan.steps[0];
    assert_eq!(step.selected.executor, ExecutorKind::Cache);
    assert_eq!(
        step.selected.cost.quality, 0.6,
        "fresh storage must not inflate quality"
    );
    assert!(
        step.quality_floor_met,
        "the host lowered its floor to 0.5; the cached quality stays 0.6"
    );
    let run = execute_operations_with_planner(vec![accepting], None, &planner, &host_registry());
    let hit = &run.receipts[0];
    assert_eq!(hit.executor, ExecutorKind::Cache);
    assert_eq!(hit.evidence, vec![EvidenceClass::SemanticJudgment]);
    assert_eq!(
        hit.coverage.as_ref().unwrap().scope,
        CoverageScope::CandidateSubset
    );
    assert_eq!(
        hit.coverage.as_ref().unwrap().omissions,
        vec!["sampled only".to_string()]
    );
    assert_eq!(hit.output, json!({"answer": "maybe"}));

    let mut changed = op.clone();
    changed.interpretation =
        json!({"model": "m2", "prompt_version": "p1", "schema": "s1", "scope": "tenant-a"});
    assert_eq!(
        cache.lookup(&changed, 7).status,
        compute_offload::CacheLookupStatus::Miss
    );
    let mut other_scope = op;
    other_scope.operation_id = "other".into();
    assert_eq!(
        cache.lookup(&other_scope, 7).status,
        compute_offload::CacheLookupStatus::Fresh
    );
}

#[test]
fn t04_a_binding_template_is_not_a_materialized_cache_identity() {
    let child = Operation {
        input_key: json!({"edges": {"$from": "reach", "path": "/closure"}}),
        ..Operation::new("dependent", OperationKind::DatalogDerivation)
    };
    let operations = vec![exact_producer(), child.clone()];
    let mut cache = InMemoryComputationCache::default();
    cache.put(
        &child,
        0,
        json!({"derived_count": 999, "closure": []}),
        json!({"old_parent_output": true}),
    );
    let planner = OperationPlanner::new(PlannerConfig::default()).with_cache(cache);
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let once = execute_operations_with_planner(operations.clone(), None, &planner, &registry);
    let ExecutionOutcome::Complete(continuation) = execute_until_synthesis_with(
        operations,
        None,
        PlannerConfig::default(),
        &registry,
        &planner,
    ) else {
        panic!("exact DAG should complete");
    };
    for run in [once, continuation] {
        let receipt = run
            .receipts
            .iter()
            .find(|receipt| receipt.operation_id == "dependent")
            .expect("dependent result");
        assert_eq!(receipt.executor, ExecutorKind::CpuAffordance);
        assert_eq!(receipt.output["derived_count"], 3);
    }
}

#[test]
fn t04_continuation_rechecks_selected_cache_evidence_without_dispatch() {
    let root = synthesis("cached", json!({"prompt": "already answered"}));
    let mut fresh_cache = InMemoryComputationCache::default();
    fresh_cache.put(&root, 0, json!({"answer": "fresh"}), json!({}));
    let config = PlannerConfig::default();
    let planner = OperationPlanner::new(config.clone()).with_cache(fresh_cache);
    let registry = host_registry();
    let ExecutionOutcome::Complete(run) = execute_until_synthesis_with(
        vec![root.clone()],
        None,
        config.clone(),
        &registry,
        &planner,
    ) else {
        panic!("a cache route must not request synthesis");
    };
    assert_eq!(run.receipts[0].executor, ExecutorKind::Cache);
    assert_eq!(run.receipts[0].output["answer"], "fresh");

    let exact = exact_producer();
    let mut fresh = planner.cache.clone();
    fresh.put(&exact, 0, json!({"derived_count": 456}), json!({}));
    let planner = OperationPlanner::new(config.clone()).with_cache(fresh);
    let ExecutionOutcome::PendingSynthesis(pending) = execute_until_synthesis_with(
        vec![exact.clone(), synthesis("write", json!({"prompt": "new"}))],
        None,
        config.clone(),
        &registry,
        &planner,
    ) else {
        panic!("expected the unrelated new synthesis request");
    };
    let mut stale = InMemoryComputationCache::default();
    stale.put(&exact, 1, json!({"derived_count": 999}), json!({}));
    let restarted = OperationPlanner::new(config).with_cache(stale);
    let ExecutionOutcome::Complete(run) = resume_plan_with(
        &pending.request_state,
        vec![SynthesisResult {
            operation_id: "write".into(),
            output: json!({"answer": "new"}),
            cost: CostEstimate::default(),
            raw_confidence: None,
            observed_success: None,
            model_id: None,
        }],
        &registry,
        &restarted,
    )
    .unwrap() else {
        panic!("a stale cache route must be reported without dispatch");
    };
    let refusal = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "reach")
        .unwrap();
    assert_eq!(refusal.output["status"], "cache_unavailable");
    assert!(refusal.output.get("derived_count").is_none());
}

#[test]
fn t05_restart_uses_the_injected_custom_executor_not_the_default_registry() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    struct CustomExecutor;
    impl OperationExecutor for CustomExecutor {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::CodeExec
        }
        fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
            CALLS.fetch_add(1, Ordering::SeqCst);
            ExecutionReceipt::finalize_with_model(
                op,
                ExecutorKind::CpuAffordance,
                None,
                CostEstimate {
                    quality: 1.0,
                    ..CostEstimate::default()
                },
                json!({"custom": op.input_key}),
            )
        }
    }
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(CustomExecutor));
    let code = Operation {
        input_key: json!({"x": 1}),
        ..Operation::new("code", OperationKind::CodeExec)
    };
    let write = synthesis(
        "write",
        json!({"instruction": "explain", "code": {"$from": "code", "path": "/custom/x"}}),
    );
    let outcome = execute_until_synthesis_with(
        vec![code, write],
        None,
        PlannerConfig::default(),
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("custom code executor must run before synthesis, got {outcome:?}");
    };
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert!(
        pending.requests[0].prompt.contains("code: 1"),
        "{}",
        pending.requests[0].prompt
    );
    let serialized = pending.request_state.clone();
    assert!(!serialized.contains("CustomExecutor"));
    let resumed = resume_plan_with(
        &serialized,
        vec![SynthesisResult {
            operation_id: "write".into(),
            output: json!({"text": "done"}),
            cost: CostEstimate::default(),
            raw_confidence: None,
            observed_success: None,
            model_id: None,
        }],
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    )
    .unwrap();
    assert!(
        matches!(resumed, ExecutionOutcome::Complete(_)),
        "{resumed:?}"
    );
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn t10_budget_reserves_before_dispatch_and_reconciles_once() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, SpendKind};
    let ledger = Arc::new(BudgetLedger::new(BudgetLimits {
        max_prompt_tokens: Some(100.0),
        max_concurrent: Some(1),
        ..BudgetLimits::default()
    }));
    let first = ledger
        .reserve(
            "a",
            SpendKind::Synthesis,
            CostEstimate {
                prompt_tokens: 60.0,
                ..Default::default()
            },
        )
        .unwrap();
    let second = ledger.reserve(
        "b",
        SpendKind::Synthesis,
        CostEstimate {
            prompt_tokens: 60.0,
            ..Default::default()
        },
    );
    assert!(
        second.is_err(),
        "concurrent workers cannot spend the same allowance"
    );
    let receipt = ExecutionReceipt::finalize_with_model(
        &synthesis("a", Value::Null),
        ExecutorKind::CheapModel,
        Some("m".into()),
        CostEstimate {
            prompt_tokens: 50.0,
            completion_tokens: 5.0,
            ..Default::default()
        },
        json!({}),
    );
    ledger.reconcile(&first, &receipt).unwrap();
    ledger.reconcile(&first, &receipt).unwrap();
    let totals = ledger.totals();
    assert_eq!(totals.observed_prompt_tokens, 50.0);
    assert_eq!(totals.reserved_prompt_tokens, 0.0);
    assert_eq!(totals.reconciled_events, 1);
    let third = ledger
        .reserve(
            "c",
            SpendKind::Synthesis,
            CostEstimate {
                prompt_tokens: 40.0,
                ..Default::default()
            },
        )
        .unwrap();
    ledger.cancel(&third).unwrap();
    assert_eq!(ledger.totals().unresolved_in_flight, 1);
    assert_eq!(ledger.totals().in_flight, 0);
    assert_eq!(ledger.totals().cancelled_exposure_prompt_tokens, 40.0);
    assert!(ledger
        .reserve(
            "d",
            SpendKind::Synthesis,
            CostEstimate {
                prompt_tokens: 20.0,
                ..Default::default()
            }
        )
        .is_err());
    ledger.write_off(&third).unwrap();
    assert_eq!(ledger.totals().cancelled_exposure_prompt_tokens, 0.0);
    ledger
        .reserve(
            "d",
            SpendKind::Synthesis,
            CostEstimate {
                prompt_tokens: 20.0,
                ..Default::default()
            },
        )
        .unwrap();
    let restored = BudgetLedger::restore(ledger.snapshot()).unwrap();
    assert_eq!(restored.totals(), ledger.totals());
}

#[test]
fn t02_failed_producer_and_missing_path_stay_distinct_typed_errors_across_resume() {
    use compute_offload::binding::BindingError;
    struct FailingProducer;
    impl OperationExecutor for FailingProducer {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::CodeExec
        }
        fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
            ExecutionReceipt::finalize_with_model(
                op,
                ExecutorKind::CpuAffordance,
                None,
                CostEstimate {
                    quality: 0.9,
                    ..CostEstimate::default()
                },
                json!({"error": "provider outage"}),
            )
        }
    }
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(FailingProducer));
    let producer = Operation {
        input_key: json!({}),
        ..Operation::new("upstream", OperationKind::CodeExec)
    };
    let consumer = synthesis(
        "write",
        json!({"instruction": "explain", "value": {"$from": "upstream", "path": "/answer"}}),
    );
    // A declared dependency on a ghost keeps the step in the plan; its binding
    // target is unknown, which is a different typed error than a failed producer.
    let mut missing = synthesis(
        "missing",
        json!({"instruction": "explain", "value": {"$from": "ghost", "path": "/answer"}}),
    );
    missing.dependencies = vec!["ghost".into()];
    let ExecutionOutcome::Failed(failure) = execute_until_synthesis_with(
        vec![producer.clone(), consumer.clone(), missing],
        None,
        PlannerConfig::default(),
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    ) else {
        panic!("unknown dependency must be a typed failure");
    };
    assert!(matches!(
        failure.error,
        compute_offload::resumable::ExecutionError::DependencyDeadlock { .. }
    ));
    let ExecutionOutcome::Complete(run) = execute_until_synthesis_with(
        vec![producer, consumer],
        None,
        PlannerConfig::default(),
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    ) else {
        panic!("expected complete run with typed consumer failures");
    };
    let consumer = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "write")
        .unwrap();
    assert_eq!(
        consumer.error,
        Some(BindingError::ProducerFailed {
            operation_id: "upstream".into()
        })
    );
    assert_eq!(consumer.cost.quality, 0.0);
    let receipts = BTreeMap::from([("upstream".to_string(), run.receipts[0].clone())]);
    assert!(matches!(
        compute_offload::binding::resolve_bindings(&json!({"$from": "ghost", "path": ""}), &receipts),
        Err(BindingError::UnknownProducer { operation_id }) if operation_id == "ghost"
    ));
}

#[test]
fn t10_run_with_budget_refuses_before_dispatch_and_records_reconciled_spend() {
    struct CountingModel;
    static DISPATCHES: AtomicUsize = AtomicUsize::new(0);
    impl OperationExecutor for CountingModel {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::NeuralSynthesis
        }
        fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
            DISPATCHES.fetch_add(1, Ordering::SeqCst);
            ExecutionReceipt::finalize_with_model(
                op,
                ExecutorKind::CheapModel,
                Some("cheap-model".into()),
                CostEstimate {
                    prompt_tokens: 30.0,
                    completion_tokens: 5.0,
                    quality: 0.9,
                    ..CostEstimate::default()
                },
                json!({"text": "ok"}),
            )
        }
    }
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(CountingModel));
    let config = PlannerConfig {
        budget: Some(compute_offload::budget::BudgetLimits {
            max_prompt_tokens: Some(250.0),
            max_calls: Some(1),
            pricing_version: Some("2026-07".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let first = synthesis("a", json!({"prompt": "one"}));
    let second = synthesis("b", json!({"prompt": "two"}));
    let run = execute_operations_with_registry(vec![first, second], None, config, &registry);
    assert_eq!(
        DISPATCHES.load(Ordering::SeqCst),
        1,
        "second call must be refused before dispatch"
    );
    let refused = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "b")
        .unwrap();
    assert!(
        refused.output["budget_refused"].is_object(),
        "{}",
        refused.output
    );
    let budget = run.budget.expect("budget snapshot");
    assert_eq!(budget.reservations.len(), 1);
    let totals = compute_offload::budget::BudgetLedger::restore(budget)
        .unwrap()
        .totals();
    assert_eq!(totals.reconciled_events, 1);
    assert_eq!(totals.observed_prompt_tokens, 30.0);
    assert!(totals.priced_dollars > 0.0);
    assert_eq!(totals.in_flight, 0);
}

#[test]
fn t10_report_retains_exposure_for_every_unsettled_spend_axis() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, SpendKind};
    let ledger = BudgetLedger::new(BudgetLimits {
        pricing_version: Some("2026-07".into()),
        ..Default::default()
    });
    let reservation = ledger
        .reserve_invocation(
            "write",
            "initial",
            SpendKind::Synthesis,
            CostEstimate {
                prompt_tokens: 40.0,
                completion_tokens: 12.0,
                gpu_seconds: 0.5,
                ..Default::default()
            },
            Some("cheap-model"),
        )
        .unwrap();
    let estimated = reservation.estimated_dollars.expect("known model price");
    assert!(estimated > 0.0);
    let totals = serde_json::to_value(ledger.totals()).unwrap();
    assert_eq!(totals["reserved_dollars"], estimated);
    assert_eq!(totals["reserved_completion_tokens"], 12.0);
    assert_eq!(totals["reserved_gpu_seconds"], 0.5);

    ledger.cancel(&reservation).unwrap();
    let restored = BudgetLedger::restore(ledger.snapshot()).unwrap();
    let totals = serde_json::to_value(restored.totals()).unwrap();
    assert_eq!(totals["reserved_dollars"], 0.0);
    assert_eq!(totals["cancelled_exposure_dollars"], estimated);
    assert_eq!(totals["cancelled_exposure_completion_tokens"], 12.0);
    assert_eq!(totals["cancelled_exposure_gpu_seconds"], 0.5);
    assert_eq!(totals["observed_completion_tokens"], 0.0);
}

#[test]
fn t10_a_dollar_limit_does_not_admit_unpriced_model_work() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, SpendKind};
    for (pricing_version, model_id) in [
        (None, Some("cheap-model")),
        (Some("2026-07"), Some("unknown-model")),
        (Some("2026-07"), None),
    ] {
        let ledger = BudgetLedger::new(BudgetLimits {
            max_dollars: Some(1.0),
            pricing_version: pricing_version.map(str::to_string),
            ..Default::default()
        });
        let estimated = CostEstimate {
            prompt_tokens: 1.0,
            ..CostEstimate::default()
        };
        assert!(ledger
            .reserve_invocation("write", "i", SpendKind::Synthesis, estimated, model_id)
            .is_err());
        assert!(ledger.snapshot().reservations.is_empty());
        let local = ledger
            .reserve("local", SpendKind::ExactWork, CostEstimate::default())
            .unwrap();
        assert_eq!(local.estimated_dollars, Some(0.0));
    }
}

#[test]
fn t10_invalid_limits_are_not_an_unbounded_rust_budget() {
    use compute_offload::budget::{BudgetError, BudgetLedger, BudgetLimits, SpendKind};

    for limit in [f64::NAN, f64::INFINITY, -1.0] {
        let ledger = BudgetLedger::new(BudgetLimits {
            max_prompt_tokens: Some(limit),
            ..BudgetLimits::default()
        });
        assert!(matches!(
            ledger.reserve("local", SpendKind::ExactWork, CostEstimate::default()),
            Err(BudgetError::InvalidEstimate { .. })
        ));
        assert!(ledger.snapshot().reservations.is_empty());
    }
}

#[test]
fn t10_invalid_receipts_cannot_settle_a_budget_hold() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, ReservationState, SpendKind};

    let ledger = BudgetLedger::new(BudgetLimits::default());
    let held = ledger
        .reserve("a", SpendKind::ExactWork, CostEstimate::default())
        .unwrap();
    let receipt = |id, prompt_tokens| {
        ExecutionReceipt::finalize_with_model(
            &Operation::new(id, OperationKind::PredicateFilter),
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate {
                prompt_tokens,
                ..CostEstimate::default()
            },
            json!({"kept": 1}),
        )
    };
    let valid = receipt("a", 4.0);
    let mut tampered = valid.clone();
    tampered.output = Value::Null;
    for bad in [receipt("other", 4.0), receipt("a", -4.0), tampered] {
        assert!(ledger.reconcile(&held, &bad).is_err());
        assert_eq!(ledger.state(&held), Some(ReservationState::InFlight));
        assert_eq!(ledger.totals().observed_prompt_tokens, 0.0);
    }
    let mut forged = held.clone();
    forged.invocation_id = "other".into();
    assert!(ledger.reconcile(&forged, &valid).is_err());
    assert!(ledger.cancel(&forged).is_err());
    ledger.cancel(&held).unwrap();
    ledger.reconcile(&held, &valid).unwrap();
    assert_eq!(ledger.totals().observed_prompt_tokens, 4.0);
}

#[test]
fn t10_an_invalid_executor_receipt_keeps_exposure_in_both_runtimes() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, ReservationState};

    struct BrokenMeter;
    impl OperationExecutor for BrokenMeter {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::DatalogDerivation
        }
        fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
            ExecutionReceipt::finalize_with_model(
                op,
                ExecutorKind::CpuAffordance,
                None,
                CostEstimate {
                    prompt_tokens: 100.0,
                    cpu_ms: -1.0,
                    ..CostEstimate::default()
                },
                json!({"kept": 1}),
            )
        }
    }
    let mut registry = ExecutorRegistry::new();
    registry.register(Box::new(BrokenMeter));
    let limits = BudgetLimits {
        max_calls: Some(1),
        ..BudgetLimits::default()
    };
    let config = PlannerConfig {
        budget: Some(limits.clone()),
        ..PlannerConfig::default()
    };
    let planner = OperationPlanner::new(config.clone());
    let budget = BudgetLedger::new(limits);
    let operations = vec![exact_producer()];
    let sync = execute_operations_with_services(
        operations.clone(),
        None,
        &planner,
        &registry,
        Some(&budget),
    );
    let ExecutionOutcome::Complete(resumable) =
        execute_until_synthesis_with(operations, None, config, &registry, &planner)
    else {
        panic!("one failing exact operation completes with an unresolved receipt");
    };
    for run in [sync, resumable] {
        let receipt = &run.receipts[0];
        assert!(receipt.output.get("error").is_some(), "{receipt:?}");
        assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
        assert!(receipt.verify_hash());
        assert_eq!(receipt.cost.prompt_tokens, 0.0);
        let reservation = &run.budget.unwrap().reservations[0];
        assert_eq!(reservation.state, ReservationState::CancelledUnresolved);
        assert!(reservation.receipt_hash.is_none());
        let evidence = &receipt.output["accounting_evidence"];
        assert_eq!(
            evidence["reservation_id"],
            reservation.reservation.reservation_id
        );
        assert_eq!(evidence["reported_cost"]["prompt_tokens"], 100.0);
        assert!(receipt.output.get("kept").is_none());
    }
}

#[test]
fn t03_exploratory_default_keeps_v0_advisory_floor_behavior() {
    let mut op = synthesis("soft", json!({"prompt": "answer"}));
    op.quality_floor = 0.99;
    let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![op.clone()]);
    assert!(plan.steps[0].blocked.is_none());
    assert!(!plan.steps[0].quality_floor_met);
    let run = execute_operations_with_registry(
        vec![op],
        None,
        PlannerConfig::default(),
        &host_registry(),
    );
    assert_eq!(run.receipts[0].cost.quality, 0.9);
    assert!(run.receipts[0].degraded.is_none());
    assert!(run.receipts[0].output.get("blocked").is_none());
}

#[test]
fn t04_legacy_cache_entry_without_quality_never_claims_perfect_quality() {
    let op = synthesis("legacy", json!({"prompt": "answer"}));
    let mut cache = InMemoryComputationCache::default();
    cache.put(&op, 3, json!({"answer": "old"}), json!({}));
    let planner = OperationPlanner::new(PlannerConfig {
        graph_version: 3,
        ..Default::default()
    })
    .with_cache(cache);
    let run = execute_operations_with_planner(vec![op], None, &planner, &host_registry());
    let hit = &run.receipts[0];
    assert_eq!(hit.executor, ExecutorKind::Cache);
    assert_eq!(hit.cost.quality, 0.0);
    assert_eq!(hit.evidence, vec![EvidenceClass::Unresolved]);
}

#[test]
fn t02_scalar_and_literal_inputs_pack_without_declared_bindings() {
    let receipts = BTreeMap::new();
    let scalar = ResolvedContext::from_resolved_input(
        &json!({"$from": "ghost", "path": ""}),
        &json!(false),
        &receipts,
    );
    assert_eq!(scalar.facts.len(), 1);
    assert_eq!(scalar.facts[0].line, "false");
    let literal = ResolvedContext::from_resolved_input(
        &Value::Null,
        &json!({"prompt": "go", "zero": 0, "nothing": null}),
        &receipts,
    );
    assert_eq!(literal.instruction.as_deref(), Some("go"));
    let lines: Vec<&str> = literal
        .facts
        .iter()
        .map(|fact| fact.line.as_str())
        .collect();
    assert_eq!(lines, vec!["nothing: null", "zero: 0"]);
    let packet = ContextPacket::pack(&literal, 100);
    assert!(!packet.truncated);
    assert!(packet.render().contains("model_hypothesis"));
    let empty = ContextPacket::pack(&ResolvedContext::default(), 100);
    assert!(empty.render().contains("No facts were supplied"));
}

#[test]
fn t10_budget_axes_and_errors_are_typed() {
    use compute_offload::budget::{BudgetError, BudgetLedger, BudgetLimits, SpendKind};
    let ledger = BudgetLedger::new(BudgetLimits {
        max_completion_tokens: Some(5.0),
        max_gpu_seconds: Some(1.0),
        max_dollars: Some(0.0001),
        pricing_version: Some("2026-07".into()),
        ..Default::default()
    });
    let error = ledger
        .reserve_invocation(
            "a",
            "a-1",
            SpendKind::Judge,
            CostEstimate {
                completion_tokens: 6.0,
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(error, BudgetError::AllowanceExceeded { ref axis, .. } if axis == "completion_tokens"),
        "{error}"
    );
    let error = ledger
        .reserve_invocation(
            "a",
            "a-1",
            SpendKind::Judge,
            CostEstimate {
                gpu_seconds: 2.0,
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(error, BudgetError::AllowanceExceeded { ref axis, .. } if axis == "gpu_seconds"),
        "{error}"
    );
    let error = ledger
        .reserve_invocation(
            "a",
            "a-1",
            SpendKind::Judge,
            CostEstimate {
                prompt_tokens: 1000.0,
                ..Default::default()
            },
            Some("frontier-model"),
        )
        .unwrap_err();
    assert!(
        matches!(error, BudgetError::AllowanceExceeded { ref axis, .. } if axis == "dollars"),
        "{error}"
    );
    assert!(matches!(
        ledger.reserve(
            "a",
            SpendKind::Judge,
            CostEstimate {
                prompt_tokens: f64::NAN,
                ..Default::default()
            }
        ),
        Err(BudgetError::InvalidEstimate { .. })
    ));
    let held = ledger
        .reserve_invocation(
            "a",
            "a-1",
            SpendKind::Judge,
            CostEstimate::default(),
            Some("cheap-model"),
        )
        .unwrap();
    let receipt = ExecutionReceipt::finalize_with_model(
        &synthesis("a", Value::Null),
        ExecutorKind::CheapModel,
        None,
        CostEstimate::default(),
        json!({}),
    );
    ledger.reconcile(&held, &receipt).unwrap();
    let other = receipt
        .clone()
        .with_evidence(vec![EvidenceClass::Unresolved]);
    assert!(ledger.reconcile(&held, &other).is_err());
    assert!(ledger.cancel(&held).is_ok());
    assert_eq!(
        ledger.state(&held),
        Some(compute_offload::budget::ReservationState::Reconciled)
    );
    let ghost = compute_offload::budget::Reservation {
        reservation_id: "ghost".into(),
        ..held.clone()
    };
    assert!(matches!(
        ledger.reconcile(&ghost, &receipt),
        Err(BudgetError::UnknownReservation { .. })
    ));
    assert!(matches!(
        ledger.cancel(&ghost),
        Err(BudgetError::UnknownReservation { .. })
    ));
    assert!(matches!(
        ledger.write_off(&ghost),
        Err(BudgetError::UnknownReservation { .. })
    ));
    assert!(
        BudgetLedger::restore(compute_offload::budget::BudgetSnapshot {
            version: 9,
            limits: BudgetLimits::default(),
            reservations: vec![]
        })
        .is_err()
    );
    assert!(format!(
        "{}",
        BudgetError::ConcurrencyExceeded {
            in_flight: 1,
            limit: 1
        }
    )
    .contains("concurrency"));
    assert!(format!("{}", BudgetError::InvalidEstimate { reason: "x".into() }).contains("x"));
    assert!(format!(
        "{}",
        BudgetError::UnknownReservation {
            reservation_id: "g".into()
        }
    )
    .contains("g"));
    assert!(format!(
        "{}",
        BudgetError::AllowanceExceeded {
            axis: "calls".into(),
            remaining: 0.0,
            requested: 1.0
        }
    )
    .contains("calls"));
}

#[test]
fn t03_resume_errors_format_and_unresolved_receipts_are_labeled() {
    use compute_offload::context::evidence_of;
    use compute_offload::resumable::ResumeError;
    let op = synthesis("x", Value::Null);
    let failed = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CheapModel,
        None,
        CostEstimate::default(),
        json!({"error": "outage"}),
    );
    assert_eq!(evidence_of(&failed), EvidenceClass::Unresolved);
    let solver = ExecutionReceipt::finalize_with_model(
        &Operation::new("s", OperationKind::ConstraintCheck),
        ExecutorKind::CpuAffordance,
        None,
        CostEstimate::default(),
        json!({"status": "unsat"}),
    );
    assert_eq!(evidence_of(&solver), EvidenceClass::SolverResult);
    let check = ExecutionReceipt::finalize_with_model(
        &Operation::new("v", OperationKind::VerificationCheck),
        ExecutorKind::Verification,
        None,
        CostEstimate::default(),
        json!({"passed": true}),
    );
    assert_eq!(evidence_of(&check), EvidenceClass::StructuralValidation);
    let labeled = solver
        .clone()
        .with_evidence(vec![EvidenceClass::SourceAssertion]);
    assert_eq!(evidence_of(&labeled), EvidenceClass::SourceAssertion);
    let error = ResumeError::QualityPolicy {
        operation_id: "x".into(),
        reason: "below".into(),
    };
    assert!(error.to_string().contains("below"));
}

#[test]
fn t05_resume_runs_cache_learned_and_solver_override_arms_after_restart() {
    use compute_offload::executors::learned::BoundInputs;
    use compute_offload::{LearnedExecutor, LearnedOutput, LearnedRegistry};
    struct Fixture;
    impl LearnedExecutor for Fixture {
        fn id(&self) -> &str {
            "fixture-linker"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn accepts(&self, op: &Operation) -> bool {
            op.kind == OperationKind::CodeExec
        }
        fn parameter_count(&self) -> u64 {
            10
        }
        fn prior_confidence(&self, _: &Operation) -> f64 {
            0.95
        }
        fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
            LearnedOutput {
                value: json!({"linked": true}),
                raw_confidence: 0.95,
            }
        }
    }
    let mut learned = LearnedRegistry::default();
    learned.register(Arc::new(Fixture)).unwrap();
    let code = Operation {
        input_key: json!({}),
        quality_floor: 0.5,
        ..Operation::new("code", OperationKind::CodeExec)
    };
    // An exact-kind step so the resumable loop dispatches it before the
    // synthesis frontier; its cheap declared arm loses to the recorded hit.
    let mut cached = Operation {
        input_key: json!({"left": ["a"], "right": ["a"]}),
        quality_floor: 0.5,
        ..Operation::new("cached", OperationKind::SetIntersection)
    };
    cached.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "m",
        CostEstimate {
            quality: 0.95,
            prompt_tokens: 1000.0,
            ..Default::default()
        },
    )];
    let mut cache = InMemoryComputationCache::default();
    let stored = ExecutionReceipt::finalize_with_model(
        &cached,
        ExecutorKind::CheapModel,
        Some("m".into()),
        CostEstimate {
            quality: 0.7,
            ..Default::default()
        },
        json!({"answer": "stored"}),
    )
    .with_evidence(vec![EvidenceClass::SemanticJudgment]);
    cache.put_receipt(&cached, 0, &stored);
    let write = synthesis(
        "write",
        json!({"instruction": "explain", "link": {"$from": "code", "path": "/linked"}, "prior": {"$from": "cached", "path": "/answer"}}),
    );
    let planner = OperationPlanner::new(PlannerConfig::default())
        .with_learned_registry(learned.clone())
        .with_cache(cache.clone());
    let ExecutionOutcome::PendingSynthesis(pending) = execute_until_synthesis_with(
        vec![code.clone(), cached.clone(), write],
        None,
        PlannerConfig::default(),
        &ExecutorRegistry::with_default_cpu_arms(),
        &planner,
    ) else {
        panic!("expected pending");
    };
    assert!(
        pending.requests[0].prompt.contains("link: true"),
        "{}",
        pending.requests[0].prompt
    );
    assert!(
        pending.requests[0]
            .prompt
            .contains("prior: \"stored\" [semantic_judgment] (q=0.70)"),
        "{}",
        pending.requests[0].prompt
    );
    // A fresh process supplies the same services; the checkpoint holds no live handles.
    let restarted = OperationPlanner::new(PlannerConfig::default())
        .with_learned_registry(learned)
        .with_cache(cache);
    let ExecutionOutcome::Complete(run) = resume_plan_with(
        &pending.request_state,
        vec![SynthesisResult {
            operation_id: "write".into(),
            output: json!({"text": "done"}),
            cost: CostEstimate::default(),
            raw_confidence: None,
            observed_success: None,
            model_id: None,
        }],
        &ExecutorRegistry::with_default_cpu_arms(),
        &restarted,
    )
    .unwrap() else {
        panic!("expected complete")
    };
    let cached_receipt = run
        .receipts
        .iter()
        .find(|r| r.operation_id == "cached")
        .unwrap();
    assert_eq!(cached_receipt.executor, ExecutorKind::Cache);
    assert_eq!(
        cached_receipt.evidence,
        vec![EvidenceClass::SemanticJudgment]
    );
    let code_receipt = run
        .receipts
        .iter()
        .find(|r| r.operation_id == "code")
        .unwrap();
    assert!(matches!(
        code_receipt.executor,
        ExecutorKind::Learned { .. }
    ));
}

#[test]
fn t05_deadlock_and_quality_block_reports_list_only_unfinished_steps() {
    use compute_offload::resumable::{ExecutionError, ExecutionOutcome};
    // "done" completes; "mid" depends on it and on a ghost; "stuck" depends on
    // a ghost; "later" depends on stuck.
    let done = exact_producer();
    let mut mid = Operation {
        input_key: json!({"rows": [1], "predicate": {"op": ">", "value": 0}}),
        ..Operation::new("mid", OperationKind::PredicateFilter)
    };
    mid.dependencies = vec!["reach".into(), "ghost".into()];
    let mut stuck = Operation {
        input_key: json!({"rows": [1], "predicate": {"op": ">", "value": 0}}),
        ..Operation::new("stuck", OperationKind::PredicateFilter)
    };
    stuck.dependencies = vec!["ghost".into()];
    let later = Operation {
        dependencies: vec!["stuck".into()],
        ..synthesis("later", json!({"prompt": "x"}))
    };
    let ExecutionOutcome::Failed(failure) = execute_until_synthesis_with(
        vec![done, mid, stuck, later],
        None,
        PlannerConfig::default(),
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    ) else {
        panic!("expected deadlock")
    };
    let ExecutionError::DependencyDeadlock { blocked_operations } = failure.error else {
        panic!("expected deadlock error")
    };
    let ids: Vec<&str> = blocked_operations
        .iter()
        .map(|b| b.operation_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["mid", "stuck", "later"],
        "completed steps are not listed"
    );
    assert_eq!(
        failure.run.receipts.len(),
        1,
        "only the completed step has a receipt"
    );
    assert_eq!(
        blocked_operations[0].unsatisfied_dependencies,
        vec!["ghost".to_string()],
        "satisfied dependencies are excluded"
    );
    assert_eq!(
        blocked_operations[1].unsatisfied_dependencies,
        vec!["ghost".to_string()]
    );
    assert_eq!(
        blocked_operations[2].unsatisfied_dependencies,
        vec!["stuck".to_string()]
    );
    assert!(failure
        .run
        .receipts
        .iter()
        .any(|r| r.operation_id == "reach"));

    // A blocked step downstream of completed exact work: only the blocked
    // one is reported, and the completed receipt is retained.
    let mut hard2 = synthesis(
        "hard2",
        json!({"prompt": "answer", "pairs": {"$from": "reach", "path": "/derived_count"}}),
    );
    hard2.quality_policy = Some(QualityPolicy::Require {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.99).unwrap(),
    });
    hard2.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "m",
        CostEstimate {
            quality: 0.5,
            ..Default::default()
        },
    )];
    let ExecutionOutcome::Blocked(failure) = execute_until_synthesis_with(
        vec![exact_producer(), hard2],
        None,
        PlannerConfig::default(),
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    ) else {
        panic!("expected quality block after exact work")
    };
    let ExecutionError::QualityPolicy { blocked_operations } = failure.error else {
        panic!("expected quality error")
    };
    assert_eq!(blocked_operations.len(), 1);
    assert_eq!(blocked_operations[0].operation_id, "hard2");
    eprintln!(
        "receipts: {:?}",
        failure
            .run
            .receipts
            .iter()
            .map(|r| (&r.operation_id, &r.output))
            .collect::<Vec<_>>()
    );
    eprintln!(
        "steps: {:?}",
        failure
            .run
            .plan
            .steps
            .iter()
            .map(|s| (
                &s.operation.operation_id,
                &s.operation.dependencies,
                &s.blocked
            ))
            .collect::<Vec<_>>()
    );
    assert!(failure
        .run
        .receipts
        .iter()
        .any(|r| r.operation_id == "reach"));
    assert_eq!(
        failure
            .run
            .receipts
            .iter()
            .filter(|r| r.operation_id == "hard2")
            .count(),
        1
    );
}

#[test]
fn t10_pending_synthesis_budget_refusal_cancels_sibling_reservations() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits};
    let config = PlannerConfig {
        budget: Some(BudgetLimits {
            max_calls: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let outcome = execute_until_synthesis_with(
        vec![
            synthesis("a", json!({"prompt": "one"})),
            synthesis("b", json!({"prompt": "two"})),
        ],
        None,
        config,
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    );
    let ExecutionOutcome::Blocked(failure) = outcome else {
        panic!("expected budget block, got {outcome:?}");
    };
    let compute_offload::resumable::ExecutionError::Budget { operation_id, .. } = failure.error
    else {
        panic!("expected budget error")
    };
    assert_eq!(operation_id, "b");
    let budget = BudgetLedger::restore(failure.run.budget.unwrap()).unwrap();
    let totals = budget.totals();
    assert_eq!(totals.in_flight, 0);
    assert_eq!(
        totals.unresolved_in_flight, 0,
        "no sibling request was sent, so no provider result can be uncertain"
    );
    assert_eq!(totals.calls, 0);
    assert!(!failure.run.resolved_inputs.contains_key("a"));
    assert_eq!(
        failure.run.plan.steps.len(),
        2,
        "the refused run keeps its plan"
    );
    assert!(failure
        .run
        .ledger
        .entries
        .iter()
        .any(|e| e.operation_id == "b"));
}

#[test]
fn t02_binding_failure_on_a_ready_synthesis_step_does_not_pend_it() {
    let mut write = synthesis(
        "write",
        json!({"instruction": "explain", "value": {"$from": "ghost", "path": ""}}),
    );
    write.dependencies = vec!["reach".into()];
    let ExecutionOutcome::Complete(run) = execute_until_synthesis_with(
        vec![exact_producer(), write],
        None,
        PlannerConfig::default(),
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    ) else {
        panic!("expected complete with typed binding failure")
    };
    let receipt = run
        .receipts
        .iter()
        .find(|r| r.operation_id == "write")
        .unwrap();
    assert!(matches!(
        receipt.error,
        Some(compute_offload::binding::BindingError::UnknownProducer { .. })
    ));
}

#[test]
fn executor_preference_rank_orders_cache_before_models() {
    let ranked = [
        ExecutorKind::Cache,
        ExecutorKind::CpuAffordance,
        ExecutorKind::Verification,
        ExecutorKind::Learned {
            executor_id: "l".into(),
            version: "v".into(),
        },
        ExecutorKind::CheapModel,
        ExecutorKind::ExpensiveModel,
    ];
    // Cache beats a model at equal cost/quality; learned beats cheap model.
    let cache_op = Operation {
        candidates: vec![
            PhysicalCandidate::model(
                ExecutorKind::CheapModel,
                "m",
                CostEstimate {
                    quality: 0.9,
                    ..Default::default()
                },
            ),
            PhysicalCandidate {
                executor: ExecutorKind::Cache,
                affordance_id: None,
                model_id: None,
                cost: CostEstimate {
                    quality: 0.9,
                    ..Default::default()
                },
                notes: vec![],
            },
        ],
        ..synthesis("rank", json!({"prompt": "x"}))
    };
    let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![cache_op]);
    assert_eq!(plan.steps[0].selected.executor, ExecutorKind::Cache);
    // Equal-cost ties resolve by preference rank across every arm.
    let cost = CostEstimate {
        quality: 0.9,
        ..Default::default()
    };
    for (preferred, other) in ranked.iter().zip(ranked.iter().skip(1)) {
        let op = Operation {
            candidates: vec![
                PhysicalCandidate {
                    executor: other.clone(),
                    affordance_id: None,
                    model_id: None,
                    cost,
                    notes: vec![],
                },
                PhysicalCandidate {
                    executor: preferred.clone(),
                    affordance_id: None,
                    model_id: None,
                    cost,
                    notes: vec![],
                },
            ],
            ..synthesis(
                if matches!(preferred, ExecutorKind::Learned { .. }) {
                    "tie-learned"
                } else {
                    "tie"
                },
                json!({"prompt": "x"}),
            )
        };
        let mut learned = LearnedRegistry::default();
        learned.register(Arc::new(TieLearned)).unwrap();
        let planner =
            OperationPlanner::new(PlannerConfig::default()).with_learned_registry(learned);
        let plan = planner.plan(vec![op]);
        assert_eq!(
            plan.steps[0].selected.executor, *preferred,
            "{preferred:?} vs {other:?}"
        );
    }
}

struct TieLearned;
impl compute_offload::LearnedExecutor for TieLearned {
    fn id(&self) -> &str {
        "l"
    }
    fn version(&self) -> &str {
        "v"
    }
    fn accepts(&self, op: &Operation) -> bool {
        op.operation_id == "tie-learned"
    }
    fn parameter_count(&self) -> u64 {
        1
    }
    fn prior_confidence(&self, _: &Operation) -> f64 {
        0.9
    }
    fn run(
        &self,
        _: &Operation,
        _: &compute_offload::BoundInputs,
    ) -> compute_offload::LearnedOutput {
        compute_offload::LearnedOutput {
            value: json!({}),
            raw_confidence: 0.9,
        }
    }
}

#[test]
fn error_displays_name_the_operation_and_reason() {
    use compute_offload::binding::BindingError;
    use compute_offload::resumable::ResumeError;
    let cases: Vec<Box<dyn std::error::Error>> = vec![
        Box::new(BindingError::UnknownProducer {
            operation_id: "p".into(),
        }),
        Box::new(BindingError::PathMissing {
            operation_id: "p".into(),
            path: "/x".into(),
        }),
        Box::new(BindingError::ProducerFailed {
            operation_id: "p".into(),
        }),
        Box::new(ResumeError::InvalidState {
            reason: "bad".into(),
        }),
        Box::new(ResumeError::IntegrityMismatch),
        Box::new(ResumeError::UnexpectedResult {
            operation_id: "p".into(),
        }),
        Box::new(ResumeError::DuplicateResult {
            operation_id: "p".into(),
        }),
        Box::new(ResumeError::MissingResult {
            operation_id: "p".into(),
        }),
        Box::new(ResumeError::InvalidTelemetry {
            operation_id: "p".into(),
            reason: "nan".into(),
        }),
        Box::new(ResumeError::QualityPolicy {
            operation_id: "p".into(),
            reason: "below".into(),
        }),
    ];
    for error in cases {
        let text = error.to_string();
        assert!(
            text.contains('p') || text.contains("integrity") || text.contains("bad"),
            "{text}"
        );
    }
}

#[test]
fn t03_require_with_qualifying_route_and_nonfinite_quality_are_decided_before_dispatch() {
    let mut op = synthesis("ok", json!({"prompt": "answer"}));
    op.quality_policy = Some(QualityPolicy::Require {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.9).unwrap(),
    });
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "m",
        CostEstimate {
            quality: 0.95,
            ..Default::default()
        },
    )];
    let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![op.clone()]);
    assert!(plan.steps[0].blocked.is_none());
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "m",
        CostEstimate {
            quality: f64::NAN,
            ..Default::default()
        },
    )];
    let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![op.clone()]);
    let block = plan.steps[0]
        .blocked
        .as_ref()
        .expect("non-finite quality cannot satisfy require");
    assert_eq!(block.metric, "precision");
    assert!(block.reason.contains("precision"));
    // Exploratory and permit_degraded never block at plan time.
    op.quality_policy = Some(QualityPolicy::Exploratory);
    assert!(OperationPlanner::new(PlannerConfig::default())
        .plan(vec![op.clone()])
        .steps[0]
        .blocked
        .is_none());
    op.quality_policy = Some(QualityPolicy::PermitDegraded {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.9).unwrap(),
    });
    let run = execute_operations_with_registry(
        vec![op],
        None,
        PlannerConfig::default(),
        &host_registry(),
    );
    assert!(run.plan.steps[0].blocked.is_none());
    assert!(
        run.receipts[0].degraded.is_none(),
        "echo fixture quality 0.9 meets the minimum"
    );
}

#[test]
fn relation_lines_require_two_string_endpoints_and_nonempty_rows() {
    let receipts = BTreeMap::from([(
        "p".to_string(),
        ExecutionReceipt::finalize_with_model(
            &exact_producer(),
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate {
                quality: 1.0,
                ..Default::default()
            },
            json!({}),
        ),
    )]);
    for (value, expected_lines) in [
        (json!([["a", "b"], ["c", "d"]]), 2),
        (json!([["a", 1]]), 1),            // not a relation: one JSON line
        (json!([["a"]]), 1),               // single-column rows are not pairs
        (json!([]), 1),                    // empty array renders as one line
        (json!([["a", "b", "extra"]]), 1), // projection keeps first two endpoints
    ] {
        let declared = json!({"rows": {"$from": "p", "path": ""}});
        let resolved = json!({"rows": value});
        let context = ResolvedContext::from_resolved_input(&declared, &resolved, &receipts);
        if expected_lines == 2 {
            assert_eq!(
                context
                    .facts
                    .iter()
                    .map(|f| f.line.as_str())
                    .collect::<Vec<_>>(),
                vec!["rows: a,b", "rows: c,d"]
            );
        } else if value == json!([["a", "b", "extra"]]) {
            assert_eq!(context.facts[0].line, "rows: a,b");
        } else {
            assert_eq!(context.facts.len(), 1);
            assert!(
                context.facts[0].line.starts_with("rows: ["),
                "{}",
                context.facts[0].line
            );
        }
    }
}

#[test]
fn budget_boundaries_are_inclusive_and_reservation_identity_is_unique() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, ReservationState, SpendKind};
    let ledger = BudgetLedger::new(BudgetLimits {
        max_calls: Some(2),
        max_concurrent: Some(2),
        ..Default::default()
    });
    let a = ledger
        .reserve(
            "a",
            SpendKind::Synthesis,
            CostEstimate {
                prompt_tokens: 1.0,
                ..Default::default()
            },
        )
        .unwrap();
    let b = ledger
        .reserve(
            "a",
            SpendKind::Retry,
            CostEstimate {
                prompt_tokens: 1.0,
                ..Default::default()
            },
        )
        .unwrap();
    assert_ne!(
        a.reservation_id, b.reservation_id,
        "sequence distinguishes retries of one operation"
    );
    assert_eq!(a.invocation_id, "a");
    assert_eq!(ledger.state(&a), Some(ReservationState::InFlight));
    let fresh = BudgetLedger::new(BudgetLimits {
        max_calls: Some(1),
        ..Default::default()
    });
    fresh
        .reserve("first", SpendKind::Synthesis, CostEstimate::default())
        .unwrap();
    assert!(
        fresh
            .reserve("second", SpendKind::Synthesis, CostEstimate::default())
            .is_err(),
        "a fresh ledger starts with zero calls"
    );
    assert!(
        ledger
            .reserve("c", SpendKind::Synthesis, CostEstimate::default())
            .is_err(),
        "third call exceeds max_calls=2"
    );
    let totals = ledger.totals();
    assert_eq!(totals.in_flight, 2);
    assert_eq!(totals.calls, 2);
    assert_eq!(totals.reserved_prompt_tokens, 2.0);
    assert_eq!(totals.unresolved_in_flight, 0);
    assert_eq!(totals.reconciled_events, 0);
    // Concurrency limit counts only in-flight, not reconciled work.
    let receipt = ExecutionReceipt::finalize_with_model(
        &synthesis("a", Value::Null),
        ExecutorKind::CheapModel,
        None,
        CostEstimate {
            prompt_tokens: 1.0,
            ..Default::default()
        },
        json!({}),
    );
    ledger.reconcile(&a, &receipt).unwrap();
    let c = ledger.reserve("c", SpendKind::Synthesis, CostEstimate::default());
    assert!(c.is_err(), "calls limit still applies after reconcile");
    let concurrent = BudgetLedger::new(BudgetLimits {
        max_concurrent: Some(2),
        ..Default::default()
    });
    let x = concurrent
        .reserve(
            "x",
            SpendKind::ExactWork,
            CostEstimate {
                cpu_ms: 5.0,
                ..Default::default()
            },
        )
        .unwrap();
    let x2 = concurrent
        .reserve("x2", SpendKind::ExactWork, CostEstimate::default())
        .unwrap();
    assert_eq!(
        concurrent.totals().in_flight,
        2,
        "two in-flight reservations reach but do not exceed the limit"
    );
    assert!(matches!(
        concurrent.reserve("y", SpendKind::ExactWork, CostEstimate::default()),
        Err(compute_offload::budget::BudgetError::ConcurrencyExceeded {
            in_flight: 2,
            limit: 2
        })
    ));
    concurrent.cancel(&x2).unwrap();
    concurrent.write_off(&x2).unwrap();
    let exact_receipt = ExecutionReceipt::finalize_with_model(
        &Operation::new("x", OperationKind::PredicateFilter),
        ExecutorKind::CpuAffordance,
        None,
        CostEstimate {
            cpu_ms: 7.0,
            ..Default::default()
        },
        json!({}),
    )
    .with_unobserved_cpu();
    concurrent.reconcile(&x, &exact_receipt).unwrap();
    let totals = concurrent.totals();
    assert_eq!(totals.observed_cpu_ms, 0.0);
    assert_eq!(totals.unobserved_cpu_ms_estimated, 5.0);
    assert_eq!(totals.unpriced_events, 1);
    concurrent
        .reserve("y", SpendKind::ExactWork, CostEstimate::default())
        .unwrap();
    // write_off only clears cancelled exposure, never in-flight or reconciled.
    let y = concurrent
        .snapshot()
        .reservations
        .into_iter()
        .find(|r| r.reservation.operation_id == "y")
        .unwrap()
        .reservation;
    concurrent.write_off(&y).unwrap();
    assert_eq!(concurrent.state(&y), Some(ReservationState::InFlight));
    concurrent.cancel(&y).unwrap();
    concurrent.write_off(&y).unwrap();
    assert_eq!(concurrent.totals().cancelled_exposure_prompt_tokens, 0.0);
    assert_eq!(
        concurrent.totals().unresolved_in_flight,
        2,
        "x2 and y were both cancelled and written off"
    );
    // A cancelled reservation can still be reconciled when the outcome arrives.
    let z = concurrent
        .reserve(
            "z",
            SpendKind::ExactWork,
            CostEstimate {
                prompt_tokens: 3.0,
                ..Default::default()
            },
        )
        .unwrap();
    concurrent.cancel(&z).unwrap();
    assert_eq!(concurrent.totals().cancelled_exposure_prompt_tokens, 3.0);
    let z_receipt = ExecutionReceipt::finalize_with_model(
        &Operation::new("z", OperationKind::PredicateFilter),
        ExecutorKind::CpuAffordance,
        None,
        receipt.cost,
        json!({}),
    );
    concurrent.reconcile(&z, &z_receipt).unwrap();
    let totals = concurrent.totals();
    assert_eq!(totals.cancelled_exposure_prompt_tokens, 0.0);
    assert_eq!(totals.reconciled_events, 2);
}

#[test]
fn receipt_hash_binds_every_additive_evidence_field() {
    use compute_offload::contracts::{QualityEvidence, ReceiptId, UnitInterval};
    use compute_offload::executors::DegradedOutcome;
    let op = synthesis("h", Value::Null);
    let base = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CheapModel,
        Some("m".into()),
        CostEstimate {
            quality: 0.6,
            ..Default::default()
        },
        json!({"text": "x"}),
    );
    let with_evidence = base
        .clone()
        .with_evidence(vec![EvidenceClass::SemanticJudgment]);
    let with_reports = base
        .clone()
        .with_quality_reports(vec![QualityEvidence::RawConfidence {
            value: UnitInterval::try_from(0.6).unwrap(),
        }]);
    let with_coverage =
        base.clone()
            .with_coverage(CoverageScope::Sampled, 1, Some(2), vec!["half".into()]);
    let with_degraded = base.clone().with_degraded(DegradedOutcome {
        metric: "precision".into(),
        minimum: 0.9,
        achieved: 0.6,
        reason: "below".into(),
    });
    let calibrated = base
        .clone()
        .with_quality_reports(vec![QualityEvidence::CalibratedEstimate {
            metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
            value: UnitInterval::try_from(0.6).unwrap(),
            calibration: ReceiptId::new("cal-1").unwrap(),
        }]);
    for receipt in [
        &with_evidence,
        &with_reports,
        &with_coverage,
        &with_degraded,
        &calibrated,
    ] {
        assert!(receipt.verify_hash());
        assert_ne!(
            receipt.receipt_hash, base.receipt_hash,
            "additive field must change the hash"
        );
        let mut tampered = receipt.clone();
        tampered.receipt_hash = base.receipt_hash.clone();
        assert!(
            !tampered.verify_hash(),
            "dropping an additive field must fail verification"
        );
    }
    // Empty additive collections keep the legacy hash.
    let empty = base
        .clone()
        .with_evidence(vec![])
        .with_quality_reports(vec![]);
    assert_eq!(empty.receipt_hash, base.receipt_hash);
    assert!(base.verify_hash());
}

#[test]
fn budget_kind_follows_the_selected_route_and_operation_kind() {
    use compute_offload::budget::{BudgetLedger, BudgetLimits, SpendKind};
    let ledger = BudgetLedger::new(BudgetLimits::default());
    // A synthesis operation routed to a cache arm still reserves as synthesis.
    let mut op = synthesis("s", json!({"prompt": "x"}));
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "m",
        CostEstimate::default(),
    )];
    let mut cache = InMemoryComputationCache::default();
    let stored = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CheapModel,
        Some("m".into()),
        CostEstimate {
            quality: 0.9,
            ..Default::default()
        },
        json!({"text": "cached"}),
    );
    cache.put_receipt(&op, 0, &stored);
    let planner = OperationPlanner::new(PlannerConfig::default()).with_cache(cache);
    let run =
        execute_operations_with_services(vec![op], None, &planner, &host_registry(), Some(&ledger));
    assert_eq!(run.receipts[0].executor, ExecutorKind::Cache);
    // Cache arm does not reserve.
    assert_eq!(ledger.totals().calls, 0);
    // A synthesis-kind operation whose selected arm is a learned executor
    // still reserves as synthesis, because the operation kind is model work.
    let mut learned_synth = synthesis("ls", json!({"prompt": "x"}));
    learned_synth.candidates = vec![PhysicalCandidate {
        executor: ExecutorKind::Learned {
            executor_id: "synth-learned".into(),
            version: "v1".into(),
        },
        affordance_id: None,
        model_id: None,
        cost: CostEstimate {
            quality: 0.9,
            ..Default::default()
        },
        notes: vec![],
    }];
    let mut learned = LearnedRegistry::default();
    learned.register(Arc::new(SynthLearned)).unwrap();
    let lp = OperationPlanner::new(PlannerConfig::default()).with_learned_registry(learned);
    let run = execute_operations_with_services(
        vec![learned_synth],
        None,
        &lp,
        &ExecutorRegistry::with_default_cpu_arms(),
        Some(&ledger),
    );
    assert!(matches!(
        run.receipts[0].executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(
        ledger
            .snapshot()
            .reservations
            .last()
            .unwrap()
            .reservation
            .kind,
        SpendKind::Synthesis
    );
    let mut code = Operation {
        input_key: json!({"prompt": "x"}),
        ..Operation::new("c", OperationKind::NeuralSynthesis)
    };
    code.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "m",
        CostEstimate {
            prompt_tokens: 5.0,
            quality: 0.9,
            ..Default::default()
        },
    )];
    let run = execute_operations_with_services(
        vec![code],
        None,
        &OperationPlanner::new(PlannerConfig::default()),
        &host_registry(),
        Some(&ledger),
    );
    assert_eq!(run.receipts[0].executor, ExecutorKind::CheapModel);
    let snapshot = ledger.snapshot();
    assert_eq!(snapshot.reservations.len(), 2);
    assert_eq!(
        snapshot.reservations[1].reservation.kind,
        SpendKind::Synthesis
    );
    // An exact route reserves as exact work.
    let run = execute_operations_with_services(
        vec![exact_producer()],
        None,
        &OperationPlanner::new(PlannerConfig::default()),
        &host_registry(),
        Some(&ledger),
    );
    assert_eq!(run.receipts[0].executor, ExecutorKind::CpuAffordance);
    let snapshot = ledger.snapshot();
    let exact = snapshot
        .reservations
        .iter()
        .find(|r| r.reservation.operation_id == "reach")
        .unwrap();
    assert_eq!(exact.reservation.kind, SpendKind::ExactWork);
}

struct CodeExecHostModel;
impl OperationExecutor for CodeExecHostModel {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::CodeExec
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::ExpensiveModel,
            Some("frontier".into()),
            CostEstimate {
                quality: 0.99,
                ..Default::default()
            },
            op.input_key.clone(),
        )
    }
}

struct SynthLearned;
impl compute_offload::LearnedExecutor for SynthLearned {
    fn id(&self) -> &str {
        "synth-learned"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn accepts(&self, op: &Operation) -> bool {
        op.kind == OperationKind::NeuralSynthesis
    }
    fn parameter_count(&self) -> u64 {
        1
    }
    fn prior_confidence(&self, _: &Operation) -> f64 {
        0.9
    }
    fn run(
        &self,
        _: &Operation,
        _: &compute_offload::BoundInputs,
    ) -> compute_offload::LearnedOutput {
        compute_offload::LearnedOutput {
            value: json!({"text": "ok"}),
            raw_confidence: 0.9,
        }
    }
}

#[test]
fn learned_handoff_boundary_at_exactly_the_floor_does_not_hand_off() {
    use compute_offload::executors::learned::BoundInputs;
    use compute_offload::{LearnedExecutor, LearnedOutput, LearnedRegistry};
    struct AtFloor;
    impl LearnedExecutor for AtFloor {
        fn id(&self) -> &str {
            "at-floor"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn accepts(&self, op: &Operation) -> bool {
            op.kind == OperationKind::CodeExec
        }
        fn parameter_count(&self) -> u64 {
            1
        }
        fn prior_confidence(&self, _: &Operation) -> f64 {
            0.8
        }
        fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
            LearnedOutput {
                value: json!({"ok": true}),
                raw_confidence: 0.8,
            }
        }
    }
    let mut learned = LearnedRegistry::default();
    learned.register(Arc::new(AtFloor)).unwrap();
    let planner = OperationPlanner::new(PlannerConfig::default()).with_learned_registry(learned);
    let mut op = Operation {
        input_key: json!({}),
        quality_floor: 0.8,
        ..Operation::new("c", OperationKind::CodeExec)
    };
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "frontier",
        CostEstimate {
            quality: 0.99,
            prompt_tokens: 1000.0,
            ..Default::default()
        },
    )];
    let run = execute_operations_with_planner(vec![op], None, &planner, &host_registry());
    assert_eq!(
        run.receipts.len(),
        1,
        "fitness equal to the floor is accepted without handoff"
    );
    assert!(matches!(
        run.receipts[0].executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(run.receipts[0].output, json!({"ok": true}));
}

#[test]
fn quality_reports_and_cpu_observation_change_the_hash_only_when_present() {
    use compute_offload::contracts::{QualityEvidence, UnitInterval};
    let op = synthesis("q", Value::Null);
    let base = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CheapModel,
        None,
        CostEstimate::default(),
        json!({}),
    );
    let reports = base
        .clone()
        .with_quality_reports(vec![QualityEvidence::RawConfidence {
            value: UnitInterval::try_from(0.5).unwrap(),
        }]);
    assert_ne!(reports.receipt_hash, base.receipt_hash);
    let mut stripped = reports.clone();
    stripped.quality_reports = vec![];
    assert!(
        !stripped.verify_hash(),
        "removing reports without resealing fails"
    );
    // A receipt whose stored hash was computed without the reports must not
    // verify once reports are present, even under the legacy encoding.
    let mut forged = base.clone();
    forged.quality_reports = reports.quality_reports.clone();
    assert!(!forged.verify_hash());
    let unobserved = base.clone().with_unobserved_cpu();
    assert_ne!(unobserved.receipt_hash, base.receipt_hash);
    assert!(unobserved.verify_hash());
}

#[test]
fn non_cache_selected_arm_never_reuses_a_fresh_cache_entry() {
    // The cache holds a fresh entry, but the operation declares only a model
    // arm with a higher quality; the planner picks the model, not the cache.
    let mut op = synthesis("nc", json!({"prompt": "x"}));
    op.quality_floor = 0.8;
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "m",
        CostEstimate {
            quality: 0.95,
            prompt_tokens: 1000.0,
            ..Default::default()
        },
    )];
    let mut cache = InMemoryComputationCache::default();
    let stored = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CheapModel,
        Some("m".into()),
        CostEstimate {
            quality: 0.6,
            ..Default::default()
        },
        json!({"text": "cached"}),
    );
    cache.put_receipt(&op, 0, &stored);
    let planner = OperationPlanner::new(PlannerConfig::default()).with_cache(cache);
    let run = execute_operations_with_planner(vec![op], None, &planner, &host_registry());
    assert_ne!(run.receipts[0].executor, ExecutorKind::Cache);
    assert_eq!(run.receipts[0].output, json!({"received": {"prompt": "x"}}));
    assert_ne!(
        run.receipts[0].output,
        json!({"text": "cached"}),
        "a non-cache arm must not read the cache entry"
    );
}

#[test]
fn learned_fitness_just_below_the_floor_hands_off_even_by_epsilon() {
    use compute_offload::executors::learned::BoundInputs;
    use compute_offload::{LearnedExecutor, LearnedOutput, LearnedRegistry};
    struct JustBelow;
    impl LearnedExecutor for JustBelow {
        fn id(&self) -> &str {
            "just-below"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn accepts(&self, op: &Operation) -> bool {
            op.kind == OperationKind::CodeExec
        }
        fn parameter_count(&self) -> u64 {
            1
        }
        fn prior_confidence(&self, _: &Operation) -> f64 {
            0.9
        }
        fn estimated_cost(&self, _: &Operation) -> CostEstimate {
            CostEstimate {
                prompt_tokens: 1.0,
                ..Default::default()
            }
        }
        fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
            LearnedOutput {
                value: json!({"ok": false}),
                raw_confidence: 0.5,
            }
        }
    }
    let mut learned = LearnedRegistry::default();
    learned.register(Arc::new(JustBelow)).unwrap();
    let planner = OperationPlanner::new(PlannerConfig::default()).with_learned_registry(learned);
    // CodeExec has no shipped executor; the host supplies the model fallback.
    let mut host = ExecutorRegistry::with_default_cpu_arms();
    host.register(Box::new(CodeExecHostModel));
    let mut op = Operation {
        input_key: json!({}),
        quality_floor: 0.8,
        ..Operation::new("c", OperationKind::CodeExec)
    };
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "frontier",
        CostEstimate {
            quality: 0.99,
            prompt_tokens: 1000.0,
            ..Default::default()
        },
    )];
    let run = execute_operations_with_planner(vec![op], None, &planner, &host);
    assert_eq!(run.receipts.len(), 2);
    assert!(matches!(
        run.receipts[0].executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(run.receipts[0].fitness, Some(0.5));
    assert_eq!(run.receipts[1].executor, ExecutorKind::ExpensiveModel);
    assert_eq!(
        run.receipts[1].output["learned_handoff"]["value"],
        json!({"ok": false})
    );
    assert_eq!(
        run.receipts[1].output["learned_handoff"]["fitness"],
        json!(0.5)
    );
}
