//! Aries-specific lowering and search boundary.

use std::time::{Duration, Instant};

use aries_solver::lang::constraints::{Cumulative, Pulse};
use aries_solver::prelude::*;

use super::*;

type Choices<'a> = Vec<BTreeMap<&'a str, Lit>>;

struct SolverModel<'a> {
    model: Model,
    makespan: Var,
    starts: Vec<Var>,
    choices: Choices<'a>,
}

const fn int(value: u64) -> IntCst {
    // Domain admission uses the fixed conservative bound even when linked
    // downstream with a wider Aries integer domain.
    value as IntCst
}

pub(super) fn solve(
    problem: &TemporalProblem,
    domain: &Domain<'_>,
    time_limit_ms: u64,
) -> Result<CpOutcome, CpError> {
    let deadline = Instant::now() + Duration::from_millis(time_limit_ms);
    if time_limit_ms == 0 {
        return finish(
            problem,
            domain,
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs { value: 0 },
            },
            None,
            0,
            time_limit_ms,
        );
    }
    let SolverModel {
        model,
        makespan,
        starts,
        choices,
    } = lower(problem, domain);
    let mut solver = Solver::new(model);
    let mut best = None;
    let outcome = solver.minimize_with_callback(
        makespan,
        |objective, solution| best = Some((objective, solution.clone())),
        SearchLimit::Deadline(deadline),
    );
    let (termination, incumbent) = classify(outcome, best, time_limit_ms);
    let best = incumbent
        .map(|(objective, solution)| {
            decode_incumbent(
                problem,
                &starts,
                &choices,
                &termination,
                objective,
                &solution,
            )
        })
        .transpose()?;
    finish(
        problem,
        domain,
        termination,
        best,
        solver.stats.num_decisions,
        time_limit_ms,
    )
}

/// Classified from the result this revision actually reports, never from
/// whether an incumbent happens to exist: `Ok(Some)` arrives only after the
/// improvement assumption could not be satisfied, which is the backend's own
/// conclusion of optimality, and `Ok(None)` only after the search space was
/// exhausted. `Err` is the single interrupt this revision signals, and a
/// deadline is the only limit this adapter installs, so the stop reason is
/// known even when the incumbent is not.
fn classify<T, E>(
    outcome: Result<Option<T>, E>,
    best: Option<T>,
    time_limit_ms: u64,
) -> (SolverTermination, Option<T>) {
    match outcome {
        Ok(Some(solution)) => (SolverTermination::Optimal, Some(solution)),
        Ok(None) => (SolverTermination::Infeasible, None),
        Err(_) => (
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs {
                    value: time_limit_ms,
                },
            },
            best,
        ),
    }
}

/// Decodes an incumbent. The callback objective is an upper bound on an
/// incumbent's last task end; at optimality the bound must be exact.
fn decode_incumbent(
    problem: &TemporalProblem,
    starts: &[Var],
    choices: &Choices<'_>,
    termination: &SolverTermination,
    objective: IntCst,
    solution: &Solution,
) -> Result<(u64, Assignments), CpError> {
    let decoded = decode(problem, starts, choices, solution)?;
    if *termination == SolverTermination::Optimal
        && u64::try_from(objective).ok() != Some(decoded.0)
    {
        return Err(CpError::backend(
            "solution",
            "optimal objective does not match the assigned task ends",
        ));
    }
    Ok(decoded)
}

fn decode(
    problem: &TemporalProblem,
    starts: &[Var],
    choices: &Choices<'_>,
    solution: &Solution,
) -> Result<(u64, Assignments), CpError> {
    let assignments: Assignments = problem
        .tasks
        .iter()
        .enumerate()
        .map(|(index, task)| {
            let start = solution
                .eval(starts[index])
                .and_then(|value| u64::try_from(value).ok())
                .ok_or_else(|| CpError::backend("solution", "invalid task start"))?;
            let mut chosen = choices[index]
                .iter()
                .filter(|(_, literal)| solution.entails(**literal));
            let (agent, _) = chosen
                .next()
                .filter(|_| chosen.next().is_none())
                .ok_or_else(|| CpError::backend("solution", "expected one assigned agent"))?;
            let assignment = TemporalAssignment {
                agent_id: (*agent).to_string(),
                start,
                end: start + task.schedule.duration,
            };
            Ok((task.schedule.id.clone(), assignment))
        })
        .collect::<Result<_, _>>()?;
    let makespan = assignments
        .values()
        .map(|assignment| assignment.end)
        .max()
        .unwrap_or(0);
    Ok((makespan, assignments))
}

