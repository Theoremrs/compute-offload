//! W1 execution-gap acceptance: T02 mixed bindings, T03 quality enforcement,
//! T04 cache uncertainty, T05 restart with injected services, T10 budget.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use compute_offload::context::{ContextPacket, ResolvedContext};
use compute_offload::contracts::{CoverageScope, EvidenceClass, QualityPolicy};
use compute_offload::executors::{
    execute_operations_with_planner, execute_operations_with_registry, ExecutionContext,
    ExecutionReceipt, ExecutorRegistry, OperationExecutor,
};
use compute_offload::resumable::{
    execute_until_synthesis_with, resume_plan_with, ExecutionOutcome, SynthesisResult,
};
use compute_offload::{
    CostEstimate, ExecutorKind, InMemoryComputationCache, Operation, OperationKind,
    OperationPlanner, PhysicalCandidate, PlannerConfig,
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
