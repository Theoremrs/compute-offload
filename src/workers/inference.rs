use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::budget::{BudgetLedger, Reservation, SpendKind};
use crate::contracts::EvidenceClass;
use crate::executors::ExecutionReceipt;
use crate::graph::stable_hash;
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

use super::WorkerError;

const MAX_COMPLETION_TOKENS: u64 = 2_048;
const MAX_CALLS: usize = 1_024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerModel {
    /// Engine-visible name.
    pub alias: String,
    /// Model identity in the host's provider and price catalog.
    pub model_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

/// Host-owned completion transport. Estimates must bound allowed provider
/// use on limited axes, without spending to produce the estimate. Dispatch
/// must apply the supplied time limit and completion cap to the provider.
pub trait WorkerInference {
    fn estimate(
        &self,
        model: &WorkerModel,
        request: &CompletionRequest,
    ) -> Result<CostEstimate, String>;

    /// Return a chat-completion JSON object with provider-observed prompt and
    /// completion token usage. An error leaves the reservation unresolved.
    fn complete(
        &self,
        model: &WorkerModel,
        request: &CompletionRequest,
        remaining: Duration,
    ) -> Result<Value, String>;
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Purpose {
    SemanticWork,
    OptimizerSampling,
    Calibration,
    Judge,
}

impl From<Purpose> for SpendKind {
    fn from(value: Purpose) -> Self {
        match value {
            Purpose::SemanticWork => Self::SemanticWork,
            Purpose::OptimizerSampling => Self::OptimizerSampling,
            Purpose::Calibration => Self::Calibration,
            Purpose::Judge => Self::Judge,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerCall {
    pub alias: String,
    pub model_id: String,
    pub reservation: Reservation,
    /// Missing while the outcome or its charge remains unresolved.
    pub receipt: Option<ExecutionReceipt>,
}

pub(super) struct InferenceRun<'a> {
    pub(super) budget: &'a BudgetLedger,
    pub(super) provider: &'a dyn WorkerInference,
    pub(super) models: &'a [WorkerModel],
    pub(super) attempt: &'a str,
    pub(super) operation: &'a str,
    pub(super) calls: Vec<WorkerCall>,
    seen: BTreeSet<String>,
}

impl<'a> InferenceRun<'a> {
    pub(super) fn new(
        budget: &'a BudgetLedger,
        provider: &'a dyn WorkerInference,
        models: &'a [WorkerModel],
        attempt: &'a str,
        operation: &'a str,
    ) -> Self {
        Self {
            budget,
            provider,
            models,
            attempt,
            operation,
            calls: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    pub(super) fn complete(
        &mut self,
        id: &str,
        purpose: Purpose,
        payload: Value,
        remaining: Duration,
    ) -> Result<Value, WorkerError> {
        if id.is_empty() || id.len() > 128 || self.seen.len() >= MAX_CALLS {
            return Err(WorkerError::InvalidCall(
                "invalid or excess call identity".into(),
            ));
        }
        if !self.seen.insert(id.to_owned()) {
            return Err(WorkerError::InvalidCall("duplicate call identity".into()));
        }
        let deadline = Instant::now() + remaining;
        let request: CompletionRequest = serde_json::from_value(payload)
            .map_err(|error| WorkerError::InvalidCall(error.to_string()))?;
        let model = self.model_for(&request)?.clone();
        let estimate = self
            .provider
            .estimate(&model, &request)
            .map_err(WorkerError::InferenceRejected)?;
        if estimate.completion_tokens < request.max_tokens as f64 || estimate.gpu_seconds != 0.0 {
            return Err(WorkerError::InferenceRejected(
                "host estimate must cover the completion cap and use token metering".into(),
            ));
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(WorkerError::Transport(super::TransportError::Timeout))?;

        let invocation = stable_hash((self.attempt, id));
        let reservation = self.budget.reserve_invocation(
            self.operation,
            &invocation,
            purpose.into(),
            estimate,
            Some(&model.model_id),
        )?;
        let observed = self.observe(&model, &request, remaining);
        self.finish_call(model, reservation, observed)
    }

    fn model_for(&self, request: &CompletionRequest) -> Result<&WorkerModel, WorkerError> {
        if request.messages.is_empty()
            || request.messages.len() > 64
            || !(1..=MAX_COMPLETION_TOKENS).contains(&request.max_tokens)
            || request
                .temperature
                .is_some_and(|value| !(0.0..=2.0).contains(&value))
        {
            return Err(WorkerError::InvalidCall(
                "unsupported completion limits".into(),
            ));
        }
        let model = self
            .models
            .iter()
            .find(|model| model.alias == request.model)
            .ok_or_else(|| {
                WorkerError::InferenceRejected("model alias is outside the host grant".into())
            })?;
        let price = self.budget.model_price(&model.model_id);
        if self.budget.limits().max_gpu_seconds.is_some()
            || price.is_some_and(|rate| rate.gpu_per_second != 0.0)
        {
            return Err(WorkerError::InferenceRejected(
                "worker completion does not measure GPU time".into(),
            ));
        }
        if self.budget.limits().max_dollars.is_some() && price.is_none() {
            return Err(WorkerError::InferenceRejected(
                "dollar-limited route has no admitted price".into(),
            ));
        }
        Ok(model)
    }

    fn observe(
        &self,
        model: &WorkerModel,
        request: &CompletionRequest,
        remaining: Duration,
    ) -> Result<(Value, CostEstimate, String), WorkerError> {
        let started = Instant::now();
        let response = self
            .provider
            .complete(model, request, remaining)
            .map_err(WorkerError::InferenceUncertain)?;
        let counts = response
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .zip(
                response
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64),
            )
            .ok_or_else(|| {
                WorkerError::InferenceUncertain("provider omitted token usage".into())
            })?;
        let cost = CostEstimate {
            prompt_tokens: counts.0 as f64,
            completion_tokens: counts.1 as f64,
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            ..CostEstimate::default()
        };
        Ok((response, cost, stable_hash(request)))
    }

    fn finish_call(
        &mut self,
        model: WorkerModel,
        reservation: Reservation,
        observed: Result<(Value, CostEstimate, String), WorkerError>,
    ) -> Result<Value, WorkerError> {
        let mut call = WorkerCall {
            alias: model.alias,
            model_id: model.model_id,
            reservation,
            receipt: None,
        };
        let observed = match observed {
            Ok((response, cost, request_hash)) => {
                let receipt = self.measure(&call, &response, cost, request_hash)?;
                call.receipt = Some(receipt);
                if cost.prompt_tokens > call.reservation.estimated.prompt_tokens
                    || cost.completion_tokens > call.reservation.estimated.completion_tokens
                {
                    Err(WorkerError::InvalidCall(
                        "provider exceeded its admitted token allowance".into(),
                    ))
                } else {
                    Ok(response)
                }
            }
            Err(error) => {
                self.budget.cancel(&call.reservation)?;
                Err(error)
            }
        };
        self.calls.push(call);
        observed
    }

    fn measure(
        &self,
        call: &WorkerCall,
        response: &Value,
        cost: CostEstimate,
        request_hash: String,
    ) -> Result<ExecutionReceipt, WorkerError> {
        let operation = Operation::new(self.operation, OperationKind::NeuralSynthesis);
        let receipt = ExecutionReceipt::finalize_with_model(
            &operation,
            ExecutorKind::CheapModel,
            Some(call.model_id.clone()),
            cost,
            json!({
                "invocation": call.reservation.invocation_id,
                "request_digest": request_hash,
                "response_digest": stable_hash(response),
            }),
        )
        .with_unobserved_cpu()
        .with_evidence(vec![EvidenceClass::StructuralValidation]);
        self.budget.reconcile(&call.reservation, &receipt)?;
        Ok(receipt)
    }
}
