//! Deep result binding for operation inputs.
//!
//! A binding object has the exact wire shape
//! `{ "$from": "operation-id", "path": "/json/pointer" }`. During execution
//! the object is replaced by the referenced producer output (or the value at
//! the RFC 6901 JSON Pointer). Objects and arrays are walked recursively.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::executors::ExecutionReceipt;

/// A typed failure to resolve a binding against accumulated execution receipts.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum BindingError {
    UnknownProducer { operation_id: String },
    PathMissing { operation_id: String, path: String },
    ProducerFailed { operation_id: String },
}

impl fmt::Display for BindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownProducer { operation_id } => {
                write!(f, "binding producer '{operation_id}' has no receipt")
            }
            Self::PathMissing { operation_id, path } => write!(
                f,
                "binding path '{path}' is missing from producer '{operation_id}'"
            ),
            Self::ProducerFailed { operation_id } => {
                write!(f, "binding producer '{operation_id}' failed")
            }
        }
    }
}

impl std::error::Error for BindingError {}

pub(crate) fn binding_parts(value: &Value) -> Option<(&str, &str)> {
    let object = value.as_object()?;
    let operation_id = object.get("$from")?.as_str()?;
    let path = object.get("path").and_then(Value::as_str).unwrap_or("");
    Some((operation_id, path))
}

/// Collect every syntactically valid `$from` target found at any depth.
pub fn collect_binding_targets(input_key: &Value) -> BTreeSet<String> {
    fn visit(value: &Value, targets: &mut BTreeSet<String>) {
        if let Some((operation_id, _)) = binding_parts(value) {
            targets.insert(operation_id.to_string());
            return;
        }
        match value {
            Value::Array(values) => {
                for value in values {
                    visit(value, targets);
                }
            }
            Value::Object(values) => {
                for value in values.values() {
                    visit(value, targets);
                }
            }
            _ => {}
        }
    }

    let mut targets = BTreeSet::new();
    visit(input_key, &mut targets);
    targets
}

/// Rename binding producers in place, for a plan owner that canonicalizes
/// operation ids after the input was written. Ids absent from `mapping` and
/// objects that are not bindings are left unchanged.
pub fn remap_binding_targets(value: &mut Value, mapping: &BTreeMap<String, String>) {
    if let Some((operation_id, _)) = binding_parts(value) {
        if let Some(canonical) = mapping.get(operation_id) {
            value["$from"] = Value::String(canonical.clone());
        }
        return;
    }
    match value {
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| remap_binding_targets(value, mapping)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| remap_binding_targets(value, mapping)),
        _ => {}
    }
}

