//! CO-RUN-03 / T15: bounded adaptive fragments appended at a durable synthesis
//! checkpoint. An investigator that finds a contradiction or a missing source
//! must be able to add unstarted work to a running inquiry without rebuilding
//! what already finished, and a stale plan revision must not be able to
//! overwrite a newer decision or dispatch anything.
//!
//! Every scenario here uses the real filesystem store and a real host executor.
//! `read` is deliberately effectful and already finished before any append, so
//! its marker file is an independent witness that an append replays nothing.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use compute_offload::budget::BudgetLimits;
use compute_offload::decompose::DecomposeError;
use compute_offload::executors::{
    ExecutionContext, ExecutionReceipt, ExecutorRegistry, OperationExecutor,
};
use compute_offload::resumable::adaptive::{
    AppendCheckpointError, AppendError, ExistingOperation, MAX_APPEND_BYTES, MAX_APPEND_OPERATIONS,
    MAX_TOTAL_OPERATIONS,
};
use compute_offload::resumable::checkpoint::{
    CheckpointError, CheckpointStatus, FileCheckpointStore,
};
use compute_offload::resumable::{execute_until_synthesis_with, ExecutionOutcome, SynthesisResult};
use compute_offload::{
    CostEstimate, ExecutorKind, InMemoryComputationCache, Operation, OperationKind,
    OperationPlanner, PlannerConfig,
};
use serde_json::{json, Value};

const SCOPE: &str = "adaptive-inquiry";
const FIRST_SCOPE: &str = "adaptive-first-frontier";

/// A host route for the effectful `read` operation the initial frontier runs
/// before any append happens.
struct HostReadArm {
    marker: PathBuf,
}

impl OperationExecutor for HostReadArm {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::CodeExec
    }

    fn execute(&self, operation: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.marker)
            .unwrap();
        writeln!(file, "{}", operation.operation_id).unwrap();
        file.sync_all().unwrap();
        ExecutionReceipt::finalize_with_model(
            operation,
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate::default(),
            json!({ "text": "source data the appended work reads" }),
        )
    }
}

struct Scenario {
    /// Held so the run's storage is removed when the scenario drops.
    _directory: tempfile::TempDir,
    store: FileCheckpointStore,
    registry: ExecutorRegistry,
    planner: OperationPlanner,
    marker: PathBuf,
    /// Handle to the first frontier: `scan` is pending and nothing has run.
    /// Superseded by `correlated` once the reply batch is correlated.
    initial: String,
    /// Handle to the checkpoint after `scan`'s reply was correlated: `read`
    /// finished and `judge` is the pending frontier.
    correlated: String,
}

/// One inquiry with two synthesis frontiers separated by an exact, effectful
/// source read: `scan` -> `read` -> `judge`.
fn scenario() -> Scenario {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("effects.log");
    let store = FileCheckpointStore::open(directory.path().join("checkpoints")).unwrap();
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(HostReadArm {
        marker: marker.clone(),
    }));
    let planner = OperationPlanner::new(PlannerConfig {
        budget: Some(BudgetLimits::default()),
        ..PlannerConfig::default()
    });

    let scan = Operation::new("scan", OperationKind::NeuralSynthesis);
    let read = Operation {
        input_key: json!({ "selected": { "$from": "scan", "path": "" } }),
        ..Operation::new("read", OperationKind::CodeExec)
    };
    let judge = Operation {
        dependencies: vec!["read".to_string()],
        input_key: json!({ "prompt": "is the source consistent with scan?" }),
        ..Operation::new("judge", OperationKind::NeuralSynthesis)
    };

    let outcome = execute_until_synthesis_with(
        vec![scan, read, judge],
        None,
        planner.config.clone(),
        &registry,
        &planner,
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("expected a first frontier, received {outcome:?}");
    };
    assert_eq!(
        pending
            .requests
            .iter()
            .map(|r| &r.operation_id)
            .collect::<Vec<_>>(),
        ["scan"]
    );
    let initial = store.save(SCOPE, pending).unwrap().request_state;

    // Correlate the first reply batch. `read` dispatches once and `judge`
    // becomes the durable frontier an append may target.
    let outcome = store
        .resume(SCOPE, &initial, vec![reply("scan")], &registry, &planner)
        .unwrap();
    let ExecutionOutcome::PendingSynthesis(correlated) = outcome else {
        panic!("expected the second frontier, received {outcome:?}");
    };
    assert_eq!(
        correlated
            .requests
            .iter()
            .map(|r| &r.operation_id)
            .collect::<Vec<_>>(),
        ["judge"]
    );
    Scenario {
        _directory: directory,
        store,
        registry,
        planner,
        marker,
        initial,
        correlated: correlated.request_state,
    }
}

