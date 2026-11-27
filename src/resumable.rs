//! Protocol-agnostic resumable execution at synthesis boundaries.

pub mod adaptive;
pub mod checkpoint;
pub mod overlap;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::budget::{BudgetError, BudgetLedger, BudgetSnapshot, Reservation};
use crate::contracts::QualityPolicy;
use crate::executors::{
    admit_quality, dispatch_learned, prepare_operation_input, reconcile, reserve_for,
    ExecutionContext, ExecutionReceipt, ExecutionRun, ExecutorRegistry, LearnedDispatch,
};
use crate::graph::{stable_hash, GraphSnapshot};
use crate::{
    CalibrationSample, CostEstimate, ExecutorKind, OffloadLedger, OffloadPlan, Operation,
    OperationKind, OperationPlanner, PlannerConfig, QualityBlock,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "value")]
pub enum ExecutionOutcome {
    Complete(ExecutionRun),
    PendingSynthesis(PendingSynthesis),
    Failed(ExecutionFailure),
    /// An explicit `require` policy or budget refused a step before dispatch.
    /// Nothing was sent for the blocked operations; completed work is retained.
    Blocked(ExecutionFailure),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionFailure {
    pub error: ExecutionError,
    /// The partial run is retained so the failure can be replayed and audited.
    pub run: ExecutionRun,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum ExecutionError {
    DependencyDeadlock {
        blocked_operations: Vec<BlockedOperation>,
    },
    QualityPolicy {
        blocked_operations: Vec<QualityBlockedOperation>,
    },
    Budget {
        operation_id: String,
        error: BudgetError,
    },
    /// A strict prompt policy refused the synthesis prompt before any budget
    /// hold or dispatch: no valid counting basis, or insufficient room. The
    /// partial run is retained so the refusal can be replayed and audited.
    PromptRefused {
        operation_id: String,
        refusal: crate::context::AdmissionRefusal,
    },
    InvalidSynthesisSchema {
        operation_id: String,
        error: crate::contracts::ContractError,
    },
}

/// A step refused before dispatch by its declared quality policy.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct QualityBlockedOperation {
    pub operation_id: String,
    pub block: QualityBlock,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlockedOperation {
    pub operation_id: String,
    pub unsatisfied_dependencies: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PendingSynthesis {
    pub requests: Vec<SynthesisRequest>,
    /// Opaque, content-addressed serialized plan, receipts, and replay inputs.
    pub request_state: String,
}

/// Built only by the planner; hosts read it, so new fields are not breaking.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SynthesisRequest {
    pub operation_id: String,
    pub prompt: String,
    pub quality_floor: f64,
    /// The policy the reply will be admitted under; absent is exploratory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_policy: Option<QualityPolicy>,
    pub model_preferences: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Output room already counted under the strict prompt policy. Hosts must
    /// not ask their sampler to generate more than this. Absent when nothing
    /// was reserved, so a ceiling of zero is never handed on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_output_tokens: Option<NonZeroU64>,
}

impl SynthesisRequest {
    /// The message a native sampling transport sends for this request: the
    /// admitted prompt, plus the output schema instruction when one is declared.
    ///
    /// [`SynthesisRequest::prompt`] stays the bare rendering the planner and the
    /// reply contract work with, so a non-native reply and a persisted request are
    /// unchanged; this is the transport view of the same text. Both come from one
    /// formatter, so when the policy projected the instruction the host is handed
    /// exactly what admission counted, and when it did not this still appends the
    /// instruction v0 has always appended — framing the host was told to charge in
    /// its envelope.
    #[must_use]
    pub fn sampling_prompt(&self) -> String {
        match &self.output_schema {
            Some(schema) => crate::executors::schema_message(&self.prompt, schema),
            None => self.prompt.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SynthesisResult {
    pub operation_id: String,
    pub output: Value,
    #[serde(default)]
    pub cost: CostEstimate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_success: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum ResumeError {
    InvalidState {
        reason: String,
    },
    IntegrityMismatch,
    UnexpectedResult {
        operation_id: String,
    },
    DuplicateResult {
        operation_id: String,
    },
    MissingResult {
        operation_id: String,
    },
    InvalidTelemetry {
        operation_id: String,
        reason: String,
    },
    /// A budgeted reply was refused. The checkpoint still holds its reservation;
    /// these reported meters are evidence for recovery, not observed spend.
    RejectedMetering {
        operation_id: String,
        reason: String,
        accounting_evidence: Value,
    },
    InvalidOutput {
        operation_id: String,
        reason: String,
    },
    QualityPolicy {
        operation_id: String,
        reason: String,
    },
}

impl fmt::Display for ResumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidState { reason } => write!(f, "invalid request state: {reason}"),
            Self::IntegrityMismatch => write!(f, "request state integrity check failed"),
            Self::UnexpectedResult { operation_id } => {
                write!(f, "unexpected synthesis result for '{operation_id}'")
            }
            Self::DuplicateResult { operation_id } => {
                write!(f, "duplicate synthesis result for '{operation_id}'")
            }
            Self::MissingResult { operation_id } => {
                write!(f, "missing synthesis result for '{operation_id}'")
            }
            Self::InvalidTelemetry {
                operation_id,
                reason,
            }
            | Self::RejectedMetering {
                operation_id,
                reason,
                ..
            } => write!(
                f,
                "invalid synthesis telemetry for '{operation_id}': {reason}"
            ),
            Self::InvalidOutput {
                operation_id,
                reason,
            } => write!(f, "invalid synthesis output for '{operation_id}': {reason}"),
            Self::QualityPolicy {
                operation_id,
                reason,
            } => write!(
                f,
                "synthesis result for '{operation_id}' fails its quality policy: {reason}"
            ),
        }
    }
}

impl std::error::Error for ResumeError {}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadyOrder {
    #[default]
    SynthesisFirst,
    LocalFirst,
}

impl ReadyOrder {
    fn is_synthesis_first(&self) -> bool {
        *self == Self::SynthesisFirst
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct ResumeState {
    version: u8,
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: PlannerConfig,
    #[serde(default, skip_serializing_if = "ReadyOrder::is_synthesis_first")]
    ready_order: ReadyOrder,
    plan: OffloadPlan,
    receipts: Vec<ExecutionReceipt>,
    resolved_inputs: BTreeMap<String, Value>,
    ledger: OffloadLedger,
    calibration_samples: Vec<CalibrationSample>,
    /// Attempts awaiting a terminal receipt. These are not dependency results.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    handoffs: BTreeMap<String, Vec<ExecutionReceipt>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    learned_feedback: Vec<crate::feedback::LearnedFeedback>,
    pending_operation_ids: Vec<String>,
    /// Operations ready when the enclosing frontier was issued, including its
    /// pending requests. An overlap cannot admit work unblocked or appended
    /// later. Absent on older states, which offer no early work.
    #[serde(default)]
    frontier_operations: Vec<String>,
    #[serde(default)]
    budget: Option<BudgetSnapshot>,
    #[serde(default)]
    pending_reservations: Vec<Reservation>,
}

fn encode_state(state: &ResumeState) -> String {
    let state_value = serde_json::to_value(state).expect("resume state serializes");
    json!({
        "digest": stable_hash(&state_value),
        "state": state_value,
    })
    .to_string()
}

fn decode_state(request_state: &str) -> Result<ResumeState, ResumeError> {
    let envelope: Value =
        serde_json::from_str(request_state).map_err(|error| ResumeError::InvalidState {
            reason: error.to_string(),
        })?;
    let state_value = envelope
        .get("state")
        .cloned()
        .ok_or_else(|| ResumeError::InvalidState {
            reason: "missing state payload".to_string(),
        })?;
    let digest = envelope
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| ResumeError::InvalidState {
            reason: "missing state digest".to_string(),
        })?;
    if stable_hash(&state_value) != digest {
        return Err(ResumeError::IntegrityMismatch);
    }
    let state: ResumeState =
        serde_json::from_value(state_value).map_err(|error| ResumeError::InvalidState {
            reason: error.to_string(),
        })?;
    if state.version != 1 {
        return Err(ResumeError::InvalidState {
            reason: format!("unsupported resume-state version {}", state.version),
        });
    }
    Ok(state)
}

/// Snapshot already committed work without admitting any pending replies.
pub(crate) fn pending_progress(pending: &PendingSynthesis) -> Result<ExecutionRun, ResumeError> {
    let mut state = decode_state(&pending.request_state)?;
    let budget = restore_budget(&mut state)?;
    Ok(state.into_run(budget.as_ref()))
}

/// Identify the pending replies that require a schema-constrained output.
/// Transport adapters can use this to decode their reply envelopes before resume.
pub fn schema_constrained_synthesis_ids(
    request_state: &str,
) -> Result<BTreeSet<String>, ResumeError> {
    let state = decode_state(request_state)?;
    let pending: BTreeSet<_> = state.pending_operation_ids.into_iter().collect();
    Ok(state
        .plan
        .steps
        .into_iter()
        .map(|step| step.operation)
        .filter(|operation| {
            pending.contains(&operation.operation_id) && synthesis_schema(operation).is_some()
        })
        .map(|operation| operation.operation_id)
        .collect())
}

/// Execute exact work until the next synthesis frontier, or finish in one call
/// when the plan contains no model operations.
pub fn execute_until_synthesis(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: PlannerConfig,
) -> ExecutionOutcome {
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let planner = OperationPlanner::new(config.clone());
    execute_until_synthesis_with(operations, snapshot, config, &registry, &planner)
}

/// Execute with the same runtime services a later resume will receive: the
/// host's executor registry and planner (learned executors, calibrator, cache).
/// Serialized state carries references and receipts, never live services.
pub fn execute_until_synthesis_with(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: PlannerConfig,
    registry: &ExecutorRegistry,
    planner: &OperationPlanner,
) -> ExecutionOutcome {
    execute_with_ready_order(
        operations,
        snapshot,
        config,
        registry,
        planner,
        ReadyOrder::SynthesisFirst,
    )
}

pub(crate) fn execute_with_ready_order(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: PlannerConfig,
    registry: &ExecutorRegistry,
    planner: &OperationPlanner,
    ready_order: ReadyOrder,
) -> ExecutionOutcome {
    let operations = crate::executors::with_binding_dependencies(operations);
    let plan = planner.plan(operations.clone());
    let mut ledger = OffloadLedger::default();
    ledger.record_plan(&plan);
    let budget = config.budget.clone().map(BudgetLedger::new);
    let state = ResumeState {
        version: 1,
        operations,
        snapshot,
        config,
        ready_order,
        plan,
        receipts: Vec::new(),
        resolved_inputs: BTreeMap::new(),
        ledger,
        calibration_samples: Vec::new(),
        handoffs: BTreeMap::new(),
        learned_feedback: Vec::new(),
        pending_operation_ids: Vec::new(),
        frontier_operations: Vec::new(),
        budget: None,
        pending_reservations: Vec::new(),
    };
    if let Some(error) = invalid_synthesis_schema(&state.plan) {
        return ExecutionOutcome::Failed(ExecutionFailure {
            error,
            run: state.into_run(budget.as_ref()),
        });
    }
    advance(state, registry, budget.as_ref(), planner)
}

/// The output schema a synthesis operation declares, if any. The same read
/// serves reply validation and the counted prompt projection, so a request can
/// never be admitted against bytes a different schema was used for.
pub(crate) fn synthesis_schema(operation: &Operation) -> Option<&Value> {
    operation.interpretation.get("synthesis_output_schema")
}

pub(crate) fn validate_synthesis_output(
    operation: &Operation,
    output: &Value,
) -> Result<(), String> {
    let (OperationKind::NeuralSynthesis, Some(schema)) =
        (&operation.kind, synthesis_schema(operation))
    else {
        return Ok(());
    };
    let validator = crate::contracts::compile_schema(schema, "synthesis_output_schema")
        .map_err(|error| error.to_string())?;
    validator.validate(output).map_err(|error| {
        // Name the failing location without echoing the rejected value.
        format!(
            "synthesis output does not match its schema at '{}'",
            error.instance_path()
        )
    })
}

fn invalid_synthesis_schema(plan: &OffloadPlan) -> Option<ExecutionError> {
    plan.steps.iter().find_map(|step| {
        let operation = &step.operation;
        if operation.kind != OperationKind::NeuralSynthesis {
            return None;
        }
        crate::contracts::compile_schema(synthesis_schema(operation)?, "synthesis_output_schema")
            .err()
            .map(|error| ExecutionError::InvalidSynthesisSchema {
                operation_id: operation.operation_id.clone(),
                error,
            })
    })
}

/// Resume an opaque state with the client-provided synthesis results.
pub fn resume_plan(
    request_state: &str,
    results: Vec<SynthesisResult>,
) -> Result<ExecutionOutcome, ResumeError> {
    let registry = ExecutorRegistry::with_default_cpu_arms();
    resume_plan_with(
        request_state,
        results,
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    )
}

/// Resume with the host's runtime services. The planner in the checkpoint
/// supplies configuration; the caller supplies the live registry and learned
/// runtime, exactly as for initial execution.
pub fn resume_plan_with(
    request_state: &str,
    results: Vec<SynthesisResult>,
    registry: &ExecutorRegistry,
    planner: &OperationPlanner,
) -> Result<ExecutionOutcome, ResumeError> {
    let (state, budget) = prepare_resume(request_state, results)?;
    Ok(continue_execution(
        state,
        budget.as_ref(),
        registry,
        planner,
    ))
}

fn prepare_resume(
    request_state: &str,
    results: Vec<SynthesisResult>,
) -> Result<(ResumeState, Option<BudgetLedger>), ResumeError> {
    let mut state = decode_state(request_state)?;
    let budget = restore_budget(&mut state)?;
    let by_id = correlate_results(&state.pending_operation_ids, results)?;
    accept_replies(&mut state, by_id, budget.as_ref())?;
    state.pending_operation_ids.clear();
    state.pending_reservations.clear();
    Ok((state, budget))
}

fn continue_execution(
    state: ResumeState,
    budget: Option<&BudgetLedger>,
    registry: &ExecutorRegistry,
    planner: &OperationPlanner,
) -> ExecutionOutcome {
    let planner = OperationPlanner {
        config: state.config.clone(),
        cache: planner.cache.clone(),
        // The counters a strict policy names are deliberately not serialized in
        // the checkpoint: the host re-injects them here, on every resume.
        runtime: planner.runtime.clone(),
    };
    advance(state, registry, budget, &planner)
}

fn restore_budget(state: &mut ResumeState) -> Result<Option<BudgetLedger>, ResumeError> {
    match state.budget.take() {
        Some(snapshot) => {
            BudgetLedger::restore(snapshot)
                .map(Some)
                .map_err(|error| ResumeError::InvalidState {
                    reason: error.to_string(),
                })
        }
        None => Ok(state.config.budget.clone().map(BudgetLedger::new)),
    }
}

/// Record each correlated reply under its policy and reconcile its reservation.
fn accept_replies(
    state: &mut ResumeState,
    mut by_id: BTreeMap<String, SynthesisResult>,
    budget: Option<&BudgetLedger>,
) -> Result<(), ResumeError> {
    for operation_id in state.pending_operation_ids.clone() {
        let result = by_id
            .remove(&operation_id)
            .expect("checked result presence");
        let telemetry = (result.raw_confidence, result.observed_success);
        let reported_cost = result.cost;
        let reported_model_id = result.model_id.clone();
        let reservation = state
            .pending_reservations
            .iter()
            .find(|reservation| reservation.operation_id == operation_id);
        let rejected_metering = |reason| match reservation {
            Some(reservation) => ResumeError::RejectedMetering {
                operation_id: operation_id.clone(),
                reason,
                accounting_evidence: json!({
                    "reservation_id": reservation.reservation_id,
                    "reported_cost": reported_cost,
                    "reported_model_id": reported_model_id,
                }),
            },
            None => ResumeError::InvalidTelemetry {
                operation_id: operation_id.clone(),
                reason,
            },
        };
        let receipt =
            synthesis_receipt(state, &operation_id, result).map_err(|error| match error {
                ResumeError::InvalidTelemetry { reason, .. } => rejected_metering(reason),
                other => other,
            })?;
        reconcile(budget, reservation, &receipt)
            .map_err(|error| rejected_metering(error.to_string()))?;
        state.record_terminal(receipt);
        if let (Some(raw_score), Some(observed_success)) = telemetry {
            state.calibration_samples.push(CalibrationSample {
                raw_score,
                observed_success,
                weight: 1.0,
            });
        }
    }
    Ok(())
}

/// Every pending request needs exactly one correlated reply; extras, duplicates
/// and gaps are typed errors before any receipt is recorded.
fn correlate_results(
    pending: &[String],
    results: Vec<SynthesisResult>,
) -> Result<BTreeMap<String, SynthesisResult>, ResumeError> {
    let expected: BTreeSet<&String> = pending.iter().collect();
    let mut by_id = BTreeMap::new();
    for result in results {
        if !expected.contains(&result.operation_id) {
            return Err(ResumeError::UnexpectedResult {
                operation_id: result.operation_id,
            });
        }
        let operation_id = result.operation_id.clone();
        if by_id.insert(operation_id.clone(), result).is_some() {
            return Err(ResumeError::DuplicateResult { operation_id });
        }
    }
    for operation_id in pending {
        if !by_id.contains_key(operation_id) {
            return Err(ResumeError::MissingResult {
                operation_id: operation_id.clone(),
            });
        }
    }
    Ok(by_id)
}

/// Build the model receipt for one reply, keeping raw confidence as a typed
/// report and admitting it under the operation's declared quality policy.
fn synthesis_receipt(
    state: &ResumeState,
    operation_id: &str,
    result: SynthesisResult,
) -> Result<ExecutionReceipt, ResumeError> {
    let reports = telemetry_reports(operation_id, &result)?;
    let step = state
        .plan
        .steps
        .iter()
        .find(|step| step.operation.operation_id == operation_id)
        .expect("pending operation belongs to plan");
    check_synthesis_output(&step.operation, &result.output)?;
    let executor = match step.selected.executor {
        ExecutorKind::ExpensiveModel => ExecutorKind::ExpensiveModel,
        _ => ExecutorKind::CheapModel,
    };
    let model_id = result
        .model_id
        .or_else(|| step.selected.model_id.clone())
        .or_else(|| Some("client-synthesis".to_string()));
    let receipt = ExecutionReceipt::finalize_with_model(
        &step.operation,
        executor,
        model_id,
        result.cost,
        result.output,
    )
    .with_quality_reports(reports);
    refuse_quality_block(operation_id, admit_quality(&step.operation, receipt))
}

/// Refuse a reply whose cost or confidence is not valid telemetry, returning
/// its raw confidence as a typed report.
fn telemetry_reports(
    operation_id: &str,
    result: &SynthesisResult,
) -> Result<Vec<crate::contracts::QualityEvidence>, ResumeError> {
    let invalid = |error: &dyn fmt::Display| ResumeError::InvalidTelemetry {
        operation_id: operation_id.to_string(),
        reason: error.to_string(),
    };
    crate::budget::validate_estimate(result.cost).map_err(|error| invalid(&error))?;
    crate::contracts::UnitInterval::try_from(result.cost.quality)
        .map_err(|error| invalid(&error))?;
    let Some(raw_confidence) = result.raw_confidence else {
        return Ok(Vec::new());
    };
    Ok(vec![crate::contracts::QualityEvidence::RawConfidence {
        value: crate::contracts::UnitInterval::try_from(raw_confidence)
            .map_err(|error| invalid(&error))?,
    }])
}

/// Refuse an output that does not satisfy the operation's declared schema.
fn check_synthesis_output(operation: &Operation, output: &Value) -> Result<(), ResumeError> {
    validate_synthesis_output(operation, output).map_err(|reason| ResumeError::InvalidOutput {
        operation_id: operation.operation_id.clone(),
        reason,
    })
}

/// A receipt the quality policy blocked is a refusal, not a result.
fn refuse_quality_block(
    operation_id: &str,
    receipt: ExecutionReceipt,
) -> Result<ExecutionReceipt, ResumeError> {
    if let Some(blocked) = receipt.output.get("blocked") {
        return Err(ResumeError::QualityPolicy {
            operation_id: operation_id.to_string(),
            reason: blocked["reason"]
                .as_str()
                .unwrap_or("quality policy refused the result")
                .to_string(),
        });
    }
    Ok(receipt)
}

fn advance(
    mut state: ResumeState,
    registry: &ExecutorRegistry,
    budget: Option<&BudgetLedger>,
    planner: &OperationPlanner,
) -> ExecutionOutcome {
    let context = ExecutionContext {
        snapshot: state.snapshot.clone(),
    };
    loop {
        let receipts_by_id = receipts_by_id(&state.receipts);
        let complete: BTreeSet<&str> = receipts_by_id.keys().map(String::as_str).collect();
        if complete.len() == state.plan.steps.len() {
            return ExecutionOutcome::Complete(state.into_run(budget));
        }
        let ready = ready_steps(&state, &complete);
        crate::replan::revise_ready_steps(
            &mut state.plan,
            &mut state.ledger,
            &ready,
            &receipts_by_id,
            planner,
        );
        // A quality-blocked step is never dispatched. Run every step that can
        // still progress; when none can, report the refusals, then deadlock.
        let runnable = ready
            .iter()
            .any(|index| state.plan.steps[*index].blocked.is_none());
        if !runnable {
            if let Some(blocked) = quality_blocked_steps(&state) {
                return ExecutionOutcome::Blocked(record_quality_blocks(state, blocked, budget));
            }
            return ExecutionOutcome::Failed(ExecutionFailure {
                error: ExecutionError::DependencyDeadlock {
                    blocked_operations: deadlocked_steps(&state, &complete),
                },
                run: state.into_run(budget),
            });
        }
        match dispatch_ready(
            &mut state,
            ready,
            &receipts_by_id,
            registry,
            &context,
            planner,
            budget,
        ) {
            ReadyOutcome::Continue => continue,
            ReadyOutcome::Pending(pending) => return ExecutionOutcome::PendingSynthesis(pending),
            ReadyOutcome::Blocked(failure) => return ExecutionOutcome::Blocked(*failure),
        }
    }
}

enum ReadyOutcome {
    Continue,
    Pending(PendingSynthesis),
    Blocked(Box<ExecutionFailure>),
}

/// Pend ready external model routes and any fallbacks selected by local work.
/// The frontend settles ready local siblings first so their evidence travels
/// with the synthesis request.
fn dispatch_ready(
    state: &mut ResumeState,
    ready: Vec<usize>,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    registry: &ExecutorRegistry,
    context: &ExecutionContext,
    planner: &OperationPlanner,
    budget: Option<&BudgetLedger>,
) -> ReadyOutcome {
    let mut synthesis_ready: Vec<_> = ready
        .iter()
        .copied()
        .filter(|index| {
            let step = &state.plan.steps[*index];
            is_external_synthesis(step) && step.blocked.is_none()
        })
        .map(|index| (index, None))
        .collect();
    if synthesis_ready.is_empty() || state.ready_order == ReadyOrder::LocalFirst {
        let local = ready
            .into_iter()
            .filter(|&index| !is_external_synthesis(&state.plan.steps[index]))
            .collect();
        match run_local_ready(
            state,
            local,
            receipts_by_id,
            registry,
            context,
            planner,
            budget,
        ) {
            Ok(fallbacks) => synthesis_ready.extend(fallbacks),
            Err(failure) => return ReadyOutcome::Blocked(failure),
        }
    }
    match pend_synthesis(
        state,
        synthesis_ready,
        receipts_by_id,
        budget,
        &planner.runtime.counters,
    ) {
        Ok(Some(pending)) => ReadyOutcome::Pending(pending),
        Ok(None) => ReadyOutcome::Continue,
        Err(failure) => ReadyOutcome::Blocked(failure),
    }
}

/// Run every unblocked ready step locally, collecting the external fallbacks
/// the learned routes select. The first refusal ends the frontier.
fn run_local_ready(
    state: &mut ResumeState,
    ready: Vec<usize>,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    registry: &ExecutorRegistry,
    context: &ExecutionContext,
    planner: &OperationPlanner,
    budget: Option<&BudgetLedger>,
) -> Result<Vec<(usize, Option<Operation>)>, Box<ExecutionFailure>> {
    let mut fallbacks = Vec::new();
    for index in ready {
        if state.plan.steps[index].blocked.is_some() {
            continue;
        }
        let fallback = run_ready_step(
            state,
            index,
            receipts_by_id,
            registry,
            context,
            planner,
            budget,
        )?;
        if let Some(operation) = fallback {
            fallbacks.push((index, Some(operation)));
        }
    }
    Ok(fallbacks)
}

impl ResumeState {
    fn record_terminal(&mut self, receipt: ExecutionReceipt) {
        let handoffs = self
            .handoffs
            .remove(&receipt.operation_id)
            .unwrap_or_default();
        self.ledger.record_measured_after(&receipt, &handoffs);
        self.receipts.extend(handoffs);
        self.receipts.push(receipt);
    }

    fn flush_handoffs(&mut self) {
        for (operation_id, handoffs) in std::mem::take(&mut self.handoffs) {
            self.ledger
                .record_unfinished_attempts(&operation_id, &handoffs);
            self.receipts.extend(handoffs);
        }
    }

    fn select_external_fallback(&mut self, index: usize, mut fallback: crate::PlannedOperation) {
        let original = &mut self.plan.steps[index];
        self.plan.rewrites.push(crate::PlannerRewrite {
            axis: crate::OffloadAxis::OnlineReplan,
            description: format!(
                "learned route {:?} -> external fallback {:?}",
                original.selected.executor, fallback.selected.executor
            ),
            operation_ids: vec![original.operation.operation_id.clone()],
        });
        // The pending request carries the bound input. Keep the declaration
        // and dependency metadata in the durable plan.
        std::mem::swap(&mut original.operation, &mut fallback.operation);
        *original = fallback;
        if let Some(entry) = self
            .ledger
            .entries
            .iter_mut()
            .find(|entry| entry.operation_id == original.operation.operation_id)
        {
            let injection = entry.injection_decision;
            *entry = original.ledger_entry.clone();
            entry.injection_decision = injection;
        }
        self.plan.totals =
            self.plan
                .steps
                .iter()
                .fold(crate::CostSummary::default(), |mut totals, step| {
                    totals.add(step.baseline.cost, step.selected.cost);
                    totals
                });
    }

    fn into_run(mut self, budget: Option<&BudgetLedger>) -> ExecutionRun {
        self.flush_handoffs();
        ExecutionRun {
            plan: self.plan,
            receipts: self.receipts,
            resolved_inputs: self.resolved_inputs,
            ledger: self.ledger,
            calibration_samples: self.calibration_samples,
            learned_feedback: self.learned_feedback,
            budget: budget.map(BudgetLedger::snapshot),
        }
    }
}

fn is_external_synthesis(step: &crate::PlannedOperation) -> bool {
    step.operation.kind == OperationKind::NeuralSynthesis && step.selected.executor.is_model()
}

/// Record a refusal receipt for every quality-blocked step and retain the run.
fn record_quality_blocks(
    mut state: ResumeState,
    blocked: Vec<QualityBlockedOperation>,
    budget: Option<&BudgetLedger>,
) -> ExecutionFailure {
    for blocked_operation in &blocked {
        let step = state
            .plan
            .steps
            .iter()
            .find(|step| step.operation.operation_id == blocked_operation.operation_id)
            .expect("blocked step belongs to plan");
        let receipt = ExecutionReceipt::blocked(
            &step.operation,
            step.selected.executor.clone(),
            &blocked_operation.block,
        );
        state.record_terminal(receipt);
    }
    ExecutionFailure {
        error: ExecutionError::QualityPolicy {
            blocked_operations: blocked,
        },
        run: state.into_run(budget),
    }
}

fn receipts_by_id(receipts: &[ExecutionReceipt]) -> BTreeMap<String, ExecutionReceipt> {
    receipts
        .iter()
        .cloned()
        .map(|receipt| (receipt.operation_id.clone(), receipt))
        .collect()
}

fn quality_blocked_steps(state: &ResumeState) -> Option<Vec<QualityBlockedOperation>> {
    let blocked: Vec<QualityBlockedOperation> = state
        .plan
        .steps
        .iter()
        .filter(|step| {
            !state
                .receipts
                .iter()
                .any(|receipt| receipt.operation_id == step.operation.operation_id)
        })
        .filter_map(|step| {
            step.blocked.as_ref().map(|block| QualityBlockedOperation {
                operation_id: step.operation.operation_id.clone(),
                block: block.clone(),
            })
        })
        .collect();
    (!blocked.is_empty()).then_some(blocked)
}

fn ready_steps(state: &ResumeState, complete: &BTreeSet<&str>) -> Vec<usize> {
    state
        .plan
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| !complete.contains(step.operation.operation_id.as_str()))
        .filter(|(_, step)| {
            step.operation
                .dependencies
                .iter()
                .all(|dependency| complete.contains(dependency.as_str()))
        })
        .map(|(index, _)| index)
        .collect()
}

fn deadlocked_steps(state: &ResumeState, complete: &BTreeSet<&str>) -> Vec<BlockedOperation> {
    state
        .plan
        .steps
        .iter()
        .filter(|step| !complete.contains(step.operation.operation_id.as_str()))
        .map(|step| BlockedOperation {
            operation_id: step.operation.operation_id.clone(),
            unsatisfied_dependencies: step
                .operation
                .dependencies
                .iter()
                .filter(|dependency| !complete.contains(dependency.as_str()))
                .cloned()
                .collect(),
        })
        .collect()
}

fn record_binding_failure(
    state: &mut ResumeState,
    step: &crate::PlannedOperation,
    error: crate::binding::BindingError,
) {
    state.resolved_inputs.insert(
        step.operation.operation_id.clone(),
        step.operation.input_key.clone(),
    );
    let receipt =
        ExecutionReceipt::binding_error(&step.operation, step.selected.executor.clone(), error);
    state.record_terminal(receipt);
}

fn budget_failure(
    state: &mut ResumeState,
    operation: &Operation,
    executor: ExecutorKind,
    error: BudgetError,
    budget: Option<&BudgetLedger>,
) -> ExecutionFailure {
    let receipt = ExecutionReceipt::budget_refused(operation, executor, &error);
    state.record_terminal(receipt);
    ExecutionFailure {
        error: ExecutionError::Budget {
            operation_id: operation.operation_id.clone(),
            error,
        },
        run: state.take_run(budget),
    }
}

/// Record a prompt-admission refusal and stop the run: the resumable frontier's
/// counterpart to [`budget_failure`]. Nothing was held and no prompt left this
/// process, and the refusal receipt is retained in the partial run.
fn prompt_refusal_failure(
    state: &mut ResumeState,
    operation: &Operation,
    executor: ExecutorKind,
    refusal: crate::context::AdmissionRefusal,
    budget: Option<&BudgetLedger>,
) -> ExecutionFailure {
    let receipt = ExecutionReceipt::prompt_refused(operation, executor, &refusal);
    state.record_terminal(receipt);
    ExecutionFailure {
        error: ExecutionError::PromptRefused {
            operation_id: operation.operation_id.clone(),
            refusal,
        },
        run: state.take_run(budget),
    }
}

impl ResumeState {
    /// Move the accumulated run out, leaving an inert state behind.
    fn take_run(&mut self, budget: Option<&BudgetLedger>) -> ExecutionRun {
        self.flush_handoffs();
        ExecutionRun {
            plan: std::mem::replace(
                &mut self.plan,
                OffloadPlan {
                    graph_version: 0,
                    steps: Vec::new(),
                    rewrites: Vec::new(),
                    totals: crate::CostSummary::default(),
                },
            ),
            receipts: std::mem::take(&mut self.receipts),
            resolved_inputs: std::mem::take(&mut self.resolved_inputs),
            ledger: std::mem::take(&mut self.ledger),
            calibration_samples: std::mem::take(&mut self.calibration_samples),
            learned_feedback: std::mem::take(&mut self.learned_feedback),
            budget: budget.map(BudgetLedger::snapshot),
        }
    }
}

/// Prepare and reserve every ready synthesis request. `Ok(None)` means every
/// request failed binding (or there were no requests).
fn pend_synthesis(
    state: &mut ResumeState,
    synthesis_ready: Vec<(usize, Option<Operation>)>,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    budget: Option<&BudgetLedger>,
    counters: &crate::context::TokenCounters,
) -> Result<Option<PendingSynthesis>, Box<ExecutionFailure>> {
    if synthesis_ready.is_empty() {
        return Ok(None);
    }
    let mut requests = Vec::new();
    let mut reservations = Vec::new();
    let mut ledger = state.ledger.clone();
    let mut inputs = BTreeMap::new();
    for (index, resolved) in synthesis_ready {
        let step = state.plan.steps[index].clone();
        if step.blocked.is_some() {
            continue;
        }
        let Some(operation) = bind_pending(state, &step, resolved, receipts_by_id, &mut ledger)
        else {
            continue;
        };
        let reservation = admit_pending(state, &operation, &step, budget, counters, &reservations)?;
        reservations.extend(reservation);
        let request = synthesis_request(&operation, &step, &state.config.prompt_policy);
        inputs.insert(operation.operation_id, operation.input_key);
        requests.push(request);
    }
    if requests.is_empty() {
        return Ok(None);
    }
    state.ledger = ledger;
    state.resolved_inputs.extend(inputs);
    Ok(Some(commit_pending(state, requests, reservations, budget)))
}

/// The bound operation for a pending step: already resolved by a learned
/// fallback, or bound now. A binding failure is recorded and yields `None`.
fn bind_pending(
    state: &mut ResumeState,
    step: &crate::PlannedOperation,
    resolved: Option<Operation>,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    ledger: &mut OffloadLedger,
) -> Option<Operation> {
    if resolved.is_some() {
        return resolved;
    }
    match prepare_operation_input(step, receipts_by_id, &state.config, ledger) {
        Ok(operation) => Some(operation),
        Err(error) => {
            record_binding_failure(state, step, error);
            ledger.record_measured(state.receipts.last().expect("binding failure recorded"));
            None
        }
    }
}

/// Admit one pending prompt and take its hold. A refusal releases every hold
/// this frontier already took (`held`) and ends the frontier.
fn admit_pending(
    state: &mut ResumeState,
    operation: &Operation,
    step: &crate::PlannedOperation,
    budget: Option<&BudgetLedger>,
    counters: &crate::context::TokenCounters,
    held: &[Reservation],
) -> Result<Option<Reservation>, Box<ExecutionFailure>> {
    if let Some(refusal) = crate::executors::admit_synthesis_prompt(
        operation,
        step,
        &state.config.prompt_policy,
        counters,
    ) {
        // Refused before this operation's hold, so release every reservation
        // this frontier already took, exactly as a budget refusal does.
        release_undispatched(budget, held);
        return Err(Box::new(prompt_refusal_failure(
            state,
            operation,
            step.selected.executor.clone(),
            refusal,
            budget,
        )));
    }
    reserve_for(budget, operation, step).map_err(|error| {
        release_undispatched(budget, held);
        Box::new(budget_failure(
            state,
            operation,
            step.selected.executor.clone(),
            error,
            budget,
        ))
    })
}

/// Record the admitted requests as the run's pending frontier and encode it.
fn commit_pending(
    state: &mut ResumeState,
    requests: Vec<SynthesisRequest>,
    reservations: Vec<Reservation>,
    budget: Option<&BudgetLedger>,
) -> PendingSynthesis {
    state.pending_operation_ids = requests
        .iter()
        .map(|request| request.operation_id.clone())
        .collect();
    let complete = state
        .receipts
        .iter()
        .map(|receipt| receipt.operation_id.as_str())
        .collect();
    state.frontier_operations = ready_steps(state, &complete)
        .into_iter()
        .map(|index| state.plan.steps[index].operation.operation_id.clone())
        .collect();
    state.pending_reservations = reservations;
    state.budget = budget.map(BudgetLedger::snapshot);
    let request_state = encode_state(state);
    PendingSynthesis {
        requests,
        request_state,
    }
}

fn release_undispatched(budget: Option<&BudgetLedger>, reservations: &[Reservation]) {
    if let Some(budget) = budget {
        for reservation in reservations {
            assert!(budget.release_undispatched(reservation));
        }
    }
}

fn synthesis_request(
    operation: &Operation,
    step: &crate::PlannedOperation,
    policy: &crate::context::PromptPolicy,
) -> SynthesisRequest {
    // The same rendering strict admission counted, so the prompt the host is
    // handed is the prompt that was admitted.
    let prompt = crate::executors::synthesis_prompt(operation);
    SynthesisRequest {
        output_schema: synthesis_schema(operation).cloned(),
        reserved_output_tokens: match policy {
            crate::context::PromptPolicy::Legacy => None,
            crate::context::PromptPolicy::Strict { envelope, .. } => {
                NonZeroU64::new(envelope.reserved_output_tokens)
            }
        },
        operation_id: operation.operation_id.clone(),
        prompt,
        quality_floor: operation.quality_floor,
        quality_policy: operation.quality_policy.clone(),
        model_preferences: json!({
            "executor": step.selected.executor,
            "model_id": step.selected.model_id,
        }),
    }
}

fn run_ready_step(
    state: &mut ResumeState,
    index: usize,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    registry: &ExecutorRegistry,
    context: &ExecutionContext,
    planner: &OperationPlanner,
    budget: Option<&BudgetLedger>,
) -> Result<Option<Operation>, Box<ExecutionFailure>> {
    match dispatch_ready_step(
        state,
        index,
        receipts_by_id,
        registry,
        context,
        planner,
        budget,
    ) {
        Ok(fallback) => Ok(fallback),
        Err(refusal) => match *refusal {
            StepRefusal::Budget {
                operation,
                executor,
                error,
            } => Err(Box::new(budget_failure(
                state, &operation, executor, error, budget,
            ))),
            StepRefusal::Prompt {
                operation,
                executor,
                refusal,
            } => Err(Box::new(prompt_refusal_failure(
                state, &operation, executor, refusal, budget,
            ))),
        },
    }
}

/// Admission refused a ready step before it was dispatched.
/// Boxed by `dispatch_ready_step` because it carries the resolved operation.
enum StepRefusal {
    Budget {
        operation: Operation,
        executor: ExecutorKind,
        error: BudgetError,
    },
    Prompt {
        operation: Operation,
        executor: ExecutorKind,
        refusal: crate::context::AdmissionRefusal,
    },
}

/// Bind, admit, reserve, dispatch and account for one ready step through the
/// run's own path, recording its receipt. A budget refusal is returned instead
/// of recorded, so the step is left exactly as it was and the caller decides
/// what it means: the reply path ends the run with a refusal receipt, while an
/// in-run overlap advance defers the step and lets the reply path apply its own
/// policy later. A learned route may produce a bound external fallback instead
/// of a terminal receipt.
fn dispatch_ready_step(
    state: &mut ResumeState,
    index: usize,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    registry: &ExecutorRegistry,
    context: &ExecutionContext,
    planner: &OperationPlanner,
    budget: Option<&BudgetLedger>,
) -> Result<Option<Operation>, Box<StepRefusal>> {
    let mut step = state.plan.steps[index].clone();
    let mut operation =
        match prepare_operation_input(&step, receipts_by_id, &state.config, &mut state.ledger) {
            Ok(operation) => operation,
            Err(error) => {
                record_binding_failure(state, &step, error);
                return Ok(None);
            }
        };
    let mut planner = Cow::Borrowed(planner);
    let receipt = loop {
        if let Some(receipt) = settled_before_dispatch(&operation, &step, registry, &planner) {
            break receipt;
        }
        if is_external_synthesis(&step) {
            state.select_external_fallback(index, step);
            return Ok(Some(operation));
        }
        let dispatch;
        (operation, dispatch) = admit_and_dispatch(
            state,
            operation,
            &step,
            registry,
            context,
            &mut planner,
            budget,
        )?;
        match dispatch {
            LearnedDispatch::Terminal(receipt) => break receipt,
            LearnedDispatch::Retry(handoff) => {
                (operation, step) =
                    replan_after_handoff(state, operation, &step, &planner, handoff);
            }
        }
    };
    state
        .resolved_inputs
        .insert(operation.operation_id, operation.input_key);
    state.record_terminal(receipt);
    Ok(None)
}

/// Admit the step, take its hold and dispatch it once: a registered route
/// settles in one attempt, a learned route may hand off to a retry.
fn admit_and_dispatch(
    state: &mut ResumeState,
    operation: Operation,
    step: &crate::PlannedOperation,
    registry: &ExecutorRegistry,
    context: &ExecutionContext,
    planner: &mut Cow<'_, OperationPlanner>,
    budget: Option<&BudgetLedger>,
) -> Result<(Operation, LearnedDispatch), Box<StepRefusal>> {
    let (mut operation, reservation) = admit_step(operation, step, state, planner, budget)?;
    if !matches!(step.selected.executor, ExecutorKind::Learned { .. }) {
        let receipt = execute_ready_step(&operation, step, registry, context);
        let receipt =
            crate::executors::account_dispatch(&operation, receipt, budget, reservation.as_ref());
        return Ok((operation, LearnedDispatch::Terminal(receipt)));
    }
    let dispatch = run_learned(
        state,
        &mut operation,
        step,
        planner,
        budget,
        reservation.as_ref(),
    );
    Ok((operation, dispatch))
}

/// Dispatch a learned route, keeping only feedback with a finite raw score.
fn run_learned(
    state: &mut ResumeState,
    operation: &mut Operation,
    step: &crate::PlannedOperation,
    planner: &mut Cow<'_, OperationPlanner>,
    budget: Option<&BudgetLedger>,
    reservation: Option<&Reservation>,
) -> LearnedDispatch {
    let (dispatch, feedback) = dispatch_learned(operation, step, planner, budget, reservation);
    state
        .learned_feedback
        .extend(feedback.filter(|sample| sample.raw_confidence.is_finite()));
    dispatch
}

/// A receipt that settles the step without dispatching it: a quality block,
/// a pre-dispatch refusal, or a replayed cache entry.
fn settled_before_dispatch(
    operation: &Operation,
    step: &crate::PlannedOperation,
    registry: &ExecutorRegistry,
    planner: &OperationPlanner,
) -> Option<ExecutionReceipt> {
    if let Some(block) = &step.blocked {
        return Some(ExecutionReceipt::blocked(
            operation,
            step.selected.executor.clone(),
            block,
        ));
    }
    crate::executors::pre_dispatch_refusal(operation, step, registry)
        .or_else(|| crate::executors::replay_selected_cache(operation, step, planner))
}

/// Admit the step's prompt and take its budget hold. A refusal hands the
/// operation back inside the refusal, leaving the step unchanged.
fn admit_step(
    operation: Operation,
    step: &crate::PlannedOperation,
    state: &ResumeState,
    planner: &OperationPlanner,
    budget: Option<&BudgetLedger>,
) -> Result<(Operation, Option<Reservation>), Box<StepRefusal>> {
    if let Some(refusal) = crate::executors::admit_synthesis_prompt(
        &operation,
        step,
        &state.config.prompt_policy,
        &planner.runtime.counters,
    ) {
        return Err(Box::new(StepRefusal::Prompt {
            operation,
            executor: step.selected.executor.clone(),
            refusal,
        }));
    }
    match reserve_for(budget, &operation, step) {
        Ok(reservation) => Ok((operation, reservation)),
        Err(error) => Err(Box::new(StepRefusal::Budget {
            operation,
            executor: step.selected.executor.clone(),
            error,
        })),
    }
}

/// Keep a learned attempt's handoff receipt and replan the normalized
/// operation for the next attempt.
fn replan_after_handoff(
    state: &mut ResumeState,
    operation: Operation,
    step: &crate::PlannedOperation,
    planner: &OperationPlanner,
    handoff: Option<ExecutionReceipt>,
) -> (Operation, crate::PlannedOperation) {
    if let Some(receipt) = handoff {
        state
            .handoffs
            .entry(operation.operation_id.clone())
            .or_default()
            .push(receipt);
    }
    let operation = operation.normalized();
    // Synthesis preserves its input row estimate, including any online
    // replan. Other kinds use the declared cardinality.
    let rows = if operation.kind == OperationKind::NeuralSynthesis {
        step.output_rows_estimate
    } else {
        operation.estimated_rows
    };
    let step = planner.plan_step(operation.clone(), rows);
    (operation, step)
}

/// Dispatch a registered non-learned route; local affordances may use an override.
fn execute_ready_step(
    operation: &Operation,
    step: &crate::PlannedOperation,
    registry: &ExecutorRegistry,
    context: &ExecutionContext,
) -> ExecutionReceipt {
    if operation.requires_local_execution() {
        return crate::executors::dispatch_registered(operation, step, registry, context)
            .expect("required local dispatch produces a receipt");
    }
    crate::executors::dispatch_registered(operation, step, registry, context).unwrap_or_else(|| {
        ExecutionReceipt::finalize_with_model(
            operation,
            step.selected.executor.clone(),
            step.selected.model_id.clone(),
            CostEstimate {
                quality: 0.0,
                ..CostEstimate::default()
            },
            json!({"error": "no registered executor"}),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthesis(id: &str) -> Operation {
        Operation {
            input_key: json!({"prompt": id}),
            quality_floor: 0.7,
            ..Operation::new(id, OperationKind::NeuralSynthesis)
        }
    }

    #[test]
    fn no_model_plan_completes_in_one_call() {
        let operation = Operation {
            input_key: json!({"rows": [1, 2], "predicate": {"op": ">", "value": 1}}),
            ..Operation::new("filter", OperationKind::PredicateFilter)
        };
        assert!(matches!(
            execute_until_synthesis(vec![operation], None, PlannerConfig::default()),
            ExecutionOutcome::Complete(_)
        ));
    }

    #[test]
    fn independent_synthesis_frontier_requests_are_separate() {
        let outcome = execute_until_synthesis(
            vec![synthesis("left"), synthesis("right")],
            None,
            PlannerConfig::default(),
        );
        let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
            panic!("expected pending synthesis");
        };
        assert_eq!(pending.requests.len(), 2);
        assert_eq!(pending.requests[0].operation_id, "left");
        assert_eq!(pending.requests[1].operation_id, "right");
    }

    /// A strict policy that reserved no output declared no output ceiling, so
    /// the request must not tell the host to generate zero tokens; a positive
    /// reservation is handed on as the ceiling it is.
    #[test]
    fn a_strict_run_hands_on_only_a_positive_output_reservation() {
        use crate::context::{PromptEnvelope, PromptPolicy, StrictBasis};
        use std::num::NonZeroU32;
        for (reserved, expected) in [(0, None), (64, NonZeroU64::new(64))] {
            let policy = PromptPolicy::strict(10_000, StrictBasis::bound(NonZeroU32::MIN, true))
                .with_envelope(PromptEnvelope {
                    reserved_output_tokens: reserved,
                    ..PromptEnvelope::default()
                });
            let config = PlannerConfig {
                prompt_policy: policy,
                ..PlannerConfig::default()
            };
            let ExecutionOutcome::PendingSynthesis(pending) =
                execute_until_synthesis(vec![synthesis("write")], None, config)
            else {
                panic!("expected pending synthesis");
            };
            assert_eq!(pending.requests[0].reserved_output_tokens, expected);
        }
    }

    #[test]
    fn request_state_tampering_is_rejected() {
        let ExecutionOutcome::PendingSynthesis(pending) =
            execute_until_synthesis(vec![synthesis("write")], None, PlannerConfig::default())
        else {
            panic!("expected pending synthesis");
        };
        let mut envelope: Value = serde_json::from_str(&pending.request_state).unwrap();
        envelope["state"]["version"] = json!(2);
        assert_eq!(
            resume_plan(&envelope.to_string(), Vec::new()).unwrap_err(),
            ResumeError::IntegrityMismatch
        );
    }

    #[test]
    fn unsupported_resume_state_version_is_rejected_after_integrity_check() {
        let ExecutionOutcome::PendingSynthesis(pending) =
            execute_until_synthesis(vec![synthesis("write")], None, PlannerConfig::default())
        else {
            panic!("expected pending synthesis");
        };
        let mut envelope: Value = serde_json::from_str(&pending.request_state).unwrap();
        envelope["state"]["version"] = json!(2);
        envelope["digest"] = json!(stable_hash(&envelope["state"]));

        assert!(matches!(
            resume_plan(&envelope.to_string(), Vec::new()),
            Err(ResumeError::InvalidState { ref reason })
                if reason.contains("unsupported resume-state version")
        ));
    }

    #[test]
    fn unmeasured_results_do_not_create_successful_calibration_samples() {
        let ExecutionOutcome::PendingSynthesis(pending) =
            execute_until_synthesis(vec![synthesis("write")], None, PlannerConfig::default())
        else {
            panic!("expected pending synthesis");
        };
        let outcome = resume_plan(
            &pending.request_state,
            vec![SynthesisResult {
                operation_id: "write".to_string(),
                output: json!({"text": "done"}),
                cost: CostEstimate::default(),
                raw_confidence: None,
                observed_success: None,
                model_id: None,
            }],
        )
        .unwrap();
        let ExecutionOutcome::Complete(run) = outcome else {
            panic!("expected complete execution");
        };
        assert!(run.calibration_samples.is_empty());
    }

    #[test]
    fn confidence_outside_probability_range_is_rejected() {
        let ExecutionOutcome::PendingSynthesis(pending) =
            execute_until_synthesis(vec![synthesis("write")], None, PlannerConfig::default())
        else {
            panic!("expected pending synthesis");
        };
        let error = resume_plan(
            &pending.request_state,
            vec![SynthesisResult {
                operation_id: "write".to_string(),
                output: json!({"text": "done"}),
                cost: CostEstimate::default(),
                raw_confidence: Some(1.1),
                observed_success: Some(true),
                model_id: None,
            }],
        )
        .unwrap_err();
        assert!(matches!(error, ResumeError::InvalidTelemetry { .. }));
    }

    #[test]
    fn reconciliation_refusal_keeps_the_meter_claim_without_recording_a_result() {
        let limits = crate::budget::BudgetLimits::default();
        let config = PlannerConfig {
            budget: Some(limits.clone()),
            ..Default::default()
        };
        let ExecutionOutcome::PendingSynthesis(pending) =
            execute_until_synthesis(vec![synthesis("write")], None, config)
        else {
            panic!("expected pending synthesis");
        };
        let mut state = decode_state(&pending.request_state).unwrap();
        let result = SynthesisResult {
            operation_id: "write".into(),
            output: json!({"text": "done"}),
            cost: CostEstimate {
                prompt_tokens: 100.0,
                ..Default::default()
            },
            raw_confidence: None,
            observed_success: None,
            model_id: None,
        };
        let reply = BTreeMap::from([("write".into(), result)]);
        let unrelated_budget = BudgetLedger::new(limits);
        let error = accept_replies(&mut state, reply, Some(&unrelated_budget)).unwrap_err();
        let ResumeError::RejectedMetering {
            accounting_evidence,
            ..
        } = error
        else {
            panic!("expected typed accounting evidence");
        };
        assert_eq!(
            accounting_evidence["reservation_id"],
            state.pending_reservations[0].reservation_id
        );
        assert_eq!(accounting_evidence["reported_cost"]["prompt_tokens"], 100.0);
        assert!(state.receipts.is_empty());
    }

    #[test]
    fn identical_resume_inputs_produce_identical_final_ledgers() {
        let ExecutionOutcome::PendingSynthesis(pending) =
            execute_until_synthesis(vec![synthesis("write")], None, PlannerConfig::default())
        else {
            panic!("expected pending synthesis");
        };
        let results = vec![SynthesisResult {
            operation_id: "write".to_string(),
            output: json!({"text": "done"}),
            cost: CostEstimate {
                prompt_tokens: 12.0,
                completion_tokens: 3.0,
                gpu_seconds: 0.01,
                quality: 0.9,
                ..CostEstimate::default()
            },
            raw_confidence: Some(0.9),
            observed_success: Some(true),
            model_id: Some("fixture".to_string()),
        }];
        let first = resume_plan(&pending.request_state, results.clone()).unwrap();
        let second = resume_plan(&pending.request_state, results).unwrap();
        let (ExecutionOutcome::Complete(first), ExecutionOutcome::Complete(second)) =
            (first, second)
        else {
            panic!("both resumes must complete");
        };
        assert_eq!(first.ledger, second.ledger);
        assert_eq!(first.calibration_samples, second.calibration_samples);
    }

    #[test]
    fn unknown_dependency_returns_typed_failure_instead_of_partial_completion() {
        let operation = Operation {
            dependencies: vec!["missing".to_string()],
            ..Operation::new("blocked", OperationKind::PredicateFilter)
        };
        let ExecutionOutcome::Failed(failure) =
            execute_until_synthesis(vec![operation], None, PlannerConfig::default())
        else {
            panic!("expected dependency failure");
        };
        assert_eq!(failure.run.receipts.len(), 0);
        assert_eq!(
            failure.error,
            ExecutionError::DependencyDeadlock {
                blocked_operations: vec![BlockedOperation {
                    operation_id: "blocked".to_string(),
                    unsatisfied_dependencies: vec!["missing".to_string()],
                }],
            }
        );
    }

    #[test]
    fn dependency_cycle_returns_typed_failure() {
        let left = Operation {
            dependencies: vec!["right".to_string()],
            ..Operation::new("left", OperationKind::PredicateFilter)
        };
        let right = Operation {
            dependencies: vec!["left".to_string()],
            ..Operation::new("right", OperationKind::DatalogDerivation)
        };
        let ExecutionOutcome::Failed(failure) =
            execute_until_synthesis(vec![left, right], None, PlannerConfig::default())
        else {
            panic!("expected dependency failure");
        };
        let ExecutionError::DependencyDeadlock { blocked_operations } = failure.error else {
            panic!("expected dependency deadlock");
        };
        assert_eq!(blocked_operations.len(), 2);
        assert_eq!(blocked_operations[0].operation_id, "left");
        assert_eq!(blocked_operations[1].operation_id, "right");
    }
}