fn finish(
    problem: &TemporalProblem,
    domain: &Domain<'_>,
    termination: SolverTermination,
    best: Option<(u64, Assignments)>,
    work_units: u64,
    time_limit_ms: u64,
) -> Result<CpOutcome, CpError> {
    let candidate = best.is_some();
    let (objective, solution) = if let Some((makespan, assignments)) = best {
        domain
            .validate_solution(problem, &assignments, makespan)
            .map_err(|error| CpError::backend("solution", error.message))?;
        (
            Some(json!({"makespan":makespan})),
            json!({"tasks":assignments}),
        )
    } else {
        (None, json!({}))
    };
    let fidelity = temporal_fidelity(termination, candidate);
    // The legacy word stays what the projection derives from, so the digest
    // keeps covering the outcome a reader of `status` sees.
    let status = fidelity.status();
    let binding = crate::graph::stable_hash(json!({
        "problem":problem,
        "status":status,
        "objective":objective,
        "solution":solution,
        "backend_revision":ARIES_REVISION,
    }));
    Ok(CpOutcome {
        status,
        fidelity,
        template: "temporal".into(),
        constraint_slack: json!({
            "evidence_kind":"solver_result",
            "schedule_validation": objective.is_some().then_some("passed"),
            "optimality": (termination == SolverTermination::Optimal)
                .then_some("reported_by_solver"),
            "mathematical_proof_checked":false,
            "input_output_digest":binding,
            "backend_revision":ARIES_REVISION,
        }),
        objective,
        solution,
        proof: None,
        work_units,
        time_limit_ms,
    })
}

fn lower<'a>(problem: &'a TemporalProblem, domain: &Domain<'_>) -> SolverModel<'a> {
    let horizon = int(problem.horizon);
    let mut model = Model::new();
    let makespan = model.new_ivar(0, horizon, "makespan".to_string());
    let starts: Vec<_> = problem
        .tasks
        .iter()
        .map(|t| model.new_ivar(0, horizon, format!("start:{}", t.schedule.id)))
        .collect();
    // One presence literal per eligible task/agent pair couples assignment to
    // that agent's calendar and cumulative occupancy in the SAME solver.
    let mut choices = Vec::new();
    for (i, t) in problem.tasks.iter().enumerate() {
        post_task_timing(&mut model, problem, domain, &starts, i, makespan);
        choices.push(post_agent_choice(&mut model, problem, domain, starts[i], t));
    }
    post_agent_capacities(&mut model, problem, &starts, &choices);
    post_resource_capacities(&mut model, problem, &starts);
    post_disjunctive_groups(&mut model, problem, &starts);
    SolverModel {
        model,
        makespan,
        starts,
        choices,
    }
}

/// Task `i` ends by the makespan, starts inside its declared window and at any
/// pinned start, and starts after each predecessor ends.
fn post_task_timing(
    model: &mut Model,
    problem: &TemporalProblem,
    domain: &Domain<'_>,
    starts: &[Var],
    i: usize,
    makespan: Var,
) {
    let t = &problem.tasks[i];
    let end = starts[i] + int(t.schedule.duration);
    model.enforce(leq(end, makespan));
    model.enforce(geq(starts[i], int(t.schedule.earliest_start)));
    if let Some(x) = t.schedule.latest_start {
        model.enforce(leq(starts[i], int(x)));
    }
    if let Some(x) = t.schedule.pinned_start {
        model.enforce(eq(starts[i], int(x)));
    }
    for dep in &t.schedule.precedences {
        let j = domain.tasks[dep.as_str()];
        model.enforce(leq(
            starts[j] + int(problem.tasks[j].schedule.duration),
            starts[i],
        ));
    }
}