/// A checkpoint frozen at its first revision: `scan` awaits a reply and `later`
/// is declared but has never been dispatched.
fn first_frontier() -> (tempfile::TempDir, FileCheckpointStore, String) {
    let directory = tempfile::tempdir().unwrap();
    let store = FileCheckpointStore::open(directory.path().join("checkpoints")).unwrap();
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let planner = OperationPlanner::new(PlannerConfig::default());
    let scan = Operation::new("scan", OperationKind::NeuralSynthesis);
    let later = Operation {
        dependencies: vec!["scan".to_string()],
        input_key: json!({ "rows": [1, 2], "predicate": { "op": ">", "value": 1 } }),
        ..Operation::new("later", OperationKind::PredicateFilter)
    };
    let ExecutionOutcome::PendingSynthesis(pending) = execute_until_synthesis_with(
        vec![scan, later],
        None,
        planner.config.clone(),
        &registry,
        &planner,
    ) else {
        panic!("expected a first frontier");
    };
    let handle = store.save(FIRST_SCOPE, pending).unwrap().request_state;
    (directory, store, handle)
}

fn reply(operation_id: &str) -> SynthesisResult {
    SynthesisResult {
        operation_id: operation_id.to_string(),
        output: json!({ "answer": operation_id }),
        cost: CostEstimate::default(),
        raw_confidence: None,
        observed_success: None,
        model_id: None,
    }
}

fn fragment(operations: Vec<Value>) -> Value {
    json!({ "operations": operations })
}

fn appended_filter(id: &str, dependencies: Vec<&str>) -> Value {
    json!({
        "operation_id": id,
        "kind": "predicate_filter",
        "input_key": { "rows": [3, 1, 2], "predicate": { "op": ">", "value": 1 } },
        "dependencies": dependencies,
    })
}

fn effects(marker: &Path) -> Vec<String> {
    if !marker.exists() {
        return Vec::new();
    }
    fs::read_to_string(marker)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn pending_requests(store: &FileCheckpointStore, handle: &str) -> Vec<String> {
    let CheckpointStatus::Pending(pending) = store.status(SCOPE, handle).unwrap() else {
        panic!("expected a pending frontier");
    };
    pending
        .requests
        .iter()
        .map(|request| request.operation_id.clone())
        .collect()
}

/// A host whose live services changed after the frontier opened must not be
/// able to re-route the request it already sent. Here the cache gains an entry
/// for the pending synthesis, which really would offer a cheaper route, and the
/// append is the only opportunity to notice.
#[test]
fn an_append_cannot_reroute_the_pending_request_with_a_changed_cache() {
    let scenario = scenario();
    let CheckpointStatus::Pending(before) =
        scenario.store.status(SCOPE, &scenario.correlated).unwrap()
    else {
        panic!("the correlated revision is a pending frontier");
    };
    assert_eq!(before.requests.len(), 1);

    // A cache entry for the pending `judge` request, keyed by the operation the
    // frontier is already waiting on. The original planner could not see it.
    let mut cache = InMemoryComputationCache::default();
    cache.put(
        &Operation {
            input_key: json!({ "prompt": "is the source consistent with scan?" }),
            ..Operation::new("judge", OperationKind::NeuralSynthesis)
        },
        0,
        json!({ "answer": "a cached conclusion" }),
        json!({}),
    );
    let changed = OperationPlanner::new(PlannerConfig {
        budget: Some(BudgetLimits::default()),
        ..PlannerConfig::default()
    })
    .with_cache(cache);

    // Counterfactual: the changed service really would re-route the pending
    // request, so the assertions below are not vacuously true.
    let rerouted = changed.plan(vec![Operation {
        input_key: json!({ "prompt": "is the source consistent with scan?" }),
        ..Operation::new("judge", OperationKind::NeuralSynthesis)
    }]);
    assert_eq!(
        rerouted.steps[0].cache_status,
        compute_offload::CacheLookupStatus::Fresh,
        "the test needs a changed planner that really sees the pending request"
    );
    assert_ne!(
        serde_json::to_value(&rerouted.steps[0].selected.executor).unwrap(),
        before.requests[0].model_preferences["executor"],
        "the changed planner must actually prefer a different route for `judge`"
    );

    let appended = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &changed,
        )
        .expect("a legal fragment appends with changed live services");

    // The outstanding request is byte-for-byte the one already issued: same
    // prompt, same advertised route, same quality floor and output contract.
    assert_eq!(appended.requests, before.requests);
    assert_ne!(appended.request_state, before.request_state);
    let advertised = before.requests[0].model_preferences["executor"].clone();

    // The durable record agrees with the response.
    let CheckpointStatus::Pending(durable) = scenario
        .store
        .status(SCOPE, &appended.request_state)
        .unwrap()
    else {
        panic!("the appended revision is still pending");
    };
    assert_eq!(durable.requests, before.requests);

    // The superseded handle is still refused, so the strict revision rule
    // survives the new plan-splice path.
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &scenario.correlated,
                &fragment(vec![appended_filter("further", vec!["judge"])]),
                &scenario.registry,
                &changed,
            )
            .err(),
        Some(stale())
    );

    let ExecutionOutcome::Complete(run) = scenario
        .store
        .resume(
            SCOPE,
            &appended.request_state,
            vec![reply("judge")],
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap()
    else {
        panic!("expected completion after the appended work");
    };
    let judge = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "judge")
        .expect("the pending request was answered");
    assert_eq!(
        serde_json::to_value(&judge.executor).unwrap(),
        advertised,
        "the append changed the route of work the host had already dispatched"
    );
    assert_eq!(
        run.receipts
            .iter()
            .filter(|receipt| receipt.operation_id == "recheck")
            .count(),
        1,
        "the appended operation ran once"
    );
    assert_eq!(
        effects(&scenario.marker),
        ["read"],
        "the finished effect was not replayed"
    );
}

