//! Read-only comparison of two schedule receipts for one problem (CO-MIG-03).
//!
//! A cutover shadow runs the host's active scheduler and the standalone one
//! over the same [`TemporalProblem`]. Solving is pure: neither run dispatches,
//! leases or commits anything, and only the active side's schedule may be
//! admitted. [`compare`] reads both serialized receipts, re-validates each
//! schedule with [`validate_schedule`] rather than trusting either solver, and
//! reports agreement or each way the two differ.
//!
//! A makespan problem can have several optima, so two valid schedules with the
//! same status and makespan agree even when their assignments differ. A
//! schedule that fails validation, or a receipt that does not have the schedule
//! shape, diverges. A refusal, failure or unresolved search without a schedule
//! is inconclusive, not agreement. Latency is reported but never compared.
//!
//! Receipts are read as JSON because the two sides may come from different
//! revisions of this crate, whose Rust types are distinct. A searched schedule
//! is read from `output.solution.tasks`, or from `output.incumbent.tasks` for
//! a limit-stopped candidate on revisions that store it there.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    validate_schedule, Assignments, CpError, CpErrorCode, ObjectiveUnit, SolverFidelity,
    SolverTermination, TemporalProblem,
};
use crate::OperationKind;

/// Which of the two compared receipts a finding is about.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The host's active implementation, whose schedule may be admitted.
    Primary,
    /// The implementation under comparison, whose schedule is never admitted.
    Shadow,
}

/// What one receipt said, as read, whether or not it validated.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Observation {
    pub status: Option<String>,
    /// The reported stop or legacy error classification, if available.
    pub termination: Option<SolverTermination>,
    pub makespan: Option<u64>,
    pub latency_ms: Option<f64>,
}

/// One way the two receipts differ.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Divergence {
    /// The two runs ended with different status words.
    Status { primary: String, shadow: String },
    /// Both schedules validated, with different makespans.
    Makespan { primary: u64, shadow: u64 },
    /// A schedule its receipt offers fails independent validation.
    Invalid { side: Side, error: CpError },
    /// The receipt does not have the temporal schedule shape.
    Malformed { side: Side, reason: String },
}

/// Whether the two receipts support a comparison.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Verdict {
    /// Matching infeasibility verdicts, or valid schedules with the same status and makespan.
    Agree {
        /// `None` for infeasibility: there were no assignments to compare.
        identical_assignments: Option<bool>,
    },
    /// At least one receipt was malformed, a schedule was invalid, or two comparable results differ.
    Diverge { divergences: Vec<Divergence> },
    /// The receipts were well-formed, but at least one had no comparable result.
    Inconclusive,
}

/// The comparison of one shadow run, suitable for recording beside the
/// primary receipt.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScheduleShadow {
    pub primary: Observation,
    pub shadow: Observation,
    pub verdict: Verdict,
}

/// Compare two serialized schedule receipts (each an `ExecutionReceipt` as
/// JSON). The caller pairs receipts from runs of the same problem and supplies
/// that problem for independent validation. No solving or dispatch occurs.
#[must_use]
pub fn compare(problem: &TemporalProblem, primary: &Value, shadow: &Value) -> ScheduleShadow {
    let (primary, left) = check_receipt(problem, primary, Side::Primary);
    let (shadow, right) = check_receipt(problem, shadow, Side::Shadow);
    let verdict = match (left, right) {
        (Err(left), Err(right)) => Verdict::Diverge {
            divergences: vec![left, right],
        },
        (Err(error), _) | (_, Err(error)) => Verdict::Diverge {
            divergences: vec![error],
        },
        (Ok(Some(left)), Ok(Some(right))) => compare_results(&left, &right),
        _ => Verdict::Inconclusive,
    };
    ScheduleShadow {
        primary,
        shadow,
        verdict,
    }
}

#[derive(Deserialize)]
struct WireReceipt {
    kind: OperationKind,
    output: WireOutput,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Optimal,
    Feasible,
    Infeasible,
    Unknown,
    Invalid,
    Unavailable,
}

impl Status {
    const fn word(self) -> &'static str {
        match self {
            Self::Optimal => "optimal",
            Self::Feasible => "feasible",
            Self::Infeasible => "infeasible",
            Self::Unknown => "unknown",
            Self::Invalid => "invalid",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Deserialize)]
struct WireOutput {
    template: Option<String>,
    backend: Option<WireBackend>,
    status: Status,
    objective: Option<WireObjective>,
    solution: WireSolution,
    incumbent: Option<WireSolution>,
    solver_fidelity: Option<SolverFidelity>,
    error: Option<WireError>,
}

#[derive(Deserialize)]
struct WireBackend {
    id: String,
}

