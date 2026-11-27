//! Execute a declared exact numerical profile and retain its typed result.

use std::time::Instant;

use serde_json::json;

use crate::contracts::EvidenceClass;
use crate::numeric::{self, Calculation};

use super::{
    CostEstimate, ExecutionContext, ExecutionReceipt, ExecutorKind, Operation, OperationExecutor,
    OperationKind,
};

pub(super) struct NumericExecutor;

impl OperationExecutor for NumericExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::NumericCalculation
    }

    fn execute(&self, operation: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        let started = Instant::now();
        let calculation = numeric::calculate(&operation.input_key);
        let cost = CostEstimate {
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            quality: if matches!(calculation, Calculation::Evaluated(_)) {
                1.0
            } else {
                0.0
            },
            ..CostEstimate::default()
        };
        let (output, evidence) = match &calculation {
            Calculation::Evaluated(value) => (json!(calculation), value.evidence.clone()),
            Calculation::Refused { detail, .. } => (
                json!({"error": detail, "calculation": calculation}),
                EvidenceClass::Unresolved,
            ),
        };
        ExecutionReceipt::finalize(operation, ExecutorKind::CpuAffordance, cost, output)
            .with_evidence(vec![evidence])
            .with_unobserved_cpu()
    }
}
