//! Shared constraint operation types, independent of native solver features.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScheduleTask {
    pub id: String,
    pub duration: u64,
    #[serde(default = "default_one")]
    pub demand: u64,
    #[serde(default)]
    pub earliest_start: u64,
    #[serde(default)]
    pub latest_start: Option<u64>,
    #[serde(default)]
    pub pinned_start: Option<u64>,
    #[serde(default)]
    pub precedences: Vec<String>,
    /// Tasks in the same group cannot overlap.
    #[serde(default)]
    pub disjunctive_group: Option<String>,
}

const fn default_one() -> u64 {
    1
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CpStatus {
    Optimal,
    Feasible,
    Infeasible,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CpErrorCode {
    InvalidInput,
    NumericOverflow,
    BackendFailure,
    BackendUnavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CpError {
    pub code: CpErrorCode,
    pub field: String,
    pub message: String,
}

impl CpError {
    pub(super) fn invalid(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: CpErrorCode::InvalidInput,
            field: field.into(),
            message: message.into(),
        }
    }

    #[cfg(feature = "cp")]
    pub(super) fn overflow(field: impl Into<String>, value: u64) -> Self {
        let field = field.into();
        Self {
            code: CpErrorCode::NumericOverflow,
            message: format!("{field}={value} exceeds Pumpkin's signed 32-bit domain"),
            field,
        }
    }

    #[cfg(feature = "cp")]
    pub(in crate::executors) fn backend(
        field: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: CpErrorCode::BackendFailure,
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for CpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for CpError {}

/// Content-addressed reference to a stored DRCP proof. Proof bytes never ride
/// the operation receipt; callers retrieve them through
/// the Pumpkin proof loader, which verifies both the reference hash and length.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProofArtifactRef {
    pub content_ref: String,
    pub media_type: String,
    pub byte_len: u64,
}

/// The stop a `ConstraintOptimize` search reached, recorded separately from
/// whether a candidate survived it. Both arms take this from what their backend
/// actually reported, so a resource limit is never published as a verdict about
/// the problem and no verdict is invented for a run that produced none
/// (CO-NUM-02).
///
/// There is deliberately no unbounded variant: every shipped template bounds its
/// own objective, so neither pinned backend can report one and this vocabulary
/// cannot claim a verdict no producer exists for. An arm whose engine does
/// report unboundedness (an LP/QP adapter) adds its own variant here rather
/// than borrowing a placeholder now.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SolverTermination {
    /// The backend completed its search and reported the objective as optimal.
    Optimal,
    /// A declared allowance ended the search. `value` is that configured
    /// allowance, never measured elapsed time, so a receipt stays reproducible.
    LimitReached { limit: SolverLimit },
    /// The backend proved that no assignment satisfies the constraints.
    Infeasible,
    /// The backend reported no verdict and did not identify a limit.
    Unknown,
    /// Search did not start. [`NotRunReason`] identifies the admission gate.
    NotRun { reason: NotRunReason },
    /// The adapter failed to produce a usable result. Search may have run.
    AdapterFailed,
}

/// Which declared allowance a search stopped at.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SolverLimit {
    /// The wall-clock budget installed for this search.
    TimeMs { value: u64 },
    /// The run's own solution callback stopped the search. The shipped callback
    /// always continues, so this appears only if a future callback breaks.
    Callback,
}

/// Why a run produced no verdict at all.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotRunReason {
    /// The input was refused before a model was built.
    AdmissionRefused,
    /// The backend this profile needs is not linked into this build, or the
    /// host does not admit it.
    BackendUnavailable,
}

/// Whether a candidate is available from the run.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SolutionAvailability {
    /// A candidate the arm's own validation accepted is reported.
    Available,
    /// The backend proved that no candidate exists.
    ProvenNone,
    /// The run ended without a candidate and without proving that none exists.
    Undetermined,
    /// Nothing was searched far enough for a candidate to be judged.
    NotSearched,
}

/// The unit an objective number is expressed in, so a stated gap says what its
/// zero measures.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectiveUnit {
    /// Milli-units of the template's declared integer scale factor.
    ValueScaled,
    /// The problem's own relative time units.
    RelativeTime,
}

