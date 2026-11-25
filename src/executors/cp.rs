//! Typed constraint-optimisation templates backed by Pumpkin 0.3.
//!
//! Pumpkin is deliberately contained in this module. The public input and
//! receipt types, plus [`ConstraintSolverBackend`], are owned by
//! `compute-offload`; upgrading Pumpkin cannot leak its pre-1.0 types into the
//! planner or protocol surfaces.
//!
//! Values are represented in milli-units. Inputs whose field is suffixed with
//! `_scaled` are already multiplied by [`INTEGER_SCALE_FACTOR`]; receipts carry
//! both that exact integer and a fixed three-decimal rendering.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as IoWrite};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pumpkin_solver::conflict_resolvers::resolvers::ResolutionResolver;
use pumpkin_solver::core::optimisation::linear_sat_unsat::LinearSatUnsat;
use pumpkin_solver::core::optimisation::OptimisationDirection;
use pumpkin_solver::core::options::SolverOptions;
use pumpkin_solver::core::predicates::PredicateConstructor;
use pumpkin_solver::core::proof::ProofLog;
use pumpkin_solver::core::results::{
    OptimisationResult, ProblemSolution, Solution, SolutionReference,
};
use pumpkin_solver::core::termination::TimeBudget;
use pumpkin_solver::core::variables::{AffineView, DomainId, Literal, TransformableVariable};
use pumpkin_solver::core::DefaultBrancher;
use pumpkin_solver::propagators::disjunctive::ArgDisjunctiveTask;
use pumpkin_solver::Solver;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub use super::constraint::{
    CertificateReport, CpError, CpErrorCode, CpOutcome, CpStatus, GapReport, NotRunReason,
    ObjectiveUnit, ProofArtifactRef, ResidualReport, ScheduleTask, SolutionAvailability,
    SolverFidelity, SolverLimit, SolverTermination,
};
use super::{temporal, ExecutionContext, ExecutionReceipt, OperationExecutor};
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

/// Fixed-point scale for all valuation fields.
pub const INTEGER_SCALE_FACTOR: u64 = 1_000;

const BACKEND_ID: &str = "pumpkin";
const BACKEND_VERSION: &str = "0.3.0";
pub const DEFAULT_CP_TIME_LIMIT_MS: u64 = 5_000;
const PROOF_MEDIA_TYPE: &str = "application/vnd.pumpkin.drcp";
pub const PROOF_ARTIFACT_DIR_ENV: &str = "COMPUTE_OFFLOAD_PROOF_ARTIFACT_DIR";
static PROOF_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static DEFAULT_PROOF_ARTIFACT_ROOT: OnceLock<PathBuf> = OnceLock::new();

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackProblem {
    pub items: Vec<PackItem>,
    pub budget: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackItem {
    pub id: String,
    pub cost: u64,
    /// Value in milli-units (the unscaled value multiplied by 1000).
    pub value_scaled: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub excludes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScheduleProblem {
    pub tasks: Vec<ScheduleTask>,
    pub capacity: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AssignProblem {
    pub tasks: Vec<String>,
    pub agents: Vec<Agent>,
    #[serde(default)]
    pub forbidden: Vec<(String, String)>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Agent {
    pub id: String,
    #[serde(default = "default_one")]
    pub capacity: u64,
    /// Per-task value in milli-units. Missing tasks have value zero.
    #[serde(default)]
    pub values_scaled: BTreeMap<String, u64>,
}

const fn default_one() -> u64 {
    1
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "template", rename_all = "snake_case")]
pub enum ConstraintOptimizeInput {
    Pack(PackProblem),
    Schedule(ScheduleProblem),
    Assign(AssignProblem),
    Temporal(temporal::TemporalProblem),
}

/// Executor-local seam which prevents Pumpkin's pre-1.0 API from escaping.
///
/// Successful results must match the requested template and carry payloads
/// consistent with their solver fidelity. The executor rejects contradictions as
/// adapter failures; this check does not independently prove the backend's verdict.
pub trait ConstraintSolverBackend {
    fn optimise_pack(&self, problem: &PackProblem) -> Result<CpOutcome, CpError>;
    fn optimise_schedule(&self, problem: &ScheduleProblem) -> Result<CpOutcome, CpError>;
    fn optimise_assign(&self, problem: &AssignProblem) -> Result<CpOutcome, CpError>;

    fn time_limit_ms(&self) -> Option<u64> {
        None
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PumpkinBackend {
    time_limit_ms: u64,
}

impl Default for PumpkinBackend {
    fn default() -> Self {
        Self {
            time_limit_ms: DEFAULT_CP_TIME_LIMIT_MS,
        }
    }
}

impl PumpkinBackend {
    pub fn with_time_limit_ms(time_limit_ms: u64) -> Self {
        Self { time_limit_ms }
    }

    /// Posts one template's model under a proof log, optimises it within this
    /// backend's time limit, and finishes the receipt.
    fn run<P: Serialize, M: PostedModel>(
        &self,
        template: &str,
        problem: &P,
        post: impl FnOnce(&mut Solver) -> Result<M, CpError>,
    ) -> Result<CpOutcome, CpError> {
        let (raw, proof) = with_proof(problem, |solver| {
            let model = post(solver)?;
            Ok(search(solver, &model, self.time_limit_ms))
        })?;
        raw.finish(template, proof, self.time_limit_ms)
    }
}

#[derive(Debug)]
pub struct ConstraintOptimizeExecutor<B = PumpkinBackend> {
    backend: B,
}

impl Default for ConstraintOptimizeExecutor<PumpkinBackend> {
    fn default() -> Self {
        Self {
            backend: PumpkinBackend::default(),
        }
    }
}

impl<B> ConstraintOptimizeExecutor<B> {
    pub fn with_backend(backend: B) -> Self {
        Self { backend }
    }
}

impl<B: ConstraintSolverBackend> OperationExecutor for ConstraintOptimizeExecutor<B> {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(kind, OperationKind::ConstraintOptimize)
    }

    fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
        if temporal::requested(op) {
            return temporal::execute(op, self.time_limit_ms());
        }
        let result = serde_json::from_value::<ConstraintOptimizeInput>(op.input_key.clone())
            .map_err(|error| CpError::invalid("input_key", error.to_string()))
            .and_then(|request| self.optimise(request));
        match result {
            Ok(outcome) => solved_receipt(op, &outcome),
            Err(error) => self.error_receipt(op, error),
        }
    }
}

impl<B: ConstraintSolverBackend> ConstraintOptimizeExecutor<B> {
    /// The backend's declared time limit, or the template default.
    fn time_limit_ms(&self) -> u64 {
        self.backend
            .time_limit_ms()
            .unwrap_or(DEFAULT_CP_TIME_LIMIT_MS)
    }

    /// Runs one admitted request on its template, refusing an outcome that
    /// contradicts the template it was asked for.
    fn optimise(&self, request: ConstraintOptimizeInput) -> Result<CpOutcome, CpError> {
        let (template, outcome) = match request {
            ConstraintOptimizeInput::Pack(problem) => {
                (BackendTemplate::Pack, self.backend.optimise_pack(&problem))
            }
            ConstraintOptimizeInput::Schedule(problem) => (
                BackendTemplate::Schedule {
                    task_count: problem.tasks.len(),
                },
                self.backend.optimise_schedule(&problem),
            ),
            ConstraintOptimizeInput::Assign(problem) => (
                BackendTemplate::Assign {
                    task_count: problem.tasks.len(),
                },
                self.backend.optimise_assign(&problem),
            ),
            ConstraintOptimizeInput::Temporal(problem) => {
                return temporal::solve(&problem, self.time_limit_ms())
            }
        };
        let outcome = outcome?;
        template.check_outcome(&outcome)?;
        Ok(outcome)
    }

    fn error_receipt(&self, op: &Operation, error: CpError) -> ExecutionReceipt {
        let fidelity = SolverFidelity::for_error(error.code);
        ExecutionReceipt::finalize(
            op,
            ExecutorKind::CpuAffordance,
            CostEstimate {
                quality: 0.0,
                ..CostEstimate::default()
            },
            json!({
                "backend": { "id": BACKEND_ID, "version": BACKEND_VERSION },
                "integer_scale_factor": INTEGER_SCALE_FACTOR,
                "status": fidelity.status_word(),
                "solver_fidelity": fidelity,
                "objective": Value::Null,
                "solution": {},
                "constraint_slack": { "constraints": [] },
                "proof": Value::Null,
                "limits": { "time_limit_ms": self.backend.time_limit_ms() },
                "error": error,
            }),
        )
        .with_unobserved_cpu()
    }
}

fn solved_receipt(op: &Operation, outcome: &CpOutcome) -> ExecutionReceipt {
    let quality = match outcome.fidelity.status() {
        CpStatus::Optimal | CpStatus::Infeasible => 1.0,
        CpStatus::Feasible => 0.9,
        CpStatus::Unknown => 0.0,
    };
    let cost = CostEstimate {
        cpu_ms: outcome.work_units as f64,
        quality,
        ..CostEstimate::default()
    };
    ExecutionReceipt::finalize(
        op,
        ExecutorKind::CpuAffordance,
        cost,
        solved_output(outcome),
    )
    .with_unobserved_cpu()
}

#[derive(Clone, Copy)]
enum BackendTemplate {
    Pack,
    Schedule { task_count: usize },
    Assign { task_count: usize },
}

impl BackendTemplate {
    /// Refuse a backend outcome whose payload contradicts its own fidelity or
    /// this template, so a contradictory result is never published as a
    /// solver result. Each check names the field it rejects.
    fn check_outcome(self, outcome: &CpOutcome) -> Result<(), CpError> {
        let fidelity = outcome.fidelity;
        let candidate = fidelity.solution_availability == SolutionAvailability::Available;
        let template = self.name();
        require(
            outcome.template == template,
            "template",
            format!("expected {template} result"),
        )?;
        require(
            outcome.status == fidelity.status(),
            "status",
            "status does not match solver fidelity",
        )?;
        require(
            self.searched_consistently(fidelity, candidate),
            "solver_fidelity",
            "inconsistent search result",
        )?;
        require(
            self.solution_matches(&outcome.solution, candidate),
            "solution",
            "solution payload does not match availability",
        )?;
        require(
            self.objective_matches(outcome.objective.as_ref(), candidate),
            "objective",
            "objective does not match candidate or template",
        )?;
        require(
            outcome.proof.is_some() == (fidelity.certificate == CertificateReport::StoredUnchecked),
            "proof",
            "proof reference does not match certificate state",
        )?;
        require(
            residuals_match(fidelity.residuals, &outcome.constraint_slack, candidate),
            "constraint_slack",
            "payload does not match residual state",
        )
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Pack => "pack",
            Self::Schedule { .. } => "schedule",
            Self::Assign { .. } => "assign",
        }
    }

    /// A searched run whose axes are exactly what [`SolverFidelity::searched`]
    /// would project for this template; a run that never searched is refused.
    fn searched_consistently(self, fidelity: SolverFidelity, candidate: bool) -> bool {
        let unit = match self {
            Self::Schedule { .. } => ObjectiveUnit::RelativeTime,
            Self::Pack | Self::Assign { .. } => ObjectiveUnit::ValueScaled,
        };
        !matches!(
            fidelity.termination,
            SolverTermination::NotRun { .. } | SolverTermination::AdapterFailed
        ) && fidelity
            == SolverFidelity::searched(
                fidelity.termination,
                candidate,
                fidelity.residuals,
                fidelity.certificate,
                unit,
            )
    }

    /// A candidate has one well-formed row per task; no candidate, no rows.
    fn solution_matches(self, solution: &Value, candidate: bool) -> bool {
        if !candidate {
            return solution.as_object().is_some_and(serde_json::Map::is_empty);
        }
        let (key, task_count) = match self {
            Self::Pack => ("chosen", None),
            Self::Schedule { task_count } => ("tasks", Some(task_count)),
            Self::Assign { task_count } => ("assignments", Some(task_count)),
        };
        solution[key].as_array().is_some_and(|rows| {
            task_count.is_none_or(|count| rows.len() == count)
                && rows.iter().all(|row| self.row_matches(row))
        })
    }

    fn row_matches(self, row: &Value) -> bool {
        match self {
            Self::Pack => row.is_string(),
            Self::Schedule { .. } => {
                row["task_id"].is_string() && row["start"].is_u64() && row["end"].is_u64()
            }
            Self::Assign { .. } => {
                row["task_id"].is_string()
                    && row["agent_id"].is_string()
                    && row["value_scaled"].is_u64()
            }
        }
    }

    fn objective_matches(self, objective: Option<&Value>, candidate: bool) -> bool {
        match objective {
            Some(objective) => candidate && self.has_objective(objective),
            None => !candidate,
        }
    }

    fn has_objective(self, objective: &Value) -> bool {
        match self {
            Self::Pack | Self::Assign { .. } => {
                objective["kind"] == "value"
                    && objective["scaled"].is_u64()
                    && objective["scale_factor"] == INTEGER_SCALE_FACTOR
            }
            Self::Schedule { .. } => objective["kind"] == "makespan" && objective["value"].is_u64(),
        }
    }
}

fn require(holds: bool, field: &str, message: impl Into<String>) -> Result<(), CpError> {
    if holds {
        Ok(())
    } else {
        Err(CpError::backend(field, message))
    }
}

/// Recorded residuals are one numeric slack per constraint; otherwise none
/// are reported, and `NotApplicable` additionally means there is no candidate.
fn residuals_match(residuals: ResidualReport, slack: &Value, candidate: bool) -> bool {
    let constraints = slack.get("constraints");
    let none = || constraints.is_none_or(|value| value.as_array().is_some_and(Vec::is_empty));
    match residuals {
        ResidualReport::Recorded => constraints.and_then(Value::as_array).is_some_and(|rows| {
            !rows.is_empty() && rows.iter().all(|row| row["slack"].is_number())
        }),
        ResidualReport::ValidationOnly => none(),
        ResidualReport::NotApplicable => !candidate && none(),
    }
}

/// The solved-shape receipt payload for this arm. One builder keeps the legacy
/// payload keys and the shared [`SolverFidelity`] projection in the same
/// document for every template, so a coarse `status` cannot be published
/// without the axes that say what it meant.
fn solved_output(outcome: &CpOutcome) -> Value {
    json!({
        "backend": { "id": BACKEND_ID, "version": BACKEND_VERSION },
        "integer_scale_factor": INTEGER_SCALE_FACTOR,
        "status": outcome.fidelity.status_word(),
        "solver_fidelity": outcome.fidelity,
        "template": outcome.template,
        "objective": outcome.objective,
        "solution": outcome.solution,
        "constraint_slack": outcome.constraint_slack,
        "proof": outcome.proof,
        "work_units": outcome.work_units,
        "limits": { "time_limit_ms": outcome.time_limit_ms },
    })
}

/// What the Pumpkin arm can say about a search it ran: per-constraint
/// residuals are read off the returned solution, and an optimal or infeasible
/// verdict carries a DRCP artifact that is stored and identity-verified on
/// retrieval, never checked. Both are absent on an unfinished search, which
/// [`SolverFidelity::searched`] enforces rather than trusting the caller.
const fn pumpkin_fidelity(
    termination: SolverTermination,
    candidate: bool,
    unit: ObjectiveUnit,
) -> SolverFidelity {
    SolverFidelity::searched(
        termination,
        candidate,
        ResidualReport::Recorded,
        CertificateReport::StoredUnchecked,
        unit,
    )
}

impl ConstraintSolverBackend for PumpkinBackend {
    fn time_limit_ms(&self) -> Option<u64> {
        Some(self.time_limit_ms)
    }

    fn optimise_pack(&self, problem: &PackProblem) -> Result<CpOutcome, CpError> {
        let bounds = PackBounds::of(problem)?;
        self.run("pack", problem, |solver| {
            PackModel::post(solver, problem, &bounds)
        })
    }

    fn optimise_schedule(&self, problem: &ScheduleProblem) -> Result<CpOutcome, CpError> {
        let bounds = ScheduleBounds::of(problem)?;
        self.run("schedule", problem, |solver| {
            ScheduleModel::post(solver, problem, &bounds)
        })
    }

    fn optimise_assign(&self, problem: &AssignProblem) -> Result<CpOutcome, CpError> {
        let bounds = AssignBounds::of(problem)?;
        self.run("assign", problem, |solver| {
            AssignModel::post(solver, problem, &bounds)
        })
    }
}

/// One template's model, posted to a solver: what the search optimises, and
/// how a solution reads back as a receipt.
trait PostedModel {
    const DIRECTION: OptimisationDirection;
    const UNIT: ObjectiveUnit;

    fn objective(&self) -> DomainId;

    /// The variables and constraints posted, reported as the search's work.
    fn work_units(&self) -> u64;

    fn report(&self, solution: &Solution, fidelity: SolverFidelity, work_units: u64) -> RawOutcome;
}

/// Optimises a posted model and reads back what the search reached: an empty
/// outcome when it left no candidate.
fn search<M: PostedModel>(solver: &mut Solver, model: &M, time_limit_ms: u64) -> RawOutcome {
    let (termination, solution) = optimise(solver, model.objective(), M::DIRECTION, time_limit_ms);
    let work_units = model.work_units();
    let fidelity = pumpkin_fidelity(termination, solution.is_some(), M::UNIT);
    match solution {
        Some(solution) => model.report(&solution, fidelity, work_units),
        None => RawOutcome::empty(fidelity, work_units),
    }
}

/// What a pack problem admits before any variable is created.
struct PackBounds {
    exclusions: BTreeSet<(usize, usize)>,
    objective_upper: i32,
    budget: i32,
}

impl PackBounds {
    fn of(problem: &PackProblem) -> Result<Self, CpError> {
        validate_pack(problem)?;
        let item_index = index_unique(problem.items.iter().map(|item| item.id.as_str()), "items")?;
        let exclusions = collect_exclusions(problem, &item_index)?;
        let objective_upper = checked_sum(
            "items.value_scaled",
            problem.items.iter().map(|item| item.value_scaled),
        )?;
        let budget = checked_i32("budget", problem.budget)?;
        Ok(Self {
            exclusions,
            objective_upper,
            budget,
        })
    }
}

/// One linear term per item whose weight is nonzero. A zero weight adds
/// nothing to the sum, and Pumpkin panics on a view scaled by zero.
fn weighted_terms(
    decisions: &[DomainId],
    items: &[PackItem],
    field: &str,
    weight: impl Fn(&PackItem) -> u64,
) -> Result<Vec<AffineView<DomainId>>, CpError> {
    let mut terms = Vec::with_capacity(items.len());
    for (decision, item) in decisions.iter().zip(items) {
        let weight = checked_i32(field, weight(item))?;
        if weight != 0 {
            terms.push(decision.scaled(weight));
        }
    }
    Ok(terms)
}

struct PackModel<'a> {
    problem: &'a PackProblem,
    exclusions: &'a BTreeSet<(usize, usize)>,
    decisions: Vec<DomainId>,
    objective: DomainId,
}

impl<'a> PackModel<'a> {
    fn post(
        solver: &mut Solver,
        problem: &'a PackProblem,
        bounds: &'a PackBounds,
    ) -> Result<Self, CpError> {
        let decisions = problem
            .items
            .iter()
            .enumerate()
            .map(|(index, _)| solver.new_named_bounded_integer(0, 1, format!("pack_{index}")))
            .collect::<Vec<_>>();
        let objective =
            solver.new_named_bounded_integer(0, bounds.objective_upper, "pack_objective");

        let budget_terms =
            weighted_terms(&decisions, &problem.items, "items.cost", |item| item.cost)?;
        // With no costed items the budget bounds nothing, and Pumpkin refuses
        // a linear constraint over no variables.
        if !budget_terms.is_empty() {
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::less_than_or_equals(
                    budget_terms,
                    bounds.budget,
                    tag,
                ))
                .post();
        }

        let mut objective_terms =
            weighted_terms(&decisions, &problem.items, "items.value_scaled", |item| {
                item.value_scaled
            })?;
        objective_terms.push(objective.scaled(-1));
        let tag = solver.new_constraint_tag();
        let _ = solver
            .add_constraint(pumpkin_solver::equals(objective_terms, 0, tag))
            .post();

        for (decision, item) in decisions.iter().zip(&problem.items) {
            if item.pinned {
                let tag = solver.new_constraint_tag();
                let _ = solver.add_clause([decision.equality_predicate(1)], tag);
            }
        }

        for &(left, right) in &bounds.exclusions {
            let tag = solver.new_constraint_tag();
            let _ = solver.add_clause(
                [
                    decisions[left].disequality_predicate(1),
                    decisions[right].disequality_predicate(1),
                ],
                tag,
            );
        }
        Ok(Self {
            problem,
            exclusions: &bounds.exclusions,
            decisions,
            objective,
        })
    }

    /// Unchosen items, sorted by id, with how far each sits from fitting.
    fn item_slack(&self, chosen: &BTreeSet<String>, remaining_budget: u64) -> Vec<Value> {
        let mut item_slack = self
            .problem
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| !chosen.contains(&item.id))
            .map(|(index, item)| {
                json!({
                    "item_id": item.id,
                    "cost": item.cost,
                    "cost_minus_remaining_budget": item.cost as i128 - remaining_budget as i128,
                    "fits_remaining_budget": item.cost <= remaining_budget,
                    "excluded_by_selected": self.excluded_by(index, chosen),
                })
            })
            .collect::<Vec<_>>();
        item_slack.sort_by(|left, right| left["item_id"].as_str().cmp(&right["item_id"].as_str()));
        item_slack
    }

    /// Chosen items an exclusion pairs with item `index`.
    fn excluded_by(&self, index: usize, chosen: &BTreeSet<String>) -> Vec<String> {
        self.exclusions
            .iter()
            .filter_map(|&(left, right)| {
                let other = if left == index {
                    right
                } else if right == index {
                    left
                } else {
                    return None;
                };
                let other_id = &self.problem.items[other].id;
                chosen.contains(other_id).then(|| other_id.clone())
            })
            .collect()
    }

    fn constraint_slack(
        &self,
        solution: &Solution,
        remaining_budget: u64,
        objective_scaled: u64,
    ) -> Vec<Value> {
        let decision = |index: usize| solution.get_integer_value(self.decisions[index]);
        let mut constraint_slack = vec![
            json!({
                "id": "budget",
                "slack": remaining_budget,
            }),
            json!({
                "id": "objective_definition",
                "kind": "equality",
                "lhs": objective_scaled,
                "rhs": objective_scaled,
                "slack": 0,
            }),
        ];
        for (index, item) in self.problem.items.iter().enumerate() {
            if item.pinned {
                constraint_slack.push(json!({
                    "id": format!("pinned:{}", item.id),
                    "kind": "equality",
                    "lhs": decision(index),
                    "rhs": 1,
                    "slack": (decision(index) - 1).unsigned_abs(),
                }));
            }
        }
        for &(left, right) in self.exclusions {
            let used = decision(left) + decision(right);
            constraint_slack.push(json!({
                "id": format!(
                    "excludes:{}:{}",
                    self.problem.items[left].id,
                    self.problem.items[right].id
                ),
                "kind": "less_than_or_equal",
                "lhs": used,
                "rhs": 1,
                "slack": (1 - used).max(0),
            }));
        }
        constraint_slack.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        constraint_slack
    }
}

