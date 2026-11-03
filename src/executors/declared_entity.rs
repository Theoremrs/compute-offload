//! Exact confirmation limited to unique, literal names declared by the graph.
//! This does not establish a general semantic relation between prose and an entity.
use super::{ExecutionContext, ExecutionReceipt, OperationExecutor};
use crate::{
    graph::{stable_hash, NodeRecord},
    CostEstimate, ExecutorKind, Operation, OperationKind,
};
use serde_json::{json, Value};
use std::time::Instant;

pub const CONFIRMATION_SCOPE: &str = "unique_declared_graph_name";
pub fn declared_graph_name(node: &NodeRecord) -> &str {
    node.properties
        .get("name")
        .or_else(|| node.properties.get("title"))
        .and_then(Value::as_str)
        .unwrap_or(&node.id)
}
pub struct DeclaredEntityVerifier;
impl OperationExecutor for DeclaredEntityVerifier {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::PredicateFilter
    }
    fn execute(&self, op: &Operation, ctx: &ExecutionContext) -> ExecutionReceipt {
        let started = Instant::now();
        let checked = (|| -> Result<Value, String> {
            let snapshot = ctx
                .snapshot
                .as_ref()
                .ok_or("confirmation requires a pinned graph snapshot")?;
            let learned: ExecutionReceipt =
                serde_json::from_value(op.input_key["source_receipt"].clone())
                    .map_err(|e| e.to_string())?;
            if !learned.verify_hash() || learned.executor_id.as_deref() != Some("entity_link") {
                return Err("confirmation requires an intact entity-link receipt".into());
            }
            let text = op.input_key["text"]
                .as_str()
                .ok_or("confirmation requires source text")?;
            let links = learned.output["links"]
                .as_array()
                .ok_or("entity receipt lacks links")?;
            let mut checks = Vec::new();
            for link in links {
                let span = link["start"]
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .zip(link["end"].as_u64().and_then(|v| usize::try_from(v).ok()));
                let id = link["node_id"].as_str();
                let mention = span.and_then(|(start, end)| {
                    if start < end {
                        text.get(start..end)
                    } else {
                        None
                    }
                });
                let matches = mention
                    .filter(|s| !s.is_empty())
                    .map(|name| {
                        snapshot
                            .nodes
                            .iter()
                            .filter(|node| !node.tombstone && declared_graph_name(node) == name)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let confirmed = matches.len() == 1 && id == Some(matches[0].id.as_str());
                checks.push(
                    json!({"start":link["start"],"end":link["end"],"node_id":link["node_id"],
                    "declared_name":mention,"status":if confirmed{"confirmed"}else{"unlabelled"}}),
                );
            }
            Ok(
                json!({"scope":CONFIRMATION_SCOPE,"source_receipt":learned.receipt_hash,
                "source_text_hash":stable_hash(text),"snapshot_hash":stable_hash(snapshot),
                "snapshot_version":snapshot.version,"checks":checks}),
            )
        })();
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate {
                quality: if checked.is_ok() { 1.0 } else { 0.0 },
                cpu_ms: started.elapsed().as_secs_f64() * 1000.0,
                latency_ms: started.elapsed().as_secs_f64() * 1000.0,
                ..Default::default()
            },
            checked.unwrap_or_else(|error| json!({"error":error})),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn declared_entity_requires_unique_literal_name_and_valid_span() {
        let mut snapshot = crate::graph::GraphSnapshot::default();
        snapshot.nodes.push(NodeRecord::new(
            "a",
            Vec::<String>::new(),
            json!({"name":"Alpha"}),
        ));
        let learned_op = Operation::new("link", OperationKind::PredicateFilter);
        let learned = ExecutionReceipt::finalize_learned(
            &learned_op,
            "entity_link",
            "fixture-v1",
            CostEstimate {
                quality: 1.0,
                ..Default::default()
            },
            json!({"links":[{"start":0,"end":5,"node_id":"a"},{"start":0,"end":50,"node_id":"a"}]}),
            1.0,
        );
        let mut op = Operation::new("entity-confirm:test", OperationKind::PredicateFilter);
        op.input_key = json!({"text":"Alpha","source_receipt":learned});
        let first = DeclaredEntityVerifier.execute(
            &op,
            &ExecutionContext {
                snapshot: Some(snapshot.clone()),
            },
        );
        assert!(first.verify_hash());
        assert_eq!(first.output["checks"][0]["status"], "confirmed");
        assert_eq!(first.output["checks"][1]["status"], "unlabelled");
        snapshot.nodes.push(NodeRecord::new(
            "b",
            Vec::<String>::new(),
            json!({"title":"Alpha"}),
        ));
        let ambiguous = DeclaredEntityVerifier.execute(
            &op,
            &ExecutionContext {
                snapshot: Some(snapshot),
            },
        );
        assert_eq!(ambiguous.output["checks"][0]["status"], "unlabelled");
        let mut forged = first;
        forged.output["checks"][0]["node_id"] = json!("b");
        assert!(!forged.verify_hash());
    }
}
