//! Online replanning.
//!
//! Prior cost-aware systems optimize a fixed plan; the named frontier is
//! deciding from intermediate results which operator runs next. The planner is
//! pure and cheap to re-run, so [`replan`] is nearly free: feed it what finished
//! and the operations still to run, and it re-estimates the remainder from the
//! actual results and re-plans. An [`crate::OffloadAxis::OnlineReplan`] rewrite
//! records what changed and why.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::executors::ExecutionReceipt;
use crate::{
    CostSummary, OffloadAxis, OffloadLedger, OffloadPlan, Operation, OperationKind,
    OperationPlanner, PlannedOperation, PlannerRewrite,
};

/// The realized result of one completed operation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OperationResult {
    pub operation_id: String,
    pub output_rows: u64,
    pub observed_quality: f64,
    pub receipt: ExecutionReceipt,
}

/// How a larger observed input affects the legacy advisory synthesis floor.
/// An explicit quality policy is never changed by cardinality observations.
/// Zero pressure re-estimates rows only.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReplanPolicy {
    pub quality_pressure: f64,
}

impl Default for ReplanPolicy {
    fn default() -> Self {
        Self {
            quality_pressure: 0.2,
        }
    }
}

/// Re-plan the remaining DAG from completed results, using the default policy.
pub fn replan(
    planner: &OperationPlanner,
    remaining: Vec<Operation>,
    completed: &[OperationResult],
) -> OffloadPlan {
    replan_with_policy(planner, remaining, completed, ReplanPolicy::default())
}

/// Re-plan the remaining DAG from completed results with an explicit policy.
pub fn replan_with_policy(
    planner: &OperationPlanner,
    mut remaining: Vec<Operation>,
    completed: &[OperationResult],
    policy: ReplanPolicy,
) -> OffloadPlan {
    let completed_rows: BTreeMap<String, u64> =
        completed.iter().filter_map(filter_observation).collect();

    let mut changes = Vec::new();
    let mut revised = Vec::new();
    for op in &mut remaining {
        let before = changes.len();
        if let Some(change) = revise_cardinality(op, &completed_rows, policy) {
            changes.push(change);
        }
        hand_off_learned_values(op, completed, &mut changes);
        if changes.len() != before {
            revised.push(op.operation_id.clone());
        }
    }

    let mut plan = planner.plan_with_filter_rows(remaining, completed_rows);
    if !changes.is_empty() {
        plan.rewrites.push(PlannerRewrite {
            axis: OffloadAxis::OnlineReplan,
            description: format!("replanned from completed results: {}", changes.join("; ")),
            operation_ids: revised,
        });
    }
    plan
}

fn filter_observation(result: &OperationResult) -> Option<(String, u64)> {
    let receipt = &result.receipt;
    let rows = kept_rows(receipt)?;
    (receipt.operation_id == result.operation_id
        && rows == result.output_rows
        && receipt.verify_hash())
    .then(|| (receipt.operation_id.clone(), rows))
}

pub(crate) fn kept_rows(receipt: &ExecutionReceipt) -> Option<u64> {
    if receipt.kind != OperationKind::PredicateFilter || crate::binding::producer_failed(receipt) {
        return None;
    }
    Some(receipt.output.get("kept")?.as_array()?.len() as u64)
}

/// Revise only ready synthesis steps before reserving their execution budget.
/// The original declared inputs, completed receipts and acceptance policies
/// stay unchanged. A checkpoint retains the revised plan once work is pending.
pub(crate) fn revise_ready_steps(
    plan: &mut OffloadPlan,
    ledger: &mut OffloadLedger,
    ready: &[usize],
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    planner: &OperationPlanner,
) {
    let mut revisions = Vec::new();
    for &index in ready {
        let step = &plan.steps[index];
        if let Some((revision, updated)) = revise_ready_step(step, receipts_by_id, planner) {
            if let Some(entry) = ledger
                .entries
                .iter_mut()
                .find(|entry| entry.operation_id == updated.operation.operation_id)
            {
                *entry = updated.ledger_entry.clone();
            }
            plan.steps[index] = updated;
            revisions.push(revision);
        }
    }
    if !revisions.is_empty() {
        plan.rewrites.extend(revisions);
        plan.totals = plan
            .steps
            .iter()
            .fold(CostSummary::default(), |mut totals, step| {
                totals.add(step.baseline.cost, step.selected.cost);
                totals
            });
    }
}

fn revise_ready_step(
    step: &PlannedOperation,
    receipts: &BTreeMap<String, ExecutionReceipt>,
    planner: &OperationPlanner,
) -> Option<(PlannerRewrite, PlannedOperation)> {
    if step.operation.kind != OperationKind::NeuralSynthesis {
        return None;
    }
    let source = step.operation.filter_row_source()?;
    let receipt = receipts.get(source)?;
    let actual = kept_rows(receipt)?;
    if actual == step.output_rows_estimate {
        return None;
    }
    let updated = planner.plan_step(step.operation.clone(), actual);
    let revision = PlannerRewrite {
        axis: OffloadAxis::OnlineReplan,
        description: format!(
            "input rows {} -> {actual} from {source}/kept ({}); selected {:?} -> {:?}",
            step.output_rows_estimate,
            receipt.receipt_hash,
            step.selected.executor,
            updated.selected.executor
        ),
        operation_ids: vec![step.operation.operation_id.clone()],
    };
    Some((revision, updated))
}

