//! Versioned, host-mediated workers for bounded semantic filter and map
//! fragments.
//!
//! The host chooses the installed worker, authenticates the input scope, and
//! owns inference, token estimates and pricing. Executables are trusted
//! installed adapters. The stdio boundary carries data and brokered calls.
//! A worker's manifest must advertise the operator a fragment declares before
//! any row, call or reservation is dispatched.

mod attempt;
mod inference;
mod process;

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use attempt::{FileWorkerAttemptStore, WorkerAttemptStatus};
pub use inference::{
    ChatMessage, ChatRole, CompletionRequest, WorkerCall, WorkerInference, WorkerModel,
};
pub use process::{TransportError, WorkerCommand};

use crate::budget::{BudgetError, BudgetLedger};
use crate::contracts::*;
use crate::graph::stable_hash;

use attempt::LockedAttempt;
use inference::{InferenceRun, Purpose};
pub(crate) use process::encode;
use process::WorkerProcess;

const PROTOCOL: u8 = 1;
const FILTER: &str = "semantic_filter";
const MAP: &str = "semantic_map";
const CHAT_CAPABILITY: &str = "inference.chat";
const MAX_ROWS: usize = 128;
const MAX_TEXT_BYTES: usize = 32_768;
const MAX_PREDICATE_BYTES: usize = 4_096;
const MAX_INSTRUCTION_BYTES: usize = 4_096;
const MAX_MODELS: usize = 8;