#[test]
fn an_appended_fragment_runs_after_the_frontier_replies_arrive() {
    let scenario = scenario();
    let pending = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap();

    // The append preserves the outstanding frontier instead of answering it.
    assert_eq!(
        pending
            .requests
            .iter()
            .map(|r| &r.operation_id)
            .collect::<Vec<_>>(),
        ["judge"]
    );
    let outcome = scenario
        .store
        .resume(
            SCOPE,
            &pending.request_state,
            vec![reply("judge")],
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap();
    let ExecutionOutcome::Complete(run) = outcome else {
        panic!("expected completion after the appended work, received {outcome:?}");
    };
    let receipts: Vec<&str> = run
        .receipts
        .iter()
        .map(|receipt| receipt.operation_id.as_str())
        .collect();
    assert_eq!(receipts, ["scan", "read", "judge", "recheck"]);
    assert_eq!(run.plan.steps.len(), 4);
    assert_eq!(
        run.receipts[3].output["kept"],
        json!([3, 2]),
        "the appended exact operation must actually run"
    );
}

#[test]
fn an_append_dispatches_nothing_and_replays_no_finished_effect() {
    let scenario = scenario();
    assert_eq!(effects(&scenario.marker), ["read"]);

    let pending = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap();

    // No dispatch and no new reservation at append time.
    assert_eq!(effects(&scenario.marker), ["read"]);
    assert_eq!(
        pending_requests(&scenario.store, &pending.request_state),
        ["judge"]
    );

    let ExecutionOutcome::Complete(run) = scenario
        .store
        .resume(
            SCOPE,
            &pending.request_state,
            vec![reply("judge")],
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap()
    else {
        panic!("expected completion");
    };
    let budget = run.budget.expect("the run was configured with allowances");
    let reservations: std::collections::BTreeSet<&str> = budget
        .reservations
        .iter()
        .map(|record| record.reservation.operation_id.as_str())
        .collect();
    assert_eq!(
        reservations.len(),
        budget.reservations.len(),
        "an append must not duplicate a reservation"
    );
    assert_eq!(
        reservations,
        ["judge", "read", "recheck", "scan"].into_iter().collect()
    );
    assert_eq!(
        effects(&scenario.marker),
        ["read"],
        "`read` ran exactly once"
    );
}

#[test]
fn a_stale_or_duplicate_revision_handle_cannot_append_or_dispatch() {
    let scenario = scenario();
    let first = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap();

    // Replaying the same append against the superseded revision, even with the
    // identical fragment, is refused before the fragment is examined.
    let replay = scenario.store.append(
        SCOPE,
        &scenario.correlated,
        &fragment(vec![appended_filter("recheck", vec!["judge"])]),
        &scenario.registry,
        &scenario.planner,
    );
    assert_eq!(replay.err(), Some(stale()));
    // The refused append consumed no revision and dispatched nothing.
    assert_eq!(effects(&scenario.marker), ["read"]);
    assert_eq!(
        pending_requests(&scenario.store, &first.request_state),
        ["judge"]
    );
    // The superseded revision can neither reply nor append.
    assert_eq!(
        scenario
            .store
            .resume(
                SCOPE,
                &scenario.correlated,
                vec![reply("judge")],
                &scenario.registry,
                &scenario.planner,
            )
            .err(),
        Some(CheckpointError::Stale)
    );
    assert_eq!(effects(&scenario.marker), ["read"]);
    // The initial revision is stale too, one hop further back.
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &scenario.initial,
                &fragment(vec![appended_filter("later", vec![])]),
                &scenario.registry,
                &scenario.planner,
            )
            .err(),
        Some(stale())
    );
    // Replaying the fragment at the current revision is refused too, because
    // the declaration already belongs to the run: an append never duplicates.
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &first.request_state,
                &fragment(vec![appended_filter("recheck", vec!["judge"])]),
                &scenario.registry,
                &scenario.planner,
            )
            .err(),
        Some(AppendCheckpointError::Append(
            AppendError::OperationExists {
                operation_id: "recheck".to_string(),
                status: ExistingOperation::Unstarted,
            }
        ))
    );
    // The current revision itself stays usable for fresh unstarted work.
    assert!(scenario
        .store
        .append(
            SCOPE,
            &first.request_state,
            &fragment(vec![appended_filter("again", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .is_ok());
    assert_eq!(effects(&scenario.marker), ["read"]);
}

#[test]
fn an_append_refuses_operations_that_are_not_pure_recomputation() {
    let scenario = scenario();
    let impure = fragment(vec![json!({
           "operation_id": "write_back",
           "kind": "code_exec",
           "input_key": { "script": "delete the source"
    },
           "dependencies": ["judge"],
       })]);
    let error = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &impure,
            &scenario.registry,
            &scenario.planner,
        )
        .expect_err("an effectful append must be refused");
    assert_eq!(
        error,
        AppendCheckpointError::Append(AppendError::ImpureOperation {
            operation_id: "write_back".to_string(),
            kind: OperationKind::CodeExec,
        })
    );
    // A refused append leaves the checkpoint exactly as it was, and the current
    // revision stays usable for a legal fragment.
    assert_eq!(
        pending_requests(&scenario.store, &scenario.correlated),
        ["judge"]
    );
    assert_eq!(effects(&scenario.marker), ["read"]);
    assert!(scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .is_ok());
}

#[test]
fn an_append_refuses_an_identity_that_already_exists_in_the_run() {
    let scenario = scenario();
    // `read` finished, `judge` is dispatched and awaiting its reply.
    for (id, expected) in [
        ("read", ExistingOperation::Completed),
        ("judge", ExistingOperation::Dispatched),
    ] {
        let error = scenario
            .store
            .append(
                SCOPE,
                &scenario.correlated,
                &fragment(vec![appended_filter(id, vec![])]),
                &scenario.registry,
                &scenario.planner,
            )
            .expect_err("a started operation cannot be re-appended");
        assert_eq!(
            error,
            AppendCheckpointError::Append(AppendError::OperationExists {
                operation_id: id.to_string(),
                status: expected,
            })
        );
    }

    // `later` is declared but unstarted at the first frontier. Superseding it
    // is a separate capability, so an append that reuses its identity is
    // refused rather than silently replacing work the run already decided on.
    let (_directory, store, handle) = first_frontier();
    let registry = ExecutorRegistry::with_default_cpu_arms();
    let planner = OperationPlanner::new(PlannerConfig::default());
    let supersede = store
        .append(
            FIRST_SCOPE,
            &handle,
            &fragment(vec![appended_filter("later", vec!["scan"])]),
            &registry,
            &planner,
        )
        .err();
    assert_eq!(
        supersede,
        Some(AppendCheckpointError::Append(
            AppendError::OperationExists {
                operation_id: "later".to_string(),
                status: ExistingOperation::Unstarted,
            }
        ))
    );
    // The refused append consumed no revision: the current handle still appends.
    assert!(store
        .append(
            FIRST_SCOPE,
            &handle,
            &fragment(vec![appended_filter("recheck", vec!["scan"])]),
            &registry,
            &planner,
        )
        .is_ok());

    // A duplicate inside one fragment is the operation contract's own refusal.
    let doubled = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![
                appended_filter("next", vec!["judge"]),
                appended_filter("next", vec![]),
            ]),
            &scenario.registry,
            &scenario.planner,
        )
        .err();
    assert_eq!(
        doubled,
        Some(AppendCheckpointError::Append(AppendError::Contract(
            DecomposeError::DuplicateOperationId {
                operation_id: "next".to_string(),
            }
        )))
    );
    assert_eq!(effects(&scenario.marker), ["read"]);
}

