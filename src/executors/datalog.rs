//! One receipt and evaluator family shared with the substrate.
use std::collections::BTreeMap;
use std::time::Instant;

use ::datalog::{Compiled, DerivationReceipt, Engine, FactPack, Runtime, DATALOG_RULE_IDS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{ExecutionContext, ExecutionReceipt, OperationExecutor};
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

/// The original reachability program remains a consumer-owned text pack. It is
/// not one of the ten fixed substrate rules, so the shared Runtime evaluates it.
pub(crate) const REACHABILITY_RULES: &str = r#"
(relation edge (String String))
(relation path (String String))
(rule ((edge x y)) ((path x y)) :name "offload-reachability-base")
(rule ((edge x y) (path y z)) ((path x z)) :name "offload-reachability-transitive")
"#;

/// Typed Datalog operation payload inside `Operation.input_key` after result
/// bindings resolve. Fixed-rule facts use the existing normalized record shape;
/// runtime relations carry only JSON scalar tuple columns.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct DatalogInput {
    #[serde(default)]
    pub rule_id: Option<String>,
    #[serde(default)]
    pub rules: Option<String>,
    #[serde(default)]
    pub relations: BTreeMap<String, Vec<Vec<Value>>>,
    #[serde(default)]
    pub facts: Vec<Value>,
    /// Compatibility with the existing reachability operation and result bindings.
    #[serde(default)]
    pub edges: Option<Vec<Vec<Value>>>,
    #[serde(default)]
    pub max_iterations: Option<usize>,
    /// Runtime rules only: refuse the derivation once its work passes this
    /// budget (`Runtime::with_work_limit`). Absent, the Runtime sets none.
    #[serde(default)]
    pub max_work: Option<u64>,
}

pub struct DatalogExecutor;
impl OperationExecutor for DatalogExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(kind, OperationKind::DatalogDerivation)
    }
    fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
        let started = Instant::now();
        let input = match serde_json::from_value::<DatalogInput>(op.input_key.clone()) {
            Ok(input) => input,
            Err(error) => {
                return refused(op, format!("invalid Datalog input: {error}"), None, started)
            }
        };
        let (derivation, legacy_edges) = match derive(input) {
            Ok(result) => result,
            Err(error) => return refused(op, error, None, started),
        };
        if let Err(error) = derivation.ensure_complete() {
            return refused(op, error.to_string(), Some(derivation), started);
        }
        let mut output = json!({
            "derived_count":derivation.derived.len(),
            "derivation_receipt":derivation,
            "measurement":{"latency":"elapsed_wall_clock","cpu_time":"unobserved"},
        });
        if let Some(base_count) = legacy_edges {
            let mut closure: Vec<_> = derivation
                .derived
                .iter()
                .filter(|row| row.relation == "path")
                .map(|row| row.tuple.clone())
                .collect();
            closure.sort_by_cached_key(|row| {
                serde_json::to_string(row).expect("JSON tuple serialization")
            });
            output["derived_count"] = json!(closure.len());
            output["base_count"] = json!(base_count);
            output["closure"] = json!(closure);
        }
        ExecutionReceipt::finalize(
            op,
            ExecutorKind::CpuAffordance,
            CostEstimate {
                latency_ms: started.elapsed().as_secs_f64() * 1000.0,
                quality: 1.0,
                ..CostEstimate::default()
            },
            output,
        )
        .with_unobserved_cpu()
    }
}

