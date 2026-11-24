//! Read-only scheduling shadow (CO-MIG-03, T18).
//!
//! During cutover the host runs its active (embedded) scheduler and the
//! standalone one over the same `TemporalProblem`. Solving is pure, so neither
//! run dispatches anything; the host only admits the active side's schedule.
//! `shadow::compare` then reads both serialized receipts, re-validates each
//! schedule against the problem without using either solver, and says whether
//! they agree. Two different assignments with the same makespan are both
//! correct answers to a makespan problem, so they agree; a schedule that fails
//! independent validation never does, whatever its receipt claims.
//!
//! The receipts are written out here in their wire shape so the comparison is
//! exercised without Aries. One opt-in case at the end compares two real runs.

use compute_offload::executors::temporal::shadow::{self, Divergence, Side, Verdict};
use compute_offload::executors::temporal::{CpErrorCode, TemporalProblem};
use serde_json::{json, Value};

/// Two independent unit tasks and two agents with room for both at once, so
/// either agent may take either task and the optimum makespan is 2.
fn problem() -> TemporalProblem {
    serde_json::from_value(json!({
        "tasks": [
            {"id": "a", "duration": 2, "demand": 1, "earliest_start": 0,
             "precedences": [], "eligible_agents": ["x", "y"]},
            {"id": "b", "duration": 2, "demand": 1, "earliest_start": 0,
             "precedences": [], "eligible_agents": ["x", "y"]},
        ],
        "agents": [
            {"id": "x", "capacity": 1, "availability": [{"start": 0, "end": 8}]},
            {"id": "y", "capacity": 1, "availability": [{"start": 0, "end": 8}]},
        ],
        "horizon": 8,
    }))
    .expect("the fixture is a temporal problem")
}

fn interval(agent: &str, start: u64) -> Value {
    json!({"agent_id": agent, "start": start, "end": start + 2})
}

/// A serialized receipt as either pin emits it: a status word, the makespan
/// objective, and the schedule under `solution` (or under `incumbent` when a
/// limit stopped the search with a validated candidate).
fn receipt(status: &str, makespan: Option<u64>, tasks: Value, latency_ms: f64) -> Value {
    let (solution, incumbent) = if status == "feasible" {
        (json!({}), json!({"tasks": tasks}))
    } else if tasks.is_null() {
        (json!({}), Value::Null)
    } else {
        (json!({"tasks": tasks}), Value::Null)
    };
    json!({
        "operation_id": "plan-aries-joint",
        "kind": "constraint_optimize",
        "cost": {"latency_ms": latency_ms},
        "output": {
            "template": "temporal",
            "backend": {"id": "aries"},
            "status": status,
            "objective": makespan.map(|value| json!({"makespan": value})),
            "solution": solution,
            "incumbent": incumbent,
        },
    })
}

fn parallel(first: &str, second: &str) -> Value {
    json!({"a": interval(first, 0), "b": interval(second, 0)})
}

#[test]
fn different_assignments_with_the_same_valid_makespan_agree() {
    let primary = receipt("optimal", Some(2), parallel("x", "y"), 4.0);
    let standalone = receipt("optimal", Some(2), parallel("y", "x"), 9.5);

    let report = shadow::compare(&problem(), &primary, &standalone);

    assert_eq!(
        report.verdict,
        Verdict::Agree {
            identical_assignments: Some(false)
        }
    );
    assert_eq!(report.primary.makespan, Some(2));
    assert_eq!(report.shadow.makespan, Some(2));
    // Latency is observed for both sides and is never itself a divergence.
    assert_eq!(report.primary.latency_ms, Some(4.0));
    assert_eq!(report.shadow.latency_ms, Some(9.5));
}

#[test]
fn identical_schedules_are_reported_as_identical() {
    let side = receipt("optimal", Some(2), parallel("x", "y"), 1.0);

    let report = shadow::compare(&problem(), &side, &side);

    assert_eq!(
        report.verdict,
        Verdict::Agree {
            identical_assignments: Some(true)
        }
    );
}