#[test]
fn an_append_validates_dependencies_across_existing_and_new_operations() {
    let scenario = scenario();
    let dangling = fragment(vec![appended_filter("recheck", vec!["never_declared"])]);
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &scenario.correlated,
                &dangling,
                &scenario.registry,
                &scenario.planner
            )
            .err(),
        Some(AppendCheckpointError::Append(AppendError::Contract(
            DecomposeError::UnknownDependency {
                operation_id: "recheck".to_string(),
                dependency: "never_declared".to_string(),
            }
        )))
    );

    let cycle = fragment(vec![
        appended_filter("left", vec!["right"]),
        appended_filter("right", vec!["left"]),
    ]);
    let error = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &cycle,
            &scenario.registry,
            &scenario.planner,
        )
        .expect_err("a cyclic fragment must be refused");
    assert!(
        matches!(
            error,
            AppendCheckpointError::Append(AppendError::Contract(
                DecomposeError::DependencyCycle { .. }
            ))
        ),
        "unexpected refusal: {error}"
    );

    // A binding target that does not exist is refused by the same validator.
    let bad_binding = fragment(vec![json!({
        "operation_id": "recheck",
        "kind": "predicate_filter",
        "input_key": { "rows": { "$from": "ghost", "path": "/kept" } },
    })]);
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &scenario.correlated,
                &bad_binding,
                &scenario.registry,
                &scenario.planner
            )
            .err(),
        Some(AppendCheckpointError::Append(AppendError::Contract(
            DecomposeError::UnknownBindingTarget {
                operation_id: "recheck".to_string(),
                target: "ghost".to_string(),
            }
        )))
    );
    assert_eq!(
        pending_requests(&scenario.store, &scenario.correlated),
        ["judge"]
    );
}

