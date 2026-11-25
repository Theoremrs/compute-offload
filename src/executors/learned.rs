//! In-process learned functions integrated with portable plans.
//! General-purpose functions retain the small-model bound; speech is explicit.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ExecutionReceipt;
use crate::{Calibrator, CostEstimate, DefaultCalibrator, ExecutorKind, Operation};

/// Inputs after the same recursive receipt binding used by exact executors.
pub type BoundInputs = Value;

/// Explicit admission domain; speech does not relax general-model limits.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LearnedDomain {
    #[default]
    General,
    Speech,
}

pub trait LearnedExecutor: Send + Sync {
    fn domain(&self) -> LearnedDomain {
        LearnedDomain::General
    }
    fn id(&self) -> &str;
    fn version(&self) -> &str;
    fn accepts(&self, op: &Operation) -> bool;
    fn run(&self, op: &Operation, inputs: &BoundInputs) -> LearnedOutput;
    /// Hosts must validate this against the loaded artifact on registration.
    fn parameter_count(&self) -> u64;
    /// Validation-set confidence used for admission, without speculative inference.
    fn prior_confidence(&self, _op: &Operation) -> f64 {
        0.0
    }
    fn estimated_cost(&self, _op: &Operation) -> CostEstimate {
        CostEstimate::default()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LearnedOutput {
    pub value: Value,
    pub raw_confidence: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegistryError {
    EmptyIdentity,
    DuplicateIdentity,
    ParameterLimit,
}
impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for RegistryError {}

/// An externally hosted learned executor whose host returns canonical receipts.
/// It is discoverable without fabricating an in-process `run` implementation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LearnedTransport {
    pub id: String,
    pub version: String,
    pub domain: LearnedDomain,
    pub parameter_count: u64,
    pub transport: String,
}

#[derive(Clone, Default)]
pub struct LearnedRegistry {
    executors: BTreeMap<String, Arc<dyn LearnedExecutor>>,
    transports: BTreeMap<String, LearnedTransport>,
}
impl std::fmt::Debug for LearnedRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.executors.values().map(|e| (e.id(), e.version())))
            .finish()
    }
}
impl PartialEq for LearnedRegistry {
    fn eq(&self, other: &Self) -> bool {
        self.transports == other.transports
            && self.executors.len() == other.executors.len()
            && self.executors.iter().all(|(key, value)| {
                other
                    .executors
                    .get(key)
                    .is_some_and(|rhs| Arc::ptr_eq(value, rhs))
            })
    }
}
impl LearnedRegistry {
    pub fn register(&mut self, exec: Arc<dyn LearnedExecutor>) -> Result<(), RegistryError> {
        if exec.id().trim().is_empty() || exec.version().trim().is_empty() {
            return Err(RegistryError::EmptyIdentity);
        }
        validate_parameters(exec.id(), exec.parameter_count(), exec.domain())?;
        if self.executors.contains_key(exec.id()) || self.transports.contains_key(exec.id()) {
            return Err(RegistryError::DuplicateIdentity);
        }
        self.executors.insert(exec.id().into(), exec);
        Ok(())
    }
    pub fn register_transport(&mut self, transport: LearnedTransport) -> Result<(), RegistryError> {
        if transport.id.trim().is_empty()
            || transport.version.trim().is_empty()
            || transport.transport.trim().is_empty()
        {
            return Err(RegistryError::EmptyIdentity);
        }
        validate_parameters(&transport.id, transport.parameter_count, transport.domain)?;
        if self.executors.contains_key(&transport.id) || self.transports.contains_key(&transport.id)
        {
            return Err(RegistryError::DuplicateIdentity);
        }
        self.transports.insert(transport.id.clone(), transport);
        Ok(())
    }
    pub fn transport(&self, id: &str) -> Option<&LearnedTransport> {
        self.transports.get(id)
    }
    pub fn unregister_transport(&mut self, id: &str) -> Option<LearnedTransport> {
        self.transports.remove(id)
    }

    /// Clone the active registered executor for a host stage.
    pub fn active(&self, id: &str) -> Option<Arc<dyn LearnedExecutor>> {
        self.executors.get(id).cloned()
    }

