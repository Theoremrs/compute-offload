//! Real Aries execution through both standalone entry points and disabled-profile refusal.

use std::collections::BTreeMap;

use compute_offload::contracts::{EvidenceClass, OperatorName, QualityPolicy, UnitInterval};
use compute_offload::costs::ObservedCostStore;
use compute_offload::executors::temporal::{self, TemporalAssignment, TemporalProblem};
use compute_offload::executors::{
    execute_operations, execute_operations_with_planner, ExecutionReceipt, ExecutorRegistry,
    ObservationAvailability,
};
use compute_offload::resumable::{
    execute_until_synthesis, execute_until_synthesis_with, ExecutionOutcome,
};
use compute_offload::{
    CostEstimate, CostSource, ExecutorKind, InMemoryComputationCache, Operation, OperationKind,
    OperationPlanner, PhysicalCandidate, PlannerConfig,
};
use serde_json::{json, Value};

fn problem() -> Value {
    json!({
        "tasks": [
            {"id":"prepare","duration":2,"eligible_agents":["alpha","beta"],"pinned_agent":"beta",
             "pinned_start":3,"resources":{"gpu":1}},
            {"id":"check","duration":1,"eligible_agents":["alpha"],"precedences":["prepare"],
             "latest_start":5,"resources":{"gpu":1}}
        ],
        "agents": [
            {"id":"alpha","capacity":1,"availability":[{"start":0,"end":8}]},
            {"id":"beta","capacity":1,"availability":[{"start":3,"end":6}]}
        ],
        "resources":{"gpu":1},
        "horizon":8
    })
}

fn operation(input: Value) -> Operation {
    let mut operation = Operation::new("schedule", OperationKind::ConstraintOptimize);
    operation.input_key = input;
    operation.input_key["template"] = json!("temporal");
    operation
}

fn receipt(input: Value) -> ExecutionReceipt {
    execute_operations(vec![operation(input)], None, PlannerConfig::default())
        .receipts
        .remove(0)
}

#[test]
fn standalone_front_doors_preserve_temporal_status_and_evidence() {
    let one_shot = receipt(problem());
    let ExecutionOutcome::Complete(resumed) =
        execute_until_synthesis(vec![operation(problem())], None, PlannerConfig::default())
    else {
        panic!("temporal execution should produce a terminal receipt");
    };
    let resumable = &resumed.receipts[0];
    assert_eq!(resumable.output, one_shot.output);
    assert_eq!(resumable.evidence, one_shot.evidence);
    assert!(one_shot.verify_hash());
    assert!(resumable.verify_hash());
    assert_eq!(one_shot.output["backend"]["id"], "aries");
    assert_eq!(
        one_shot.output["backend"]["version"],
        temporal::ARIES_REVISION
    );
    assert_eq!(
        one_shot.cpu_time_observation,
        ObservationAvailability::Unobserved
    );
    assert_eq!(one_shot.cost.quality, 0.0);
    assert!(one_shot.quality_reports.is_empty());
    assert!(one_shot.output["proof"].is_null());
    if temporal::ARIES_AVAILABLE {
        assert_eq!(one_shot.output["status"], "optimal");
        assert_eq!(one_shot.output["time_unit"], "relative");
        assert_eq!(one_shot.output["objective"], json!({"makespan":6}));
        assert_eq!(
            one_shot.output["solution"]["tasks"]["prepare"]["agent_id"],
            "beta"
        );
        assert_eq!(one_shot.output["solution"]["tasks"]["check"]["start"], 5);
        assert_eq!(
            one_shot.output["constraint_slack"]["schedule_validation"],
            "passed"
        );
        assert_eq!(
            one_shot.output["constraint_slack"]["optimality"],
            "reported_by_solver"
        );
        assert_eq!(
            one_shot.output["constraint_slack"]["mathematical_proof_checked"],
            false
        );
        assert_eq!(
            one_shot.evidence,
            vec![
                EvidenceClass::SolverResult,
                EvidenceClass::StructuralValidation
            ]
        );
    } else {
        assert_eq!(one_shot.output["status"], "unavailable");
        assert_eq!(one_shot.output["error"]["code"], "backend_unavailable");
        // A build without the backend never searched, so no solver verdict is
        // published for it.
        assert_eq!(
            one_shot.output["solver_fidelity"]["termination"],
            json!({"kind": "not_run", "reason": "backend_unavailable"})
        );
        assert_eq!(
            one_shot.output["solver_fidelity"]["solution_availability"],
            "not_searched"
        );
        assert_eq!(one_shot.evidence, vec![EvidenceClass::Unresolved]);
    }
}

