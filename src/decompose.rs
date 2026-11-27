//! Operation extraction layer: the planner as a tool.
//!
//! Standalone adoption dies at "who writes the operation list?" This module is
//! the answer: an LLM emits a JSON operation DAG, [`validate_operation_dag`]
//! turns it into typed [`Operation`]s (rejecting unknown kinds, dependency
//! cycles, and out-of-range quality floors), and [`decompose_and_plan`] validates
//! then plans in one call. The model that would have done the symbolic work
//! inline instead describes it; the planner routes it; the exact engine computes
//! it.
//!
//! The wire contract (JSON Schema, worked examples, and this prompt) lives in
//! `spec/decompose-contract.md`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;

use crate::binding::collect_binding_targets;
use crate::{OffloadPlan, Operation, OperationKind, OperationPlanner, PlannerConfig};

// The prompt is assembled with `concat!` from literal fragments so each kind's
// guidance has one home, shared by this published prompt and by the focused
// formulation prompt that carries only the kinds a task selected.
macro_rules! prompt_fragment {
    (header) => {
        r#"You are an operation planner for a compute-offload engine. Given a task, emit
a JSON object describing the work as a DAG of operations, so a router can send
each operation to its cheapest sufficient executor (an exact CPU engine, a cache,
a cheap model, or an expensive model) instead of doing everything in one large
model call.

Emit ONLY a JSON object of this shape, with no prose:

{
  "operations": [
    {
      "operation_id": "unique-stable-id",
      "kind": "<one of the kinds below>",
      "description": "short human description",
      "input_key": { "any": "json or a result binding the executor needs" },
      "estimated_rows": 100,
      "selectivity": 0.1,
      "quality_floor": 0.7,
      "fusion_key": "optional-batch-key",
      "dependencies": ["other-operation-id"]
    }
  ]
}

Kinds:
"#
    };
    (predicate_filter) => {
        r#"- predicate_filter: a cheap boolean filter over rows. Put it before expensive
  work so the expensive step runs on pruned input. Set selectivity in [0,1].
"#
    };
    (datalog_derivation) => {
        r#"- datalog_derivation: exact logical derivation. Existing reachability uses
  input_key.edges. Fixed substrate rules use input_key.rule_id and facts;
  other programs use input_key.rules (egglog relational text) and relations
  (a map of relation names to scalar tuples). Never mix these input modes.
"#
    };
    (probabilistic_reliability) => {
        r#"- probabilistic_reliability: Beta-Bernoulli reliability from corroborations and
  contradictions.
"#
    };
    (constraint_check) => {
        r#"- constraint_check: an exact SMT consistency, entailment, or counterexample
  check. Use input_key as either [{"claim_id":"...","formula":"..."}] or an
  SMT-LIB2 script string. An object wrapper with `claims` or `script` is also
  accepted when a per-operation `solver` override is needed. That override may
  choose only the host-discovered `z3` or `cvc5` backend and may lower the time
  limit or pin the seed; executable paths and process arguments are forbidden.
  User set-option and query commands are forbidden because the executor owns
  limits and the solver dialogue.
"#
    };
    (constraint_optimize) => {
        r#"- constraint_optimize: discrete optimization. input_key must select one typed
  template: pack, schedule, assign, or temporal. Temporal requires the Aries
  profile and takes tasks, agents with availability windows, a finite relative
  horizon, and optional shared resource capacities. For pack use
  {"template":"pack","budget":u64,"items":[{"id":"...","cost":u64,
  "value_scaled":u64,"pinned":bool,"excludes":["..."]}]}.
"#
    };
    (equality_rewrite) => {
        r#"- equality_rewrite: simplify x + 0 over pure signed-integer expressions. Use
  input_key with profile "i64_add_zero_v1", expression ({"integer":"7"} for a
  decimal literal or {"add":[left,right]} for addition), and max_iterations
  from 1 to 16. This proposes an equivalent expression; it does not evaluate
  sums or rewrite query plans.
"#
    };
    (unary_synthesis) => {
        r#"- unary_synthesis: synthesize one closed term from a declared finite grammar
  that equals a reference function at every integer of a closed interval. Use
  input_key with profile "cvc5_unary_integer_v1", specification
  {"scale":"<decimal>","offset":"<decimal>"}, canonical decimal string bounds
  lower and upper with lower <= upper, grammar as a subset of
  ["input","negate","increment","decrement","zero","one"], an optional
  search_timeout_ms in 1..=30000, and an optional expected_backend_identity
  pin. The host attests the cvc5 executable, its deployment digest and the
  interpretation digest outside the operation; an operation can never name a
  binary, arguments, or either revision. Without that attestation the receipt
  status is unavailable, and no model or cached value answers it.
"#
    };
    (graph) => {
        r#"- graph_page_rank, graph_community, graph_shortest_path: exact graph algorithms.
"#
    };
    (verification_check) => {
        r#"- verification_check: verify claims against a graph of facts.
"#
    };
    (code_synthesis_surrogate) => {
        r#"- code_synthesis_surrogate: reuse of a cached code-synthesis result.
"#
    };
    (code_exec) => {
        r#"- code_exec: host-sandboxed code execution.
"#
    };
    (neural_synthesis) => {
        r#"- neural_synthesis: work that genuinely needs a language model. Set quality_floor
  to the minimum acceptable quality in [0,1]. Give operations that can batch the
  same fusion_key as a proposal; this does not combine model invocations.
"#
    };
    (rules) => {
        r#"
Rules:
- Every operation_id must be unique and non-empty.
- dependencies must reference operation_ids that exist in this DAG.
- A prior result may be bound anywhere inside input_key as
  {"$from":"producer-operation-id","path":"/rfc6901/json/pointer"}.
  Use an empty path to bind the producer's entire output. Every binding derives
  a dependency edge, so repeating that edge in dependencies is optional.
- The DAG must be acyclic.
- quality_floor, when present, must be in [0,1].
Prefer exact kinds over neural_synthesis whenever the work is symbolic."#
    };
}