#[test]
fn an_append_refuses_a_kind_the_host_has_not_admitted() {
    let directory = tempfile::tempdir().unwrap();
    let store = FileCheckpointStore::open(directory.path().join("checkpoints")).unwrap();
    // A host with only the set-intersection arm cannot run SMT checks.
    let mut registry = ExecutorRegistry::new();
    registry.register(Box::new(compute_offload::executors::SetExecutor));
    let planner = OperationPlanner::new(PlannerConfig::default());
    let pending = execute_until_synthesis_with(
        vec![Operation::new("scan", OperationKind::NeuralSynthesis)],
        None,
        planner.config.clone(),
        &registry,
        &planner,
    );
    let ExecutionOutcome::PendingSynthesis(pending) = pending else {
        panic!("expected a frontier");
    };
    let handle = store.save("set-only-host", pending).unwrap().request_state;

    let smt = fragment(vec![json!({
        "operation_id": "prove",
        "kind": "constraint_check",
        "input_key": [{ "claim_id": "c1", "formula": "(and x (not x))" }],
    })]);
    assert_eq!(
        store
            .append("set-only-host", &handle, &smt, &registry, &planner)
            .err(),
        Some(AppendCheckpointError::Append(
            AppendError::UnadmittedRoute {
                operation_id: "prove".to_string(),
                kind: OperationKind::ConstraintCheck,
            }
        ))
    );
    // A model request needs no local arm; its cost is admitted at pend time.
    let synthesis = fragment(vec![json!({
        "operation_id": "refine",
        "kind": "neural_synthesis",
        "quality_floor": 0.8,
        "input_key": { "prompt": "re-read the source" },
    })]);
    assert!(store
        .append("set-only-host", &handle, &synthesis, &registry, &planner)
        .is_ok());
}

