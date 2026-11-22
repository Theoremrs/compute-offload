//! CO-RUN-05 / T17: in-run overlap at a durable synthesis frontier.
//!
//! While a synthesis request is outstanding, a host may advance a bounded ready
//! subset of the run's shipped deterministic local CPU work - and nothing else.
//! Every scenario here goes through the real filesystem store, because the
//! question is what a durable handle actually authorizes:
//!
//! * the pending request set does not move: the issued handle stays valid for
//!   the reply batch it was issued with, while an append or a reply still
//!   advances the revision and still supersedes it;
//! * only work already ready at that frontier, and served by one of the crate's
//!   own pure arms, is dispatched - appended work, work still waiting on a
//!   reply, quality-blocked work, model routes and host-sandboxed effects are
//!   each excluded, with the reason reported;
//! * what does run is bound, reserved, dispatched and reconciled through the
//!   run's existing accounting path, so it spends the run's shared budget and
//!   cannot buy a call;
//! * a crash loses at most the call that had not committed yet, and a committed
//!   overlap is never recomputed by a restarted process.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::Duration;

use compute_offload::budget::{BudgetError, BudgetLimits, ReservationState};
use compute_offload::contracts::{OperatorName, QualityPolicy, UnitInterval};
use compute_offload::executors::{
    ExecutionContext, ExecutionReceipt, ExecutorRegistry, OperationExecutor,
};
use compute_offload::graph::stable_hash;
use compute_offload::resumable::checkpoint::{
    CheckpointError, CheckpointStatus, FileCheckpointStore,
};
use compute_offload::resumable::overlap::{
    DeferredReason, DeferredWork, OverlapCheckpointError, OverlapError, OverlapProgress,
};
use compute_offload::resumable::{
    execute_until_synthesis_with, ExecutionError, ExecutionOutcome, PendingSynthesis,
    SynthesisResult,
};
use compute_offload::{
    CostEstimate, ExecutorKind, Operation, OperationKind, OperationPlanner, PhysicalCandidate,
    PlannerConfig,
};
use serde_json::{json, Value};
use wait_timeout::ChildExt;

const SCOPE: &str = "overlap-in-run";
const CHILD_ROOT: &str = "OFFLOAD_OVERLAP_TEST_ROOT";

/// A host route for the one effectful operation in these scenarios. Its marker
/// file is the independent witness: an overlap must never reach it, and no path
/// may dispatch an already-accounted step twice.
struct HostEffectArm {
    marker: PathBuf,
    fatal: bool,
}

impl OperationExecutor for HostEffectArm {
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
        if self.fatal {
            // Lost after the effect happened and before any receipt returned.
            process::exit(61);
        }
        ExecutionReceipt::finalize_with_model(
            operation,
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate::default(),
            json!({ "text": "source data the overlapped work reads" }),
        )
    }
}

fn planner(limits: BudgetLimits) -> OperationPlanner {
    OperationPlanner::new(PlannerConfig {
        budget: Some(limits),
        ..PlannerConfig::default()
    })
}

fn host_registry(root: &Path, fatal: bool) -> ExecutorRegistry {
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(HostEffectArm {
        marker: root.join("effects.log"),
        fatal,
    }));
    registry
}

fn synthesis(operation_id: &str) -> Operation {
    Operation {
        input_key: json!({ "prompt": format!("{operation_id}: what does the source say?") }),
        ..Operation::new(operation_id, OperationKind::NeuralSynthesis)
    }
}

fn filter(operation_id: &str, rows: &[u64], dependencies: &[&str]) -> Operation {
    Operation {
        dependencies: dependencies.iter().map(|id| (*id).to_string()).collect(),
        input_key: json!({
            "rows": rows,
            "predicate": { "op": ">", "value": 1 },
        }),
        ..Operation::new(operation_id, OperationKind::PredicateFilter)
    }
}

/// Ready at the frontier, but served by the host's sandbox rather than a shipped
/// pure arm.
fn effect(operation_id: &str) -> Operation {
    Operation {
        input_key: json!({ "payload": "host sandbox work" }),
        ..Operation::new(operation_id, OperationKind::CodeExec)
    }
}