/// System prompt instructing a model to emit a conforming operation DAG. The
/// host appends the natural-language task and expects JSON back.
pub const DECOMPOSE_SYSTEM_PROMPT: &str = concat!(
    prompt_fragment!(header),
    prompt_fragment!(predicate_filter),
    prompt_fragment!(datalog_derivation),
    prompt_fragment!(probabilistic_reliability),
    prompt_fragment!(constraint_check),
    prompt_fragment!(constraint_optimize),
    prompt_fragment!(equality_rewrite),
    prompt_fragment!(unary_synthesis),
    prompt_fragment!(graph),
    prompt_fragment!(verification_check),
    prompt_fragment!(code_synthesis_surrogate),
    prompt_fragment!(code_exec),
    prompt_fragment!(neural_synthesis),
    prompt_fragment!(rules),
);

/// The binding, identity and acyclicity rules every emitted DAG obeys.
pub const DECOMPOSE_RULES: &str = prompt_fragment!(rules);

/// One kind's guidance line(s) as they appear in [`DECOMPOSE_SYSTEM_PROMPT`],
/// or, for a kind the published prompt does not list, the guidance the focused
/// formulation prompt carries for it.
pub fn kind_guidance(kind: &OperationKind) -> &'static str {
    match kind {
        OperationKind::PredicateFilter => prompt_fragment!(predicate_filter),
        OperationKind::DatalogDerivation => prompt_fragment!(datalog_derivation),
        OperationKind::ProbabilisticReliability => prompt_fragment!(probabilistic_reliability),
        OperationKind::ConstraintCheck => prompt_fragment!(constraint_check),
        OperationKind::ConstraintOptimize => prompt_fragment!(constraint_optimize),
        OperationKind::EqualityRewrite => prompt_fragment!(equality_rewrite),
        OperationKind::UnarySynthesis => prompt_fragment!(unary_synthesis),
        OperationKind::GraphPageRank
        | OperationKind::GraphCommunity
        | OperationKind::GraphShortestPath => prompt_fragment!(graph),
        OperationKind::VerificationCheck => prompt_fragment!(verification_check),
        OperationKind::CodeSynthesisSurrogate => prompt_fragment!(code_synthesis_surrogate),
        OperationKind::CodeExec => prompt_fragment!(code_exec),
        OperationKind::NeuralSynthesis => prompt_fragment!(neural_synthesis),
        OperationKind::SetIntersection => {
            "- set_intersection: the exact common members of two explicit ID sets. Use\n  input_key {\"left\":[\"id\",...],\"right\":[\"id\",...]}; IDs must be non-empty.\n"
        }
        OperationKind::NumericCalculation => {
            r#"- numeric_calculation: exact binary rational arithmetic and unit conversion.
  Use input_key with profile "rational_si_units_v1", operation "add",
  "subtract", "multiply", or "divide", representation {"kind":"exact"},
  and lhs/rhs {"state":"value","value":"rational text","unit":{"m":1}}.
  An optional output_unit specifies the report unit.
"#
        }
        OperationKind::AdamicAdar => {
            "- adamic_adar: the exact Adamic-Adar link score of two explicit neighbor sets.\n  Use input_key {\"left\":[...],\"right\":[...],\"degrees\":{\"id\":u64}}, with an\n  observed degree of at least 2 for every common neighbor.\n"
        }
        OperationKind::ContextQuery => {
            "- context_query: a host-owned query over the agent's context store. Use the\n  host's declared input_key shape.\n"
        }
        OperationKind::ContextRecall => {
            "- context_recall: host-owned recall from the agent's memory. Use the host's\n  declared input_key shape.\n"
        }
    }
}

