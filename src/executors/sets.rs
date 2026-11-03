//! Exact, receipted set operations over supplied admitted IDs. No graph lookup.
use super::{
    CostEstimate, ExecutionContext, ExecutionReceipt, ExecutorKind, Operation, OperationExecutor,
    OperationKind,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetIntersectionInput {
    pub left: BTreeSet<String>,
    pub right: BTreeSet<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdamicAdarInput {
    pub left: BTreeSet<String>,
    pub right: BTreeSet<String>,
    pub degrees: BTreeMap<String, u64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetOperationOutput {
    pub input_hash: String,
    pub intersection: Vec<String>,
    pub adamic_adar: Option<f64>,
    pub cardinality: usize,
}
pub struct SetExecutor;
impl OperationExecutor for SetExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(
            kind,
            OperationKind::SetIntersection | OperationKind::AdamicAdar
        )
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        let started = Instant::now();
        let evaluated = (|| -> Result<SetOperationOutput, String> {
            let (left, right, degrees) = match op.kind {
                OperationKind::SetIntersection => {
                    let i: SetIntersectionInput =
                        serde_json::from_value(op.input_key.clone()).map_err(|e| e.to_string())?;
                    (i.left, i.right, None)
                }
                OperationKind::AdamicAdar => {
                    let i: AdamicAdarInput =
                        serde_json::from_value(op.input_key.clone()).map_err(|e| e.to_string())?;
                    (i.left, i.right, Some(i.degrees))
                }
                _ => return Err("set executor requires set_intersection or adamic_adar".into()),
            };
            if left.iter().chain(&right).any(|v| v.trim().is_empty()) {
                return Err("sets require nonempty node IDs".into());
            }
            let intersection: Vec<_> = left.intersection(&right).cloned().collect();
            let adamic_adar = if let Some(degrees) = degrees {
                let mut sum = 0.0;
                for id in &intersection {
                    let degree = *degrees
                        .get(id)
                        .ok_or_else(|| format!("missing observed degree for {id}"))?;
                    if degree < 2 {
                        return Err(format!("common neighbor {id} needs degree at least2"));
                    }
                    sum += 1.0 / (degree as f64).ln();
                }
                Some(sum)
            } else {
                None
            };
            Ok(SetOperationOutput {
                input_hash: crate::graph::stable_hash(op.input_key.clone()),
                cardinality: intersection.len(),
                intersection,
                adamic_adar,
            })
        })();
        let cost = CostEstimate {
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            quality: if evaluated.is_ok() { 1.0 } else { 0.0 },
            ..Default::default()
        };
        let output = match evaluated {
            Ok(v) => serde_json::to_value(v).expect("finite exact set result"),
            Err(e) => json!({"error":e}),
        };
        ExecutionReceipt::finalize_with_model(op, ExecutorKind::CpuAffordance, None, cost, output)
            .with_unobserved_cpu()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_set_and_adamic_adar_bind_inputs_and_observed_degrees() {
        let mut op = Operation::new("structure", OperationKind::AdamicAdar);
        op.input_key = json!({"left":["b","d","b"],"right":["b","c","d"],"degrees":{"b":2,"d":4}});
        let receipt = SetExecutor.execute(&op, &Default::default());
        assert!(receipt.verify_hash());
        assert!(!receipt.cpu_time_observation.is_observed());
        assert_eq!(receipt.cost.gpu_seconds, 0.0);
        let out: SetOperationOutput = serde_json::from_value(receipt.output).unwrap();
        assert_eq!(out.intersection, vec!["b", "d"]);
        assert_eq!(
            out.adamic_adar,
            Some(1.0 / 2.0_f64.ln() + 1.0 / 4.0_f64.ln())
        );
        assert_eq!(out.cardinality, 2);
        op.kind = OperationKind::SetIntersection;
        op.input_key = json!({"left":["a"],"right":["b"]});
        let empty = SetExecutor.execute(&op, &Default::default());
        assert_eq!(empty.output["intersection"], json!([]));
    }
    #[test]
    fn unknown_or_singular_degrees_are_refused_without_false_zero() {
        for degrees in [json!({}), json!({"b":1})] {
            let mut op = Operation::new("invalid", OperationKind::AdamicAdar);
            op.input_key = json!({"left":["b"],"right":["b"],"degrees":degrees});
            let receipt = SetExecutor.execute(&op, &Default::default());
            assert!(receipt.output.get("error").is_some());
            assert_eq!(receipt.cost.quality, 0.0);
        }
    }
}
