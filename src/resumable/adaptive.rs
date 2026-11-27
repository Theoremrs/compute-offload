//! Bounded adaptive fragments at a synthesis checkpoint (CO-RUN-03, T15).
//!
//! An investigator that finds a contradiction or a missing source must be able
//! to add unstarted work to a live inquiry. This module is the pure half of
//! that: it takes the opaque state behind a checkpoint plus one host-authorized
//! operation fragment and returns the next state. It never opens storage,
//! never reserves budget and never dispatches an executor.
//! [`crate::resumable::checkpoint::FileCheckpointStore::append`] owns the
//! authenticated scope, the current-revision check and the durable commit, so
//! a stale or duplicate revision cannot reach this function twice.
//!
//! The fragment uses the same `{"operations": [...]}` emission form as
//! [`crate::decompose`], so identity, dependency, binding, kind and quality
//! validation is one rule shared with initial decomposition, and a rejection is
//! the operation contract's own [`DecomposeError`] rather than a copy of it.
//! Because the whole DAG is re-validated, an append also attests to the
//! operations already in the run. The fragment can bind from those operations
//! but cannot replace their identities. A run whose existing operations fall
//! outside the operation contract cannot grow.
//!
//! Re-planning routes the *new* operations only. Steps the run already decided
//! on - finished, dispatched or merely declared - are carried into the next
//! revision verbatim, so a host whose cache or learned runtime changed between
//! calls cannot quietly re-route pending work through an append.
//!
//! What is deliberately absent here: replacing or cancelling declared work
//! (supersede), semantic-worker or code-execution routes, capability grants,
//! budget reservations, and any authority for a client to extend a run on its
//! own. Appended work runs only after the outstanding frontier's replies are
//! correlated, under the run's existing budget and scope.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::decompose::{validate_operation_dag, DecomposeError};
use crate::executors::ExecutorRegistry;
use crate::{
    CostSummary, OffloadPlan, Operation, OperationKind, OperationPlanner, PlannedOperation,
};

use super::checkpoint::CheckpointError;
use super::{decode_state, encode_state, ResumeError, ResumeState};

/// Why [`crate::resumable::checkpoint::FileCheckpointStore::append`] refused.
///
/// The two sources of a refusal stay apart: `Checkpoint` is the store's own
/// taxonomy (handle, scope, lock, revision, record, storage), untouched by the
/// append API, and `Append` is the fragment diagnostic. A host that already
/// handles checkpoint errors keeps handling them; a host that cares about *why*
/// a fragment was refused matches the append arm.
#[derive(Clone, Debug, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum AppendCheckpointError {
    #[error(transparent)]
    Checkpoint(CheckpointError),
    #[error(transparent)]
    Append(AppendError),
}

impl From<CheckpointError> for AppendCheckpointError {
    fn from(error: CheckpointError) -> Self {
        Self::Checkpoint(error)
    }
}

impl From<AppendError> for AppendCheckpointError {
    fn from(error: AppendError) -> Self {
        Self::Append(error)
    }
}

/// Most operations one append may introduce. A fragment is an incremental
/// inquiry, not a second plan.
pub const MAX_APPEND_OPERATIONS: usize = 16;
/// Most operations one checkpoint may hold after repeated appends. Every
/// append re-validates and re-plans the whole DAG, so this bounds the work a
/// long investigation can accumulate in one run.
pub const MAX_TOTAL_OPERATIONS: usize = 128;
/// Largest serialized fragment a host may submit for one append.
pub const MAX_APPEND_BYTES: usize = 256 * 1024;

/// How an operation already present in the run stands with respect to work
/// that an append must not disturb.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExistingOperation {
    /// A receipt was recorded for it, so its outcome is committed and any
    /// effect it had is already done.
    Completed,
    /// It belongs to the outstanding frontier, so its request is already sent.
    Dispatched,
    /// It is declared but unstarted. Superseding it is a separate operation;
    /// an append never replaces it.
    Unstarted,
}