/// A typed rejection from [`validate_operation_dag`]. Serializable so it rides a
/// receipt or an API response as a diagnostic.
#[derive(Clone, Debug, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum DecomposeError {
    #[error("emission must be a JSON object")]
    NotAnObject,
    #[error("emission is missing the 'operations' field")]
    MissingOperations,
    #[error("'operations' must be an array")]
    OperationsNotArray,
    #[error("'operations' must not be empty")]
    EmptyOperations,
    #[error("operation {index} is invalid: {reason}")]
    InvalidOperation { index: usize, reason: String },
    #[error("operation {index} is missing a non-empty operation_id")]
    MissingOperationId { index: usize },
    #[error("operation {index} has unknown kind '{kind}'")]
    UnknownKind { index: usize, kind: String },
    #[error("operation '{operation_id}' has quality_floor {floor} outside [0,1]")]
    QualityFloorOutOfRange { operation_id: String, floor: f64 },
    #[error("duplicate operation_id '{operation_id}'")]
    DuplicateOperationId { operation_id: String },
    #[error("operation '{operation_id}' depends on unknown '{dependency}'")]
    UnknownDependency {
        operation_id: String,
        dependency: String,
    },
    #[error("operation '{operation_id}' has invalid binding at '{pointer}': {reason}")]
    InvalidBinding {
        operation_id: String,
        pointer: String,
        reason: String,
    },
    #[error("operation '{operation_id}' binds from unknown '{target}'")]
    UnknownBindingTarget {
        operation_id: String,
        target: String,
    },
    #[error("dependency cycle involving {}", .involved.join(", "))]
    DependencyCycle { involved: Vec<String> },
}

/// Validate an LLM-emitted operation DAG into typed [`Operation`]s.
///
/// Rejects: non-object emissions, missing/empty operations, missing or empty
/// operation_ids, unknown kinds, quality floors outside `[0,1]`, duplicate ids,
/// dependencies on ids that do not exist, and dependency cycles. A DAG that
/// validates is guaranteed to topologically order in the planner without the
/// reorder fallback firing.
pub fn validate_operation_dag(value: &Value) -> Result<Vec<Operation>, DecomposeError> {
    let array = operation_array(value)?;
    let mut operations = Vec::with_capacity(array.len());
    let mut ids = BTreeSet::new();
    for (index, raw) in array.iter().enumerate() {
        let (operation_id, operation) = validate_operation(index, raw)?;
        if !ids.insert(operation_id.clone()) {
            return Err(DecomposeError::DuplicateOperationId { operation_id });
        }
        operations.push(operation);
    }
    check_dependencies(&operations, &ids)?;
    for operation in &mut operations {
        derive_binding_dependencies(operation, &ids)?;
    }
    detect_cycle(&operations)?;
    Ok(operations)
}

fn operation_array(value: &Value) -> Result<&Vec<Value>, DecomposeError> {
    let object = value.as_object().ok_or(DecomposeError::NotAnObject)?;
    let array = object
        .get("operations")
        .ok_or(DecomposeError::MissingOperations)?
        .as_array()
        .ok_or(DecomposeError::OperationsNotArray)?;
    if array.is_empty() {
        return Err(DecomposeError::EmptyOperations);
    }
    Ok(array)
}

/// Validate one emitted operation, returning its trimmed id and typed form.
fn validate_operation(index: usize, raw: &Value) -> Result<(String, Operation), DecomposeError> {
    let op_object = raw
        .as_object()
        .ok_or_else(|| DecomposeError::InvalidOperation {
            index,
            reason: "operation must be an object".to_string(),
        })?;
    check_kind(index, op_object)?;
    let operation_id = op_object
        .get("operation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or(DecomposeError::MissingOperationId { index })?
        .to_string();
    check_quality_floor(op_object, &operation_id)?;
    let mut operation: Operation =
        serde_json::from_value(raw.clone()).map_err(|e| DecomposeError::InvalidOperation {
            index,
            reason: e.to_string(),
        })?;
    // Lookups and duplicate detection use the trimmed id, so the operation
    // carries the same one.
    operation.operation_id.clone_from(&operation_id);
    validate_binding_shapes(&operation.input_key, "").map_err(|(pointer, reason)| {
        DecomposeError::InvalidBinding {
            operation_id: operation_id.clone(),
            pointer,
            reason,
        }
    })?;
    Ok((operation_id, operation))
}

fn check_kind(
    index: usize,
    op_object: &serde_json::Map<String, Value>,
) -> Result<(), DecomposeError> {
    let kind_str = op_object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| DecomposeError::InvalidOperation {
            index,
            reason: "missing string field 'kind'".to_string(),
        })?;
    // The enum's own serde is the single source of truth for valid kinds.
    if serde_json::from_value::<OperationKind>(Value::String(kind_str.to_string())).is_err() {
        return Err(DecomposeError::UnknownKind {
            index,
            kind: kind_str.to_string(),
        });
    }
    Ok(())
}

fn check_quality_floor(
    op_object: &serde_json::Map<String, Value>,
    operation_id: &str,
) -> Result<(), DecomposeError> {
    match op_object.get("quality_floor").and_then(Value::as_f64) {
        Some(floor) if !(0.0..=1.0).contains(&floor) => {
            Err(DecomposeError::QualityFloorOutOfRange {
                operation_id: operation_id.to_string(),
                floor,
            })
        }
        _ => Ok(()),
    }
}