/// How far a run brackets the objective it reports.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GapReport {
    /// The run proved its objective optimal, so both sides of the bracket are
    /// that value and the gap is exactly zero with no tolerance applied.
    Exact { absolute: u64, unit: ObjectiveUnit },
    /// The pinned backend reports no second side of the bracket on this path,
    /// so the objective it did return is one-sided.
    Unbracketed,
    /// The run reported no objective, so no gap is defined.
    NotApplicable,
}

/// How the reported candidate's constraints were checked.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidualReport {
    /// Per-constraint residuals for the candidate are in `constraint_slack`.
    Recorded,
    /// The candidate passed the arm's structural validation; the pinned backend
    /// supplies no per-constraint residual to carry.
    ValidationOnly,
    /// This outcome has no candidate, so nothing was validated.
    NotApplicable,
}

/// What a certificate on this run is worth.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CertificateReport {
    /// The run reports no certificate. A missing certificate is never inferred
    /// from a status word, and never from status text either.
    Absent,
    /// `proof` references a stored artifact whose content address and length
    /// are verified when it is retrieved; nothing inside it is checked.
    StoredUnchecked,
}

/// The one solver-result projection every `ConstraintOptimize` arm publishes
/// beside its existing payload as the `solver_fidelity` receipt key
/// (CO-NUM-02). Build it through [`SolverFidelity::searched`] or
/// [`SolverFidelity::not_run`] so termination, candidate availability, and
/// each explicitly absent axis come from one rule rather than from an arm's
/// own labelling; the coarse legacy `status` word is derived from it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SolverFidelity {
    pub termination: SolverTermination,
    pub solution_availability: SolutionAvailability,
    pub gap: GapReport,
    pub residuals: ResidualReport,
    pub certificate: CertificateReport,
}

impl SolverFidelity {
    /// Project a search the backend actually ran.
    ///
    /// `candidate` is the arm's own witness that a validated assignment survived
    /// the run. An optimum without an assignment is an adapter error, not an
    /// available solution.
    /// `residuals`, `certificate` and `objective_unit` describe what that backend
    /// offers on this path, so an absent axis states a real capability instead
    /// of a placeholder. A `NotRun` termination has no candidate to describe, so
    /// it projects exactly as [`SolverFidelity::not_run`] does and the remaining
    /// arguments are ignored rather than allowed to contradict the reason.
    pub const fn searched(
        termination: SolverTermination,
        candidate: bool,
        residuals: ResidualReport,
        certificate: CertificateReport,
        objective_unit: ObjectiveUnit,
    ) -> Self {
        let (solution_availability, gap, residuals, certificate) = match termination {
            SolverTermination::Optimal if candidate => (
                SolutionAvailability::Available,
                GapReport::Exact {
                    absolute: 0,
                    unit: objective_unit,
                },
                residuals,
                certificate,
            ),
            SolverTermination::Optimal => {
                return Self::for_error(CpErrorCode::BackendFailure);
            }
            // A proved infeasible verdict carries no candidate and no
            // objective, while still carrying the certificate of that proof.
            SolverTermination::Infeasible => (
                SolutionAvailability::ProvenNone,
                GapReport::NotApplicable,
                ResidualReport::NotApplicable,
                certificate,
            ),
            // A declared limit that fired keeps an incumbent only where the
            // arm's validation accepted one. Neither shipped backend reports a
            // second side of the bracket here, and neither concludes a
            // certificate for an unfinished search.
            SolverTermination::LimitReached { .. } if candidate => (
                SolutionAvailability::Available,
                GapReport::Unbracketed,
                residuals,
                CertificateReport::Absent,
            ),
            SolverTermination::LimitReached { .. }
            | SolverTermination::Unknown
            | SolverTermination::AdapterFailed => (
                SolutionAvailability::Undetermined,
                GapReport::NotApplicable,
                ResidualReport::NotApplicable,
                CertificateReport::Absent,
            ),
            SolverTermination::NotRun { reason } => return Self::not_run(reason),
        };
        Self {
            termination,
            solution_availability,
            gap,
            residuals,
            certificate,
        }
    }