impl PostedModel for PackModel<'_> {
    const DIRECTION: OptimisationDirection = OptimisationDirection::Maximise;
    const UNIT: ObjectiveUnit = ObjectiveUnit::ValueScaled;

    fn objective(&self) -> DomainId {
        self.objective
    }

    fn work_units(&self) -> u64 {
        (self.decisions.len()
            + 1
            + 2
            + self.exclusions.len()
            + self.problem.items.iter().filter(|item| item.pinned).count()) as u64
    }

    fn report(&self, solution: &Solution, fidelity: SolverFidelity, work_units: u64) -> RawOutcome {
        let problem = self.problem;
        let mut chosen = self
            .decisions
            .iter()
            .zip(&problem.items)
            .filter(|(decision, _)| solution.get_integer_value(**decision) == 1)
            .map(|(_, item)| item.id.clone())
            .collect::<Vec<_>>();
        chosen.sort();
        let chosen_set = chosen.iter().cloned().collect::<BTreeSet<_>>();
        let used_budget = problem
            .items
            .iter()
            .filter(|item| chosen_set.contains(&item.id))
            .map(|item| item.cost)
            .sum::<u64>();
        let remaining_budget = problem.budget.saturating_sub(used_budget);
        let objective_scaled = solution.get_integer_value(self.objective) as u64;
        let item_slack = self.item_slack(&chosen_set, remaining_budget);
        let constraint_slack = self.constraint_slack(solution, remaining_budget, objective_scaled);
        RawOutcome {
            fidelity,
            objective: Some(scaled_objective(objective_scaled)),
            solution: json!({
                "chosen": chosen,
                "used_budget": used_budget,
                "remaining_budget": remaining_budget,
            }),
            slack: json!({
                "constraints": constraint_slack,
                "items": item_slack,
            }),
            work_units,
        }
    }
}

/// What a schedule problem admits before any variable is created.
struct ScheduleBounds<'a> {
    task_index: BTreeMap<&'a str, usize>,
    capacity: i32,
    latest_bound: u64,
    horizon: i32,
}