fn check_dependencies(
    operations: &[Operation],
    ids: &BTreeSet<String>,
) -> Result<(), DecomposeError> {
    for operation in operations {
        if let Some(dependency) = operation
            .dependencies
            .iter()
            .find(|dependency| !ids.contains(*dependency))
        {
            return Err(DecomposeError::UnknownDependency {
                operation_id: operation.operation_id.clone(),
                dependency: dependency.clone(),
            });
        }
    }
    Ok(())
}

/// Every binding derives a dependency edge; the result is sorted and unique.
fn derive_binding_dependencies(
    operation: &mut Operation,
    ids: &BTreeSet<String>,
) -> Result<(), DecomposeError> {
    let mut dependencies: BTreeSet<String> = operation.dependencies.iter().cloned().collect();
    for target in collect_binding_targets(&operation.input_key) {
        if !ids.contains(&target) {
            return Err(DecomposeError::UnknownBindingTarget {
                operation_id: operation.operation_id.clone(),
                target,
            });
        }
        dependencies.insert(target);
    }
    operation.dependencies = dependencies.into_iter().collect();
    Ok(())
}

fn escape_pointer_segment(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

pub(crate) fn validate_binding_shapes(
    value: &Value,
    pointer: &str,
) -> Result<(), (String, String)> {
    match value {
        Value::Object(object) if object.contains_key("$from") => {
            validate_binding(object).map_err(|reason| (pointer.to_string(), reason.to_string()))
        }
        Value::Object(object) => object.iter().try_for_each(|(key, child)| {
            validate_binding_shapes(child, &format!("{pointer}/{}", escape_pointer_segment(key)))
        }),
        Value::Array(array) => array.iter().enumerate().try_for_each(|(index, child)| {
            validate_binding_shapes(child, &format!("{pointer}/{index}"))
        }),
        _ => Ok(()),
    }
}

/// A binding object's own shape, or why it is not one.
fn validate_binding(object: &serde_json::Map<String, Value>) -> Result<(), &'static str> {
    if object.len() != 2 || !object.contains_key("path") {
        return Err("binding objects must contain exactly '$from' and 'path'");
    }
    if object
        .get("$from")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .is_none()
    {
        return Err("'$from' must be a non-empty string");
    }
    let Some(path) = object.get("path").and_then(Value::as_str) else {
        return Err("'path' must be a string containing an RFC 6901 JSON Pointer");
    };
    if !path.is_empty() && !path.starts_with('/') {
        return Err("non-empty binding paths must start with '/' per RFC 6901");
    }
    Ok(())
}

/// Each operation's count of dependency edges, and each dependency's dependents.
type DependencyGraph<'a> = (BTreeMap<&'a str, usize>, BTreeMap<&'a str, Vec<&'a str>>);

fn dependency_graph(operations: &[Operation]) -> DependencyGraph<'_> {
    let mut indegree: BTreeMap<&str, usize> = operations
        .iter()
        .map(|op| (op.operation_id.as_str(), 0usize))
        .collect();
    let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for op in operations {
        for dependency in &op.dependencies {
            successors
                .entry(dependency.as_str())
                .or_default()
                .push(op.operation_id.as_str());
            if let Some(degree) = indegree.get_mut(op.operation_id.as_str()) {
                *degree += 1;
            }
        }
    }
    (indegree, successors)
}

/// Kahn topological pass used only for cycle detection.
fn detect_cycle(operations: &[Operation]) -> Result<(), DecomposeError> {
    let (mut indegree, successors) = dependency_graph(operations);
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter(|(_, &degree)| degree == 0)
        .map(|(&id, _)| id)
        .collect();
    let mut visited = 0usize;
    while let Some(node) = ready.pop() {
        visited += 1;
        if let Some(succs) = successors.get(node) {
            for &successor in succs {
                if let Some(degree) = indegree.get_mut(successor) {
                    *degree -= 1;
                    if *degree == 0 {
                        ready.push(successor);
                    }
                }
            }
        }
    }

    if visited != operations.len() {
        let involved: Vec<String> = indegree
            .iter()
            .filter(|(_, &degree)| degree > 0)
            .map(|(&id, _)| id.to_string())
            .collect();
        return Err(DecomposeError::DependencyCycle { involved });
    }
    Ok(())
}

/// The result of validating and planning a raw LLM emission: a plan on success,
/// a rejection diagnostic on failure. Exactly one is present.
#[derive(Clone, Debug, Serialize)]
pub struct DecomposeAndPlan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<OffloadPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejection: Option<DecomposeError>,
}

/// Validate a raw LLM emission, then plan the remaining DAG. Returns the plan
/// plus rejection diagnostics.
pub fn decompose_and_plan(value: &Value, graph_version: u64) -> DecomposeAndPlan {
    match validate_operation_dag(value) {
        Ok(operations) => {
            let plan = OperationPlanner::new(PlannerConfig {
                graph_version,
                ..PlannerConfig::default()
            })
            .plan(operations);
            DecomposeAndPlan {
                plan: Some(plan),
                rejection: None,
            }
        }
        Err(error) => DecomposeAndPlan {
            plan: None,
            rejection: Some(error),
        },
    }
}