#[test]
fn an_append_enforces_the_fragment_bounds() {
    let scenario = scenario();
    let too_many: Vec<Value> = (0..=MAX_APPEND_OPERATIONS)
        .map(|index| appended_filter(&format!("wide{index}"), vec![]))
        .collect();
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &scenario.correlated,
                &fragment(too_many.clone()),
                &scenario.registry,
                &scenario.planner
            )
            .err(),
        Some(AppendCheckpointError::Append(
            AppendError::TooManyOperations {
                limit: MAX_APPEND_OPERATIONS,
                given: MAX_APPEND_OPERATIONS + 1,
            }
        ))
    );

    let oversized = fragment(vec![json!({
        "operation_id": "heavy",
        "kind": "predicate_filter",
        "input_key": { "blob": "x".repeat(MAX_APPEND_BYTES + 1) },
    })]);
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &scenario.correlated,
                &oversized,
                &scenario.registry,
                &scenario.planner
            )
            .err(),
        Some(AppendCheckpointError::Append(
            AppendError::FragmentTooLarge {
                limit: MAX_APPEND_BYTES,
                given: oversized.to_string().len(),
            }
        ))
    );

    // Each append may add `MAX_APPEND_OPERATIONS` operations, but the run may
    // not grow past the bound that keeps a re-plan affordable.
    let batch: Vec<Value> = (0..MAX_APPEND_OPERATIONS)
        .map(|index| appended_filter(&format!("batch{index}"), vec![]))
        .collect();
    let mut handle = scenario.correlated.clone();
    let mut appended = 0usize;
    loop {
        let next: Vec<Value> = batch
            .iter()
            .map(|operation| {
                let mut operation = operation.clone();
                let id = format!("{}-{appended}", operation["operation_id"].as_str().unwrap());
                operation["operation_id"] = json!(id);
                operation
            })
            .collect();
        match scenario.store.append(
            SCOPE,
            &handle,
            &fragment(next),
            &scenario.registry,
            &scenario.planner,
        ) {
            Ok(pending) => {
                appended += 1;
                handle = pending.request_state;
            }
            Err(AppendCheckpointError::Append(AppendError::TooManyOperationsOverall {
                limit,
                existing,
                given,
            })) => {
                assert_eq!(limit, MAX_TOTAL_OPERATIONS);
                assert!(existing + given > MAX_TOTAL_OPERATIONS);
                assert_eq!(given, MAX_APPEND_OPERATIONS);
                break;
            }
            Err(other) => panic!("unexpected refusal after {appended} appends: {other}"),
        }
    }
    assert!(appended >= 1, "at least one append must succeed first");
    // The refusal is not a partial commit: the current revision stays usable.
    assert_eq!(pending_requests(&scenario.store, &handle), ["judge"]);
}

#[test]
fn an_append_refuses_a_malformed_or_empty_fragment() {
    let scenario = scenario();
    for (malformed, expected) in [
        (json!([]), DecomposeError::NotAnObject),
        (json!({}), DecomposeError::MissingOperations),
        (
            json!({ "operations": {} }),
            DecomposeError::OperationsNotArray,
        ),
        (json!({ "operations": [] }), DecomposeError::EmptyOperations),
    ] {
        assert_eq!(
            scenario
                .store
                .append(
                    SCOPE,
                    &scenario.correlated,
                    &malformed,
                    &scenario.registry,
                    &scenario.planner
                )
                .err(),
            Some(AppendCheckpointError::Append(AppendError::Contract(
                expected.clone()
            ))),
            "unexpected refusal for {malformed}"
        );
    }
    assert_eq!(
        pending_requests(&scenario.store, &scenario.correlated),
        ["judge"]
    );
}

/// A store refusal reached through the append API, for the assertions that only
/// care which source the wrapper reports.
fn stale() -> AppendCheckpointError {
    AppendCheckpointError::Checkpoint(CheckpointError::Stale)
}

