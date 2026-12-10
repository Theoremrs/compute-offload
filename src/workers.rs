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
pub mod structured_problem;

use std::collections::BTreeSet;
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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum WorkerError {
    #[error("invalid worker input: {0}")]
    InvalidInput(String),
    #[error("unsupported worker operation: {0}")]
    Unsupported(String),
    #[error("worker manifest does not match the admitted profile")]
    IncompatibleManifest,
    #[error("worker is unavailable: {0}")]
    Unavailable(TransportError),
    #[error(transparent)]
    Contract(ContractError),
    #[error(transparent)]
    Transport(TransportError),
    #[error("invalid worker inference call: {0}")]
    InvalidCall(String),
    #[error("inference admission refused: {0}")]
    InferenceRejected(String),
    #[error("inference outcome or charge uncertain: {0}")]
    InferenceUncertain(String),
    #[error(transparent)]
    Budget(BudgetError),
    #[error("invalid worker output: {0}")]
    InvalidOutput(String),
    #[error("semantic worker failed: {0}")]
    EngineFailed(String),
    /// The worker's manifest omits the operator this plan declares.
    #[error("worker does not advertise the {0} operator")]
    OperatorUnsupported(String),
    #[error("semantic worker attempt is already running")]
    AttemptBusy,
    #[error("semantic worker attempt has a different binding")]
    AttemptConflict,
    #[error("semantic worker attempt stopped before commitment")]
    AttemptInterrupted,
    #[error("semantic worker attempt storage: {0}")]
    AttemptStorage(String),
}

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
    execute_fragment(
        Invocation {
            plan,
            request,
            profile,
            budget,
            inference,
        },
        FILTER,
    )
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
    execute_fragment(
        Invocation {
            plan,
            request,
            profile,
            budget,
            inference,
        },
        MAP,
    )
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
    execute_durable(
        store,
        scope,
        Invocation {
            plan,
            request,
            profile,
            budget,
            inference,
        },
        FILTER,
    )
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
    execute_durable(
        store,
        scope,
        Invocation {
            plan,
            request,
            profile,
            budget,
            inference,
        },
        MAP,
    )
}

/// One host request to run a fragment, as every entry point receives it.
struct Invocation<'a> {
    plan: &'a ValidatedPlan,
    request: &'a FilterRequest,
    profile: &'a WorkerProfile,
    budget: &'a BudgetLedger,
    inference: &'a dyn WorkerInference,
}

fn execute_fragment(
    call: Invocation<'_>,
    operator: &'static str,
) -> Result<FilterExecution, WorkerError> {
    let fragment = AdmittedFragment::new(call.plan, call.request, call.profile, operator)?;
    let attempt = stable_hash((
        fragment.identity,
        &fragment.operation.id,
        &call.request.invocation,
    ));
    fragment.execute(
        call.plan,
        call.profile,
        call.budget,
        call.inference,
        &attempt,
        None,
    )
}