/// One documented example emission, keyed to a cost-test bucket. The same eleven
/// examples appear in `spec/decompose-contract.md`.
pub struct WorkedExample {
    pub name: &'static str,
    pub bucket: u8,
    pub emission: Value,
}

/// The eleven worked examples spanning the three cost-test buckets. Bucket 1 is
/// pure symbolic (exact CPU answer), bucket 2 is the model-only control (offload
/// cannot help), bucket 3 is mixed (the full pushdown-plus-offload win).
pub fn worked_examples() -> Vec<WorkedExample> {
    use serde_json::json;
    vec![
        WorkedExample {
            name: "b1_pagerank",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "rank", "kind": "graph_page_rank",
                  "description": "rank nodes by centrality", "estimated_rows": 500 }
            ]}),
        },
        WorkedExample {
            name: "b1_transitive_closure",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "reach", "kind": "datalog_derivation",
                  "description": "derive reachability",
                  "input_key": { "edges": [["a", "b"], ["b", "c"]] } }
            ]}),
        },
        WorkedExample {
            name: "b1_reliability",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "rel", "kind": "probabilistic_reliability",
                  "description": "source reliability posterior",
                  "input_key": { "corroborations": 8, "contradictions": 2 } }
            ]}),
        },
        WorkedExample {
            name: "b1_predicate_only",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "flt", "kind": "predicate_filter",
                  "description": "keep rows above threshold", "estimated_rows": 1000,
                  "selectivity": 0.05,
                  "input_key": { "rows": [1, 2, 3], "predicate": { "op": ">", "value": 1 } } }
            ]}),
        },
        WorkedExample {
            name: "b1_constraint_consistency",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "consistent", "kind": "constraint_check",
                  "description": "check named assertions for consistency",
                  "input_key": [
                    { "claim_id": "positive-budget", "formula": "(>= 8 0)" },
                    { "claim_id": "within-cap", "formula": "(<= 8 12)" }
                  ] }
            ]}),
        },
        WorkedExample {
            name: "b1_constraint_entailment",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "entailed", "kind": "constraint_check",
                  "description": "prove x is positive by refuting its negation",
                  "input_key": "(set-logic QF_LIA) (declare-const x Int) (assert (> x 4)) (assert (not (> x 0)))" }
            ]}),
        },
        WorkedExample {
            name: "b1_capsule_pack",
            bucket: 1,
            emission: json!({ "operations": [
                { "operation_id": "pack", "kind": "constraint_optimize",
                  "description": "select the highest-value capsules under budget",
                  "input_key": { "template": "pack", "budget": 8, "items": [
                    { "id": "grounding", "cost": 5, "value_scaled": 9000, "pinned": false, "excludes": [] },
                    { "id": "history", "cost": 3, "value_scaled": 4000, "pinned": false, "excludes": [] }
                  ] } }
            ]}),
        },
        WorkedExample {
            name: "b2_control_single_synthesis",
            bucket: 2,
            emission: json!({ "operations": [
                { "operation_id": "write", "kind": "neural_synthesis",
                  "description": "summarize the finding", "quality_floor": 0.8,
                  "estimated_rows": 1 }
            ]}),
        },
        WorkedExample {
            name: "b2_control_fused_synthesis",
            bucket: 2,
            emission: json!({ "operations": [
                { "operation_id": "classify_a", "kind": "neural_synthesis",
                  "description": "classify item A", "quality_floor": 0.7,
                  "fusion_key": "classify" },
                { "operation_id": "classify_b", "kind": "neural_synthesis",
                  "description": "classify item B", "quality_floor": 0.7,
                  "fusion_key": "classify" }
            ]}),
        },
        WorkedExample {
            name: "b3_pushdown_then_synthesis",
            bucket: 3,
            emission: json!({ "operations": [
                { "operation_id": "flt", "kind": "predicate_filter",
                  "description": "prune to relevant rows", "estimated_rows": 1000,
                  "selectivity": 0.1,
                  "input_key": { "rows": [1, 2, 3],
                    "predicate": { "op": ">", "value": 1 } } },
                { "operation_id": "synth", "kind": "neural_synthesis",
                  "description": "synthesize over the pruned set", "quality_floor": 0.7,
                  "estimated_rows": 1000,
                  "input_key": { "rows": { "$from": "flt", "path": "/kept" } } }
            ]}),
        },
        WorkedExample {
            name: "b3_full_stack",
            bucket: 3,
            emission: json!({ "operations": [
                { "operation_id": "flt", "kind": "predicate_filter",
                  "description": "prune candidates", "estimated_rows": 800, "selectivity": 0.2 },
                { "operation_id": "rank", "kind": "graph_page_rank",
                  "description": "rank the pruned candidates", "dependencies": ["flt"] },
                { "operation_id": "verify", "kind": "verification_check",
                  "description": "verify claims against the graph", "dependencies": ["rank"],
                  "input_key": { "checks": [] } },
                { "operation_id": "synth", "kind": "neural_synthesis",
                  "description": "write the grounded answer", "quality_floor": 0.75,
                  "dependencies": ["verify"] }
            ]}),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The wire prompt is a published contract: assembling it from the per-kind
    /// guidance must not change one byte of what a decomposer receives.
    #[test]
    fn every_listed_kind_draws_its_guidance_from_the_published_prompt() {
        for kind in [
            OperationKind::PredicateFilter,
            OperationKind::DatalogDerivation,
            OperationKind::ConstraintOptimize,
            OperationKind::GraphShortestPath,
            OperationKind::NeuralSynthesis,
        ] {
            assert!(
                DECOMPOSE_SYSTEM_PROMPT.contains(kind_guidance(&kind)),
                "{kind:?}"
            );
        }
        assert!(DECOMPOSE_SYSTEM_PROMPT.ends_with(DECOMPOSE_RULES));
        assert!(!DECOMPOSE_SYSTEM_PROMPT.contains("set_intersection"));
        assert!(kind_guidance(&OperationKind::SetIntersection).starts_with("- set_intersection:"));
    }

    #[test]
    fn the_assembled_prompt_is_byte_identical_to_the_published_one() {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(DECOMPOSE_SYSTEM_PROMPT.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "2bb60f24fcba328a7b88b6e89520c2997ba228be74f9661b271a9c9b1fa909ed"
        );
        assert_eq!(DECOMPOSE_SYSTEM_PROMPT.len(), 4555);
    }

    #[test]
    fn every_worked_example_validates_and_plans() {
        for example in worked_examples() {
            let operations = validate_operation_dag(&example.emission)
                .unwrap_or_else(|e| panic!("example {} failed to validate: {e}", example.name));
            assert!(
                !operations.is_empty(),
                "example {} produced no operations",
                example.name
            );
            let outcome = decompose_and_plan(&example.emission, 1);
            assert!(
                outcome.plan.is_some() && outcome.rejection.is_none(),
                "example {} did not plan",
                example.name
            );
            assert!((1..=3).contains(&example.bucket));
        }
    }

    #[test]
    fn malformed_cycle_is_rejected() {
        let emission = json!({ "operations": [
            { "operation_id": "a", "kind": "predicate_filter", "dependencies": ["b"] },
            { "operation_id": "b", "kind": "predicate_filter", "dependencies": ["a"] }
        ]});
        let error = validate_operation_dag(&emission).unwrap_err();
        assert!(matches!(error, DecomposeError::DependencyCycle { .. }));
    }

    #[test]
    fn malformed_unknown_kind_is_rejected() {
        let emission = json!({ "operations": [
            { "operation_id": "x", "kind": "quantum_entanglement" }
        ]});
        let error = validate_operation_dag(&emission).unwrap_err();
        assert!(matches!(
            error,
            DecomposeError::UnknownKind { kind, .. } if kind == "quantum_entanglement"
        ));
    }

    #[test]
    fn malformed_quality_floor_is_rejected() {
        let emission = json!({ "operations": [
            { "operation_id": "x", "kind": "neural_synthesis", "quality_floor": 1.5 }
        ]});
        let error = validate_operation_dag(&emission).unwrap_err();
        assert!(matches!(
            error,
            DecomposeError::QualityFloorOutOfRange { floor, .. } if floor == 1.5
        ));
    }

    #[test]
    fn unknown_dependency_and_missing_id_are_rejected() {
        let missing_id = json!({ "operations": [{ "kind": "predicate_filter" }] });
        assert!(matches!(
            validate_operation_dag(&missing_id).unwrap_err(),
            DecomposeError::MissingOperationId { .. }
        ));

        let dangling = json!({ "operations": [
            { "operation_id": "a", "kind": "predicate_filter", "dependencies": ["ghost"] }
        ]});
        assert!(matches!(
            validate_operation_dag(&dangling).unwrap_err(),
            DecomposeError::UnknownDependency { dependency, .. } if dependency == "ghost"
        ));
    }

    #[test]
    fn binding_derives_and_deduplicates_dependency_edge() {
        let emission = json!({"operations": [
            {"operation_id": "source", "kind": "predicate_filter"},
            {"operation_id": "sink", "kind": "neural_synthesis",
             "dependencies": ["source"],
             "input_key": {"nested": [{"$from": "source", "path": "/kept"}]}}
        ]});
        let operations = validate_operation_dag(&emission).unwrap();
        assert_eq!(operations[1].dependencies, ["source"]);

        let implicit = json!({"operations": [
            {"operation_id": "source", "kind": "predicate_filter"},
            {"operation_id": "sink", "kind": "neural_synthesis",
             "input_key": {"$from": "source", "path": ""}}
        ]});
        let operations = validate_operation_dag(&implicit).unwrap();
        assert_eq!(operations[1].dependencies, ["source"]);
    }

    #[test]
    fn malformed_and_unknown_bindings_are_typed_rejections() {
        let malformed = json!({"operations": [
            {"operation_id": "sink", "kind": "neural_synthesis",
             "input_key": {"$from": 42, "path": ""}}
        ]});
        assert!(matches!(
            validate_operation_dag(&malformed).unwrap_err(),
            DecomposeError::InvalidBinding { operation_id, .. } if operation_id == "sink"
        ));

        let invalid_pointer = json!({"operations": [
            {"operation_id": "source", "kind": "predicate_filter"},
            {"operation_id": "sink", "kind": "neural_synthesis",
             "input_key": {"$from": "source", "path": "kept"}}
        ]});
        assert!(matches!(
            validate_operation_dag(&invalid_pointer).unwrap_err(),
            DecomposeError::InvalidBinding { operation_id, .. } if operation_id == "sink"
        ));

        let unknown = json!({"operations": [
            {"operation_id": "sink", "kind": "neural_synthesis",
             "input_key": {"$from": "ghost", "path": ""}}
        ]});
        assert!(matches!(
            validate_operation_dag(&unknown).unwrap_err(),
            DecomposeError::UnknownBindingTarget { operation_id, target }
                if operation_id == "sink" && target == "ghost"
        ));
    }

    #[test]
    fn every_rejection_reads_as_its_fixed_message() {
        let cases = [
            (
                DecomposeError::NotAnObject,
                "emission must be a JSON object",
            ),
            (
                DecomposeError::MissingOperations,
                "emission is missing the 'operations' field",
            ),
            (
                DecomposeError::OperationsNotArray,
                "'operations' must be an array",
            ),
            (
                DecomposeError::EmptyOperations,
                "'operations' must not be empty",
            ),
            (
                DecomposeError::InvalidOperation {
                    index: 2,
                    reason: "bad".into(),
                },
                "operation 2 is invalid: bad",
            ),
            (
                DecomposeError::MissingOperationId { index: 3 },
                "operation 3 is missing a non-empty operation_id",
            ),
            (
                DecomposeError::UnknownKind {
                    index: 4,
                    kind: "spin".into(),
                },
                "operation 4 has unknown kind 'spin'",
            ),
            (
                DecomposeError::QualityFloorOutOfRange {
                    operation_id: "x".into(),
                    floor: 1.5,
                },
                "operation 'x' has quality_floor 1.5 outside [0,1]",
            ),
            (
                DecomposeError::DuplicateOperationId {
                    operation_id: "x".into(),
                },
                "duplicate operation_id 'x'",
            ),
            (
                DecomposeError::UnknownDependency {
                    operation_id: "x".into(),
                    dependency: "y".into(),
                },
                "operation 'x' depends on unknown 'y'",
            ),
            (
                DecomposeError::InvalidBinding {
                    operation_id: "x".into(),
                    pointer: "/a/0".into(),
                    reason: "why".into(),
                },
                "operation 'x' has invalid binding at '/a/0': why",
            ),
            (
                DecomposeError::UnknownBindingTarget {
                    operation_id: "x".into(),
                    target: "ghost".into(),
                },
                "operation 'x' binds from unknown 'ghost'",
            ),
            (
                DecomposeError::DependencyCycle {
                    involved: vec!["a".into(), "b".into()],
                },
                "dependency cycle involving a, b",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn emission_shape_errors_are_rejected_in_order() {
        let reject = |value: Value| validate_operation_dag(&value).unwrap_err();
        assert_eq!(reject(json!([])), DecomposeError::NotAnObject);
        assert_eq!(reject(json!({})), DecomposeError::MissingOperations);
        assert_eq!(
            reject(json!({"operations": {}})),
            DecomposeError::OperationsNotArray
        );
        assert_eq!(
            reject(json!({"operations": []})),
            DecomposeError::EmptyOperations
        );
        assert_eq!(
            reject(json!({"operations": [7]})),
            DecomposeError::InvalidOperation {
                index: 0,
                reason: "operation must be an object".into()
            }
        );
        assert_eq!(
            reject(json!({"operations": [{"operation_id": "a"}]})),
            DecomposeError::InvalidOperation {
                index: 0,
                reason: "missing string field 'kind'".into()
            }
        );
        assert_eq!(
            reject(json!({"operations": [{"operation_id": "  ", "kind": "predicate_filter"}]})),
            DecomposeError::MissingOperationId { index: 0 }
        );
        assert_eq!(
            reject(json!({"operations": [
                {"operation_id": "x", "kind": "neural_synthesis", "quality_floor": -0.1}
            ]})),
            DecomposeError::QualityFloorOutOfRange {
                operation_id: "x".into(),
                floor: -0.1
            }
        );
        assert!(matches!(
            reject(json!({"operations": [
                {"operation_id": "x", "kind": "predicate_filter", "estimated_rows": "many"}
            ]})),
            DecomposeError::InvalidOperation { index: 0, .. }
        ));
        assert_eq!(
            reject(json!({"operations": [
                {"operation_id": "x", "kind": "predicate_filter"},
                {"operation_id": "x", "kind": "predicate_filter"}
            ]})),
            DecomposeError::DuplicateOperationId {
                operation_id: "x".into()
            }
        );
        // Boundary floors are admitted.
        let operations = validate_operation_dag(&json!({"operations": [
            {"operation_id": "lo", "kind": "neural_synthesis", "quality_floor": 0.0},
            {"operation_id": "hi", "kind": "neural_synthesis", "quality_floor": 1.0,
             "dependencies": ["lo"]}
        ]}))
        .expect("boundary floors validate");
        assert_eq!(operations.len(), 2);
        // The trimmed id is the operation's identity everywhere: the plan
        // carries it, and a dependency on the trimmed name resolves.
        let operations = validate_operation_dag(&json!({"operations": [
            {"operation_id": " lo ", "kind": "neural_synthesis"},
            {"operation_id": "hi", "kind": "neural_synthesis", "dependencies": ["lo"]}
        ]}))
        .expect("a padded id is its trimmed id");
        let ids: Vec<&str> = operations
            .iter()
            .map(|operation| operation.operation_id.as_str())
            .collect();
        assert_eq!(ids, ["lo", "hi"]);
    }

    #[test]
    fn binding_shapes_name_the_pointer_of_the_first_bad_binding() {
        let check = |value: Value| validate_binding_shapes(&value, "");
        assert_eq!(check(json!({"a": [1, {"b": "plain"}]})), Ok(()));
        assert_eq!(
            check(json!({"$from": "p", "path": "/x"})),
            Ok(()),
            "a well-formed binding"
        );
        assert_eq!(
            check(json!({"a/b": {"c~d": [{"$from": "p"}]}})),
            Err((
                "/a~1b/c~0d/0".into(),
                "binding objects must contain exactly '$from' and 'path'".into()
            ))
        );
        assert_eq!(
            check(json!({"$from": "p", "path": "", "extra": 1})),
            Err((
                "".into(),
                "binding objects must contain exactly '$from' and 'path'".into()
            ))
        );
        assert_eq!(
            check(json!({"$from": "p", "other": ""})),
            Err((
                "".into(),
                "binding objects must contain exactly '$from' and 'path'".into()
            ))
        );
        assert_eq!(
            check(json!([{"$from": "  ", "path": ""}])),
            Err(("/0".into(), "'$from' must be a non-empty string".into()))
        );
        assert_eq!(
            check(json!({"$from": "p", "path": 3})),
            Err((
                "".into(),
                "'path' must be a string containing an RFC 6901 JSON Pointer".into()
            ))
        );
        assert_eq!(
            check(json!({"$from": "p", "path": "x"})),
            Err((
                "".into(),
                "non-empty binding paths must start with '/' per RFC 6901".into()
            ))
        );
    }

    #[test]
    fn a_cycle_names_only_the_operations_left_on_it() {
        let emission = json!({ "operations": [
            { "operation_id": "root", "kind": "predicate_filter" },
            { "operation_id": "a", "kind": "predicate_filter", "dependencies": ["root", "b"] },
            { "operation_id": "b", "kind": "predicate_filter", "dependencies": ["a"] },
            { "operation_id": "leaf", "kind": "predicate_filter", "dependencies": ["b"] }
        ]});
        assert_eq!(
            validate_operation_dag(&emission).unwrap_err(),
            DecomposeError::DependencyCycle {
                involved: vec!["a".into(), "b".into(), "leaf".into()]
            }
        );
    }

    // Property test: any DAG that validates topologically orders in the plan,
    // with every operation appearing after all of its dependencies (the reorder
    // fallback never fires). Deterministic generator: each node may depend only
    // on lower-indexed nodes, so the DAG is acyclic by construction.
    #[test]
    fn validated_dags_plan_in_topological_order() {
        let kinds = [
            "predicate_filter",
            "graph_page_rank",
            "neural_synthesis",
            "datalog_derivation",
            "verification_check",
        ];
        // Simple reproducible LCG so the "random" DAGs are deterministic.
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };

        for trial in 0..64 {
            let node_count = 2 + (next() % 6) as usize;
            let mut ops = Vec::new();
            for i in 0..node_count {
                let mut dependencies = Vec::new();
                for j in 0..i {
                    // ~40% chance to depend on each earlier node.
                    if next() % 5 < 2 {
                        dependencies.push(format!("op{j}"));
                    }
                }
                let kind = kinds[(next() as usize) % kinds.len()];
                ops.push(json!({
                    "operation_id": format!("op{i}"),
                    "kind": kind,
                    "dependencies": dependencies,
                }));
            }
            let emission = json!({ "operations": ops });

            let outcome = decompose_and_plan(&emission, 0);
            let plan = outcome
                .plan
                .unwrap_or_else(|| panic!("trial {trial} failed to plan: {:?}", outcome.rejection));

            // Every operation appears after all of its dependencies.
            let mut seen = BTreeSet::new();
            for step in &plan.steps {
                for dependency in &step.operation.dependencies {
                    assert!(
                        seen.contains(dependency.as_str()),
                        "trial {trial}: {} ran before dependency {dependency}",
                        step.operation.operation_id
                    );
                }
                seen.insert(step.operation.operation_id.as_str());
            }
        }
    }
}