/// Resolve all binding objects in `input_key` against accumulated receipts.
pub fn resolve_bindings(
    input_key: &Value,
    receipts: &BTreeMap<String, ExecutionReceipt>,
) -> Result<Value, BindingError> {
    if let Some((operation_id, path)) = binding_parts(input_key) {
        return resolve_one(operation_id, path, receipts);
    }

    match input_key {
        Value::Array(values) => values
            .iter()
            .map(|value| resolve_bindings(value, receipts))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| {
                resolve_bindings(value, receipts).map(|resolved| (key.clone(), resolved))
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        _ => Ok(input_key.clone()),
    }
}

fn resolve_one(
    operation_id: &str,
    path: &str,
    receipts: &BTreeMap<String, ExecutionReceipt>,
) -> Result<Value, BindingError> {
    let receipt = receipts
        .get(operation_id)
        .ok_or_else(|| BindingError::UnknownProducer {
            operation_id: operation_id.to_string(),
        })?;
    if producer_failed(receipt) {
        return Err(BindingError::ProducerFailed {
            operation_id: operation_id.to_string(),
        });
    }
    if path.is_empty() {
        return Ok(receipt.output.clone());
    }
    receipt
        .output
        .pointer(path)
        .cloned()
        .ok_or_else(|| BindingError::PathMissing {
            operation_id: operation_id.to_string(),
            path: path.to_string(),
        })
}

/// A receipt is a failed producer when it carries a typed error, an executor
/// error payload, or a pre-dispatch refusal, regardless of numeric quality.
pub(crate) fn producer_failed(receipt: &ExecutionReceipt) -> bool {
    receipt.error.is_some()
        || receipt.output.get("error").is_some()
        || receipt.output.get("blocked").is_some()
        || receipt.output.get("budget_refused").is_some()
        || receipt.output.get("prompt_refused").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remapping_renames_every_nested_producer_and_leaves_the_rest() {
        let mapping = BTreeMap::from([("draft".to_string(), "op-7".to_string())]);
        let mut input = json!({
            "a": {"$from": "draft", "path": "/x"},
            "list": [{"$from": "draft"}, {"$from": "other"}, 3],
            "plain": {"from": "draft"},
        });
        remap_binding_targets(&mut input, &mapping);
        assert_eq!(
            input,
            json!({
                "a": {"$from": "op-7", "path": "/x"},
                "list": [{"$from": "op-7"}, {"$from": "other"}, 3],
                "plain": {"from": "draft"},
            })
        );
        assert_eq!(
            collect_binding_targets(&input),
            BTreeSet::from(["op-7".to_string(), "other".to_string()])
        );
    }
    use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};
    use proptest::prelude::*;
    use serde_json::json;

    fn receipt(id: &str, output: Value) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            &Operation::new(id, OperationKind::NeuralSynthesis),
            ExecutorKind::CheapModel,
            Some("fixture-model".to_string()),
            CostEstimate {
                quality: 1.0,
                ..CostEstimate::default()
            },
            output,
        )
    }

    #[test]
    fn resolves_nested_object_array_and_whole_output() {
        let receipts = BTreeMap::from([
            ("a".to_string(), receipt("a", json!({"rows": [1, 2, 3]}))),
            ("b".to_string(), receipt("b", json!(["whole", "value"]))),
        ]);
        let input = json!({
            "nested": {"rows": {"$from": "a", "path": "/rows"}},
            "array": [0, {"$from": "a", "path": "/rows/1"}],
            "whole": {"$from": "b", "path": ""}
        });

        assert_eq!(
            resolve_bindings(&input, &receipts).unwrap(),
            json!({
                "nested": {"rows": [1, 2, 3]},
                "array": [0, 2],
                "whole": ["whole", "value"]
            })
        );
        assert_eq!(
            collect_binding_targets(&input),
            BTreeSet::from(["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn failed_blocked_and_refused_producers_are_distinct_from_missing_paths() {
        let op = Operation::new("p", OperationKind::NeuralSynthesis);
        let failed = ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CheapModel,
            None,
            CostEstimate {
                quality: 0.9,
                ..CostEstimate::default()
            },
            json!({"error": "provider outage"}),
        );
        let blocked = ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CheapModel,
            None,
            CostEstimate::default(),
            json!({"blocked": {"reason": "quality"}}),
        );
        for producer in [failed, blocked] {
            let receipts = BTreeMap::from([("p".to_string(), producer)]);
            assert!(matches!(
                resolve_bindings(&json!({"$from": "p", "path": "/error"}), &receipts),
                Err(BindingError::ProducerFailed { operation_id }) if operation_id == "p"
            ));
        }
    }

    #[test]
    fn returns_each_binding_error_variant() {
        let receipts = BTreeMap::from([("ok".to_string(), receipt("ok", json!({"x": 1})))]);
        assert!(matches!(
            resolve_bindings(&json!({"$from": "ghost", "path": ""}), &receipts),
            Err(BindingError::UnknownProducer { operation_id }) if operation_id == "ghost"
        ));
        assert!(matches!(
            resolve_bindings(&json!({"$from": "ok", "path": "/missing"}), &receipts),
            Err(BindingError::PathMissing { operation_id, path })
                if operation_id == "ok" && path == "/missing"
        ));

        let mut failed = receipt("failed", json!({"error": "boom"}));
        failed.cost.quality = 0.0;
        let receipts = BTreeMap::from([("failed".to_string(), failed)]);
        assert!(matches!(
            resolve_bindings(&json!({"$from": "failed", "path": ""}), &receipts),
            Err(BindingError::ProducerFailed { operation_id }) if operation_id == "failed"
        ));
    }

    fn plain_json() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i32>().prop_map(|value| json!(value)),
            "[a-zA-Z0-9 _-]{0,24}".prop_map(Value::String),
        ];
        leaf.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
                prop::collection::btree_map("[a-z][a-z0-9_]{0,10}", inner, 0..8)
                    .prop_map(|values| Value::Object(values.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn resolution_is_noop_without_from(input in plain_json()) {
            prop_assert_eq!(resolve_bindings(&input, &BTreeMap::new()).unwrap(), input);
        }
    }
}
