//! CO-LEARN-01 / T19 slice: versioned neutral evaluation and training episodes
//! exported from real execution receipts.
//!
//! Everything here runs through the public crate API: a real planner and learned
//! registry, real host executors, a real cache replay and a real budget refusal.
//! An episode reports what a receipt says and nothing more. A label appears only
//! when a caller supplies an externally observed outcome for one exact receipt,
//! so confidence, solver status, evidence class and output matches never become
//! outcomes. Exporting cannot promote a route: it takes no mutable runtime state.

use std::sync::Arc;

use compute_offload::budget::BudgetLimits;
use compute_offload::contracts::{
    Coverage, CoverageScope, EvidenceClass, QualityEvidence, UnitInterval,
};
use compute_offload::episodes::{
    export_episodes, AttributedInput, AttributionGap, ExternalObservation, ObservationRefusal,
    ReceiptRefusal, RouteIdentity, RouteOrigin, RunIdentity, RunSource, EPISODE_FORMAT_VERSION,
};
use compute_offload::executors::learned::BoundInputs;
use compute_offload::executors::{
    execute_operations_with_planner, ExecutionContext, ExecutionReceipt, ExecutionRun,
    ExecutorRegistry, OperationExecutor,
};
use compute_offload::graph::stable_hash;
use compute_offload::{
    Calibrator, CostEstimate, DefaultCalibrator, ExecutorKind, InMemoryComputationCache,
    LearnedExecutor, LearnedOutput, LearnedRegistry, Operation, OperationKind, OperationPlanner,
    Outcome, PhysicalCandidate, PlannerConfig,
};
use serde_json::json;

const LEARNED_ID: &str = "fixture-linker";
const LEARNED_VERSION: &str = "v1";
const FRONTIER_MODEL: &str = "fixture-frontier";

/// A learned arm whose declared prior qualifies it for the operation but whose
/// actual reply on this input calibrates below the operation's floor, so the
/// runtime really hands off to the prior model arm.
struct LinkArm {
    raw_confidence: f64,
}

impl LinkArm {
    fn kind() -> ExecutorKind {
        ExecutorKind::Learned {
            executor_id: LEARNED_ID.into(),
            version: LEARNED_VERSION.into(),
        }
    }
}

impl LearnedExecutor for LinkArm {
    fn id(&self) -> &str {
        LEARNED_ID
    }
    fn version(&self) -> &str {
        LEARNED_VERSION
    }
    fn accepts(&self, op: &Operation) -> bool {
        op.kind == OperationKind::CodeExec
    }
    fn parameter_count(&self) -> u64 {
        100
    }
    fn prior_confidence(&self, _: &Operation) -> f64 {
        0.95
    }
    fn run(&self, _: &Operation, _: &BoundInputs) -> LearnedOutput {
        LearnedOutput {
            value: json!({"node_ids": [17, 23]}),
            raw_confidence: self.raw_confidence,
        }
    }
}

/// A seeded calibration history: the arm's raw 0.2 calibrates to 0.5 while its
/// declared 0.95 prior calibrates to 1.0. Raw and calibrated therefore differ,
/// so an episode cannot quietly substitute one for the other.
fn seeded_calibrator() -> DefaultCalibrator {
    let mut calibrator = DefaultCalibrator::default();
    calibrator.observe(&LinkArm::kind(), 0.2, Outcome::Success);
    calibrator.observe(&LinkArm::kind(), 0.2, Outcome::Failure);
    calibrator.observe(&LinkArm::kind(), 0.9, Outcome::Success);
    calibrator
}

/// The prior model arm the learned arm hands off to.
struct HostModel;
impl OperationExecutor for HostModel {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::CodeExec
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::ExpensiveModel,
            Some(FRONTIER_MODEL.into()),
            CostEstimate {
                prompt_tokens: 100.0,
                quality: 0.99,
                ..CostEstimate::default()
            },
            op.input_key.clone(),
        )
    }
}

/// A host judgment arm that records scope, evidence and a raw confidence report
/// on its own receipt.
struct HostJudge;
impl OperationExecutor for HostJudge {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::CodeSynthesisSurrogate
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::CheapModel,
            Some("fixture-judge".into()),
            CostEstimate {
                prompt_tokens: 40.0,
                quality: 0.0,
                ..CostEstimate::default()
            },
            json!({"label": "unclear"}),
        )
        .with_evidence(vec![EvidenceClass::SemanticJudgment])
        .with_quality_reports(vec![QualityEvidence::RawConfidence {
            value: UnitInterval::try_from(0.7).unwrap(),
        }])
        .with_coverage(
            CoverageScope::Sampled,
            3,
            Some(10),
            vec!["seven sources unreviewed".into()],
        )
    }
}