#[test]
fn independent_validator_rejects_invalid_solver_outputs() {
    let mut problem: TemporalProblem = serde_json::from_value(problem()).unwrap();
    let mut assignments = BTreeMap::from([
        (
            "prepare".into(),
            TemporalAssignment {
                agent_id: "beta".into(),
                start: 3,
                end: 5,
            },
        ),
        (
            "check".into(),
            TemporalAssignment {
                agent_id: "alpha".into(),
                start: 5,
                end: 6,
            },
        ),
    ]);
    temporal::validate_schedule(&problem, &assignments, 6).unwrap();

    // Wrong incumbent objective, unknown identities, and fabricated lengths.
    assert!(temporal::validate_schedule(&problem, &assignments, 7).is_err());
    let phantom = assignments.remove("check").unwrap();
    assignments.insert("phantom".into(), phantom);
    assert!(temporal::validate_schedule(&problem, &assignments, 6).is_err());
    let mut check = assignments.remove("phantom").unwrap();
    check.end = 7;
    assignments.insert("check".into(), check);
    assert!(temporal::validate_schedule(&problem, &assignments, 7).is_err());

    // Two different agents still contend for the one shared GPU.
    problem.tasks[1].schedule.precedences.clear();
    let check = assignments.get_mut("check").unwrap();
    check.start = 4;
    check.end = 5;
    let violation = temporal::validate_schedule(&problem, &assignments, 5).unwrap_err();
    assert!(violation.message.contains("gpu"));
    problem.resources.insert("gpu".into(), 2);
    temporal::validate_schedule(&problem, &assignments, 5).unwrap();
}

#[test]
fn independent_validator_accepts_a_schedule_above_the_solver_model_limit() {
    let eligible_agents: Vec<_> = (0..32).map(|i| format!("agent{i}")).collect();
    let agents: Vec<_> = eligible_agents
        .iter()
        .map(|id| json!({"id":id,"capacity":2,"availability":[{"start":0,"end":1}]}))
        .collect();
    let tasks: Vec<_> = (0..64)
        .map(|i| json!({"id":format!("task{i}"),"duration":1,"eligible_agents":eligible_agents}))
        .collect();
    let problem: TemporalProblem =
        serde_json::from_value(json!({"tasks":tasks,"agents":agents,"horizon":1})).unwrap();
    let assignments = problem
        .tasks
        .iter()
        .zip(eligible_agents.iter().cycle())
        .map(|(task, agent)| {
            (
                task.schedule.id.clone(),
                TemporalAssignment {
                    agent_id: agent.clone(),
                    start: 0,
                    end: 1,
                },
            )
        })
        .collect();

    temporal::validate_schedule(&problem, &assignments, 1).unwrap();
    #[cfg(feature = "aries")]
    assert_eq!(
        temporal::solve(&problem, 1000).unwrap_err().field,
        "model_terms"
    );
}

#[test]
fn planner_keeps_temporal_timings_without_inheriting_unverified_quality() {
    let mut schedule = operation(problem());
    schedule.quality_policy = Some(QualityPolicy::Require {
        metric: OperatorName::new("observed_accuracy").unwrap(),
        minimum: UnitInterval::try_from(0.5).unwrap(),
    });
    let observed = CostEstimate {
        prompt_tokens: 10.0,
        completion_tokens: 4.0,
        gpu_seconds: 1.0,
        cpu_ms: 17.0,
        latency_ms: 40.0,
        quality: 0.9,
    };
    let mut costs = ObservedCostStore {
        min_samples: 1,
        ..ObservedCostStore::default()
    };
    costs.record(&ExecutionReceipt::finalize_with_model(
        &schedule,
        ExecutorKind::CpuAffordance,
        None,
        observed,
        json!({}),
    ));

    let plan = OperationPlanner::new(PlannerConfig {
        observed_costs: Some(costs),
        ..PlannerConfig::default()
    })
    .plan(vec![schedule]);
    let step = &plan.steps[0];
    if temporal::ARIES_AVAILABLE {
        assert_eq!(step.ledger_entry.cost_source, CostSource::Observed);
        assert_eq!(
            step.selected.cost,
            CostEstimate {
                cpu_ms: 17.0,
                latency_ms: 40.0,
                ..CostEstimate::default()
            }
        );
        assert!(step.blocked.is_some());
    } else {
        assert_eq!(step.ledger_entry.cost_source, CostSource::StaticDefault);
        assert_eq!(step.selected.cost, CostEstimate::default());
        assert_eq!(step.operation.candidates[0].cost, CostEstimate::default());
    }
}