impl<'a> ScheduleBounds<'a> {
    fn of(problem: &'a ScheduleProblem) -> Result<Self, CpError> {
        validate_schedule(problem)?;
        let task_index = index_unique(problem.tasks.iter().map(|task| task.id.as_str()), "tasks")?;
        let capacity = checked_i32("capacity", problem.capacity)?;
        let duration_sum = checked_sum(
            "tasks.duration",
            problem.tasks.iter().map(|task| task.duration),
        )? as u64;
        let latest_bound = problem
            .tasks
            .iter()
            .flat_map(|task| {
                [
                    Some(task.earliest_start),
                    task.latest_start,
                    task.pinned_start,
                ]
            })
            .flatten()
            .max()
            .unwrap_or(0)
            .checked_add(duration_sum)
            .ok_or_else(|| CpError::overflow("schedule.horizon", u64::MAX))?;
        let horizon = checked_i32("schedule.horizon", latest_bound)?;
        Ok(Self {
            task_index,
            capacity,
            latest_bound,
            horizon,
        })
    }
}

struct ScheduleModel<'a> {
    problem: &'a ScheduleProblem,
    starts: Vec<DomainId>,
    makespan: DomainId,
    groups: BTreeMap<&'a str, Vec<usize>>,
    precedence_count: usize,
}

impl<'a> ScheduleModel<'a> {
    fn post(
        solver: &mut Solver,
        problem: &'a ScheduleProblem,
        bounds: &ScheduleBounds<'_>,
    ) -> Result<Self, CpError> {
        let starts = schedule_starts(solver, problem, bounds.latest_bound)?;
        let makespan = solver.new_named_bounded_integer(0, bounds.horizon, "schedule_makespan");

        let durations = problem
            .tasks
            .iter()
            .map(|task| checked_i32("tasks.duration", task.duration))
            .collect::<Result<Vec<_>, _>>()?;
        let demands = problem
            .tasks
            .iter()
            .map(|task| checked_i32("tasks.demand", task.demand))
            .collect::<Result<Vec<_>, _>>()?;

        if !starts.is_empty() {
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::cumulative(
                    starts.clone(),
                    durations.clone(),
                    demands,
                    bounds.capacity,
                    tag,
                ))
                .post();
        }
        let groups = post_disjunctive_groups(solver, problem, &starts, &durations);
        let precedence_count =
            post_precedences(solver, problem, &bounds.task_index, &starts, &durations);
        post_pinned_starts(solver, problem, &starts)?;

        for (start, duration) in starts.iter().zip(&durations) {
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::less_than_or_equals(
                    vec![start.scaled(1), makespan.scaled(-1)],
                    -*duration,
                    tag,
                ))
                .post();
        }
        Ok(Self {
            problem,
            starts,
            makespan,
            groups,
            precedence_count,
        })
    }

    fn constraint_slack(&self, scheduled: &[Value], makespan_value: u64) -> Vec<Value> {
        let problem = self.problem;
        let peak_usage = peak_usage(scheduled, problem);
        let mut constraints = vec![json!({
            "id": "capacity",
            "kind": "cumulative_capacity",
            "lhs": peak_usage,
            "rhs": problem.capacity,
            "slack": problem.capacity.saturating_sub(peak_usage),
        })];
        for (group, indices) in &self.groups {
            if indices.len() < 2 {
                continue;
            }
            constraints.push(disjunctive_slack(problem, scheduled, group, indices));
        }
        for task in &problem.tasks {
            push_task_slack(&mut constraints, task, scheduled, makespan_value);
        }
        constraints.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        constraints
    }
}

impl PostedModel for ScheduleModel<'_> {
    const DIRECTION: OptimisationDirection = OptimisationDirection::Minimise;
    const UNIT: ObjectiveUnit = ObjectiveUnit::RelativeTime;

    fn objective(&self) -> DomainId {
        self.makespan
    }

    fn work_units(&self) -> u64 {
        (self.starts.len()
            + 1
            + self.starts.len()
            + self.precedence_count
            + self
                .groups
                .values()
                .filter(|indices| indices.len() > 1)
                .count()
            + usize::from(!self.starts.is_empty())
            + self
                .problem
                .tasks
                .iter()
                .filter(|task| task.pinned_start.is_some())
                .count()) as u64
    }

    fn report(&self, solution: &Solution, fidelity: SolverFidelity, work_units: u64) -> RawOutcome {
        let mut scheduled = self
            .starts
            .iter()
            .zip(&self.problem.tasks)
            .map(|(start, task)| {
                let start = solution.get_integer_value(*start) as u64;
                json!({
                    "task_id": task.id,
                    "start": start,
                    "end": start + task.duration,
                })
            })
            .collect::<Vec<_>>();
        scheduled.sort_by(|left, right| left["task_id"].as_str().cmp(&right["task_id"].as_str()));
        let makespan_value = solution.get_integer_value(self.makespan) as u64;
        let constraints = self.constraint_slack(&scheduled, makespan_value);
        RawOutcome {
            fidelity,
            objective: Some(json!({ "kind": "makespan", "value": makespan_value })),
            solution: json!({ "tasks": scheduled, "makespan": makespan_value }),
            slack: json!({ "constraints": constraints }),
            work_units,
        }
    }
}

/// One start variable per task, bounded by its declared window.
fn schedule_starts(
    solver: &mut Solver,
    problem: &ScheduleProblem,
    latest_bound: u64,
) -> Result<Vec<DomainId>, CpError> {
    problem
        .tasks
        .iter()
        .enumerate()
        .map(|(index, task)| {
            let lower = checked_i32("tasks.earliest_start", task.earliest_start)?;
            let upper = checked_i32(
                "tasks.latest_start",
                task.latest_start.unwrap_or(latest_bound),
            )?;
            if lower > upper {
                return Err(CpError::invalid(
                    format!("tasks[{index}].latest_start"),
                    "must not be below earliest_start",
                ));
            }
            Ok(solver.new_named_bounded_integer(lower, upper, format!("schedule_{index}")))
        })
        .collect()
}

/// Groups tasks by disjunctive group and keeps each group of two or more from
/// overlapping. Returns every group, singletons included.
fn post_disjunctive_groups<'a>(
    solver: &mut Solver,
    problem: &'a ScheduleProblem,
    starts: &[DomainId],
    durations: &[i32],
) -> BTreeMap<&'a str, Vec<usize>> {
    let mut groups = BTreeMap::<&str, Vec<usize>>::new();
    for (index, task) in problem.tasks.iter().enumerate() {
        if let Some(group) = task.disjunctive_group.as_deref() {
            groups.entry(group).or_default().push(index);
        }
    }
    for indices in groups.values().filter(|indices| indices.len() > 1) {
        let tasks = indices
            .iter()
            .map(|&index| ArgDisjunctiveTask {
                start_time: starts[index],
                processing_time: durations[index],
            })
            .collect::<Vec<_>>();
        let tag = solver.new_constraint_tag();
        let _ = solver
            .add_constraint(pumpkin_solver::disjunctive_strict(tasks, tag))
            .post();
    }
    groups
}

/// Starts each task after its predecessors end. Returns how many were posted.
fn post_precedences(
    solver: &mut Solver,
    problem: &ScheduleProblem,
    task_index: &BTreeMap<&str, usize>,
    starts: &[DomainId],
    durations: &[i32],
) -> usize {
    let mut precedence_count = 0usize;
    for (task_index_value, task) in problem.tasks.iter().enumerate() {
        for predecessor in &task.precedences {
            let predecessor_index = task_index[predecessor.as_str()];
            let terms = vec![
                starts[predecessor_index].scaled(1),
                starts[task_index_value].scaled(-1),
            ];
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::less_than_or_equals(
                    terms,
                    -durations[predecessor_index],
                    tag,
                ))
                .post();
            precedence_count += 1;
        }
    }
    precedence_count
}

fn post_pinned_starts(
    solver: &mut Solver,
    problem: &ScheduleProblem,
    starts: &[DomainId],
) -> Result<(), CpError> {
    for (start, task) in starts.iter().zip(&problem.tasks) {
        if let Some(pinned_start) = task.pinned_start {
            let pinned_start = checked_i32("tasks.pinned_start", pinned_start)?;
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::equals(vec![*start], pinned_start, tag))
                .post();
        }
    }
    Ok(())
}

/// The smallest gap between consecutive members of one disjunctive group.
fn disjunctive_slack(
    problem: &ScheduleProblem,
    scheduled: &[Value],
    group: &str,
    indices: &[usize],
) -> Value {
    let mut intervals = indices
        .iter()
        .map(|index| {
            let task = &problem.tasks[*index];
            (
                schedule_start(scheduled, &task.id),
                schedule_end(scheduled, &task.id),
            )
        })
        .collect::<Vec<_>>();
    // Members that share a start already sit zero apart, so how such a tie is
    // ordered cannot change the minimum.
    intervals.sort_unstable();
    let minimum_gap = intervals
        .windows(2)
        .map(|pair| pair[1].0.saturating_sub(pair[0].1))
        .min()
        .expect("only a group of two or more members is reported");
    json!({
        "id": format!("disjunctive:{group}"),
        "kind": "disjunctive",
        "lhs": minimum_gap,
        "rhs": 0,
        "slack": minimum_gap,
    })
}

/// One task's precedence, pin and makespan residuals.
fn push_task_slack(
    constraints: &mut Vec<Value>,
    task: &ScheduleTask,
    scheduled: &[Value],
    makespan_value: u64,
) {
    let task_start = schedule_start(scheduled, &task.id);
    let task_end = schedule_end(scheduled, &task.id);
    for predecessor in &task.precedences {
        let predecessor_end = schedule_end(scheduled, predecessor);
        constraints.push(json!({
            "id": format!("precedence:{predecessor}->{}", task.id),
            "kind": "less_than_or_equal",
            "lhs": predecessor_end,
            "rhs": task_start,
            "slack": task_start.saturating_sub(predecessor_end),
        }));
    }
    if let Some(pinned_start) = task.pinned_start {
        constraints.push(json!({
            "id": format!("pinned_start:{}", task.id),
            "kind": "equality",
            "lhs": task_start,
            "rhs": pinned_start,
            "slack": task_start.abs_diff(pinned_start),
        }));
    }
    constraints.push(json!({
        "id": format!("makespan:{}", task.id),
        "kind": "less_than_or_equal",
        "lhs": task_end,
        "rhs": makespan_value,
        "slack": makespan_value.saturating_sub(task_end),
    }));
}

/// What an assignment problem admits before any variable is created.
struct AssignBounds {
    agent_upper: i32,
    objective_upper: i32,
    forbidden: BTreeSet<(usize, usize)>,
}

impl AssignBounds {
    fn of(problem: &AssignProblem) -> Result<Self, CpError> {
        validate_assign(problem)?;
        let task_index = index_unique(problem.tasks.iter().map(String::as_str), "tasks")?;
        let agent_index = index_unique(
            problem.agents.iter().map(|agent| agent.id.as_str()),
            "agents",
        )?;
        let agent_upper = i32::try_from(problem.agents.len() - 1)
            .map_err(|_| CpError::overflow("agents.len", problem.agents.len() as u64))?;
        let objective_upper = checked_sum(
            "agents.values_scaled",
            problem.tasks.iter().map(|task| {
                problem
                    .agents
                    .iter()
                    .map(|agent| agent.values_scaled.get(task).copied().unwrap_or(0))
                    .max()
                    .unwrap_or(0)
            }),
        )?;
        let forbidden = forbidden_pairs(problem, &task_index, &agent_index)?;
        Ok(Self {
            agent_upper,
            objective_upper,
            forbidden,
        })
    }
}

/// Forbidden `(task, agent)` pairs as positions, refusing an unknown id.
fn forbidden_pairs(
    problem: &AssignProblem,
    task_index: &BTreeMap<&str, usize>,
    agent_index: &BTreeMap<&str, usize>,
) -> Result<BTreeSet<(usize, usize)>, CpError> {
    problem
        .forbidden
        .iter()
        .map(|(task, agent)| {
            Ok((
                *task_index.get(task.as_str()).ok_or_else(|| {
                    CpError::invalid("forbidden", format!("unknown task `{task}`"))
                })?,
                *agent_index.get(agent.as_str()).ok_or_else(|| {
                    CpError::invalid("forbidden", format!("unknown agent `{agent}`"))
                })?,
            ))
        })
        .collect()
}

struct AssignModel<'a> {
    problem: &'a AssignProblem,
    forbidden: &'a BTreeSet<(usize, usize)>,
    assignments: Vec<DomainId>,
    objective: DomainId,
    choices: Vec<Vec<Literal>>,
    selected_values: Vec<DomainId>,
}