#[derive(Clone, Debug)]
pub struct WorkerProfile {
    pub backend: BackendRef,
    pub command: WorkerCommand,
    pub models: Vec<WorkerModel>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerManifest {
    pub protocol: u8,
    pub backend: BackendId,
    pub backend_version: RevisionId,
    pub library_version: String,
    pub adapter_version: String,
    pub operators: BTreeSet<String>,
    pub min_models: usize,
    pub max_models: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilterRow {
    pub id: RowId,
    pub text: String,
    pub sources: Vec<SourceRef>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilterRequest {
    pub fragment: FragmentId,
    pub invocation: InvocationId,
    /// This materialization must come from the live host's authorized scope.
    pub relation: RelationHandle,
    pub rows: Vec<FilterRow>,
}

/// A map materialization is the same bounded, scoped row set a filter uses;
/// only the declared operator and its parameter differ.
pub type MapRequest = FilterRequest;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FilterExecution {
    pub result: ResultEnvelope,
    pub manifest: Option<WorkerManifest>,
    pub calls: Vec<WorkerCall>,
    /// Each backend reports its own physical decisions and measurements.
    pub backend_details: Option<Value>,
    pub error: Option<WorkerError>,
}

/// A map execution reuses the filter's envelope, calls and diagnostics.
pub type MapExecution = FilterExecution;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum WorkerError {
    InvalidInput(String),
    Unsupported(String),
    IncompatibleManifest,
    Unavailable(TransportError),
    Contract(ContractError),
    Transport(TransportError),
    InvalidCall(String),
    InferenceRejected(String),
    InferenceUncertain(String),
    Budget(BudgetError),
    InvalidOutput(String),
    EngineFailed(String),
    /// The worker's manifest omits the operator this plan declares.
    OperatorUnsupported(String),
    AttemptBusy,
    AttemptConflict,
    AttemptInterrupted,
    AttemptStorage(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(detail) => write!(f, "invalid worker input: {detail}"),
            Self::Unsupported(detail) => write!(f, "unsupported worker operation: {detail}"),
            Self::IncompatibleManifest => {
                f.write_str("worker manifest does not match the admitted profile")
            }
            Self::Unavailable(error) => write!(f, "worker is unavailable: {error}"),
            Self::Contract(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
            Self::InvalidCall(detail) => write!(f, "invalid worker inference call: {detail}"),
            Self::InferenceRejected(detail) => write!(f, "inference admission refused: {detail}"),
            Self::InferenceUncertain(detail) => {
                write!(f, "inference outcome or charge uncertain: {detail}")
            }
            Self::Budget(error) => error.fmt(f),
            Self::InvalidOutput(detail) => write!(f, "invalid worker output: {detail}"),
            Self::EngineFailed(detail) => write!(f, "semantic worker failed: {detail}"),
            Self::OperatorUnsupported(operator) => {
                write!(f, "worker does not advertise the {operator} operator")
            }
            Self::AttemptBusy => f.write_str("semantic worker attempt is already running"),
            Self::AttemptConflict => f.write_str("semantic worker attempt has a different binding"),
            Self::AttemptInterrupted => {
                f.write_str("semantic worker attempt stopped before commitment")
            }
            Self::AttemptStorage(detail) => write!(f, "semantic worker attempt storage: {detail}"),
        }
    }
}

impl std::error::Error for WorkerError {}

impl From<ContractError> for WorkerError {
    fn from(error: ContractError) -> Self {
        Self::Contract(error)
    }
}

impl From<TransportError> for WorkerError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<BudgetError> for WorkerError {
    fn from(error: BudgetError) -> Self {
        Self::Budget(error)
    }
}

/// Execute one declared one-operation filter fragment through its installed
/// worker. Admission errors return before dispatch. A started invocation
/// returns a typed outcome and the calls already reconciled or still exposed.
pub fn execute_semantic_filter(
    plan: &ValidatedPlan,
    request: &FilterRequest,
    profile: &WorkerProfile,
    budget: &BudgetLedger,
    inference: &dyn WorkerInference,
) -> Result<FilterExecution, WorkerError> {
    let fragment = AdmittedFragment::new(plan, request, profile, FILTER)?;
    let attempt = stable_hash((
        fragment.identity,
        &fragment.operation.id,
        &request.invocation,
    ));
    fragment.execute(plan, profile, budget, inference, &attempt, None)
}

/// Execute one declared one-operation map fragment. A map transforms every
/// authorized row, so it is admitted only with full coverage and must return
/// exactly one value per input row.
pub fn execute_semantic_map(
    plan: &ValidatedPlan,
    request: &MapRequest,
    profile: &WorkerProfile,
    budget: &BudgetLedger,
    inference: &dyn WorkerInference,
) -> Result<MapExecution, WorkerError> {
    let fragment = AdmittedFragment::new(plan, request, profile, MAP)?;
    let attempt = stable_hash((
        fragment.identity,
        &fragment.operation.id,
        &request.invocation,
    ));
    fragment.execute(plan, profile, budget, inference, &attempt, None)
}

/// Execute through a host-private attempt store. After a committed response
/// is lost, an identical retry returns that response without dispatch. An
/// interrupted attempt requires the host to inspect its calls and decide how
/// to reconcile exposure before admitting a distinct retry. Replayed calls
/// are evidence for host reconciliation and do not mutate the supplied ledger.
pub fn execute_semantic_filter_durable(
    store: &FileWorkerAttemptStore,
    scope: &str,
    plan: &ValidatedPlan,
    request: &FilterRequest,
    profile: &WorkerProfile,
    budget: &BudgetLedger,
    inference: &dyn WorkerInference,
) -> Result<FilterExecution, WorkerError> {
    let fragment = AdmittedFragment::new(plan, request, profile, FILTER)?;
    let journal = store.lock(scope, plan, request)?;
    if let Some(execution) = journal.admit(plan, request, profile)? {
        return Ok(execution);
    }
    let attempt = stable_hash((
        scope,
        fragment.identity,
        &fragment.operation.id,
        &request.invocation,
    ));
    let execution = fragment.execute(plan, profile, budget, inference, &attempt, Some(&journal))?;
    plan.validate_result(&execution.result)?;
    journal.commit(&execution)?;
    Ok(execution)
}

/// Execute a map fragment through a host-private attempt store, with the same
/// recovery and duplicate-refusal guarantees as [`execute_semantic_filter_durable`].
/// Attempt identity is already scoped by fragment and invocation, so a map
/// attempt never collides with a filter attempt under the same run.
pub fn execute_semantic_map_durable(
    store: &FileWorkerAttemptStore,
    scope: &str,
    plan: &ValidatedPlan,
    request: &MapRequest,
    profile: &WorkerProfile,
    budget: &BudgetLedger,
    inference: &dyn WorkerInference,
) -> Result<MapExecution, WorkerError> {
    let fragment = AdmittedFragment::new(plan, request, profile, MAP)?;
    let journal = store.lock(scope, plan, request)?;
    if let Some(execution) = journal.admit(plan, request, profile)? {
        return Ok(execution);
    }
    let attempt = stable_hash((
        scope,
        fragment.identity,
        &fragment.operation.id,
        &request.invocation,
    ));
    let execution = fragment.execute(plan, profile, budget, inference, &attempt, Some(&journal))?;
    plan.validate_result(&execution.result)?;
    journal.commit(&execution)?;
    Ok(execution)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilterParameters {
    predicate: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MapParameters {
    instruction: String,
}

struct AdmittedFragment<'a> {
    request: &'a FilterRequest,
    operation: &'a LogicalOperation,
    identity: &'a PlanIdentity,
    backend: &'a BackendRef,
    operator: &'static str,
    expression: String,
    run_frame: Vec<u8>,
}

impl<'a> AdmittedFragment<'a> {
    fn new(
        plan: &'a ValidatedPlan,
        request: &'a FilterRequest,
        profile: &WorkerProfile,
        operator: &'static str,
    ) -> Result<Self, WorkerError> {
        let logical = plan.plan();
        let fragment = logical
            .fragments
            .iter()
            .find(|fragment| fragment.id == request.fragment)
            .ok_or_else(|| WorkerError::InvalidInput("fragment is not declared".into()))?;
        if fragment.backend != profile.backend {
            return Err(WorkerError::Unsupported(
                "fragment backend does not match the installed profile".into(),
            ));
        }
        let operation = match operator {
            FILTER => admitted_operation(
                logical,
                fragment,
                FILTER,
                &[CoverageScope::Full, CoverageScope::CandidateSubset],
            )?,
            MAP => admitted_operation(logical, fragment, MAP, &[CoverageScope::Full])?,
            _ => {
                return Err(WorkerError::Unsupported(format!(
                    "unknown coordinator operator {operator}"
                )))
            }
        };
        validate_profile(profile)?;
        validate_rows(logical, request)?;
        let relation = serde_json::to_value(&request.relation).expect("relation handle serializes");
        if operation.input != relation {
            return Err(WorkerError::InvalidInput(
                "materialization does not match the declared input".into(),
            ));
        }
        plan.validate_resolved_input(&operation.id, &relation)?;
        let (expression, run_frame) = match operator {
            FILTER => {
                let parameters: FilterParameters =
                    serde_json::from_value(operation.parameters.clone())
                        .map_err(|error| WorkerError::InvalidInput(error.to_string()))?;
                if parameters.predicate.trim().is_empty()
                    || parameters.predicate.len() > MAX_PREDICATE_BYTES
                {
                    return Err(WorkerError::InvalidInput(
                        "filter predicate is empty or oversized".into(),
                    ));
                }
                let run_frame = encode(&RunFrame::new(
                    request,
                    FILTER,
                    &parameters.predicate,
                    &profile.models,
                ))?;
                (parameters.predicate, run_frame)
            }
            MAP => {
                let parameters: MapParameters =
                    serde_json::from_value(operation.parameters.clone())
                        .map_err(|error| WorkerError::InvalidInput(error.to_string()))?;
                if parameters.instruction.trim().is_empty()
                    || parameters.instruction.len() > MAX_INSTRUCTION_BYTES
                {
                    return Err(WorkerError::InvalidInput(
                        "map instruction is empty or oversized".into(),
                    ));
                }
                let run_frame = encode(&RunFrame::new(
                    request,
                    MAP,
                    &parameters.instruction,
                    &profile.models,
                ))?;
                (parameters.instruction, run_frame)
            }
            _ => unreachable!("validated above"),
        };
        Ok(Self {
            request,
            operation,
            identity: &logical.identity,
            backend: &fragment.backend,
            operator,
            expression,
            run_frame,
        })
    }

    fn execute(
        mut self,
        plan: &ValidatedPlan,
        profile: &WorkerProfile,
        budget: &BudgetLedger,
        inference: &dyn WorkerInference,
        attempt: &str,
        journal: Option<&LockedAttempt>,
    ) -> Result<FilterExecution, WorkerError> {
        let mut calls = InferenceRun::new(
            budget,
            inference,
            &profile.models,
            attempt,
            self.operation.id.as_str(),
            journal,
        );
        let mut manifest = None;
        let run_frame = std::mem::take(&mut self.run_frame);
        let outcome = self.invoke(profile, run_frame, &mut manifest, &mut calls);
        if let Err(error @ WorkerError::AttemptStorage(_)) = outcome {
            return Err(error);
        }
        Ok(self.report(plan, manifest, calls.calls, outcome))
    }

    fn invoke(
        &self,
        profile: &WorkerProfile,
        run_frame: Vec<u8>,
        manifest: &mut Option<WorkerManifest>,
        calls: &mut InferenceRun<'_>,
    ) -> Result<WorkerResult, WorkerError> {
        let mut worker = profile
            .command
            .start(profile.timeout)
            .map_err(startup_error)?;
        let hello = worker.receive::<Hello>()?;
        if hello.kind != "hello" || !hello.manifest.compatible(profile) {
            return Err(WorkerError::IncompatibleManifest);
        }
        if !hello.manifest.supports(self.operator) {
            return Err(WorkerError::OperatorUnsupported(self.operator.to_string()));
        }
        *manifest = Some(hello.manifest);
        worker.send_encoded(run_frame)?;
        self.receive_output(worker, calls)
    }

    fn receive_output(
        &self,
        mut worker: WorkerProcess,
        calls: &mut InferenceRun<'_>,
    ) -> Result<WorkerResult, WorkerError> {
        loop {
            match worker.receive()? {
                WorkerFrame::Infer {
                    id,
                    purpose,
                    request,
                } => {
                    broker_call(&mut worker, calls, id, purpose, request)?;
                }
                WorkerFrame::Result {
                    invocation,
                    kept_ids,
                    details,
                } => {
                    if self.operator != FILTER {
                        return Err(WorkerError::InvalidOutput(
                            "a map worker answered with a filter result".into(),
                        ));
                    }
                    self.check_invocation(&invocation)?;
                    worker.finish()?;
                    if !self.request.rows.is_empty()
                        && !calls.calls.iter().any(|call| {
                            call.reservation.kind == crate::budget::SpendKind::SemanticWork
                                && call.receipt.is_some()
                        })
                    {
                        return Err(WorkerError::InvalidOutput(
                            "filter did not account for any semantic execution".into(),
                        ));
                    }
                    return self.check_output(kept_ids, details);
                }
                WorkerFrame::Mapped {
                    invocation,
                    mappings,
                    details,
                } => {
                    if self.operator != MAP {
                        return Err(WorkerError::InvalidOutput(
                            "a filter worker answered with a map result".into(),
                        ));
                    }
                    self.check_invocation(&invocation)?;
                    worker.finish()?;
                    if !self.request.rows.is_empty()
                        && !calls.calls.iter().any(|call| {
                            call.reservation.kind == crate::budget::SpendKind::SemanticWork
                                && call.receipt.is_some()
                        })
                    {
                        return Err(WorkerError::InvalidOutput(
                            "map did not account for any semantic execution".into(),
                        ));
                    }
                    return self.check_map_output(mappings, details);
                }
                WorkerFrame::Failed { invocation, reason } => {
                    self.check_invocation(&invocation)?;
                    worker.finish()?;
                    return Err(WorkerError::EngineFailed(reason));
                }
            }
        }
    }

    fn check_invocation(&self, invocation: &InvocationId) -> Result<(), WorkerError> {
        if invocation != &self.request.invocation {
            return Err(WorkerError::InvalidOutput(
                "result belongs to a different invocation".into(),
            ));
        }
        Ok(())
    }

    fn check_output(
        &self,
        kept_ids: Vec<RowId>,
        details: serde_json::Map<String, Value>,
    ) -> Result<WorkerResult, WorkerError> {
        let count = kept_ids.len();
        let kept: BTreeSet<_> = kept_ids.into_iter().collect();
        let mut matched = Vec::new();
        let mut lineage = Vec::new();
        for row in &self.request.rows {
            if kept.contains(&row.id) {
                lineage.push(RowLineage {
                    row: row.id.clone(),
                    pointer: format!("/{}", matched.len()),
                    parents: vec![RowRef {
                        relation: self.request.relation.id.clone(),
                        snapshot: self.request.relation.snapshot.clone(),
                        row: row.id.clone(),
                    }],
                    sources: row.sources.clone(),
                });
                matched.push(json!({"id": row.id, "text": row.text}));
            }
        }
        if matched.len() != count {
            return Err(WorkerError::InvalidOutput(
                "worker returned duplicate or unknown row IDs".into(),
            ));
        }
        Ok(WorkerResult {
            rows: Value::Array(matched),
            lineage,
            details: Value::Object(details),
        })
    }

    fn check_map_output(
        &self,
        mappings: Vec<MappedRow>,
        details: serde_json::Map<String, Value>,
    ) -> Result<WorkerResult, WorkerError> {
        if mappings.len() != self.request.rows.len() {
            return Err(WorkerError::InvalidOutput(
                "a map must return exactly one value per input row".into(),
            ));
        }
        let mut matched = Vec::new();
        let mut lineage = Vec::new();
        for (row, mapping) in self.request.rows.iter().zip(&mappings) {
            if row.id != mapping.id {
                return Err(WorkerError::InvalidOutput(
                    "map output does not follow the input row order".into(),
                ));
            }
            if mapping.text.len() > MAX_TEXT_BYTES || mapping.text.trim().is_empty() {
                return Err(WorkerError::InvalidOutput(
                    "mapped text is empty or oversized".into(),
                ));
            }
            lineage.push(RowLineage {
                row: row.id.clone(),
                pointer: format!("/{}", matched.len()),
                parents: vec![RowRef {
                    relation: self.request.relation.id.clone(),
                    snapshot: self.request.relation.snapshot.clone(),
                    row: row.id.clone(),
                }],
                sources: row.sources.clone(),
            });
            matched.push(json!({"id": row.id, "text": mapping.text}));
        }
        Ok(WorkerResult {
            rows: Value::Array(matched),
            lineage,
            details: Value::Object(details),
        })
    }
}

fn validate_profile(profile: &WorkerProfile) -> Result<(), WorkerError> {
    let aliases: BTreeSet<_> = profile.models.iter().map(|model| &model.alias).collect();
    if aliases.len() != profile.models.len()
        || !(1..=MAX_MODELS).contains(&aliases.len())
        || profile.models.iter().any(|model| {
            OperatorName::new(&model.alias).is_err() || model.model_id.trim().is_empty()
        })
        || profile.timeout.is_zero()
        || profile.timeout > Duration::from_secs(300)
    {
        return Err(WorkerError::InvalidInput(
            "profile requires bounded time and distinct allowed models".into(),
        ));
    }
    Ok(())
}

fn admitted_operation<'a>(
    plan: &'a LogicalPlan,
    fragment: &SemanticFragment,
    operator: &str,
    coverages: &[CoverageScope],
) -> Result<&'a LogicalOperation, WorkerError> {
    let operation = plan
        .operations
        .iter()
        .find(|operation| fragment.operations.contains(&operation.id))
        .ok_or_else(|| WorkerError::Unsupported(format!("fragment contains no {operator}")))?;
    let capability = CapabilityId::new(CHAT_CAPABILITY).expect("valid builtin capability");
    if fragment.operations.len() != 1
        || !fragment.materialized_outputs.contains(&operation.id)
        || operation.operator.namespace.as_str() != "compute_offload"
        || operation.operator.name.as_str() != operator
        || operation.operator.version.get() != 1
        || operation.output_shape != OutputShape::Rows
        || operation.effect != EffectClass::ScopedRead
        || !operation.dependencies.is_empty()
        || operation.capabilities != BTreeSet::from([capability])
        || !coverages.contains(&operation.coverage)
    {
        return Err(WorkerError::Unsupported(format!(
            "expected one materialized scoped {operator} v1 over a declared input relation"
        )));
    }
    if matches!(operation.quality, QualityPolicy::Require { .. }) {
        return Err(WorkerError::Unsupported(
            "worker has no calibrated estimate for the required quality policy".into(),
        ));
    }
    Ok(operation)
}

fn validate_rows(plan: &LogicalPlan, request: &FilterRequest) -> Result<(), WorkerError> {
    if !plan.relations.contains(&request.relation) {
        return Err(WorkerError::InvalidInput(
            "input is outside the declared relation snapshot or scope".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    let valid_rows = request.rows.len() <= MAX_ROWS
        && request.rows.iter().all(|row| {
            row.text.len() <= MAX_TEXT_BYTES
                && ids.insert(&row.id)
                && row
                    .sources
                    .iter()
                    .all(|source| plan.sources.contains(source))
        });
    if !valid_rows {
        return Err(WorkerError::InvalidInput(
            "invalid row limits, duplicate IDs or undeclared source lineage".into(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    #[serde(flatten)]
    manifest: WorkerManifest,
}

impl WorkerManifest {
    fn compatible(&self, profile: &WorkerProfile) -> bool {
        self.protocol == PROTOCOL
            && self.backend == profile.backend.id
            && self.backend_version == profile.backend.version
            && self.adapter_version == "1"
            && !self.library_version.is_empty()
            && (1..=MAX_MODELS).contains(&self.min_models)
            && self.max_models <= MAX_MODELS
            && (self.min_models..=self.max_models).contains(&profile.models.len())
    }

    fn supports(&self, operator: &str) -> bool {
        self.operators.contains(operator)
    }
}

#[derive(Serialize)]
struct WireRow<'a> {
    id: &'a RowId,
    text: &'a str,
}

#[derive(Serialize)]
struct RunFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    protocol: u8,
    invocation: &'a InvocationId,
    operator: &'static str,
    rows: Vec<WireRow<'a>>,
    models: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    predicate: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instruction: Option<&'a str>,
}

impl<'a> RunFrame<'a> {
    fn new(
        request: &'a FilterRequest,
        operator: &'static str,
        expression: &'a str,
        models: &'a [WorkerModel],
    ) -> Self {
        let (predicate, instruction) = if operator == MAP {
            (None, Some(expression))
        } else {
            (Some(expression), None)
        };
        Self {
            kind: "run",
            protocol: PROTOCOL,
            invocation: &request.invocation,
            operator,
            rows: request
                .rows
                .iter()
                .map(|row| WireRow {
                    id: &row.id,
                    text: &row.text,
                })
                .collect(),
            models: models.iter().map(|model| model.alias.as_str()).collect(),
            predicate,
            instruction,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct MappedRow {
    id: RowId,
    text: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WorkerFrame {
    Infer {
        id: String,
        purpose: Purpose,
        request: Value,
    },
    Result {
        invocation: InvocationId,
        kept_ids: Vec<RowId>,
        details: serde_json::Map<String, Value>,
    },
    Mapped {
        invocation: InvocationId,
        mappings: Vec<MappedRow>,
        details: serde_json::Map<String, Value>,
    },
    Failed {
        invocation: InvocationId,
        reason: String,
    },
}

struct WorkerResult {
    rows: Value,
    lineage: Vec<RowLineage>,
    details: Value,
}

fn broker_call(
    worker: &mut WorkerProcess,
    calls: &mut InferenceRun<'_>,
    id: String,
    purpose: Purpose,
    request: Value,
) -> Result<(), WorkerError> {
    match calls.complete(&id, purpose, request, worker.remaining()?) {
        Ok(response) => {
            worker.send(
                &json!({"type":"inference_result","id":id,"response":response,"error":null}),
            )?;
            Ok(())
        }
        Err(error) => {
            let _ = worker.send(&json!({"type":"inference_result","id":id,"response":null,"error":"host inference did not complete"}));
            Err(error)
        }
    }
}

fn startup_error(error: TransportError) -> WorkerError {
    match error {
        TransportError::Spawn(_) => WorkerError::Unavailable(error),
        other => WorkerError::Transport(other),
    }
}

impl AdmittedFragment<'_> {
    fn report(
        &self,
        plan: &ValidatedPlan,
        manifest: Option<WorkerManifest>,
        calls: Vec<WorkerCall>,
        outcome: Result<WorkerResult, WorkerError>,
    ) -> FilterExecution {
        let (mut result, mut backend_details, mut error) = match outcome {
            Ok(output) => {
                let outcome =
                    if matches!(self.operation.quality, QualityPolicy::PermitDegraded { .. }) {
                        ResultOutcome::Degraded {
                            value: output.rows,
                            reason: "no qualifying calibrated estimate".into(),
                        }
                    } else {
                        ResultOutcome::Complete { value: output.rows }
                    };
                (
                    self.envelope(outcome, output.lineage),
                    Some(output.details),
                    None,
                )
            }
            Err(error) => (self.failure_envelope(&error), None, Some(error)),
        };
        self.seal(&mut result, &manifest, &calls, &backend_details);
        if let Err(problem) = plan.validate_result(&result) {
            let problem = WorkerError::Contract(problem);
            result = self.failure_envelope(&problem);
            backend_details = None;
            error = Some(problem);
            self.seal(&mut result, &manifest, &calls, &backend_details);
        }
        FilterExecution {
            result,
            manifest,
            calls,
            backend_details,
            error,
        }
    }

    fn seal(
        &self,
        result: &mut ResultEnvelope,
        manifest: &Option<WorkerManifest>,
        calls: &[WorkerCall],
        details: &Option<Value>,
    ) {
        let digest = stable_hash((
            &result,
            &self.request.fragment,
            stable_hash((&self.request.relation, &self.request.rows, &self.expression)),
            manifest,
            calls,
            details,
        ));
        result
            .receipts
            .push(ReceiptId::new(digest).expect("valid receipt hash"));
        result.receipts.extend(
            calls
                .iter()
                .filter_map(|call| ReceiptId::new(&call.receipt.as_ref()?.receipt_hash).ok()),
        );
    }

    fn failure_envelope(&self, error: &WorkerError) -> ResultEnvelope {
        let reason = error.to_string();
        let outcome = match error {
            WorkerError::IncompatibleManifest
            | WorkerError::OperatorUnsupported(_)
            | WorkerError::Unavailable(_)
            | WorkerError::InferenceRejected(_)
            | WorkerError::Budget(_) => ResultOutcome::Blocked { reason },
            WorkerError::InferenceUncertain(_)
            | WorkerError::Transport(TransportError::Timeout) => ResultOutcome::Unknown { reason },
            _ => ResultOutcome::Failed { reason },
        };
        self.envelope(outcome, Vec::new())
    }

    fn envelope(&self, outcome: ResultOutcome, lineage: Vec<RowLineage>) -> ResultEnvelope {
        let has_value = outcome.value().is_some();
        let total = self.request.rows.len() as u64;
        ResultEnvelope {
            version: ContractVersion::V1,
            plan: self.identity.clone(),
            operation: self.operation.id.clone(),
            invocation: self.request.invocation.clone(),
            backend: self.backend.clone(),
            output_schema: self.operation.output_schema.clone(),
            relation: self.operation.output_relation.clone(),
            outcome,
            evidence: vec![if has_value {
                EvidenceClass::SemanticJudgment
            } else {
                EvidenceClass::Unresolved
            }],
            quality: Vec::new(),
            coverage: Coverage {
                scope: self.operation.coverage.clone(),
                evaluated: if has_value { total } else { 0 },
                total: Some(total),
                omissions: Vec::new(),
            },
            lineage,
            receipts: Vec::new(),
        }
    }
}