#[test]
fn caller_selected_arms_and_legacy_cache_cannot_replace_aries() {
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let config = PlannerConfig::default();
    for bound in [false, true] {
        let mut schedule = operation(problem());
        schedule.candidates = vec![PhysicalCandidate::model(
            ExecutorKind::CheapModel,
            "wrong-backend",
            CostEstimate {
                quality: 1.0,
                ..CostEstimate::default()
            },
        )];
        let mut operations = Vec::new();
        if bound {
            let mut selector = Operation::new("select", OperationKind::PredicateFilter);
            selector.input_key = json!({
                "rows":[{"allowed":1,"template":"temporal"}],
                "predicate":{"op":"==","value":1,"field":"/allowed"}
            });
            operations.push(selector);
            schedule.input_key["template"] = json!({"$from":"select","path":"/kept/0/template"});
        }
        let mut cache = InMemoryComputationCache::default();
        cache.put(
            &schedule,
            config.graph_version,
            json!({"status":"fake-cache"}),
            json!({}),
        );
        let planner = OperationPlanner::new(config.clone()).with_cache(cache);
        operations.push(schedule);
        let run = execute_operations_with_planner(operations.clone(), None, &planner, &registry);
        let ExecutionOutcome::Complete(resumable) =
            execute_until_synthesis_with(operations, None, config.clone(), &registry, &planner)
        else {
            panic!("temporal runtime should produce a receipt");
        };
        for run in [run, resumable] {
            let output = &run.receipts.last().unwrap().output;
            assert_eq!(output["backend"]["id"], "aries");
            assert_eq!(
                output["status"],
                if temporal::ARIES_AVAILABLE {
                    "optimal"
                } else {
                    "unavailable"
                }
            );
        }
    }
}

#[test]
fn missing_profile_remains_typed_under_a_strict_quality_policy() {
    let mut schedule = operation(problem());
    schedule.quality_policy = Some(QualityPolicy::Require {
        metric: OperatorName::new("observed_accuracy").unwrap(),
        minimum: UnitInterval::try_from(0.5).unwrap(),
    });
    let run = execute_operations(vec![schedule], None, PlannerConfig::default());
    let output = &run.receipts[0].output;
    if temporal::ARIES_AVAILABLE {
        assert_eq!(output["blocked"]["metric"], "observed_accuracy");
    } else {
        assert_eq!(output["status"], "unavailable");
    }
}