fn planner() -> OperationPlanner {
    planner_with(0.2)
}

fn planner_with(raw_confidence: f64) -> OperationPlanner {
    let mut registry = LearnedRegistry::default();
    registry
        .register(Arc::new(LinkArm { raw_confidence }))
        .unwrap();
    OperationPlanner::new(PlannerConfig::default())
        .with_learned_registry(registry)
        .with_calibrator(Arc::new(seeded_calibrator()))
}

fn host() -> ExecutorRegistry {
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(HostModel));
    registry.register(Box::new(HostJudge));
    registry
}

fn link_op() -> Operation {
    let mut op = Operation::new("link", OperationKind::CodeExec);
    op.input_key = json!({"candidates": [17, 23, 41]});
    op.quality_floor = 0.8;
    op.candidates = vec![PhysicalCandidate::model(
        ExecutorKind::ExpensiveModel,
        FRONTIER_MODEL,
        CostEstimate {
            prompt_tokens: 100.0,
            quality: 0.99,
            ..CostEstimate::default()
        },
    )];
    op
}

fn handoff_run() -> ExecutionRun {
    execute_operations_with_planner(vec![link_op()], None, &planner(), &host())
}

fn source<'a>(run_id: &str, run: &'a ExecutionRun) -> RunSource<'a> {
    RunSource {
        identity: RunIdentity::new(run_id).unwrap(),
        run,
    }
}

fn observe(
    run_id: &str,
    receipt_hash: &str,
    operation_id: &str,
    outcome: Outcome,
) -> ExternalObservation {
    ExternalObservation {
        run: RunIdentity::new(run_id).unwrap(),
        receipt_hash: receipt_hash.to_string(),
        operation_id: operation_id.to_string(),
        outcome,
        observer: "host:test-suite".into(),
        evidence: Some(stable_hash(json!({"test": "green"}))),
    }
}

#[test]
fn every_accepted_attempt_becomes_an_episode_with_route_producer_and_scope() {
    let run = handoff_run();
    assert_eq!(
        run.receipts.len(),
        2,
        "the learned arm hands off to the model"
    );

    let bundle = export_episodes(&[source("run-a", &run)], &[]).unwrap();
    assert_eq!(bundle.format_version, EPISODE_FORMAT_VERSION);
    assert!(bundle.refused_receipts.is_empty());
    assert!(bundle.unbound_observations.is_empty());
    assert_eq!(bundle.episodes.len(), 2);

    let (learned, model) = (&bundle.episodes[0], &bundle.episodes[1]);
    // One operation, two real attempts: identity is the attempt, not the name.
    assert_eq!((&learned.operation_id[..], learned.attempt), ("link", 0));
    assert_eq!((&model.operation_id[..], model.attempt), ("link", 1));
    assert_eq!(learned.receipt_hash, run.receipts[0].receipt_hash);
    assert_eq!(model.receipt_hash, run.receipts[1].receipt_hash);
    assert_eq!(
        model.predecessor_receipt_hash.as_deref(),
        Some(learned.receipt_hash.as_str())
    );
    assert_ne!(learned.episode_id, model.episode_id);
    assert!(learned.episode_id.starts_with("sha256:"));

    // Explicit prior versus learned route identity, with producer versions kept.
    assert_eq!(
        learned.route,
        RouteIdentity {
            origin: RouteOrigin::Learned,
            executor: LinkArm::kind(),
        }
    );
    assert_eq!(
        (
            learned.producer.model_id.as_deref(),
            learned.producer.executor_id.as_deref(),
            learned.producer.executor_version.as_deref(),
        ),
        (None, Some(LEARNED_ID), Some(LEARNED_VERSION))
    );
    assert_eq!(
        model.route,
        RouteIdentity {
            origin: RouteOrigin::Prior,
            executor: ExecutorKind::ExpensiveModel,
        }
    );
    assert_eq!(model.producer.model_id.as_deref(), Some(FRONTIER_MODEL));
    assert_eq!(model.producer.executor_id, None);
    assert_eq!(model.producer.executor_version, None);

    // Scope: the run's source version and the input the run can attribute.
    assert_eq!(learned.input.graph_version, run.plan.graph_version);
    assert_eq!(model.input.graph_version, run.plan.graph_version);
    assert_eq!(learned.input.declared, json!({"candidates": [17, 23, 41]}));
    // The run's resolved-input record is keyed by operation and now describes
    // the surviving attempt, so the superseded arm attributes nothing; and the
    // fallback's executor is not the one the plan step selected, so no
    // affordance is declared for it. Neither gap makes the record invalid.
    assert_eq!(learned.producer.declared_affordance_id, None);
    assert_eq!(model.producer.declared_affordance_id, None);
    assert_eq!(
        learned.input.attributed,
        AttributedInput::Unattributed {
            reason: AttributionGap::Superseded
        }
    );
    assert_eq!(
        model.input.attributed,
        AttributedInput::Resolved {
            value: run.resolved_inputs["link"].clone(),
            hash: stable_hash(&run.resolved_inputs["link"]),
        }
    );
    assert_eq!(learned.input.coverage, None);
    assert!(learned.input.producers.is_empty());

    // Measured facts stay separate: raw confidence, calibrated fitness, cost.
    assert_eq!(learned.execution.raw_confidence, Some(0.2));
    assert_eq!(learned.execution.fitness, Some(0.5));
    assert_eq!(learned.execution.cost.quality, 0.5);
    assert_eq!(model.execution.fitness, None);
    assert_eq!(model.execution.raw_confidence, None);
    assert_eq!(model.execution.cost.prompt_tokens, 100.0);
    assert_eq!(model.execution.output, run.receipts[1].output);
    assert_eq!(
        model.execution.cpu_time_observation,
        run.receipts[1].cpu_time_observation
    );
    assert_eq!(model.execution.error, None);

    // Nothing was observed, so nothing is claimed.
    assert!(bundle
        .episodes
        .iter()
        .all(|episode| episode.outcomes.is_empty()));

    // The export is deterministic and survives its own wire encoding.
    let again = export_episodes(&[source("run-a", &run)], &[]).unwrap();
    assert_eq!(bundle, again);
    let encoded = serde_json::to_string(&bundle).unwrap();
    assert_eq!(
        serde_json::from_str::<compute_offload::episodes::EpisodeBundle>(&encoded).unwrap(),
        bundle
    );
}

