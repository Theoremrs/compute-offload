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
use crate::{OffloadAxis, OffloadPlan, Operation, OperationKind, OperationPlanner, PlannerRewrite};

/// The realized result of one completed operation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OperationResult {
    pub operation_id: String,
    pub output_rows: u64,
    pub observed_quality: f64,
    pub receipt: ExecutionReceipt,
}

/// How the replan reacts to observed data sizes. A larger-than-estimated input
/// raises a synthesis quality floor, because grounding over more evidence than
/// planned needs a higher bar. Zero pressure re-estimates rows only.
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
    let completed_rows: BTreeMap<&str, u64> = completed
        .iter()
        .map(|result| (result.operation_id.as_str(), result.output_rows))
        .collect();
    let latest_rows = completed.iter().map(|result| result.output_rows).max();

    let mut changes = Vec::new();
    for op in &mut remaining {
        for result in completed {
            if matches!(result.receipt.executor, crate::ExecutorKind::Learned { .. })
                && !crate::executors::learned::was_receipt_handed_off(
                    op,
                    &result.receipt.receipt_hash,
                )
                && result.receipt.verify_hash()
                && result
                    .receipt
                    .fitness
                    .is_some_and(|fitness| fitness + f64::EPSILON < op.quality_floor)
                && (result.operation_id == op.operation_id
                    || op.dependencies.contains(&result.operation_id))
            {
                crate::executors::learned::handoff_input(op, &result.receipt);
                changes.push(format!(
                    "{}: learned value handed to the next candidate",
                    op.operation_id
                ));
            }
        }
        // The real input size is the largest completed dependency, or, if this
        // op declared no completed dependency, the pipeline's current row count.
        let dependency_rows = op
            .dependencies
            .iter()
            .filter_map(|dep| completed_rows.get(dep.as_str()).copied())
            .max();
        let Some(actual) = dependency_rows.or(latest_rows) else {
            continue;
        };
        let estimated = op.estimated_rows.max(1);
        if actual == op.estimated_rows {
            continue;
        }

        let old_rows = op.estimated_rows;
        op.estimated_rows = actual;
        let mut floor_note = String::new();
        if op.kind == OperationKind::NeuralSynthesis && actual > estimated {
            let old_floor = op.quality_floor;
            let pressure =
                policy.quality_pressure * (1.0 - estimated as f64 / actual as f64).max(0.0);
            op.quality_floor = (op.quality_floor + pressure).clamp(0.0, 0.99);
            floor_note = format!(", quality_floor {old_floor:.3} -> {:.3}", op.quality_floor);
        }
        changes.push(format!(
            "{}: rows {old_rows} -> {actual}{floor_note}",
            op.operation_id
        ));
    }

    let mut plan = planner.plan(remaining);
    if !changes.is_empty() {
        plan.rewrites.push(PlannerRewrite {
            axis: OffloadAxis::OnlineReplan,
            description: format!("replanned from completed results: {}", changes.join("; ")),
            operation_ids: completed
                .iter()
                .map(|result| result.operation_id.clone())
                .collect(),
        });
    }
    plan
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
                json!({ "output_count": output_rows }),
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
        assert!(replanned
            .rewrites
            .iter()
            .any(|rewrite| rewrite.axis == OffloadAxis::OnlineReplan));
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