#[cfg(feature = "aries")]
#[test]
fn unsupported_inputs_and_unknown_have_distinct_public_outcomes() {
    use compute_offload::executors::cp::{ConstraintOptimizeExecutor, PumpkinBackend};
    use compute_offload::executors::{execute_operations_with_registry, ExecutorRegistry};

    let mut unsupported = problem();
    unsupported["objective"] = json!("combined_cost");
    let refused = receipt(unsupported);
    assert_eq!(refused.output["status"], "invalid");
    assert_eq!(
        refused.output["solver_fidelity"]["termination"],
        json!({"kind": "not_run", "reason": "admission_refused"})
    );
    let mut unsupported = problem();
    unsupported["tasks"][0]["alternative_implementations"] = json!(["ignored"]);
    assert_eq!(receipt(unsupported).output["status"], "invalid");

    let mut oversize = problem();
    oversize["horizon"] = json!(temporal::LIMITS.max_integer + 1);
    let refused = receipt(oversize);
    assert_eq!(refused.output["status"], "invalid");
    assert_eq!(refused.output["error"]["field"], "horizon");
    let mut impossible = problem();
    impossible["tasks"][1]["eligible_agents"] = json!([]);
    let infeasible = receipt(impossible);
    assert_eq!(infeasible.output["status"], "infeasible");
    assert_eq!(infeasible.output["solution"], json!({}));
    // A proved infeasible verdict is an answer: nothing is available and no
    // objective is bracketed, which is not the same as an unfinished search.
    assert_eq!(
        infeasible.output["solver_fidelity"]["solution_availability"],
        "proven_none"
    );
    assert_eq!(
        infeasible.output["solver_fidelity"]["gap"],
        json!({"state": "not_applicable"})
    );
    assert!(infeasible.output["proof"].is_null());

    // A zero allowance stops this search before it can conclude anything, which
    // the legacy word alone could not distinguish from an engine that declined.
    let mut registry = ExecutorRegistry::new();
    registry.register(Box::new(ConstraintOptimizeExecutor::with_backend(
        PumpkinBackend::with_time_limit_ms(0),
    )));
    let run = execute_operations_with_registry(
        vec![operation(problem())],
        None,
        PlannerConfig::default(),
        &registry,
    );
    let stopped = &run.receipts[0];
    assert_eq!(stopped.output["status"], "unknown");
    assert_eq!(stopped.output["solution"], json!({}));
    assert!(stopped.output["objective"].is_null());
    assert_eq!(
        stopped.output["solver_fidelity"]["termination"],
        json!({"kind": "limit_reached", "limit": {"kind": "time_ms", "value": 0}})
    );
    assert_eq!(
        stopped.output["solver_fidelity"]["solution_availability"],
        "undetermined"
    );
    assert_eq!(
        stopped.output["solver_fidelity"]["gap"],
        json!({"state": "not_applicable"})
    );
    assert_eq!(stopped.evidence.first(), Some(&EvidenceClass::Unresolved));
}

/// The two `ConstraintOptimize` arms publish the same projection axes through
/// the same public front door, and each axis that differs says what that
/// pinned backend offers rather than what the other one does.
#[cfg(feature = "aries")]
#[test]
fn both_solver_arms_publish_one_fidelity_projection() {
    use compute_offload::executors::cp::{ConstraintOptimizeInput, PackItem, PackProblem};

    let mut pack = Operation::new("pack", OperationKind::ConstraintOptimize);
    pack.input_key = serde_json::to_value(ConstraintOptimizeInput::Pack(PackProblem {
        items: vec![PackItem {
            id: "a".into(),
            cost: 1,
            value_scaled: 2_000,
            pinned: false,
            excludes: vec![],
        }],
        budget: 1,
    }))
    .unwrap();
    let pack = execute_operations(vec![pack], None, PlannerConfig::default()).receipts[0].clone();
    let temporal = receipt(problem());
    assert_eq!(pack.output["status"], "optimal");
    assert_eq!(temporal.output["status"], "optimal");

    // One shared shape, pinned as the wire object itself: neither arm may drop
    // an axis, invent a private one, or spell an absent number `null`. Where the
    // two differ is what each pinned backend actually offers, not a labelling
    // choice: Pumpkin reads per-constraint residuals off the solution and logs a
    // DRCP artifact whose contents are never checked, while Aries re-validates
    // its incumbent and supplies neither.
    assert_eq!(
        pack.output["solver_fidelity"],
        json!({
            "termination": {"kind": "optimal"},
            "solution_availability": "available",
            "gap": {"state": "exact", "absolute": 0, "unit": "value_scaled"},
            "residuals": "recorded",
            "certificate": "stored_unchecked",
        })
    );
    assert_eq!(
        temporal.output["solver_fidelity"],
        json!({
            "termination": {"kind": "optimal"},
            "solution_availability": "available",
            "gap": {"state": "exact", "absolute": 0, "unit": "relative_time"},
            "residuals": "validation_only",
            "certificate": "absent",
        })
    );

    // A stored artifact is retrievable and identity-verified, and a missing one
    // is stated as missing rather than inferred from the status word.
    assert!(pack.output["proof"]["content_ref"].is_string());
    assert!(temporal.output["proof"].is_null());
    assert_eq!(
        temporal.output["constraint_slack"]["mathematical_proof_checked"],
        false
    );
}
