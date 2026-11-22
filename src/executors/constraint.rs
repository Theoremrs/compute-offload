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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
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

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CpOutcome {
    pub status: CpStatus,
    pub template: String,
    pub objective: Option<Value>,
    pub solution: Value,
    pub constraint_slack: Value,
    pub proof: Option<ProofArtifactRef>,
    pub work_units: u64,
    pub time_limit_ms: u64,
}
