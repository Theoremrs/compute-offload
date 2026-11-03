//! Protocol-agnostic resumable execution at synthesis boundaries.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::binding::collect_binding_targets;
use crate::executors::{
    prepare_operation_input, ExecutionContext, ExecutionReceipt, ExecutionRun, ExecutorRegistry,
};
use crate::graph::{stable_hash, GraphSnapshot};
use crate::{
    CalibrationSample, CostEstimate, ExecutorKind, OffloadLedger, OffloadPlan, Operation,
    OperationKind, OperationPlanner, PlannerConfig,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "value")]
pub enum ExecutionOutcome {
    Complete(ExecutionRun),
    PendingSynthesis(PendingSynthesis),
    Failed(ExecutionFailure),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionFailure {
    pub error: ExecutionError,
    /// The partial run is retained so the failure can be replayed and audited.
    pub run: ExecutionRun,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum ExecutionError {
    DependencyDeadlock {
        blocked_operations: Vec<BlockedOperation>,
    },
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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SynthesisRequest {
    pub operation_id: String,
    pub prompt: String,
    pub quality_floor: f64,
    pub model_preferences: Value,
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
            } => write!(
                f,
                "invalid synthesis telemetry for '{operation_id}': {reason}"
            ),
        }
    }
}

impl std::error::Error for ResumeError {}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct ResumeState {
    version: u8,
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: PlannerConfig,
    plan: OffloadPlan,
    receipts: Vec<ExecutionReceipt>,
    resolved_inputs: BTreeMap<String, Value>,
    ledger: OffloadLedger,
    calibration_samples: Vec<CalibrationSample>,
    pending_operation_ids: Vec<String>,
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

/// Execute exact work until the next synthesis frontier, or finish in one call
/// when the plan contains no model operations.
pub fn execute_until_synthesis(
    mut operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: PlannerConfig,
) -> ExecutionOutcome {
    let ids: BTreeSet<String> = operations
        .iter()
        .map(|operation| operation.operation_id.clone())
        .collect();
    for operation in &mut operations {
        let mut dependencies: BTreeSet<String> = operation.dependencies.iter().cloned().collect();
        dependencies.extend(
            collect_binding_targets(&operation.input_key)
                .into_iter()
                .filter(|target| ids.contains(target)),
        );
        operation.dependencies = dependencies.into_iter().collect();
    }
    let plan = OperationPlanner::new(config.clone()).plan(operations.clone());
    let mut ledger = OffloadLedger::default();
    ledger.record_plan(&plan);
    advance(ResumeState {
        version: 1,
        operations,
        snapshot,
        config,
        plan,
        receipts: Vec::new(),
        resolved_inputs: BTreeMap::new(),
        ledger,
        calibration_samples: Vec::new(),
        pending_operation_ids: Vec::new(),
    })
}

/// Resume an opaque state with the client-provided synthesis results.
pub fn resume_plan(
    request_state: &str,
    results: Vec<SynthesisResult>,
) -> Result<ExecutionOutcome, ResumeError> {
    let mut state = decode_state(request_state)?;
    let expected: BTreeSet<String> = state.pending_operation_ids.iter().cloned().collect();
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
    for operation_id in &state.pending_operation_ids {
        if !by_id.contains_key(operation_id) {
            return Err(ResumeError::MissingResult {
                operation_id: operation_id.clone(),
            });
        }
    }

    for operation_id in state.pending_operation_ids.clone() {
        let result = by_id
            .remove(&operation_id)
            .expect("checked result presence");
        if let Some(raw_confidence) = result.raw_confidence {
            if !raw_confidence.is_finite() || !(0.0..=1.0).contains(&raw_confidence) {
                return Err(ResumeError::InvalidTelemetry {
                    operation_id,
                    reason: "raw_confidence must be finite and within 0.0..=1.0".to_string(),
                });
            }
        }
        let step = state
            .plan
            .steps
            .iter()
            .find(|step| step.operation.operation_id == operation_id)
            .expect("pending operation belongs to plan");
        let mut cost = result.cost;
        if cost.quality == 0.0 {
            if let Some(raw_confidence) = result.raw_confidence {
                cost.quality = raw_confidence;
            }
        }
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
            cost,
            result.output,
        );
        state.ledger.record_measured(&receipt);
        state.receipts.push(receipt);
        if let (Some(raw_score), Some(observed_success)) =
            (result.raw_confidence, result.observed_success)
        {
            state.calibration_samples.push(CalibrationSample {
                raw_score,
                observed_success,
                weight: 1.0,
            });
        }
    }
    state.pending_operation_ids.clear();
    Ok(advance(state))
}

