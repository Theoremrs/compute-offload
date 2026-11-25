//! In-run overlap at a durable synthesis frontier (CO-RUN-05, T17).
//!
//! A run waiting for a model reply still has exact work it could be doing: the
//! operations that were already ready when the frontier opened. This module
//! advances a bounded subset of *that* work inside the outstanding run, so the
//! host's next reply batch lands on a plan already further along instead of
//! starting the exact tail from scratch. It is overlap inside one run, never a
//! second run: the outstanding synthesis set, its reservations and the handle
//! that names it all travel through untouched.
//!
//! ## What may run early
//!
//! A step is a candidate only when its *recorded* route is one of the crate's
//! own shipped in-process arms and its kind is pure recomputation.
//! That excludes by construction rather than by convention: host-registered
//! executors and [`OperationKind::CodeExec`] sandboxes (caller-provided code and
//! whatever it observes or changes), model routes and learned arms (no inference
//! happens here), the SMT and Aries solver processes, the semantic worker
//! processes, and cache replay - a host's live cache is not a durable input. An
//! eligible step is dispatched through the recomputation registry
//! built inside this call, and against an [`OperationPlanner`] the caller never
//! supplied, holding no cache and no learned runtime. So no caller service can
//! stand behind an early dispatch even if eligibility were ever widened.
//!
//! Candidates are further restricted to operations already ready when this
//! frontier was issued (`ResumeState::frontier_operations`). Work an
//! [`FileCheckpointStore::append`](crate::resumable::checkpoint::FileCheckpointStore::append)
//! declared is unstarted, not outstanding, and CO-RUN-03 promises it runs only
//! after the correlated replies arrive, so an overlap never advances it. The
//! outstanding synthesis set is never a candidate either: those requests were
//! already sent, and re-sending one would be a second run in the one place a
//! second run is not allowed.
//!
//! ## Revision, handles and the lock
//!
//! The store wrapper commits the new receipts, resolved inputs, ledger and
//! budget under the run's exclusive file lock at the *same* revision. A
//! revision names the pending request set, and an overlap does not change it,
//! so the handle the host already holds stays valid for the batch it was issued
//! with and nothing has to be re-issued mid-flight. Appends and reply acceptance
//! still advance the revision as before, so a handle an append or a reply
//! superseded is still refused by both, an overlap included.
//!
//! Because the revision does not move, an overlap cannot lean on it to stop a
//! replay. The frontier's own committed receipts are what keep a step from
//! running twice, which is why every call re-reads the record under the lock and
//! re-derives readiness from committed receipts rather than trusting anything a
//! caller carries in.
//!
//! ## Crash, recompute, and the cost nobody acknowledged
//!
//! A crash between an arm's return and the durable write loses that call's
//! receipts and its budget reconciliation together. After restart the record is
//! exactly what it was before the call, and the lost steps simply run again - at
//! the next overlap or on the reply path. That is safe only because every arm
//! reachable here is pure recomputation over declared inputs and recorded
//! receipts: nothing external happened, and no durable charge was left half
//! made, since reservations live in the restored in-memory ledger, so an
//! uncommitted call cannot strand an `InFlight` hold either.
//!
//! What that window does not acknowledge is *spend*. The CPU a lost call burned
//! is real and is in no durable ledger, so an overlap's cost is bounded by the
//! caller's `limit` and by the run's budget only for the calls that commit. Two
//! consequences stay open and are deliberately not claimed here: repeated
//! crash-and-retry can burn CPU the budget never sees, and there is no
//! wall-clock ceiling on an early dispatch beyond the shipped arm's own bounds -
//! CO-RUN-07's effect bounding, which this slice relies on rather than
//! implements. A host that cannot tolerate recompute spend should not overlap.
//!
//! Results are never lost after the commit: the receipts are in the record, and
//! a host that lost only the *response* reaches them again through the reply
//! path. Recalling an overlap that already committed reports the work that
//! remains, never a duplicate.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use crate::budget::{BudgetError, BudgetLedger, BudgetSnapshot};
use crate::executors::{self, ExecutionContext, ExecutionReceipt, ExecutorRegistry};
use crate::resumable::checkpoint::CheckpointError;
use crate::{ExecutorKind, OperationKind, OperationPlanner, QualityBlock};

use super::{
    decode_state, dispatch_ready_step, encode_state, ready_steps, receipts_by_id, restore_budget,
    ResumeError, ResumeState, StepRefusal,
};

