//! Receipt schema conformance.
//!
//! For every public type, this serializes the crate's own serde output and
//! validates it against the checked-in JSON Schema, and validates the golden
//! fixture against the same schema. That makes this crate provably the
//! reference implementation of the receipt spec.

use serde_json::{json, Value};

use compute_offload::executors::{execute_operations, ExecutionReceipt};
use compute_offload::graph::{EdgeRecord, GraphSnapshot, NodeRecord};
use compute_offload::{
    verify_claims_against_graph, CascadeRouter, ClaimCheck, CostEstimate, ExecutorKind,
    ModelCandidate, Operation, OperationKind, OperationPlanner, PlannerConfig,
};

fn validate(schema_src: &str, name: &str, instance: &Value) {
    let schema: Value = serde_json::from_str(schema_src).expect("schema parses");
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| e.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "{name} instance did not conform:\ninstance = {}\nerrors = {errors:?}",
        serde_json::to_string_pretty(instance).unwrap()
    );
}

macro_rules! schema {
    ($name:literal) => {
        include_str!(concat!("../spec/schemas/", $name, ".json"))
    };
}

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("../spec/fixtures/", $name, ".json"))
    };
}

fn snapshot() -> GraphSnapshot {
    GraphSnapshot {
        version: 3,
        nodes: vec![
            NodeRecord::new("a", ["N"], json!({})),
            NodeRecord::new("b", ["N"], json!({})),
        ],
        edges: vec![EdgeRecord::new("ab", "a", "LINKS", "b", json!({}))],
    }
}

#[test]
fn theorem_context_kinds_keep_distinct_wire_names() {
    for (kind, name) in [
        (OperationKind::ContextQuery, "context_query"),
        (OperationKind::ContextRecall, "context_recall"),
    ] {
        let op = Operation::new(name, kind.clone());
        let wire = serde_json::to_value(&op).unwrap();
        assert_eq!(wire["kind"], name);
        assert_eq!(
            serde_json::from_value::<Operation>(wire.clone())
                .unwrap()
                .kind,
            kind
        );
        validate(schema!("operation"), name, &wire);
        validate(
            schema!("operation_dag"),
            name,
            &json!({"operations": [wire]}),
        );
        let receipt = ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate::default(),
            Value::Null,
        );
        validate(
            schema!("execution_receipt"),
            name,
            &serde_json::to_value(receipt).unwrap(),
        );
    }
}

#[test]
fn crate_serde_output_conforms_to_every_schema() {
    // A plan gives OffloadPlan, LedgerEntry, and PhysicalCandidate.
    let plan = OperationPlanner::new(PlannerConfig::default())
        .plan(vec![Operation::new("rank", OperationKind::GraphPageRank)]);
    validate(
        schema!("offload_plan"),
        "offload_plan",
        &serde_json::to_value(&plan).unwrap(),
    );
    validate(
        schema!("ledger_entry"),
        "ledger_entry",
        &serde_json::to_value(&plan.steps[0].ledger_entry).unwrap(),
    );
    validate(
        schema!("physical_candidate"),
        "physical_candidate",
        &serde_json::to_value(&plan.steps[0].selected).unwrap(),
    );

    // Operation and CostEstimate.
    validate(
        schema!("operation"),
        "operation",
        &serde_json::to_value(Operation::new("rank", OperationKind::GraphPageRank)).unwrap(),
    );
    validate(
        schema!("cost_estimate"),
        "cost_estimate",
        &serde_json::to_value(CostEstimate {
            prompt_tokens: 600.0,
            completion_tokens: 250.0,
            gpu_seconds: 0.08,
            latency_ms: 1200.0,
            quality: 0.92,
            ..CostEstimate::default()
        })
        .unwrap(),
    );

    // ExecutionReceipt from a real executor run.
    let run = execute_operations(
        vec![Operation {
            input_key: json!({ "edges": [["a", "b"], ["b", "c"]] }),
            ..Operation::new("reach", OperationKind::DatalogDerivation)
        }],
        None,
        PlannerConfig::default(),
    );
    validate(
        schema!("execution_receipt"),
        "execution_receipt",
        &serde_json::to_value(&run.receipts[0]).unwrap(),
    );

    // VerificationReceipt.
    let verification = verify_claims_against_graph(
        &snapshot(),
        &[ClaimCheck {
            claim_id: "c1".to_string(),
            required_node_ids: vec!["a".to_string()],
            required_edges: vec![],
        }],
    );
    validate(
        schema!("verification_receipt"),
        "verification_receipt",
        &serde_json::to_value(&verification).unwrap(),
    );

    // CascadeDecision.
    let decision = CascadeRouter::default()
        .route(
            &[ModelCandidate {
                model_id: "frontier".to_string(),
                raw_confidence: 0.95,
                cost: CostEstimate {
                    prompt_tokens: 100.0,
                    quality: 0.95,
                    ..CostEstimate::default()
                },
            }],
            0.6,
        )
        .unwrap();
    validate(
        schema!("cascade_decision"),
        "cascade_decision",
        &serde_json::to_value(&decision).unwrap(),
    );

    // OperationDag (the decompose emission).
    validate(
        schema!("operation_dag"),
        "operation_dag",
        &json!({ "operations": [{ "operation_id": "reach", "kind": "datalog_derivation" }] }),
    );
}