fn derive(input: DatalogInput) -> Result<(DerivationReceipt, Option<usize>), String> {
    let known = input
        .rule_id
        .as_deref()
        .is_some_and(|id| DATALOG_RULE_IDS.contains(&id));
    if known {
        if input.rules.is_some() || input.edges.is_some() {
            return Err(
                "fixed rule IDs cannot be combined with Runtime rules or legacy edges".into(),
            );
        }
        if !input.facts.is_empty() && !input.relations.is_empty() {
            return Err("choose fixed-rule facts or normalized relations, not both".into());
        }
        let facts = if input.facts.is_empty() {
            FactPack::new(input.relations)
        } else {
            ::datalog::fact_pack_from_legacy_rows(&input.facts)
                .map_err(|error| error.to_string())?
        };
        return Ok((
            Compiled::new(vec![input.rule_id.expect("known rule ID")]).derive(&facts),
            None,
        ));
    }
    if !input.facts.is_empty() {
        return Err("Runtime facts must be supplied as named scalar relations".into());
    }
    let (rules, relations, legacy_edges) = match input.rules {
        Some(rules) => {
            if input.edges.is_some() {
                return Err(
                    "Runtime rules use named relations; legacy edges select the reachability pack"
                        .into(),
                );
            }
            (rules, input.relations, None)
        }
        None => {
            if input.rule_id.is_some() || !input.relations.is_empty() {
                return Err(
                    "a non-fixed rule ID or named Runtime relations require rules text".into(),
                );
            }
            let edges = input.edges.unwrap_or_default();
            let count = edges.len();
            let mut rows = Vec::with_capacity(count);
            for edge in edges {
                // Existing filter bindings may carry payload columns after the
                // first two endpoints. Preserve that established projection.
                if edge.len() < 2 || !edge[0].is_string() || !edge[1].is_string() {
                    return Err("each reachability edge requires two string endpoints".into());
                }
                rows.push(vec![edge[0].clone(), edge[1].clone()]);
            }
            (
                REACHABILITY_RULES.into(),
                BTreeMap::from([("edge".into(), rows)]),
                Some(count),
            )
        }
    };
    let mut engine = Runtime::new(rules).map_err(|error| error.to_string())?;
    if let Some(limit) = input.max_iterations {
        engine = engine
            .with_iteration_limit(limit)
            .map_err(|error| error.to_string())?;
    }
    if let Some(limit) = input.max_work {
        engine = engine
            .with_work_limit(limit)
            .map_err(|error| error.to_string())?;
    }
    Ok((engine.derive(&FactPack::new(relations)), legacy_edges))
}