/// Why the fragment itself was refused. Every refusal leaves the checkpoint
/// state untouched; nothing was dispatched and no revision was consumed.
///
/// A store-level refusal (revision, scope, lock, storage) is not reported here:
/// [`AppendCheckpointError`] keeps the two sources apart instead of nesting a
/// checkpoint error inside an append one.
///
/// Carrying the operation contract's own [`DecomposeError`] is what makes this
/// diagnostic `Serialize` and `PartialEq` only: a rejected quality floor is an
/// `f64`, so it is neither comparable by `Eq` nor portable by `Deserialize`.
/// Match the variant you care about, exactly as a host does when decomposing.
#[derive(Clone, Debug, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum AppendError {
    /// The checkpoint state failed its own integrity or version check.
    #[error("checkpoint state rejected the append: {0}")]
    State(ResumeError),
    /// The DAG formed by the existing operations plus the fragment failed the
    /// shared operation contract. Index-bearing diagnostics address the union,
    /// whose existing operations come first in their recorded order.
    #[error("the appended DAG failed the operation contract: {0}")]
    Contract(DecomposeError),
    /// The fragment declares more than [`MAX_APPEND_OPERATIONS`] operations.
    #[error("fragment declares {given} operations; one append may add at most {limit}")]
    TooManyOperations { limit: usize, given: usize },
    /// The run would hold more than [`MAX_TOTAL_OPERATIONS`] operations.
    #[error(
        "the run already holds {existing} operations; adding {given} exceeds the \
         {limit}-operation bound on an adaptive run"
    )]
    TooManyOperationsOverall {
        limit: usize,
        existing: usize,
        given: usize,
    },
    /// The serialized fragment exceeds [`MAX_APPEND_BYTES`].
    #[error("fragment is {given} bytes; one append may submit at most {limit}")]
    FragmentTooLarge { limit: usize, given: usize },
    /// The fragment reuses an operation identity that already exists in the
    /// run, so it would replace work rather than add unstarted work.
    #[error(fmt = existing_operation)]
    OperationExists {
        operation_id: String,
        status: ExistingOperation,
    },
    /// The kind carries an effect a checkpoint append cannot authorize.
    #[error(
        "operation '{operation_id}' has kind '{}', which carries effects a \
         checkpoint append cannot authorize",
        kind_name(kind)
    )]
    ImpureOperation {
        operation_id: String,
        kind: OperationKind,
    },
    /// No executor the host admitted to this run can serve the kind, so the
    /// fragment would add a route the run was never granted.
    #[error(
        "no executor admitted to this run serves kind '{}' for '{operation_id}'; \
         appending it would add a route the host never granted",
        kind_name(kind)
    )]
    UnadmittedRoute {
        operation_id: String,
        kind: OperationKind,
    },
}

/// The refusal for a fragment reusing an identity, worded by what the
/// existing operation already is.
fn existing_operation(
    operation_id: &str,
    status: &ExistingOperation,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    match status {
        ExistingOperation::Completed => write!(
            f,
            "operation '{operation_id}' already has a receipt; an append cannot \
             replace recorded work"
        ),
        ExistingOperation::Dispatched => write!(
            f,
            "operation '{operation_id}' is already dispatched in the outstanding \
             frontier"
        ),
        ExistingOperation::Unstarted => write!(
            f,
            "operation '{operation_id}' is already declared in the run; superseding \
             unstarted work is not an append"
        ),
    }
}

fn kind_name(kind: &OperationKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "<unprintable>".to_owned())
}

/// Whether appending this kind can be reduced to recomputation over declared
/// inputs and results already in the run. The match is exhaustive so a new
/// operation kind has to be classified deliberately rather than inheriting
/// append rights.
fn is_appendable(kind: &OperationKind) -> bool {
    match kind {
        // A model request has no external effect. Its cost is admitted by the
        // frontier reservation when it becomes ready, never here.
        OperationKind::NeuralSynthesis => true,
        // Exact recomputation over declared inputs and prior results.
        OperationKind::PredicateFilter
        | OperationKind::DatalogDerivation
        | OperationKind::ProbabilisticReliability
        | OperationKind::ConstraintCheck
        | OperationKind::ConstraintOptimize
        | OperationKind::GraphPageRank
        | OperationKind::GraphCommunity
        | OperationKind::GraphShortestPath
        | OperationKind::SetIntersection
        | OperationKind::AdamicAdar
        | OperationKind::NumericCalculation
        | OperationKind::EqualityRewrite
        | OperationKind::UnarySynthesis
        | OperationKind::VerificationCheck
        | OperationKind::CodeSynthesisSurrogate => true,
        // Host-sandboxed execution can observe or change state outside the run.
        // bounding it is the open CO-RUN-07 gate, so an append never grants it.
        OperationKind::CodeExec => false,
        // Only Theorem can authorize reads of its live context.
        OperationKind::ContextQuery | OperationKind::ContextRecall => false,
    }
}