/// Exactly one eligible agent takes the task, inside one of that agent's
/// windows, and a pinned agent is the one chosen. Returns the presence
/// literal of each eligible agent.
fn post_agent_choice<'a>(
    model: &mut Model,
    problem: &TemporalProblem,
    domain: &Domain<'_>,
    start: Var,
    t: &'a TemporalTask,
) -> BTreeMap<&'a str, Lit> {
    let end = start + int(t.schedule.duration);
    let mut row = BTreeMap::new();
    for id in t.eligible_agents.iter().collect::<BTreeSet<_>>() {
        let present = model
            .new_ivar(0, 1, format!("assign:{}:{id}", t.schedule.id))
            .geq(1);
        let a = &problem.agents[domain.agents[id.as_str()]];
        let windows: Vec<_> = a
            .availability
            .iter()
            .map(|w| {
                and([
                    geq(start, w.start as IntCst).reified(&mut *model),
                    leq(end, w.end as IntCst).reified(&mut *model),
                ])
                .reified(&mut *model)
            })
            .collect();
        model.enforce_if(present, or(windows));
        if t.pinned_agent.as_ref() == Some(id) {
            model.enforce(present);
        }
        row.insert(id.as_str(), present);
    }
    let literals: Vec<_> = row.values().copied().collect();
    model.enforce(or(literals.clone()));
    for j in 0..literals.len() {
        for k in j + 1..literals.len() {
            model.enforce(or([!literals[j], !literals[k]]));
        }
    }
    row
}

/// Each agent's capacity bounds the demand of the tasks assigned to it.
fn post_agent_capacities(
    model: &mut Model,
    problem: &TemporalProblem,
    starts: &[Var],
    choices: &Choices<'_>,
) {
    for a in &problem.agents {
        let mut pulses = Vec::new();
        for (i, t) in problem.tasks.iter().enumerate() {
            if let Some(&present) = choices[i].get(a.id.as_str()) {
                pulses.push(Pulse {
                    present,
                    start: starts[i].into(),
                    end: starts[i] + int(t.schedule.duration),
                    consumption: int(t.schedule.demand),
                });
            }
        }
        model.enforce(Cumulative::new(int(a.capacity), pulses));
    }
}

/// Each shared resource's capacity bounds the positive demands on it.
fn post_resource_capacities(model: &mut Model, problem: &TemporalProblem, starts: &[Var]) {
    for (resource, capacity) in &problem.resources {
        let mut pulses = Vec::new();
        for (i, t) in problem.tasks.iter().enumerate() {
            if let Some(&n) = t.resources.get(resource) {
                if n > 0 {
                    pulses.push(Pulse {
                        present: Lit::TRUE,
                        start: starts[i].into(),
                        end: starts[i] + int(t.schedule.duration),
                        consumption: int(n),
                    });
                }
            }
        }
        model.enforce(Cumulative::new(int(*capacity), pulses));
    }
}

/// Tasks sharing a disjunctive group never overlap.
fn post_disjunctive_groups(model: &mut Model, problem: &TemporalProblem, starts: &[Var]) {
    let groups: BTreeSet<_> = problem
        .tasks
        .iter()
        .filter_map(|t| t.schedule.disjunctive_group.clone())
        .collect();
    for group in groups {
        let pulses = problem
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.schedule.disjunctive_group.as_ref() == Some(&group))
            .map(|(i, t)| Pulse {
                present: Lit::TRUE,
                start: starts[i].into(),
                end: starts[i] + t.schedule.duration as IntCst,
                consumption: 1,
            })
            .collect();
        model.enforce(Cumulative::new(1, pulses));
    }
}