impl<'a> AssignModel<'a> {
    fn post(
        solver: &mut Solver,
        problem: &'a AssignProblem,
        bounds: &'a AssignBounds,
    ) -> Result<Self, CpError> {
        let assignments = problem
            .tasks
            .iter()
            .enumerate()
            .map(|(index, _)| {
                solver.new_named_bounded_integer(0, bounds.agent_upper, format!("assign_{index}"))
            })
            .collect::<Vec<_>>();
        let objective =
            solver.new_named_bounded_integer(0, bounds.objective_upper, "assign_objective");
        let mut choices = Vec::with_capacity(problem.tasks.len());
        let mut selected_values = Vec::with_capacity(problem.tasks.len());

        for (task_position, task) in problem.tasks.iter().enumerate() {
            let (task_choices, selected_value) = post_task_choice(
                solver,
                problem,
                assignments[task_position],
                task_position,
                task,
            )?;
            choices.push(task_choices);
            selected_values.push(selected_value);
        }

        for (agent_position, agent) in problem.agents.iter().enumerate() {
            let capacity = checked_i32("agents.capacity", agent.capacity)?;
            let terms = choices
                .iter()
                .map(|task_choices| task_choices[agent_position])
                .collect::<Vec<_>>();
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::less_than_or_equals(terms, capacity, tag))
                .post();
        }

        for &(task_position, agent_position) in &bounds.forbidden {
            let tag = solver.new_constraint_tag();
            let _ = solver.add_clause(
                [(!choices[task_position][agent_position]).get_true_predicate()],
                tag,
            );
        }

        let mut objective_terms = selected_values
            .iter()
            .map(|value| value.scaled(1))
            .collect::<Vec<_>>();
        objective_terms.push(objective.scaled(-1));
        let tag = solver.new_constraint_tag();
        let _ = solver
            .add_constraint(pumpkin_solver::equals(objective_terms, 0, tag))
            .post();
        Ok(Self {
            problem,
            forbidden: &bounds.forbidden,
            assignments,
            objective,
            choices,
            selected_values,
        })
    }

    fn constraint_slack(&self, solution: &Solution, objective_scaled: u64) -> Vec<Value> {
        let problem = self.problem;
        let agent_of = |task_position: usize| {
            solution.get_integer_value(self.assignments[task_position]) as usize
        };
        let mut constraints = problem
            .agents
            .iter()
            .enumerate()
            .map(|(agent_position, agent)| {
                let used = (0..self.assignments.len())
                    .filter(|task_position| agent_of(*task_position) == agent_position)
                    .count() as u64;
                json!({
                    "id": format!("capacity:{}", agent.id),
                    "kind": "less_than_or_equal",
                    "lhs": used,
                    "rhs": agent.capacity,
                    "slack": agent.capacity.saturating_sub(used),
                })
            })
            .collect::<Vec<_>>();
        for (task_position, task) in problem.tasks.iter().enumerate() {
            constraints.extend(self.selection_slack(solution, task_position, task));
        }
        for &(task_position, agent_position) in self.forbidden {
            let task = &problem.tasks[task_position];
            let agent = &problem.agents[agent_position].id;
            let selected = agent_of(task_position) == agent_position;
            constraints.push(json!({
                "id": format!("forbidden:{task}:{agent}"),
                "kind": "less_than_or_equal",
                "lhs": u8::from(selected),
                "rhs": 0,
                "slack": u8::from(!selected),
            }));
        }
        let selected_value_sum = self
            .selected_values
            .iter()
            .map(|value| solution.get_integer_value(*value) as u64)
            .sum::<u64>();
        constraints.push(json!({
            "id": "objective_definition",
            "kind": "equality",
            "lhs": selected_value_sum,
            "rhs": objective_scaled,
            "slack": selected_value_sum.abs_diff(objective_scaled),
        }));
        constraints.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        constraints
    }

    /// One task's choice and element residuals.
    fn selection_slack(&self, solution: &Solution, task_position: usize, task: &str) -> [Value; 2] {
        let problem = self.problem;
        let assigned_position =
            solution.get_integer_value(self.assignments[task_position]) as usize;
        let selected_choice_position = self.choices[task_position]
            .iter()
            .position(|choice| solution.get_literal_value(*choice))
            .unwrap_or(problem.agents.len());
        let selected_value = solution.get_integer_value(self.selected_values[task_position]) as u64;
        let element_value = problem.agents[assigned_position]
            .values_scaled
            .get(task)
            .copied()
            .unwrap_or(0);
        [
            json!({
                "id": format!("selection:{task}"),
                "kind": "equality",
                "lhs": assigned_position,
                "rhs": selected_choice_position,
                "slack": assigned_position.abs_diff(selected_choice_position),
            }),
            json!({
                "id": format!("element_value:{task}"),
                "kind": "equality",
                "lhs": selected_value,
                "rhs": element_value,
                "slack": selected_value.abs_diff(element_value),
            }),
        ]
    }
}

impl PostedModel for AssignModel<'_> {
    const DIRECTION: OptimisationDirection = OptimisationDirection::Maximise;
    const UNIT: ObjectiveUnit = ObjectiveUnit::ValueScaled;

    fn objective(&self) -> DomainId {
        self.objective
    }

    fn work_units(&self) -> u64 {
        let problem = self.problem;
        (self.assignments.len()
            + 1
            + problem.tasks.len() * problem.agents.len() * 2
            + self.selected_values.len()
            + problem.agents.len()
            + self.forbidden.len()
            + 1) as u64
    }

    fn report(&self, solution: &Solution, fidelity: SolverFidelity, work_units: u64) -> RawOutcome {
        let problem = self.problem;
        let mut assignment_output = self
            .assignments
            .iter()
            .zip(&problem.tasks)
            .map(|(assignment, task)| {
                let agent_position = solution.get_integer_value(*assignment) as usize;
                let agent = &problem.agents[agent_position];
                json!({
                    "task_id": task,
                    "agent_id": agent.id,
                    "value_scaled": agent.values_scaled.get(task).copied().unwrap_or(0),
                })
            })
            .collect::<Vec<_>>();
        assignment_output
            .sort_by(|left, right| left["task_id"].as_str().cmp(&right["task_id"].as_str()));
        let objective_scaled = solution.get_integer_value(self.objective) as u64;
        RawOutcome {
            fidelity,
            objective: Some(scaled_objective(objective_scaled)),
            solution: json!({ "assignments": assignment_output }),
            slack: json!({ "constraints": self.constraint_slack(solution, objective_scaled) }),
            work_units,
        }
    }
}

/// One task's choice literals, reified against its assignment, and the
/// element variable holding the value its chosen agent scores.
fn post_task_choice(
    solver: &mut Solver,
    problem: &AssignProblem,
    assignment: DomainId,
    task_position: usize,
    task: &str,
) -> Result<(Vec<Literal>, DomainId), CpError> {
    let task_choices = problem
        .agents
        .iter()
        .enumerate()
        .map(|(agent_position, _)| {
            let choice =
                solver.new_named_literal(format!("assign_{task_position}_{agent_position}"));
            let tag = solver.new_constraint_tag();
            let _ = solver
                .add_constraint(pumpkin_solver::equals(
                    vec![assignment.offset(-(agent_position as i32))],
                    0,
                    tag,
                ))
                .reify(choice);
            choice
        })
        .collect::<Vec<_>>();
    let tag = solver.new_constraint_tag();
    let _ = solver.add_clause(
        task_choices
            .iter()
            .map(|choice| choice.get_true_predicate()),
        tag,
    );

    let score_values = problem
        .agents
        .iter()
        .map(|agent| agent.values_scaled.get(task).copied().unwrap_or(0))
        .collect::<Vec<_>>();
    let min_score = checked_i32(
        "agents.values_scaled",
        score_values.iter().copied().min().unwrap_or(0),
    )?;
    let max_score = checked_i32(
        "agents.values_scaled",
        score_values.iter().copied().max().unwrap_or(0),
    )?;
    let score_variables = score_values
        .iter()
        .enumerate()
        .map(|(agent_position, score)| {
            checked_i32("agents.values_scaled", *score).map(|score| {
                solver.new_named_bounded_integer(
                    score,
                    score,
                    format!("score_{task_position}_{agent_position}"),
                )
            })
        })
        .collect::<Result<Vec<_>, CpError>>()?;
    let selected_value = solver.new_named_bounded_integer(
        min_score,
        max_score,
        format!("selected_score_{task_position}"),
    );
    let tag = solver.new_constraint_tag();
    let _ = solver
        .add_constraint(pumpkin_solver::element(
            assignment,
            score_variables,
            selected_value,
            tag,
        ))
        .post();
    Ok((task_choices, selected_value))
}

#[derive(Debug)]
struct RawOutcome {
    fidelity: SolverFidelity,
    objective: Option<Value>,
    solution: Value,
    slack: Value,
    work_units: u64,
}

impl RawOutcome {
    /// A search that reached a verdict without leaving a candidate: it reports
    /// no objective and has nothing whose residuals could be recorded.
    fn empty(fidelity: SolverFidelity, work_units: u64) -> Self {
        Self {
            fidelity,
            objective: None,
            solution: json!({}),
            slack: json!({ "constraints": [] }),
            work_units,
        }
    }

    fn finish(
        self,
        template: &str,
        proof: Vec<u8>,
        time_limit_ms: u64,
    ) -> Result<CpOutcome, CpError> {
        // The projection's certificate axis is the rule: an artifact is stored
        // exactly when the receipt will claim one exists, so a verdict that
        // carried no conclusion publishes no artifact to be mistaken for one.
        let proof = if self.fidelity.certificate == CertificateReport::StoredUnchecked {
            Some(store_proof_artifact(&proof)?)
        } else {
            None
        };
        Ok(CpOutcome {
            status: self.fidelity.status(),
            fidelity: self.fidelity,
            template: template.to_string(),
            objective: self.objective,
            solution: self.solution,
            constraint_slack: self.slack,
            proof,
            work_units: self.work_units,
            time_limit_ms,
        })
    }
}

fn optimise(
    solver: &mut Solver,
    objective: DomainId,
    direction: OptimisationDirection,
    time_limit_ms: u64,
) -> (SolverTermination, Option<Solution>) {
    fn continue_search(
        _: &Solver,
        _: SolutionReference<'_>,
        _: &DefaultBrancher,
        _: &ResolutionResolver,
    ) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    let mut brancher = solver.default_brancher();
    let mut resolver = ResolutionResolver::default();
    let mut termination = TimeBudget::starting_now(Duration::from_millis(time_limit_ms));
    let result = solver.optimise(
        &mut brancher,
        &mut termination,
        &mut resolver,
        LinearSatUnsat::new(direction, objective, continue_search),
    );
    classify_search(result, time_limit_ms)
}

fn classify_search(
    result: OptimisationResult<()>,
    time_limit_ms: u64,
) -> (SolverTermination, Option<Solution>) {
    let timed_out = SolverTermination::LimitReached {
        limit: SolverLimit::TimeMs {
            value: time_limit_ms,
        },
    };
    match result {
        OptimisationResult::Optimal(solution) => (SolverTermination::Optimal, Some(solution)),
        // Linear SAT-UNSAT returns a satisfactory solution only when an
        // improvement search was cut short, so the declared time budget is
        // what stopped this run; the incumbent is not a claim about optimality.
        OptimisationResult::Satisfiable(solution) => (timed_out, Some(solution)),
        // The shipped solution callback always continues, so a break can only
        // originate there; naming it separately stops a future callback from
        // being reported as a time limit.
        OptimisationResult::Stopped(solution, ()) => (
            SolverTermination::LimitReached {
                limit: SolverLimit::Callback,
            },
            Some(solution),
        ),
        OptimisationResult::Unsatisfiable => (SolverTermination::Infeasible, None),
        // In Pumpkin 0.3 LSU, `Unknown` comes specifically from the first
        // satisfaction search timing out. No other termination condition is
        // installed, and unlike `Satisfiable` there is no incumbent.
        OptimisationResult::Unknown => (timed_out, None),
    }
}

fn with_proof<T: Serialize, R>(
    problem: &T,
    run: impl FnOnce(&mut Solver) -> Result<R, CpError>,
) -> Result<(R, Vec<u8>), CpError> {
    let model_bytes = serde_json::to_vec(problem)
        .map_err(|error| CpError::backend("proof", error.to_string()))?;
    let sequence = PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let (directory, path) = proof_path(&sha256_hex(&model_bytes), sequence)?;
    let proof_log =
        ProofLog::cp(&path, true).map_err(|error| CpError::backend("proof", error.to_string()))?;
    let mut solver = Solver::with_options(SolverOptions {
        proof_log,
        ..SolverOptions::default()
    });

    let result = run(&mut solver);
    drop(solver);
    let proof_result =
        fs::read(&path).map_err(|error| CpError::backend("proof", error.to_string()));
    let _ = fs::remove_file(&path);
    let _ = fs::remove_dir(&directory);
    let result = result?;
    Ok((result, proof_result?))
}