/// Append one host-authorized fragment to the opaque state behind a synthesis
/// checkpoint, returning the next state.
///
/// The outstanding frontier is preserved exactly: pending requests, pending
/// reservations, recorded receipts, resolved inputs, calibration samples,
/// budget snapshot, planner configuration and scope stay as they were.
///
/// The whole DAG is re-validated and re-planned so the appended operations get
/// routes and cost entries, but only the *new* steps join the plan: every step
/// the run already has - finished, dispatched or declared - is carried over
/// verbatim, with its selected route, output contract and ledger entry. A host
/// whose cache gained an entry, or whose learned runtime or cost observations
/// changed since the frontier opened, therefore cannot re-route existing work
/// through an append. Rewrites are kept only when they describe new work
/// exclusively, and plan totals are recomputed from the resulting steps.
///
/// `planner` supplies the host's live cache and learned runtime; its config is
/// ignored in favour of the configuration the run was started with, exactly as
/// in [`crate::resumable::resume_plan_with`]. `registry` is used only to test
/// which kinds the host has admitted; no executor runs here.
pub fn append_fragment(
    request_state: &str,
    fragment: &Value,
    registry: &ExecutorRegistry,
    planner: &OperationPlanner,
) -> Result<String, AppendError> {
    let mut state = decode_state(request_state).map_err(AppendError::State)?;
    let incoming = incoming_operations(fragment)?;
    check_fragment_bounds(&state, fragment, incoming.len())?;
    let existing_ids = check_new_identities(&state, &incoming)?;

    // One DAG, one contract: existing operations first, then the fragment.
    let mut declared: Vec<Value> = state
        .operations
        .iter()
        .map(|operation| serde_json::to_value(operation).expect("`Operation` serializes"))
        .collect();
    declared.extend(incoming);
    let operations = validate_operation_dag(&json!({ "operations": declared }))
        .map_err(AppendError::Contract)?;
    check_admitted(&operations, &existing_ids, registry)?;

    let planner = OperationPlanner {
        config: state.config.clone(),
        cache: planner.cache.clone(),
        runtime: planner.runtime.clone(),
    };
    let union = planner.plan(operations.clone());
    merge_new_steps(&mut state, union);
    state.operations = operations;
    Ok(encode_state(&state))
}

/// The fragment's declared operations. Shape diagnostics come from the same
/// validator the decompose layer uses, with indices addressing the fragment
/// alone.
fn incoming_operations(fragment: &Value) -> Result<Vec<Value>, AppendError> {
    match fragment.get("operations").and_then(Value::as_array) {
        Some(incoming) if !incoming.is_empty() => Ok(incoming.clone()),
        _ => Err(AppendError::Contract(
            validate_operation_dag(fragment)
                .err()
                .unwrap_or(DecomposeError::EmptyOperations),
        )),
    }
}

/// Refuse a fragment that is too long, too large, or would overfill the run.
fn check_fragment_bounds(
    state: &ResumeState,
    fragment: &Value,
    given: usize,
) -> Result<(), AppendError> {
    if given > MAX_APPEND_OPERATIONS {
        return Err(AppendError::TooManyOperations {
            limit: MAX_APPEND_OPERATIONS,
            given,
        });
    }
    let existing = state.operations.len();
    if existing + given > MAX_TOTAL_OPERATIONS {
        return Err(AppendError::TooManyOperationsOverall {
            limit: MAX_TOTAL_OPERATIONS,
            existing,
            given,
        });
    }
    let bytes = fragment.to_string().len();
    if bytes > MAX_APPEND_BYTES {
        return Err(AppendError::FragmentTooLarge {
            limit: MAX_APPEND_BYTES,
            given: bytes,
        });
    }
    Ok(())
}