#[test]
fn an_observation_binds_to_one_exact_receipt_and_a_mis_keyed_one_is_refused() {
    let run = handoff_run();
    let learned_hash = run.receipts[0].receipt_hash.clone();
    let model_hash = run.receipts[1].receipt_hash.clone();
    let observations = [
        observe("run-a", &learned_hash, "link", Outcome::Failure),
        // Right run and receipt, wrong operation: the conflict surfaces.
        observe("run-a", &model_hash, "write", Outcome::Success),
        // Right run, a receipt this run never produced.
        observe(
            "run-a",
            &stable_hash(json!("elsewhere")),
            "link",
            Outcome::Success,
        ),
        // A run this export does not report.
        observe("run-c", &learned_hash, "link", Outcome::Success),
    ];

    let bundle = export_episodes(&[source("run-a", &run)], &observations).unwrap();

    assert_eq!(bundle.episodes[0].outcomes.len(), 1);
    assert_eq!(bundle.episodes[0].outcomes[0].outcome, Outcome::Failure);
    assert_eq!(bundle.episodes[0].outcomes[0].observer, "host:test-suite");
    assert_eq!(
        bundle.episodes[0].outcomes[0].evidence,
        observations[0].evidence
    );
    // The handoff arm's label does not travel to the arm that ran afterwards.
    assert!(bundle.episodes[1].outcomes.is_empty());

    let reasons: Vec<(&str, ObservationRefusal)> = bundle
        .unbound_observations
        .iter()
        .map(|unbound| (&unbound.operation_id[..], unbound.reason))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("write", ObservationRefusal::OperationConflict),
            ("link", ObservationRefusal::UnknownReceipt),
            ("link", ObservationRefusal::UnknownRun),
        ]
    );

    // Independent observers of the same action are both kept, in input order.
    let second_observer = ExternalObservation {
        observer: "human:reviewer".into(),
        evidence: None,
        ..observe("run-a", &learned_hash, "link", Outcome::Success)
    };
    let bundle = export_episodes(
        &[source("run-a", &run)],
        &[
            observe("run-a", &learned_hash, "link", Outcome::Failure),
            second_observer,
        ],
    )
    .unwrap();
    let outcomes = &bundle.episodes[0].outcomes;
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].outcome, Outcome::Failure);
    assert_eq!(outcomes[1].outcome, Outcome::Success);
    assert_eq!(outcomes[1].evidence, None);
    // Disagreement is reported, not resolved into a single verdict.
    assert_ne!(outcomes[0].outcome, outcomes[1].outcome);
}

