//! Can the planner finish a mixed workload with less model work and the same
//! required result?
//!
//! The workload is an incident note: find the services over an error threshold,
//! work out how many dependency pairs exist transitively, and write a short note
//! for the on-call engineer. Two of those three steps have exact answers.
//!
//! The planner sends the exact steps to CPU executors and stops at the writing
//! step. This example has no model attached, so a fixed string stands in for the
//! model's reply. The exact results are checked against an independent
//! breadth-first search, and the process exits nonzero if any check fails.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use compute_offload::resumable::{
    execute_until_synthesis, resume_plan, ExecutionOutcome, SynthesisResult,
};
use compute_offload::{CostEstimate, Operation, OperationKind, PlannerConfig};
use serde_json::{json, Value};

const INSTRUCTION: &str = "Write two sentences for the on-call engineer naming the failing services and how many transitive dependency pairs the platform has.";
const ERROR_THRESHOLD: f64 = 5.0;
const STAND_IN_REPLY: &str = "Payments and search are over the 5% error threshold. The platform has 22 transitive dependency pairs.";

const EDGES: &[(&str, &str)] = &[
    ("web", "checkout"),
    ("web", "search"),
    ("checkout", "payments"),
    ("checkout", "inventory"),
    ("payments", "ledger"),
    ("ledger", "postgres"),
    ("inventory", "postgres"),
    ("search", "index"),
    ("index", "object-store"),
    ("notifications", "payments"),
];

const ERROR_RATES: &[(&str, f64)] = &[
    ("web", 0.4),
    ("checkout", 1.1),
    ("payments", 7.2),
    ("inventory", 0.8),
    ("ledger", 2.3),
    ("search", 5.6),
    ("index", 0.2),
    ("notifications", 0.1),
];

/// Rough token estimate for comparing two prompts, not a billing number.
fn estimated_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// Transitive closure by breadth-first search, independent of the Datalog engine.
fn reachable_pairs() -> BTreeSet<(String, String)> {
    let mut adjacent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (from, to) in EDGES {
        adjacent.entry(from).or_default().push(to);
    }
    let mut pairs = BTreeSet::new();
    for start in adjacent.keys() {
        let mut queue = VecDeque::from([*start]);
        let mut seen = BTreeSet::new();
        while let Some(node) = queue.pop_front() {
            for next in adjacent.get(node).into_iter().flatten() {
                if seen.insert(*next) {
                    pairs.insert((start.to_string(), next.to_string()));
                    queue.push_back(next);
                }
            }
        }
    }
    pairs
}

fn closure_pairs(output: &Value) -> BTreeSet<(String, String)> {
    output["closure"]
        .as_array()
        .expect("closure is an array")
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().expect("source").to_string(),
                pair[1].as_str().expect("target").to_string(),
            )
        })
        .collect()
}

fn operations(rows: &Value, edges: &Value) -> Vec<Operation> {
    let mut filter = Operation::new("failing", OperationKind::PredicateFilter);
    filter.description = "services over the error threshold".to_string();
    filter.estimated_rows = ERROR_RATES.len() as u64;
    filter.input_key = json!({
        "rows": rows,
        "predicate": {"op": ">", "field": "error_rate", "value": ERROR_THRESHOLD},
    });

    let mut closure = Operation::new("closure", OperationKind::DatalogDerivation);
    closure.description = "transitive dependency pairs".to_string();
    closure.estimated_rows = EDGES.len() as u64;
    closure.input_key = json!({"edges": edges});

    let mut note = Operation::new("note", OperationKind::NeuralSynthesis);
    note.description = "incident note".to_string();
    note.quality_floor = 0.7;
    note.input_key = json!({
        "instruction": INSTRUCTION,
        "failing_services": {"$from": "failing", "path": "/kept"},
        "transitive_dependency_pairs": {"$from": "closure", "path": "/derived_count"},
    });

    vec![filter, closure, note]
}