fn execute_durable(
    store: &FileWorkerAttemptStore,
    scope: &str,
    call: Invocation<'_>,
    operator: &'static str,
) -> Result<FilterExecution, WorkerError> {
    let Invocation {
        plan,
        request,
        profile,
        budget,
        inference,
    } = call;
    let fragment = AdmittedFragment::new(plan, request, profile, operator)?;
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

/// What a final answer frame must agree with, and how its refusals read.
struct Answer {
    operator: &'static str,
    wrong_kind: &'static str,
    unaccounted: &'static str,
}

const FILTER_ANSWER: Answer = Answer {
    operator: FILTER,
    wrong_kind: "a map worker answered with a filter result",
    unaccounted: "filter did not account for any semantic execution",
};

const MAP_ANSWER: Answer = Answer {
    operator: MAP,
    wrong_kind: "a filter worker answered with a map result",
    unaccounted: "map did not account for any semantic execution",
};

fn executed_semantic_work(call: &WorkerCall) -> bool {
    call.reservation.kind == crate::budget::SpendKind::SemanticWork && call.receipt.is_some()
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
        let fragment = installed_fragment(logical, request, profile)?;
        let operation = operation_for(logical, fragment, operator)?;
        validate_profile(profile)?;
        validate_rows(logical, request)?;
        let relation = serde_json::to_value(&request.relation).expect("relation handle serializes");
        if operation.input != relation {
            return Err(WorkerError::InvalidInput(
                "materialization does not match the declared input".into(),
            ));
        }
        plan.validate_resolved_input(&operation.id, &relation)?;
        let expression = operator_expression(operation, operator)?;
        let run_frame = encode(&RunFrame::new(
            request,
            operator,
            &expression,
            &profile.models,
        ))?;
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
        let answer = loop {
            match worker.receive()? {
                WorkerFrame::Infer {
                    id,
                    purpose,
                    request,
                } => broker_call(&mut worker, calls, id, purpose, request)?,
                answer => break answer,
            }
        };
        self.accept_answer(worker, calls, answer)
    }

    fn accept_answer(
        &self,
        worker: WorkerProcess,
        calls: &InferenceRun<'_>,
        answer: WorkerFrame,
    ) -> Result<WorkerResult, WorkerError> {
        match answer {
            WorkerFrame::Result {
                invocation,
                kept_ids,
                details,
            } => {
                self.close_answer(worker, calls, &invocation, &FILTER_ANSWER)?;
                self.check_output(kept_ids, details)
            }
            WorkerFrame::Mapped {
                invocation,
                mappings,
                details,
            } => {
                self.close_answer(worker, calls, &invocation, &MAP_ANSWER)?;
                self.check_map_output(mappings, details)
            }
            WorkerFrame::Failed { invocation, reason } => {
                self.close_worker(worker, &invocation)?;
                Err(WorkerError::EngineFailed(reason))
            }
            WorkerFrame::Infer { .. } => {
                unreachable!("inference requests are brokered before an answer")
            }
        }
    }

    /// Accepts a final answer of the operator this fragment runs, from this
    /// invocation, after semantic execution that the budget accounted for.
    fn close_answer(
        &self,
        worker: WorkerProcess,
        calls: &InferenceRun<'_>,
        invocation: &InvocationId,
        answer: &Answer,
    ) -> Result<(), WorkerError> {
        if self.operator != answer.operator {
            return Err(WorkerError::InvalidOutput(answer.wrong_kind.into()));
        }
        self.close_worker(worker, invocation)?;
        if !self.request.rows.is_empty() && !calls.calls.iter().any(executed_semantic_work) {
            return Err(WorkerError::InvalidOutput(answer.unaccounted.into()));
        }
        Ok(())
    }

    fn close_worker(
        &self,
        worker: WorkerProcess,
        invocation: &InvocationId,
    ) -> Result<(), WorkerError> {
        self.check_invocation(invocation)?;
        worker.finish()?;
        Ok(())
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

fn installed_fragment<'a>(
    logical: &'a LogicalPlan,
    request: &FilterRequest,
    profile: &WorkerProfile,
) -> Result<&'a SemanticFragment, WorkerError> {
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
    Ok(fragment)
}

fn operation_for<'a>(
    logical: &'a LogicalPlan,
    fragment: &SemanticFragment,
    operator: &str,
) -> Result<&'a LogicalOperation, WorkerError> {
    match operator {
        FILTER => admitted_operation(
            logical,
            fragment,
            FILTER,
            &[CoverageScope::Full, CoverageScope::CandidateSubset],
        ),
        MAP => admitted_operation(logical, fragment, MAP, &[CoverageScope::Full]),
        _ => Err(WorkerError::Unsupported(format!(
            "unknown coordinator operator {operator}"
        ))),
    }
}

/// The predicate or instruction an admitted operation carries, bounded in size.
fn operator_expression(
    operation: &LogicalOperation,
    operator: &str,
) -> Result<String, WorkerError> {
    if operator == FILTER {
        let parameters: FilterParameters = parameters_of(operation)?;
        bounded_expression(
            parameters.predicate,
            MAX_PREDICATE_BYTES,
            "filter predicate is empty or oversized",
        )
    } else {
        let parameters: MapParameters = parameters_of(operation)?;
        bounded_expression(
            parameters.instruction,
            MAX_INSTRUCTION_BYTES,
            "map instruction is empty or oversized",
        )
    }
}

