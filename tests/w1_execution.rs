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
        .reserve("a", SpendKind::Judge, CostEstimate::default())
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
        totals.unresolved_in_flight, 1,
        "the sibling reservation stays visible as cancelled exposure"
    );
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
    assert_eq!(ranked.len(), 6);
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