/// The store's own error taxonomy is untouched by the append API: the same
/// variants, the same `Eq` and `Deserialize` contract a host already relies on.
/// A lost impl fails to build rather than surprising a host.
#[test]
fn the_checkpoint_error_contract_is_unchanged() {
    fn assert_error_contract<E>()
    where
        E: Clone + std::fmt::Debug + Eq + Serialize + for<'de> Deserialize<'de>,
    {
    }
    assert_error_contract::<CheckpointError>();

    // The taxonomy carries no append arm: a store refusal travels, compares and
    // re-encodes identically, including the nested reply error a host already
    // handles.
    for refusal in [
        CheckpointError::InvalidHandle,
        CheckpointError::NotFound,
        CheckpointError::ScopeMismatch,
        CheckpointError::Busy,
        CheckpointError::Stale,
        CheckpointError::InvalidRecord("truncated".to_string()),
        CheckpointError::Storage("unreadable".to_string()),
        CheckpointError::Reply(compute_offload::resumable::ResumeError::IntegrityMismatch),
    ] {
        let wire = serde_json::to_value(&refusal).unwrap();
        let recovered: CheckpointError = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            recovered, refusal,
            "a store refusal did not survive the wire"
        );
        assert_eq!(serde_json::to_value(recovered).unwrap(), wire);
    }
}

