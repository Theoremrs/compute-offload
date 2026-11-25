//! Joint temporal scheduling and assignment through the pinned Aries solver.

use std::collections::BTreeMap;
#[cfg(feature = "aries")]
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use super::constraint::{
    CertificateReport, CpError, CpErrorCode, CpOutcome, CpStatus, GapReport, NotRunReason,
    ObjectiveUnit, ResidualReport, ScheduleTask, SolutionAvailability, SolverFidelity, SolverLimit,
    SolverTermination,
};
use super::ExecutionReceipt;
use crate::contracts::EvidenceClass;
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

#[cfg(feature = "aries")]
mod native;
pub mod shadow;

pub const ARIES_REVISION: &str = "fd5d0d41f66f12060156edcbb224b6c9f4d37176";
pub const ARIES_AVAILABLE: bool = cfg!(feature = "aries");

/// The adapter checks its own portable bounds before constructing the model.
pub const LIMITS: TemporalLimits = TemporalLimits {
    time_limit_ms: 600_000,
    max_integer: i32::MAX as u64 / 12,
    max_tasks: 128,
    max_agents: 32,
    max_resources: 32,
    max_windows_per_agent: 32,
    max_model_terms: 65_536,
};

#[derive(Clone, Copy, Debug, Serialize)]
pub struct TemporalLimits {
    pub time_limit_ms: u64,
    pub max_integer: u64,
    pub max_tasks: usize,
    pub max_agents: usize,
    pub max_resources: usize,
    pub max_windows_per_agent: usize,
    /// Budget for pairwise cumulative and assignment terms and calendar terms.
    pub max_model_terms: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TemporalProblem {
    pub tasks: Vec<TemporalTask>,
    pub agents: Vec<TemporalAgent>,
    #[serde(default)]
    pub resources: BTreeMap<String, u64>,
    /// Explicit finite solve horizon, in the same relative units as durations.
    pub horizon: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TemporalTask {
    #[serde(flatten)]
    pub schedule: ScheduleTask,
    /// Explicit eligibility; an empty set admits no agent.
    pub eligible_agents: Vec<String>,
    #[serde(default)]
    pub pinned_agent: Option<String>,
    #[serde(default)]
    pub resources: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TemporalAgent {
    pub id: String,
    pub capacity: u64,
    /// Half-open availability windows. Empty means unavailable.
    pub availability: Vec<TimeWindow>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimeWindow {
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TemporalAssignment {
    pub agent_id: String,
    pub start: u64,
    pub end: u64,
}

type Assignments = BTreeMap<String, TemporalAssignment>;

/// Solve the declared makespan problem, retaining a validated incumbent on a
/// search timeout when one exists. The caller decides whether to admit it.
#[cfg(feature = "aries")]
pub fn solve(problem: &TemporalProblem, time_limit_ms: u64) -> Result<CpOutcome, CpError> {
    if time_limit_ms > LIMITS.time_limit_ms {
        return Err(CpError::invalid(
            "time_limit_ms",
            "exceeds Aries search limit",
        ));
    }
    let domain = Domain::validate(problem)?;
    domain.check_model_size(problem)?;
    native::solve(problem, &domain, time_limit_ms)
}

#[cfg(not(feature = "aries"))]
pub fn solve(_: &TemporalProblem, _: u64) -> Result<CpOutcome, CpError> {
    Err(unavailable())
}

/// Validate the supplied assignment against the problem without using Aries.
/// Verifies feasibility and the stated makespan, independent of optimality.
pub fn validate_schedule(
    problem: &TemporalProblem,
    assignments: &BTreeMap<String, TemporalAssignment>,
    makespan: u64,
) -> Result<(), CpError> {
    Domain::validate(problem)?.validate_solution(problem, assignments, makespan)
}

struct Domain<'a> {
    tasks: BTreeMap<&'a str, usize>,
    agents: BTreeMap<&'a str, usize>,
}

/// The problem's collection sizes and horizon are within the solver's limits.
fn check_problem_size(problem: &TemporalProblem) -> Result<(), CpError> {
    check_size(problem.tasks.len(), LIMITS.max_tasks, "tasks")?;
    check_size(problem.agents.len(), LIMITS.max_agents, "agents")?;
    check_size(problem.resources.len(), LIMITS.max_resources, "resources")?;
    check_value(problem.horizon, "horizon", false)
}

impl<'a> Domain<'a> {
    fn validate(problem: &'a TemporalProblem) -> Result<Self, CpError> {
        check_problem_size(problem)?;
        let tasks = index_unique(
            problem.tasks.iter().map(|t| t.schedule.id.as_str()),
            "tasks",
        )?;
        let agents = index_unique(problem.agents.iter().map(|a| a.id.as_str()), "agents")?;
        validate_agents(problem)?;
        validate_resources(problem)?;
        let domain = Self { tasks, agents };
        domain.validate_tasks(problem)?;
        Ok(domain)
    }

    fn validate_tasks(&self, problem: &TemporalProblem) -> Result<(), CpError> {
        let mut graph = petgraph::graphmap::DiGraphMap::<usize, ()>::new();
        for (index, task) in problem.tasks.iter().enumerate() {
            validate_task_values(task)?;
            self.validate_task_refs(task, problem)?;
            graph.add_node(index);
            for dep in &task.schedule.precedences {
                graph.add_edge(self.tasks[dep.as_str()], index, ());
            }
        }
        if petgraph::algo::is_cyclic_directed(&graph) {
            return Err(CpError::invalid("precedences", "dependency cycle"));
        }
        Ok(())
    }

    fn validate_task_refs(
        &self,
        task: &TemporalTask,
        problem: &TemporalProblem,
    ) -> Result<(), CpError> {
        if let Some(id) = task
            .eligible_agents
            .iter()
            .find(|id| !self.agents.contains_key(id.as_str()))
        {
            return Err(CpError::invalid(
                "eligible_agents",
                format!("unknown agent '{id}'"),
            ));
        }
        if task
            .pinned_agent
            .as_ref()
            .is_some_and(|id| !task.eligible_agents.contains(id))
        {
            return Err(CpError::invalid(
                "pinned_agent",
                "pinned agent is ineligible",
            ));
        }
        if let Some(dep) = task
            .schedule
            .precedences
            .iter()
            .find(|dep| !self.tasks.contains_key(dep.as_str()))
        {
            return Err(CpError::invalid(
                "precedences",
                format!("unknown task '{dep}'"),
            ));
        }
        validate_task_demands(task, problem)
    }

    #[cfg(feature = "aries")]
    fn check_model_size(&self, problem: &TemporalProblem) -> Result<(), CpError> {
        let mut agents = vec![0_usize; problem.agents.len()];
        let mut shared = BTreeMap::<&str, usize>::new();
        let mut groups = BTreeMap::<&str, usize>::new();
        let mut terms = 0;
        for task in &problem.tasks {
            let eligible: BTreeSet<_> = task.eligible_agents.iter().collect();
            terms += eligible.len().pow(2) + task.schedule.precedences.len();
            for id in eligible {
                let agent = self.agents[id.as_str()];
                agents[agent] += 1;
                terms += problem.agents[agent].availability.len() + 1;
            }
            for (name, amount) in &task.resources {
                if *amount > 0 {
                    *shared.entry(name).or_default() += 1;
                }
            }
            if let Some(group) = &task.schedule.disjunctive_group {
                *groups.entry(group).or_default() += 1;
            }
        }
        // Aries Cumulative lowers each pulse against every other pulse.
        terms += agents
            .into_iter()
            .chain(shared.into_values())
            .chain(groups.into_values())
            .map(|count| count.pow(2))
            .sum::<usize>();
        check_size(terms, LIMITS.max_model_terms, "model_terms")
    }

    fn validate_solution(
        &self,
        problem: &TemporalProblem,
        assignments: &Assignments,
        makespan: u64,
    ) -> Result<(), CpError> {
        if assignments.len() != self.tasks.len()
            || assignments
                .keys()
                .any(|id| !self.tasks.contains_key(id.as_str()))
        {
            return Err(invalid_solution("task identities do not match the problem"));
        }
        let mut observed_end = 0;
        let mut occupancy = Occupancy::default();
        for task in &problem.tasks {
            let interval = &assignments[&task.schedule.id];
            self.validate_interval(problem, task, interval, assignments)?;
            occupancy.add(task, interval);
            observed_end = observed_end.max(interval.end);
        }
        if makespan != observed_end {
            return Err(invalid_solution(
                "reported makespan does not match the intervals",
            ));
        }
        occupancy.check(problem)
    }

    fn validate_interval(
        &self,
        problem: &TemporalProblem,
        task: &TemporalTask,
        interval: &TemporalAssignment,
        assignments: &Assignments,
    ) -> Result<(), CpError> {
        let schedule = &task.schedule;
        validate_timing(problem, schedule, interval)?;
        validate_agent_choice(task, interval)?;
        let agent = &problem.agents[self.agents[interval.agent_id.as_str()]];
        if !agent
            .availability
            .iter()
            .any(|window| window.start <= interval.start && interval.end <= window.end)
        {
            return Err(invalid_solution(format!(
                "task '{}' is outside its agent's calendar",
                schedule.id
            )));
        }
        if schedule
            .precedences
            .iter()
            .any(|dependency| assignments[dependency].end > interval.start)
        {
            return Err(invalid_solution(format!(
                "task '{}' violates a precedence",
                schedule.id
            )));
        }
        Ok(())
    }
}

/// An interval lasts exactly its task's duration, ends within the horizon,
/// and starts inside the task's declared window and at any pinned start.
fn validate_timing(
    problem: &TemporalProblem,
    schedule: &ScheduleTask,
    interval: &TemporalAssignment,
) -> Result<(), CpError> {
    if interval.start.checked_add(schedule.duration) != Some(interval.end)
        || interval.end > problem.horizon
        || interval.start < schedule.earliest_start
        || schedule
            .latest_start
            .is_some_and(|latest| interval.start > latest)
        || schedule
            .pinned_start
            .is_some_and(|pinned| interval.start != pinned)
    {
        return Err(invalid_solution(format!(
            "invalid interval for task '{}'",
            schedule.id
        )));
    }
    Ok(())
}

/// The assigned agent is eligible and is the pinned agent when one is set.
fn validate_agent_choice(
    task: &TemporalTask,
    interval: &TemporalAssignment,
) -> Result<(), CpError> {
    if !task.eligible_agents.contains(&interval.agent_id)
        || task
            .pinned_agent
            .as_ref()
            .is_some_and(|pinned| &interval.agent_id != pinned)
    {
        return Err(invalid_solution(format!(
            "invalid agent for task '{}'",
            task.schedule.id
        )));
    }
    Ok(())
}

/// Every resource a task draws on is declared, with a demand inside the
/// temporal integer domain.
fn validate_task_demands(task: &TemporalTask, problem: &TemporalProblem) -> Result<(), CpError> {
    for (resource, demand) in &task.resources {
        if !problem.resources.contains_key(resource) {
            return Err(CpError::invalid(
                "resources",
                format!("unknown resource '{resource}'"),
            ));
        }
        check_value(*demand, "resources", false)?;
    }
    Ok(())
}

#[derive(Default)]
struct Occupancy<'a> {
    agents: BTreeMap<&'a str, BTreeMap<u64, i64>>,
    shared: BTreeMap<&'a str, BTreeMap<u64, i64>>,
    exclusive: BTreeMap<&'a str, BTreeMap<u64, i64>>,
}

impl<'a> Occupancy<'a> {
    fn add(&mut self, task: &'a TemporalTask, interval: &'a TemporalAssignment) {
        add_pulse(
            self.agents.entry(&interval.agent_id).or_default(),
            interval,
            task.schedule.demand,
        );
        for (resource, amount) in &task.resources {
            add_pulse(self.shared.entry(resource).or_default(), interval, *amount);
        }
        if let Some(group) = &task.schedule.disjunctive_group {
            add_pulse(self.exclusive.entry(group).or_default(), interval, 1);
        }
    }

    fn check(self, problem: &TemporalProblem) -> Result<(), CpError> {
        for agent in &problem.agents {
            if let Some(events) = self.agents.get(agent.id.as_str()) {
                check_occupancy(events, agent.capacity, &agent.id)?;
            }
        }
        for (resource, events) in self.shared {
            check_occupancy(&events, problem.resources[resource], resource)?;
        }
        for (group, events) in self.exclusive {
            check_occupancy(&events, 1, group)?;
        }
        Ok(())
    }
}

fn add_pulse(events: &mut BTreeMap<u64, i64>, interval: &TemporalAssignment, amount: u64) {
    // Admission bounded every amount and the number of tasks. Netting both
    // endpoints at the same timestamp enforces half-open occupancy.
    let amount = amount as i64;
    *events.entry(interval.start).or_default() += amount;
    *events.entry(interval.end).or_default() -= amount;
}

fn check_occupancy(events: &BTreeMap<u64, i64>, capacity: u64, name: &str) -> Result<(), CpError> {
    let mut active = 0;
    for (time, change) in events {
        active += change;
        if active > capacity as i64 {
            return Err(invalid_solution(format!(
                "capacity exceeded for '{name}' at {time}"
            )));
        }
    }
    Ok(())
}

fn invalid_solution(message: impl Into<String>) -> CpError {
    CpError::invalid("solution", message)
}

fn check_size(value: usize, limit: usize, field: &str) -> Result<(), CpError> {
    if value > limit {
        return Err(CpError::invalid(field, format!("{value} exceeds {limit}")));
    }
    Ok(())
}

fn check_value(value: u64, field: &str, positive: bool) -> Result<(), CpError> {
    if value > LIMITS.max_integer || (positive && value == 0) {
        return Err(CpError::invalid(
            field,
            "outside the temporal integer domain",
        ));
    }
    Ok(())
}

fn index_unique<'a>(
    ids: impl Iterator<Item = &'a str>,
    field: &str,
) -> Result<BTreeMap<&'a str, usize>, CpError> {
    let mut index = BTreeMap::new();
    for (number, id) in ids.enumerate() {
        if id.is_empty() || index.insert(id, number).is_some() {
            return Err(CpError::invalid(
                field,
                "identities must be nonempty and unique",
            ));
        }
    }
    Ok(index)
}

fn validate_agents(problem: &TemporalProblem) -> Result<(), CpError> {
    for agent in &problem.agents {
        check_value(agent.capacity, "agents.capacity", true)?;
        check_size(
            agent.availability.len(),
            LIMITS.max_windows_per_agent,
            "availability",
        )?;
        for window in &agent.availability {
            if window.start >= window.end || window.end > problem.horizon {
                return Err(CpError::invalid("availability", "invalid window"));
            }
        }
    }
    Ok(())
}

fn validate_resources(problem: &TemporalProblem) -> Result<(), CpError> {
    for (name, capacity) in &problem.resources {
        if name.is_empty() {
            return Err(CpError::invalid("resources", "resource name is empty"));
        }
        check_value(*capacity, "resources.capacity", true)?;
    }
    Ok(())
}

fn validate_task_values(task: &TemporalTask) -> Result<(), CpError> {
    let schedule = &task.schedule;
    check_size(
        task.eligible_agents.len(),
        LIMITS.max_agents,
        "eligible_agents",
    )?;
    check_size(schedule.precedences.len(), LIMITS.max_tasks, "precedences")?;
    check_size(task.resources.len(), LIMITS.max_resources, "resources")?;
    check_value(schedule.duration, "duration", true)?;
    check_value(schedule.demand, "demand", true)?;
    check_value(schedule.earliest_start, "earliest_start", false)?;
    for value in [schedule.latest_start, schedule.pinned_start]
        .into_iter()
        .flatten()
    {
        check_value(value, "start", false)?;
    }
    Ok(())
}

pub(crate) fn requested(operation: &Operation) -> bool {
    operation.kind == OperationKind::ConstraintOptimize
        && operation.input_key.get("template").and_then(Value::as_str) == Some("temporal")
}

fn unavailable() -> CpError {
    CpError {
        code: CpErrorCode::BackendUnavailable,
        field: "backend".into(),
        message: if ARIES_AVAILABLE {
            "Aries is not registered by this host".into()
        } else {
            "Aries is not enabled in this build".into()
        },
    }
}

pub(crate) fn unavailable_receipt(operation: &Operation) -> ExecutionReceipt {
    error_receipt(operation, unavailable(), None)
}

/// What the Aries arm can say about a search it ran: it re-validates the
/// incumbent it returns, but the pinned revision supplies no per-constraint
/// residual, no second side of a bracket, and no certificate on any path. An
/// absent certificate is stated as such rather than inferred from a status.
#[cfg(feature = "aries")]
const fn temporal_fidelity(termination: SolverTermination, candidate: bool) -> SolverFidelity {
    SolverFidelity::searched(
        termination,
        candidate,
        ResidualReport::ValidationOnly,
        CertificateReport::Absent,
        ObjectiveUnit::RelativeTime,
    )
}

#[cfg(feature = "cp")]
pub(super) fn execute(operation: &Operation, time_limit_ms: u64) -> ExecutionReceipt {
    if !ARIES_AVAILABLE {
        return unavailable_receipt(operation);
    }
    let started = std::time::Instant::now();
    let mut request = operation.input_key.clone();
    if let Some(object) = request.as_object_mut() {
        object.remove("template");
    }
    let result = serde_json::from_value::<TemporalProblem>(request)
        .map_err(|error| CpError::invalid("input_key", error.to_string()))
        .and_then(|problem| solve(&problem, time_limit_ms));
    match result {
        Ok(outcome) => solved_receipt(operation, outcome, started.elapsed()),
        Err(error) => error_receipt(operation, error, Some(time_limit_ms)),
    }
}

fn error_receipt(
    operation: &Operation,
    error: CpError,
    time_limit_ms: Option<u64>,
) -> ExecutionReceipt {
    let fidelity = SolverFidelity::for_error(error.code);
    ExecutionReceipt::finalize(
        operation,
        ExecutorKind::CpuAffordance,
        CostEstimate::default(),
        json!({
            "backend": {"id": "aries", "version": ARIES_REVISION},
            "status": fidelity.status_word(),
            "solver_fidelity": fidelity,
            "template": "temporal",
            "objective": null,
            "solution": {},
            "proof": null,
            "limits": {"time_limit_ms": time_limit_ms, "profile": LIMITS},
            "error": error,
        }),
    )
    .with_unobserved_cpu()
    .with_evidence(vec![EvidenceClass::Unresolved])
}

#[cfg(feature = "cp")]
fn solved_receipt(
    operation: &Operation,
    outcome: CpOutcome,
    elapsed: std::time::Duration,
) -> ExecutionReceipt {
    let (solution, incumbent) = if outcome.status == CpStatus::Feasible {
        (json!({}), Some(outcome.solution))
    } else {
        (outcome.solution, None)
    };
    let output = json!({
        "backend": {"id": "aries", "version": ARIES_REVISION},
        "status": outcome.status,
        "solver_fidelity": outcome.fidelity,
        "template": outcome.template,
        "time_unit": "relative",
        "objective": outcome.objective,
        "solution": solution,
        "incumbent": incumbent,
        "constraint_slack": outcome.constraint_slack,
        "proof": outcome.proof,
        "work_units": outcome.work_units,
        "limits": {"time_limit_ms": outcome.time_limit_ms, "profile": LIMITS},
    });
    let mut evidence = vec![EvidenceClass::SolverResult];
    if matches!(outcome.status, CpStatus::Optimal | CpStatus::Feasible) {
        evidence.push(EvidenceClass::StructuralValidation);
    }
    if outcome.status == CpStatus::Unknown {
        evidence.insert(0, EvidenceClass::Unresolved);
    }
    ExecutionReceipt::finalize(
        operation,
        ExecutorKind::CpuAffordance,
        CostEstimate {
            latency_ms: elapsed.as_secs_f64() * 1000.0,
            ..CostEstimate::default()
        },
        output,
    )
    .with_unobserved_cpu()
    .with_evidence(evidence)
}

#[cfg(all(test, feature = "aries"))]
mod tests {
    use super::*;