#[test]
fn the_same_recorded_action_under_two_run_identities_stays_two_episodes() {
    let run = handoff_run();
    let hash = run.receipts[0].receipt_hash.clone();
    let bundle = export_episodes(
        &[source("run-a", &run), source("run-b", &run)],
        &[observe("run-b", &hash, "link", Outcome::Success)],
    )
    .unwrap();

    assert_eq!(bundle.episodes.len(), 4);
    let a = bundle.find("run-a", &hash).unwrap();
    let b = bundle.find("run-b", &hash).unwrap();
    assert_eq!(a.receipt_hash, b.receipt_hash);
    assert_ne!(a.episode_id, b.episode_id);
    // An observation of run b says nothing about run a's copy.
    assert!(a.outcomes.is_empty());
    assert_eq!(b.outcomes.len(), 1);
    assert_eq!(bundle.unbound_observations.len(), 0);

    // Two run sources claiming one identity is a caller error, not a silent merge.
    let collision = export_episodes(&[source("run-a", &run), source("run-a", &run)], &[]);
    assert_eq!(
        collision.unwrap_err().to_string(),
        "duplicate run identity 'run-a' in one export"
    );
}

#[test]
fn observed_success_never_promotes_the_learned_route() {
    let planner = planner();
    let registry = host();
    let learned_kind = LinkArm::kind();
    let prior_admission = planner.runtime.calibrator.fitness(&learned_kind, 0.95);
    let first = execute_operations_with_planner(vec![link_op()], None, &planner, &registry);
    let hash = first.receipts[0].receipt_hash.clone();

    let bundle = export_episodes(
        &[source("run-a", &first)],
        &[observe("run-a", &hash, "link", Outcome::Success)],
    )
    .unwrap();

    // The label is recorded beside the route; nothing about the route changed.
    let learned = &bundle.episodes[0];
    assert_eq!(learned.route.origin, RouteOrigin::Learned);
    assert_eq!(learned.execution.fitness, Some(0.5));
    assert_eq!(learned.outcomes.len(), 1);
    assert_eq!(
        planner.runtime.calibrator.fitness(&learned_kind, 0.95),
        prior_admission
    );
    assert_eq!(
        planner.runtime.calibrator.fitness(&learned_kind, 0.2),
        0.5,
        "exporting an episode cannot refit the calibrator"
    );

    // A later run still behaves the same way: the observed success bought no
    // admission, no higher fitness and no lower floor.
    let second = execute_operations_with_planner(vec![link_op()], None, &planner, &registry);
    assert_eq!(second.receipts.len(), 2);
    assert_eq!(second.plan.steps[0].selected.executor, learned_kind);
    assert_eq!(second.receipts[0].fitness, Some(0.5));
    assert_eq!(second.receipts[1].executor, ExecutorKind::ExpensiveModel);
    assert!(bundle
        .episodes
        .iter()
        .all(|episode| episode.attempt == 0 || episode.route.origin == RouteOrigin::Prior));

    // The wire record carries no promotion vocabulary: a trainer must apply its
    // own grounding gate to these episodes.
    let encoded = serde_json::to_value(&bundle).unwrap();
    let keys: Vec<String> = collect_keys(&encoded);
    for forbidden in ["promoted", "promotion", "validated", "approved", "grounded"] {
        assert!(
            !keys.iter().any(|key| key.contains(forbidden)),
            "the episode export must not claim {forbidden}"
        );
    }
}

/// Every object key in a JSON value, at any depth.
fn collect_keys(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .flat_map(|(key, nested)| {
                let mut keys = vec![key.clone()];
                keys.extend(collect_keys(nested));
                keys
            })
            .collect(),
        serde_json::Value::Array(items) => items.iter().flat_map(collect_keys).collect(),
        _ => Vec::new(),
    }
}

#[test]
fn a_receipt_that_does_not_verify_is_refused_not_reported() {
    let mut run = handoff_run();
    let forged_hash = run.receipts[0].receipt_hash.clone();
    run.receipts[0].fitness = Some(1.0);
    run.receipts[1].receipt_hash = String::new();

    let bundle = export_episodes(
        &[source("run-a", &run)],
        &[observe("run-a", &forged_hash, "link", Outcome::Failure)],
    )
    .unwrap();

    assert!(
        bundle.episodes.is_empty(),
        "no episode may cite a sealed-away receipt"
    );
    let refusals: Vec<&str> = bundle
        .refused_receipts
        .iter()
        .map(|refused| match refused.reason {
            ReceiptRefusal::Unsigned => "unsigned",
            ReceiptRefusal::Unverified => "unverified",
        })
        .collect();
    assert_eq!(refusals, vec!["unverified", "unsigned"]);
    assert!(bundle
        .refused_receipts
        .iter()
        .all(|refused| refused.operation_id == "link"));
    assert_eq!(
        bundle
            .refused_receipts
            .iter()
            .map(|refused| refused.position)
            .collect::<Vec<u32>>(),
        vec![0, 1],
        "both records keep their position in run order"
    );
    assert_eq!(bundle.refused_receipts[0].receipt_hash, forged_hash);
    // An observation of a refused receipt is reported, not attached elsewhere.
    assert_eq!(bundle.unbound_observations.len(), 1);
    assert_eq!(
        bundle.unbound_observations[0].reason,
        ObservationRefusal::RefusedReceipt
    );
    assert_eq!(bundle.unbound_observations[0].receipt_hash, forged_hash);
}