fn proof_path(model_hash: &str, sequence: u64) -> Result<(PathBuf, PathBuf), CpError> {
    let directory = std::env::temp_dir().join(format!(
        "compute-offload-pumpkin-{}-{sequence}",
        std::process::id()
    ));
    create_private_directory(&directory, "proof")?;
    let path = directory.join(format!("{model_hash}.drcp"));
    Ok((directory, path))
}

#[cfg(unix)]
fn create_private_directory(path: &std::path::Path, stage: &'static str) -> Result<(), CpError> {
    try_create_private_directory(path).map_err(|error| CpError::backend(stage, error.to_string()))
}

#[cfg(unix)]
fn try_create_private_directory(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)
}

#[cfg(not(unix))]
fn create_private_directory(_path: &std::path::Path, stage: &'static str) -> Result<(), CpError> {
    Err(CpError::backend(
        stage,
        "proof artifacts require Unix owner-only directory permissions",
    ))
}

#[cfg(unix)]
fn set_private_permissions(path: &std::path::Path) -> Result<(), CpError> {
    use std::os::unix::fs::PermissionsExt as _;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| CpError::backend("proof_artifact", error.to_string()))
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &std::path::Path) -> Result<(), CpError> {
    Err(CpError::backend(
        "proof_artifact",
        "proof artifacts require Unix owner-only directory permissions",
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn sha256_ref(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

fn proof_artifact_root() -> Result<PathBuf, CpError> {
    if let Some(path) = std::env::var_os(PROOF_ARTIFACT_DIR_ENV).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = DEFAULT_PROOF_ARTIFACT_ROOT.get() {
        return Ok(path.clone());
    }
    allocate_proof_artifact_root()
}

/// Creates a fresh private directory as the process-wide default root, moving
/// past a name that already exists.
fn allocate_proof_artifact_root() -> Result<PathBuf, CpError> {
    for _ in 0..100 {
        let sequence = PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "compute-offload-proof-artifacts-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        match try_create_private_directory(&path) {
            Ok(()) => return adopt_proof_artifact_root(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(CpError::backend("proof_artifact", error.to_string()));
            }
        }
    }
    Err(CpError::backend(
        "proof_artifact",
        "could not allocate a private artifact root",
    ))
}

/// Installs `path` as the default root, or, when another thread installed one
/// first, removes it and uses theirs.
fn adopt_proof_artifact_root(path: PathBuf) -> Result<PathBuf, CpError> {
    if DEFAULT_PROOF_ARTIFACT_ROOT.set(path.clone()).is_ok() {
        return Ok(path);
    }
    let _ = fs::remove_dir(&path);
    DEFAULT_PROOF_ARTIFACT_ROOT
        .get()
        .cloned()
        .ok_or_else(|| CpError::backend("proof_artifact", "artifact root initialization raced"))
}

fn proof_artifact_path(content_ref: &str) -> Result<PathBuf, CpError> {
    let digest = content_ref
        .strip_prefix("sha256:")
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            CpError::backend(
                "proof_artifact",
                format!("invalid content reference `{content_ref}`"),
            )
        })?;
    Ok(proof_artifact_root()?
        .join("sha256")
        .join(format!("{digest}.drcp")))
}

fn ensure_artifact_directory(directory: &std::path::Path) -> Result<(), CpError> {
    fs::create_dir_all(directory)
        .map_err(|error| CpError::backend("proof_artifact", error.to_string()))?;
    let metadata = fs::symlink_metadata(directory)
        .map_err(|error| CpError::backend("proof_artifact", error.to_string()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(CpError::backend(
            "proof_artifact",
            "artifact directory must be a real directory, not a symlink",
        ));
    }
    set_private_permissions(directory)
}

fn store_proof_artifact(content: &[u8]) -> Result<ProofArtifactRef, CpError> {
    let reference = ProofArtifactRef {
        content_ref: sha256_ref(content),
        media_type: PROOF_MEDIA_TYPE.to_string(),
        byte_len: content.len() as u64,
    };
    let path = proof_artifact_path(&reference.content_ref)?;
    let directory = path.parent().ok_or_else(|| {
        CpError::backend("proof_artifact", "artifact path has no parent directory")
    })?;
    ensure_artifact_directory(directory)?;
    let sequence = PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(
        ".{}.{}.{sequence}.tmp",
        sha256_hex(content),
        std::process::id()
    ));
    write_new_file(&temporary, content)?;
    publish_proof_artifact(&temporary, &path, reference, content)
}

/// Writes `content` to a file that must not exist yet, removing it again if
/// the write does not reach the disk.
fn write_new_file(temporary: &std::path::Path, content: &[u8]) -> Result<(), CpError> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|error| CpError::backend("proof_artifact", error.to_string()))?;
    if let Err(error) = file.write_all(content).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(temporary);
        return Err(CpError::backend("proof_artifact", error.to_string()));
    }
    Ok(())
}

/// Moves a written artifact to its content address and reads it back through
/// the same checks a later load applies.
fn publish_proof_artifact(
    temporary: &std::path::Path,
    path: &std::path::Path,
    reference: ProofArtifactRef,
    content: &[u8],
) -> Result<ProofArtifactRef, CpError> {
    fs::rename(temporary, path).map_err(|error| {
        let _ = fs::remove_file(temporary);
        CpError::backend("proof_artifact", error.to_string())
    })?;
    let stored = load_proof_artifact(&reference)?;
    if stored != content {
        return Err(CpError::backend(
            "proof_artifact",
            format!("stored bytes do not match {}", reference.content_ref),
        ));
    }
    Ok(reference)
}

/// Retrieve a DRCP artifact and verify its declared byte length and SHA-256
/// content address before returning any bytes to the caller.
pub fn load_proof_artifact(reference: &ProofArtifactRef) -> Result<Vec<u8>, CpError> {
    if reference.media_type != PROOF_MEDIA_TYPE {
        return Err(CpError::backend(
            "proof_artifact",
            format!("unsupported proof media type `{}`", reference.media_type),
        ));
    }
    let path = proof_artifact_path(&reference.content_ref)?;
    let content = fs::read(&path).map_err(|error| {
        CpError::backend(
            "proof_artifact",
            format!("failed to read {}: {error}", path.display()),
        )
    })?;
    if content.len() as u64 != reference.byte_len {
        return Err(CpError::backend(
            "proof_artifact",
            format!(
                "byte length mismatch for {}: expected {}, found {}",
                reference.content_ref,
                reference.byte_len,
                content.len()
            ),
        ));
    }
    let observed = sha256_ref(&content);
    if observed != reference.content_ref {
        return Err(CpError::backend(
            "proof_artifact",
            format!(
                "hash mismatch for {}: observed {observed}",
                reference.content_ref
            ),
        ));
    }
    Ok(content)
}

fn checked_i32(field: &str, value: u64) -> Result<i32, CpError> {
    i32::try_from(value).map_err(|_| CpError::overflow(field, value))
}

fn checked_sum(field: &str, values: impl IntoIterator<Item = u64>) -> Result<i32, CpError> {
    let value = values.into_iter().try_fold(0u64, |total, value| {
        total
            .checked_add(value)
            .ok_or_else(|| CpError::overflow(field, u64::MAX))
    })?;
    checked_i32(field, value)
}

fn index_unique<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    field: &str,
) -> Result<BTreeMap<&'a str, usize>, CpError> {
    let mut index = BTreeMap::new();
    for (position, id) in ids.into_iter().enumerate() {
        if id.is_empty() {
            return Err(CpError::invalid(field, "ids must not be empty"));
        }
        if index.insert(id, position).is_some() {
            return Err(CpError::invalid(field, format!("duplicate id `{id}`")));
        }
    }
    Ok(index)
}

fn validate_pack(problem: &PackProblem) -> Result<(), CpError> {
    let _ = checked_i32("budget", problem.budget)?;
    let _ = index_unique(problem.items.iter().map(|item| item.id.as_str()), "items")?;
    for item in &problem.items {
        let _ = checked_i32("items.cost", item.cost)?;
        let _ = checked_i32("items.value_scaled", item.value_scaled)?;
    }
    Ok(())
}

fn collect_exclusions(
    problem: &PackProblem,
    item_index: &BTreeMap<&str, usize>,
) -> Result<BTreeSet<(usize, usize)>, CpError> {
    let mut exclusions = BTreeSet::new();
    for (left, item) in problem.items.iter().enumerate() {
        for excluded in &item.excludes {
            let right = *item_index.get(excluded.as_str()).ok_or_else(|| {
                CpError::invalid(
                    format!("items[{left}].excludes"),
                    format!("unknown item `{excluded}`"),
                )
            })?;
            exclusions.insert(if left <= right {
                (left, right)
            } else {
                (right, left)
            });
        }
    }
    Ok(exclusions)
}

fn validate_schedule(problem: &ScheduleProblem) -> Result<(), CpError> {
    let task_index = index_unique(problem.tasks.iter().map(|task| task.id.as_str()), "tasks")?;
    let _ = checked_i32("capacity", problem.capacity)?;
    for (index, task) in problem.tasks.iter().enumerate() {
        validate_schedule_task(index, task, &task_index)?;
    }
    Ok(())
}

/// Every declared time and amount fits the solver domain, and every
/// predecessor names a task.
fn validate_schedule_task(
    index: usize,
    task: &ScheduleTask,
    task_index: &BTreeMap<&str, usize>,
) -> Result<(), CpError> {
    let fields = [
        ("tasks.duration", Some(task.duration)),
        ("tasks.demand", Some(task.demand)),
        ("tasks.earliest_start", Some(task.earliest_start)),
        ("tasks.latest_start", task.latest_start),
        ("tasks.pinned_start", task.pinned_start),
    ];
    for (field, value) in fields {
        if let Some(value) = value {
            let _ = checked_i32(field, value)?;
        }
    }
    match task
        .precedences
        .iter()
        .find(|predecessor| !task_index.contains_key(predecessor.as_str()))
    {
        Some(predecessor) => Err(CpError::invalid(
            format!("tasks[{index}].precedences"),
            format!("unknown task `{predecessor}`"),
        )),
        None => Ok(()),
    }
}

fn validate_assign(problem: &AssignProblem) -> Result<(), CpError> {
    let _ = index_unique(problem.tasks.iter().map(String::as_str), "tasks")?;
    let _ = index_unique(
        problem.agents.iter().map(|agent| agent.id.as_str()),
        "agents",
    )?;
    if !problem.tasks.is_empty() && problem.agents.is_empty() {
        return Err(CpError::invalid(
            "agents",
            "at least one agent is required when tasks are present",
        ));
    }
    if problem.tasks.is_empty() {
        return Err(CpError::invalid(
            "tasks",
            "at least one task is required for optimisation",
        ));
    }
    for agent in &problem.agents {
        validate_agent(agent, &problem.tasks)?;
    }
    Ok(())
}

/// An agent's capacity and values fit the solver domain, and it values only
/// declared tasks.
fn validate_agent(agent: &Agent, tasks: &[String]) -> Result<(), CpError> {
    let _ = checked_i32("agents.capacity", agent.capacity)?;
    for (task, value) in &agent.values_scaled {
        if !tasks.contains(task) {
            return Err(CpError::invalid(
                "agents.values_scaled",
                format!("unknown task `{task}`"),
            ));
        }
        let _ = checked_i32("agents.values_scaled", *value)?;
    }
    Ok(())
}

fn scaled_objective(value_scaled: u64) -> Value {
    json!({
        "kind": "value",
        "scaled": value_scaled,
        "scale_factor": INTEGER_SCALE_FACTOR,
        "decimal": format_scaled(value_scaled),
    })
}

fn format_scaled(value_scaled: u64) -> String {
    format!(
        "{}.{:03}",
        value_scaled / INTEGER_SCALE_FACTOR,
        value_scaled % INTEGER_SCALE_FACTOR
    )
}

fn schedule_start(scheduled: &[Value], task_id: &str) -> u64 {
    schedule_bound(scheduled, task_id, "start")
}

fn schedule_end(scheduled: &[Value], task_id: &str) -> u64 {
    schedule_bound(scheduled, task_id, "end")
}

/// One bound (`start` or `end`) of a scheduled task's row, or 0 when absent.
fn schedule_bound(scheduled: &[Value], task_id: &str, bound: &str) -> u64 {
    scheduled
        .iter()
        .find(|entry| entry["task_id"] == task_id)
        .and_then(|entry| entry[bound].as_u64())
        .unwrap_or(0)
}

