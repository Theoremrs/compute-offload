use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::budget::{BudgetLedger, Reservation, SpendKind};
use crate::contracts::EvidenceClass;
use crate::executors::ExecutionReceipt;
use crate::graph::stable_hash;
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

use super::attempt::LockedAttempt;
use super::WorkerError;

const MAX_COMPLETION_TOKENS: u64 = 2_048;
pub(super) const MAX_CALLS: usize = 1_024;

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
/// use on limited axes, without spending to produce the estimate. Return
/// credential-free error messages for both methods. Dispatch
/// must apply the supplied time limit and completion cap to the provider.
pub trait WorkerInference {
    fn estimate(
        &self,
        model: &WorkerModel,
        request: &CompletionRequest,
    ) -> Result<CostEstimate, String>;

    /// Return a chat-completion JSON object with provider-observed prompt and
    /// completion token usage. An error leaves the reservation unresolved.
    /// Error text may appear in host-visible reports and durable results.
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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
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
    journal: Option<&'a LockedAttempt>,
    seen: BTreeSet<String>,
}

impl<'a> InferenceRun<'a> {
    pub(super) fn new(
        budget: &'a BudgetLedger,
        provider: &'a dyn WorkerInference,
        models: &'a [WorkerModel],
        attempt: &'a str,
        operation: &'a str,
        journal: Option<&'a LockedAttempt>,
    ) -> Self {
        Self {
            budget,
            provider,
            models,
            attempt,
            operation,
            calls: Vec::new(),
            journal,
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
        self.register_call_id(id)?;
        let deadline = Instant::now() + remaining;
        let request: CompletionRequest = serde_json::from_value(payload)
            .map_err(|error| WorkerError::InvalidCall(error.to_string()))?;
        let model = self.model_for(&request)?.clone();
        let reservation = self.reserve_call(id, purpose, &model, &request, deadline)?;
        let mut call = WorkerCall {
            alias: model.alias.clone(),
            model_id: model.model_id.clone(),
            reservation,
            receipt: None,
        };
        let remaining = self.prepare_dispatch(&call, deadline)?;
        let observed = self.observe(&model, &request, remaining);
        let result = self.finish_call(&mut call, observed, request.max_tokens);
        self.calls.push(call);
        result
    }

    fn register_call_id(&mut self, id: &str) -> Result<(), WorkerError> {
        if id.is_empty() || id.len() > 128 || self.seen.len() >= MAX_CALLS {
            return Err(WorkerError::InvalidCall(
                "invalid or excess call identity".into(),
            ));
        }
        if !self.seen.insert(id.to_owned()) {
            return Err(WorkerError::InvalidCall("duplicate call identity".into()));
        }
        Ok(())
    }

    fn reserve_call(
        &self,
        id: &str,
        purpose: Purpose,
        model: &WorkerModel,
        request: &CompletionRequest,
        deadline: Instant,
    ) -> Result<Reservation, WorkerError> {
        let estimate = self
            .provider
            .estimate(model, request)
            .map_err(WorkerError::InferenceRejected)?;
        if estimate.completion_tokens < request.max_tokens as f64 || estimate.gpu_seconds != 0.0 {
            return Err(WorkerError::InferenceRejected(
                "host estimate must cover the completion cap and use token metering".into(),
            ));
        }
        time_left(deadline)?;

        let invocation = stable_hash((self.attempt, id));
        Ok(self.budget.reserve_invocation(
            self.operation,
            &invocation,
            purpose.into(),
            estimate,
            Some(&model.model_id),
        )?)
    }

    fn prepare_dispatch(
        &self,
        call: &WorkerCall,
        deadline: Instant,
    ) -> Result<Duration, WorkerError> {
        if let Err(error) = self.record_call(call) {
            self.release_undispatched(&call.reservation)?;
            return Err(error);
        }
        let remaining = time_left(deadline);
        if remaining.is_err() {
            self.release_undispatched(&call.reservation)?;
            if let Some(journal) = self.journal {
                journal.discard_call(self.calls.len())?;
            }
        }
        remaining
    }

    fn record_call(&self, call: &WorkerCall) -> Result<(), WorkerError> {
        if let Some(journal) = self.journal {
            journal.record_call(self.calls.len(), call)?;
        }
        Ok(())
    }

    fn release_undispatched(&self, reservation: &Reservation) -> Result<(), WorkerError> {
        self.budget.cancel(reservation)?;
        self.budget.write_off(reservation)?;
        Ok(())
    }

    fn model_for(&self, request: &CompletionRequest) -> Result<&WorkerModel, WorkerError> {
        check_completion_limits(request)?;
        let model = self
            .models
            .iter()
            .find(|model| model.alias == request.model)
            .ok_or_else(|| {
                WorkerError::InferenceRejected("model alias is outside the host grant".into())
            })?;
        self.check_metering(model)?;
        Ok(model)
    }

    /// The budget can meter this route: it measures tokens, never GPU time,
    /// and a dollar limit needs an admitted price.
    fn check_metering(&self, model: &WorkerModel) -> Result<(), WorkerError> {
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
        Ok(())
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
        &self,
        call: &mut WorkerCall,
        observed: Result<(Value, CostEstimate, String), WorkerError>,
        max_completion_tokens: u64,
    ) -> Result<Value, WorkerError> {
        let (response, cost, request_hash) = match observed {
            Ok(observed) => observed,
            Err(error) => {
                self.budget.cancel(&call.reservation)?;
                return Err(error);
            }
        };
        let receipt = self.measure(call, &response, cost, request_hash);
        call.receipt = Some(receipt);
        let persisted = self.record_call(call);
        self.budget.reconcile(
            &call.reservation,
            call.receipt.as_ref().expect("receipt just set"),
        )?;
        persisted?;
        if cost.completion_tokens > max_completion_tokens as f64 {
            return Err(WorkerError::InvalidCall(
                "provider exceeded the requested completion cap".into(),
            ));
        }
        if cost.prompt_tokens > call.reservation.estimated.prompt_tokens
            || cost.completion_tokens > call.reservation.estimated.completion_tokens
        {
            return Err(WorkerError::InvalidCall(
                "provider exceeded its admitted token allowance".into(),
            ));
        }
        Ok(response)
    }

    fn measure(
        &self,
        call: &WorkerCall,
        response: &Value,
        cost: CostEstimate,
        request_hash: String,
    ) -> ExecutionReceipt {
        let operation = Operation::new(self.operation, OperationKind::NeuralSynthesis);
        ExecutionReceipt::finalize_with_model(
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
        .with_evidence(vec![EvidenceClass::StructuralValidation])
    }
}

fn time_left(deadline: Instant) -> Result<Duration, WorkerError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(WorkerError::Transport(super::TransportError::Timeout))
}

fn check_completion_limits(request: &CompletionRequest) -> Result<(), WorkerError> {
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::BudgetLimits;

    struct OverCap;

    impl WorkerInference for OverCap {
        fn estimate(&self, _: &WorkerModel, _: &CompletionRequest) -> Result<CostEstimate, String> {
            Ok(CostEstimate {
                prompt_tokens: 100.0,
                completion_tokens: 128.0,
                ..CostEstimate::default()
            })
        }

        fn complete(
            &self,
            _: &WorkerModel,
            _: &CompletionRequest,
            _: Duration,
        ) -> Result<Value, String> {
            Ok(json!({"usage": {"prompt_tokens": 20, "completion_tokens": 80}}))
        }
    }

    fn model(alias: &str, model_id: &str) -> WorkerModel {
        WorkerModel {
            alias: alias.into(),
            model_id: model_id.into(),
        }
    }

    fn completion(alias: &str) -> CompletionRequest {
        CompletionRequest {
            model: alias.into(),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                content: "check".into(),
            }],
            max_tokens: 64,
            temperature: None,
        }
    }

    fn model_for(limits: BudgetLimits, request: &CompletionRequest) -> Result<String, WorkerError> {
        let budget = BudgetLedger::new(limits);
        let models = [
            model("cheap", "cheap-model"),
            model("gpu", "moe-small-active-runpod"),
            model("unpriced", "example/unpriced"),
        ];
        let run = InferenceRun::new(&budget, &OverCap, &models, "attempt", "filter", None);
        run.model_for(request).map(|model| model.model_id.clone())
    }

    #[test]
    fn model_for_admits_only_bounded_completions() {
        let limits = || BudgetLimits::default();
        let refused = Err(WorkerError::InvalidCall(
            "unsupported completion limits".into(),
        ));
        let at_bounds = [
            CompletionRequest {
                messages: vec![completion("cheap").messages[0].clone(); 64],
                ..completion("cheap")
            },
            CompletionRequest {
                max_tokens: 1,
                temperature: Some(0.0),
                ..completion("cheap")
            },
            CompletionRequest {
                max_tokens: MAX_COMPLETION_TOKENS,
                temperature: Some(2.0),
                ..completion("cheap")
            },
        ];
        for request in at_bounds {
            assert_eq!(model_for(limits(), &request), Ok("cheap-model".into()));
        }
        let outside = [
            CompletionRequest {
                messages: vec![],
                ..completion("cheap")
            },
            CompletionRequest {
                messages: vec![completion("cheap").messages[0].clone(); 65],
                ..completion("cheap")
            },
            CompletionRequest {
                max_tokens: 0,
                ..completion("cheap")
            },
            CompletionRequest {
                max_tokens: MAX_COMPLETION_TOKENS + 1,
                ..completion("cheap")
            },
            CompletionRequest {
                temperature: Some(-0.1),
                ..completion("cheap")
            },
            CompletionRequest {
                temperature: Some(2.1),
                ..completion("cheap")
            },
        ];
        for request in outside {
            assert_eq!(model_for(limits(), &request), refused);
        }
    }

    #[test]
    fn model_for_admits_only_granted_token_metered_routes() {
        let priced = || BudgetLimits {
            pricing_version: Some("2026-07".into()),
            ..BudgetLimits::default()
        };
        let rejected = |reason: &str| Err(WorkerError::InferenceRejected(reason.into()));
        assert_eq!(
            model_for(priced(), &completion("absent")),
            rejected("model alias is outside the host grant")
        );
        assert_eq!(
            model_for(priced(), &completion("gpu")),
            rejected("worker completion does not measure GPU time")
        );
        let gpu_limited = BudgetLimits {
            max_gpu_seconds: Some(1.0),
            ..priced()
        };
        assert_eq!(
            model_for(gpu_limited, &completion("cheap")),
            rejected("worker completion does not measure GPU time")
        );
        let dollar_limited = || BudgetLimits {
            max_dollars: Some(1.0),
            ..priced()
        };
        assert_eq!(
            model_for(dollar_limited(), &completion("unpriced")),
            rejected("dollar-limited route has no admitted price")
        );
        assert_eq!(
            model_for(dollar_limited(), &completion("cheap")),
            Ok("cheap-model".into())
        );
        assert_eq!(
            model_for(priced(), &completion("unpriced")),
            Ok("example/unpriced".into())
        );
    }

    #[test]
    fn a_call_out_of_time_releases_its_reservation_and_journal_entry() {
        let budget = BudgetLedger::new(BudgetLimits::default());
        let models = [model("cheap", "cheap-model")];
        let directory = tempfile::tempdir().expect("attempt directory");
        let journal = LockedAttempt::open(directory.path().to_path_buf())
            .expect("open attempt")
            .expect("attempt directory exists");
        let run = InferenceRun::new(
            &budget,
            &OverCap,
            &models,
            "attempt",
            "filter",
            Some(&journal),
        );
        let reservation = budget
            .reserve_invocation(
                "filter",
                "call",
                SpendKind::SemanticWork,
                CostEstimate {
                    completion_tokens: 64.0,
                    ..CostEstimate::default()
                },
                Some("cheap-model"),
            )
            .expect("reservation");
        let call = WorkerCall {
            alias: "cheap".into(),
            model_id: "cheap-model".into(),
            reservation: reservation.clone(),
            receipt: None,
        };
        let expired = Instant::now();
        assert_eq!(
            run.prepare_dispatch(&call, expired),
            Err(WorkerError::Transport(
                super::super::TransportError::Timeout
            ))
        );
        assert!(
            !directory.path().join("call-0.json").exists(),
            "the journal forgets a call that was never dispatched"
        );
        assert_eq!(
            budget.state(&reservation),
            Some(crate::budget::ReservationState::CancelledUnresolved)
        );
        assert_eq!(budget.totals().cancelled_exposure_completion_tokens, 0.0);
        assert_eq!(
            run.release_undispatched(&reservation),
            Ok(()),
            "releasing twice converges"
        );
    }

    #[test]
    fn meters_over_cap_provider_work_before_rejecting_the_reply() {
        let budget = BudgetLedger::new(BudgetLimits::default());
        let models = [WorkerModel {
            alias: "admitted".into(),
            model_id: "example/admitted".into(),
        }];
        let mut run = InferenceRun::new(&budget, &OverCap, &models, "attempt", "filter", None);
        let request = json!({
            "model": "admitted",
            "messages": [{"role": "user", "content": "check"}],
            "max_tokens": 64,
        });
        let result = run.complete(
            "call",
            Purpose::SemanticWork,
            request,
            Duration::from_secs(1),
        );
        assert!(matches!(result, Err(WorkerError::InvalidCall(_))));
        assert_eq!(budget.totals().observed_completion_tokens, 80.0);
        assert_eq!(
            run.calls[0]
                .receipt
                .as_ref()
                .unwrap()
                .cost
                .completion_tokens,
            80.0
        );
    }
}