#[test]
fn a_replay_and_a_refused_dispatch_gain_no_label_from_being_reported() {
    // A cache replay reuses a producing entry; it is not a fresh observation.
    let summarize = Operation::new("summarize", OperationKind::NeuralSynthesis).with_candidate(
        PhysicalCandidate::model(
            ExecutorKind::CheapModel,
            "small",
            CostEstimate {
                prompt_tokens: 100.0,
                quality: 0.8,
                ..CostEstimate::default()
            },
        ),
    );
    let mut cache = InMemoryComputationCache::default();
    cache.put(
        &summarize,
        7,
        json!({"answer": "cached"}),
        json!({"source": "fixture"}),
    );
    let replay_planner = OperationPlanner::new(PlannerConfig {
        graph_version: 7,
        ..PlannerConfig::default()
    })
    .with_cache(cache);
    let replay = execute_operations_with_planner(vec![summarize], None, &replay_planner, &host());
    assert_eq!(replay.receipts[0].executor, ExecutorKind::Cache);

    // A pre-dispatch budget refusal produced nothing at all.
    let refused_planner = OperationPlanner::new(PlannerConfig {
        budget: Some(BudgetLimits {
            max_prompt_tokens: Some(10.0),
            ..BudgetLimits::default()
        }),
        ..PlannerConfig::default()
    });
    let refused = execute_operations_with_planner(vec![link_op()], None, &refused_planner, &host());
    assert!(refused.receipts[0].output["budget_refused"].is_object());

    let bundle = export_episodes(
        &[
            source("run-replay", &replay),
            source("run-refused", &refused),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(bundle.episodes.len(), 2);
    assert_eq!(bundle.episodes[0].route.origin, RouteOrigin::Replay);
    assert_eq!(
        bundle.episodes[0].execution.output,
        json!({"answer": "cached"})
    );
    // The cache arm ran on the run's bound input, so that value is attributed.
    assert_eq!(
        bundle.episodes[0].input.attributed,
        AttributedInput::Resolved {
            value: replay.resolved_inputs["summarize"].clone(),
            hash: stable_hash(&replay.resolved_inputs["summarize"]),
        }
    );
    assert_eq!(
        bundle.episodes[0].execution.evidence,
        vec![EvidenceClass::Unresolved]
    );
    assert_eq!(bundle.episodes[1].route.origin, RouteOrigin::Prior);
    assert_eq!(
        bundle.episodes[1].execution.evidence,
        vec![EvidenceClass::Unresolved]
    );
    assert_eq!(bundle.episodes[1].execution.cost, CostEstimate::default());
    assert_eq!(
        bundle.episodes[1].input.attributed,
        AttributedInput::Unattributed {
            reason: AttributionGap::NeverDispatched
        },
        "a budget refusal spent nothing on an executor"
    );
    // Reported, not labelled: neither a hit nor a refusal implies success/failure.
    assert!(bundle
        .episodes
        .iter()
        .all(|episode| episode.outcomes.is_empty()));
    assert!(bundle.refused_receipts.is_empty());
}

#[test]
fn a_sampled_judgment_keeps_its_scope_evidence_and_raw_confidence_separate() {
    let judge = Operation::new("triage", OperationKind::CodeSynthesisSurrogate).with_candidate(
        PhysicalCandidate::model(
            ExecutorKind::CheapModel,
            "fixture-judge",
            CostEstimate {
                prompt_tokens: 40.0,
                quality: 0.7,
                ..CostEstimate::default()
            },
        ),
    );
    let run = execute_operations_with_planner(vec![judge], None, &plain_planner(), &host());
    assert_eq!(run.receipts[0].executor, ExecutorKind::CheapModel);

    let bundle = export_episodes(&[source("run-judge", &run)], &[]).unwrap();
    let episode = &bundle.episodes[0];
    assert_eq!(episode.producer.model_id.as_deref(), Some("fixture-judge"));
    assert_eq!(episode.route.origin, RouteOrigin::Prior);
    assert_eq!(
        episode.execution.evidence,
        vec![EvidenceClass::SemanticJudgment]
    );
    assert_eq!(
        episode.execution.quality_reports,
        vec![QualityEvidence::RawConfidence {
            value: UnitInterval::try_from(0.7).unwrap(),
        }]
    );
    // The host's own quality claim stays 0.0; a 0.7 raw report is not silently
    // promoted into it, and no outcome is inferred from either.
    assert_eq!(episode.execution.cost.quality, 0.0);
    assert_eq!(episode.execution.fitness, None);
    assert_eq!(episode.execution.raw_confidence, None);
    assert!(episode.outcomes.is_empty());
    assert_eq!(
        episode.input.coverage,
        Some(Coverage {
            scope: CoverageScope::Sampled,
            evaluated: 3,
            total: Some(10),
            omissions: vec!["seven sources unreviewed".into()],
        })
    );
}

fn plain_planner() -> OperationPlanner {
    OperationPlanner::new(PlannerConfig::default())
}

/// A real two-operation run: an exact filter feeding a model consumer through
/// an explicit `$from` binding. `rows` varies so two calls yield distinct
/// producer digests and per-row outcomes.
fn dag_run(rows: serde_json::Value) -> ExecutionRun {
    let mut filter = Operation::new("rows", OperationKind::PredicateFilter).with_candidate(
        PhysicalCandidate::cpu(
            "predicate.filter",
            CostEstimate {
                cpu_ms: 1.0,
                ..CostEstimate::default()
            },
        ),
    );
    filter.input_key = json!({"rows": rows, "predicate": {"op": ">", "value": 0}});
    let mut write =
        Operation::new("write", OperationKind::CodeExec).with_candidate(PhysicalCandidate::model(
            ExecutorKind::ExpensiveModel,
            FRONTIER_MODEL,
            CostEstimate {
                prompt_tokens: 30.0,
                quality: 0.9,
                ..CostEstimate::default()
            },
        ));
    write.input_key = json!({"rows": {"$from": "rows", "path": "/kept"}});
    let run = execute_operations_with_planner(vec![filter, write], None, &plain_planner(), &host());
    assert_eq!(run.receipts.len(), 2);
    run
}

/// Break a receipt's seal while giving it its own digest, so it is refused as
/// unverified rather than accidentally sharing another record's digest.
fn tamper(receipt: &ExecutionReceipt) -> ExecutionReceipt {
    let mut forged = receipt.clone();
    forged.output = json!({"tampered": true});
    forged.receipt_hash = stable_hash(json!({"tampered": forged.operation_id}));
    forged
}

#[test]
fn a_consumer_episode_cites_the_exact_producing_receipt_of_each_dependency() {
    let run = dag_run(json!([3, 0, -2, 7]));
    let bundle = export_episodes(&[source("run-dag", &run)], &[]).unwrap();
    let producer = &bundle.episodes[0];
    let consumer = &bundle.episodes[1];
    assert_eq!(producer.operation_id, "rows");
    assert_eq!(consumer.operation_id, "write");
    assert_eq!(consumer.input.producers.len(), 1);
    assert_eq!(
        (
            consumer.input.producers[0].operation_id.as_str(),
            consumer.input.producers[0].receipt_hash.as_deref()
        ),
        ("rows", Some(producer.receipt_hash.as_str()))
    );
    assert!(producer.input.producers.is_empty());
    // The affordance the plan declared is kept for the exact arm, reported as a
    // declaration: the receipt itself records only the executor kind.
    assert_eq!(
        producer.producer.declared_affordance_id,
        run.plan.steps[0].selected.affordance_id
    );
    assert_eq!(producer.route.origin, RouteOrigin::Prior);
    assert_eq!(consumer.route.origin, RouteOrigin::Prior);
    assert_eq!(consumer.producer.model_id.as_deref(), Some(FRONTIER_MODEL));
    assert_eq!(
        consumer.input.attributed,
        AttributedInput::Resolved {
            value: run.resolved_inputs["write"].clone(),
            hash: stable_hash(&run.resolved_inputs["write"]),
        }
    );
    assert!(bundle
        .episodes
        .iter()
        .all(|episode| episode.outcomes.is_empty()));
}

#[test]
fn a_parent_record_written_after_a_consumer_is_not_attributed_to_that_consumer() {
    let run = dag_run(json!([3, 0, -2, 7]));
    let later_producer = dag_run(json!([1, -1])).receipts[0].clone();
    let mut spliced = run.clone();
    spliced.receipts.push(later_producer.clone());

    let bundle = export_episodes(&[source("run-a", &spliced)], &[]).unwrap();

    let consumer = bundle.find("run-a", &run.receipts[1].receipt_hash).unwrap();
    assert_eq!(
        consumer.input.producers[0].receipt_hash.as_deref(),
        Some(run.receipts[0].receipt_hash.as_str()),
        "a consumer cites the parent that preceded it in run order"
    );
    assert_ne!(
        consumer.input.producers[0].receipt_hash.as_deref(),
        Some(later_producer.receipt_hash.as_str()),
        "a later parent record cannot have fed an earlier consumer"
    );
}

#[test]
fn a_refused_parent_record_leaves_its_consumer_unattributed_instead_of_splicing() {
    let run = dag_run(json!([3, 0, -2, 7]));
    let mut spliced = run.clone();
    spliced.receipts.insert(1, tamper(&run.receipts[0]));

    let bundle = export_episodes(&[source("run-a", &spliced)], &[]).unwrap();

    assert_eq!(bundle.refused_receipts.len(), 1);
    assert_eq!(bundle.refused_receipts[0].position, 1);
    let consumer = bundle.find("run-a", &run.receipts[1].receipt_hash).unwrap();
    assert_eq!(
        consumer.input.producers[0].receipt_hash, None,
        "the record before this consumer cannot be cited, and an older one is not substituted"
    );
    assert_eq!(consumer.input.producers[0].operation_id, "rows");
}

#[test]
fn a_refused_final_attempt_does_not_pass_the_run_input_to_an_earlier_one() {
    let run = handoff_run();
    let mut spliced = run.clone();
    spliced.receipts[1] = tamper(&run.receipts[1]);

    let bundle = export_episodes(&[source("run-a", &spliced)], &[]).unwrap();

    assert_eq!(bundle.episodes.len(), 1);
    let learned = &bundle.episodes[0];
    assert_eq!(learned.attempt, 0);
    assert_eq!(
        learned.input.attributed,
        AttributedInput::Unattributed {
            reason: AttributionGap::Superseded
        },
        "the run's resolved-input record now describes the refused attempt, not this one"
    );
    assert!(bundle
        .episodes
        .iter()
        .all(|episode| !matches!(episode.input.attributed, AttributedInput::Resolved { .. })));
}

#[test]
fn attempt_ordinals_survive_a_refused_record_and_do_not_splice_a_predecessor() {
    let run = handoff_run();
    // A real record with no registered host arm: refused before dispatch.
    let undispatched = execute_operations_with_planner(
        vec![link_op()],
        None,
        &plain_planner(),
        &ExecutorRegistry::with_default_cpu_arms(),
    );
    assert!(undispatched.receipts[0].output["error"].is_string());

    let mut spliced = run.clone();
    spliced.receipts[1] = tamper(&run.receipts[1]);
    spliced.receipts.push(undispatched.receipts[0].clone());

    let bundle = export_episodes(&[source("run-a", &spliced)], &[]).unwrap();

    let attempts: Vec<u32> = bundle
        .episodes
        .iter()
        .map(|episode| episode.attempt)
        .collect();
    assert_eq!(
        attempts,
        vec![0, 2],
        "a refused record keeps its ordinal slot"
    );
    assert_eq!(bundle.episodes[0].predecessor_receipt_hash, None);
    assert_eq!(
        bundle.episodes[1].predecessor_receipt_hash, None,
        "the record before attempt 2 was refused, so no predecessor is cited"
    );
    assert_eq!(
        bundle.episodes[1].input.attributed,
        AttributedInput::Unattributed {
            reason: AttributionGap::NeverDispatched
        },
        "nothing was handed to an executor, so the bound value is not a handed input"
    );
    assert_eq!(bundle.refused_receipts[0].position, 1);
}

#[test]
fn a_repeated_digest_in_one_run_is_ambiguous_and_the_label_join_fails_closed() {
    let run = handoff_run();
    let learned = run.receipts[0].clone();
    let mut spliced = run.clone();
    spliced.receipts.insert(1, learned.clone());

    let bundle = export_episodes(
        &[source("run-a", &spliced)],
        &[observe(
            "run-a",
            &learned.receipt_hash,
            "link",
            Outcome::Failure,
        )],
    )
    .unwrap();

    let attempts: Vec<u32> = bundle
        .episodes
        .iter()
        .map(|episode| episode.attempt)
        .collect();
    assert_eq!(attempts, vec![0, 1, 2]);
    assert_eq!(bundle.episodes[0].receipt_hash, learned.receipt_hash);
    assert_eq!(bundle.episodes[1].receipt_hash, learned.receipt_hash);

    assert_eq!(bundle.ambiguous_receipts.len(), 1);
    assert_eq!(
        (
            bundle.ambiguous_receipts[0].run_id.as_str(),
            bundle.ambiguous_receipts[0].receipt_hash.as_str(),
            bundle.ambiguous_receipts[0].occurrences,
        ),
        ("run-a", learned.receipt_hash.as_str(), 2)
    );
    assert!(
        bundle.find("run-a", &learned.receipt_hash).is_none(),
        "a shared digest must not resolve to a first-match attempt"
    );
    assert_eq!(bundle.unbound_observations.len(), 1);
    assert_eq!(
        bundle.unbound_observations[0].reason,
        ObservationRefusal::AmbiguousReceipt
    );
    assert!(bundle
        .episodes
        .iter()
        .all(|episode| episode.outcomes.is_empty()));
    assert_eq!(
        bundle.episodes[0].execution.raw_confidence, None,
        "two records now present this learned route identity"
    );
}

#[test]
fn a_refused_record_sharing_an_accepted_digest_is_ambiguous_too() {
    let run = handoff_run();
    let accepted_hash = run.receipts[0].receipt_hash.clone();
    let mut twin = run.receipts[1].clone();
    twin.receipt_hash = accepted_hash.clone();
    let mut spliced = run.clone();
    spliced.receipts.push(twin);

    let bundle = export_episodes(
        &[source("run-a", &spliced)],
        &[observe("run-a", &accepted_hash, "link", Outcome::Success)],
    )
    .unwrap();

    assert_eq!(bundle.refused_receipts.len(), 1);
    assert_eq!(
        bundle.refused_receipts[0].reason,
        ReceiptRefusal::Unverified
    );
    assert!(bundle
        .ambiguous_receipts
        .iter()
        .any(|ambiguous| ambiguous.receipt_hash == accepted_hash && ambiguous.occurrences == 2));
    assert!(bundle.find("run-a", &accepted_hash).is_none());
    assert_eq!(
        bundle.unbound_observations[0].reason,
        ObservationRefusal::AmbiguousReceipt
    );
}

#[test]
fn a_non_finite_confidence_is_not_reported_as_a_measurement() {
    let run =
        execute_operations_with_planner(vec![link_op()], None, &planner_with(f64::NAN), &host());
    assert!(run.learned_feedback[0].raw_confidence.is_nan());

    let bundle = export_episodes(&[source("run-nan", &run)], &[]).unwrap();

    assert_eq!(bundle.episodes[0].execution.raw_confidence, None);
    assert_eq!(
        bundle.episodes[0].execution.fitness,
        Some(0.0),
        "the runtime itself scored this arm zero; that stays a reported fact"
    );
}

#[test]
fn a_record_whose_identity_fields_disagree_gains_no_confidence_join() {
    let run = handoff_run();
    let mut twin = run.receipts[0].clone();
    twin.executor_id = Some("other-arm".into());
    twin.receipt_hash = twin.computed_hash();
    let mut spliced = run.clone();
    spliced.receipts.insert(1, twin.clone());

    let bundle = export_episodes(&[source("run-a", &spliced)], &[]).unwrap();

    assert!(
        bundle.refused_receipts.is_empty(),
        "integrity holds, so the record is reported; the disagreement is identity, not a broken seal"
    );
    let disagreeing = bundle.find("run-a", &twin.receipt_hash).unwrap();
    assert_eq!(disagreeing.route.executor, LinkArm::kind());
    assert_eq!(
        disagreeing.producer.executor_id.as_deref(),
        Some("other-arm"),
        "what the record says is kept verbatim, including a claim that disagrees with it"
    );
    assert_eq!(disagreeing.execution.raw_confidence, None);
    assert_eq!(
        bundle.episodes[0].execution.raw_confidence, None,
        "a second record presenting this route identity makes the join ambiguous"
    );
    assert_eq!(disagreeing.attempt, 1);
}

#[test]
fn a_binding_failure_reports_no_value_handed_to_an_executor() {
    let mut ghost = Operation::new("write", OperationKind::CodeExec);
    ghost.input_key = json!({"rows": {"$from": "never_planned", "path": "/kept"}});
    let run = execute_operations_with_planner(vec![ghost], None, &plain_planner(), &host());
    assert!(run.receipts[0].error.is_some());
    // The run still records the template it could not resolve.
    assert!(run.resolved_inputs.contains_key("write"));

    let bundle = export_episodes(&[source("run-ghost", &run)], &[]).unwrap();

    assert_eq!(
        bundle.episodes[0].input.attributed,
        AttributedInput::Unattributed {
            reason: AttributionGap::NeverDispatched
        },
        "an unresolved binding template was never handed to an executor"
    );
    assert_eq!(
        bundle.episodes[0].input.declared,
        run.plan.steps[0].operation.input_key
    );
    assert!(
        bundle.episodes[0].input.producers.is_empty(),
        "the template names an operation the plan never declared as a dependency, so nothing is cited"
    );
}
