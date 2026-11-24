//! Exact confirmation limited to unique, literal names declared by the graph.
//! This does not establish a general semantic relation between prose and an entity.
use super::{ExecutionContext, ExecutionReceipt, OperationExecutor};
use crate::{
    graph::{stable_hash, GraphSnapshot, NodeRecord},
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
        let checked = confirm(op, ctx);
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate {
                quality: if checked.is_ok() { 1.0 } else { 0.0 },
                latency_ms: started.elapsed().as_secs_f64() * 1000.0,
                ..Default::default()
            },
            checked.unwrap_or_else(|error| json!({"error":error})),
        )
        .with_unobserved_cpu()
    }
}
/// Re-checks each link an intact entity-link receipt makes against the pinned
/// snapshot.
fn confirm(op: &Operation, ctx: &ExecutionContext) -> Result<Value, String> {
    let snapshot = ctx
        .snapshot
        .as_ref()
        .ok_or("confirmation requires a pinned graph snapshot")?;
    let learned: ExecutionReceipt = serde_json::from_value(op.input_key["source_receipt"].clone())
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
    let checks = links
        .iter()
        .map(|link| check_link(link, text, snapshot))
        .collect::<Vec<_>>();
    Ok(
        json!({"scope":CONFIRMATION_SCOPE,"source_receipt":learned.receipt_hash,
        "source_text_hash":stable_hash(text),"snapshot_hash":stable_hash(snapshot),
        "snapshot_version":snapshot.version,"checks":checks}),
    )
}

/// A link is confirmed only when its forward span names exactly one live node
/// and that node is the one it links.
fn check_link(link: &Value, text: &str, snapshot: &GraphSnapshot) -> Value {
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
    json!({"start":link["start"],"end":link["end"],"node_id":link["node_id"],
    "declared_name":mention,"status":if confirmed{"confirmed"}else{"unlabelled"}})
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

    fn link_receipt(executor_id: &str, output: Value) -> ExecutionReceipt {
        ExecutionReceipt::finalize_learned(
            &Operation::new("link", OperationKind::PredicateFilter),
            executor_id,
            "fixture-v1",
            CostEstimate {
                quality: 1.0,
                ..Default::default()
            },
            output,
            1.0,
        )
    }

    fn confirm_with(
        input: Value,
        snapshot: Option<crate::graph::GraphSnapshot>,
    ) -> ExecutionReceipt {
        let mut op = Operation::new("entity-confirm:test", OperationKind::PredicateFilter);
        op.input_key = input;
        DeclaredEntityVerifier.execute(&op, &ExecutionContext { snapshot })
    }

    #[test]
    fn confirmation_refuses_what_it_cannot_check() {
        let links = json!({"links":[{"start":0,"end":5,"node_id":"a"}]});
        let intact = link_receipt("entity_link", links.clone());
        let mut tampered = intact.clone();
        tampered.output["links"][0]["node_id"] = json!("b");
        let cases = [
            (
                json!({"text":"Alpha","source_receipt":intact}),
                None,
                "confirmation requires a pinned graph snapshot",
            ),
            (
                json!({"text":"Alpha","source_receipt":tampered}),
                Some(crate::graph::GraphSnapshot::default()),
                "confirmation requires an intact entity-link receipt",
            ),
            (
                json!({"text":"Alpha","source_receipt":link_receipt("other_linker", links)}),
                Some(crate::graph::GraphSnapshot::default()),
                "confirmation requires an intact entity-link receipt",
            ),
            (
                json!({"source_receipt":intact}),
                Some(crate::graph::GraphSnapshot::default()),
                "confirmation requires source text",
            ),
            (
                json!({"text":"Alpha","source_receipt":link_receipt("entity_link", json!({}))}),
                Some(crate::graph::GraphSnapshot::default()),
                "entity receipt lacks links",
            ),
        ];
        for (input, snapshot, reason) in cases {
            let receipt = confirm_with(input, snapshot);
            assert_eq!(receipt.output, json!({"error": reason}));
            assert_eq!(receipt.cost.quality, 0.0);
            assert!(receipt.verify_hash());
        }
        let malformed = confirm_with(
            json!({"text":"Alpha","source_receipt":"not a receipt"}),
            Some(crate::graph::GraphSnapshot::default()),
        );
        assert!(malformed.output["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()));
        assert_eq!(malformed.cost.quality, 0.0);
    }

    #[test]
    fn a_confirmed_link_needs_a_forward_span_a_live_node_and_its_own_id() {
        let mut snapshot = crate::graph::GraphSnapshot::default();
        snapshot.nodes.push(NodeRecord::new(
            "a",
            Vec::<String>::new(),
            json!({"name":"Alpha"}),
        ));
        let mut gone = NodeRecord::new("g", Vec::<String>::new(), json!({"name":"Gamma"}));
        gone.tombstone = true;
        snapshot.nodes.push(gone);
        snapshot
            .nodes
            .push(NodeRecord::new("Beta", Vec::<String>::new(), json!({})));
        let learned = link_receipt(
            "entity_link",
            json!({"links":[
                {"start":0,"end":5,"node_id":"a"},
                {"start":0,"end":5,"node_id":"other"},
                {"start":5,"end":5,"node_id":"a"},
                {"start":5,"end":0,"node_id":"a"},
                {"start":6,"end":11,"node_id":"g"},
                {"start":12,"end":16,"node_id":"Beta"},
                {"start":"0","end":5,"node_id":"a"},
                {"start":0,"end":5}
            ]}),
        );
        let receipt = confirm_with(
            json!({"text":"Alpha Gamma Beta","source_receipt":learned}),
            Some(snapshot.clone()),
        );
        assert_eq!(receipt.cost.quality, 1.0, "{}", receipt.output);
        let statuses = receipt.output["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|check| check["status"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [
                "confirmed",
                "unlabelled",
                "unlabelled",
                "unlabelled",
                "unlabelled",
                "confirmed",
                "unlabelled",
                "unlabelled"
            ]
        );
        let checks = &receipt.output["checks"];
        assert_eq!(checks[0]["declared_name"], "Alpha");
        assert_eq!(checks[2]["declared_name"], Value::Null);
        assert_eq!(checks[3]["declared_name"], Value::Null);
        assert_eq!(checks[4]["declared_name"], "Gamma");
        assert_eq!(checks[7]["node_id"], Value::Null);
        assert_eq!(
            checks[0],
            json!({"start":0,"end":5,"node_id":"a","declared_name":"Alpha","status":"confirmed"})
        );
        assert_eq!(receipt.output["scope"], CONFIRMATION_SCOPE);
        assert_eq!(receipt.output["source_receipt"], learned.receipt_hash);
        assert_eq!(
            receipt.output["source_text_hash"],
            stable_hash("Alpha Gamma Beta")
        );
        assert_eq!(receipt.output["snapshot_hash"], stable_hash(&snapshot));
        assert_eq!(receipt.output["snapshot_version"], snapshot.version);
    }
}