/// Why [`FileCheckpointStore::advance_ready_cpu`](crate::resumable::checkpoint::FileCheckpointStore::advance_ready_cpu) refused.
///
/// The two sources stay apart, exactly as they do for an append: `Checkpoint` is
/// the store's own taxonomy (handle, scope, lock, revision, record, storage),
/// unchanged by this API, and `Overlap` is the frontier diagnostic. A host that
/// already handles checkpoint errors keeps handling them.
///
/// Unlike [`AppendCheckpointError`](crate::resumable::adaptive::AppendCheckpointError),
/// both halves here are `Eq` and `Deserialize`: nothing in the overlap refusal
/// carries a floating-point diagnostic, so the refusal stays comparable and
/// portable the way the store's own taxonomy is.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum OverlapCheckpointError {
    #[error(transparent)]
    Checkpoint(CheckpointError),
    #[error(transparent)]
    Overlap(OverlapError),
}

impl From<CheckpointError> for OverlapCheckpointError {
    fn from(error: CheckpointError) -> Self {
        Self::Checkpoint(error)
    }
}

impl From<OverlapError> for OverlapCheckpointError {
    fn from(error: OverlapError) -> Self {
        Self::Overlap(error)
    }
}

/// Why the state behind an otherwise valid handle refused an in-run overlap
/// advance. Neither refusal dispatches anything, holds budget or touches the
/// frontier; a run that cannot overlap still advances through `resume`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum OverlapError {
    /// The checkpoint state failed its own integrity or version check.
    State(ResumeError),
    /// This state carries no attributable pending frontier: either no synthesis
    /// request is outstanding (there is no wait to overlap), or the frontier was
    /// recorded before overlap provenance existed, so work an append declared
    /// cannot be told apart from frontier work. The second case is why an
    /// overlap refuses rather than dispatching "everything ready".
    NotOverlappable,
}

impl fmt::Display for OverlapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => write!(f, "the checkpoint state rejected the overlap: {error}"),
            Self::NotOverlappable => f.write_str(
                "no attributable pending synthesis frontier to overlap; advance this run through resume",
            ),
        }
    }
}

impl std::error::Error for OverlapError {}

/// Why one ready operation was not advanced by an overlap call.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "reason", content = "detail", rename_all = "snake_case")]
pub enum DeferredReason {
    /// The call's bound was already spent. The step stays ready for a later
    /// advance.
    LimitReached,
    /// The run's budget refused the hold before dispatch. No receipt, hold or
    /// dispatch was made for it, so the step is exactly as it was and the reply
    /// path still applies the run's own budget policy to it.
    BudgetRefused { error: BudgetError },
    /// An explicit quality policy had already refused this step when the
    /// frontier was planned. A blocked step is never dispatched anywhere.
    QualityBlocked { block: QualityBlock },
    /// The frontier recorded this step onto a cache, learned, model or host arm.
    /// Advancing it here would re-decide a route the run already committed to,
    /// so it stays on the reply path.
    RouteNotShipped { executor: ExecutorKind },
    /// The kind carries an effect an in-run overlap cannot authorize.
    ImpureOperation { kind: OperationKind },
    /// The operation was not ready when the frontier was issued, or an append
    /// declared it later. It waits for the correlated replies.
    NotFrontier,
}

/// Ready work an overlap call left to the reply path, with why.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DeferredWork {
    pub operation_id: String,
    pub reason: DeferredReason,
}

/// What one overlap call committed. The outstanding synthesis set is not part of
/// this: it is unchanged, and the handle the call was made with still names it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OverlapProgress {
    /// The receipts this call committed, in plan order. Empty when the frontier
    /// offered no eligible ready work, or when every candidate was refused.
    pub receipts: Vec<ExecutionReceipt>,
    /// Ready operations this call left unstarted, in plan order, each with the
    /// reason. A host that sees [`DeferredReason::LimitReached`] can advance
    /// again; the other reasons belong to the reply path.
    pub deferred: Vec<DeferredWork>,
    /// The run's budget as it stands after this call. `None` when the run
    /// carries no budget.
    pub budget: Option<BudgetSnapshot>,
}

/// One ready step's standing with respect to an overlap call: where it sits in
/// the plan, what it is called, and why it is not a candidate.
struct Candidate {
    index: usize,
    operation_id: String,
    deferred: Option<DeferredReason>,
}