fn peak_usage(scheduled: &[Value], problem: &ScheduleProblem) -> u64 {
    let events = scheduled
        .iter()
        .flat_map(|entry| [entry["start"].as_u64(), entry["end"].as_u64()])
        .flatten()
        .collect::<BTreeSet<_>>();
    events
        .iter()
        .map(|time| {
            problem
                .tasks
                .iter()
                .filter(|task| {
                    let start = schedule_start(scheduled, &task.id);
                    let end = schedule_end(scheduled, &task.id);
                    start <= *time && *time < end
                })
                .map(|task| task.demand)
                .sum::<u64>()
        })
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_item(id: &str, cost: u64, value_scaled: u64) -> PackItem {
        PackItem {
            id: id.to_string(),
            cost,
            value_scaled,
            pinned: false,
            excludes: vec![],
        }
    }

    fn schedule_task(id: &str, duration: u64) -> ScheduleTask {
        ScheduleTask {
            id: id.to_string(),
            duration,
            demand: 1,
            earliest_start: 0,
            latest_start: None,
            pinned_start: None,
            precedences: vec![],
            disjunctive_group: None,
        }
    }

    fn agent(id: &str, capacity: u64, values: &[(&str, u64)]) -> Agent {
        Agent {
            id: id.to_string(),
            capacity,
            values_scaled: values
                .iter()
                .map(|(task, value)| ((*task).to_string(), *value))
                .collect(),
        }
    }

    #[test]
    fn pack_known_optimum_and_slack() {
        let problem = PackProblem {
            items: vec![
                pack_item("a", 3, 5_000),
                pack_item("b", 2, 3_000),
                pack_item("c", 4, 6_000),
            ],
            budget: 5,
        };
        let outcome = PumpkinBackend::default().optimise_pack(&problem).unwrap();

        assert_eq!(outcome.status, CpStatus::Optimal);
        assert_eq!(outcome.objective.as_ref().unwrap()["scaled"], 8_000);
        assert_eq!(outcome.objective.as_ref().unwrap()["decimal"], "8.000");
        assert_eq!(outcome.solution["chosen"], json!(["a", "b"]));
        assert_eq!(outcome.solution["remaining_budget"], 0);
        assert!(outcome
            .proof
            .as_ref()
            .is_some_and(|proof| proof.content_ref.starts_with("sha256:")));
        assert_eq!(outcome.constraint_slack["constraints"][0]["id"], "budget");
        assert_eq!(outcome.constraint_slack["constraints"][0]["slack"], 0);
        // A reported optimum is its own exact bracket, so the gap is zero
        // without a tolerance, and this arm's residuals and stored artifact are
        // what the backend actually supplied.
        assert_eq!(outcome.fidelity.termination, SolverTermination::Optimal);
        assert_eq!(
            outcome.fidelity.solution_availability,
            SolutionAvailability::Available
        );
        assert_eq!(
            outcome.fidelity.gap,
            GapReport::Exact {
                absolute: 0,
                unit: ObjectiveUnit::ValueScaled,
            }
        );
        assert_eq!(outcome.fidelity.residuals, ResidualReport::Recorded);
        assert_eq!(
            outcome.fidelity.certificate,
            CertificateReport::StoredUnchecked
        );
    }

    #[test]
    fn pack_infeasible_emits_content_addressed_proof() {
        let mut item = pack_item("pinned", 6, 2_000);
        item.pinned = true;
        let outcome = PumpkinBackend::default()
            .optimise_pack(&PackProblem {
                items: vec![item],
                budget: 5,
            })
            .unwrap();

        assert_eq!(outcome.status, CpStatus::Infeasible);
        // A proved infeasibility carries no candidate and no objective, which is
        // why it publishes no residual list and no gap, while still carrying the
        // certificate of the proof.
        assert_eq!(
            outcome.fidelity.solution_availability,
            SolutionAvailability::ProvenNone
        );
        assert_eq!(outcome.fidelity.gap, GapReport::NotApplicable);
        assert_eq!(outcome.fidelity.residuals, ResidualReport::NotApplicable);
        let proof = outcome.proof.unwrap();
        let content = load_proof_artifact(&proof).unwrap();
        assert_eq!(proof.content_ref, sha256_ref(&content));
        assert_eq!(proof.byte_len, content.len() as u64);
        assert!(!content.is_empty());
        let serialized = serde_json::to_value(&proof).unwrap();
        assert!(serialized.get("content").is_none());
    }

    #[test]
    fn proof_retrieval_rejects_hash_mismatch() {
        let content = format!(
            "drcp-integrity-{}-{}",
            std::process::id(),
            PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )
        .into_bytes();
        let reference = store_proof_artifact(&content).unwrap();
        let path = proof_artifact_path(&reference.content_ref).unwrap();
        let mut tampered = content.clone();
        tampered[0] ^= 1;
        fs::write(&path, &tampered).unwrap();

        let error = load_proof_artifact(&reference).unwrap_err();
        assert_eq!(error.code, CpErrorCode::BackendFailure);
        assert!(error.message.contains("hash mismatch"));

        fs::write(&path, &content).unwrap();
        assert_eq!(load_proof_artifact(&reference).unwrap(), content);
    }

    #[test]
    fn concurrent_proof_publication_is_content_addressed() {
        let content = format!(
            "drcp-concurrent-{}-{}",
            std::process::id(),
            PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )
        .into_bytes();
        let handles = (0..8)
            .map(|_| {
                let content = content.clone();
                std::thread::spawn(move || store_proof_artifact(&content).unwrap())
            })
            .collect::<Vec<_>>();
        let references = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();

        assert!(references
            .iter()
            .all(|reference| reference == &references[0]));
        assert_eq!(load_proof_artifact(&references[0]).unwrap(), content);
    }

    #[cfg(unix)]
    #[test]
    fn artifact_directory_rejects_a_symlink() {
        use std::os::unix::fs::symlink;

        let sequence = PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "compute-offload-proof-symlink-test-{}-{sequence}",
            std::process::id()
        ));
        let target = base.join("target");
        let link = base.join("link");
        fs::create_dir(&base).unwrap();
        fs::create_dir(&target).unwrap();
        symlink(&target, &link).unwrap();

        let error = ensure_artifact_directory(&link).unwrap_err();

        assert_eq!(error.code, CpErrorCode::BackendFailure);
        assert!(error.message.contains("not a symlink"));
        fs::remove_file(&link).unwrap();
        fs::remove_dir(&target).unwrap();
        fs::remove_dir(&base).unwrap();
    }

    #[test]
    fn pinned_pack_item_can_force_suboptimal_feasible_choice() {
        let mut pinned = pack_item("pinned", 4, 1_000);
        pinned.pinned = true;
        let outcome = PumpkinBackend::default()
            .optimise_pack(&PackProblem {
                items: vec![pinned, pack_item("valuable", 5, 10_000)],
                budget: 5,
            })
            .unwrap();

        assert_eq!(outcome.status, CpStatus::Optimal);
        assert_eq!(outcome.solution["chosen"], json!(["pinned"]));
        assert_eq!(outcome.objective.unwrap()["scaled"], 1_000);
    }

    #[test]
    fn schedule_known_optimum_uses_precedence_and_disjunctive_global() {
        let mut first = schedule_task("first", 3);
        first.disjunctive_group = Some("machine".to_string());
        let mut second = schedule_task("second", 2);
        second.precedences = vec!["first".to_string()];
        second.disjunctive_group = Some("machine".to_string());
        let outcome = PumpkinBackend::default()
            .optimise_schedule(&ScheduleProblem {
                tasks: vec![first, second],
                capacity: 2,
            })
            .unwrap();

        assert_eq!(outcome.status, CpStatus::Optimal);
        assert_eq!(outcome.objective.unwrap()["value"], 5);
        assert_eq!(outcome.solution["tasks"][0]["start"], 0);
        assert_eq!(outcome.solution["tasks"][1]["start"], 3);
        let ids = outcome.constraint_slack["constraints"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "capacity",
                "disjunctive:machine",
                "makespan:first",
                "makespan:second",
                "precedence:first->second",
            ]
        );
    }

    #[test]
    fn schedule_infeasible_when_pins_exceed_capacity() {
        let mut first = schedule_task("first", 2);
        first.pinned_start = Some(0);
        let mut second = schedule_task("second", 2);
        second.pinned_start = Some(0);
        let outcome = PumpkinBackend::default()
            .optimise_schedule(&ScheduleProblem {
                tasks: vec![first, second],
                capacity: 1,
            })
            .unwrap();

        assert_eq!(outcome.status, CpStatus::Infeasible);
        assert!(outcome.proof.is_some());
    }

    #[test]
    fn assign_known_optimum_uses_element_scores() {
        let outcome = PumpkinBackend::default()
            .optimise_assign(&AssignProblem {
                tasks: vec!["t1".to_string(), "t2".to_string()],
                agents: vec![
                    agent("a", 1, &[("t1", 5_000), ("t2", 1_000)]),
                    agent("b", 1, &[("t1", 2_000), ("t2", 4_000)]),
                ],
                forbidden: vec![],
            })
            .unwrap();

        assert_eq!(outcome.status, CpStatus::Optimal);
        assert_eq!(outcome.objective.unwrap()["scaled"], 9_000);
        assert_eq!(outcome.solution["assignments"][0]["agent_id"], "a");
        assert_eq!(outcome.solution["assignments"][1]["agent_id"], "b");
        let ids = outcome.constraint_slack["constraints"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "capacity:a",
                "capacity:b",
                "element_value:t1",
                "element_value:t2",
                "objective_definition",
                "selection:t1",
                "selection:t2",
            ]
        );
        let constraints = outcome.constraint_slack["constraints"].as_array().unwrap();
        assert!(constraints.iter().all(|row| row["slack"] == 0));
        let t1_value = constraints
            .iter()
            .find(|row| row["id"] == "element_value:t1")
            .unwrap();
        assert_eq!(t1_value["lhs"], 5_000);
        assert_eq!(t1_value["rhs"], 5_000);
    }

    #[test]
    fn assign_infeasible_when_all_capacities_are_zero() {
        let outcome = PumpkinBackend::default()
            .optimise_assign(&AssignProblem {
                tasks: vec!["t1".to_string()],
                agents: vec![agent("a", 0, &[("t1", 5_000)])],
                forbidden: vec![],
            })
            .unwrap();

        assert_eq!(outcome.status, CpStatus::Infeasible);
        assert!(outcome.proof.is_some());
    }

    #[test]
    fn same_problem_has_identical_solution_and_proof() {
        let problem = PackProblem {
            items: vec![pack_item("a", 1, 2_000), pack_item("b", 1, 1_000)],
            budget: 1,
        };
        let first = PumpkinBackend::default().optimise_pack(&problem).unwrap();
        let second = PumpkinBackend::default().optimise_pack(&problem).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn same_operation_has_identical_serialized_receipt() {
        let problem = PackProblem {
            items: vec![pack_item("a", 1, 2_000), pack_item("b", 1, 1_000)],
            budget: 1,
        };
        let mut operation = Operation::new("deterministic", OperationKind::ConstraintOptimize);
        operation.input_key = serde_json::to_value(ConstraintOptimizeInput::Pack(problem)).unwrap();
        let executor = ConstraintOptimizeExecutor::default();

        let first = executor.execute(&operation, &ExecutionContext::default());
        let second = executor.execute(&operation, &ExecutionContext::default());

        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&second).unwrap()
        );
        assert_eq!(first.receipt_hash, second.receipt_hash);
    }

    #[test]
    fn zero_budget_terminates_without_claiming_optimality() {
        let problem = PackProblem {
            items: (0..128)
                .map(|index| pack_item(&format!("item-{index}"), 1, index + 1))
                .collect(),
            budget: 64,
        };
        let started = std::time::Instant::now();

        let outcome = PumpkinBackend::with_time_limit_ms(0)
            .optimise_pack(&problem)
            .unwrap();

        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            outcome.fidelity.termination,
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs { value: 0 },
            }
        );
        assert_eq!(outcome.status, CpStatus::Unknown);
        assert_eq!(
            outcome.fidelity.solution_availability,
            SolutionAvailability::Undetermined
        );
        assert!(outcome.objective.is_none());
        assert_eq!(outcome.time_limit_ms, 0);
        assert!(outcome.proof.is_none());
        assert_eq!(outcome.fidelity.certificate, CertificateReport::Absent);
        assert!(!matches!(outcome.fidelity.gap, GapReport::Exact { .. }));
    }

    #[test]
    fn pumpkin_preserves_a_real_incumbent_when_improvement_times_out() {
        use pumpkin_solver::core::termination::TerminationCondition;
        use std::cell::Cell;

        // Trip the engine's termination condition after its real first
        // solution, without depending on the speed of the test runner.
        struct StopAfterIncumbent<'a>(&'a Cell<bool>);
        impl TerminationCondition for StopAfterIncumbent<'_> {
            fn should_stop(&mut self) -> bool {
                self.0.get()
            }
        }

        let mut solver = Solver::default();
        let objective = solver.new_bounded_integer(0, 3);
        let incumbent = Cell::new(None);
        let deadline = Cell::new(false);
        let callback = |_: &Solver,
                        solution: SolutionReference<'_>,
                        _: &DefaultBrancher,
                        _: &ResolutionResolver| {
            incumbent.set(Some(solution.get_integer_value(objective)));
            deadline.set(true);
            ControlFlow::Continue(())
        };
        let mut brancher = solver.default_brancher();
        let result = solver.optimise(
            &mut brancher,
            &mut StopAfterIncumbent(&deadline),
            &mut ResolutionResolver::default(),
            LinearSatUnsat::new(OptimisationDirection::Maximise, objective, callback),
        );
        assert!(matches!(result, OptimisationResult::Satisfiable(_)));
        let (termination, solution) = classify_search(result, 5);
        assert_eq!(
            termination,
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs { value: 5 }
            }
        );
        assert_eq!(
            Some(solution.unwrap().get_integer_value(objective)),
            incumbent.get()
        );
    }

    /// A real Pumpkin optimum, published through the executor's own receipt so
    /// the projection is checked beside the payload a caller reads.
    #[test]
    fn a_reported_optimum_reaches_the_receipt_with_the_projection() {
        let problem = PackProblem {
            items: vec![pack_item("a", 1, 2_000), pack_item("b", 1, 1_000)],
            budget: 1,
        };
        let mut operation = Operation::new("optimal", OperationKind::ConstraintOptimize);
        operation.input_key = serde_json::to_value(ConstraintOptimizeInput::Pack(problem)).unwrap();

        let receipt =
            ConstraintOptimizeExecutor::default().execute(&operation, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "optimal");
        assert_eq!(receipt.output["objective"]["scaled"], 2_000);
        assert!(receipt.output["proof"]["content_ref"].is_string());
        assert_eq!(
            receipt.output["solver_fidelity"],
            json!({
                "termination": {"kind": "optimal"},
                "solution_availability": "available",
                "gap": {"state": "exact", "absolute": 0, "unit": "value_scaled"},
                "residuals": "recorded",
                "certificate": "stored_unchecked",
            })
        );
        assert_eq!(receipt.cost.quality, 1.0);
    }

    /// Check the wire payload separately from the real engine's stop behavior.
    #[test]
    fn a_stopped_search_publishes_its_incumbent_without_a_bracket() {
        let fidelity = pumpkin_fidelity(
            SolverTermination::LimitReached {
                limit: SolverLimit::TimeMs { value: 5 },
            },
            true,
            ObjectiveUnit::ValueScaled,
        );
        let outcome = RawOutcome {
            fidelity,
            objective: Some(scaled_objective(1_000)),
            solution: json!({"chosen": ["pinned"], "used_budget": 4, "remaining_budget": 1}),
            slack: json!({"constraints": [{"id": "budget", "slack": 1}]}),
            work_units: 3,
        }
        .finish("pack", Vec::new(), 5)
        .unwrap();

        let output = solved_output(&outcome);

        assert_eq!(output["status"], "feasible");
        assert_eq!(
            output["solver_fidelity"],
            json!({
                "termination": {
                    "kind": "limit_reached",
                    "limit": {"kind": "time_ms", "value": 5},
                },
                "solution_availability": "available",
                "gap": {"state": "unbracketed"},
                "residuals": "recorded",
                "certificate": "absent",
            })
        );
        // The search concluded nothing, so the proof bytes it logged are not
        // published as an artifact a caller could mistake for a checked claim.
        assert!(output["proof"].is_null());
        assert_eq!(output["constraint_slack"]["constraints"][0]["slack"], 1);
        assert_eq!(output["limits"]["time_limit_ms"], 5);
    }

    struct FixtureBackend(Result<CpOutcome, CpError>);

    impl ConstraintSolverBackend for FixtureBackend {
        fn optimise_pack(&self, _: &PackProblem) -> Result<CpOutcome, CpError> {
            self.0.clone()
        }

        fn optimise_schedule(&self, _: &ScheduleProblem) -> Result<CpOutcome, CpError> {
            self.0.clone()
        }

        fn optimise_assign(&self, _: &AssignProblem) -> Result<CpOutcome, CpError> {
            self.0.clone()
        }
    }

    fn adapter_fault() -> CpError {
        CpError::backend(
            "solution",
            "the returned assignment does not satisfy the posted model",
        )
    }

    /// An adapter discarding a backend result must not suggest the backend
    /// never searched or that the problem itself was invalid.
    #[test]
    fn an_adapter_fault_is_not_a_solver_verdict() {
        let mut operation = Operation::new("fault", OperationKind::ConstraintOptimize);
        operation.input_key = serde_json::to_value(ConstraintOptimizeInput::Pack(PackProblem {
            items: vec![pack_item("a", 1, 1_000)],
            budget: 1,
        }))
        .unwrap();

        let receipt =
            ConstraintOptimizeExecutor::with_backend(FixtureBackend(Err(adapter_fault())))
                .execute(&operation, &ExecutionContext::default());

        assert_eq!(receipt.output["error"]["code"], "backend_failure");
        assert_eq!(receipt.output["status"], "unknown");
        assert_eq!(
            receipt.output["solver_fidelity"]["termination"],
            json!({"kind": "adapter_failed"})
        );
        assert_eq!(
            receipt.output["solver_fidelity"]["solution_availability"],
            "undetermined"
        );
        assert_eq!(receipt.cost.quality, 0.0);
    }

    #[test]
    fn contradictory_backend_outcomes_are_not_published_as_solver_results() {
        let problem = PackProblem {
            items: vec![pack_item("a", 1, 1_000)],
            budget: 1,
        };
        let valid = PumpkinBackend::default().optimise_pack(&problem).unwrap();
        let mut operation = Operation::new("check-backend", OperationKind::ConstraintOptimize);
        operation.input_key = serde_json::to_value(ConstraintOptimizeInput::Pack(problem)).unwrap();
        let context = ExecutionContext::default();

        let run = |outcome| {
            ConstraintOptimizeExecutor::with_backend(FixtureBackend(Ok(outcome)))
                .execute(&operation, &context)
        };
        assert_eq!(run(valid.clone()).output["status"], "optimal");

        for (field, contradictory) in [
            (
                "solution",
                CpOutcome {
                    solution: json!({}),
                    ..valid.clone()
                },
            ),
            (
                "objective",
                CpOutcome {
                    objective: None,
                    ..valid.clone()
                },
            ),
            (
                "proof",
                CpOutcome {
                    proof: None,
                    ..valid.clone()
                },
            ),
            (
                "constraint_slack",
                CpOutcome {
                    constraint_slack: json!({}),
                    ..valid.clone()
                },
            ),
            (
                "status",
                CpOutcome {
                    status: CpStatus::Unknown,
                    ..valid.clone()
                },
            ),
        ] {
            let receipt = run(contradictory);
            assert_eq!(
                receipt.output["error"]["code"], "backend_failure",
                "{field}"
            );
            assert_eq!(receipt.output["error"]["field"], field);
            assert_eq!(receipt.output["status"], "unknown", "{field}");
            assert_eq!(
                receipt.output["solver_fidelity"]["termination"]["kind"],
                "adapter_failed"
            );
            assert_eq!(receipt.cost.quality, 0.0);
        }
    }

    /// The field a backend outcome is rejected on when the executor checks it
    /// against `input`, or `None` when it is published as a solver result.
    fn rejected_on(input: ConstraintOptimizeInput, outcome: CpOutcome) -> Option<String> {
        let mut operation = Operation::new("check-backend", OperationKind::ConstraintOptimize);
        operation.input_key = serde_json::to_value(input).unwrap();
        let receipt = ConstraintOptimizeExecutor::with_backend(FixtureBackend(Ok(outcome)))
            .execute(&operation, &ExecutionContext::default());
        receipt.output["error"]["field"].as_str().map(String::from)
    }

    #[test]
    fn schedule_and_assign_outcomes_must_match_their_template() {
        let schedule = ScheduleProblem {
            tasks: vec![schedule_task("first", 2), schedule_task("second", 1)],
            capacity: 2,
        };
        let assign = AssignProblem {
            tasks: vec!["t1".to_string()],
            agents: vec![agent("a", 1, &[("t1", 5_000)])],
            forbidden: vec![],
        };
        let pack = PackProblem {
            items: vec![pack_item("a", 1, 1_000)],
            budget: 1,
        };
        let backend = PumpkinBackend::default();
        let scheduled = backend.optimise_schedule(&schedule).unwrap();
        let assigned = backend.optimise_assign(&assign).unwrap();
        let packed = backend.optimise_pack(&pack).unwrap();
        let as_schedule =
            |outcome| rejected_on(ConstraintOptimizeInput::Schedule(schedule.clone()), outcome);
        let as_assign =
            |outcome| rejected_on(ConstraintOptimizeInput::Assign(assign.clone()), outcome);

        assert_eq!(as_schedule(scheduled.clone()), None);
        assert_eq!(as_assign(assigned.clone()), None);

        let with_rows = |outcome: &CpOutcome, key: &str, rows: Value| CpOutcome {
            solution: json!({ key: rows }),
            ..outcome.clone()
        };
        let cases = [
            ("template", as_schedule(packed.clone())),
            ("template", as_assign(scheduled.clone())),
            (
                "solver_fidelity",
                as_schedule(CpOutcome {
                    fidelity: SolverFidelity::not_run(NotRunReason::AdmissionRefused),
                    status: SolverFidelity::not_run(NotRunReason::AdmissionRefused).status(),
                    ..scheduled.clone()
                }),
            ),
            // One row for a two-task schedule.
            (
                "solution",
                as_schedule(with_rows(
                    &scheduled,
                    "tasks",
                    json!([{"task_id": "first", "start": 0, "end": 2}]),
                )),
            ),
            (
                "solution",
                as_schedule(with_rows(
                    &scheduled,
                    "tasks",
                    json!([{"task_id": "first", "start": 0}, {"task_id": "second", "start": 0, "end": 1}]),
                )),
            ),
            (
                "solution",
                as_assign(with_rows(
                    &assigned,
                    "assignments",
                    json!([{"task_id": "t1", "agent_id": "a"}]),
                )),
            ),
            (
                "objective",
                as_schedule(CpOutcome {
                    objective: assigned.objective.clone(),
                    ..scheduled.clone()
                }),
            ),
            (
                "objective",
                as_assign(CpOutcome {
                    objective: scheduled.objective.clone(),
                    ..assigned.clone()
                }),
            ),
        ];
        for (index, (field, rejected)) in cases.into_iter().enumerate() {
            assert_eq!(rejected.as_deref(), Some(field), "case {index}");
        }
    }

    #[test]
    fn non_terminal_search_does_not_publish_an_orphan_proof() {
        let proof = format!(
            "drcp-non-terminal-{}-{}",
            std::process::id(),
            PROOF_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )
        .into_bytes();
        let content_ref = sha256_ref(&proof);

        let outcome = RawOutcome::empty(
            pumpkin_fidelity(
                SolverTermination::Unknown,
                false,
                ObjectiveUnit::ValueScaled,
            ),
            1,
        )
        .finish("pack", proof, 0)
        .unwrap();

        assert!(outcome.proof.is_none());
        assert!(!proof_artifact_path(&content_ref).unwrap().exists());
    }

    #[test]
    fn template_deserialization_is_typed() {
        let input = serde_json::from_value::<ConstraintOptimizeInput>(json!({
            "template": "pack",
            "items": [{
                "id": "a",
                "cost": 1,
                "value_scaled": 1250,
                "pinned": false,
                "excludes": [],
            }],
            "budget": 1,
        }))
        .unwrap();

        assert!(matches!(input, ConstraintOptimizeInput::Pack(_)));
        assert_eq!(format_scaled(1_250), "1.250");
    }

    #[test]
    fn malformed_input_receipt_keeps_the_complete_cp_shape() {
        let mut operation = Operation::new("invalid", OperationKind::ConstraintOptimize);
        operation.input_key = json!({ "template": "pack", "budget": "not-an-integer" });

        let receipt =
            ConstraintOptimizeExecutor::default().execute(&operation, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "invalid");
        assert_eq!(receipt.output["backend"]["id"], BACKEND_ID);
        // Refused at admission: nothing searched, so no axis reports a solver
        // result and the shape stays complete for existing readers.
        assert_eq!(
            receipt.output["solver_fidelity"],
            json!({
                "termination": {"kind": "not_run", "reason": "admission_refused"},
                "solution_availability": "not_searched",
                "gap": {"state": "not_applicable"},
                "residuals": "not_applicable",
                "certificate": "absent",
            })
        );
        assert!(receipt.output["objective"].is_null());
        assert_eq!(receipt.output["solution"], json!({}));
        assert_eq!(
            receipt.output["constraint_slack"],
            json!({ "constraints": [] })
        );
        assert!(receipt.output["proof"].is_null());
        assert_eq!(
            receipt.output["limits"]["time_limit_ms"],
            DEFAULT_CP_TIME_LIMIT_MS
        );
        assert_eq!(receipt.cost.quality, 0.0);
    }

    fn refused(result: Result<(), CpError>) -> Option<(CpErrorCode, String, String)> {
        result
            .err()
            .map(|error| (error.code, error.field, error.message))
    }

    fn invalid_at(field: &str, message: &str) -> Option<(CpErrorCode, String, String)> {
        Some((
            CpErrorCode::InvalidInput,
            field.to_string(),
            message.to_string(),
        ))
    }

    fn overflow_at(field: &str, value: u64) -> Option<(CpErrorCode, String, String)> {
        let error = CpError::overflow(field, value);
        Some((error.code, error.field, error.message))
    }

    #[test]
    fn an_assignment_is_refused_for_its_first_unadmitted_field() {
        let wide = u64::from(u32::MAX);
        let problem = |tasks: &[&str], agents: Vec<Agent>| AssignProblem {
            tasks: tasks.iter().map(|task| (*task).to_string()).collect(),
            agents,
            forbidden: vec![],
        };
        let check =
            |tasks: &[&str], agents: Vec<Agent>| refused(validate_assign(&problem(tasks, agents)));
        assert_eq!(check(&["a"], vec![agent("x", 1, &[("a", 2)])]), None);
        assert_eq!(
            check(&["a", "a"], vec![agent("x", 1, &[])]),
            invalid_at("tasks", "duplicate id `a`")
        );
        assert_eq!(
            check(&["a"], vec![agent("x", 1, &[]), agent("x", 1, &[])]),
            invalid_at("agents", "duplicate id `x`")
        );
        assert_eq!(
            check(&["a"], vec![]),
            invalid_at(
                "agents",
                "at least one agent is required when tasks are present"
            )
        );
        assert_eq!(
            check(&[], vec![]),
            invalid_at("tasks", "at least one task is required for optimisation")
        );
        assert_eq!(
            check(&[], vec![agent("x", 1, &[])]),
            invalid_at("tasks", "at least one task is required for optimisation")
        );
        assert_eq!(
            check(&["a"], vec![agent("x", 1, &[]), agent("y", wide, &[])]),
            overflow_at("agents.capacity", wide)
        );
        assert_eq!(
            check(&["a"], vec![agent("x", 1, &[("b", 1)])]),
            invalid_at("agents.values_scaled", "unknown task `b`")
        );
        assert_eq!(
            check(&["a"], vec![agent("x", 1, &[("a", wide)])]),
            overflow_at("agents.values_scaled", wide)
        );
    }

    #[test]
    fn a_schedule_is_refused_for_its_first_unadmitted_field() {
        let wide = u64::from(u32::MAX);
        let check = |change: &dyn Fn(&mut ScheduleProblem)| {
            let mut problem = ScheduleProblem {
                tasks: vec![schedule_task("a", 1), schedule_task("b", 2)],
                capacity: 1,
            };
            problem.tasks[1].precedences = vec!["a".to_string()];
            problem.tasks[1].latest_start = Some(4);
            problem.tasks[1].pinned_start = Some(3);
            change(&mut problem);
            refused(validate_schedule(&problem))
        };
        assert_eq!(check(&|_| {}), None);
        assert_eq!(
            check(&|problem| problem.tasks[1].id = "a".to_string()),
            invalid_at("tasks", "duplicate id `a`")
        );
        assert_eq!(
            check(&|problem| problem.capacity = wide),
            overflow_at("capacity", wide)
        );
        for (field, set) in [
            (
                "tasks.duration",
                (|task: &mut ScheduleTask, v| task.duration = v) as fn(&mut ScheduleTask, u64),
            ),
            ("tasks.demand", |task, v| task.demand = v),
            ("tasks.earliest_start", |task, v| task.earliest_start = v),
            ("tasks.latest_start", |task, v| task.latest_start = Some(v)),
            ("tasks.pinned_start", |task, v| task.pinned_start = Some(v)),
        ] {
            assert_eq!(
                check(&|problem| set(&mut problem.tasks[1], wide)),
                overflow_at(field, wide),
                "{field}"
            );
        }
        assert_eq!(
            check(&|problem| {
                problem.tasks[1].duration = wide;
                problem.tasks[1].demand = wide;
            }),
            overflow_at("tasks.duration", wide),
            "the first field refuses first"
        );
        assert_eq!(
            check(&|problem| problem.tasks[1].precedences.push("c".to_string())),
            invalid_at("tasks[1].precedences", "unknown task `c`")
        );
        assert_eq!(
            check(&|problem| {
                problem.tasks[1].precedences.push("c".to_string());
                problem.tasks[0].demand = wide;
            }),
            overflow_at("tasks.demand", wide),
            "an earlier task refuses before a later one"
        );
    }

    fn golden_pack() -> PackProblem {
        let mut pinned = pack_item("a", 3, 1);
        pinned.pinned = true;
        let mut c = pack_item("c", 2, 4);
        c.excludes = vec!["b".to_string()];
        let mut z = pack_item("z", 9, 1);
        z.excludes = vec!["a".to_string()];
        // `w` never fits, so its exclusion of `z` holds with neither chosen.
        let mut w = pack_item("w", 7, 2);
        w.excludes = vec!["z".to_string()];
        PackProblem {
            items: vec![pinned, pack_item("b", 4, 6), c, z, w],
            budget: 6,
        }
    }

    fn golden_schedule() -> ScheduleProblem {
        let mut x = schedule_task("x", 1);
        x.pinned_start = Some(0);
        x.disjunctive_group = Some("g".to_string());
        let mut y = schedule_task("y", 1);
        y.pinned_start = Some(3);
        y.disjunctive_group = Some("g".to_string());
        let mut z = schedule_task("z", 2);
        z.precedences = vec!["x".to_string()];
        ScheduleProblem {
            tasks: vec![x, y, z],
            capacity: 2,
        }
    }

    fn golden_assign() -> AssignProblem {
        AssignProblem {
            tasks: vec!["t1".to_string(), "t2".to_string(), "t3".to_string()],
            agents: vec![
                agent("p", 1, &[("t1", 5), ("t2", 4)]),
                agent("q", 1, &[("t2", 6), ("t3", 3)]),
                agent("r", 1, &[]),
            ],
            forbidden: vec![("t3".to_string(), "q".to_string())],
        }
    }

    /// Everything a receipt reports about a search except its proof bytes.
    fn reported(outcome: CpOutcome) -> Value {
        json!({
            "status": outcome.status,
            "objective": outcome.objective,
            "solution": outcome.solution,
            "constraint_slack": outcome.constraint_slack,
            "work_units": outcome.work_units,
        })
    }

    /// Every field a search reports for one template's rich problem: its
    /// pins, exclusions, groups, gaps and forbidden pairs each change the
    /// answer, and the residuals and work count are reported exactly.
    #[test]
    fn each_template_reports_its_solution_residuals_and_work() {
        let backend = PumpkinBackend::default();
        let expected = |text: &str| serde_json::from_str::<Value>(text).expect("golden report");
        assert_eq!(
            reported(backend.optimise_pack(&golden_pack()).expect("pack")),
            expected(
                r#"{"constraint_slack":{"constraints":[{"id":"budget","slack":1},{"id":"excludes:a:z","kind":"less_than_or_equal","lhs":1,"rhs":1,"slack":0},{"id":"excludes:b:c","kind":"less_than_or_equal","lhs":1,"rhs":1,"slack":0},{"id":"excludes:z:w","kind":"less_than_or_equal","lhs":0,"rhs":1,"slack":1},{"id":"objective_definition","kind":"equality","lhs":5,"rhs":5,"slack":0},{"id":"pinned:a","kind":"equality","lhs":1,"rhs":1,"slack":0}],"items":[{"cost":4,"cost_minus_remaining_budget":3,"excluded_by_selected":["c"],"fits_remaining_budget":false,"item_id":"b"},{"cost":7,"cost_minus_remaining_budget":6,"excluded_by_selected":[],"fits_remaining_budget":false,"item_id":"w"},{"cost":9,"cost_minus_remaining_budget":8,"excluded_by_selected":["a"],"fits_remaining_budget":false,"item_id":"z"}]},"objective":{"decimal":"0.005","kind":"value","scale_factor":1000,"scaled":5},"solution":{"chosen":["a","c"],"remaining_budget":1,"used_budget":5},"status":"optimal","work_units":12}"#
            )
        );
        assert_eq!(
            reported(
                backend
                    .optimise_schedule(&golden_schedule())
                    .expect("schedule")
            ),
            expected(
                r#"{"constraint_slack":{"constraints":[{"id":"capacity","kind":"cumulative_capacity","lhs":2,"rhs":2,"slack":0},{"id":"disjunctive:g","kind":"disjunctive","lhs":2,"rhs":0,"slack":2},{"id":"makespan:x","kind":"less_than_or_equal","lhs":1,"rhs":4,"slack":3},{"id":"makespan:y","kind":"less_than_or_equal","lhs":4,"rhs":4,"slack":0},{"id":"makespan:z","kind":"less_than_or_equal","lhs":4,"rhs":4,"slack":0},{"id":"pinned_start:x","kind":"equality","lhs":0,"rhs":0,"slack":0},{"id":"pinned_start:y","kind":"equality","lhs":3,"rhs":3,"slack":0},{"id":"precedence:x->z","kind":"less_than_or_equal","lhs":1,"rhs":2,"slack":1}]},"objective":{"kind":"makespan","value":4},"solution":{"makespan":4,"tasks":[{"end":1,"start":0,"task_id":"x"},{"end":4,"start":3,"task_id":"y"},{"end":4,"start":2,"task_id":"z"}]},"status":"optimal","work_units":12}"#
            )
        );
        assert_eq!(
            reported(backend.optimise_assign(&golden_assign()).expect("assign")),
            expected(
                r#"{"constraint_slack":{"constraints":[{"id":"capacity:p","kind":"less_than_or_equal","lhs":1,"rhs":1,"slack":0},{"id":"capacity:q","kind":"less_than_or_equal","lhs":1,"rhs":1,"slack":0},{"id":"capacity:r","kind":"less_than_or_equal","lhs":1,"rhs":1,"slack":0},{"id":"element_value:t1","kind":"equality","lhs":5,"rhs":5,"slack":0},{"id":"element_value:t2","kind":"equality","lhs":6,"rhs":6,"slack":0},{"id":"element_value:t3","kind":"equality","lhs":0,"rhs":0,"slack":0},{"id":"forbidden:t3:q","kind":"less_than_or_equal","lhs":0,"rhs":0,"slack":1},{"id":"objective_definition","kind":"equality","lhs":11,"rhs":11,"slack":0},{"id":"selection:t1","kind":"equality","lhs":0,"rhs":0,"slack":0},{"id":"selection:t2","kind":"equality","lhs":1,"rhs":1,"slack":0},{"id":"selection:t3","kind":"equality","lhs":2,"rhs":2,"slack":0}]},"objective":{"decimal":"0.011","kind":"value","scale_factor":1000,"scaled":11},"solution":{"assignments":[{"agent_id":"p","task_id":"t1","value_scaled":5},{"agent_id":"q","task_id":"t2","value_scaled":6},{"agent_id":"r","task_id":"t3","value_scaled":0}]},"status":"optimal","work_units":30}"#
            )
        );
    }

    #[test]
    fn an_empty_pack_is_the_proved_empty_optimum_for_any_budget() {
        for budget in [0, 5] {
            let outcome = ConstraintOptimizeExecutor::default()
                .optimise(ConstraintOptimizeInput::Pack(PackProblem {
                    items: vec![],
                    budget,
                }))
                .expect("an empty pack is solvable");
            assert_eq!(outcome.status, CpStatus::Optimal, "{outcome:?}");
            assert_eq!(
                outcome.solution,
                json!({"chosen": [], "used_budget": 0, "remaining_budget": budget})
            );
            assert_eq!(outcome.objective, Some(scaled_objective(0)));
            assert!(outcome.proof.is_some(), "{outcome:?}");
        }
    }

    #[test]
    fn zero_cost_and_zero_value_items_are_packed_without_panicking() {
        let outcome = ConstraintOptimizeExecutor::default()
            .optimise(ConstraintOptimizeInput::Pack(PackProblem {
                items: vec![
                    pack_item("free", 0, 4_000),
                    pack_item("worthless", 2, 0),
                    pack_item("paid", 3, 5_000),
                ],
                budget: 4,
            }))
            .expect("zero coefficients are valid pack input");
        assert_eq!(outcome.status, CpStatus::Optimal, "{outcome:?}");
        assert_eq!(outcome.objective, Some(scaled_objective(9_000)));
        let chosen = outcome.solution["chosen"]
            .as_array()
            .expect("chosen is a list");
        assert!(chosen.contains(&json!("free")), "{outcome:?}");
        assert!(chosen.contains(&json!("paid")), "{outcome:?}");
        assert!(
            outcome.solution["used_budget"]
                .as_u64()
                .is_some_and(|used| used <= 4),
            "{outcome:?}"
        );
    }
}