fn revise_cardinality(
    op: &mut Operation,
    completed_rows: &BTreeMap<String, u64>,
    policy: ReplanPolicy,
) -> Option<String> {
    let source = op.filter_row_source()?;
    let actual = *completed_rows.get(source)?;
    let old = op.estimated_rows.max(1);
    let change = format!(
        "{}: rows {old} -> {actual} from {source}/kept",
        op.operation_id
    );
    if actual == old {
        return None;
    }
    if op.kind == OperationKind::NeuralSynthesis && op.quality_policy.is_none() && actual > old {
        let old_floor = op.quality_floor;
        let pressure = policy.quality_pressure * (1.0 - old as f64 / actual as f64);
        op.quality_floor = (old_floor + pressure).clamp(0.0, 0.99).max(old_floor);
        return Some(format!(
            "{change}, advisory floor {old_floor:.3} -> {:.3}",
            op.quality_floor
        ));
    }
    Some(change)
}

fn hand_off_learned_values(
    op: &mut Operation,
    completed: &[OperationResult],
    changes: &mut Vec<String>,
) {
    for result in completed {
        if matching_learned_result(op, result) {
            crate::executors::learned::handoff_input(op, &result.receipt);
            changes.push(format!(
                "{}: learned value from {} handed to the next candidate",
                op.operation_id, result.operation_id
            ));
        }
    }
}

fn matching_learned_result(op: &Operation, result: &OperationResult) -> bool {
    let receipt = &result.receipt;
    matches!(receipt.executor, crate::ExecutorKind::Learned { .. })
        && !crate::executors::learned::was_receipt_handed_off(op, &receipt.receipt_hash)
        && receipt.verify_hash()
        && receipt
            .fitness
            .is_some_and(|fitness| fitness + f64::EPSILON < op.quality_floor)
        && (result.operation_id == op.operation_id
            || op.dependencies.contains(&result.operation_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::ExecutionReceipt;
    use crate::{CostEstimate, ExecutorKind, OperationPlanner, PhysicalCandidate, PlannerConfig};
    use serde_json::json;

    fn synth_op() -> Operation {
        // A synthesis step whose input was estimated at ~100 rows post-filter,
        // with an explicit cheap and expensive candidate.
        Operation {
            estimated_rows: 100,
            quality_floor: 0.7,
            dependencies: vec!["flt".to_string()],
            input_key: json!({"rows": {"$from": "flt", "path": "/kept"}}),
            candidates: vec![
                PhysicalCandidate::model(
                    ExecutorKind::CheapModel,
                    "cheap",
                    CostEstimate {
                        prompt_tokens: 100.0,
                        quality: 0.78,
                        ..CostEstimate::default()
                    },
                ),
                PhysicalCandidate::model(
                    ExecutorKind::ExpensiveModel,
                    "frontier",
                    CostEstimate {
                        prompt_tokens: 1000.0,
                        quality: 0.94,
                        ..CostEstimate::default()
                    },
                ),
            ],
            ..Operation::new("synth", OperationKind::NeuralSynthesis)
        }
    }

    fn filter_result(output_rows: u64) -> OperationResult {
        let op = Operation::new("flt", OperationKind::PredicateFilter);
        OperationResult {
            operation_id: "flt".to_string(),
            output_rows,
            observed_quality: 1.0,
            receipt: ExecutionReceipt::finalize_with_model(
                &op,
                ExecutorKind::CpuAffordance,
                None,
                CostEstimate {
                    cpu_ms: 1.0,
                    quality: 1.0,
                    ..CostEstimate::default()
                },
                json!({ "kept": vec![0; output_rows as usize] }),
            ),
        }
    }

    #[test]
    fn observed_selectivity_escalates_the_replanned_synthesis() {
        let planner = OperationPlanner::new(PlannerConfig::default());

        // Original plan over the estimated 100 rows: the cheap model meets the
        // 0.7 floor and is selected.
        let original = planner.plan(vec![synth_op()]);
        assert_eq!(
            original.steps[0].selected.executor,
            ExecutorKind::CheapModel
        );

        // The filter actually kept 900 of 1000 (selectivity 0.9, not 0.1), so
        // the synthesis now runs over 9x the expected evidence.
        let replanned = replan(&planner, vec![synth_op()], &[filter_result(900)]);
        assert_eq!(
            replanned.steps[0].selected.executor,
            ExecutorKind::ExpensiveModel
        );
        let revision = replanned
            .rewrites
            .iter()
            .find(|rewrite| rewrite.axis == OffloadAxis::OnlineReplan)
            .expect("revised operation");
        assert_eq!(revision.operation_ids, ["synth"]);
    }

    #[test]
    fn an_unrelated_observation_cannot_change_a_model_route() {
        let planner = OperationPlanner::new(PlannerConfig::default());
        let mut unrelated = synth_op();
        unrelated.dependencies = vec!["different-producer".into()];
        unrelated.input_key["rows"]["$from"] = json!("different-producer");
        let original = planner.plan(vec![unrelated.clone()]);
        let replanned = replan(&planner, vec![unrelated], &[filter_result(900)]);
        assert_eq!(replanned, original);
    }

    #[test]
    fn replan_is_deterministic() {
        let planner = OperationPlanner::new(PlannerConfig::default());
        let a = replan(&planner, vec![synth_op()], &[filter_result(900)]);
        let b = replan(&planner, vec![synth_op()], &[filter_result(900)]);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
    }
}
