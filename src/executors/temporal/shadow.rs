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
//! shape, never agrees. Latency is observed for both sides but is never a
//! divergence: the two pins are not expected to cost the same.
//!
//! Receipts are read as JSON because the two sides may come from different
//! revisions of this crate, whose Rust types are distinct. A searched schedule
//! is read from `output.solution.tasks`, or from `output.incumbent.tasks` where a
//! revision moves a limit-stopped candidate there.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{validate_schedule, Assignments, CpError, TemporalProblem};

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

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// Same status, and any schedules validated with the same makespan.
    Agree {
        identical_assignments: bool,
    },
    Diverge {
        divergences: Vec<Divergence>,
    },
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
/// JSON) for the same problem. Pure: it reads, validates and reports.
#[must_use]
pub fn compare(problem: &TemporalProblem, primary: &Value, shadow: &Value) -> ScheduleShadow {
    let mut divergences = Vec::new();
    let primary_schedule = checked_schedule(problem, primary, Side::Primary, &mut divergences);
    let shadow_schedule = checked_schedule(problem, shadow, Side::Shadow, &mut divergences);
    let (primary, shadow) = (observe(primary), observe(shadow));
    if let (Some(first), Some(second)) = (&primary.status, &shadow.status) {
        if first != second {
            divergences.push(Divergence::Status {
                primary: first.clone(),
                shadow: second.clone(),
            });
        }
    }
    if let (Some((_, first)), Some((_, second))) = (&primary_schedule, &shadow_schedule) {
        if first != second {
            divergences.push(Divergence::Makespan {
                primary: *first,
                shadow: *second,
            });
        }
    }
    let verdict = if divergences.is_empty() {
        Verdict::Agree {
            identical_assignments: primary_schedule == shadow_schedule,
        }
    } else {
        Verdict::Diverge { divergences }
    };
    ScheduleShadow {
        primary,
        shadow,
        verdict,
    }
}

fn observe(receipt: &Value) -> Observation {
    let output = &receipt["output"];
    Observation {
        status: output["status"].as_str().map(String::from),
        makespan: output["objective"]["makespan"].as_u64(),
        latency_ms: receipt["cost"]["latency_ms"].as_f64(),
    }
}

/// The receipt's schedule once it has passed independent validation, or `None`
/// when it offers none or the offered one is rejected (recorded in `found`).
fn checked_schedule(
    problem: &TemporalProblem,
    receipt: &Value,
    side: Side,
    found: &mut Vec<Divergence>,
) -> Option<(Assignments, u64)> {
    let (assignments, makespan) = match offered_schedule(&receipt["output"]) {
        Ok(Some(schedule)) => schedule,
        Ok(None) => return None,
        Err(reason) => {
            found.push(Divergence::Malformed { side, reason });
            return None;
        }
    };
    match validate_schedule(problem, &assignments, makespan) {
        Ok(()) => Some((assignments, makespan)),
        Err(error) => {
            found.push(Divergence::Invalid { side, error });
            None
        }
    }
}

/// Only `optimal` and `feasible` offer a schedule; every other status word is
/// an answer without one.
fn offered_schedule(output: &Value) -> Result<Option<(Assignments, u64)>, String> {
    let status = output["status"]
        .as_str()
        .ok_or("the receipt has no status word")?;
    if !matches!(status, "optimal" | "feasible") {
        return Ok(None);
    }
    let rows = [&output["solution"]["tasks"], &output["incumbent"]["tasks"]]
        .into_iter()
        .find(|rows| !rows.is_null())
        .ok_or("a searched schedule has no task intervals")?;
    let assignments = Assignments::deserialize(rows)
        .map_err(|error| format!("task intervals are malformed: {error}"))?;
    let makespan = output["objective"]["makespan"]
        .as_u64()
        .ok_or("a searched schedule has no makespan")?;
    Ok(Some((assignments, makespan)))
}