fn parameters_of<T: serde::de::DeserializeOwned>(
    operation: &LogicalOperation,
) -> Result<T, WorkerError> {
    serde_json::from_value(operation.parameters.clone())
        .map_err(|error| WorkerError::InvalidInput(error.to_string()))
}

fn bounded_expression(
    expression: String,
    limit: usize,
    refusal: &str,
) -> Result<String, WorkerError> {
    if expression.trim().is_empty() || expression.len() > limit {
        return Err(WorkerError::InvalidInput(refusal.into()));
    }
    Ok(expression)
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
    if !materializes_alone(fragment, operation)
        || !names_operator_v1(operation, operator)
        || !reads_scoped_rows(operation, coverages)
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

fn materializes_alone(fragment: &SemanticFragment, operation: &LogicalOperation) -> bool {
    fragment.operations.len() == 1 && fragment.materialized_outputs.contains(&operation.id)
}

fn names_operator_v1(operation: &LogicalOperation, operator: &str) -> bool {
    operation.operator.namespace.as_str() == "compute_offload"
        && operation.operator.name.as_str() == operator
        && operation.operator.version.get() == 1
}

/// A dependency-free scoped read producing rows through the chat capability
/// alone, at one of the admitted coverages.
fn reads_scoped_rows(operation: &LogicalOperation, coverages: &[CoverageScope]) -> bool {
    let capability = CapabilityId::new(CHAT_CAPABILITY).expect("valid builtin capability");
    operation.output_shape == OutputShape::Rows
        && operation.effect == EffectClass::ScopedRead
        && operation.dependencies.is_empty()
        && operation.capabilities == BTreeSet::from([capability])
        && coverages.contains(&operation.coverage)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_worker_error_message_is_pinned() {
        let detail = || "why".to_string();
        let cases = [
            (
                WorkerError::InvalidInput(detail()),
                "invalid worker input: why",
            ),
            (
                WorkerError::Unsupported(detail()),
                "unsupported worker operation: why",
            ),
            (
                WorkerError::IncompatibleManifest,
                "worker manifest does not match the admitted profile",
            ),
            (
                WorkerError::Unavailable(TransportError::Timeout),
                "worker is unavailable: worker deadline elapsed",
            ),
            (
                WorkerError::Contract(ContractError::new(
                    ContractErrorCode::Malformed,
                    "$.rows",
                    "bad",
                )),
                "Malformed at $.rows: bad",
            ),
            (
                WorkerError::Transport(TransportError::UnexpectedEof),
                "worker stream ended before the next frame",
            ),
            (
                WorkerError::InvalidCall(detail()),
                "invalid worker inference call: why",
            ),
            (
                WorkerError::InferenceRejected(detail()),
                "inference admission refused: why",
            ),
            (
                WorkerError::InferenceUncertain(detail()),
                "inference outcome or charge uncertain: why",
            ),
            (
                WorkerError::Budget(BudgetError::InvalidEstimate { reason: detail() }),
                "invalid budget estimate: why",
            ),
            (
                WorkerError::InvalidOutput(detail()),
                "invalid worker output: why",
            ),
            (
                WorkerError::EngineFailed(detail()),
                "semantic worker failed: why",
            ),
            (
                WorkerError::OperatorUnsupported("semantic_filter".to_string()),
                "worker does not advertise the semantic_filter operator",
            ),
            (
                WorkerError::AttemptBusy,
                "semantic worker attempt is already running",
            ),
            (
                WorkerError::AttemptConflict,
                "semantic worker attempt has a different binding",
            ),
            (
                WorkerError::AttemptInterrupted,
                "semantic worker attempt stopped before commitment",
            ),
            (
                WorkerError::AttemptStorage(detail()),
                "semantic worker attempt storage: why",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }
}