    pub fn unregister(&mut self, id: &str) -> Option<Arc<dyn LearnedExecutor>> {
        self.executors.remove(id)
    }
    pub fn candidates(&self, op: &Operation) -> Vec<&dyn LearnedExecutor> {
        self.executors
            .values()
            .filter(|exec| exec.accepts(op))
            .map(AsRef::as_ref)
            .collect()
    }
    pub fn get(&self, id: &str, version: &str) -> Option<&dyn LearnedExecutor> {
        self.executors
            .get(id)
            .filter(|exec| exec.version() == version)
            .map(AsRef::as_ref)
    }
    pub fn execute(
        &self,
        op: &Operation,
        kind: &ExecutorKind,
        calibrator: &dyn Calibrator,
    ) -> Option<(ExecutionReceipt, crate::feedback::LearnedFeedback)> {
        let ExecutorKind::Learned {
            executor_id,
            version,
        } = kind
        else {
            return None;
        };
        let exec = self.get(executor_id, version)?;
        if !exec.accepts(op) {
            return None;
        }
        let start = Instant::now();
        let output = exec.run(op, &op.input_key);
        let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
        let fitness = if output.raw_confidence.is_finite() {
            let calibrated = calibrator.fitness(kind, output.raw_confidence);
            if calibrated.is_finite() {
                calibrated.clamp(0.0, 1.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let receipt = ExecutionReceipt::finalize_learned(
            op,
            executor_id,
            version,
            CostEstimate {
                latency_ms: elapsed_ms,
                quality: fitness,
                ..CostEstimate::default()
            },
            output.value,
            fitness,
        )
        .with_unobserved_cpu();
        let feedback = crate::feedback::LearnedFeedback {
            operation_id: op.operation_id.clone(),
            executor_id: executor_id.clone(),
            executor_version: version.clone(),
            raw_confidence: output.raw_confidence,
            outcome: None,
        };
        Some((receipt, feedback))
    }
}

fn validate_parameters(id: &str, count: u64, domain: LearnedDomain) -> Result<(), RegistryError> {
    let allowed = match domain {
        LearnedDomain::General => count < 100_000_000,
        // Named speech checkpoints only. This does not
        // permit a general generative language model.
        LearnedDomain::Speech => match id {
            "tts.chatterbox" => (1..=350_000_000).contains(&count),
            "stt.parakeet-unified" => (1..=600_000_000).contains(&count),
            _ => false,
        },
    };
    if allowed {
        Ok(())
    } else {
        Err(RegistryError::ParameterLimit)
    }
}

/// Runtime services are intentionally absent from serialized portable plans.
#[derive(Clone)]
pub struct PlannerRuntime {
    pub registry: LearnedRegistry,
    pub calibrator: Arc<dyn Calibrator>,
    pub counters: crate::context::TokenCounters,
}
impl Default for PlannerRuntime {
    fn default() -> Self {
        Self {
            registry: LearnedRegistry::default(),
            calibrator: Arc::new(DefaultCalibrator::default()),
            counters: crate::context::TokenCounters::default(),
        }
    }
}
impl std::fmt::Debug for PlannerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlannerRuntime")
            .field("registry", &self.registry)
            .field("counters", &self.counters)
            .finish_non_exhaustive()
    }
}
impl PartialEq for PlannerRuntime {
    fn eq(&self, other: &Self) -> bool {
        self.registry == other.registry && Arc::ptr_eq(&self.calibrator, &other.calibrator)
    }
}

/// Receipt-backed handoff inputs keep the failed arm from being selected again.
pub fn handoff_input(op: &mut Operation, receipt: &ExecutionReceipt) {
    if was_receipt_handed_off(op, &receipt.receipt_hash) {
        return;
    }
    let original = std::mem::take(&mut op.input_key);
    op.input_key = serde_json::json!({
        "input": original,
        "learned_handoff": { "value": receipt.output, "executor": receipt.executor,
            "source_receipt": receipt.receipt_hash, "fitness": receipt.fitness }
    });
    op.candidates
        .retain(|candidate| candidate.executor != receipt.executor);
}
/// Idempotence is receipt-specific: separate producers may use the same executor.
pub fn was_receipt_handed_off(op: &Operation, receipt_hash: &str) -> bool {
    let mut input = &op.input_key;
    while let Some(handoff) = input.get("learned_handoff") {
        if handoff
            .get("source_receipt")
            .and_then(serde_json::Value::as_str)
            == Some(receipt_hash)
        {
            return true;
        }
        let Some(next) = input.get("input") else {
            break;
        };
        input = next;
    }
    false
}
pub fn was_handed_off(op: &Operation, id: &str, version: &str) -> bool {
    let kind = ExecutorKind::Learned {
        executor_id: id.into(),
        version: version.into(),
    };
    let mut input = &op.input_key;
    while let Some(handoff) = input.get("learned_handoff") {
        if handoff.get("executor") == serde_json::to_value(&kind).ok().as_ref() {
            return true;
        }
        let Some(next) = input.get("input") else {
            break;
        };
        input = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub(&'static str);

    impl LearnedExecutor for Stub {
        fn id(&self) -> &str {
            self.0
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn accepts(&self, _op: &Operation) -> bool {
            true
        }
        fn run(&self, _op: &Operation, _inputs: &BoundInputs) -> LearnedOutput {
            LearnedOutput {
                value: Value::Null,
                raw_confidence: 0.0,
            }
        }
        fn parameter_count(&self) -> u64 {
            1
        }
    }

    fn transport(id: &str) -> LearnedTransport {
        LearnedTransport {
            id: id.to_string(),
            version: "v1".to_string(),
            domain: LearnedDomain::General,
            parameter_count: 1,
            transport: "fixture".to_string(),
        }
    }

    #[test]
    fn registries_are_equal_only_when_they_hold_the_same_executors_and_transports() {
        let shared: Arc<dyn LearnedExecutor> = Arc::new(Stub("shared"));
        let mut left = LearnedRegistry::default();
        left.register(shared.clone()).unwrap();
        let right = left.clone();
        assert_eq!(left, right, "a clone shares every executor");

        let mut same_id = LearnedRegistry::default();
        same_id.register(Arc::new(Stub("shared"))).unwrap();
        assert_ne!(left, same_id, "an equal id is not the same executor");

        let mut renamed = LearnedRegistry::default();
        renamed.register(Arc::new(Stub("other"))).unwrap();
        assert_ne!(left, renamed, "a different id at the same count");

        let mut larger = left.clone();
        larger.register(Arc::new(Stub("extra"))).unwrap();
        assert_ne!(left, larger);
        assert_ne!(larger, left);

        let mut hosted = left.clone();
        hosted.register_transport(transport("remote")).unwrap();
        assert_ne!(left, hosted, "transports take part in equality");
        let mut hosted_again = left.clone();
        hosted_again
            .register_transport(transport("remote"))
            .unwrap();
        assert_eq!(hosted, hosted_again);
        assert_eq!(LearnedRegistry::default(), LearnedRegistry::default());
    }
}