    #[test]
    fn feasible_incumbent_is_available_for_explicit_host_admission() {
        // A receipt fixture exercises the timeout-with-incumbent contract
        // without tying a test to how quickly Aries reaches its optimum.
        let operation = Operation::new("bounded", OperationKind::ConstraintOptimize);
        let incumbent = json!({"tasks":{"test":{"start":0,"end":1,"agent_id":"worker"}}});
        let fidelity = temporal_fidelity(
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs { value: 1 },
            },
            true,
        );
        let outcome = CpOutcome {
            status: fidelity.status(),
            fidelity,
            template: "temporal".into(),
            objective: Some(json!({"makespan":1})),
            solution: incumbent.clone(),
            constraint_slack: json!({"schedule_validation":"passed","optimality":null}),
            proof: None,
            work_units: 1,
            time_limit_ms: 1,
        };
        let receipt = solved_receipt(&operation, outcome, std::time::Duration::from_millis(1));
        assert_eq!(receipt.output["status"], "feasible");
        assert_eq!(receipt.output["solution"], json!({}));
        assert_eq!(receipt.output["incumbent"], incumbent);
        assert!(receipt.output["constraint_slack"]["optimality"].is_null());
        // The coarse `feasible` word says an incumbent survived; the projection
        // says what ended the search and what this backend cannot report.
        assert_eq!(
            receipt.output["solver_fidelity"],
            json!({
                "termination": {
                    "kind": "limit_reached",
                    "limit": {"kind": "time_ms", "value": 1},
                },
                "solution_availability": "available",
                "gap": {"state": "unbracketed"},
                "residuals": "validation_only",
                "certificate": "absent",
            })
        );
        assert!(receipt.verify_hash());
    }

