use compute_offload::budget::{BudgetLedger, BudgetLimits, ReservationState};
use compute_offload::contracts::{EvidenceClass, OperatorName, QualityPolicy, UnitInterval};
use compute_offload::costs::PricingTable;
use compute_offload::executors::learned::{BoundInputs, RegistryError};
use compute_offload::executors::{
    execute_operations_with_planner, ExecutionContext, ExecutionReceipt, ExecutorRegistry,
    OperationExecutor,
};
use compute_offload::resumable::{
    execute_until_synthesis_with, resume_plan_with, ExecutionOutcome, SynthesisResult,
};
use compute_offload::{
    Calibrator, CostEstimate, DefaultCalibrator, ExecutorKind, LearnedExecutor, LearnedOutput,
    LearnedRegistry, Operation, OperationKind, OperationPlanner, Outcome, PhysicalCandidate,
    PlannerConfig,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct StubLearned {
    confidence: f64,
    parameters: u64,
}
impl LearnedExecutor for StubLearned {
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
        self.parameters
    }
    fn prior_confidence(&self, _: &Operation) -> f64 {
        0.95
    }
    fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
        LearnedOutput {
            value: json!({"node_ids":[17,23]}),
            raw_confidence: self.confidence,
        }
    }
}
struct HostModel;
impl OperationExecutor for HostModel {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(
            kind,
            OperationKind::CodeExec | OperationKind::NeuralSynthesis
        )
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::ExpensiveModel,
            Some("fixture-frontier".into()),
            CostEstimate {
                quality: 0.99,
                ..CostEstimate::default()
            },
            op.input_key.clone(),
        )
    }
}
fn planner(confidence: f64) -> OperationPlanner {
    let mut registry = LearnedRegistry::default();
    registry
        .register(Arc::new(StubLearned {
            confidence,
            parameters: 100,
        }))
        .unwrap();
    OperationPlanner::new(PlannerConfig::default()).with_learned_registry(registry)
}
fn op() -> Operation {
    let mut op = Operation::new("link", OperationKind::CodeExec);
    op.quality_floor = 0.8;
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "fixture-frontier",
        CostEstimate {
            quality: 0.99,
            prompt_tokens: 1000.0,
            ..CostEstimate::default()
        },
    )];
    op
}
fn host() -> ExecutorRegistry {
    let mut host = ExecutorRegistry::with_default_cpu_arms();
    host.register(Box::new(HostModel));
    host
}
#[test]
fn learned_mixed_dag_receipts_bind_and_cover_fitness_and_latency() {
    let mut synth = Operation::new("synth", OperationKind::NeuralSynthesis);
    synth.input_key = json!({"linked":{"$from":"link","path":"/node_ids"}});
    synth.candidates = op().candidates;
    let run = execute_operations_with_planner(vec![op(), synth], None, &planner(0.9), &host());
    let receipt = &run.receipts[0];
    assert_eq!(receipt.executor_id.as_deref(), Some("fixture-linker"));
    assert_eq!(receipt.executor_version.as_deref(), Some("v1"));
    assert_eq!(receipt.fitness, Some(0.9));
    assert!(receipt.verify_hash());
    assert!(receipt.cost.latency_ms >= 0.0);
    assert_eq!(run.resolved_inputs["synth"]["linked"], json!([17, 23]));
    assert_eq!(run.learned_feedback.len(), 1);
    assert_eq!(run.learned_feedback[0].raw_confidence, 0.9);
    let mut forged = receipt.clone();
    forged.fitness = Some(1.0);
    assert!(!forged.verify_hash());
    forged = receipt.clone();
    forged.cost.latency_ms += 1.0;
    assert!(!forged.verify_hash());
}
#[test]
fn below_floor_hands_value_to_next_candidate_without_retry() {
    let run = execute_operations_with_planner(vec![op()], None, &planner(0.2), &host());
    assert_eq!(run.receipts.len(), 2);
    assert!(matches!(
        run.receipts[0].executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(run.receipts[1].executor, ExecutorKind::ExpensiveModel);
    assert_eq!(
        run.receipts[1].output["learned_handoff"]["value"],
        json!({"node_ids":[17,23]})
    );
    assert_eq!(run.learned_feedback.len(), 1);
    assert!(run.receipts.iter().all(ExecutionReceipt::verify_hash));
}
#[test]
fn replanning_binds_low_fitness_value_even_when_rows_are_unchanged() {
    let planner = planner(0.2);
    let (receipt, _) = planner
        .runtime
        .registry
        .execute(
            &op(),
            &ExecutorKind::Learned {
                executor_id: "fixture-linker".into(),
                version: "v1".into(),
            },
            planner.runtime.calibrator.as_ref(),
        )
        .unwrap();
    let completed = compute_offload::replan::OperationResult {
        operation_id: "link".into(),
        output_rows: op().estimated_rows,
        observed_quality: 0.2,
        receipt,
    };
    let plan =
        compute_offload::replan::replan(&planner, vec![op()], std::slice::from_ref(&completed));
    assert_eq!(
        plan.steps[0].selected.executor,
        ExecutorKind::ExpensiveModel
    );
    assert_eq!(
        plan.steps[0].operation.input_key["learned_handoff"]["value"],
        json!({"node_ids":[17,23]})
    );
    let again = compute_offload::replan::replan(
        &planner,
        vec![plan.steps[0].operation.clone()],
        &[completed],
    );
    assert_eq!(
        again.steps[0].operation.input_key,
        plan.steps[0].operation.input_key
    );
    assert_eq!(
        again.steps[0].selected.executor,
        ExecutorKind::ExpensiveModel
    );
}
#[test]
fn registry_limit_and_calibration_version_isolation() {
    let mut registry = LearnedRegistry::default();
    assert_eq!(
        registry.register(Arc::new(StubLearned {
            confidence: 1.0,
            parameters: 100_000_000
        })),
        Err(RegistryError::ParameterLimit)
    );
    let v1 = ExecutorKind::Learned {
        executor_id: "fixture-linker".into(),
        version: "v1".into(),
    };
    let v2 = ExecutorKind::Learned {
        executor_id: "fixture-linker".into(),
        version: "v2".into(),
    };
    let mut cal = DefaultCalibrator::default();
    cal.observe(&v1, 0.9, Outcome::Failure);
    assert_eq!(cal.fitness(&v1, 0.9), 0.0);
    assert_eq!(cal.fitness(&v2, 0.9), 0.9);
    assert_eq!(cal.fitness(&v2, f64::NAN), 0.0);
}
#[test]
fn v0_receipt_payload_and_hash_remain_unchanged() {
    let receipt = ExecutionReceipt::finalize_with_model(
        &op(),
        ExecutorKind::ExpensiveModel,
        None,
        CostEstimate::default(),
        json!(true),
    );
    let historical_hash = compute_offload::graph::stable_hash(json!({
        "operation_id":receipt.operation_id, "kind":receipt.kind, "executor":receipt.executor,
        "model_id":receipt.model_id, "cost":receipt.cost, "output":receipt.output,"error":receipt.error
    }));
    assert_eq!(receipt.receipt_hash, historical_hash);
    let serialized = serde_json::to_value(&receipt).unwrap();
    assert!(serialized.get("fitness").is_none());
    let restored: ExecutionReceipt = serde_json::from_value(serialized).unwrap();
    assert!(restored.verify_hash());
}

#[test]
fn learned_refusal_after_binding_replans_to_available_host_without_retry() {
    struct UnboundOnly;
    impl LearnedExecutor for UnboundOnly {
        fn id(&self) -> &str {
            "unbound-fixture"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn accepts(&self, op: &Operation) -> bool {
            op.kind == OperationKind::CodeExec && op.input_key["value"].get("$from").is_some()
        }
        fn parameter_count(&self) -> u64 {
            1
        }
        fn prior_confidence(&self, _: &Operation) -> f64 {
            1.0
        }
        fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
            panic!("binding refused this fixture; it must not run")
        }
    }
    let mut registry = LearnedRegistry::default();
    registry.register(Arc::new(UnboundOnly)).unwrap();
    let planner = OperationPlanner::new(PlannerConfig {
        budget: Some(BudgetLimits {
            max_calls: Some(2),
            max_concurrent: Some(1),
            ..BudgetLimits::default()
        }),
        ..PlannerConfig::default()
    })
    .with_learned_registry(registry);
    let mut source = op();
    source.operation_id = "source".into();
    source.input_key = json!(17);
    let mut consumer = op();
    consumer.input_key = json!({"value":{"$from":"source"}});
    let run = execute_operations_with_planner(vec![source, consumer], None, &planner, &host());
    assert!(matches!(
        run.plan
            .steps
            .iter()
            .find(|step| step.operation.operation_id == "link")
            .unwrap()
            .selected
            .executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(run.receipts.len(), 2);
    assert_eq!(run.receipts[1].executor, ExecutorKind::ExpensiveModel);
    assert_eq!(run.receipts[1].output, json!({"value":17}));
    assert!(run.learned_feedback.is_empty());
    assert!(run.receipts.iter().all(ExecutionReceipt::verify_hash));
    let budget = run.budget.expect("a configured run snapshots");
    assert_eq!(
        budget.reservations.len(),
        2,
        "the binding refusal did not dispatch or use either model call"
    );
    assert!(budget
        .reservations
        .iter()
        .all(|record| record.state == ReservationState::Reconciled));
}

#[test]
fn actual_outcome_feedback_recalibrates_the_next_planner_snapshot() {
    let initial = planner(0.9);
    let run = execute_operations_with_planner(vec![op()], None, &initial, &host());
    assert!(matches!(
        run.receipts[0].executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(run.learned_feedback[0].outcome, None);
    let mut labelled = run.learned_feedback;
    labelled[0].outcome = Some(Outcome::Failure);
    let mut calibrator = DefaultCalibrator::default();
    compute_offload::feedback::observe_learned_feedback(&mut calibrator, &labelled);
    let updated = initial.with_calibrator(Arc::new(calibrator));
    let next = updated.plan(vec![op()]);
    assert_eq!(
        next.steps[0].selected.executor,
        ExecutorKind::ExpensiveModel
    );
}

#[test]
fn repeated_replan_preserves_distinct_producer_receipts_from_one_learned_version() {
    let planner = planner(0.2);
    let mut remaining = op();
    remaining.dependencies = vec!["a".into(), "b".into()];
    let completed = ["a", "b"]
        .into_iter()
        .map(|id| {
            let mut producer = op();
            producer.operation_id = id.into();
            let (receipt, _) = planner
                .runtime
                .registry
                .execute(
                    &producer,
                    &ExecutorKind::Learned {
                        executor_id: "fixture-linker".into(),
                        version: "v1".into(),
                    },
                    planner.runtime.calibrator.as_ref(),
                )
                .unwrap();
            compute_offload::replan::OperationResult {
                operation_id: id.into(),
                output_rows: producer.estimated_rows,
                observed_quality: 0.2,
                receipt,
            }
        })
        .collect::<Vec<_>>();
    let first = compute_offload::replan::replan(&planner, vec![remaining], &completed);
    let input = &first.steps[0].operation.input_key;
    assert_eq!(
        input["learned_handoff"]["source_receipt"],
        completed[1].receipt.receipt_hash
    );
    assert_eq!(
        input["input"]["learned_handoff"]["source_receipt"],
        completed[0].receipt.receipt_hash
    );
    let replay = compute_offload::replan::replan(
        &planner,
        vec![first.steps[0].operation.clone()],
        &completed,
    );
    assert_eq!(&replay.steps[0].operation.input_key, input);
}

#[test]
fn speech_domain_admission_does_not_relax_general_model_limits() {
    use compute_offload::LearnedDomain;
    struct FixtureSpeech {
        id: &'static str,
        count: u64,
        domain: LearnedDomain,
    }
    impl LearnedExecutor for FixtureSpeech {
        fn domain(&self) -> LearnedDomain {
            self.domain
        }
        fn id(&self) -> &str {
            self.id
        }
        fn version(&self) -> &str {
            "fixture"
        }
        fn accepts(&self, _: &Operation) -> bool {
            false
        }
        fn parameter_count(&self) -> u64 {
            self.count
        }
        fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
            unreachable!("admission fixture never executes")
        }
    }
    let admits = |id, count, domain| {
        LearnedRegistry::default().register(Arc::new(FixtureSpeech { id, count, domain }))
    };
    assert!(admits("tts.chatterbox", 350_000_000, LearnedDomain::Speech).is_ok());
    assert!(admits("stt.parakeet-unified", 600_000_000, LearnedDomain::Speech).is_ok());
    assert!(admits("tts.chatterbox", 350_000_001, LearnedDomain::Speech).is_err());
    assert!(admits("stt.parakeet-unified", 600_000_001, LearnedDomain::Speech).is_err());
    assert!(admits("general-language-model", 350_000_000, LearnedDomain::Speech).is_err());
    assert!(admits("tts.chatterbox", 350_000_000, LearnedDomain::General).is_err());
}

#[test]
fn external_speech_transport_is_registered_without_an_in_process_stub() {
    use compute_offload::{LearnedDomain, LearnedTransport};
    let transport = LearnedTransport {
        id: "tts.chatterbox".into(),
        version: "fixture".into(),
        domain: LearnedDomain::Speech,
        parameter_count: 350_000_000,
        transport: "unix:/fixture/voice.sock".into(),
    };
    let mut registry = LearnedRegistry::default();
    registry.register_transport(transport.clone()).unwrap();
    assert_eq!(registry.transport("tts.chatterbox"), Some(&transport));
    assert!(registry
        .candidates(&Operation::new("fixture", OperationKind::NeuralSynthesis))
        .is_empty());
    assert!(registry.active("tts.chatterbox").is_none());
    assert_eq!(
        registry.register_transport(transport.clone()),
        Err(RegistryError::DuplicateIdentity)
    );
    assert_eq!(
        registry.unregister_transport("tts.chatterbox"),
        Some(transport)
    );
    assert!(registry.transport("tts.chatterbox").is_none());
}

// CO-LEARN-02: a registered learned executor supplies a *candidate*, never the
// host's admission decision. These regressions pin the deterministic gates that
// must stay ahead of a learned estimate or score in the public runtime: the
// budget hold taken before the function runs (including on the hand-off path),
// the required quality policy applied to the produced result, and routing
// restricted to heads the host actually registered.

/// A learned arm that counts its own invocations, so a test can tell a refusal
/// recorded before dispatch from one that let the function run.
struct CountingLearned {
    id: &'static str,
    prior: f64,
    raw: f64,
    estimate: CostEstimate,
    runs: Arc<AtomicUsize>,
}
impl LearnedExecutor for CountingLearned {
    fn id(&self) -> &str {
        self.id
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn accepts(&self, op: &Operation) -> bool {
        matches!(
            op.kind,
            OperationKind::CodeExec | OperationKind::NeuralSynthesis
        )
    }
    fn parameter_count(&self) -> u64 {
        1
    }
    fn prior_confidence(&self, _: &Operation) -> f64 {
        self.prior
    }
    fn estimated_cost(&self, _: &Operation) -> CostEstimate {
        self.estimate
    }
    fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        LearnedOutput {
            value: json!({"node_ids": [17, 23]}),
            raw_confidence: self.raw,
        }
    }
}

/// The live model head, counted. Its declared estimate is deliberately the
/// expensive route, so a learned arm that clears admission outranks it on cost;
/// a test that expects the head is asserting the learned arm was excluded.
struct CountingHost {
    model_calls: Arc<AtomicUsize>,
}
impl OperationExecutor for CountingHost {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(
            kind,
            OperationKind::CodeExec | OperationKind::NeuralSynthesis
        )
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        self.model_calls.fetch_add(1, Ordering::SeqCst);
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::ExpensiveModel,
            Some("frontier-model".into()),
            CostEstimate {
                quality: 0.99,
                prompt_tokens: 1_000.0,
                completion_tokens: 50.0,
                latency_ms: 5.0,
                ..CostEstimate::default()
            },
            op.input_key.clone(),
        )
    }
}

fn learned_planner(
    prior: f64,
    raw: f64,
    estimate: CostEstimate,
    runs: &Arc<AtomicUsize>,
    budget: Option<BudgetLimits>,
) -> OperationPlanner {
    let mut registry = LearnedRegistry::default();
    registry
        .register(Arc::new(CountingLearned {
            id: "counting-linker",
            prior,
            raw,
            estimate,
            runs: runs.clone(),
        }))
        .unwrap();
    OperationPlanner::new(PlannerConfig {
        budget,
        ..PlannerConfig::default()
    })
    .with_learned_registry(registry)
}

fn counting_host(model_calls: &Arc<AtomicUsize>) -> ExecutorRegistry {
    let mut host = ExecutorRegistry::with_default_cpu_arms();
    host.register(Box::new(CountingHost {
        model_calls: model_calls.clone(),
    }));
    host
}

/// A CodeExec operation whose only declared physical route is the model head.
fn model_op(prompt_tokens: f64, quality_floor: f64) -> Operation {
    let mut op = Operation::new("link", OperationKind::CodeExec);
    op.quality_floor = quality_floor;
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        "frontier-model",
        CostEstimate {
            quality: 0.99,
            prompt_tokens,
            ..CostEstimate::default()
        },
    )];
    op
}

fn learned_candidate(id: &str, version: &str, quality: f64) -> PhysicalCandidate {
    PhysicalCandidate {
        executor: ExecutorKind::Learned {
            executor_id: id.into(),
            version: version.into(),
        },
        affordance_id: None,
        model_id: None,
        cost: CostEstimate {
            quality,
            ..CostEstimate::default()
        },
        notes: Vec::new(),
    }
}

#[test]
fn learned_routes_hold_the_host_budget_before_the_function_runs() {
    let spend = |limits: BudgetLimits, learned_estimate: CostEstimate, model_prompt: f64| {
        let learned_runs = Arc::new(AtomicUsize::new(0));
        let model_calls = Arc::new(AtomicUsize::new(0));
        let planner = learned_planner(0.95, 0.95, learned_estimate, &learned_runs, Some(limits));
        let run = execute_operations_with_planner(
            vec![model_op(model_prompt, 0.0)],
            None,
            &planner,
            &counting_host(&model_calls),
        );
        (
            run,
            learned_runs.load(Ordering::SeqCst),
            model_calls.load(Ordering::SeqCst),
        )
    };

    // The call allowance is spent. The learned estimate is free and the prior is
    // 0.95, so routing picks the learned arm - and the runtime still refuses it.
    let (run, learned_runs, model_calls) = spend(
        BudgetLimits {
            max_calls: Some(0),
            ..BudgetLimits::default()
        },
        CostEstimate::default(),
        1_000.0,
    );
    assert!(
        matches!(
            run.plan.steps[0].selected.executor,
            ExecutorKind::Learned { .. }
        ),
        "routing did choose the learned arm: {:?}",
        run.plan.steps[0].selected.executor
    );
    assert_eq!(
        (learned_runs, model_calls),
        (0, 0),
        "a pre-dispatch refusal must run neither the learned function nor the head"
    );
    let [receipt] = run.receipts.as_slice() else {
        panic!("a refused arm records one refusal and takes no fallback")
    };
    assert_eq!(
        receipt.executor,
        ExecutorKind::Learned {
            executor_id: "counting-linker".into(),
            version: "v1".into(),
        },
        "the refusal names the arm it refused"
    );
    assert_eq!(
        receipt.output["budget_refused"]["error"],
        "allowance_exceeded"
    );
    assert_eq!(receipt.output["budget_refused"]["detail"]["axis"], "calls");
    assert_eq!(receipt.evidence, vec![EvidenceClass::Unresolved]);
    assert_eq!(
        receipt.cost,
        CostEstimate::default(),
        "nothing was measured"
    );
    assert!(
        run.learned_feedback.is_empty(),
        "an arm that never runs owes no confidence feedback"
    );
    assert!(
        run.budget
            .expect("a configured run snapshots")
            .reservations
            .is_empty(),
        "a refusal holds nothing on the ledger"
    );

    // The learned route's own GPU estimate breaches the host's GPU allowance.
    // Its confidence does not buy an exception, and the refusal does not fall
    // back to the live head.
    let (run, learned_runs, model_calls) = spend(
        BudgetLimits {
            max_gpu_seconds: Some(0.4),
            ..BudgetLimits::default()
        },
        CostEstimate {
            gpu_seconds: 0.5,
            ..CostEstimate::default()
        },
        40_000.0,
    );
    assert!(matches!(
        run.plan.steps[0].selected.executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!((learned_runs, model_calls), (0, 0));
    let [receipt] = run.receipts.as_slice() else {
        panic!("the GPU refusal must not reach the model head")
    };
    assert_eq!(
        receipt.output["budget_refused"]["detail"]["axis"],
        "gpu_seconds"
    );
    assert!(run.budget.expect("snapshot").reservations.is_empty());
}

#[test]
fn a_learned_handoff_cannot_reach_the_live_head_beyond_the_host_allowance() {
    let learned_runs = Arc::new(AtomicUsize::new(0));
    let model_calls = Arc::new(AtomicUsize::new(0));
    // Routing admits the arm on its 0.95 validation-set prior; the invocation
    // then emits a 0.2 raw score below the 0.8 floor, so the value hands off to
    // the declared model head. That head needs its own hold, which the host's
    // 500-token allowance denies.
    let planner = learned_planner(
        0.95,
        0.2,
        CostEstimate::default(),
        &learned_runs,
        Some(BudgetLimits {
            max_prompt_tokens: Some(500.0),
            ..BudgetLimits::default()
        }),
    );
    let run = execute_operations_with_planner(
        vec![model_op(1_000.0, 0.8)],
        None,
        &planner,
        &counting_host(&model_calls),
    );
    assert_eq!(
        learned_runs.load(Ordering::SeqCst),
        1,
        "the admitted arm ran"
    );
    assert_eq!(
        model_calls.load(Ordering::SeqCst),
        0,
        "a hand-off buys no model invocation the allowance cannot cover"
    );
    assert_eq!(
        run.receipts.len(),
        2,
        "learned result, then the head refusal"
    );
    assert!(matches!(
        run.receipts[0].executor,
        ExecutorKind::Learned { .. }
    ));
    assert_eq!(run.receipts[0].fitness, Some(0.2));
    let refused = &run.receipts[1];
    assert_eq!(refused.executor, ExecutorKind::ExpensiveModel);
    assert_eq!(
        refused.output["budget_refused"]["detail"]["axis"],
        "prompt_tokens"
    );
    assert_eq!(refused.evidence, vec![EvidenceClass::Unresolved]);
    assert_eq!(run.learned_feedback.len(), 1);
    assert!(run.receipts.iter().all(ExecutionReceipt::verify_hash));

    let budget = run.budget.expect("a configured run snapshots");
    assert_eq!(
        budget.reservations.len(),
        1,
        "only the admitted learned hold exists: {:?}",
        budget.reservations
    );
    let totals = BudgetLedger::restore(budget).expect("restorable").totals();
    assert_eq!(
        totals.observed_prompt_tokens, 0.0,
        "the live head was never charged"
    );
    assert_eq!(totals.in_flight, 0, "no dangling hold after the refusal");
}

fn assert_learned_handoff_accounts_each_attempt(max_concurrent: Option<u64>) {
    let learned_runs = Arc::new(AtomicUsize::new(0));
    let model_calls = Arc::new(AtomicUsize::new(0));
    let planner = learned_planner(
        0.95,
        0.2,
        CostEstimate::default(),
        &learned_runs,
        Some(BudgetLimits {
            max_concurrent,
            pricing_version: Some("2026-07".into()),
            ..BudgetLimits::default()
        }),
    );
    let run = execute_operations_with_planner(
        vec![model_op(1_000.0, 0.8)],
        None,
        &planner,
        &counting_host(&model_calls),
    );

    assert_eq!(learned_runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        model_calls.load(Ordering::SeqCst),
        1,
        "a sequential handoff must be able to reserve the model call"
    );
    let [learned, fallback] = run.receipts.as_slice() else {
        panic!("expected a learned receipt and a fallback receipt");
    };
    assert_eq!(
        fallback.output["learned_handoff"]["source_receipt"],
        learned.receipt_hash
    );
    let measured = run.ledger.entries[0].selected;
    assert_eq!(
        measured.latency_ms,
        fallback.cost.latency_ms + learned.cost.latency_ms
    );
    assert_eq!(measured.quality, fallback.cost.quality);
    assert_eq!(run.ledger.totals().selected_prompt_tokens, 1_000.0);
    let budget = run.budget.expect("a configured run snapshots");
    assert_eq!(budget.reservations.len(), 2);
    for receipt in [learned, fallback] {
        assert!(receipt.verify_hash());
        assert!(budget.reservations.iter().any(|record| {
            record.state == ReservationState::Reconciled
                && record.receipt_hash.as_ref() == Some(&receipt.receipt_hash)
                && record.observed == receipt.cost
        }));
    }
    let totals = BudgetLedger::restore(budget).expect("restorable").totals();
    assert_eq!(totals.observed_prompt_tokens, 1_000.0);
    assert_eq!(totals.observed_completion_tokens, 50.0);
    assert_eq!(
        totals.priced_dollars,
        PricingTable::seed_2026_07().cost_dollars(fallback.model_id.as_deref(), &fallback.cost)
    );
    assert_eq!(totals.in_flight, 0);
}

#[test]
fn learned_handoff_accounts_each_attempt_once() {
    assert_learned_handoff_accounts_each_attempt(None);
}

#[test]
fn learned_handoff_can_use_a_single_concurrency_slot() {
    assert_learned_handoff_accounts_each_attempt(Some(1));
}

#[test]
fn resumable_code_exec_hands_off_a_below_floor_learned_result() {
    let learned_runs = Arc::new(AtomicUsize::new(0));
    let model_calls = Arc::new(AtomicUsize::new(0));
    let planner = learned_planner(
        0.95,
        0.2,
        CostEstimate::default(),
        &learned_runs,
        Some(BudgetLimits {
            max_concurrent: Some(1),
            ..BudgetLimits::default()
        }),
    );
    let ExecutionOutcome::Complete(run) = execute_until_synthesis_with(
        vec![model_op(1_000.0, 0.8)],
        None,
        planner.config.clone(),
        &counting_host(&model_calls),
        &planner,
    ) else {
        panic!("the bound host handles the CodeExec fallback locally");
    };
    let [learned, fallback] = run.receipts.as_slice() else {
        panic!("expected both the rejected attempt and the terminal receipt");
    };
    assert_eq!(learned.fitness, Some(0.2));
    assert_eq!(
        fallback.output["learned_handoff"]["source_receipt"],
        learned.receipt_hash
    );
    assert_eq!(
        (
            learned_runs.load(Ordering::SeqCst),
            model_calls.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    assert_eq!(run.budget.unwrap().reservations.len(), 2);
}

fn synthesis_with_consumer() -> (Operation, Operation) {
    let mut synthesis = model_op(1_000.0, 0.8);
    synthesis.kind = OperationKind::NeuralSynthesis;
    let mut consumer = Operation::new("consumer", OperationKind::SetIntersection);
    consumer.input_key =
        json!({"left": {"$from": "link", "path": "/node_ids"}, "right": ["final"]});
    (synthesis, consumer)
}

#[test]
fn nested_handoffs_stay_unbound_when_the_model_is_unavailable() {
    let runs = Arc::new(AtomicUsize::new(0));
    let mut planner = learned_planner(0.95, 0.2, CostEstimate::default(), &runs, None);
    planner
        .runtime
        .registry
        .register(Arc::new(CountingLearned {
            id: "second",
            prior: 0.95,
            raw: 0.3,
            estimate: CostEstimate::default(),
            runs: runs.clone(),
        }))
        .unwrap();
    let (synthesis, consumer) = synthesis_with_consumer();
    let run = execute_operations_with_planner(
        vec![synthesis, consumer],
        None,
        &planner,
        &ExecutorRegistry::with_default_cpu_arms(),
    );
    let [first, second, dependent] = run.receipts.as_slice() else {
        panic!("expected two attempts and a failed dependent");
    };
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert!(first.fitness.unwrap() < 0.8 && second.fitness.unwrap() < 0.8);
    assert!(dependent.error.is_some(), "{dependent:?}");
    assert_eq!(run.ledger.entries[0].selected.quality, 0.0);
    assert_eq!(
        run.ledger.entries[0].selected.latency_ms,
        first.cost.latency_ms + second.cost.latency_ms
    );
}

#[test]
fn blocked_frontier_preserves_unfinished_attempt_costs_without_terminal_quality() {
    let runs = Arc::new(AtomicUsize::new(0));
    let planner = learned_planner(
        0.95,
        0.2,
        CostEstimate::default(),
        &runs,
        Some(BudgetLimits {
            max_calls: Some(1),
            ..BudgetLimits::default()
        }),
    );
    let (synthesis, _) = synthesis_with_consumer();
    let exact = Operation::new("sibling", OperationKind::SetIntersection);
    let ExecutionOutcome::Blocked(failure) = execute_until_synthesis_with(
        vec![synthesis, exact],
        None,
        planner.config.clone(),
        &ExecutorRegistry::with_default_cpu_arms(),
        &planner,
    ) else {
        panic!("the sibling should exceed the budget before the fallback is issued");
    };
    let attempt = failure
        .run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "link")
        .unwrap();
    let entry = failure
        .run
        .ledger
        .entries
        .iter()
        .find(|entry| entry.operation_id == "link")
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(entry.selected_executor, ExecutorKind::ExpensiveModel);
    assert_eq!(entry.selected.quality, 0.0);
    assert_eq!(entry.selected.latency_ms, attempt.cost.latency_ms);
}

#[test]
fn resumable_learned_synthesis_checks_prompt_before_holding_budget() {
    use compute_offload::context::{PromptPolicy, StrictBasis};

    let runs = Arc::new(AtomicUsize::new(0));
    let mut planner = learned_planner(
        0.95,
        0.95,
        CostEstimate::default(),
        &runs,
        Some(BudgetLimits::default()),
    );
    planner.config.prompt_policy =
        PromptPolicy::strict(100_000, StrictBasis::exact("not registered"));
    let (synthesis, _) = synthesis_with_consumer();
    let ExecutionOutcome::Blocked(failure) = execute_until_synthesis_with(
        vec![synthesis],
        None,
        planner.config.clone(),
        &ExecutorRegistry::with_default_cpu_arms(),
        &planner,
    ) else {
        panic!("strict admission should refuse without its tokenizer");
    };
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert!(failure.run.budget.unwrap().reservations.is_empty());
    assert!(failure.run.receipts[0]
        .output
        .get("prompt_refused")
        .is_some());
}

#[test]
fn resumable_fallback_checks_the_handoff_prompt_separately() {
    use compute_offload::context::{PromptPolicy, StrictBasis};
    use std::num::NonZeroU32;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut planner = learned_planner(
        0.95,
        0.2,
        CostEstimate::default(),
        &runs,
        Some(BudgetLimits::default()),
    );
    planner.config.prompt_policy =
        PromptPolicy::strict(16, StrictBasis::bound(NonZeroU32::MIN, true));
    let (synthesis, _) = synthesis_with_consumer();
    let ExecutionOutcome::Blocked(failure) = execute_until_synthesis_with(
        vec![synthesis],
        None,
        planner.config.clone(),
        &ExecutorRegistry::with_default_cpu_arms(),
        &planner,
    ) else {
        panic!("the original input fits but the handoff prompt should be refused");
    };
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let [learned, refusal] = failure.run.receipts.as_slice() else {
        panic!("expected one attempt and the fallback's admission refusal");
    };
    assert_eq!(learned.fitness, Some(0.2));
    assert_eq!(refusal.executor, ExecutorKind::ExpensiveModel);
    assert!(refusal.output.get("prompt_refused").is_some());
    let budget = failure.run.budget.unwrap();
    assert_eq!(budget.reservations.len(), 1);
    assert_eq!(budget.reservations[0].state, ReservationState::Reconciled);
}

#[test]
fn learned_synthesis_refuses_schema_mismatches_in_both_runtimes() {
    let runs = Arc::new(AtomicUsize::new(0));
    let planner = learned_planner(
        0.95,
        0.95,
        CostEstimate::default(),
        &runs,
        Some(BudgetLimits::default()),
    );
    let (mut synthesis, consumer) = synthesis_with_consumer();
    synthesis.interpretation = json!({"synthesis_output_schema": {
        "type": "object", "required": ["node_ids"], "properties": {
            "node_ids": {"type": "array", "items": {"type": "string"}}
        }
    }});
    let operations = vec![synthesis, consumer];
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let sync = execute_operations_with_planner(operations.clone(), None, &planner, &registry);
    let ExecutionOutcome::Complete(resumable) = execute_until_synthesis_with(
        operations,
        None,
        planner.config.clone(),
        &registry,
        &planner,
    ) else {
        panic!(
            "the local run should report an unresolved receipt and its dependent's binding failure"
        );
    };
    for run in [sync, resumable] {
        let [receipt, dependent] = run.receipts.as_slice() else {
            panic!("expected a refusal and a failed dependent");
        };
        assert!(receipt.output["error"].as_str().unwrap().contains("schema"));
        assert!(receipt.output.get("node_ids").is_none());
        assert!(dependent.error.is_some());
        assert!(receipt.verify_hash());
        let budget = run.budget.unwrap();
        assert_eq!(
            budget.reservations[0].receipt_hash.as_ref(),
            Some(&receipt.receipt_hash)
        );
    }
}

#[test]
fn resumable_synthesis_only_pends_a_selected_external_route() {
    for raw in [0.95, 0.2] {
        let learned_runs = Arc::new(AtomicUsize::new(0));
        let planner = learned_planner(
            0.95,
            raw,
            CostEstimate::default(),
            &learned_runs,
            Some(BudgetLimits {
                max_concurrent: Some(1),
                ..BudgetLimits::default()
            }),
        );
        let mut synthesis = model_op(1_000.0, 0.8);
        synthesis.kind = OperationKind::NeuralSynthesis;
        let registry = ExecutorRegistry::with_default_cpu_arms();
        let mut operations = vec![synthesis];
        if raw < 0.8 {
            let mut consumer = Operation::new("consumer", OperationKind::SetIntersection);
            consumer.input_key =
                json!({"left": {"$from": "link", "path": "/node_ids"}, "right": ["final"]});
            operations.push(consumer);
        }
        let outcome = execute_until_synthesis_with(
            operations,
            None,
            planner.config.clone(),
            &registry,
            &planner,
        );
        assert_eq!(learned_runs.load(Ordering::SeqCst), 1);
        if raw >= 0.8 {
            let ExecutionOutcome::Complete(run) = outcome else {
                panic!("an accepted learned route needs no external request");
            };
            assert_eq!(run.receipts.len(), 1);
            assert_eq!(run.receipts[0].fitness, Some(raw));
            continue;
        }
        let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
            panic!("the below-floor result should pend its model fallback");
        };
        let [request] = pending.requests.as_slice() else {
            panic!("only the fallback should pend");
        };
        assert_eq!(request.model_preferences["executor"], "expensive_model");
        let handoff: serde_json::Value = serde_json::from_str(&request.prompt).unwrap();
        let source = handoff["learned_handoff"]["source_receipt"]
            .as_str()
            .unwrap();
        let ExecutionOutcome::Complete(run) = resume_plan_with(
            &pending.request_state,
            vec![SynthesisResult {
                operation_id: "link".into(),
                output: json!({"node_ids": ["final"]}),
                cost: CostEstimate {
                    prompt_tokens: 123.0,
                    latency_ms: 6.0,
                    quality: 0.9,
                    ..Default::default()
                },
                raw_confidence: None,
                observed_success: None,
                model_id: None,
            }],
            &registry,
            &OperationPlanner::new(PlannerConfig::default()),
        )
        .unwrap() else {
            panic!("the checkpoint should resume without the learned runtime");
        };
        let [learned, fallback, consumer] = run.receipts.as_slice() else {
            panic!("expected the handoff, the fallback and its consumer");
        };
        assert_eq!(learned.receipt_hash, source);
        assert_eq!(fallback.executor, ExecutorKind::ExpensiveModel);
        assert_eq!(consumer.operation_id, "consumer");
        assert_eq!(run.resolved_inputs["consumer"]["left"], json!(["final"]));
        assert_eq!(run.learned_feedback.len(), 1);
        assert_eq!(
            run.ledger.entries[0].selected.latency_ms,
            6.0 + learned.cost.latency_ms
        );
        let budget = run.budget.unwrap();
        for receipt in [learned, fallback] {
            assert!(budget.reservations.iter().any(|record| {
                record.receipt_hash.as_deref() == Some(&receipt.receipt_hash)
                    && record.state == ReservationState::Reconciled
            }));
        }
        assert_eq!(
            BudgetLedger::restore(budget)
                .unwrap()
                .totals()
                .observed_prompt_tokens,
            123.0
        );
        assert_eq!(learned_runs.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn an_external_fallback_rejection_returns_unsettled_meter_evidence_and_allows_retry() {
    use compute_offload::resumable::checkpoint::{
        CheckpointError, CheckpointStatus, FileCheckpointStore,
    };

    let runs = Arc::new(AtomicUsize::new(0));
    let planner = learned_planner(
        0.95,
        0.2,
        CostEstimate::default(),
        &runs,
        Some(BudgetLimits {
            max_concurrent: Some(1),
            ..BudgetLimits::default()
        }),
    );
    let (synthesis, consumer) = synthesis_with_consumer();
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let ExecutionOutcome::PendingSynthesis(pending) = execute_until_synthesis_with(
        vec![synthesis, consumer],
        None,
        planner.config.clone(),
        &registry,
        &planner,
    ) else {
        panic!("the learned route should hand off to an external model");
    };
    let portable: serde_json::Value = serde_json::from_str(&pending.request_state).unwrap();
    let reservation_id = &portable["state"]["pending_reservations"][0]["reservation_id"];
    assert!(reservation_id.is_string());
    let mut result = SynthesisResult {
        operation_id: "link".into(),
        output: json!({"node_ids": ["rejected output"]}),
        cost: CostEstimate {
            prompt_tokens: 100.0,
            cpu_ms: -1.0,
            ..Default::default()
        },
        raw_confidence: None,
        observed_success: None,
        model_id: Some("reported-model".into()),
    };
    let dir = tempfile::tempdir().unwrap();
    let store = FileCheckpointStore::open(dir.path()).unwrap();
    let durable = store.save("fixture", pending.clone()).unwrap();
    let portable_error = resume_plan_with(
        &pending.request_state,
        vec![result.clone()],
        &registry,
        &planner,
    )
    .unwrap_err();
    let CheckpointError::Reply(durable_error) = store
        .resume(
            "fixture",
            &durable.request_state,
            vec![result.clone()],
            &registry,
            &planner,
        )
        .unwrap_err()
    else {
        panic!("expected a reply rejection");
    };
    assert_eq!(durable_error, portable_error);
    let wire = serde_json::to_value(portable_error).unwrap();
    let evidence = &wire["detail"]["accounting_evidence"];
    assert_eq!(&evidence["reservation_id"], reservation_id);
    assert_eq!(evidence["reported_cost"]["prompt_tokens"], 100.0);
    assert_eq!(evidence["reported_cost"]["cpu_ms"], -1.0);
    assert_eq!(evidence["reported_model_id"], "reported-model");
    assert!(!wire.to_string().contains("rejected output"));
    assert!(matches!(
        store.status("fixture", &durable.request_state).unwrap(),
        CheckpointStatus::Pending(_)
    ));

    result.cost.cpu_ms = 5.0;
    result.output = json!({"node_ids": ["final"]});
    let ExecutionOutcome::Complete(run) = store
        .resume(
            "fixture",
            &durable.request_state,
            vec![result],
            &registry,
            &planner,
        )
        .unwrap()
    else {
        panic!("a corrected reply should complete the same frontier");
    };
    assert_eq!(run.resolved_inputs["consumer"]["left"], json!(["final"]));
    let budget = BudgetLedger::restore(run.budget.unwrap()).unwrap();
    assert_eq!(budget.totals().observed_prompt_tokens, 100.0);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn required_quality_policy_is_not_satisfiable_by_learned_confidence() {
    let policy = QualityPolicy::Require {
        metric: OperatorName::new("precision").unwrap(),
        minimum: UnitInterval::try_from(0.9).unwrap(),
    };
    let dispatch = |policy: Option<QualityPolicy>, prior: f64, raw: f64| {
        let learned_runs = Arc::new(AtomicUsize::new(0));
        let model_calls = Arc::new(AtomicUsize::new(0));
        let planner = learned_planner(prior, raw, CostEstimate::default(), &learned_runs, None);
        let mut operation = model_op(1_000.0, 0.0);
        operation.quality_policy = policy;
        let run = execute_operations_with_planner(
            vec![operation],
            None,
            &planner,
            &counting_host(&model_calls),
        );
        (
            run,
            learned_runs.load(Ordering::SeqCst),
            model_calls.load(Ordering::SeqCst),
        )
    };

    // Routing direction: a prior below the required minimum is never an
    // eligible arm, whatever the host registered its confidence as.
    let (run, learned_runs, model_calls) = dispatch(Some(policy.clone()), 0.85, 0.85);
    assert_eq!(
        run.plan.steps[0].selected.executor,
        ExecutorKind::ExpensiveModel
    );
    assert!(run.plan.steps[0].blocked.is_none());
    assert_eq!(
        (learned_runs, model_calls),
        (0, 1),
        "only the host head ran"
    );

    // Result direction: the plan-time estimate cleared the minimum, so the arm
    // was admitted and ran - and the raw score it produced contradicts the
    // requirement. The deterministic post-result check blocks it; nothing about
    // the prior or the raw score overrides the block, and no head retries it.
    let (run, learned_runs, model_calls) = dispatch(Some(policy), 0.95, 0.1);
    assert_eq!(learned_runs, 1);
    assert_eq!(
        model_calls, 0,
        "a required block does not escalate to the head"
    );
    assert!(
        run.plan.steps[0].blocked.is_none() && run.plan.steps[0].quality_floor_met,
        "the estimate cleared the minimum, so the gate that acts is the post-result one"
    );
    let [receipt] = run.receipts.as_slice() else {
        panic!("one blocked receipt, no accepted learned value")
    };
    assert!(matches!(receipt.executor, ExecutorKind::Learned { .. }));
    assert_eq!(receipt.output["blocked"]["metric"], "precision");
    assert_eq!(receipt.output["blocked"]["minimum"], 0.9);
    assert_eq!(
        receipt.output["blocked"]["best_available_quality"], 0.1,
        "the block reports the quality actually achieved, not the prior\n{}",
        receipt.output
    );
    assert_eq!(receipt.cost.quality, 0.1);
    assert_eq!(receipt.evidence, vec![EvidenceClass::Unresolved]);
    assert!(
        receipt.output.get("node_ids").is_none(),
        "a below-minimum value is not published under a required policy"
    );
    assert!(receipt.verify_hash());
    assert_eq!(
        (
            run.learned_feedback[0].raw_confidence,
            run.learned_feedback[0].outcome.is_none()
        ),
        (0.1, true),
        "the contrary score is kept as feedback owed to the host, not as accepted quality"
    );

    // The contrast that proves this is the policy: an explicitly authorized
    // degraded outcome still delivers the value, labeled.
    let authorized = QualityPolicy::PermitDegraded {
        metric: OperatorName::new("precision").unwrap(),
        minimum: UnitInterval::try_from(0.9).unwrap(),
    };
    let (run, learned_runs, model_calls) = dispatch(Some(authorized), 0.95, 0.1);
    assert_eq!((learned_runs, model_calls), (1, 0));
    let [receipt] = run.receipts.as_slice() else {
        panic!("the authorized result is delivered once")
    };
    assert_eq!(receipt.output["node_ids"], json!([17, 23]));
    assert_eq!(receipt.cost.quality, 0.1);
    assert_eq!(receipt.fitness, Some(0.1));
    let degraded = receipt.degraded.as_ref().expect("degradation is explicit");
    assert_eq!((degraded.minimum, degraded.achieved), (0.9, 0.1));
    assert!(receipt.evidence.is_empty());
    assert!(receipt.verify_hash());
}

/// A plan may name a registered learned arm, but its declared quality is a
/// claim about that arm, so it is capped by the arm's own validation prior: a
/// plan cannot talk the arm past a floor its prior does not meet.
#[test]
fn a_declared_learned_candidate_cannot_overstate_its_prior() {
    let route = |prior: f64, declared: f64| {
        let learned_runs = Arc::new(AtomicUsize::new(0));
        let model_calls = Arc::new(AtomicUsize::new(0));
        let planner = learned_planner(prior, prior, CostEstimate::default(), &learned_runs, None);
        let mut operation = model_op(1_000.0, 0.98);
        operation
            .candidates
            .insert(0, learned_candidate("counting-linker", "v1", declared));
        let run = execute_operations_with_planner(
            vec![operation],
            None,
            &planner,
            &counting_host(&model_calls),
        );
        (
            run.plan.steps[0].selected.executor.clone(),
            learned_runs.load(Ordering::SeqCst),
            model_calls.load(Ordering::SeqCst),
            run.plan.steps[0].selected.cost.quality,
        )
    };
    let learned = ExecutorKind::Learned {
        executor_id: "counting-linker".into(),
        version: "v1".into(),
    };

    // Declared at 1.0 over an honest 0.95 prior: the floor of 0.98 holds.
    assert_eq!(route(0.95, 1.0), (ExecutorKind::ExpensiveModel, 0, 1, 0.99));
    // A prior that clears the floor keeps the declared route, at the prior.
    assert_eq!(route(0.99, 1.0), (learned.clone(), 1, 0, 0.99));
    // A plan may declare less than the prior; that lower claim is what routes.
    assert_eq!(route(0.99, 0.985), (learned, 1, 0, 0.985));
}

#[test]
fn learned_registration_cannot_route_to_a_head_the_host_did_not_register() {
    let learned_runs = Arc::new(AtomicUsize::new(0));
    let model_calls = Arc::new(AtomicUsize::new(0));
    // The host registered `counting-linker` v1 only, and the floor of 0.98
    // excludes its honest 0.95 prior, so any learned arm that wins routing here
    // would have to be the unregistered one named in the plan.
    let planner = learned_planner(0.95, 0.95, CostEstimate::default(), &learned_runs, None);

    for (id, version) in [("ghost-linker", "v1"), ("counting-linker", "v9")] {
        let mut operation = model_op(1_000.0, 0.98);
        operation
            .candidates
            .insert(0, learned_candidate(id, version, 1.0));
        let run = execute_operations_with_planner(
            vec![operation],
            None,
            &planner,
            &counting_host(&model_calls),
        );
        assert_eq!(
            run.plan.steps[0].selected.executor,
            ExecutorKind::ExpensiveModel,
            "{id}/{version} is not a route the host registered"
        );
        assert_eq!(run.receipts[0].executor, ExecutorKind::ExpensiveModel);
    }
    assert_eq!(
        (
            learned_runs.load(Ordering::SeqCst),
            model_calls.load(Ordering::SeqCst)
        ),
        (0, 2),
        "a learned identity or version the host never registered invokes nothing"
    );

    // And a head the host did not register stays missing: the hand-off is
    // reported as unavailable rather than conjuring a model call.
    let handoff_runs = Arc::new(AtomicUsize::new(0));
    let planner = learned_planner(0.95, 0.2, CostEstimate::default(), &handoff_runs, None);
    let run = execute_operations_with_planner(
        vec![model_op(1_000.0, 0.8)],
        None,
        &planner,
        &ExecutorRegistry::new(),
    );
    assert_eq!(
        handoff_runs.load(Ordering::SeqCst),
        1,
        "the registered arm ran"
    );
    assert_eq!(
        run.receipts.len(),
        2,
        "learned result, then the missing head"
    );
    let missing = &run.receipts[1];
    assert_eq!(missing.executor, ExecutorKind::CpuAffordance);
    assert_eq!(missing.output["status"], "unavailable");
    assert_eq!(missing.evidence, vec![EvidenceClass::Unresolved]);
    assert!(run.receipts.iter().all(ExecutionReceipt::verify_hash));
}
