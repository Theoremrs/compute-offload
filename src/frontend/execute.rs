//! Execution of ready obligations: receipted results become evidence, and
//! everything else stays an unresolved obligation the model still owns.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::binding::producer_failed;
use crate::contracts::EvidenceClass;
use crate::executors::{
    execute_operations_with_planner, ExecutionReceipt, ExecutionRun, ExecutorRegistry,
};
use crate::graph::GraphSnapshot;
use crate::{ExecutorKind, OperationKind, OperationPlanner, PlannedOperation};

use super::{assurance, Grounding, Obligation};

/// A receipted result, addressable by its receipt hash.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub operation_id: String,
    pub kind: OperationKind,
    /// `offload:<receipt hash>`, stable across replays of the same receipt.
    pub handle: String,
    pub classes: Vec<EvidenceClass>,
    pub value: Value,
}

/// Why an operation produced no evidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum UnresolvedReason {
    /// The planner chose a model route; the host's model owns this operation.
    ModelRouted { executor: ExecutorKind },
    /// An executor ran and reported an error.
    Failed { handle: String, detail: Value },
    /// A quality policy, budget or prompt policy refused dispatch.
    Blocked { handle: String, detail: Value },
}

/// An operation the frontend could not discharge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unresolved {
    pub operation_id: String,
    pub kind: OperationKind,
    pub description: String,
    pub reason: UnresolvedReason,
}

/// One obligation after execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObligationOutcome {
    pub obligation_id: String,
    pub grounding: Grounding,
    pub evidence: Vec<Evidence>,
    pub unresolved: Vec<Unresolved>,
    pub run: ExecutionRun,
}

/// Plan and run each obligation with the host's planner and executors.
pub fn execute(
    obligations: Vec<Obligation>,
    snapshot: Option<GraphSnapshot>,
    planner: &OperationPlanner,
    registry: &ExecutorRegistry,
) -> Vec<ObligationOutcome> {
    obligations
        .into_iter()
        .map(|obligation| {
            let run = execute_operations_with_planner(
                obligation.operations,
                snapshot.clone(),
                planner,
                registry,
            );
            let (evidence, unresolved) = classify(&run);
            ObligationOutcome {
                obligation_id: obligation.id,
                grounding: obligation.grounding,
                evidence,
                unresolved,
                run,
            }
        })
        .collect()
}

fn classify(run: &ExecutionRun) -> (Vec<Evidence>, Vec<Unresolved>) {
    // The receipt list is chronological; the last receipt for an id is final.
    let receipts: BTreeMap<&str, &ExecutionReceipt> = run
        .receipts
        .iter()
        .map(|receipt| (receipt.operation_id.as_str(), receipt))
        .collect();
    let mut evidence = Vec::new();
    let mut unresolved = Vec::new();
    for step in &run.plan.steps {
        match settle(
            step,
            receipts.get(step.operation.operation_id.as_str()).copied(),
        ) {
            Ok(found) => evidence.push(found),
            Err(reason) => unresolved.push(Unresolved {
                operation_id: step.operation.operation_id.clone(),
                kind: step.operation.kind.clone(),
                description: step.operation.description.clone(),
                reason,
            }),
        }
    }
    (evidence, unresolved)
}

const REFUSALS: [&str; 3] = ["blocked", "budget_refused", "prompt_refused"];

fn settle(
    step: &PlannedOperation,
    receipt: Option<&ExecutionReceipt>,
) -> Result<Evidence, UnresolvedReason> {
    let Some(receipt) = receipt else {
        return Err(UnresolvedReason::ModelRouted {
            executor: step.selected.executor.clone(),
        });
    };
    let handle = format!("offload:{}", receipt.receipt_hash);
    if REFUSALS.iter().any(|key| receipt.output.get(key).is_some()) {
        return Err(UnresolvedReason::Blocked {
            handle,
            detail: receipt.output.clone(),
        });
    }
    if producer_failed(receipt) {
        let detail = match &receipt.error {
            Some(error) => serde_json::to_value(error).unwrap_or(Value::Null),
            None => receipt.output.clone(),
        };
        return Err(UnresolvedReason::Failed { handle, detail });
    }
    Ok(Evidence {
        operation_id: receipt.operation_id.clone(),
        kind: receipt.kind.clone(),
        handle,
        classes: classes(receipt),
        value: receipt.output.clone(),
    })
}

/// A receipt's own evidence classes; otherwise what its executor can attest.
fn classes(receipt: &ExecutionReceipt) -> Vec<EvidenceClass> {
    if !receipt.evidence.is_empty() {
        return receipt.evidence.clone();
    }
    vec![match receipt.executor {
        ExecutorKind::CpuAffordance => assurance(&receipt.kind),
        ExecutorKind::Verification => EvidenceClass::StructuralValidation,
        ExecutorKind::Cache
        | ExecutorKind::CheapModel
        | ExecutorKind::ExpensiveModel
        | ExecutorKind::Learned { .. } => EvidenceClass::ModelHypothesis,
    }]
}
