//! Portable control records. Large source bodies stay behind relation handles.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroU64};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::identity::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum ContractVersion {
    #[serde(rename = "1")]
    V1,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanIdentity {
    pub run: RunId,
    pub plan: PlanId,
    pub revision: NonZeroU64,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperatorRef {
    pub namespace: OperatorName,
    pub name: OperatorName,
    pub version: NonZeroU32,
}

/// Host-owned semantics, extensible without a core enum or an executable plugin.
/// Declaring a descriptor does not install or authorize an implementation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperatorDefinition {
    pub operator: OperatorRef,
    pub parameter_schema: Value,
    pub effects: BTreeSet<EffectClass>,
    pub required_capabilities: BTreeSet<CapabilityId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaDefinition {
    pub id: SchemaId,
    /// Self-contained JSON Schema, Draft 2020-12; remote/file retrieval is refused.
    pub document: Value,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RelationHandle {
    pub id: RelationId,
    pub snapshot: RevisionId,
    pub scope: ScopeId,
    pub adapter: AdapterId,
    pub schema: SchemaId,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceLocator {
    Whole,
    /// Half-open byte offsets into the named extraction revision.
    Bytes {
        start: u64,
        end: u64,
    },
    /// One-based page number in the named extraction revision.
    Page {
        page: NonZeroU32,
    },
    /// Zero-based half-open table rectangle.
    Cells {
        table: OperatorName,
        row_start: u64,
        row_end: u64,
        column_start: u64,
        column_end: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceRef {
    pub id: SourceId,
    pub revision: RevisionId,
    pub extraction: RevisionId,
    pub locator: SourceLocator,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    Pure,
    ScopedRead,
    Write,
    ExternalAction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum QualityPolicy {
    Require {
        metric: OperatorName,
        minimum: UnitInterval,
    },
    PermitDegraded {
        metric: OperatorName,
        minimum: UnitInterval,
    },
    Exploratory,
}

/// Finite probability or normalized score. Its meaning belongs to its metric.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "f64", into = "f64")]
#[schemars(!try_from, !into)]
pub struct UnitInterval(#[schemars(range(min = 0.0, max = 1.0))] f64);

impl TryFrom<f64> for UnitInterval {
    type Error = super::ContractError;
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if !(0.0..=1.0).contains(&value) {
            return Err(super::ContractError::new(
                super::ContractErrorCode::Malformed,
                "score",
                "expected a finite score in [0,1]",
            ));
        }
        Ok(Self(value))
    }
}

impl From<UnitInterval> for f64 {
    fn from(value: UnitInterval) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoverageScope {
    Full,
    CandidateSubset,
    Sampled,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutputShape {
    Scalar,
    Rows,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogicalOperation {
    pub id: OperationId,
    pub operator: OperatorRef,
    /// Existing nested `$from` / `path` binding syntax. Dependencies are explicit.
    pub input: Value,
    pub input_schema: SchemaId,
    pub output_schema: SchemaId,
    pub output_relation: RelationHandle,
    pub output_shape: OutputShape,
    pub parameters: Value,
    pub dependencies: BTreeSet<OperationId>,
    pub effect: EffectClass,
    pub capabilities: BTreeSet<CapabilityId>,
    pub quality: QualityPolicy,
    pub coverage: CoverageScope,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackendRef {
    pub id: BackendId,
    pub version: RevisionId,
}

/// A declared delegation boundary, not an executed or schedulable physical plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SemanticFragment {
    pub id: FragmentId,
    pub backend: BackendRef,
    pub operations: BTreeSet<OperationId>,
    pub materialized_outputs: BTreeSet<OperationId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogicalPlan {
    pub version: ContractVersion,
    pub identity: PlanIdentity,
    pub scope: ScopeId,
    pub schemas: Vec<SchemaDefinition>,
    pub sources: Vec<SourceRef>,
    pub relations: Vec<RelationHandle>,
    pub operations: Vec<LogicalOperation>,
    pub fragments: Vec<SemanticFragment>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanRequest {
    pub plan: LogicalPlan,
    pub operators: Vec<OperatorDefinition>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RowRef {
    pub relation: RelationId,
    pub snapshot: RevisionId,
    pub row: RowId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RowLineage {
    /// Stable within the result relation's immutable snapshot.
    pub row: RowId,
    /// Location in this result value; this pointer is not the durable identity.
    pub pointer: String,
    pub parents: Vec<RowRef>,
    pub sources: Vec<SourceRef>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceClass {
    ExactComputation,
    StructuralValidation,
    SolverResult,
    SourceAssertion,
    SemanticJudgment,
    ModelHypothesis,
    Unresolved,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub scope: CoverageScope,
    pub evaluated: u64,
    pub total: Option<u64>,
    pub omissions: Vec<String>,
}

/// Failure/unknown/blocked cannot carry a successful empty value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResultOutcome {
    Complete { value: Value },
    Partial { value: Value, reason: String },
    Degraded { value: Value, reason: String },
    Failed { reason: String },
    Unknown { reason: String },
    Blocked { reason: String },
}

impl ResultOutcome {
    pub fn value(&self) -> Option<&Value> {
        match self {
            Self::Complete { value }
            | Self::Partial { value, .. }
            | Self::Degraded { value, .. } => Some(value),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResultEnvelope {
    pub version: ContractVersion,
    pub plan: PlanIdentity,
    pub operation: OperationId,
    pub invocation: InvocationId,
    pub backend: BackendRef,
    pub output_schema: SchemaId,
    pub relation: RelationHandle,
    pub outcome: ResultOutcome,
    pub evidence: Vec<EvidenceClass>,
    pub quality: Vec<QualityEvidence>,
    pub coverage: Coverage,
    pub lineage: Vec<RowLineage>,
    pub receipts: Vec<ReceiptId>,
}

/// Orthogonal reports; raw confidence and observed labels are never silently
/// substituted for a calibrated estimate used by a declared quality policy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QualityEvidence {
    RawConfidence {
        value: UnitInterval,
    },
    CalibratedEstimate {
        metric: OperatorName,
        value: UnitInterval,
        calibration: ReceiptId,
    },
    ObservedOutcome {
        metric: OperatorName,
        passed: bool,
        observation: ReceiptId,
    },
}
