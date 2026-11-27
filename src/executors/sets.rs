//! Exact, receipted set operations over supplied admitted IDs. No graph lookup.
use super::{
    CostEstimate, ExecutionContext, ExecutionReceipt, ExecutorKind, Operation, OperationExecutor,
    OperationKind,
};
use crate::contracts::EvidenceClass;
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
impl SetIntersectionInput {
    pub(crate) fn validate_ids(&self) -> Result<(), String> {
        validate_ids(&self.left, &self.right)
    }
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
        let evaluated = evaluate(op);
        let cost = CostEstimate {
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            quality: if evaluated.is_ok() { 1.0 } else { 0.0 },
            ..Default::default()
        };
        let (output, evidence) = match evaluated {
            Ok(value) => (json!(value), EvidenceClass::ExactComputation),
            Err(error) => (json!({"error":error}), EvidenceClass::Unresolved),
        };
        ExecutionReceipt::finalize_with_model(op, ExecutorKind::CpuAffordance, None, cost, output)
            .with_evidence(vec![evidence])
            .with_unobserved_cpu()
    }
}
/// Two admitted ID sets, and the observed degrees an Adamic-Adar index needs.
type Operands = (
    BTreeSet<String>,
    BTreeSet<String>,
    Option<BTreeMap<String, u64>>,
);

fn evaluate(op: &Operation) -> Result<SetOperationOutput, String> {
    let (left, right, degrees) = operands(op)?;
    validate_ids(&left, &right)?;
    let intersection: Vec<_> = left.intersection(&right).cloned().collect();
    let adamic_adar = degrees
        .map(|degrees| adamic_adar(&intersection, &degrees))
        .transpose()?;
    Ok(SetOperationOutput {
        input_hash: crate::graph::stable_hash(op.input_key.clone()),
        cardinality: intersection.len(),
        intersection,
        adamic_adar,
    })
}

fn validate_ids(left: &BTreeSet<String>, right: &BTreeSet<String>) -> Result<(), String> {
    if left.iter().chain(right).any(|id| id.trim().is_empty()) {
        return Err("sets require nonempty node IDs".into());
    }
    Ok(())
}

/// The operation's sets, read through the input shape its kind declares.
fn operands(op: &Operation) -> Result<Operands, String> {
    match op.kind {
        OperationKind::SetIntersection => {
            let i: SetIntersectionInput =
                serde_json::from_value(op.input_key.clone()).map_err(|e| e.to_string())?;
            Ok((i.left, i.right, None))
        }
        OperationKind::AdamicAdar => {
            let i: AdamicAdarInput =
                serde_json::from_value(op.input_key.clone()).map_err(|e| e.to_string())?;
            Ok((i.left, i.right, Some(i.degrees)))
        }
        _ => Err("set executor requires set_intersection or adamic_adar".into()),
    }
}

/// The Adamic-Adar index over common neighbours, each of which must have an
/// observed degree of at least two so its logarithm is positive.
fn adamic_adar(intersection: &[String], degrees: &BTreeMap<String, u64>) -> Result<f64, String> {
    let mut sum = 0.0;
    for id in intersection {
        let degree = *degrees
            .get(id)
            .ok_or_else(|| format!("missing observed degree for {id}"))?;
        if degree < 2 {
            return Err(format!("common neighbor {id} needs degree at least2"));
        }
        sum += 1.0 / (degree as f64).ln();
    }
    Ok(sum)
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

    fn run(kind: OperationKind, input: serde_json::Value) -> ExecutionReceipt {
        let mut op = Operation::new("sets", kind);
        op.input_key = input;
        SetExecutor.execute(&op, &Default::default())
    }

    #[test]
    fn each_refusal_names_its_reason() {
        let cases = [
            (
                OperationKind::PredicateFilter,
                json!({"left":["a"],"right":["a"]}),
                "set executor requires set_intersection or adamic_adar",
            ),
            (
                OperationKind::SetIntersection,
                json!({"left":["a"],"right":[" "]}),
                "sets require nonempty node IDs",
            ),
            (
                OperationKind::AdamicAdar,
                json!({"left":[""],"right":["a"],"degrees":{}}),
                "sets require nonempty node IDs",
            ),
            (
                OperationKind::AdamicAdar,
                json!({"left":["b"],"right":["b"],"degrees":{}}),
                "missing observed degree for b",
            ),
            (
                OperationKind::AdamicAdar,
                json!({"left":["b"],"right":["b"],"degrees":{"b":1}}),
                "common neighbor b needs degree at least2",
            ),
        ];
        for (kind, input, reason) in cases {
            let receipt = run(kind, input);
            assert_eq!(receipt.output, json!({"error": reason}));
            assert_eq!(receipt.cost.quality, 0.0);
        }
        for kind in [OperationKind::SetIntersection, OperationKind::AdamicAdar] {
            let receipt = run(kind, json!({"left":["a"]}));
            assert!(receipt.output["error"]
                .as_str()
                .is_some_and(|error| error.contains("right")));
        }
    }

    #[test]
    fn an_intersection_reports_no_index_and_hashes_its_input() {
        let input = json!({"left":["a","b"],"right":["b","c"],"degrees":{"b":1}});
        let receipt = run(OperationKind::SetIntersection, input.clone());
        assert_eq!(receipt.cost.quality, 1.0);
        assert_eq!(
            receipt.output,
            json!({
                "input_hash": crate::graph::stable_hash(input),
                "intersection": ["b"],
                "adamic_adar": null,
                "cardinality": 1,
            })
        );
        let disjoint = run(
            OperationKind::AdamicAdar,
            json!({"left":["a"],"right":["c"],"degrees":{}}),
        );
        assert_eq!(disjoint.output["adamic_adar"], json!(0.0));
    }
}