    /// A backend this profile needs is missing, or the host does not admit it:
    /// neither is an answer about the problem, and neither may read as one.
    #[test]
    fn an_unavailable_backend_is_not_a_solver_verdict() {
        let operation = Operation::new("absent", OperationKind::ConstraintOptimize);

        let receipt = unavailable_receipt(&operation);

        assert_eq!(receipt.output["status"], "unavailable");
        assert_eq!(
            receipt.output["solver_fidelity"]["termination"],
            json!({"kind": "not_run", "reason": "backend_unavailable"})
        );
        assert_eq!(
            receipt.output["solver_fidelity"]["solution_availability"],
            "not_searched"
        );
        assert_eq!(
            receipt.output["solver_fidelity"]["gap"],
            json!({"state": "not_applicable"})
        );
        assert!(receipt.output["proof"].is_null());
        assert_eq!(receipt.evidence, vec![EvidenceClass::Unresolved]);
    }

    /// A refusal at the adapter's own bounds is an input outcome, not a search
    /// outcome, and is distinguished from a missing backend.
    #[test]
    fn a_refused_allowance_is_an_admission_outcome_not_a_search_verdict() {
        let operation = Operation::new("over", OperationKind::ConstraintOptimize);

        let receipt = error_receipt(
            &operation,
            CpError::invalid("time_limit_ms", "exceeds Aries search limit"),
            Some(LIMITS.time_limit_ms + 1),
        );

        assert_eq!(receipt.output["status"], "invalid");
        assert_eq!(
            receipt.output["solver_fidelity"]["termination"],
            json!({"kind": "not_run", "reason": "admission_refused"})
        );
    }