fn main() {
    let rows: Value = ERROR_RATES
        .iter()
        .map(|(service, rate)| json!({"service": service, "error_rate": rate}))
        .collect();
    let edges: Value = EDGES.iter().map(|(from, to)| json!([from, to])).collect();

    println!("INPUT");
    println!(
        "  {} services, {} dependency edges, error threshold {ERROR_THRESHOLD}%",
        ERROR_RATES.len(),
        EDGES.len()
    );

    let outcome =
        execute_until_synthesis(operations(&rows, &edges), None, PlannerConfig::default());
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("expected the plan to stop at the writing step, got {outcome:?}");
    };
    let request = &pending.requests[0];

    let result = SynthesisResult {
        operation_id: request.operation_id.clone(),
        output: json!({"text": STAND_IN_REPLY}),
        cost: CostEstimate {
            prompt_tokens: estimated_tokens(&request.prompt) as f64,
            completion_tokens: estimated_tokens(STAND_IN_REPLY) as f64,
            quality: request.quality_floor,
            ..CostEstimate::default()
        },
        raw_confidence: None,
        observed_success: None,
        model_id: None,
    };
    let finished = resume_plan(&pending.request_state, vec![result]).expect("resume");
    let ExecutionOutcome::Complete(run) = finished else {
        panic!("expected a completed run, got {finished:?}");
    };

    println!("\nEXECUTION PLAN (pure-model baseline -> planner's choice)");
    for step in &run.plan.steps {
        println!(
            "  {:<8} {:<20} {:?} -> {:?}",
            step.operation.operation_id,
            format!("{:?}", step.operation.kind),
            step.baseline.executor,
            step.selected.executor,
        );
    }

    println!("\nWORK BY EACH EXECUTOR (from the receipts)");
    for receipt in &run.receipts {
        println!(
            "  {:<8} {:<16} prompt tokens {:>4}  completion tokens {:>4}  {}",
            receipt.operation_id,
            format!("{:?}", receipt.executor),
            receipt.cost.prompt_tokens,
            receipt.cost.completion_tokens,
            &receipt.receipt_hash[..23],
        );
    }

    let receipt = |id: &str| {
        run.receipts
            .iter()
            .find(|receipt| receipt.operation_id == id)
            .unwrap_or_else(|| panic!("no receipt for {id}"))
    };
    let failing: Vec<&str> = receipt("failing").output["kept"]
        .as_array()
        .expect("kept rows")
        .iter()
        .map(|row| row["service"].as_str().expect("service"))
        .collect();
    let exact = closure_pairs(&receipt("closure").output);

    println!("\nFINAL RESULT");
    println!("  failing services: {}", failing.join(", "));
    println!("  transitive dependency pairs: {}", exact.len());
    println!("  note (stand-in for the model reply): {STAND_IN_REPLY}");

    // The required result: both exact answers, checked without the engines.
    let expected_failing: Vec<&str> = ERROR_RATES
        .iter()
        .filter(|(_, rate)| *rate > ERROR_THRESHOLD)
        .map(|(service, _)| *service)
        .collect();
    assert_eq!(
        failing, expected_failing,
        "filter disagrees with a plain scan"
    );
    assert_eq!(
        exact,
        reachable_pairs(),
        "closure disagrees with breadth-first search"
    );
    println!("  checked: filter matches a plain scan, closure matches breadth-first search");

    // A model doing the whole job reads the raw data and has to get both answers
    // right before it can write. Its reply is only the note, so this comparison
    // leaves out any work it shows, and it says nothing about whether it is right.
    let pure_model_prompt = format!("{INSTRUCTION} Services over {ERROR_THRESHOLD}% count as failing.\nError rates: {rows}\nDependency edges: {edges}");
    let pure_tokens = estimated_tokens(&pure_model_prompt);
    let bound_tokens = estimated_tokens(&request.prompt);
    assert!(
        bound_tokens < pure_tokens,
        "the bound prompt should be smaller"
    );

    println!("\nMODEL WORK (estimated tokens, chars / 4)");
    println!("  whole job on the model: prompt {pure_tokens}, and the model must derive both exact answers");
    println!("  planner: prompt {bound_tokens}, and the model only writes");
    println!("\nPROMPT THE MODEL RECEIVES\n{}", request.prompt);
}