#[test]
fn w1_additive_receipt_and_operation_fields_conform_and_legacy_stays_valid() {
    use compute_offload::contracts::{CoverageScope, EvidenceClass, QualityPolicy};
    use compute_offload::executors::{DegradedOutcome, ExecutionReceipt};
    let mut op = Operation::new("hard", OperationKind::NeuralSynthesis);
    op.quality_policy = Some(QualityPolicy::PermitDegraded {
        metric: compute_offload::contracts::OperatorName::new("precision").unwrap(),
        minimum: compute_offload::contracts::UnitInterval::try_from(0.9).unwrap(),
    });
    op.interpretation = json!({"model": "m1", "prompt_version": "p1"});
    validate(
        schema!("operation"),
        "operation with policy",
        &serde_json::to_value(&op).unwrap(),
    );
    let receipt = ExecutionReceipt::finalize_with_model(
        &op,
        compute_offload::ExecutorKind::CheapModel,
        Some("m1".into()),
        compute_offload::CostEstimate {
            quality: 0.6,
            ..Default::default()
        },
        json!({"text": "best effort"}),
    )
    .with_evidence(vec![EvidenceClass::SemanticJudgment])
    .with_coverage(CoverageScope::Sampled, 3, Some(10), vec!["sampled".into()])
    .with_degraded(DegradedOutcome {
        metric: "precision".into(),
        minimum: 0.9,
        achieved: 0.6,
        reason: "below floor".into(),
    });
    assert!(receipt.verify_hash());
    let wire = serde_json::to_value(&receipt).unwrap();
    validate(schema!("execution_receipt"), "receipt with evidence", &wire);
    let legacy = ExecutionReceipt::finalize_with_model(
        &Operation::new("legacy", OperationKind::NeuralSynthesis),
        compute_offload::ExecutorKind::CheapModel,
        None,
        compute_offload::CostEstimate::default(),
        json!(true),
    );
    let legacy_wire = serde_json::to_value(&legacy).unwrap();
    assert!(legacy_wire.get("evidence").is_none());
    assert!(legacy_wire.get("coverage").is_none());
    validate(schema!("execution_receipt"), "legacy receipt", &legacy_wire);
    let restored: ExecutionReceipt = serde_json::from_value(wire).unwrap();
    assert_eq!(restored, receipt);
    assert!(restored.verify_hash());
}