    /// Two agents, one shared resource, and a precedence: `late` follows
    /// `early`, which only `alpha` may take.
    fn validation_problem() -> TemporalProblem {
        serde_json::from_value(json!({
            "tasks": [
                {"id": "early", "duration": 2, "eligible_agents": ["alpha"],
                 "pinned_agent": "alpha", "resources": {"bench": 1}},
                {"id": "late", "duration": 1, "earliest_start": 2, "latest_start": 4,
                 "pinned_start": 3, "precedences": ["early"],
                 "eligible_agents": ["alpha", "beta"]}
            ],
            "agents": [
                {"id": "alpha", "capacity": 1, "availability": [{"start": 0, "end": 10}]},
                {"id": "beta", "capacity": 1, "availability": [{"start": 5, "end": 10}]}
            ],
            "resources": {"bench": 1},
            "horizon": 10
        }))
        .expect("fixture problem")
    }

    fn at(agent_id: &str, start: u64, end: u64) -> TemporalAssignment {
        TemporalAssignment {
            agent_id: agent_id.to_string(),
            start,
            end,
        }
    }

    fn refusal(
        problem: &TemporalProblem,
        early: TemporalAssignment,
        late: TemporalAssignment,
    ) -> String {
        let assignments =
            BTreeMap::from([("early".to_string(), early), ("late".to_string(), late)]);
        let makespan = assignments.values().map(|a| a.end).max().unwrap_or(0);
        match validate_schedule(problem, &assignments, makespan) {
            Ok(()) => "accepted".to_string(),
            Err(error) => format!("{}: {}", error.field, error.message),
        }
    }