#[test]
fn a_longer_valid_schedule_is_a_makespan_divergence() {
    let primary = receipt("optimal", Some(2), parallel("x", "y"), 1.0);
    // Valid, but serial on one agent: makespan 4 rather than 2.
    let serial = json!({"a": interval("x", 0), "b": interval("x", 2)});
    let standalone = receipt("feasible", Some(4), serial, 1.0);

    let report = shadow::compare(&problem(), &primary, &standalone);

    let Verdict::Diverge { divergences } = report.verdict else {
        panic!("a longer schedule must diverge: {report:?}");
    };
    assert!(divergences.contains(&Divergence::Status {
        primary: "optimal".into(),
        shadow: "feasible".into(),
    }));
    assert!(divergences.contains(&Divergence::Makespan {
        primary: 2,
        shadow: 4
    }));
}

#[test]
fn a_schedule_that_fails_independent_validation_never_agrees() {
    let primary = receipt("optimal", Some(2), parallel("x", "y"), 1.0);
    // Both tasks on one unit-capacity agent at once: the receipt claims the
    // same optimum, and the claim is rejected by the validator, not trusted.
    let overloaded = receipt("optimal", Some(2), parallel("x", "x"), 1.0);

    let report = shadow::compare(&problem(), &primary, &overloaded);

    let Verdict::Diverge { divergences } = &report.verdict else {
        panic!("an overloaded schedule must diverge: {report:?}");
    };
    assert_eq!(divergences.len(), 1, "{divergences:?}");
    let Divergence::Invalid { side, error } = &divergences[0] else {
        panic!("expected an invalid shadow schedule: {divergences:?}");
    };
    assert_eq!(*side, Side::Shadow);
    assert_eq!(error.code, CpErrorCode::InvalidInput);
}

#[test]
fn a_stated_makespan_that_the_intervals_contradict_is_invalid() {
    let primary = receipt("optimal", Some(2), parallel("x", "y"), 1.0);
    let understated = receipt("optimal", Some(1), parallel("y", "x"), 1.0);

    let report = shadow::compare(&problem(), &understated, &primary);

    let Verdict::Diverge { divergences } = &report.verdict else {
        panic!("an understated makespan must diverge: {report:?}");
    };
    assert!(divergences.iter().any(|d| matches!(
        d,
        Divergence::Invalid {
            side: Side::Primary,
            ..
        }
    )));
}

#[test]
fn an_unresolved_side_cannot_establish_agreement_or_divergence() {
    let primary = receipt("optimal", Some(2), parallel("x", "y"), 1.0);
    let unresolved = receipt("unknown", None, Value::Null, 1.0);

    let report = shadow::compare(&problem(), &primary, &unresolved);

    assert_eq!(report.shadow.makespan, None);
    assert_eq!(report.verdict, Verdict::Inconclusive);
}

#[test]
fn a_timeout_and_an_adapter_failure_remain_distinct_and_inconclusive() {
    let mut timeout = receipt("unknown", None, Value::Null, 1.0);
    let mut failure = timeout.clone();
    let timed_out = json!({"kind": "limit_reached", "limit": {"kind": "time_ms", "value": 0}});
    let failed = json!({"kind": "adapter_failed"});
    let projection = |termination: &Value| {
        json!({
            "termination": termination,
            "solution_availability": "undetermined",
            "gap": {"state": "not_applicable"},
            "residuals": "not_applicable",
            "certificate": "absent"
        })
    };
    timeout["output"]["solver_fidelity"] = projection(&timed_out);
    failure["output"]["solver_fidelity"] = projection(&failed);
    failure["output"]["error"] = json!({"code": "backend_failure"});

    let report = serde_json::to_value(shadow::compare(&problem(), &timeout, &failure)).unwrap();

    assert_eq!(report["verdict"]["verdict"], "inconclusive");
    assert_eq!(report["primary"]["termination"], timed_out);
    assert_eq!(report["shadow"]["termination"], failed);
}

#[test]
fn an_embedded_aries_error_without_a_template_is_inconclusive() {
    let embedded_error = json!({
        "operation_id": "plan-aries-joint",
        "kind": "constraint_optimize",
        "output": {
            "backend": {"id": "aries"},
            "status": "invalid",
            "objective": null,
            "solution": {},
            "error": {"code": "backend_failure"}
        }
    });

    let report = shadow::compare(&problem(), &embedded_error, &embedded_error);
    let report = serde_json::to_value(report).unwrap();

    assert_eq!(report["verdict"]["verdict"], "inconclusive");
    assert_eq!(report["primary"]["termination"]["kind"], "adapter_failed");
}