fn advance(mut state: ResumeState) -> ExecutionOutcome {
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let context = ExecutionContext {
        snapshot: state.snapshot.clone(),
    };

    loop {
        let receipts_by_id: BTreeMap<String, ExecutionReceipt> = state
            .receipts
            .iter()
            .cloned()
            .map(|receipt| (receipt.operation_id.clone(), receipt))
            .collect();
        let complete: BTreeSet<&str> = receipts_by_id.keys().map(String::as_str).collect();
        if complete.len() == state.plan.steps.len() {
            return ExecutionOutcome::Complete(ExecutionRun {
                plan: state.plan,
                receipts: state.receipts,
                resolved_inputs: state.resolved_inputs,
                ledger: state.ledger,
                calibration_samples: state.calibration_samples,
                learned_feedback: Vec::new(),
            });
        }

        let ready: Vec<usize> = state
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
            .collect();

        if ready.is_empty() {
            let blocked_operations = state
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
                .collect();
            return ExecutionOutcome::Failed(ExecutionFailure {
                error: ExecutionError::DependencyDeadlock { blocked_operations },
                run: ExecutionRun {
                    plan: state.plan,
                    receipts: state.receipts,
                    resolved_inputs: state.resolved_inputs,
                    ledger: state.ledger,
                    calibration_samples: state.calibration_samples,
                    learned_feedback: Vec::new(),
                },
            });
        }

        let synthesis_ready: Vec<usize> = ready
            .iter()
            .copied()
            .filter(|index| {
                state.plan.steps[*index].operation.kind == OperationKind::NeuralSynthesis
            })
            .collect();
        if !synthesis_ready.is_empty() {
            let mut requests = Vec::new();
            for index in synthesis_ready {
                let step = &state.plan.steps[index];
                match prepare_operation_input(
                    step,
                    &receipts_by_id,
                    &state.config,
                    &mut state.ledger,
                ) {
                    Ok(operation) => {
                        state
                            .resolved_inputs
                            .insert(operation.operation_id.clone(), operation.input_key.clone());
                        let prompt = match &operation.input_key {
                            Value::String(text) => text.clone(),
                            value => value.to_string(),
                        };
                        requests.push(SynthesisRequest {
                            operation_id: operation.operation_id,
                            prompt,
                            quality_floor: operation.quality_floor,
                            model_preferences: json!({
                                "executor": step.selected.executor,
                                "model_id": step.selected.model_id,
                            }),
                        });
                    }
                    Err(error) => {
                        state.resolved_inputs.insert(
                            step.operation.operation_id.clone(),
                            step.operation.input_key.clone(),
                        );
                        let receipt = ExecutionReceipt::binding_error(
                            &step.operation,
                            step.selected.executor.clone(),
                            error,
                        );
                        state.ledger.record_measured(&receipt);
                        state.receipts.push(receipt);
                    }
                }
            }
            if requests.is_empty() {
                continue;
            }
            state.pending_operation_ids = requests
                .iter()
                .map(|request| request.operation_id.clone())
                .collect();
            let request_state = encode_state(&state);
            return ExecutionOutcome::PendingSynthesis(PendingSynthesis {
                requests,
                request_state,
            });
        }

        for index in ready {
            let step = &state.plan.steps[index];
            match prepare_operation_input(step, &receipts_by_id, &state.config, &mut state.ledger) {
                Ok(operation) => {
                    state
                        .resolved_inputs
                        .insert(operation.operation_id.clone(), operation.input_key.clone());
                    let receipt = registry.execute(&operation, &context).unwrap_or_else(|| {
                        ExecutionReceipt::finalize_with_model(
                            &operation,
                            step.selected.executor.clone(),
                            step.selected.model_id.clone(),
                            CostEstimate {
                                quality: 0.0,
                                ..CostEstimate::default()
                            },
                            json!({"error": "no registered executor"}),
                        )
                    });
                    state.ledger.record_measured(&receipt);
                    state.receipts.push(receipt);
                }
                Err(error) => {
                    state.resolved_inputs.insert(
                        step.operation.operation_id.clone(),
                        step.operation.input_key.clone(),
                    );
                    let receipt = ExecutionReceipt::binding_error(
                        &step.operation,
                        step.selected.executor.clone(),
                        error,
                    );
                    state.ledger.record_measured(&receipt);
                    state.receipts.push(receipt);
                }
            }
        }
    }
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
    fn independent_synthesis_frontier_is_fused() {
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
        let ExecutionError::DependencyDeadlock { blocked_operations } = failure.error;
        assert_eq!(blocked_operations.len(), 2);
        assert_eq!(blocked_operations[0].operation_id, "left");
        assert_eq!(blocked_operations[1].operation_id, "right");
    }
}