fn refused(
    op: &Operation,
    reason: String,
    derivation: Option<DerivationReceipt>,
    started: Instant,
) -> ExecutionReceipt {
    let mut output = json!({"error":reason,"measurement":{"latency":"elapsed_wall_clock","cpu_time":"unobserved"}});
    if let Some(derivation) = derivation {
        output["derivation_receipt"] = json!(derivation);
    }
    ExecutionReceipt::finalize(
        op,
        ExecutorKind::CpuAffordance,
        CostEstimate {
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            quality: 0.0,
            ..CostEstimate::default()
        },
        output,
    )
    .with_unobserved_cpu()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::datalog::Backend;

    fn run(input: Value) -> ExecutionReceipt {
        let op = Operation {
            input_key: input,
            ..Operation::new("derive", OperationKind::DatalogDerivation)
        };
        DatalogExecutor.execute(&op, &ExecutionContext::default())
    }
    fn embedded(receipt: &ExecutionReceipt) -> DerivationReceipt {
        serde_json::from_value(receipt.output["derivation_receipt"].clone()).unwrap()
    }
    #[test]
    fn legacy_reachability_embeds_actual_runtime_evidence_and_preserves_output() {
        let receipt = run(json!({"edges":[["a","b",2],["b","c",3]]}));
        assert_eq!(receipt.cost.quality, 1.0, "{}", receipt.output);
        assert_eq!(
            receipt.output["closure"],
            json!([["a", "b"], ["a", "c"], ["b", "c"]])
        );
        assert_eq!(receipt.output["base_count"], 2);
        assert_eq!(receipt.output["derived_count"], 3);
        let proof = embedded(&receipt);
        assert_eq!(proof.backend, Backend::Runtime);
        assert_eq!(proof.engine, "egraph-theorem");
        assert!(proof.ensure_complete().is_ok());
        assert!(proof.stats.iterations > 0 && proof.stats.matches > 0);
        let ac = proof
            .derived
            .iter()
            .find(|row| row.tuple == vec![json!("a"), json!("c")])
            .unwrap();
        assert!(proof
            .provenance
            .iter()
            .any(|p| p.conclusion == ac.fact_id && p.premises.len() == 2));
        assert!(receipt.cost.latency_ms > 0.0);
        assert_eq!(receipt.cost.cpu_ms, 0.0);
        assert_eq!(receipt.output["measurement"]["cpu_time"], "unobserved");
        assert!(receipt.verify_hash());
        let decoded: ExecutionReceipt =
            serde_json::from_slice(&serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert_eq!(decoded, receipt);
        assert!(decoded.verify_hash());
    }
    #[test]
    fn known_fixed_rule_uses_the_same_compiled_receipt_as_the_substrate() {
        let rows = vec![
            json!({"relation":"claim","entity_id":"C1","attributes":{"status":"proposed"},"source_ref":"fixture","fact_id":"claim:1"}),
        ];
        let receipt = run(json!({"rule_id":"unsupported_claim","facts":rows}));
        assert_eq!(receipt.cost.quality, 1.0, "{}", receipt.output);
        let actual = embedded(&receipt);
        let expected = Compiled::new(vec!["unsupported_claim".into()])
            .derive(&::datalog::fact_pack_from_legacy_rows(&rows).unwrap());
        assert_eq!(actual.backend, Backend::Compiled);
        assert!(!actual.derived.is_empty());
        assert_eq!(actual.engine, expected.engine);
        assert_eq!(actual.rule_pack, expected.rule_pack);
        assert_eq!(actual.fact_pack, expected.fact_pack);
        assert_eq!(actual.derived, expected.derived);
        assert_eq!(actual.provenance, expected.provenance);
        assert!(actual.stats.complete);
    }
    #[test]
    fn typed_runtime_text_keeps_program_seed_and_matched_premise_proofs() {
        let input = json!({"rule_id":"custom-copy","rules":"(relation P (i64)) (relation Q (i64)) (P 7) (rule ((P x)) ((Q x)) :name \"copy\")","relations":{"P":[[8]]}});
        let typed: DatalogInput = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(
            serde_json::from_value::<DatalogInput>(serde_json::to_value(typed.clone()).unwrap())
                .unwrap(),
            typed
        );
        let receipt = run(input);
        assert_eq!(receipt.cost.quality, 1.0, "{}", receipt.output);
        let proof = embedded(&receipt);
        assert!(proof
            .derived
            .iter()
            .any(|row| row.relation == "Q" && row.tuple == vec![json!(7)]));
        assert!(proof
            .derived
            .iter()
            .any(|row| row.relation == "Q" && row.tuple == vec![json!(8)]));
        assert!(proof
            .provenance
            .iter()
            .any(|row| row.rule.starts_with("program-fact:") && row.premises.is_empty()));
        assert!(proof
            .provenance
            .iter()
            .filter(|row| row.rule == "copy")
            .all(|row| row.premises.len() == 1));
    }
    #[test]
    fn rejected_or_incomplete_runtime_cannot_look_like_successful_empty_output() {
        for input in [
            json!({"rules":"(datatype E (A)) (union (A) (A))"}),
            json!({"rules":42}),
            json!({"rule_id":"unknown"}),
            json!({"rule_id":"unsupported_claim","rules":"(relation P (i64))"}),
            json!({"rules":"(relation P (i64))","relations":{"P":[[{}]]}}),
        ] {
            let receipt = run(input);
            assert_eq!(receipt.cost.quality, 0.0, "{}", receipt.output);
            assert!(receipt.output["error"].is_string());
            assert!(receipt.verify_hash());
        }
        let receipt = run(json!({"edges":[["a","b"],["b","c"],["c","d"]],"max_iterations":1}));
        assert_eq!(receipt.cost.quality, 0.0);
        let proof = embedded(&receipt);
        assert!(!proof.stats.complete);
        assert_eq!(proof.stats.iterations, 1);
        assert!(proof.ensure_complete().is_err());

        let budgeted = |max_work: u64| {
            run(json!({"edges":[["a","b"],["b","c"],["c","d"]],"max_work":max_work}))
        };
        let spent = budgeted(1);
        assert_eq!(spent.cost.quality, 0.0);
        let error = spent.output["error"].as_str().expect("error");
        assert!(error.contains("work budget of 1"), "{error}");
        assert!(embedded(&spent).derived.is_empty());
        let within = budgeted(1_000);
        assert_eq!(within.cost.quality, 1.0, "{}", within.output);
        assert_eq!(within.output["derived_count"], 6);
    }
    #[test]
    fn observed_latency_bits_survive_the_existing_receipt_hash_contract() {
        // Captured from the real evaluator run that failed before enabling the
        // pinned serde_json parser's float_roundtrip feature.
        let op = Operation::new("observed", OperationKind::DatalogDerivation);
        let receipt = ExecutionReceipt::finalize(
            &op,
            ExecutorKind::CpuAffordance,
            CostEstimate {
                latency_ms: 10.848666999999999,
                quality: 1.0,
                ..Default::default()
            },
            json!({}),
        );
        let wire = serde_json::to_vec(&receipt).unwrap();
        let decoded: ExecutionReceipt = serde_json::from_slice(&wire).unwrap();
        assert_eq!(
            receipt.cost.latency_ms.to_bits(),
            decoded.cost.latency_ms.to_bits()
        );
        assert!(decoded.verify_hash());
    }
    #[test]
    fn unavailable_cpu_preserves_estimates_and_observed_zero_is_real_evidence() {
        use crate::costs::ObservedCostStore;
        use crate::{OffloadLedger, OperationPlanner, PlannerConfig};
        let op = Operation::new("derive", OperationKind::DatalogDerivation);
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![op.clone()]);
        let mut ledger = OffloadLedger::default();
        ledger.record_plan(&plan);
        let before = ledger.entries[0].selected.cpu_ms;
        assert!(before > 0.0);
        let unobserved = run(json!({"edges":[["a","b"]]}));
        assert!(!unobserved.cpu_time_observation.is_observed());
        ledger.record_measured(&unobserved);
        assert_eq!(ledger.entries[0].selected.cpu_ms, before);
        assert_eq!(
            ledger.entries[0].selected.latency_ms,
            unobserved.cost.latency_ms
        );
        let observed_zero = ExecutionReceipt::finalize(
            &op,
            ExecutorKind::CpuAffordance,
            CostEstimate {
                quality: 1.0,
                latency_ms: 2.0,
                ..Default::default()
            },
            json!({}),
        );
        ledger.record_measured(&observed_zero);
        assert_eq!(ledger.entries[0].selected.cpu_ms, 0.0);

        let mut store = ObservedCostStore {
            min_samples: 1,
            ..Default::default()
        };
        let fallback = CostEstimate {
            cpu_ms: 19.0,
            ..Default::default()
        };
        store.record_checked(&unobserved).unwrap();
        assert!(store
            .estimate(&op.kind, &ExecutorKind::CpuAffordance, None)
            .is_none());
        assert!(store
            .quantile(&op.kind, &ExecutorKind::CpuAffordance, None, 0.5)
            .is_none());
        let partial = store
            .estimate_with_fallback(&op.kind, &ExecutorKind::CpuAffordance, None, fallback)
            .unwrap();
        assert_eq!(partial.cpu_ms, 19.0);
        assert_eq!(partial.latency_ms, unobserved.cost.latency_ms);
        store.record_checked(&observed_zero).unwrap();
        assert_eq!(
            store
                .estimate(&op.kind, &ExecutorKind::CpuAffordance, None)
                .unwrap()
                .cpu_ms,
            0.0
        );
        assert_eq!(
            store
                .quantile(&op.kind, &ExecutorKind::CpuAffordance, None, 0.5)
                .unwrap()
                .cpu_ms,
            0.0
        );
        store.record_checked(&unobserved).unwrap();
        assert_eq!(
            store.buckets.values().next().unwrap().cpu_samples,
            Some(vec![0.0])
        );
        let decoded: ObservedCostStore =
            serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
        assert_eq!(decoded, store);
    }
}