#[test]
fn legacy_solution_and_current_incumbent_are_comparable() {
    let current = receipt("feasible", Some(2), parallel("x", "y"), 1.0);
    let mut legacy = current.clone();
    legacy["output"]["solution"] = legacy["output"]["incumbent"].take();

    let report = shadow::compare(&problem(), &legacy, &current);

    assert_eq!(
        report.verdict,
        Verdict::Agree {
            identical_assignments: Some(true)
        }
    );
}

#[test]
fn two_infeasible_verdicts_agree_without_a_schedule_to_check() {
    let none = receipt("infeasible", None, Value::Null, 1.0);

    let report = shadow::compare(&problem(), &none, &none);

    assert_eq!(
        report.verdict,
        Verdict::Agree {
            identical_assignments: None
        }
    );
}

#[test]
fn a_receipt_that_is_not_a_schedule_receipt_is_malformed_not_a_verdict() {
    let primary = receipt("optimal", Some(2), parallel("x", "y"), 1.0);
    let mut no_status = primary.clone();
    no_status["output"]["status"] = Value::Null;
    let mut no_rows = primary.clone();
    no_rows["output"]["solution"]["tasks"] = json!("x");
    let mut wrong_kind = primary.clone();
    wrong_kind["kind"] = json!("constraint_check");
    let mut unknown_word = primary.clone();
    unknown_word["output"]["status"] = json!("ok");
    let mut contradictory_payload = primary.clone();
    contradictory_payload["output"]["status"] = json!("infeasible");
    let mut two_candidates = receipt("feasible", Some(2), parallel("x", "y"), 1.0);
    two_candidates["output"]["solution"] = json!({"tasks": parallel("y", "x")});

    for broken in [
        no_status,
        no_rows,
        wrong_kind,
        unknown_word,
        contradictory_payload,
        two_candidates,
    ] {
        let report = shadow::compare(&problem(), &primary, &broken);
        let Verdict::Diverge { divergences } = &report.verdict else {
            panic!("a malformed receipt must diverge: {report:?}");
        };
        assert!(
            divergences.iter().any(|d| matches!(
                d,
                Divergence::Malformed {
                    side: Side::Shadow,
                    ..
                }
            )),
            "{divergences:?}"
        );
    }
}

#[test]
fn status_only_json_and_an_infeasible_pack_cannot_agree() {
    let junk = json!({"output": {"status": "ok"}});
    let temporal = receipt("infeasible", None, Value::Null, 1.0);
    let mut pack = temporal.clone();
    pack["output"]["template"] = json!("pack");

    for (primary, candidate) in [(&junk, &junk), (&temporal, &pack)] {
        let report = shadow::compare(&problem(), primary, candidate);
        assert!(
            matches!(&report.verdict, Verdict::Diverge { divergences }
                if divergences.iter().any(|d| matches!(d, Divergence::Malformed { side: Side::Shadow, .. }))),
            "{report:?}"
        );
    }
}

/// Two real Aries runs of the same problem through the public executor entry
/// point compare as agreeing, whatever assignment each chose.
#[cfg(feature = "aries")]
#[test]
fn two_real_runs_of_one_problem_agree() {
    use compute_offload::executors::execute_operations;
    use compute_offload::{Operation, OperationKind, PlannerConfig};

    let run = || {
        let mut operation = Operation::new("shadow", OperationKind::ConstraintOptimize);
        let mut input = serde_json::to_value(problem()).expect("the problem serializes");
        input["template"] = json!("temporal");
        operation.input_key = input;
        let receipts = execute_operations(vec![operation], None, PlannerConfig::default()).receipts;
        serde_json::to_value(&receipts[0]).expect("the receipt serializes")
    };

    let report = shadow::compare(&problem(), &run(), &run());

    assert!(
        matches!(report.verdict, Verdict::Agree { .. }),
        "{report:?}"
    );
    assert_eq!(report.primary.makespan, Some(2));
}
