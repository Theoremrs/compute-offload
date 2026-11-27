//! Exercise deterministic lowering and the existing engines through the frontend.

use compute_offload::executors::ExecutorRegistry;
use compute_offload::frontend::{
    CapabilityIndex, Frontend, FrontendError, Offload, Runtime, Stage, TaskState,
};
use compute_offload::graph::{EdgeRecord, GraphSnapshot, NodeRecord};
use compute_offload::{OperationKind, OperationPlanner, PlannerConfig};
use serde_json::{json, Value};

fn run_exact(
    key: &str,
    objective: &str,
    input: Value,
    snapshot: Option<GraphSnapshot>,
    registry: &ExecutorRegistry,
) -> Value {
    let frontend = Frontend::new(CapabilityIndex::builtin(registry));
    let planner = OperationPlanner::new(PlannerConfig::default());
    let runtime = Runtime {
        snapshot,
        planner: &planner,
        registry,
    };
    let task = TaskState::new("exact", objective).with_structured(key, input);
    let outcome = frontend
        .offload(&task, &runtime)
        .expect("structured input lowers");
    let Offload::Executed { outcomes, record } = outcome else {
        panic!("{key} should execute without formulation, got {outcome:?}");
    };
    assert_eq!(record.decided_by, Stage::Structural);
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert_eq!(outcome.grounding.objective, objective);
    let interpretation = outcome
        .grounding
        .interpretation
        .as_deref()
        .expect("formal interpretation");
    assert_ne!(interpretation, objective);
    assert_eq!(outcome.grounding.sources, [format!("structured:{key}")]);
    assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
    assert_eq!(outcome.evidence.len(), 1);
    assert!(outcome.evidence[0].handle.starts_with("offload:"));
    outcome.evidence[0].value.clone()
}

#[test]
fn exact_numerics_preserve_units_and_objective() {
    let value = run_exact(
        "numeric_calculation",
        "  Add ½ m and 25 cm. Give the exact sum in metres.\n",
        json!({
            "profile": "rational_si_units_v1",
            "operation": "add",
            "representation": {"kind": "exact"},
            "lhs": {"state": "value", "value": "1/2", "unit": {"m": 1}},
            "rhs": {"state": "value", "value": "25", "unit": {"cm": 1}},
            "output_unit": {"m": 1}
        }),
        None,
        &ExecutorRegistry::default(),
    );
    // 50 cm + 25 cm = 75 cm = 3/4 m.
    assert_eq!(value["exact"], "3/4");
    assert_eq!(value["unit"], json!({"m": 1}));
}

#[test]
fn exact_sets_use_identifier_equality_and_preserve_the_objective() {
    let value = run_exact(
        "set_intersection",
        "  Keep the exact common IDs, including their original case.\n",
        json!({"left": ["b", "a", "b", "A"], "right": ["B", "b", "a", "c"]}),
        None,
        &ExecutorRegistry::default(),
    );
    assert_eq!(value["intersection"], json!(["a", "b"]));
    assert_eq!(value["cardinality"], 2);
}

#[test]
fn exact_graph_lowering_keeps_the_weighted_path_objective() {
    let snapshot = GraphSnapshot {
        version: 1,
        nodes: ["a", "b", "c"]
            .map(|id| NodeRecord::new(id, [] as [&str; 0], json!({})))
            .into(),
        edges: vec![
            EdgeRecord::new("ab", "a", "links", "b", json!({})).with_confidence(0.875),
            EdgeRecord::new("bc", "b", "links", "c", json!({})).with_confidence(0.75),
            EdgeRecord::new("ac", "a", "links", "c", json!({})).with_confidence(0.25),
        ],
    };
    let value = run_exact(
        "graph_shortest_path",
        "  Minimize total link cost from a to c within two hops.\n",
        json!({"source": "a", "target": "c", "max_depth": 2}),
        Some(snapshot),
        &ExecutorRegistry::default(),
    );
    // The direct route costs 0.75; the only two-hop route costs 0.125 + 0.25.
    assert_eq!(value["path"], json!(["a", "b", "c"]));
    assert_eq!(value["cost"], 0.375);
}

#[test]
fn constraint_lowering_preserves_the_feasibility_objective() {
    let registry = ExecutorRegistry::default();
    if registry
        .executor_for(&OperationKind::ConstraintCheck)
        .is_none()
    {
        eprintln!("constraint execution requires Z3 or cvc5");
        return;
    }
    for (upper, expected) in [(2, "unsat"), (3, "sat")] {
        let value = run_exact(
            "constraint_check",
            "  Do these bounds admit an integer x?\n",
            json!(format!(
                "(set-logic QF_LIA) (declare-const x Int) (assert (>= x 3)) (assert (<= x {upper}))"
            )),
            None,
            &registry,
        );
        assert_eq!(value["status"], expected);
    }
}

#[test]
fn recognized_malformed_input_is_refused_before_retrieval() {
    let frontend = Frontend::new(CapabilityIndex::builtin(&ExecutorRegistry::new()));
    for (key, input) in [
        ("numeric_calculation", json!({"profile": "invented"})),
        ("set_intersection", json!({"left": [""], "right": []})),
        (
            "graph_shortest_path",
            json!({"source": "a", "target": "b", "max_depth": -1}),
        ),
        ("constraint_check", json!("(set-option :timeout 100)")),
        (
            "constraint_check",
            json!({"script": "(assert true)", "solver": {"time_limit_ms": 0}}),
        ),
        (
            "constraint_check",
            json!({"script": "(assert true)", "claims": []}),
        ),
        (
            "graph_shortest_path",
            json!({"source": "a", "target": "b", "max_depth": 257}),
        ),
    ] {
        let task = TaskState::new("bad", "please fix this").with_structured(key, input);
        let result = frontend.compile(&task);
        assert!(
            matches!(&result, Err(FrontendError::HostLowering { structure, .. }) if structure == key),
            "{key}: {result:?}"
        );
    }
}