    #[test]
    fn each_interval_rule_refuses_its_own_violation() {
        let problem = validation_problem();
        let ok = || at("alpha", 0, 2);
        assert_eq!(refusal(&problem, ok(), at("alpha", 3, 4)), "accepted");
        let interval = "solution: invalid interval for task 'late'";
        assert_eq!(
            refusal(&problem, ok(), at("alpha", 3, 5)),
            interval,
            "duration"
        );
        let mut short = validation_problem();
        short.horizon = 3;
        short.agents[0].availability[0].end = 3;
        short.agents[1].availability[0] = TimeWindow { start: 2, end: 3 };
        short.tasks[1].schedule.latest_start = None;
        short.tasks[1].schedule.pinned_start = None;
        assert_eq!(
            refusal(&short, ok(), at("alpha", 3, 4)),
            interval,
            "horizon"
        );
        let mut free = validation_problem();
        free.tasks[1].schedule.pinned_start = None;
        assert_eq!(refusal(&free, ok(), at("alpha", 2, 3)), "accepted");
        free.tasks[1].schedule.earliest_start = 3;
        assert_eq!(
            refusal(&free, ok(), at("alpha", 2, 3)),
            interval,
            "earliest"
        );
        free.tasks[1].schedule.earliest_start = 0;
        assert_eq!(refusal(&free, ok(), at("alpha", 4, 5)), "accepted");
        assert_eq!(refusal(&free, ok(), at("alpha", 5, 6)), interval, "latest");
        assert_eq!(
            refusal(&problem, ok(), at("alpha", 4, 5)),
            interval,
            "pinned"
        );

        let agent = "solution: invalid agent for task 'early'";
        assert_eq!(
            refusal(&problem, at("beta", 5, 7), at("alpha", 3, 4)),
            agent
        );
        let mut unpinned = validation_problem();
        unpinned.tasks[0].eligible_agents.push("beta".to_string());
        assert_eq!(
            refusal(&unpinned, at("beta", 5, 7), at("alpha", 3, 4)),
            agent
        );
        unpinned.tasks[0].pinned_agent = None;
        unpinned.tasks[1].schedule.pinned_start = None;
        unpinned.tasks[1].schedule.latest_start = None;
        assert_eq!(
            refusal(&unpinned, at("beta", 5, 7), at("alpha", 7, 8)),
            "accepted"
        );

        assert_eq!(
            refusal(&problem, ok(), at("beta", 3, 4)),
            "solution: task 'late' is outside its agent's calendar"
        );
        assert_eq!(
            refusal(&problem, at("alpha", 2, 4), at("alpha", 3, 4)),
            "solution: task 'late' violates a precedence"
        );
    }