/// A pure kind the run recorded onto a model route: local CPU overlap has no
/// answer for it, and re-routing it here would re-decide a plan the frontier
/// already committed to.
fn modelled_filter(operation_id: &str) -> Operation {
    filter(operation_id, &[5, 1, 3], &[]).with_candidate(PhysicalCandidate::model(
        ExecutorKind::CheapModel,
        "cheap-model",
        CostEstimate {
            prompt_tokens: 200.0,
            completion_tokens: 80.0,
            gpu_seconds: 0.02,
            latency_ms: 500.0,
            quality: 1.0,
            ..CostEstimate::default()
        },
    ))
}

/// Ready at the frontier, already refused by its own explicit policy.
fn blocked_filter(operation_id: &str) -> Operation {
    Operation {
        quality_policy: Some(QualityPolicy::Require {
            metric: OperatorName::new("quality").unwrap(),
            minimum: UnitInterval::try_from(1.0).unwrap(),
        }),
        ..filter(operation_id, &[5, 1, 3], &[]).with_candidate(PhysicalCandidate::model(
            ExecutorKind::CheapModel,
            "cheap-model",
            CostEstimate {
                prompt_tokens: 200.0,
                quality: 0.4,
                ..CostEstimate::default()
            },
        ))
    }
}

/// Open a frontier over `operations` under `limits` and record it durably.
fn frontier(
    directory: &Path,
    operations: Vec<Operation>,
    limits: BudgetLimits,
) -> (FileCheckpointStore, ExecutorRegistry, String) {
    let store = FileCheckpointStore::open(directory.join("checkpoints")).unwrap();
    let registry = host_registry(directory, false);
    let planner = planner(limits);
    let outcome = execute_until_synthesis_with(
        operations,
        None,
        planner.config.clone(),
        &registry,
        &planner,
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("expected a synthesis frontier, received {outcome:?}");
    };
    let handle = store.save(SCOPE, pending).unwrap().request_state;
    (store, registry, handle)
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

fn limit(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

fn effects(root: &Path) -> Vec<String> {
    let marker = root.join("effects.log");
    if !marker.exists() {
        return Vec::new();
    }
    fs::read_to_string(marker)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn pending_ids(store: &FileCheckpointStore, handle: &str, scope: &str) -> Vec<String> {
    let CheckpointStatus::Pending(pending) = store.status(scope, handle).unwrap() else {
        panic!("expected a pending frontier");
    };
    pending
        .requests
        .iter()
        .map(|request| request.operation_id.clone())
        .collect()
}

fn receipt_ids(receipts: &[ExecutionReceipt]) -> Vec<String> {
    let mut ids: Vec<String> = receipts
        .iter()
        .map(|receipt| receipt.operation_id.clone())
        .collect();
    ids.sort();
    ids
}

fn committed_ids(progress: &OverlapProgress) -> Vec<String> {
    receipt_ids(&progress.receipts)
}

/// Every operation this call did not advance, with why, keyed by identity so the
/// assertions do not depend on plan ordering.
fn deferred_map(progress: &OverlapProgress) -> BTreeMap<&str, String> {
    progress
        .deferred
        .iter()
        .map(|work| {
            let reason = match &work.reason {
                DeferredReason::LimitReached => "limit_reached".to_string(),
                DeferredReason::BudgetRefused { error } => match error {
                    BudgetError::AllowanceExceeded { axis, .. } => format!("budget_refused:{axis}"),
                    other => format!("budget_refused:{other:?}"),
                },
                DeferredReason::QualityBlocked { block } => {
                    format!("quality_blocked:{}", block.metric)
                }
                DeferredReason::RouteNotShipped { executor } => {
                    format!("route_not_shipped:{executor:?}")
                }
                DeferredReason::ImpureOperation { kind } => format!("impure:{kind:?}"),
                DeferredReason::NotFrontier => "not_frontier".to_string(),
            };
            (work.operation_id.as_str(), reason)
        })
        .collect()
}

/// The pending set is not the overlap's to move: the issued handle keeps naming
/// the same request set, and the reply batch it was issued with still lands.
#[test]
fn an_overlap_leaves_the_issued_pending_request_set_untouched() {
    let directory = tempfile::tempdir().unwrap();
    let (store, registry, handle) = frontier(
        directory.path(),
        vec![
            synthesis("scan"),
            filter("prune", &[5, 1, 3], &[]),
            effect("apply"),
        ],
        BudgetLimits::default(),
    );

    let progress = store.advance_ready_cpu(SCOPE, &handle, limit(4)).unwrap();
    assert_eq!(committed_ids(&progress), ["prune"]);
    assert_eq!(
        deferred_map(&progress),
        [("apply", "impure:CodeExec".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>()
    );

    // Same handle, same outstanding requests: an overlap is not a second run and
    // re-issues nothing.
    let CheckpointStatus::Pending(after) = store.status(SCOPE, &handle).unwrap() else {
        panic!("an overlap must leave the frontier pending");
    };
    assert_eq!(after.request_state, handle);
    assert_eq!(pending_ids(&store, &handle, SCOPE), ["scan"]);

    // The host's effectful arm waited and the model request was not re-issued.
    assert_eq!(effects(directory.path()), Vec::<String>::new());

    // The reply batch the handle was issued with still lands, and the overlapped
    // step is not dispatched a second time by the reply path.
    let ExecutionOutcome::Complete(run) = store
        .resume(
            SCOPE,
            &handle,
            vec![reply("scan")],
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap()
    else {
        panic!("expected completion after the reply");
    };
    assert_eq!(receipt_ids(&run.receipts), ["apply", "prune", "scan"]);
    assert_eq!(
        effects(directory.path()),
        ["apply"],
        "the effect happened once"
    );
    assert_eq!(
        run.receipts
            .iter()
            .find(|receipt| receipt.operation_id == "prune")
            .unwrap()
            .output["kept"],
        json!([5, 3]),
        "the overlapped receipt is the run's result for that step"
    );
    assert_eq!(
        run.resolved_inputs["prune"],
        json!({ "rows": [5, 1, 3], "predicate": { "op": ">", "value": 1 } }),
        "the overlapped binding went through the run's binding path"
    );
}

/// Dispatch is restricted to explicitly pure built-in operations served by the
/// shipped registry: a host route, a model route and work still waiting on the
/// outstanding reply are all excluded.
#[test]
fn an_overlap_dispatches_only_ready_pure_built_in_work() {
    let directory = tempfile::tempdir().unwrap();
    let (store, registry, handle) = frontier(
        directory.path(),
        vec![
            synthesis("scan"),
            filter("prune", &[5, 1, 3], &[]),
            effect("apply"),
            modelled_filter("modelled"),
            filter("waiting", &[9, 1], &["scan"]),
            filter("unblocked_after_issue", &[2], &["prune"]),
        ],
        BudgetLimits::default(),
    );

    let progress = store.advance_ready_cpu(SCOPE, &handle, limit(8)).unwrap();
    assert_eq!(
        committed_ids(&progress),
        ["prune"],
        "only the shipped pure arm advances early"
    );
    assert_eq!(
        deferred_map(&progress),
        [
            ("apply", "impure:CodeExec".to_string()),
            ("modelled", "route_not_shipped:CheapModel".to_string()),
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>()
    );
    // `waiting` is not ready at this frontier, so it is not offered at all - and
    // it gets no early receipt either.
    assert!(!progress
        .deferred
        .iter()
        .any(|work| work.operation_id == "waiting"));
    assert_eq!(
        effects(directory.path()),
        Vec::<String>::new(),
        "the host's sandbox is never reached by an overlap"
    );
    let later = store.advance_ready_cpu(SCOPE, &handle, limit(8)).unwrap();
    assert!(later.receipts.is_empty());
    assert_eq!(
        deferred_map(&later)["unblocked_after_issue"],
        "not_frontier",
        "a completed overlap does not widen what the issued frontier can dispatch"
    );

    // The reply path still owns what the overlap excluded, and repeats nothing.
    let ExecutionOutcome::Complete(run) = store
        .resume(
            SCOPE,
            &handle,
            vec![reply("scan")],
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap()
    else {
        panic!("expected completion after the reply");
    };
    assert_eq!(
        receipt_ids(&run.receipts),
        [
            "apply",
            "modelled",
            "prune",
            "scan",
            "unblocked_after_issue",
            "waiting"
        ]
    );
    assert_eq!(
        effects(directory.path()),
        ["apply"],
        "one effect, no replay"
    );
}

/// Work an append declared is unstarted, not outstanding: CO-RUN-03 promises it
/// runs only after the correlated replies arrive, so an overlap leaves it alone.
#[test]
fn an_overlap_does_not_run_appended_work_early() {
    let directory = tempfile::tempdir().unwrap();
    let (store, registry, handle) = frontier(
        directory.path(),
        vec![synthesis("scan"), filter("prune", &[5, 1, 3], &[])],
        BudgetLimits::default(),
    );
    let appended = store
        .append(
            SCOPE,
            &handle,
            &json!({ "operations": [{
                "operation_id": "recheck",
                "kind": "predicate_filter",
                "input_key": { "rows": [9, 1], "predicate": { "op": ">", "value": 4 } },
                "dependencies": [],
            }] }),
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap();
    let grown = appended.request_state;

    let progress = store.advance_ready_cpu(SCOPE, &grown, limit(8)).unwrap();
    assert_eq!(
        committed_ids(&progress),
        ["prune"],
        "the frontier's own ready work overlaps; the append's does not"
    );
    assert_eq!(
        progress.deferred,
        [DeferredWork {
            operation_id: "recheck".to_string(),
            reason: DeferredReason::NotFrontier,
        }]
    );

    // The appended work still runs, just not before the replies it waits on:
    // exactly the CO-RUN-03 boundary, undisturbed by the overlap.
    let ExecutionOutcome::Complete(run) = store
        .resume(
            SCOPE,
            &grown,
            vec![reply("scan")],
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap()
    else {
        panic!("expected completion after the reply");
    };
    assert_eq!(receipt_ids(&run.receipts), ["prune", "recheck", "scan"]);
}

/// A bound the caller sets is respected rather than silently exceeded, and a step
/// its own quality policy already refused is never dispatched anywhere.
#[test]
fn an_overlap_honours_its_bound_and_skips_blocked_work() {
    let directory = tempfile::tempdir().unwrap();
    let (store, registry, handle) = frontier(
        directory.path(),
        vec![
            synthesis("scan"),
            filter("first", &[5, 1, 3], &[]),
            filter("second", &[7, 1], &[]),
            blocked_filter("guarded"),
        ],
        BudgetLimits::default(),
    );

    let progress = store.advance_ready_cpu(SCOPE, &handle, limit(1)).unwrap();
    assert_eq!(
        committed_ids(&progress),
        ["first"],
        "one bound, one committed step"
    );
    assert_eq!(
        deferred_map(&progress),
        [
            ("second", "limit_reached".to_string()),
            ("guarded", "quality_blocked:quality".to_string()),
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>()
    );

    // A later call picks up exactly what the bound deferred, and the blocked
    // step is still reported rather than dispatched.
    let follow_up = store.advance_ready_cpu(SCOPE, &handle, limit(4)).unwrap();
    assert_eq!(committed_ids(&follow_up), ["second"]);
    assert_eq!(
        deferred_map(&follow_up),
        [("guarded", "quality_blocked:quality".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>()
    );
    assert_eq!(pending_ids(&store, &handle, SCOPE), ["scan"]);

    // The reply path still refuses the run under the blocked step's own policy,
    // and the overlapped work is not repeated.
    let ExecutionOutcome::Blocked(failure) = store
        .resume(
            SCOPE,
            &handle,
            vec![reply("scan")],
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap()
    else {
        panic!("expected the quality policy to refuse the run");
    };
    let ExecutionError::QualityPolicy { blocked_operations } = failure.error else {
        panic!("expected a quality refusal, received {:?}", failure.error);
    };
    assert_eq!(blocked_operations.len(), 1);
    assert_eq!(blocked_operations[0].operation_id, "guarded");
    assert_eq!(
        failure
            .run
            .receipts
            .iter()
            .filter(|receipt| receipt.operation_id == "first")
            .count(),
        1,
        "the overlapped step keeps its single receipt"
    );
    assert_eq!(
        failure
            .run
            .receipts
            .iter()
            .filter(|receipt| receipt.operation_id == "second")
            .count(),
        1
    );
}

/// Overlapping spends the run's shared budget through the run's own reservation
/// path, so it cannot buy a call the run's limits already refused.
#[test]
fn an_overlap_accounts_against_the_run_budget() {
    let directory = tempfile::tempdir().unwrap();
    let limits = BudgetLimits {
        max_calls: Some(2),
        ..BudgetLimits::default()
    };
    let (store, registry, handle) = frontier(
        directory.path(),
        vec![
            synthesis("scan"),
            filter("prune", &[5, 1, 3], &[]),
            filter("extra", &[9, 1], &[]),
        ],
        limits.clone(),
    );

    // The outstanding model request already holds one of the run's two calls.
    let progress = store.advance_ready_cpu(SCOPE, &handle, limit(4)).unwrap();
    assert_eq!(
        committed_ids(&progress),
        ["prune"],
        "the remaining call goes to the overlapped step"
    );
    assert_eq!(
        deferred_map(&progress),
        [("extra", "budget_refused:calls".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>()
    );

    let snapshot = progress.budget.as_ref().expect("the run carries a budget");
    let states: BTreeMap<&str, ReservationState> = snapshot
        .reservations
        .iter()
        .map(|record| (record.reservation.operation_id.as_str(), record.state))
        .collect();
    assert_eq!(
        states,
        [
            ("prune", ReservationState::Reconciled),
            ("scan", ReservationState::InFlight)
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>(),
        "the overlapped hold is reconciled and the model hold stays in flight"
    );

    // A refused step holds nothing and records nothing, so the reply path meets
    // the same exhausted limit: overlapping cannot manufacture a call.
    let ExecutionOutcome::Blocked(failure) = store
        .resume(
            SCOPE,
            &handle,
            vec![reply("scan")],
            &registry,
            &planner(limits),
        )
        .unwrap()
    else {
        panic!("the exhausted call limit must still refuse the run");
    };
    let ExecutionError::Budget {
        operation_id,
        error,
        ..
    } = failure.error
    else {
        panic!("expected a budget refusal, received {:?}", failure.error);
    };
    assert_eq!(operation_id, "extra");
    assert_eq!(
        error,
        BudgetError::AllowanceExceeded {
            axis: "calls".to_string(),
            remaining: 0.0,
            requested: 1.0,
        }
    );
    assert_eq!(
        receipt_ids(&failure.run.receipts),
        ["extra", "prune", "scan"]
    );
    assert!(!failure.run.resolved_inputs.contains_key("extra"));
}

/// A restarted process reads the committed overlap off disk and recomputes
/// nothing that already produced a durable receipt.
#[test]
fn a_restarted_process_overlaps_nothing_it_already_committed() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let store = FileCheckpointStore::open(Path::new(&root).join("checkpoints")).unwrap();
        let handle = fs::read_to_string(Path::new(&root).join("handle")).unwrap();
        let progress = store.advance_ready_cpu(SCOPE, &handle, limit(4)).unwrap();
        assert_eq!(committed_ids(&progress), ["prune"]);
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let (_store, _, handle) = frontier(
        directory.path(),
        vec![
            synthesis("scan"),
            filter("prune", &[5, 1, 3], &[]),
            effect("apply"),
        ],
        BudgetLimits::default(),
    );
    fs::write(directory.path().join("handle"), &handle).unwrap();
    invoke_child(
        directory.path(),
        "a_restarted_process_overlaps_nothing_it_already_committed",
        0,
    );

    // A fresh store over the same directory sees the receipts the first process
    // committed, and dispatches nothing already accounted for.
    let reopened = FileCheckpointStore::open(directory.path().join("checkpoints")).unwrap();
    assert_eq!(pending_ids(&reopened, &handle, SCOPE), ["scan"]);
    let progress = reopened
        .advance_ready_cpu(SCOPE, &handle, limit(4))
        .unwrap();
    assert!(
        progress.receipts.is_empty(),
        "the overlapped step is not recomputed after a restart"
    );
    assert_eq!(
        deferred_map(&progress),
        [("apply", "impure:CodeExec".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>()
    );

    // A call that records nothing writes nothing: the frontier stands exactly
    // where the restarted host left it.
    let state = reopened.status(SCOPE, &handle).unwrap();
    let _ = reopened
        .advance_ready_cpu(SCOPE, &handle, limit(4))
        .unwrap();
    assert_eq!(reopened.status(SCOPE, &handle).unwrap(), state);

    // The reply path then finishes the run with one receipt per operation.
    let ExecutionOutcome::Complete(run) = reopened
        .resume(
            SCOPE,
            &handle,
            vec![reply("scan")],
            &host_registry(directory.path(), false),
            &planner(BudgetLimits::default()),
        )
        .unwrap()
    else {
        panic!("expected completion after the reply");
    };
    assert_eq!(receipt_ids(&run.receipts), ["apply", "prune", "scan"]);
    assert_eq!(
        effects(directory.path()),
        ["apply"],
        "the restarted host saw no extra effect"
    );
}

/// A crash after dispatch admission keeps the committed overlap and refunds no
/// effect: the interrupted boundary still refuses continuation, overlap included.
#[test]
fn a_crash_after_admission_keeps_the_committed_overlap() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = Path::new(&root);
        let store = FileCheckpointStore::open(root.join("checkpoints")).unwrap();
        let handle = fs::read_to_string(root.join("handle")).unwrap();
        // The overlap commits, then the reply path dies inside the host effect.
        let progress = store.advance_ready_cpu(SCOPE, &handle, limit(4)).unwrap();
        assert_eq!(committed_ids(&progress), ["prune"]);
        store
            .resume(
                SCOPE,
                &handle,
                vec![reply("scan")],
                &host_registry(root, true),
                &planner(BudgetLimits::default()),
            )
            .unwrap();
        panic!("the child must die during the effectful dispatch");
    }

    let directory = tempfile::tempdir().unwrap();
    let (store, _, handle) = frontier(
        directory.path(),
        vec![
            synthesis("scan"),
            filter("prune", &[5, 1, 3], &[]),
            effect("apply"),
        ],
        BudgetLimits::default(),
    );
    fs::write(directory.path().join("handle"), &handle).unwrap();
    invoke_child(
        directory.path(),
        "a_crash_after_admission_keeps_the_committed_overlap",
        61,
    );
    // The overlapped receipt survived the process loss with the frontier's
    // accounting intact, and the effect happened exactly once.
    let CheckpointStatus::Interrupted(progress) = store.status(SCOPE, &handle).unwrap() else {
        panic!("a crash after admission must preserve the interrupted dispatch");
    };
    assert_eq!(receipt_ids(&progress.receipts), ["prune", "scan"]);
    assert_eq!(effects(directory.path()), ["apply"]);

    // Neither the reply path nor an overlap advance repeats the interrupted run.
    let reopened = FileCheckpointStore::open(directory.path().join("checkpoints")).unwrap();
    assert_eq!(
        reopened.advance_ready_cpu(SCOPE, &handle, limit(4)).err(),
        Some(OverlapCheckpointError::Checkpoint(
            CheckpointError::Interrupted
        ))
    );
    assert_eq!(
        reopened
            .resume(
                SCOPE,
                &handle,
                vec![reply("scan")],
                &host_registry(directory.path(), false),
                &planner(BudgetLimits::default())
            )
            .err(),
        Some(CheckpointError::Interrupted)
    );
    assert_eq!(effects(directory.path()), ["apply"], "no second effect");
}

fn invoke_child(root: &Path, test: &str, exit_code: i32) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(CHILD_ROOT, root)
        .spawn()
        .unwrap();
    let status = child.wait_timeout(Duration::from_secs(60)).unwrap();
    if status.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert_eq!(status.and_then(|status| status.code()), Some(exit_code));
}

/// Only the current pending frontier can overlap. A handle a reply or an append
/// superseded stays refused, so stale acceptance is not widened here.
#[test]
fn an_overlap_refuses_anything_that_is_not_the_current_pending_frontier() {
    let directory = tempfile::tempdir().unwrap();
    let (store, registry, handle) = frontier(
        directory.path(),
        vec![synthesis("scan"), filter("prune", &[5, 1, 3], &[])],
        BudgetLimits::default(),
    );

    // An append advances the revision, and the handle it superseded is refused.
    let grown = store
        .append(
            SCOPE,
            &handle,
            &json!({ "operations": [{
                "operation_id": "recheck",
                "kind": "predicate_filter",
                "input_key": { "rows": [9, 1], "predicate": { "op": ">", "value": 4 } },
                "dependencies": [],
            }] }),
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap()
        .request_state;
    assert_eq!(
        store.advance_ready_cpu(SCOPE, &handle, limit(4)).err(),
        Some(OverlapCheckpointError::Checkpoint(CheckpointError::Stale)),
        "a handle an append superseded must not dispatch here"
    );

    // A finished run has nothing outstanding to overlap.
    let ExecutionOutcome::Complete(_) = store
        .resume(
            SCOPE,
            &grown,
            vec![reply("scan")],
            &registry,
            &planner(BudgetLimits::default()),
        )
        .unwrap()
    else {
        panic!("expected completion");
    };
    assert_eq!(
        store.advance_ready_cpu(SCOPE, &grown, limit(4)).err(),
        Some(OverlapCheckpointError::Checkpoint(CheckpointError::Stale))
    );
}

/// A checkpoint recorded before overlap provenance existed is refused rather
/// than over-dispatched: without the recorded request set, work an append
/// declared cannot be told apart from frontier work, so the run advances only
/// through the reply path it already had.
#[test]
fn a_frontier_without_overlap_provenance_is_refused_not_widened() {
    let directory = tempfile::tempdir().unwrap();
    let store = FileCheckpointStore::open(directory.path().join("checkpoints")).unwrap();
    let registry = host_registry(directory.path(), false);
    let planner = planner(BudgetLimits::default());
    let ExecutionOutcome::PendingSynthesis(pending) = execute_until_synthesis_with(
        vec![synthesis("scan"), filter("prune", &[5, 1, 3], &[])],
        None,
        planner.config.clone(),
        &registry,
        &planner,
    ) else {
        panic!("expected a synthesis frontier");
    };
    // Re-encode the same frontier the way a pre-overlap build would have: drop
    // the request set and restore the integrity digest.
    let mut envelope: Value = serde_json::from_str(&pending.request_state).unwrap();
    let legacy = envelope["state"]
        .as_object_mut()
        .unwrap()
        .remove("frontier_operations");
    assert!(legacy.is_some(), "the frontier must record its request set");
    envelope["digest"] = json!(stable_hash(&envelope["state"]));
    let handle = store
        .save(
            SCOPE,
            PendingSynthesis {
                requests: pending.requests,
                request_state: envelope.to_string(),
            },
        )
        .unwrap()
        .request_state;

    assert_eq!(
        store.advance_ready_cpu(SCOPE, &handle, limit(4)).err(),
        Some(OverlapCheckpointError::Overlap(
            OverlapError::NotOverlappable
        )),
        "an unattributable frontier gets no early work"
    );
    // The refusal is the whole effect: the frontier still advances normally.
    assert_eq!(pending_ids(&store, &handle, SCOPE), ["scan"]);
    let ExecutionOutcome::Complete(run) = store
        .resume(SCOPE, &handle, vec![reply("scan")], &registry, &planner)
        .unwrap()
    else {
        panic!("expected completion after the reply");
    };
    assert_eq!(
        receipt_ids(&run.receipts),
        ["prune", "scan"],
        "the reply path still runs the ready work a refused overlap left alone"
    );
}

/// The store's own refusals stay separate from the overlap's, and the overlap
/// refusal is portable the way the rest of the checkpoint taxonomy is.
#[test]
fn an_overlap_refusal_keeps_the_store_taxonomy_apart() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _registry, handle) = frontier(
        directory.path(),
        vec![synthesis("scan"), filter("prune", &[5, 1, 3], &[])],
        BudgetLimits::default(),
    );

    assert_eq!(
        store
            .advance_ready_cpu(SCOPE, "not-a-handle", limit(4))
            .err(),
        Some(OverlapCheckpointError::Checkpoint(
            CheckpointError::InvalidHandle
        ))
    );
    assert_eq!(
        store
            .advance_ready_cpu("another-scope", &handle, limit(4))
            .err(),
        Some(OverlapCheckpointError::Checkpoint(
            CheckpointError::ScopeMismatch
        ))
    );

    // A store refusal reads exactly as it does everywhere else.
    let wrapped = OverlapCheckpointError::from(CheckpointError::Busy);
    assert_eq!(wrapped.to_string(), CheckpointError::Busy.to_string());

    let error = OverlapCheckpointError::Overlap(OverlapError::NotOverlappable);
    assert_eq!(error.to_string(), OverlapError::NotOverlappable.to_string());
    let wire = serde_json::to_value(&error).unwrap();
    assert_eq!(wire["code"], json!("overlap"));
    assert_eq!(wire["detail"]["code"], json!("not_overlappable"));
    assert_eq!(
        serde_json::from_value::<OverlapCheckpointError>(wire).unwrap(),
        error,
        "an overlap refusal survives the wire"
    );
}