/// Advance a bounded ready subset of the frontier's shipped deterministic local
/// CPU work, returning the request state to commit and what the call committed.
///
/// The state to commit is `None` when nothing was recorded, in which case the
/// frontier's durable state stands byte-for-byte and the caller must not write.
/// The outstanding synthesis requests, their reservations, the plan, the
/// configuration and the scope are never touched.
///
/// This dispatches real executors, so unlike
/// [`crate::resumable::adaptive::append_fragment`] it is not a public entry
/// point: only
/// [`FileCheckpointStore::advance_ready_cpu`](crate::resumable::checkpoint::FileCheckpointStore::advance_ready_cpu)
/// reaches it, under the run's lock, after the scope and current revision have
/// been authenticated.
pub(crate) fn advance(
    request_state: &str,
    limit: NonZeroUsize,
) -> Result<(Option<String>, OverlapProgress), OverlapError> {
    let (mut state, budget) = overlappable_state(request_state)?;

    // Services belong to the run, not to the caller: no host executor, no live
    // cache, no learned runtime. The caller-supplied registry and planner never
    // reach an early dispatch.
    let registry = ExecutorRegistry::with_recomputation_arms();
    let planner = OperationPlanner::new(state.config.clone());
    let context = ExecutionContext {
        snapshot: state.snapshot.clone(),
    };

    // Live readiness excludes already committed steps. Initial readiness
    // excludes work that this or a previous overlap made ready.
    let receipts_by_id = receipts_by_id(&state.receipts);
    let candidates = candidates(&state, &receipts_by_id);

    let mut receipts = Vec::new();
    let mut deferred = Vec::new();
    for candidate in candidates {
        let index = match admitted(candidate, receipts.len(), limit) {
            Ok(index) => index,
            Err(work) => {
                deferred.push(work);
                continue;
            }
        };
        let committed = state.receipts.len();
        match dispatch_ready_step(
            &mut state,
            index,
            &receipts_by_id,
            &registry,
            &context,
            &planner,
            budget.as_ref(),
        ) {
            // A binding failure or pre-dispatch refusal records a receipt
            // without running anything, and so does a dispatch: either way the
            // step is settled and the durable record says so.
            Ok(None) => receipts.extend(state.receipts[committed..].iter().cloned()),
            Ok(Some(_)) => unreachable!("only shipped recomputation routes overlap"),
            Err(refusal) => {
                let StepRefusal::Budget {
                    operation, error, ..
                } = *refusal
                else {
                    unreachable!("shipped recomputation routes do not admit prompts");
                };
                deferred.push(DeferredWork {
                    operation_id: operation.operation_id,
                    reason: DeferredReason::BudgetRefused { error },
                });
            }
        }
    }
    Ok(commit_progress(state, budget.as_ref(), receipts, deferred))
}

/// Decode a frontier that recorded overlap provenance, with its budget.
fn overlappable_state(
    request_state: &str,
) -> Result<(ResumeState, Option<BudgetLedger>), OverlapError> {
    let mut state = decode_state(request_state).map_err(OverlapError::State)?;
    if state.pending_operation_ids.is_empty() || state.frontier_operations.is_empty() {
        // A frontier recorded before overlap provenance existed cannot be told
        // apart from a plan an append grew, so it gets no early work at all.
        return Err(OverlapError::NotOverlappable);
    }
    let budget = restore_budget(&mut state).map_err(OverlapError::State)?;
    Ok((state, budget))
}

/// The plan index of a candidate this call may still dispatch, or why it
/// waits: its own reason, or the call's limit once `dispatched` reaches it.
fn admitted(
    candidate: Candidate,
    dispatched: usize,
    limit: NonZeroUsize,
) -> Result<usize, DeferredWork> {
    let Candidate {
        index,
        operation_id,
        deferred,
    } = candidate;
    if let Some(reason) = deferred {
        return Err(DeferredWork {
            operation_id,
            reason,
        });
    }
    if dispatched == limit.get() {
        return Err(DeferredWork {
            operation_id,
            reason: DeferredReason::LimitReached,
        });
    }
    Ok(index)
}

/// What the call committed, and the state to commit when it recorded
/// anything. The receipts, resolved inputs and ledger the loop appended are
/// the only run state that changed, alongside the budget the holds
/// reconciled into.
fn commit_progress(
    mut state: ResumeState,
    budget: Option<&BudgetLedger>,
    receipts: Vec<ExecutionReceipt>,
    deferred: Vec<DeferredWork>,
) -> (Option<String>, OverlapProgress) {
    let budget = budget.map(BudgetLedger::snapshot);
    if receipts.is_empty() {
        return (
            None,
            OverlapProgress {
                budget,
                receipts,
                deferred,
            },
        );
    }
    let progress = OverlapProgress {
        budget: budget.clone(),
        receipts,
        deferred,
    };
    state.budget = budget;
    (Some(encode_state(&state)), progress)
}