    #[test]
    fn each_task_reference_must_name_a_declared_entity() {
        let refused = |change: fn(&mut TemporalProblem)| {
            let mut problem = validation_problem();
            change(&mut problem);
            Domain::validate(&problem)
                .err()
                .map(|error| format!("{}: {}", error.field, error.message))
        };
        assert_eq!(refused(|_| {}), None);
        assert_eq!(
            refused(|problem| problem.tasks[1].eligible_agents.push("gamma".into())),
            Some("eligible_agents: unknown agent 'gamma'".to_string())
        );
        assert_eq!(
            refused(|problem| problem.tasks[0].pinned_agent = Some("beta".into())),
            Some("pinned_agent: pinned agent is ineligible".to_string())
        );
        assert_eq!(
            refused(|problem| problem.tasks[1].schedule.precedences.push("missing".into())),
            Some("precedences: unknown task 'missing'".to_string())
        );
        assert_eq!(
            refused(|problem| {
                problem.tasks[0].resources.insert("lathe".into(), 1);
            }),
            Some("resources: unknown resource 'lathe'".to_string())
        );
        assert_eq!(
            refused(|problem| {
                problem.tasks[0]
                    .resources
                    .insert("bench".into(), LIMITS.max_integer + 1);
            }),
            Some("resources: outside the temporal integer domain".to_string())
        );
        assert_eq!(
            refused(|problem| {
                problem.tasks[0].resources.insert("bench".into(), 0);
            }),
            None,
            "a zero demand is admitted"
        );
    }
}