/// Refuse a fragment reusing an identity the run already holds, returning
/// the run's identities.
///
/// The validator trims identities before comparing them and only treats a
/// non-empty name as an identity, so this refusal has to look the fragment
/// up the same way; an unnamed operation is the contract's to reject.
fn check_new_identities(
    state: &ResumeState,
    incoming: &[Value],
) -> Result<BTreeSet<String>, AppendError> {
    let existing_ids: BTreeSet<String> = state
        .operations
        .iter()
        .map(|operation| operation.operation_id.clone())
        .collect();
    for declared in incoming
        .iter()
        .filter_map(|operation| operation.get("operation_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|declared| !declared.is_empty())
    {
        if let Some(operation_id) = existing_ids.get(declared) {
            return Err(AppendError::OperationExists {
                operation_id: operation_id.clone(),
                status: started_status(state, operation_id),
            });
        }
    }
    Ok(existing_ids)
}

/// Refuse new work that carries effects or needs a route the host never
/// admitted. A model route is served by the frontier reply path, not the
/// registry.
fn check_admitted(
    operations: &[Operation],
    existing_ids: &BTreeSet<String>,
    registry: &ExecutorRegistry,
) -> Result<(), AppendError> {
    for operation in operations
        .iter()
        .filter(|operation| !existing_ids.contains(&operation.operation_id))
    {
        if !is_appendable(&operation.kind) {
            return Err(AppendError::ImpureOperation {
                operation_id: operation.operation_id.clone(),
                kind: operation.kind.clone(),
            });
        }
        if operation.kind != OperationKind::NeuralSynthesis
            && registry.executor_for(&operation.kind).is_none()
        {
            return Err(AppendError::UnadmittedRoute {
                operation_id: operation.operation_id.clone(),
                kind: operation.kind.clone(),
            });
        }
    }
    Ok(())
}

/// Join the re-planned DAG's new steps to the run's plan.
fn merge_new_steps(state: &mut ResumeState, union: OffloadPlan) {
    let planned: BTreeSet<String> = state
        .plan
        .steps
        .iter()
        .map(|step| step.operation.operation_id.clone())
        .collect();
    // New work only. Every step the run already has - finished, dispatched or
    // declared - is carried over verbatim, so a cache entry, learned route or
    // cost observation that appeared since the frontier opened cannot re-select
    // an executor or change an output contract for it. Re-planning the whole DAG
    // is still what prices the new operations, because their inputs may bind
    // from filters the run already plans.
    let fresh: Vec<PlannedOperation> = union
        .steps
        .into_iter()
        .filter(|step| !planned.contains(&step.operation.operation_id))
        .collect();
    // The initial plan recorded one ledger entry per operation it contained, and
    // an appended identity is refused above, so these entries can only describe
    // new work: the savings account grows without displacing what an earlier
    // revision recorded.
    state
        .ledger
        .entries
        .extend(fresh.iter().map(|step| step.ledger_entry.clone()));
    let appended_ids: BTreeSet<String> = fresh
        .iter()
        .map(|step| step.operation.operation_id.clone())
        .collect();
    let graph_version = state.plan.graph_version;
    let mut steps = std::mem::take(&mut state.plan.steps);
    steps.extend(fresh);
    // A rewrite that names an existing operation describes a decision the run
    // already made and still keeps, so only rewrites about new work exclusively
    // are recorded.
    let mut rewrites = std::mem::take(&mut state.plan.rewrites);
    rewrites.extend(union.rewrites.into_iter().filter(|rewrite| {
        !rewrite.operation_ids.is_empty()
            && rewrite
                .operation_ids
                .iter()
                .all(|operation_id| appended_ids.contains(operation_id))
    }));
    let totals = steps
        .iter()
        .fold(CostSummary::default(), |mut totals, step| {
            totals.add(step.baseline.cost, step.selected.cost);
            totals
        });
    state.plan = OffloadPlan {
        graph_version,
        steps,
        rewrites,
        totals,
    };
}

/// How far one operation already recorded in the run has progressed.
fn started_status(state: &ResumeState, operation_id: &str) -> ExistingOperation {
    if state
        .receipts
        .iter()
        .any(|receipt| receipt.operation_id == operation_id)
    {
        ExistingOperation::Completed
    } else if state
        .pending_operation_ids
        .iter()
        .any(|pending| pending == operation_id)
    {
        ExistingOperation::Dispatched
    } else {
        ExistingOperation::Unstarted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::ExecutorRegistry;
    use crate::resumable::checkpoint::CheckpointError;
    use crate::{
        CacheLookupStatus, CostEstimate, InMemoryComputationCache, Operation, OperationKind,
        PlannerConfig,
    };

    fn frontier() -> (String, ResumeState) {
        let filter = Operation {
            input_key: json!({ "rows": [1, 2, 3], "predicate": { "op": ">", "value": 1 } }),
            ..Operation::new("prune", OperationKind::PredicateFilter)
        };
        // `prune` runs before the frontier opens, so the checkpoint behind this
        // handle holds one finished receipt and one dispatched request.
        let scan = Operation {
            dependencies: vec!["prune".to_string()],
            ..Operation::new("scan", OperationKind::NeuralSynthesis)
        };
        let outcome = super::super::execute_until_synthesis(
            vec![filter, scan],
            None,
            PlannerConfig::default(),
        );
        let super::super::ExecutionOutcome::PendingSynthesis(pending) = outcome else {
            panic!("expected a synthesis frontier");
        };
        let state = decode_state(&pending.request_state).unwrap();
        (pending.request_state, state)
    }

    fn recheck(id: &str, dependencies: &[&str]) -> Value {
        json!({
            "operation_id": id,
            "kind": "predicate_filter",
            "input_key": { "rows": [4, 5], "predicate": { "op": ">", "value": 4 } },
            "dependencies": dependencies,
        })
    }

    #[test]
    fn every_append_error_message_is_pinned() {
        let exists = |status| AppendError::OperationExists {
            operation_id: "scan".to_string(),
            status,
        };
        let cases = [
            (
                AppendError::State(ResumeError::IntegrityMismatch),
                "checkpoint state rejected the append: request state integrity check failed",
            ),
            (
                AppendError::Contract(DecomposeError::EmptyOperations),
                "the appended DAG failed the operation contract: 'operations' must not be empty",
            ),
            (
                AppendError::TooManyOperations {
                    limit: 16,
                    given: 17,
                },
                "fragment declares 17 operations; one append may add at most 16",
            ),
            (
                AppendError::TooManyOperationsOverall {
                    limit: 128,
                    existing: 120,
                    given: 9,
                },
                "the run already holds 120 operations; adding 9 exceeds the 128-operation bound \
                 on an adaptive run",
            ),
            (
                AppendError::FragmentTooLarge {
                    limit: 262144,
                    given: 262145,
                },
                "fragment is 262145 bytes; one append may submit at most 262144",
            ),
            (
                exists(ExistingOperation::Completed),
                "operation 'scan' already has a receipt; an append cannot replace recorded work",
            ),
            (
                exists(ExistingOperation::Dispatched),
                "operation 'scan' is already dispatched in the outstanding frontier",
            ),
            (
                exists(ExistingOperation::Unstarted),
                "operation 'scan' is already declared in the run; superseding unstarted work is \
                 not an append",
            ),
            (
                AppendError::ImpureOperation {
                    operation_id: "run".to_string(),
                    kind: OperationKind::CodeExec,
                },
                "operation 'run' has kind 'code_exec', which carries effects a checkpoint append \
                 cannot authorize",
            ),
            (
                AppendError::UnadmittedRoute {
                    operation_id: "rank".to_string(),
                    kind: OperationKind::GraphPageRank,
                },
                "no executor admitted to this run serves kind 'graph_page_rank' for 'rank'; \
                 appending it would add a route the host never granted",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn an_append_preserves_the_frontier_receipts_and_accounting() {
        let (request_state, before) = frontier();
        assert_eq!(
            before
                .receipts
                .iter()
                .map(|receipt| receipt.operation_id.as_str())
                .collect::<Vec<_>>(),
            ["prune"],
            "the unit scenario needs one already-finished operation"
        );
        let registry = ExecutorRegistry::with_default_cpu_arms();
        let after = decode_state(
            &append_fragment(
                &request_state,
                &json!({ "operations": [recheck("recheck", &["prune"]), recheck("confirm", &["scan"]) ] }),
                &registry,
                &OperationPlanner::new(PlannerConfig::default()),
            )
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            before.receipts, after.receipts,
            "finished work is not rebuilt"
        );
        assert_eq!(before.pending_operation_ids, after.pending_operation_ids);
        assert_eq!(before.pending_reservations, after.pending_reservations);
        assert_eq!(before.budget, after.budget);
        assert_eq!(before.config, after.config);
        assert_eq!(before.calibration_samples, after.calibration_samples);
        assert_eq!(before.resolved_inputs, after.resolved_inputs);
        assert_eq!(after.operations.len(), before.operations.len() + 2);
        assert_eq!(after.plan.steps.len(), after.operations.len());
        let ids: BTreeSet<&str> = after
            .ledger
            .entries
            .iter()
            .map(|e| e.operation_id.as_str())
            .collect();
        assert_eq!(
            ids.len(),
            after.ledger.entries.len(),
            "one entry per operation"
        );
        assert_eq!(after.ledger.entries.len(), after.operations.len());
    }

    #[test]
    fn an_append_is_deterministic_for_the_same_base_state_and_fragment() {
        let (request_state, _) = frontier();
        let registry = ExecutorRegistry::with_default_cpu_arms();
        let fragment = json!({ "operations": [recheck("recheck", &["prune"]) ] });
        let planner = OperationPlanner::new(PlannerConfig::default());
        let first = append_fragment(&request_state, &fragment, &registry, &planner).unwrap();
        let second = append_fragment(&request_state, &fragment, &registry, &planner).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn an_append_refuses_effects_duplicates_and_dangling_edges_without_changing_state() {
        let (request_state, before) = frontier();
        let registry = ExecutorRegistry::with_default_cpu_arms();
        let planner = OperationPlanner::new(PlannerConfig::default());
        let cases = [
            (
                json!({ "operations": [{ "operation_id": "apply", "kind": "code_exec", "input_key": { "script": "rm -rf /" } }] }),
                AppendError::ImpureOperation {
                    operation_id: "apply".to_string(),
                    kind: OperationKind::CodeExec,
                },
            ),
            (
                json!({ "operations": [recheck("scan", &["prune"])] }),
                AppendError::OperationExists {
                    operation_id: "scan".to_string(),
                    status: ExistingOperation::Dispatched,
                },
            ),
            (
                json!({ "operations": [recheck("prune", &["scan"])] }),
                AppendError::OperationExists {
                    operation_id: "prune".to_string(),
                    status: ExistingOperation::Completed,
                },
            ),
            (
                json!({ "operations": [recheck("later", &["ghost"])] }),
                AppendError::Contract(DecomposeError::UnknownDependency {
                    operation_id: "later".to_string(),
                    dependency: "ghost".to_string(),
                }),
            ),
            (
                json!({ "operations": [{ "operation_id": "wide", "kind": "unknown_kind" }] }),
                AppendError::Contract(DecomposeError::UnknownKind {
                    index: 2,
                    kind: "unknown_kind".to_string(),
                }),
            ),
            // An unnamed operation is not a claim on existing identity; the
            // contract rejects it, addressing the union that puts `prune` and
            // `scan` first.
            (
                json!({ "operations": [recheck("  ", &["prune"])] }),
                AppendError::Contract(DecomposeError::MissingOperationId { index: 2 }),
            ),
        ];
        for (fragment, expected) in cases {
            assert_eq!(
                append_fragment(&request_state, &fragment, &registry, &planner).err(),
                Some(expected),
                "unexpected refusal for {fragment}"
            );
        }
        assert_eq!(decode_state(&request_state).unwrap(), before);
    }

    /// The append diagnostic carries the operation contract's own rejection,
    /// not a copy of it, and the wrapper keeps a store refusal apart from a
    /// fragment refusal.
    #[test]
    fn the_append_diagnostic_carries_the_contract_rejection_unchanged() {
        let (request_state, _) = frontier();
        let registry = ExecutorRegistry::with_default_cpu_arms();
        let planner = OperationPlanner::new(PlannerConfig::default());
        let rejection = validate_operation_dag(&json!({ "operations": [{
            "operation_id": "hopeful",
            "kind": "predicate_filter",
            "quality_floor": 1.25,
        }] }))
        .expect_err("1.25 is outside [0,1]");

        let error = append_fragment(
            &request_state,
            &json!({ "operations": [{
                "operation_id": "hopeful",
                "kind": "predicate_filter",
                "quality_floor": 1.25,
            }] }),
            &registry,
            &planner,
        )
        .expect_err("an out-of-range floor must be refused");
        // The union is validated with the existing operations first, so the
        // index addresses `prune` and `scan` ahead of the fragment.
        assert_eq!(
            error,
            AppendError::Contract(DecomposeError::QualityFloorOutOfRange {
                operation_id: "hopeful".to_string(),
                floor: 1.25,
            })
        );
        assert_eq!(
            error.to_string(),
            format!("the appended DAG failed the operation contract: {rejection}"),
            "the refusal text stayed the contract's own"
        );
        // Serialize is available for a host that logs the refusal; a rejected
        // floor rides as the number the fragment declared.
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["code"], json!("contract"));
        assert_eq!(wire["detail"]["error"], json!("quality_floor_out_of_range"));
        assert_eq!(wire["detail"]["detail"]["floor"], json!(1.25));

        // The store wrapper distinguishes the two sources of a refusal.
        let fragment = AppendCheckpointError::from(error);
        assert!(matches!(
            fragment,
            AppendCheckpointError::Append(AppendError::Contract(_))
        ));
        assert_eq!(
            AppendCheckpointError::from(CheckpointError::Stale),
            AppendCheckpointError::Checkpoint(CheckpointError::Stale)
        );
        assert_eq!(
            AppendCheckpointError::Checkpoint(CheckpointError::Stale).to_string(),
            CheckpointError::Stale.to_string(),
            "a store refusal is reported exactly as elsewhere"
        );
        let append = AppendError::State(ResumeError::IntegrityMismatch);
        assert_eq!(
            AppendCheckpointError::Append(append.clone()).to_string(),
            append.to_string()
        );
        assert!(std::error::Error::source(&AppendCheckpointError::Append(append)).is_none());
        assert!(
            std::error::Error::source(&AppendCheckpointError::Checkpoint(CheckpointError::Stale))
                .is_none()
        );
    }

    /// Re-planning prices the new operations; it never re-decides existing ones.
    /// A host whose cache changed since the frontier opened is the test.
    #[test]
    fn an_append_carries_existing_steps_verbatim_when_live_services_changed() {
        let (request_state, before) = frontier();
        let registry = ExecutorRegistry::with_default_cpu_arms();
        let prune = before
            .operations
            .iter()
            .find(|operation| operation.operation_id == "prune")
            .unwrap();
        // A cache entry for the finished independent producer. The pending
        // step has a dependency, so it cannot hit the unmaterialized cache.
        let mut cache = InMemoryComputationCache::default();
        cache.put(prune, 0, json!({"answer": "cached"}), json!({}));
        let changed = OperationPlanner::new(PlannerConfig::default()).with_cache(cache);

        // Replacing the plan wholesale would give the finished step a
        // different route record even though its actual receipt cannot change.
        let replanned = changed.plan(before.operations.clone());
        let producer_before = before
            .plan
            .steps
            .iter()
            .find(|step| step.operation.operation_id == "prune")
            .unwrap();
        let producer_now = replanned
            .steps
            .iter()
            .find(|step| step.operation.operation_id == "prune")
            .unwrap();
        assert_eq!(producer_before.cache_status, CacheLookupStatus::Miss);
        assert_eq!(producer_now.cache_status, CacheLookupStatus::Fresh);

        let after = decode_state(
            &append_fragment(
                &request_state,
                &json!({ "operations": [recheck("recheck", &["scan"])] }),
                &registry,
                &changed,
            )
            .unwrap(),
        )
        .unwrap();

        // Every step the run already had is carried over unchanged, including
        // the finished filter and the pending request whose reply is owed; only
        // the new step joins, at the end.
        assert_eq!(
            after.plan.steps[..before.plan.steps.len()],
            before.plan.steps[..]
        );
        assert_eq!(after.plan.steps.len(), before.plan.steps.len() + 1);
        assert_eq!(
            after
                .plan
                .steps
                .iter()
                .map(|step| step.operation.operation_id.clone())
                .collect::<Vec<_>>(),
            ["prune", "scan", "recheck"]
        );
        // Existing ledger entries are untouched and the new one is added.
        assert_eq!(
            after.ledger.entries[..before.ledger.entries.len()],
            before.ledger.entries[..]
        );
        assert_eq!(after.ledger.entries.len(), before.ledger.entries.len() + 1);
        // The pending frontier and its reservation are still exactly as issued.
        assert_eq!(after.pending_operation_ids, before.pending_operation_ids);
        assert_eq!(after.pending_reservations, before.pending_reservations);
        assert_eq!(after.budget, before.budget);
        // Totals describe the steps the run now has, old routes included.
        let expected = after
            .plan
            .steps
            .iter()
            .fold(CostEstimate::default(), |mut sum, step| {
                sum.prompt_tokens += step.selected.cost.prompt_tokens;
                sum
            });
        assert_eq!(
            after.plan.totals.selected_prompt_tokens,
            expected.prompt_tokens
        );
        assert_eq!(
            after.plan.totals.selected_prompt_tokens,
            before.plan.totals.selected_prompt_tokens
                + after.plan.steps.last().unwrap().selected.cost.prompt_tokens,
            "the old steps keep their recorded price"
        );
    }
}