/// Classify every operation the frontier holds that is ready against `receipts`,
/// in plan order. The outstanding synthesis set is filtered out first: those
/// requests are already sent, so they are never a candidate here.
fn candidates(
    state: &ResumeState,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
) -> Vec<Candidate> {
    let complete: BTreeSet<&str> = receipts_by_id.keys().map(String::as_str).collect();
    let outstanding: BTreeSet<&str> = state
        .pending_operation_ids
        .iter()
        .map(String::as_str)
        .collect();
    let frontier: BTreeSet<&str> = state
        .frontier_operations
        .iter()
        .map(String::as_str)
        .collect();
    ready_steps(state, &complete)
        .into_iter()
        .filter(|index| {
            !outstanding.contains(state.plan.steps[*index].operation.operation_id.as_str())
        })
        .map(|index| {
            let step = &state.plan.steps[index];
            let operation_id = step.operation.operation_id.clone();
            let reason = if !frontier.contains(operation_id.as_str()) {
                // Checked first: appended work is not this frontier's to advance
                // whatever else is true of it.
                Some(DeferredReason::NotFrontier)
            } else if let Some(block) = &step.blocked {
                Some(DeferredReason::QualityBlocked {
                    block: block.clone(),
                })
            } else if !executors::is_recomputation_kind(&step.operation.kind) {
                Some(DeferredReason::ImpureOperation {
                    kind: step.operation.kind.clone(),
                })
            } else if !executors::is_shipped_recomputation_route(step) {
                Some(DeferredReason::RouteNotShipped {
                    executor: step.selected.executor.clone(),
                })
            } else {
                None
            };
            Candidate {
                index,
                operation_id,
                deferred: reason,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_wrapped_refusal_reads_as_its_source() {
        let cases = [
            (
                OverlapCheckpointError::Checkpoint(CheckpointError::Stale),
                CheckpointError::Stale.to_string(),
            ),
            (
                OverlapCheckpointError::Overlap(OverlapError::NotOverlappable),
                OverlapError::NotOverlappable.to_string(),
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    /// The kinds a shipped recomputation arm must cover, and the ones it must
    /// never reach. A new operation kind that is pure in-process work has to join
    /// both lists here and in `ExecutorRegistry::with_recomputation_arms` to
    /// become eligible, which is the point: overlap rights are declared, not
    /// inherited.
    #[test]
    fn recomputation_arms_cover_exactly_the_pure_kinds() {
        let pure = [
            OperationKind::PredicateFilter,
            OperationKind::DatalogDerivation,
            OperationKind::ProbabilisticReliability,
            OperationKind::GraphPageRank,
            OperationKind::GraphCommunity,
            OperationKind::GraphShortestPath,
            OperationKind::SetIntersection,
            OperationKind::AdamicAdar,
            OperationKind::VerificationCheck,
            OperationKind::EqualityRewrite,
        ];
        let excluded = [
            OperationKind::NeuralSynthesis,
            OperationKind::CodeSynthesisSurrogate,
            OperationKind::CodeExec,
            OperationKind::ConstraintCheck,
            OperationKind::ConstraintOptimize,
            OperationKind::UnarySynthesis,
        ];
        let registry = ExecutorRegistry::with_recomputation_arms();
        for kind in pure {
            assert!(executors::is_recomputation_kind(&kind), "{kind:?}");
            assert!(
                registry.executor_for(&kind).is_some(),
                "{kind:?} is pure but ships no arm in the overlap registry"
            );
        }
        for kind in excluded {
            assert!(
                !executors::is_recomputation_kind(&kind),
                "{kind:?} carries an effect an overlap cannot authorize"
            );
        }
    }

    /// A solver route, a model route and a cache route are all pure kinds or
    /// planned arms the caller owns; none of them may be advanced early.
    #[test]
    fn only_the_recorded_shipped_route_is_a_candidate() {
        use crate::{CostEstimate, Operation, PhysicalCandidate};
        let filter = Operation::new("prune", OperationKind::PredicateFilter);
        let planned = OperationPlanner::new(crate::PlannerConfig::default()).plan(vec![filter]);
        assert!(executors::is_shipped_recomputation_route(&planned.steps[0]));

        let modelled = Operation {
            candidates: vec![PhysicalCandidate::model(
                ExecutorKind::CheapModel,
                "cheap-model",
                CostEstimate {
                    prompt_tokens: 10.0,
                    quality: 1.0,
                    ..CostEstimate::default()
                },
            )],
            ..Operation::new("modelled", OperationKind::PredicateFilter)
        };
        let planned = OperationPlanner::new(crate::PlannerConfig::default()).plan(vec![modelled]);
        assert!(!executors::is_shipped_recomputation_route(
            &planned.steps[0]
        ));
    }
}
