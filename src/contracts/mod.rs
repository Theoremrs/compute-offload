//! Version 1 planner contracts, independent of any host or execution backend.
//!
//! [`validate_json`] validates declarations; it does not install a worker, resolve
//! a corpus handle, authorize an effect or attest to the truth of evidence.
//! Validated plans own immutable records and compiled schemas. Runtime state and
//! credentials stay with the host. The v0 execution API remains unchanged.

mod identity;
mod model;
mod result;
mod validate;

pub use identity::*;
pub use model::*;
pub(crate) use validate::{check_json_bounds, compile_schema, validate_source};
pub use validate::{validate_json, validate_request, ValidatedPlan};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Control messages are bounded; bulk relations belong behind handles.
pub const MAX_CONTROL_BYTES: usize = 1_048_576;
pub const MAX_OPERATIONS: usize = 1_024;
pub const MAX_JSON_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractErrorCode {
    UnsupportedVersion,
    Malformed,
    InvalidIdentity,
    LimitExceeded,
    DuplicateIdentity,
    UnknownReference,
    UnsupportedOperator,
    InvalidSchema,
    SchemaViolation,
    UndeclaredDependency,
    Cycle,
    UnsupportedEffect,
    MissingCapability,
    ScopeMismatch,
    InvalidFragment,
    StaleResult,
    InvalidLineage,
    InvalidCoverage,
    QualityPolicy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractError {
    pub code: ContractErrorCode,
    pub path: String,
    pub message: String,
}

impl ContractError {
    pub(crate) fn new(
        code: ContractErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} at {}: {}", self.code, self.path, self.message)
    }
}

impl std::error::Error for ContractError {}

/// Shared library/MCP validation result. Valid means structurally admissible,
/// not executable, authorized, economically selected or semantically verified.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlanValidation {
    Valid {
        identity: PlanIdentity,
        operation_order: Vec<OperationId>,
    },
    Invalid {
        error: ContractError,
    },
}

pub fn inspect_json(bytes: &[u8]) -> PlanValidation {
    match validate_json(bytes) {
        Ok(plan) => PlanValidation::Valid {
            identity: plan.plan().identity.clone(),
            operation_order: plan.operation_order().to_vec(),
        },
        Err(error) => PlanValidation::Invalid { error },
    }
}

/// Generate portable schemas from the same Rust definitions used at ingress.
pub fn wire_schemas() -> std::collections::BTreeMap<&'static str, schemars::Schema> {
    std::collections::BTreeMap::from([
        ("plan_request_v1", schemars::schema_for!(PlanRequest)),
        ("result_envelope_v1", schemars::schema_for!(ResultEnvelope)),
        ("plan_validation_v1", schemars::schema_for!(PlanValidation)),
    ])
}