#[cfg(test)]
mod tests {
    use super::super::solve;
    use super::*;
    fn task(id: &str, eligible: &[&str]) -> TemporalTask {
        TemporalTask {
            schedule: ScheduleTask {
                id: id.into(),
                duration: 3,
                demand: 1,
                earliest_start: 0,
                latest_start: None,
                pinned_start: None,
                precedences: vec![],
                disjunctive_group: None,
            },
            eligible_agents: eligible.iter().map(|s| s.to_string()).collect(),
            pinned_agent: None,
            resources: BTreeMap::new(),
        }
    }
    fn problem() -> TemporalProblem {
        TemporalProblem {
            tasks: vec![task("a", &["head"]), task("b", &["head"])],
            agents: vec![TemporalAgent {
                id: "head".into(),
                capacity: 1,
                availability: vec![TimeWindow { start: 2, end: 8 }],
            }],
            resources: BTreeMap::new(),
            horizon: 10,
        }
    }
    #[test]
    fn joint_assignment_respects_agent_calendar_and_capacity() {
        let outcome = solve(&problem(), 5000).unwrap();
        assert_eq!(outcome.status, CpStatus::Optimal);
        assert_eq!(outcome.objective, Some(json!({"makespan":8})));
        let a = &outcome.solution["tasks"]["a"];
        let b = &outcome.solution["tasks"]["b"];
        assert!(
            a["end"].as_u64().unwrap() <= b["start"].as_u64().unwrap()
                || b["end"].as_u64().unwrap() <= a["start"].as_u64().unwrap()
        );
        assert!(outcome.proof.is_none());
        assert_eq!(
            outcome.constraint_slack["mathematical_proof_checked"],
            false
        );
        // A real reported optimum carries the exact zero gap, in this arm's own
        // unit, alongside the certificate and residual this backend cannot
        // supply.
        assert_eq!(outcome.fidelity.termination, SolverTermination::Optimal);
        assert_eq!(
            outcome.fidelity.solution_availability,
            SolutionAvailability::Available
        );
        assert_eq!(
            outcome.fidelity.gap,
            GapReport::Exact {
                absolute: 0,
                unit: ObjectiveUnit::RelativeTime,
            }
        );
        assert_eq!(outcome.fidelity.residuals, ResidualReport::ValidationOnly);
        assert_eq!(outcome.fidelity.certificate, CertificateReport::Absent);
    }
    #[test]
    fn feasible_incumbent_uses_assigned_end_when_callback_objective_has_slack() {
        let problem = problem();
        let domain = Domain::validate(&problem).unwrap();
        let SolverModel {
            mut model,
            makespan,
            starts,
            choices,
        } = lower(&problem, &domain);
        model.enforce(eq(makespan, int(problem.horizon)));
        let mut solver = Solver::new(model);
        let mut best = None;
        solver
            .minimize_with_callback(
                makespan,
                |objective, solution| best = Some((objective, solution.clone())),
                SearchLimit::None,
            )
            .unwrap();
        let (objective, solution) = best.unwrap();
        assert_eq!(objective, 10);
        let best = decode(&problem, &starts, &choices, &solution).unwrap();
        let result = finish(
            &problem,
            &domain,
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs { value: 1 },
            },
            Some(best),
            0,
            1,
        )
        .unwrap();
        assert_eq!(result.status, CpStatus::Feasible);
        assert_eq!(result.objective, Some(json!({"makespan":8})));
        // An incumbent carries one side of the bracket only, so the search that
        // was cut short reports no gap rather than a gap against itself.
        assert_eq!(result.fidelity.gap, GapReport::Unbracketed);
        assert_eq!(
            result.fidelity.solution_availability,
            SolutionAvailability::Available
        );
        // Only a reported optimum must carry an objective equal to the
        // assigned task ends.
        let decoded = |termination: &SolverTermination, objective| {
            decode_incumbent(
                &problem,
                &starts,
                &choices,
                termination,
                objective,
                &solution,
            )
            .map(|(makespan, _)| makespan)
            .map_err(|error| format!("{}: {}", error.field, error.message))
        };
        let limited = SolverTermination::LimitReached {
            limit: SolverLimit::TimeMs { value: 1 },
        };
        assert_eq!(decoded(&limited, objective), Ok(8));
        assert_eq!(decoded(&SolverTermination::Optimal, 8), Ok(8));
        assert_eq!(
            decoded(&SolverTermination::Optimal, objective),
            Err("solution: optimal objective does not match the assigned task ends".to_string())
        );
    }

    #[test]
    fn a_task_must_end_inside_the_window_of_its_agent() {
        let mut p = problem();
        p.tasks.truncate(1);
        p.tasks[0].schedule.earliest_start = 2;
        p.agents[0].availability = vec![TimeWindow { start: 0, end: 4 }];
        assert_eq!(solve(&p, 5000).unwrap().status, CpStatus::Infeasible);
        p.agents[0].availability[0].end = 5;
        assert_eq!(
            solve(&p, 5000).unwrap().objective,
            Some(json!({"makespan":5}))
        );
    }

    #[test]
    fn aggregate_capacity_cannot_hide_ineligible_assignment() {
        let mut p = problem();
        p.tasks[1].eligible_agents.clear();
        let outcome = solve(&p, 5000).unwrap();
        assert_eq!(outcome.status, CpStatus::Infeasible);
        // A proved absence of any schedule is neither an unfinished search nor
        // a missing backend, and Aries concludes nothing on disk for it.
        assert_eq!(outcome.fidelity.termination, SolverTermination::Infeasible);
        assert_eq!(
            outcome.fidelity.solution_availability,
            SolutionAvailability::ProvenNone
        );
        assert_eq!(outcome.fidelity.gap, GapReport::NotApplicable);
        assert!(outcome.proof.is_none());
        assert!(outcome.objective.is_none());
    }
    #[test]
    fn resources_exclusivity_and_replanning_bind_to_current_inputs() {
        let mut p = problem();
        p.agents[0].capacity = 2;
        p.resources.insert("gpu".into(), 1);
        for t in &mut p.tasks {
            t.resources.insert("gpu".into(), 1);
        }
        let initial = solve(&p, 5000).unwrap();
        assert_eq!(initial.objective, Some(json!({"makespan":8})));
        p.resources.insert("gpu".into(), 2);
        let parallel = solve(&p, 5000).unwrap();
        assert_eq!(parallel.objective, Some(json!({"makespan":5})));
        assert_ne!(
            initial.constraint_slack["input_output_digest"],
            parallel.constraint_slack["input_output_digest"]
        );
        for t in &mut p.tasks {
            t.schedule.disjunctive_group = Some("workspace".into());
        }
        assert_eq!(
            solve(&p, 5000).unwrap().objective,
            Some(json!({"makespan":8}))
        );
    }
    #[test]
    fn pinned_tasks_dependencies_and_unknown_resources_are_enforced() {
        let mut p = problem();
        p.tasks[0].schedule.pinned_start = Some(5);
        p.tasks[1].schedule.precedences = vec!["a".into()];
        assert_eq!(solve(&p, 5000).unwrap().status, CpStatus::Infeasible);
        p.tasks[0].resources.insert("unknown".into(), 1);
        assert_eq!(solve(&p, 5000).unwrap_err().field, "resources");
    }
    #[test]
    fn bounded_small_schedules_match_exhaustive_oracle() {
        // An independent exhaustive oracle over all start pairs, not a mock solver.
        for capacity in 1..=2 {
            for first_duration in 1..=3 {
                for second_duration in 1..=3 {
                    let mut p = problem();
                    p.agents[0].capacity = capacity;
                    p.agents[0].availability = vec![TimeWindow { start: 0, end: 6 }];
                    p.horizon = 6;
                    p.tasks[0].schedule.duration = first_duration;
                    p.tasks[1].schedule.duration = second_duration;
                    let mut expected = None;
                    for a in 0..=6 - first_duration {
                        for b in 0..=6 - second_duration {
                            if capacity == 1 && a < b + second_duration && b < a + first_duration {
                                continue;
                            }
                            let end = (a + first_duration).max(b + second_duration);
                            expected = Some(expected.map_or(end, |old: u64| old.min(end)));
                        }
                    }
                    let actual = solve(&p, 5000).unwrap();
                    assert_eq!(actual.status, CpStatus::Optimal);
                    assert_eq!(actual.objective, expected.map(|n| json!({"makespan":n})));
                    // Every reported optimum is its own exact bracket, so the
                    // zero gap is a fact of the verdict rather than a
                    // tolerance.
                    assert_eq!(
                        actual.fidelity.gap,
                        GapReport::Exact {
                            absolute: 0,
                            unit: ObjectiveUnit::RelativeTime,
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn each_search_result_has_its_own_termination() {
        assert_eq!(
            classify::<u8, ()>(Ok(Some(1)), Some(2), 9),
            (SolverTermination::Optimal, Some(1))
        );
        assert_eq!(
            classify::<u8, ()>(Ok(None), Some(2), 9),
            (SolverTermination::Infeasible, None)
        );
        assert_eq!(
            classify::<u8, ()>(Err(()), Some(2), 9),
            (
                SolverTermination::LimitReached {
                    limit: SolverLimit::TimeMs { value: 9 }
                },
                Some(2)
            )
        );
    }
}