    /// Project a run that produced no verdict. Nothing was bracketed, nothing
    /// was validated, and no certificate exists.
    pub const fn not_run(reason: NotRunReason) -> Self {
        Self {
            termination: SolverTermination::NotRun { reason },
            solution_availability: SolutionAvailability::NotSearched,
            gap: GapReport::NotApplicable,
            residuals: ResidualReport::NotApplicable,
            certificate: CertificateReport::Absent,
        }
    }

    pub(super) const fn for_error(code: CpErrorCode) -> Self {
        match code {
            CpErrorCode::InvalidInput | CpErrorCode::NumericOverflow => {
                Self::not_run(NotRunReason::AdmissionRefused)
            }
            CpErrorCode::BackendUnavailable => Self::not_run(NotRunReason::BackendUnavailable),
            CpErrorCode::BackendFailure => Self {
                termination: SolverTermination::AdapterFailed,
                solution_availability: SolutionAvailability::Undetermined,
                gap: GapReport::NotApplicable,
                residuals: ResidualReport::NotApplicable,
                certificate: CertificateReport::Absent,
            },
        }
    }

    /// Derive the compatibility status on every path, including refusals.
    pub(super) const fn status_word(&self) -> &'static str {
        match self.termination {
            SolverTermination::NotRun {
                reason: NotRunReason::AdmissionRefused,
            } => "invalid",
            SolverTermination::NotRun {
                reason: NotRunReason::BackendUnavailable,
            } => "unavailable",
            _ => match self.status() {
                CpStatus::Optimal => "optimal",
                CpStatus::Feasible => "feasible",
                CpStatus::Infeasible => "infeasible",
                CpStatus::Unknown => "unknown",
            },
        }
    }

    /// The legacy `status` verdict word, so an existing reader of `status` and
    /// [`CpOutcome::status`] is unaffected. It is derived from this projection
    /// by this one function, which is why a receipt's coarse word cannot
    /// disagree with the axes beside it. Use the typed termination to
    /// distinguish an unattempted or failed run from a solver verdict.
    pub const fn status(&self) -> CpStatus {
        match self.termination {
            SolverTermination::Optimal => CpStatus::Optimal,
            SolverTermination::Infeasible => CpStatus::Infeasible,
            // An unfinished search reads as the coarse `feasible` word only
            // where it left a candidate; otherwise it stays `unknown`, which is
            // the same word the engine's own refusal uses and which the
            // termination axis is there to distinguish.
            SolverTermination::LimitReached { .. } => match self.solution_availability {
                SolutionAvailability::Available => CpStatus::Feasible,
                _ => CpStatus::Unknown,
            },
            SolverTermination::Unknown
            | SolverTermination::NotRun { .. }
            | SolverTermination::AdapterFailed => CpStatus::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CpOutcome {
    pub status: CpStatus,
    /// The shared projection this run was published with. `status` stays as the
    /// compatibility word for existing readers and is derived from it.
    #[serde(rename = "solver_fidelity")]
    pub fidelity: SolverFidelity,
    pub template: String,
    pub objective: Option<Value>,
    pub solution: Value,
    pub constraint_slack: Value,
    pub proof: Option<ProofArtifactRef>,
    pub work_units: u64,
    pub time_limit_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every verdict either arm can reach, with the coarse word a reader of
    /// `status` still finds beside the projection. One table is the whole rule,
    /// so a receipt cannot pair a stop reason with an availability claim that
    /// contradicts it.
    #[test]
    fn the_legacy_word_is_derived_from_the_projection() {
        let offered = |termination| {
            SolverFidelity::searched(
                termination,
                true,
                ResidualReport::Recorded,
                CertificateReport::StoredUnchecked,
                ObjectiveUnit::ValueScaled,
            )
        };
        let cases = [
            (
                offered(SolverTermination::Optimal),
                CpStatus::Optimal,
                SolutionAvailability::Available,
                GapReport::Exact {
                    absolute: 0,
                    unit: ObjectiveUnit::ValueScaled,
                },
                CertificateReport::StoredUnchecked,
            ),
            (
                offered(SolverTermination::Infeasible),
                CpStatus::Infeasible,
                SolutionAvailability::ProvenNone,
                GapReport::NotApplicable,
                CertificateReport::StoredUnchecked,
            ),
            (
                offered(SolverTermination::LimitReached {
                    limit: SolverLimit::TimeMs { value: 5 },
                }),
                CpStatus::Feasible,
                SolutionAvailability::Available,
                GapReport::Unbracketed,
                CertificateReport::Absent,
            ),
            (
                SolverFidelity::searched(
                    SolverTermination::LimitReached {
                        limit: SolverLimit::Callback,
                    },
                    false,
                    ResidualReport::Recorded,
                    CertificateReport::StoredUnchecked,
                    ObjectiveUnit::RelativeTime,
                ),
                CpStatus::Unknown,
                SolutionAvailability::Undetermined,
                GapReport::NotApplicable,
                CertificateReport::Absent,
            ),
            (
                offered(SolverTermination::Unknown),
                CpStatus::Unknown,
                SolutionAvailability::Undetermined,
                GapReport::NotApplicable,
                CertificateReport::Absent,
            ),
        ];
        for (fidelity, status, availability, gap, certificate) in cases {
            assert_eq!(fidelity.status(), status, "{fidelity:?}");
            assert_eq!(fidelity.solution_availability, availability, "{fidelity:?}");
            assert_eq!(fidelity.gap, gap, "{fidelity:?}");
            assert_eq!(fidelity.certificate, certificate, "{fidelity:?}");
        }
    }

    #[test]
    fn a_run_that_produced_no_verdict_says_which_gate_stopped_it() {
        let cases = [
            (
                CpErrorCode::InvalidInput,
                SolverTermination::NotRun {
                    reason: NotRunReason::AdmissionRefused,
                },
                SolutionAvailability::NotSearched,
                "invalid",
            ),
            (
                CpErrorCode::NumericOverflow,
                SolverTermination::NotRun {
                    reason: NotRunReason::AdmissionRefused,
                },
                SolutionAvailability::NotSearched,
                "invalid",
            ),
            (
                CpErrorCode::BackendUnavailable,
                SolverTermination::NotRun {
                    reason: NotRunReason::BackendUnavailable,
                },
                SolutionAvailability::NotSearched,
                "unavailable",
            ),
            (
                CpErrorCode::BackendFailure,
                SolverTermination::AdapterFailed,
                SolutionAvailability::Undetermined,
                "unknown",
            ),
        ];
        for (code, termination, availability, word) in cases {
            let fidelity = SolverFidelity::for_error(code);
            assert_eq!(fidelity.termination, termination);
            assert_eq!(fidelity.solution_availability, availability);
            assert_eq!(fidelity.gap, GapReport::NotApplicable);
            assert_eq!(fidelity.residuals, ResidualReport::NotApplicable);
            assert_eq!(fidelity.certificate, CertificateReport::Absent);
            assert_eq!(fidelity.status_word(), word);
        }
    }

    #[test]
    fn the_projection_serializes_every_axis_without_null() {
        let value = serde_json::to_value(SolverFidelity::searched(
            SolverTermination::Optimal,
            true,
            ResidualReport::Recorded,
            CertificateReport::StoredUnchecked,
            ObjectiveUnit::ValueScaled,
        ))
        .unwrap();
        assert_eq!(
            value,
            json!({
                "termination": {"kind": "optimal"},
                "solution_availability": "available",
                "gap": {"state": "exact", "absolute": 0, "unit": "value_scaled"},
                "residuals": "recorded",
                "certificate": "stored_unchecked",
            })
        );
        for axis in [
            "termination",
            "solution_availability",
            "gap",
            "residuals",
            "certificate",
        ] {
            assert!(!value[axis].is_null(), "{axis} must state its value");
        }
    }

    #[test]
    fn an_optimum_requires_an_available_candidate() {
        let fidelity = SolverFidelity::searched(
            SolverTermination::Optimal,
            false,
            ResidualReport::Recorded,
            CertificateReport::StoredUnchecked,
            ObjectiveUnit::ValueScaled,
        );
        assert_eq!(
            fidelity,
            SolverFidelity::for_error(CpErrorCode::BackendFailure)
        );
        assert_eq!(fidelity.status_word(), "unknown");
    }
}