/// The append API's own error type reports which source refused, and carries
/// the operation contract's rejection unmodified.
#[test]
fn the_append_error_type_separates_a_store_refusal_from_a_fragment_one() {
    let scenario = scenario();

    let refused = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["never_declared"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .expect_err("a dangling dependency must be refused");
    let AppendCheckpointError::Append(AppendError::Contract(DecomposeError::UnknownDependency {
        operation_id,
        dependency,
    })) = &refused
    else {
        panic!("expected a fragment refusal, got {refused:?}");
    };
    assert_eq!(operation_id, "recheck");
    assert_eq!(dependency, "never_declared");

    // A legal append succeeds at the current revision, so the now-superseded
    // handle is refused by the store, not by the fragment.
    scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .expect("a legal fragment appends at the current revision");
    let store = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("further", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .expect_err("the superseded handle cannot append again");
    assert_eq!(store, stale());

    // A host can branch on the source and still log either through one Display.
    assert!(matches!(store, AppendCheckpointError::Checkpoint(_)));
    assert!(matches!(refused, AppendCheckpointError::Append(_)));
    assert_eq!(store.to_string(), CheckpointError::Stale.to_string());
    // The wrapper adds exactly one labelled layer: each arm's payload is the
    // inner type's own serialization, unchanged.
    let AppendCheckpointError::Append(refusal) = &refused else {
        unreachable!()
    };
    assert_eq!(
        serde_json::to_value(&refused).unwrap(),
        json!({ "code": "append", "detail": serde_json::to_value(refusal).unwrap() })
    );
    let AppendCheckpointError::Checkpoint(stored) = &store else {
        unreachable!()
    };
    assert_eq!(
        serde_json::to_value(&store).unwrap(),
        json!({ "code": "checkpoint", "detail": serde_json::to_value(stored).unwrap() })
    );
    // The rejection the fragment carries is the operation contract's own, so a
    // host that already parses a decomposition rejection parses this one.
    let decomposition =
        compute_offload::decompose::validate_operation_dag(&fragment(vec![appended_filter(
            "recheck",
            vec!["never_declared"],
        )]))
        .expect_err("the same fragment is rejected on its own");
    let AppendError::Contract(contract) = refusal else {
        unreachable!()
    };
    assert_eq!(
        serde_json::to_value(&refused).unwrap()["detail"]["detail"],
        serde_json::to_value(&decomposition).unwrap(),
        "the append diagnostic changed the contract's wire form"
    );
    assert_eq!(decomposition.to_string(), contract.to_string());
}

#[test]
fn an_append_refuses_a_checkpoint_that_already_finished() {
    let scenario = scenario();
    let pending = scenario
        .store
        .append(
            SCOPE,
            &scenario.correlated,
            &fragment(vec![appended_filter("recheck", vec!["judge"])]),
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap();
    let outcome = scenario
        .store
        .resume(
            SCOPE,
            &pending.request_state,
            vec![reply("judge")],
            &scenario.registry,
            &scenario.planner,
        )
        .unwrap();
    let ExecutionOutcome::Complete(_) = outcome else {
        panic!("expected completion");
    };
    // The finished result is final: a later fragment cannot reopen it.
    assert_eq!(
        scenario
            .store
            .append(
                SCOPE,
                &pending.request_state,
                &fragment(vec![appended_filter("more", vec![])]),
                &scenario.registry,
                &scenario.planner,
            )
            .err(),
        Some(stale())
    );
    assert_eq!(effects(&scenario.marker), ["read"]);
}

#[test]
fn frontend_returns_exact_evidence_alongside_a_synthesis_frontier() {
    use compute_offload::frontend::{CapabilityIndex, Frontend, Offload, Runtime, TaskState};

    let registry = ExecutorRegistry::default();
    let planner = OperationPlanner::new(PlannerConfig::default());
    let runtime = Runtime {
        planner: &planner,
        registry: &registry,
        snapshot: None,
    };
    let frontend = Frontend::new(CapabilityIndex::builtin(&registry));
    let objective = "Compare the IDs, choose a label, then check its membership.";
    let task = TaskState::new("mixed", objective).with_structured(
        "operations",
        json!([
            {"operation_id": "exact", "kind": "set_intersection",
             "input_key": {"left": ["a", "b"], "right": ["b", "c"]}},
            {"operation_id": "label", "kind": "neural_synthesis",
             "input_key": {"prior": {"$from": "exact", "path": "/intersection"}}},
            {"operation_id": "check", "kind": "set_intersection",
             "input_key": {"left": [{"$from": "label", "path": "/id"}], "right": ["b"]}}
        ]),
    );

    let initial = frontend
        .offload(&task, &runtime)
        .expect("the mixed task runs");
    let Offload::Executed { outcomes, .. } = initial else {
        panic!("expected partial execution, got {initial:?}");
    };
    let outcome = &outcomes[0];
    assert_eq!(outcome.grounding.objective, objective);
    assert_eq!(outcome.evidence[0].value["intersection"], json!(["b"]));
    let frontier = outcome
        .pending_synthesis
        .as_ref()
        .expect("synthesis pauses the DAG");
    assert_eq!(frontier.requests[0].operation_id, "label");
    let prompt = &frontier.requests[0].prompt;
    assert!(prompt.contains(r#"["b"]"#), "{prompt}");
    assert!(
        outcome.unresolved.is_empty(),
        "pending work is tracked by the frontier"
    );

    let mut appended = outcome.clone();
    appended.pending_synthesis.as_mut().unwrap().request_state =
        compute_offload::resumable::adaptive::append_fragment(
            &frontier.request_state,
            &json!({"operations": [{
                "operation_id": "additional",
                "kind": "set_intersection",
                "dependencies": ["label"],
                "input_key": {"left": ["a", "b"], "right": ["a"]}
            }]}),
            &registry,
            &planner,
        )
        .expect("extend the current frontier without replaying it");
    let complete = appended
        .resume_synthesis(
            vec![SynthesisResult {
                operation_id: "label".into(),
                output: json!({"id": "b"}),
                cost: CostEstimate::default(),
                raw_confidence: None,
                observed_success: None,
                model_id: Some("fixture".into()),
            }],
            &runtime,
        )
        .expect("correlate the reply and complete the exact follow-ups");
    assert!(complete.pending_synthesis.is_none());
    assert!(complete.execution_error.is_none());
    assert!(complete.unresolved.is_empty());
    assert_eq!(complete.grounding.objective, objective);
    assert_eq!(complete.evidence.len(), 3);
    assert_eq!(
        complete.evidence[0], outcome.evidence[0],
        "the first receipt is reused verbatim"
    );
    for (id, expected) in [("check", "b"), ("additional", "a")] {
        let evidence = complete
            .evidence
            .iter()
            .find(|evidence| evidence.operation_id == id)
            .unwrap();
        assert_eq!(evidence.value["intersection"], json!([expected]));
    }
    assert_eq!(
        complete
            .run
            .receipts
            .iter()
            .filter(|receipt| receipt.operation_id == "exact")
            .count(),
        1
    );
    assert!(complete
        .run
        .receipts
        .iter()
        .any(|receipt| receipt.operation_id == "label"));
}