#[test]
fn golden_fixtures_conform_to_their_schemas() {
    let cases = [
        (
            schema!("cost_estimate"),
            fixture!("cost_estimate"),
            "cost_estimate",
        ),
        (
            schema!("physical_candidate"),
            fixture!("physical_candidate"),
            "physical_candidate",
        ),
        (schema!("operation"), fixture!("operation"), "operation"),
        (
            schema!("ledger_entry"),
            fixture!("ledger_entry"),
            "ledger_entry",
        ),
        (
            schema!("verification_receipt"),
            fixture!("verification_receipt"),
            "verification_receipt",
        ),
        (
            schema!("execution_receipt"),
            fixture!("execution_receipt"),
            "execution_receipt",
        ),
        (
            schema!("cascade_decision"),
            fixture!("cascade_decision"),
            "cascade_decision",
        ),
        (
            schema!("offload_plan"),
            fixture!("offload_plan"),
            "offload_plan",
        ),
        (
            schema!("operation_dag"),
            fixture!("operation_dag"),
            "operation_dag",
        ),
        (
            schema!("unary_synthesis_request"),
            fixture!("unary_synthesis_request"),
            "unary_synthesis_request",
        ),
        (
            schema!("unary_synthesis_run"),
            fixture!("unary_synthesis_run"),
            "unary_synthesis_run",
        ),
    ];
    for (schema_src, fixture_src, name) in cases {
        let instance: Value = serde_json::from_str(fixture_src).expect("fixture parses");
        validate(schema_src, name, &instance);
    }
}

#[test]
fn learned_receipt_v01_conforms_and_requires_identity_and_fitness() {
    let op = Operation::new("link", OperationKind::CodeExec);
    let receipt = compute_offload::executors::ExecutionReceipt::finalize_learned(
        &op,
        "entity_link",
        "v3",
        CostEstimate {
            quality: 0.9,
            ..CostEstimate::default()
        },
        json!({"node_ids":["a"]}),
        0.9,
    );
    validate(
        schema!("execution_receipt"),
        "learned receipt",
        &serde_json::to_value(&receipt).unwrap(),
    );
}

#[test]
fn unmeasured_speech_schema_requires_explicit_domain_and_status() {
    let op = Operation::new("speech-fixture", OperationKind::NeuralSynthesis);
    let mut receipt = compute_offload::executors::ExecutionReceipt::finalize_learned(
        &op,
        "tts.chatterbox",
        "fixture",
        CostEstimate::default(),
        json!({"learned_domain":"speech","fitness_status":"unmeasured"}),
        0.0,
    );
    receipt.fitness = None;
    receipt.receipt_hash = receipt.computed_hash();
    let mut wire = serde_json::to_value(&receipt).unwrap();
    validate(schema!("execution_receipt"), "unmeasured speech", &wire);
    let schema: Value = serde_json::from_str(schema!("execution_receipt")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    wire["output"]["fitness_status"] = json!("measured");
    assert!(!validator.is_valid(&wire));
    wire["output"]["fitness_status"] = json!("unmeasured");
    wire["executor"]["learned"]["executor_id"] = json!("general-model");
    assert!(!validator.is_valid(&wire));
}

#[test]
fn exact_link_set_operations_use_default_executor_and_conform_to_all_operation_wires() {
    use compute_offload::executors::{ExecutionContext, ExecutorRegistry};
    for kind in [OperationKind::SetIntersection, OperationKind::AdamicAdar] {
        let mut operation = Operation::new("link-exact", kind);
        operation.input_key = json!({"left":["b","d"],"right":["b"],"degrees":{"b":2}});
        let wire = serde_json::to_value(&operation).unwrap();
        validate(schema!("operation"), "link operation", &wire);
        validate(
            schema!("operation_dag"),
            "link operation DAG",
            &json!({"operations":[wire]}),
        );
        let receipt = ExecutorRegistry::with_default_cpu_arms()
            .execute(&operation, &ExecutionContext::default())
            .expect("always installed exact set arm");
        assert!(receipt.verify_hash());
        assert_eq!(receipt.output["intersection"], json!(["b"]));
        assert!(!receipt.cpu_time_observation.is_observed());
        validate(
            schema!("execution_receipt"),
            "link execution receipt",
            &serde_json::to_value(receipt).unwrap(),
        );
    }
}
