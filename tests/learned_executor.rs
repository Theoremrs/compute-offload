use compute_offload::executors::learned::{BoundInputs, RegistryError};
use compute_offload::executors::{
    execute_operations_with_planner, ExecutionContext, ExecutionReceipt, ExecutorRegistry,
    OperationExecutor,
};
use compute_offload::{
    Calibrator, CostEstimate, DefaultCalibrator, ExecutorKind, LearnedExecutor, LearnedOutput,
    LearnedRegistry, Operation, OperationKind, OperationPlanner, Outcome, PhysicalCandidate,
    PlannerConfig,
};
use serde_json::json;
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
    let planner = OperationPlanner::new(PlannerConfig::default()).with_learned_registry(registry);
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