#[derive(Deserialize)]
struct WireObjective {
    makespan: u64,
}

#[derive(Deserialize)]
struct WireSolution {
    tasks: Option<Assignments>,
}

#[derive(Deserialize)]
struct WireError {
    code: CpErrorCode,
}

struct Schedule {
    assignments: Assignments,
    makespan: u64,
}

struct ComparableResult {
    status: Status,
    schedule: Option<Schedule>,
}

fn check_receipt(
    problem: &TemporalProblem,
    receipt: &Value,
    side: Side,
) -> (Observation, Result<Option<ComparableResult>, Divergence>) {
    // Telemetry can still show what a rejected receipt claimed. Only the typed,
    // validated projection below drives the verdict.
    let output = &receipt["output"];
    let mut observation = Observation {
        status: output["status"].as_str().map(String::from),
        termination: None,
        makespan: output["objective"]["makespan"].as_u64(),
        latency_ms: receipt["cost"]["latency_ms"].as_f64(),
    };
    let result = WireReceipt::deserialize(receipt)
        .map_err(|error| Divergence::Malformed {
            side,
            reason: error.to_string(),
        })
        .and_then(|wire| {
            observation.termination = wire
                .output
                .solver_fidelity
                .map(|fidelity| fidelity.termination);
            wire.check(problem, side, &mut observation)
        });
    (observation, result)
}

impl WireReceipt {
    fn check(
        self,
        problem: &TemporalProblem,
        side: Side,
        observation: &mut Observation,
    ) -> Result<Option<ComparableResult>, Divergence> {
        let malformed = |reason: &str| Divergence::Malformed {
            side,
            reason: reason.into(),
        };
        let output = self.output;
        // The embedded executor omitted the template on errors and used
        // `invalid` even for adapter failures. Accept only its Aries error form.
        let legacy_error = output.template.is_none()
            && output.status == Status::Invalid
            && output.solver_fidelity.is_none()
            && output
                .backend
                .as_ref()
                .is_some_and(|backend| backend.id == "aries")
            && output.error.is_some();
        if self.kind != OperationKind::ConstraintOptimize
            || (output.template.as_deref() != Some("temporal") && !legacy_error)
        {
            return Err(malformed("expected a temporal constraint receipt"));
        }
        if legacy_error {
            observation.termination = output
                .error
                .as_ref()
                .map(|error| SolverFidelity::for_error(error.code).termination);
        }

        let status = output.status;
        let has_candidate = matches!(status, Status::Optimal | Status::Feasible);
        if let Some(fidelity) = output.solver_fidelity {
            let expected = SolverFidelity::searched(
                fidelity.termination,
                has_candidate,
                fidelity.residuals,
                fidelity.certificate,
                ObjectiveUnit::RelativeTime,
            );
            if fidelity != expected || fidelity.status_word() != status.word() {
                return Err(malformed(
                    "solver fidelity does not match the temporal status",
                ));
            }
        }
        let incumbent = output.incumbent.and_then(|solution| solution.tasks);
        let schedule = match (status, output.solution.tasks, incumbent, output.objective) {
            (Status::Optimal | Status::Feasible, Some(assignments), None, Some(objective))
            | (Status::Feasible, None, Some(assignments), Some(objective))
                if output.error.is_none() =>
            {
                validate_schedule(problem, &assignments, objective.makespan)
                    .map_err(|error| Divergence::Invalid { side, error })?;
                Some(Schedule {
                    assignments,
                    makespan: objective.makespan,
                })
            }
            (Status::Infeasible, None, None, None) if output.error.is_none() => None,
            (Status::Unknown | Status::Invalid | Status::Unavailable, None, None, None) => {
                return Ok(None);
            }
            _ => {
                return Err(malformed(
                    "schedule payload does not match the temporal status",
                ))
            }
        };
        Ok(Some(ComparableResult { status, schedule }))
    }
}

fn compare_results(primary: &ComparableResult, shadow: &ComparableResult) -> Verdict {
    let mut divergences = Vec::new();
    if primary.status != shadow.status {
        divergences.push(Divergence::Status {
            primary: primary.status.word().into(),
            shadow: shadow.status.word().into(),
        });
    }
    let identical_assignments =
        primary
            .schedule
            .as_ref()
            .zip(shadow.schedule.as_ref())
            .map(|(first, second)| {
                if first.makespan != second.makespan {
                    divergences.push(Divergence::Makespan {
                        primary: first.makespan,
                        shadow: second.makespan,
                    });
                }
                first.assignments == second.assignments
            });
    if divergences.is_empty() {
        Verdict::Agree {
            identical_assignments,
        }
    } else {
        Verdict::Diverge { divergences }
    }
}
