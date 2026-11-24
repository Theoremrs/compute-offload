//! Scoped delegation for recursive inquiry over one shared ledger.
//!
//! CO-RUN-04 says a child inquiry inherits a narrower or equal scope and shares
//! the parent's cumulative budget, and that recursion depth, call count, output
//! size, wall time and concurrent work stay bounded across the whole tree. This
//! module supplies the axes the shared [`BudgetLedger`] cannot express and
//! delegates everything it can express to that ledger.
//!
//! # Two authorities, one ledger
//!
//! [`DelegationTree`] borrows a [`BudgetLedger`] and never replaces it. The
//! ledger stays the single arithmetic authority: every dispatch reserves through
//! [`BudgetLedger::reserve_invocation`] and every settlement reconciles through
//! [`BudgetLedger::reconcile`], so an allowance a parent spent is spent for its
//! children too. Token, GPU-second and dollar ceilings therefore have no
//! per-scope copy here: the root ceiling is the only ceiling, and it is
//! cumulative over the tree because every scope reserves through one ledger.
//!
//! The tree owns the six axes the ledger has no notion of, because each needs a
//! scope to narrow and a subtree to aggregate over: recursion
//! [`LimitAxis::Depth`], breadth [`LimitAxis::Inquiries`], [`LimitAxis::Calls`],
//! [`LimitAxis::Concurrent`], [`LimitAxis::WallMillis`] and
//! [`LimitAxis::OutputBytes`]. A scope's counters are recomputed from its
//! subtree on every check, so growing a child publishes no fresh counter and a
//! child's dispatch is charged to every ancestor's bound at once. "Spawning
//! children cannot reset limits" is then a property of the data layout rather
//! than a convention hosts have to remember.
//!
//! The root scope's [`LimitAxis::Calls`] and [`LimitAxis::Concurrent`] bounds are
//! intersected with the ledger's own, so a scope never reports a ceiling looser
//! than the one the ledger will actually enforce. A host that names no bound on
//! an axis the ledger does bound inherits the ledger's number.
//!
//! # Narrow only
//!
//! Delegation refuses rather than clamps. A request that widens any axis past
//! the parent's bound, or names a capability the parent never held, returns
//! [`DelegateError`] and creates no scope, because a silently clamped child
//! would leave a host believing it had bought a bound it does not have. An
//! omitted axis inherits the parent's bound exactly, which is an equal scope.
//! `None` means unbounded, matching [`BudgetLimits`], so bounding an unbounded
//! parent axis is narrowing; [`ScopeLimits::unbounded_axes`] reports what a scope
//! still leaves open so a deployment profile can record what it enforces.
//!
//! `TreeLimits` deliberately has no dollar and no pricing axis. Dollars are
//! priced by the root ledger's versioned table, so a narrower child could not
//! honestly express them: a child that re-priced its own allowance would be a
//! second accounting authority. Dollar exposure stays root- and host-owned.
//!
//! # Breadth needs its own ceiling
//!
//! Depth alone does not bound a tree: one level of delegation can hold any number
//! of siblings, and every bound check walks a subtree. So the tree carries
//! [`LimitAxis::Inquiries`], which a host narrows per scope, and a fixed
//! [`MAX_SCOPE_COUNT`] that no limits object can raise. The ceiling is what makes
//! the walk and the scope map bounded work rather than a function of how much
//! breadth the host happens to have created.
//!
//! # Capabilities are host checks
//!
//! Delegation can only ever *narrow* a capability set: a child cannot name one
//! the parent never held. Holding a capability does not authorise a call by
//! itself — enforcing a capability is the host's job at the tool, sandbox or
//! endpoint it controls. For the cases the tree can see, an attempt declares the
//! capabilities it needs in [`AttemptSpec::required_capabilities`] and dispatch
//! refuses with [`DispatchError::CapabilityNotHeld`] when the scope lacks one.
//! Anything the tree is not told about remains a host check.
//!
//! # Output: recorded spend and admitted result are separate
//!
//! A scope bound decides what may be **dispatched**; a receipt reports what
//! actually **came back**. Output is only measurable after the call returned, so
//! an over-large result cannot be refused the way an over-large declaration can.
//! [`settle`](DelegationTree::settle) therefore records the provider spend in
//! full — tokens the model already produced are a fact, and hiding them would
//! understate exposure, exactly as the ledger's own cancelled-exposure books do —
//! and then reports the breach as a [`Settlement`] rather than deciding policy
//! silently. Over-delivery still consumes the scope's output budget, so the next
//! call is admitted against what the overrun actually left.
//!
//! Because zero output is a legitimate declaration ("this call may return no
//! payload") and not a synonym for "unbounded", an attempt dispatched under any
//! scope that carries an output bound must declare an allowance explicitly.
//! [`AttemptSpec::output_allowance`] as `None` is then refused with
//! [`DispatchError::OutputAllowanceUndeclared`] instead of being read as zero.
//!
//! # Settlement is attributable and one-shot
//!
//! A receipt may only close the attempt it was sealed for. Before either book is
//! touched, [`settle`](DelegationTree::settle) verifies that the handle is the
//! one this tree issued for that identity, that the receipt's own
//! `operation_id` matches the attempt's, that its seal covers its contents
//! (`ExecutionReceipt::verify_hash`), and that its measured cost is a valid
//! estimate. An attempt that already closed cannot be reopened: replaying the
//! same receipt returns the same outcome, and a different receipt is refused with
//! [`SettleError::ConflictingSettlement`]. Without this, a host bug that settled
//! one call's receipt onto another would move real provider spend onto the wrong
//! attempt and could rewrite output accounting under a settled attempt even
//! though the ledger itself is idempotent.
//!
//! # Deadlines are inherited absolute windows, and gate admission only
//!
//! A scope's wall bound becomes one absolute instant, and a child's deadline is
//! `min(parent's deadline, now + requested)`: it can only move earlier, so
//! delegation never buys time. The arithmetic is checked; a window too large for
//! the platform's monotonic range is refused with
//! [`DelegateError::DeadlineUnrepresentable`] rather than wrapping into an
//! earlier instant.
//!
//! What a deadline gates is **admission**: [`delegate`](DelegationTree::delegate)
//! and [`dispatch`](DelegationTree::dispatch) refuse a spent scope. This profile
//! makes no claim of a hard running-time limit — the tree has no thread to
//! interrupt, and killing host execution belongs to the host's own lease or
//! sandbox. So a deadline does not retroactively void the spend of an attempt
//! dispatched inside the window: a late receipt still settles normally, and the
//! tokens it carries are still owed. An explicit admission-only profile is what
//! is provided here, and a deployment that needs work *stopped* rather than
//! *refused* must also arm a host-side cancellation, which CO-RUN-06 covers.
//!
//! # Explicit open seams
//!
//! Three things are unbuilt here on purpose, as design decisions rather than
//! omissions to paper over in passing:
//!
//! - **Durability.** A scope holds a monotonic deadline and an in-memory attempt
//!   book, neither of which survives a process restart. `BudgetSnapshot` carries
//!   the ledger's reservations only, and raising its version or adding fields is
//!   the durable-recovery owner's call, so a resumed run re-enters with fresh
//!   tree bounds. Who authorizes restoring delegated scope, deadline and attempt
//!   authority after restart remains open. One consequence worth stating: an
//!   attempt released as uncertain keeps its output reservation charged to its
//!   scope precisely so a late receipt can still be attributed, so restarting
//!   also hands those bytes back to the scope without any host deciding to. The
//!   ledger keeps the exposure; the output bound does not, until the attempt
//!   settles or is written off.
//! - **Adopted records.** Accounting a host adopts into a restored ledger (a
//!   durable worker charge settled outside this tree) counts toward the root
//!   ceiling at once, because the ledger holds it, but toward no scope's narrowed
//!   bound, because no scope dispatched it. Such a record also cannot be settled
//!   or written off through this tree: `settle` verifies a handle against the
//!   attempt book, and an adopted charge was never in it. Attributing a durable
//!   record to a delegated scope needs an authority rule this module does not
//!   invent; the join keys are published — the handle's `operation_id` and the
//!   ledger `invocation_id`, which this tree sets to [`AttemptId`] — so such a
//!   rule can be built on top.
//! - **Per-scope money.** Narrowing a child's token or dollar allowance is not
//!   offered. This is a boundary choice, not a missing ledger figure: the
//!   ledger's own admission arithmetic already accounts every axis, including
//!   cancelled-unresolved completion and GPU seconds and in-flight estimated
//!   dollars. What it lacks is a *per-scope* view of them, and building one here
//!   would mean a second arithmetic with its own rounding and its own
//!   reconciliation path for amounts the ledger already settles. Money therefore
//!   stays single-authority; a child that must spend less expresses that as a
//!   call, concurrency, wall-time or output bound.
//!
//! Lock order is always tree state, then ledger. Nothing calls outward while the
//! ledger lock is held, so a caller may hold tree state and call in, but must
//! never hold a ledger lock and call in.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::budget::{
    validate_estimate, BudgetError, BudgetLedger, BudgetLimits, Reservation, SpendKind,
};
use crate::executors::ExecutionReceipt;
use crate::graph::stable_hash;
use crate::CostEstimate;

/// Identity of one inquiry in a delegation tree.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct InquiryId(String);

/// Identity of one dispatched attempt inside one inquiry.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct AttemptId(String);

impl InquiryId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AttemptId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InquiryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for AttemptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The axes a scope narrows and a subtree aggregates over.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitAxis {
    Depth,
    Inquiries,
    Calls,
    Concurrent,
    WallMillis,
    OutputBytes,
}

impl LimitAxis {
    fn label(&self) -> &'static str {
        match self {
            Self::Depth => "depth",
            Self::Inquiries => "inquiries",
            Self::Calls => "calls",
            Self::Concurrent => "concurrent",
            Self::WallMillis => "wall_millis",
            Self::OutputBytes => "output_bytes",
        }
    }
}

impl fmt::Display for LimitAxis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A tree-wide ceiling on how many scopes may exist at once. Depth bounds
/// recursion but not breadth, and every bound check walks a subtree, so the
/// scope count needs a bound of its own to keep that walk and the scope map
/// bounded work. No [`TreeLimits`] can raise it; it is a safety assurance, not a
/// policy knob, and a host that needs more breadth is asking for a different run
/// shape rather than a larger constant.
pub const MAX_SCOPE_COUNT: u64 = 4_096;

/// Bounds the tree enforces for one scope. `None` is unbounded on that axis, so
/// a deployment profile must state which bounds it names.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct TreeLimits {
    /// Delegations still allowed below this scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    /// Scopes allowed in this scope's subtree, counting this scope itself.
    /// Bounded above by [`MAX_SCOPE_COUNT`], which applies whether or not a
    /// limit names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inquiries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u64>,
    /// Wall time from the moment this scope's bounds take effect, expressed as
    /// an absolute window inherited by every descendant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wall_millis: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<u64>,
}

impl TreeLimits {
    /// Carry the axes the shared ledger already expresses, so a root scope does
    /// not disagree with the ledger it reserves through. The axes only the tree
    /// can express stay unbounded until the host names them.
    #[must_use]
    pub fn from_budget_limits(limits: &BudgetLimits) -> Self {
        Self {
            max_depth: None,
            max_inquiries: None,
            max_calls: limits.max_calls,
            max_concurrent: limits.max_concurrent,
            max_wall_millis: None,
            max_output_bytes: None,
        }
    }
}

/// What a child asks for. `None` on a field inherits the parent's value on that
/// dimension exactly.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ScopeRequest {
    pub limits: Option<TreeLimits>,
    pub capabilities: Option<BTreeSet<String>>,
}

impl ScopeRequest {
    /// An equal scope: inherit every bound and every capability.
    #[must_use]
    pub fn inherit() -> Self {
        Self::default()
    }
}

/// Why delegation was refused. No scope is created in any of these cases.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum DelegateError {
    /// A requested bound exceeds the parent's bound on that axis.
    #[error("child scope widens {axis}: {requested} requested against a ceiling of {ceiling}")]
    Widened {
        axis: LimitAxis,
        requested: u64,
        ceiling: u64,
    },
    /// The request names a capability the parent was never granted.
    #[error("capability '{capability}' was never granted to the parent scope")]
    CapabilityNotGranted { capability: String },
    /// The parent scope has no delegations left.
    #[error("inquiry '{inquiry}' cannot delegate again at depth bound {max_depth}")]
    DepthExhausted { inquiry: InquiryId, max_depth: u32 },
    /// The parent scope's subtree already holds as many inquiries as it allows.
    #[error("inquiry '{inquiry}' subtree already holds {max_inquiries} inquiries")]
    InquiriesExhausted {
        inquiry: InquiryId,
        max_inquiries: u64,
    },
    /// The tree already holds as many scopes as it may ever hold.
    #[error("inquiry '{inquiry}' cannot grow: the tree holds its ceiling of {ceiling} scopes")]
    ScopeCeilingReached { inquiry: InquiryId, ceiling: u64 },
    /// The parent scope's wall budget is spent; a child cannot buy time.
    #[error("inquiry '{inquiry}' has spent its wall-time budget")]
    DeadlineExceeded { inquiry: InquiryId },
    /// A requested wall window cannot be represented as an absolute instant on
    /// this platform. Refused rather than wrapped into an earlier deadline.
    #[error("inquiry '{inquiry}' requested a {requested_millis} ms window that cannot be represented as a deadline")]
    DeadlineUnrepresentable {
        inquiry: InquiryId,
        requested_millis: u64,
    },
    #[error("unknown inquiry '{inquiry}'")]
    UnknownInquiry { inquiry: InquiryId },
}

/// Why a dispatch was refused before any allowance was held.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum DispatchError {
    /// A scope bound is used up: `used` against `limit`.
    #[error("{axis} bound reached: {used} used of {limit}")]
    Scope {
        axis: LimitAxis,
        used: u64,
        limit: u64,
    },
    /// A declared output allowance exceeds the scope's remaining output budget.
    #[error("output allowance {requested} exceeds the {remaining} bytes left in this scope")]
    OutputAllowanceExceeded { requested: u64, remaining: u64 },
    /// An attempt under a scope with an output bound declared no allowance, and
    /// zero is not accepted as a substitute for "unbounded".
    #[error("inquiry '{inquiry}' holds an output bound of {bound} bytes, so the attempt must declare an output allowance; 0 is a declaration of no payload, not of unbounded output")]
    OutputAllowanceUndeclared {
        inquiry: InquiryId,
        /// The tightest output bound the attempt would have to fit inside.
        bound: u64,
    },
    /// The attempt needs a capability this scope was never granted.
    #[error("inquiry '{inquiry}' was never granted capability '{capability}' that this attempt requires")]
    CapabilityNotHeld {
        inquiry: InquiryId,
        capability: String,
    },
    /// The scope's wall budget is spent.
    #[error("inquiry '{inquiry}' has spent its wall-time budget")]
    DeadlineExceeded { inquiry: InquiryId },
    /// This scope already holds an attempt with the same operation and invocation.
    #[error("attempt '{attempt}' is already dispatched in this inquiry")]
    DuplicateAttempt { attempt: AttemptId },
    #[error("unknown inquiry '{inquiry}'")]
    UnknownInquiry { inquiry: InquiryId },
    /// The shared ledger refused the reservation, or the estimate was invalid.
    #[error("shared ledger refused the reservation: {0}")]
    Ledger(BudgetError),
}

/// Why a settlement or release could not be recorded. Nothing is mutated in
/// either book until every check below has passed, so a refusal leaves the
/// attempt exactly as it found it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum SettleError {
    /// No attempt with this identity was dispatched by this tree.
    #[error("unknown attempt '{attempt}'")]
    UnknownAttempt { attempt: AttemptId },
    /// The handle is not the one this tree issued for that attempt identity: its
    /// inquiry, operation, invocation or reservation does not match the book.
    #[error("handle for attempt '{attempt}' is not the one this tree issued for it")]
    UnboundHandle { attempt: AttemptId },
    /// The receipt was sealed for a different operation than this attempt called.
    #[error("receipt for operation '{found}' cannot settle attempt '{attempt}', which called '{expected}'")]
    UnrelatedReceipt {
        attempt: AttemptId,
        expected: String,
        found: String,
    },
    /// The receipt's seal does not cover its contents, so neither its cost nor
    /// its output can be trusted as a record of anything.
    #[error("receipt '{receipt_hash}' does not verify against its own contents, so it cannot settle attempt '{attempt}'")]
    UnverifiedReceipt {
        attempt: AttemptId,
        receipt_hash: String,
    },
    /// The receipt's measured cost is not a valid estimate: finite and
    /// non-negative on every component.
    #[error("receipt for attempt '{attempt}' has an invalid cost: {reason}")]
    InvalidCost { attempt: AttemptId, reason: String },
    /// The attempt already closed with a receipt, and a different receipt cannot
    /// rewrite that outcome.
    #[error("attempt '{attempt}' already settled with receipt '{settled_hash}'; receipt '{conflicting_hash}' cannot rewrite that outcome")]
    ConflictingSettlement {
        attempt: AttemptId,
        settled_hash: String,
        conflicting_hash: String,
    },
    /// The attempt is already closed by an outcome other than a receipt, so no
    /// receipt may be attached to it and it may not be written off.
    #[error("attempt '{attempt}' is closed by an outcome other than a receipt")]
    ClosedAttempt { attempt: AttemptId },
    /// A write-off was asked for an attempt still in flight. Its outcome is not
    /// yet known to be absent, so cancel it first and write it off only once the
    /// uncertainty is recorded.
    #[error(
        "attempt '{attempt}' is still in flight; release it as uncertain before writing it off"
    )]
    NotReleased { attempt: AttemptId },
    #[error("shared ledger refused the settlement: {0}")]
    Ledger(BudgetError),
}

/// What a settlement recorded, separating the provider spend that already
/// happened from the question of whether a scope can admit the result it came
/// back with.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum Settlement {
    /// Measured output fitted inside what the attempt reserved.
    Admitted {
        output_bytes: u64,
        reserved_bytes: u64,
    },
    /// Measured output exceeded the reservation. The spend is recorded in full,
    /// because the provider already produced it, and the breach is stated so the
    /// host can decide what to do with the result rather than having the tree
    /// choose silently.
    OverDelivered {
        output_bytes: u64,
        reserved_bytes: u64,
        over_reserved_bytes: u64,
        /// Bytes past the tightest ancestor's declared bound, or `None` when no
        /// ancestor declared one, so a reservation-only breach is not mistaken
        /// for a bound breach.
        over_bound_bytes: Option<u64>,
    },
}

/// A monotonic time source, so wall-time bounds stay testable without sleeping.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The process clock, used unless a host supplies another source.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A clock advanced by an explicit offset from when it was built, so a host or a
/// test moves wall time forward deterministically. An offset beyond the
/// platform's monotonic range is a programming error and panics inside
/// `Instant` rather than silently resetting a deadline.
#[derive(Debug)]
pub struct ShiftedClock {
    base: Instant,
    offset: AtomicU64,
}

impl ShiftedClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            base: Instant::now(),
            offset: AtomicU64::new(0),
        }
    }

    pub fn advance(&self, millis: u64) {
        self.offset.fetch_add(millis, Ordering::SeqCst);
    }

    #[must_use]
    pub fn offset_millis(&self) -> u64 {
        self.offset.load(Ordering::SeqCst)
    }
}

impl Default for ShiftedClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for ShiftedClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_millis(self.offset_millis())
    }
}

/// One inquiry's effective bounds, resolved when it was delegated.
#[derive(Clone, Debug)]
struct Scope {
    parent: Option<InquiryId>,
    /// Levels below the root this inquiry sits at.
    depth: u32,
    max_depth: Option<u32>,
    max_inquiries: Option<u64>,
    max_calls: Option<u64>,
    max_concurrent: Option<u64>,
    max_wall_millis: Option<u64>,
    deadline: Option<Instant>,
    max_output_bytes: Option<u64>,
    capabilities: BTreeSet<String>,
}

impl Scope {
    fn view(&self, now: Instant) -> ScopeLimits {
        ScopeLimits {
            max_depth: self.max_depth,
            max_inquiries: self.max_inquiries,
            max_calls: self.max_calls,
            max_concurrent: self.max_concurrent,
            max_wall_millis: self.max_wall_millis,
            remaining_wall_millis: self.deadline.map(|deadline| {
                deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(u64::MAX as u128) as u64
            }),
            max_output_bytes: self.max_output_bytes,
            capabilities: self.capabilities.clone(),
        }
    }
}

/// Portable view of one scope's effective bounds.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ScopeLimits {
    pub max_depth: Option<u32>,
    pub max_inquiries: Option<u64>,
    pub max_calls: Option<u64>,
    pub max_concurrent: Option<u64>,
    pub max_wall_millis: Option<u64>,
    pub remaining_wall_millis: Option<u64>,
    pub max_output_bytes: Option<u64>,
    pub capabilities: BTreeSet<String>,
}

impl ScopeLimits {
    /// The axes this scope leaves unbounded, in a stable order. A deployment
    /// profile records these instead of assuming a named bound exists. The
    /// fixed [`MAX_SCOPE_COUNT`] applies whether or not it is named here.
    #[must_use]
    pub fn unbounded_axes(&self) -> Vec<LimitAxis> {
        let mut unbounded = Vec::new();
        if self.max_depth.is_none() {
            unbounded.push(LimitAxis::Depth);
        }
        if self.max_inquiries.is_none() {
            unbounded.push(LimitAxis::Inquiries);
        }
        if self.max_calls.is_none() {
            unbounded.push(LimitAxis::Calls);
        }
        if self.max_concurrent.is_none() {
            unbounded.push(LimitAxis::Concurrent);
        }
        if self.max_wall_millis.is_none() {
            unbounded.push(LimitAxis::WallMillis);
        }
        if self.max_output_bytes.is_none() {
            unbounded.push(LimitAxis::OutputBytes);
        }
        unbounded
    }
}

/// Aggregated counters for one scope and every inquiry below it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ScopeReport {
    pub inquiry: InquiryId,
    pub depth: u32,
    /// Inquiries in this subtree, including this scope.
    pub inquiries: u64,
    /// Attempts ever dispatched in this subtree, whatever their outcome.
    pub calls: u64,
    /// Attempts still held open in this subtree.
    pub in_flight: u64,
    /// Output recorded by settled attempts in this subtree.
    pub output_bytes: u64,
    /// Settled output plus the allowances still held by in-flight attempts.
    pub held_output_bytes: u64,
    /// Settled output past what its attempt reserved. It is already inside
    /// `output_bytes`; it is reported separately so a host can see how much of a
    /// scope's spend was admitted in advance and how much arrived unbidden.
    pub over_delivered_bytes: u64,
    pub limits: ScopeLimits,
}

/// What the tree knows about an attempt it dispatched.
#[derive(Clone, Copy, Debug, PartialEq)]
enum BookState {
    InFlight,
    Settled,
    /// Released with the outcome unknown. It stops occupying concurrency and
    /// stays counted as a call, keeps its identity so a late receipt can still
    /// settle the attempt it was dispatched as, and keeps its output reservation
    /// charged to the scope: an uncertain outcome may still return output, so
    /// releasing the slot must not hand the scope its bytes back. Only an
    /// explicit write-off, confirming no charge, frees it.
    Released,
    /// Confirmed to have produced no charge. Its reservation is released.
    WrittenOff,
}

/// One attempt's book entry. The handle fields are what a settlement is verified
/// against, so a copied, stale or reconstructed handle cannot close someone else's
/// attempt. The reservation is kept whole rather than as an id, because a
/// reservation id is derived from the operation, invocation and sequence and so
/// can coincide across two ledgers.
#[derive(Clone, Debug)]
struct Attempt {
    inquiry: InquiryId,
    operation_id: String,
    invocation_id: String,
    reservation: Reservation,
    reserved_bytes: u64,
    output_bytes: u64,
    receipt_hash: Option<String>,
    state: BookState,
}

/// A dispatch the tree accepted. The reservation is the shared ledger's, so a
/// host that must release it without settling has the handle to do so.
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptHandle {
    pub attempt_id: AttemptId,
    pub inquiry: InquiryId,
    /// The host's own invocation identity, kept for its bookkeeping. The ledger
    /// invocation identity is the attempt id, which is what both books join on.
    pub invocation_id: String,
    /// What the attempt was for, published so a host's durable record of the
    /// call can be attributed to this attempt without a second mapping table.
    pub operation_id: String,
    pub reservation: Reservation,
}

/// What a scope is asked to spend on one attempt.
#[derive(Clone, Copy, Debug)]
pub struct AttemptSpec<'a> {
    pub operation_id: &'a str,
    pub invocation_id: &'a str,
    pub kind: SpendKind,
    pub estimated: CostEstimate,
    /// Model the root ledger's price table may know. Pricing is the ledger's
    /// business, not the scope's.
    pub model_id: Option<&'a str>,
    /// The largest output the host will enforce for this attempt. `None` holds
    /// nothing back, exactly as a declaration of 0 would; the measured receipt
    /// still charges the scope, so over-delivery is recorded against the scope
    /// that made the call instead of being refused in advance — the same
    /// estimate-versus-observed split the shared ledger uses. Because 0 and
    /// `None` mean the same thing, an attempt under any scope that carries an
    /// output bound must declare one explicitly, and `None` there is refused
    /// with [`DispatchError::OutputAllowanceUndeclared`].
    pub output_allowance: Option<u64>,
    /// Capabilities this attempt needs. The tree enforces only what it is told
    /// about; every other capability check belongs to the host. A scope that was
    /// never granted one of these cannot dispatch the attempt at all, however
    /// much budget it has left.
    pub required_capabilities: &'a [&'a str],
}

#[derive(Debug)]
struct Inner {
    scopes: BTreeMap<InquiryId, Scope>,
    children: BTreeMap<InquiryId, BTreeSet<InquiryId>>,
    attempts: BTreeMap<AttemptId, Attempt>,
    by_inquiry: BTreeMap<InquiryId, BTreeSet<AttemptId>>,
    sequence: u64,
}

/// Bounded scopes for recursive inquiry over one shared ledger.
pub struct DelegationTree<'a> {
    ledger: &'a BudgetLedger,
    clock: Arc<dyn Clock>,
    root: InquiryId,
    inner: Mutex<Inner>,
}

impl fmt::Debug for DelegationTree<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f.debug_struct("DelegationTree")
            .field("root", &self.root)
            .field("inquiries", &inner.scopes.len())
            .field("attempts", &inner.attempts.len())
            .finish_non_exhaustive()
    }
}

impl<'a> DelegationTree<'a> {
    /// Open a tree whose root scope carries `limits` and `capabilities` and
    /// which reserves through `ledger`.
    ///
    /// The root's call and concurrency bounds are intersected with the ledger's
    /// own, so a scope never reports a ceiling the ledger would not enforce. A
    /// `max_inquiries` above [`MAX_SCOPE_COUNT`], and a wall window the platform
    /// cannot represent as an absolute instant, are refused rather than lowered.
    ///
    /// # Errors
    ///
    /// [`DelegateError::Widened`] or [`DelegateError::DeadlineUnrepresentable`]
    /// when the root limits ask for something the tree cannot honour.
    pub fn new(
        ledger: &'a BudgetLedger,
        limits: TreeLimits,
        capabilities: BTreeSet<String>,
    ) -> Result<Self, DelegateError> {
        Self::with_clock(ledger, limits, capabilities, Arc::new(SystemClock))
    }

    /// Open a tree with an explicit time source.
    ///
    /// # Errors
    ///
    /// Same refusals as [`DelegationTree::new`], against `clock`'s current time.
    pub fn with_clock(
        ledger: &'a BudgetLedger,
        limits: TreeLimits,
        capabilities: BTreeSet<String>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DelegateError> {
        let root = InquiryId(stable_hash(json!({ "root": "compute-offload.delegation" })));
        if limits
            .max_inquiries
            .is_some_and(|count| count > MAX_SCOPE_COUNT)
        {
            return Err(DelegateError::Widened {
                axis: LimitAxis::Inquiries,
                requested: limits.max_inquiries.unwrap_or(MAX_SCOPE_COUNT + 1),
                ceiling: MAX_SCOPE_COUNT,
            });
        }
        let deadline = match limits.max_wall_millis {
            Some(millis) => Some(now_plus(clock.now(), millis).ok_or(
                DelegateError::DeadlineUnrepresentable {
                    inquiry: root.clone(),
                    requested_millis: millis,
                },
            )?),
            None => None,
        };
        let scope = Scope {
            parent: None,
            depth: 0,
            max_depth: limits.max_depth,
            max_inquiries: limits.max_inquiries,
            max_calls: intersect(limits.max_calls, ledger.limits().max_calls),
            max_concurrent: intersect(limits.max_concurrent, ledger.limits().max_concurrent),
            max_wall_millis: limits.max_wall_millis,
            deadline,
            max_output_bytes: limits.max_output_bytes,
            capabilities,
        };
        Ok(Self {
            ledger,
            clock,
            root: root.clone(),
            inner: Mutex::new(Inner {
                scopes: BTreeMap::from([(root, scope)]),
                children: BTreeMap::new(),
                attempts: BTreeMap::new(),
                by_inquiry: BTreeMap::new(),
                sequence: 0,
            }),
        })
    }

    #[must_use]
    pub fn root(&self) -> &InquiryId {
        &self.root
    }

    /// Grow a child scope. Refuses, without creating anything, when the request
    /// widens the parent, names an ungranted capability, or the parent has spent
    /// its depth, breadth or wall budget.
    ///
    /// A child's deadline is `min(parent's deadline, now + requested)`, so it can
    /// only ever move earlier: delegation inherits an absolute window and cannot
    /// buy new time. Every check here reads state only, so a refusal leaves the
    /// scope map untouched.
    pub fn delegate(
        &self,
        parent: &InquiryId,
        request: &ScopeRequest,
    ) -> Result<InquiryId, DelegateError> {
        let now = self.clock.now();
        let mut guard = self.inner.lock().expect("delegation tree lock poisoned");
        let parent_scope =
            guard
                .scopes
                .get(parent)
                .ok_or_else(|| DelegateError::UnknownInquiry {
                    inquiry: parent.clone(),
                })?;
        if parent_scope
            .deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return Err(DelegateError::DeadlineExceeded {
                inquiry: parent.clone(),
            });
        }

        let requested = request.limits.clone().unwrap_or_default();
        let limits = ChildLimits::narrow(parent_scope, &requested, parent)?;
        check_room(&guard, parent_scope, parent)?;
        let deadline = child_deadline(
            now,
            parent_scope.deadline,
            requested.max_wall_millis,
            parent,
        )?;
        let capabilities = child_capabilities(request.capabilities.as_ref(), parent_scope)?;

        let depth = parent_scope.depth + 1;
        let parent_id = parent.clone();
        guard.sequence += 1;
        let sequence = guard.sequence;
        let inquiry = InquiryId(stable_hash(json!({
            "parent": parent_id.as_str(),
            "sequence": sequence,
        })));
        guard.scopes.insert(
            inquiry.clone(),
            Scope {
                parent: Some(parent_id.clone()),
                depth,
                max_depth: limits.max_depth,
                max_inquiries: limits.max_inquiries,
                max_calls: limits.max_calls,
                max_concurrent: limits.max_concurrent,
                max_wall_millis: limits.max_wall_millis,
                deadline,
                max_output_bytes: limits.max_output_bytes,
                capabilities,
            },
        );
        guard
            .children
            .entry(parent_id)
            .or_default()
            .insert(inquiry.clone());
        Ok(inquiry)
    }

    /// Hold an allowance for one attempt in one scope. Every check reads state
    /// only, and the shared ledger reserves last, so any refusal leaves both books
    /// unchanged. Estimate validity is the ledger's rule and is surfaced through
    /// [`DispatchError::Ledger`] unchanged, because the tree must not grow a second
    /// validator for it. The ledger's invocation identity becomes the
    /// [`AttemptId`], the identity both books join on.
    ///
    /// # Errors
    ///
    /// [`DispatchError::OutputAllowanceUndeclared`] when any scope above this one
    /// carries an output bound and the attempt declares no allowance;
    /// [`DispatchError::CapabilityNotHeld`] when the attempt needs a capability
    /// this scope never received; [`DispatchError::Scope`] or
    /// [`DispatchError::OutputAllowanceExceeded`] when a declared bound would
    /// break; [`DispatchError::Ledger`] when the ledger refuses the reservation.
    pub fn dispatch(
        &self,
        inquiry: &InquiryId,
        spec: &AttemptSpec<'_>,
    ) -> Result<AttemptHandle, DispatchError> {
        let now = self.clock.now();
        let mut guard = self.inner.lock().expect("delegation tree lock poisoned");
        let (deadline, capabilities) = guard
            .scopes
            .get(inquiry)
            .ok_or_else(|| DispatchError::UnknownInquiry {
                inquiry: inquiry.clone(),
            })
            .map(|scope| (scope.deadline, scope.capabilities.clone()))?;
        // A scope's deadline is never later than its ancestors', so the narrowest
        // window is the one being checked here.
        if deadline.is_some_and(|deadline| now >= deadline) {
            return Err(DispatchError::DeadlineExceeded {
                inquiry: inquiry.clone(),
            });
        }
        // Capabilities the attempt needs are checked against the scope that would
        // run it. This is the only capability enforcement the tree can see; the
        // host still gates every tool, sandbox and endpoint behind its own check.
        for required in spec.required_capabilities {
            if !capabilities.contains(*required) {
                return Err(DispatchError::CapabilityNotHeld {
                    inquiry: inquiry.clone(),
                    capability: (*required).to_string(),
                });
            }
        }

        let attempt_id = AttemptId(stable_hash(json!({
            "inquiry": inquiry.as_str(),
            "operation_id": spec.operation_id,
            "invocation_id": spec.invocation_id,
        })));
        if guard.attempts.contains_key(&attempt_id) {
            return Err(DispatchError::DuplicateAttempt {
                attempt: attempt_id,
            });
        }

        check_ancestor_bounds(&guard, inquiry, spec.output_allowance)?;
        let reserved_bytes = spec.output_allowance.unwrap_or(0);

        // The ledger is checked last: it holds the root ceiling, so its error
        // explains cumulative spend rather than a scope's narrowing of it.
        let reservation = self
            .ledger
            .reserve_invocation(
                spec.operation_id,
                attempt_id.as_str(),
                spec.kind,
                spec.estimated,
                spec.model_id,
            )
            .map_err(DispatchError::Ledger)?;

        guard.attempts.insert(
            attempt_id.clone(),
            Attempt {
                inquiry: inquiry.clone(),
                operation_id: spec.operation_id.to_string(),
                invocation_id: spec.invocation_id.to_string(),
                reservation: reservation.clone(),
                reserved_bytes,
                output_bytes: 0,
                receipt_hash: None,
                state: BookState::InFlight,
            },
        );
        guard
            .by_inquiry
            .entry(inquiry.clone())
            .or_default()
            .insert(attempt_id.clone());
        Ok(AttemptHandle {
            attempt_id,
            inquiry: inquiry.clone(),
            invocation_id: spec.invocation_id.to_string(),
            operation_id: spec.operation_id.to_string(),
            reservation,
        })
    }

    /// Record a measured receipt against the attempt it belongs to: settles it in
    /// the shared ledger and charges its output to every ancestor scope's subtree.
    ///
    /// The provider spend and the scope's admission decision are reported
    /// separately. Output is only measurable once the call has returned, so a
    /// result larger than the reservation cannot be refused the way an over-large
    /// declaration is: the spend is recorded in full and the breach is returned as
    /// a [`Settlement`] for the host to act on. Over-delivered bytes still consume
    /// the scope's output budget, so the next call is admitted against what the
    /// overrun actually left.
    ///
    /// Nothing moves in either book until the handle, the receipt's operation
    /// identity, its seal and its cost have all been checked. An attempt that
    /// already closed replays the same settlement for the same receipt and is
    /// refused for a different one, so output accounting cannot be rewritten
    /// underneath a settled attempt.
    ///
    /// # Errors
    ///
    /// [`SettleError::UnboundHandle`] when the handle is not the one issued for
    /// this attempt identity, [`SettleError::UnrelatedReceipt`] when the receipt
    /// was sealed for another operation, [`SettleError::UnverifiedReceipt`] when
    /// its seal does not cover its contents, [`SettleError::InvalidCost`] when its
    /// cost is not a valid estimate, [`SettleError::ConflictingSettlement`] or
    /// [`SettleError::ClosedAttempt`] when the attempt is already closed, and
    /// [`SettleError::Ledger`] when the shared ledger refuses the reconciliation.
    pub fn settle(
        &self,
        attempt: &AttemptHandle,
        receipt: &ExecutionReceipt,
    ) -> Result<Settlement, SettleError> {
        let mut guard = self.inner.lock().expect("delegation tree lock poisoned");
        let Some(entry) = guard.attempts.get(&attempt.attempt_id) else {
            return Err(SettleError::UnknownAttempt {
                attempt: attempt.attempt_id.clone(),
            });
        };
        verify_handle(attempt, entry)?;
        let bound = tightest_output_bound(&guard, &entry.inquiry);
        if let Some(settled) = check_open(entry, &attempt.attempt_id, receipt, bound)? {
            return Ok(settled);
        }
        // Attribute the receipt to this attempt before either book moves.
        attribute_receipt(entry, &attempt.attempt_id, receipt)?;
        let bytes = output_len(receipt);

        self.ledger
            .reconcile(&attempt.reservation, receipt)
            .map_err(SettleError::Ledger)?;
        let entry = guard
            .attempts
            .get_mut(&attempt.attempt_id)
            .expect("attempt verified above");
        entry.state = BookState::Settled;
        entry.output_bytes = bytes;
        entry.receipt_hash = Some(receipt.receipt_hash.clone());
        Ok(settlement_for(bytes, entry.reserved_bytes, bound))
    }

    /// Release an attempt whose outcome is unknown. Its exposure stays on the
    /// ledger's books, its call stays counted, its identity stays taken so a late
    /// receipt can still settle the attempt it was dispatched as, and its output
    /// reservation stays charged to the scope: an uncertain call may still come
    /// back with output, so releasing the concurrency slot must not hand the scope
    /// its bytes back. Only [`write_off`](DelegationTree::write_off), which
    /// confirms no charge, frees the reservation.
    ///
    /// # Errors
    ///
    /// As [`settle`](DelegationTree::settle) for handle and state problems;
    /// an attempt that already settled is refused rather than re-opened.
    pub fn cancel(&self, attempt: &AttemptHandle) -> Result<(), SettleError> {
        let mut guard = self.inner.lock().expect("delegation tree lock poisoned");
        self.close_attempt(&mut guard, attempt, Closing::Released)
    }

    /// Confirm that a released attempt produced no charge, freeing the output
    /// reservation it held and zeroing its estimated exposure in the ledger.
    /// Only an already-released attempt qualifies: while one is in flight its
    /// outcome is genuinely unknown, and while one is settled its receipt is the
    /// record.
    ///
    /// # Errors
    ///
    /// [`SettleError::NotReleased`] for an in-flight attempt, and
    /// [`SettleError::ClosedAttempt`] for one that settled with a receipt.
    pub fn write_off(&self, attempt: &AttemptHandle) -> Result<(), SettleError> {
        let mut guard = self.inner.lock().expect("delegation tree lock poisoned");
        self.close_attempt(&mut guard, attempt, Closing::WrittenOff)
    }

    /// Shared body of the two ways an attempt closes without a new receipt.
    /// Every check runs before the ledger is touched.
    fn close_attempt(
        &self,
        guard: &mut Inner,
        attempt: &AttemptHandle,
        closing: Closing,
    ) -> Result<(), SettleError> {
        let Some(entry) = guard.attempts.get(&attempt.attempt_id) else {
            return Err(SettleError::UnknownAttempt {
                attempt: attempt.attempt_id.clone(),
            });
        };
        verify_handle(attempt, entry)?;
        let state = entry.state;
        match (state, closing) {
            (BookState::Settled, _) => Err(SettleError::ClosedAttempt {
                attempt: attempt.attempt_id.clone(),
            }),
            (BookState::InFlight, Closing::WrittenOff) => Err(SettleError::NotReleased {
                attempt: attempt.attempt_id.clone(),
            }),
            (BookState::Released, Closing::WrittenOff) => {
                self.ledger
                    .write_off(&attempt.reservation)
                    .map_err(SettleError::Ledger)?;
                let entry = guard
                    .attempts
                    .get_mut(&attempt.attempt_id)
                    .expect("attempt verified above");
                entry.state = BookState::WrittenOff;
                Ok(())
            }
            (BookState::WrittenOff, _) => Ok(()),
            (BookState::InFlight | BookState::Released, Closing::Released) => {
                self.ledger
                    .cancel(&attempt.reservation)
                    .map_err(SettleError::Ledger)?;
                let entry = guard
                    .attempts
                    .get_mut(&attempt.attempt_id)
                    .expect("attempt verified above");
                entry.state = BookState::Released;
                Ok(())
            }
        }
    }

    /// This scope's effective bounds and its subtree's counters. Capabilities
    /// ride on the report's limits, so a host gating tool or code execution reads
    /// them from the same place it reads the bounds that gate the calls.
    pub fn report(&self, inquiry: &InquiryId) -> Option<ScopeReport> {
        let guard = self.inner.lock().expect("delegation tree lock poisoned");
        let scope = guard.scopes.get(inquiry)?;
        let usage = subtree_usage(&guard, inquiry);
        Some(ScopeReport {
            inquiry: inquiry.clone(),
            depth: scope.depth,
            inquiries: usage.inquiries,
            calls: usage.calls,
            in_flight: usage.in_flight,
            output_bytes: usage.output_bytes,
            held_output_bytes: usage.held_output_bytes,
            over_delivered_bytes: usage.over_delivered_bytes,
            limits: scope.view(self.clock.now()),
        })
    }
}

/// The two ways an attempt closes without a receipt.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Closing {
    Released,
    WrittenOff,
}

#[derive(Default)]
struct Usage {
    inquiries: u64,
    calls: u64,
    in_flight: u64,
    output_bytes: u64,
    held_output_bytes: u64,
    over_delivered_bytes: u64,
}

/// Counters for one scope and every inquiry below it. Walking the subtree is
/// what makes a child unable to reset an ancestor's counter: the ancestor's
/// number is this sum, not a field a child could replace.
///
/// The walk is bounded, but not by depth alone: one level of delegation can hold
/// any number of siblings, so the scope count is capped by [`MAX_SCOPE_COUNT`]
/// and, when named, by each scope's own [`LimitAxis::Inquiries`] bound. Attempts
/// per scope are bounded by that scope's call bound when it names one, and
/// unbounded otherwise, so a host that declares no call bound should not be
/// surprised that a bound check costs proportionally to the attempts it has
/// already dispatched.
fn subtree_usage(inner: &Inner, inquiry: &InquiryId) -> Usage {
    let mut usage = Usage::default();
    let mut pending = vec![inquiry.clone()];
    while let Some(scope) = pending.pop() {
        usage.inquiries += 1;
        for attempt_id in inner.by_inquiry.get(&scope).into_iter().flatten() {
            if let Some(attempt) = inner.attempts.get(attempt_id) {
                usage.calls += 1;
                usage.output_bytes += attempt.output_bytes;
                // What a scope cannot spend again is its recorded output plus
                // what its open attempts still have coming. An in-flight or
                // released attempt holds its reservation; only a settled attempt
                // holds what actually arrived, and a written-off attempt holds
                // nothing, because its absence of charge was confirmed.
                match attempt.state {
                    BookState::InFlight => {
                        usage.in_flight += 1;
                        usage.held_output_bytes += attempt.reserved_bytes;
                    }
                    BookState::Released => usage.held_output_bytes += attempt.reserved_bytes,
                    BookState::Settled => {
                        usage.held_output_bytes += attempt.output_bytes;
                        usage.over_delivered_bytes +=
                            attempt.output_bytes.saturating_sub(attempt.reserved_bytes);
                    }
                    BookState::WrittenOff => {}
                }
            }
        }
        if let Some(children) = inner.children.get(&scope) {
            pending.extend(children.iter().cloned());
        }
    }
    usage
}

/// The tightest output bound carried by this scope or any ancestor, which is the
/// one an attempt must fit inside however it is dispatched.
fn tightest_output_bound(inner: &Inner, inquiry: &InquiryId) -> Option<u64> {
    ancestor_chain(inner, inquiry)
        .into_iter()
        .filter_map(|scope| {
            inner
                .scopes
                .get(&scope)
                .and_then(|scope| scope.max_output_bytes)
        })
        .min()
}

/// Classify a measured output against what was reserved and what the scope bound.
fn settlement_for(output_bytes: u64, reserved_bytes: u64, bound: Option<u64>) -> Settlement {
    if output_bytes <= reserved_bytes {
        Settlement::Admitted {
            output_bytes,
            reserved_bytes,
        }
    } else {
        Settlement::OverDelivered {
            output_bytes,
            reserved_bytes,
            over_reserved_bytes: output_bytes - reserved_bytes,
            over_bound_bytes: bound.map(|limit| output_bytes.saturating_sub(limit)),
        }
    }
}

/// Confirm a handle is the one this tree issued for the attempt it names, so a
/// copied, stale or reconstructed handle cannot close someone else's attempt.
/// Whether `entry` can still take `receipt`. A repeat of the receipt it
/// already settled with converges on that settlement; any other closed
/// outcome is refused.
fn check_open(
    entry: &Attempt,
    attempt: &AttemptId,
    receipt: &ExecutionReceipt,
    bound: Option<u64>,
) -> Result<Option<Settlement>, SettleError> {
    if entry.state == BookState::Settled {
        let settled_hash = entry.receipt_hash.clone().unwrap_or_default();
        if settled_hash == receipt.receipt_hash {
            return Ok(Some(settlement_for(
                entry.output_bytes,
                entry.reserved_bytes,
                bound,
            )));
        }
        return Err(SettleError::ConflictingSettlement {
            attempt: attempt.clone(),
            settled_hash,
            conflicting_hash: receipt.receipt_hash.clone(),
        });
    }
    if entry.state != BookState::InFlight && entry.state != BookState::Released {
        return Err(SettleError::ClosedAttempt {
            attempt: attempt.clone(),
        });
    }
    Ok(None)
}

/// Refuse a receipt sealed for another operation, one whose seal does not
/// cover its contents, or one whose measured cost the ledger's own estimate
/// rule rejects, so an unrepresentable cost cannot enter either book.
fn attribute_receipt(
    entry: &Attempt,
    attempt: &AttemptId,
    receipt: &ExecutionReceipt,
) -> Result<(), SettleError> {
    if receipt.operation_id != entry.operation_id {
        return Err(SettleError::UnrelatedReceipt {
            attempt: attempt.clone(),
            expected: entry.operation_id.clone(),
            found: receipt.operation_id.clone(),
        });
    }
    if !receipt.verify_hash() {
        return Err(SettleError::UnverifiedReceipt {
            attempt: attempt.clone(),
            receipt_hash: receipt.receipt_hash.clone(),
        });
    }
    validate_estimate(receipt.cost).map_err(|error| SettleError::InvalidCost {
        attempt: attempt.clone(),
        reason: match error {
            BudgetError::InvalidEstimate { reason } => reason,
            other => other.to_string(),
        },
    })
}

fn verify_handle(attempt: &AttemptHandle, entry: &Attempt) -> Result<(), SettleError> {
    if attempt.inquiry == entry.inquiry
        && attempt.operation_id == entry.operation_id
        && attempt.invocation_id == entry.invocation_id
        && attempt.reservation == entry.reservation
    {
        Ok(())
    } else {
        Err(SettleError::UnboundHandle {
            attempt: attempt.attempt_id.clone(),
        })
    }
}

/// `instant + duration`, or `None` when the platform cannot represent the result.
fn now_plus(now: Instant, millis: u64) -> Option<Instant> {
    now.checked_add(Duration::from_millis(millis))
}

/// The tighter of two bounds, treating a bound one side leaves unbounded as the
/// other side's number rather than as infinity.
fn intersect(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (bound, None) | (None, bound) => bound,
    }
}

/// Output size recorded for a receipt: the length of its compact JSON encoding.
fn output_len(receipt: &ExecutionReceipt) -> u64 {
    receipt.output.to_string().len() as u64
}

/// A child's bounds, each narrowed against its parent's on the same axis.
struct ChildLimits {
    max_depth: Option<u32>,
    max_inquiries: Option<u64>,
    max_calls: Option<u64>,
    max_concurrent: Option<u64>,
    max_wall_millis: Option<u64>,
    max_output_bytes: Option<u64>,
}

impl ChildLimits {
    /// Narrow every requested bound, refusing the first axis that widens, in
    /// the order depth, calls, concurrency, wall time, output, inquiries.
    fn narrow(
        parent_scope: &Scope,
        requested: &TreeLimits,
        parent: &InquiryId,
    ) -> Result<Self, DelegateError> {
        let max_depth = child_depth(parent_scope, requested.max_depth, parent)?;
        let max_calls = narrow(
            LimitAxis::Calls,
            requested.max_calls,
            parent_scope.max_calls,
        )?;
        let max_concurrent = narrow(
            LimitAxis::Concurrent,
            requested.max_concurrent,
            parent_scope.max_concurrent,
        )?;
        let max_wall_millis = narrow(
            LimitAxis::WallMillis,
            requested.max_wall_millis,
            parent_scope.max_wall_millis,
        )?;
        let max_output_bytes = narrow(
            LimitAxis::OutputBytes,
            requested.max_output_bytes,
            parent_scope.max_output_bytes,
        )?;
        let max_inquiries = narrow(
            LimitAxis::Inquiries,
            requested.max_inquiries,
            parent_scope.max_inquiries,
        )?;
        Ok(Self {
            max_depth,
            max_inquiries,
            max_calls,
            max_concurrent,
            max_wall_millis,
            max_output_bytes,
        })
    }
}

/// Refuse a child when the parent's subtree or the whole tree is full.
///
/// Breadth needs its own bound because depth does not supply one: a parent
/// with depth left can still be full of siblings. The count is only walked
/// when the parent actually named a breadth bound.
fn check_room(
    inner: &Inner,
    parent_scope: &Scope,
    parent: &InquiryId,
) -> Result<(), DelegateError> {
    if let Some(limit) = parent_scope.max_inquiries {
        if subtree_usage(inner, parent).inquiries >= limit {
            return Err(DelegateError::InquiriesExhausted {
                inquiry: parent.clone(),
                max_inquiries: limit,
            });
        }
    }
    if inner.scopes.len() as u64 >= MAX_SCOPE_COUNT {
        return Err(DelegateError::ScopeCeilingReached {
            inquiry: parent.clone(),
            ceiling: MAX_SCOPE_COUNT,
        });
    }
    Ok(())
}

/// A child inherits its parent's absolute window and cannot extend it. A
/// declared window is measured against the time the parent has left, not
/// against the parent's original declaration; an omitted one is the
/// parent's own declaration and needs no such comparison, because the
/// parent's deadline already bounds it.
fn check_window(
    now: Instant,
    parent_deadline: Option<Instant>,
    declared_millis: Option<u64>,
) -> Result<(), DelegateError> {
    if let (Some(millis), Some(parent_deadline)) = (declared_millis, parent_deadline) {
        let remaining = parent_deadline.saturating_duration_since(now).as_millis();
        let remaining = remaining.min(u64::MAX as u128) as u64;
        if millis > remaining {
            return Err(DelegateError::Widened {
                axis: LimitAxis::WallMillis,
                requested: millis,
                ceiling: remaining,
            });
        }
    }
    Ok(())
}

/// The child's deadline: `min(parent's deadline, now + declared)`. A narrow
/// wall request only moves the deadline earlier than the parent's.
fn child_deadline(
    now: Instant,
    parent_deadline: Option<Instant>,
    declared_millis: Option<u64>,
    parent: &InquiryId,
) -> Result<Option<Instant>, DelegateError> {
    check_window(now, parent_deadline, declared_millis)?;
    let requested_deadline = declared_millis
        .map(|millis| {
            now_plus(now, millis).ok_or_else(|| DelegateError::DeadlineUnrepresentable {
                inquiry: parent.clone(),
                requested_millis: millis,
            })
        })
        .transpose()?;
    Ok(match (parent_deadline, requested_deadline) {
        (Some(parent_deadline), Some(child_deadline)) => Some(parent_deadline.min(child_deadline)),
        (parent_deadline, child_deadline) => parent_deadline.or(child_deadline),
    })
}

/// The capabilities a child holds: the parent's, or a subset it names.
fn child_capabilities(
    wanted: Option<&BTreeSet<String>>,
    parent_scope: &Scope,
) -> Result<BTreeSet<String>, DelegateError> {
    let Some(wanted) = wanted else {
        return Ok(parent_scope.capabilities.clone());
    };
    if let Some(extra) = wanted.difference(&parent_scope.capabilities).next() {
        return Err(DelegateError::CapabilityNotGranted {
            capability: extra.clone(),
        });
    }
    Ok(wanted.clone())
}

/// Resolve a child's depth bound. Growing from a scope with no delegations left
/// is exhaustion; asking for more depth than the parent can still give is
/// widening, which is the more specific answer.
fn child_depth(
    parent: &Scope,
    requested: Option<u32>,
    inquiry: &InquiryId,
) -> Result<Option<u32>, DelegateError> {
    let ceiling = parent.max_depth.map(|depth| depth.saturating_sub(1));
    if let (Some(want), Some(limit)) = (requested, ceiling) {
        if want > limit {
            return Err(DelegateError::Widened {
                axis: LimitAxis::Depth,
                requested: u64::from(want),
                ceiling: u64::from(limit),
            });
        }
    }
    if parent.max_depth == Some(0) {
        return Err(DelegateError::DepthExhausted {
            inquiry: inquiry.clone(),
            max_depth: 0,
        });
    }
    Ok(match (requested, ceiling) {
        (Some(want), _) => Some(want),
        (None, ceiling) => ceiling,
    })
}

/// Scope ids from the root down to `inquiry`, inclusive.
fn ancestor_chain(inner: &Inner, inquiry: &InquiryId) -> Vec<InquiryId> {
    let mut chain = Vec::new();
    let mut cursor = Some(inquiry.clone());
    while let Some(id) = cursor {
        cursor = inner.scopes.get(&id).and_then(|scope| scope.parent.clone());
        chain.push(id);
    }
    chain.reverse();
    chain
}

/// Refuse a dispatch that would break any bound owned by an ancestor of the
/// scope. Each ancestor's bound is measured over that ancestor's own subtree:
/// a bound narrows going down, and so does subtree usage, so checking only the
/// scope would miss work already held elsewhere in the tree, and checking only
/// the root would enforce a narrowing a root never asked for.
///
/// The output decision is taken over the whole chain at once, because `allowance`
/// is `None` exactly when the host declared no ceiling: under any bounded ancestor
/// that is a missing declaration rather than a zero one.
fn check_ancestor_bounds(
    inner: &Inner,
    inquiry: &InquiryId,
    allowance: Option<u64>,
) -> Result<(), DispatchError> {
    let mut tightest_bound: Option<u64> = None;
    let mut least_remaining: Option<u64> = None;
    for scope_id in ancestor_chain(inner, inquiry) {
        let Some(scope) = inner.scopes.get(&scope_id) else {
            continue;
        };
        let usage = subtree_usage(inner, &scope_id);
        check_bound(LimitAxis::Calls, usage.calls, scope.max_calls)?;
        check_bound(LimitAxis::Concurrent, usage.in_flight, scope.max_concurrent)?;
        if let Some(limit) = scope.max_output_bytes {
            let remaining = limit.saturating_sub(usage.held_output_bytes);
            tightest_bound = intersect(tightest_bound, Some(limit));
            least_remaining = intersect(least_remaining, Some(remaining));
        }
    }
    check_output_allowance(inquiry, allowance, tightest_bound, least_remaining)
}

/// Refuse a dispatch on an axis whose bound is already used up.
fn check_bound(axis: LimitAxis, used: u64, limit: Option<u64>) -> Result<(), DispatchError> {
    match limit {
        Some(limit) if used >= limit => Err(DispatchError::Scope { axis, used, limit }),
        _ => Ok(()),
    }
}

/// Under any bounded ancestor an undeclared allowance is a missing
/// declaration, and a declared one must fit the least output left.
fn check_output_allowance(
    inquiry: &InquiryId,
    allowance: Option<u64>,
    tightest_bound: Option<u64>,
    least_remaining: Option<u64>,
) -> Result<(), DispatchError> {
    let Some(allowance) = allowance else {
        return match tightest_bound {
            Some(bound) => Err(DispatchError::OutputAllowanceUndeclared {
                inquiry: inquiry.clone(),
                bound,
            }),
            None => Ok(()),
        };
    };
    if let (Some(remaining), Some(_)) = (least_remaining, tightest_bound) {
        if allowance > remaining {
            return Err(DispatchError::OutputAllowanceExceeded {
                requested: allowance,
                remaining,
            });
        }
    }
    Ok(())
}

fn narrow(
    axis: LimitAxis,
    requested: Option<u64>,
    parent: Option<u64>,
) -> Result<Option<u64>, DelegateError> {
    match (requested, parent) {
        (Some(value), Some(ceiling)) if value > ceiling => Err(DelegateError::Widened {
            axis,
            requested: value,
            ceiling,
        }),
        (Some(value), Some(ceiling)) => Ok(Some(value.min(ceiling))),
        (Some(value), None) => Ok(Some(value)),
        (None, parent) => Ok(parent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    fn spec<'a>(operation_id: &'a str, invocation_id: &'a str) -> AttemptSpec<'a> {
        AttemptSpec {
            operation_id,
            invocation_id,
            kind: SpendKind::RecursiveCall,
            estimated: CostEstimate::default(),
            model_id: None,
            output_allowance: None,
            required_capabilities: &[],
        }
    }

    #[test]
    fn attempt_identity_is_scoped_to_its_inquiry() {
        let ledger = BudgetLedger::new(BudgetLimits::default());
        let tree = DelegationTree::new(&ledger, TreeLimits::default(), caps(&[]))
            .expect("an unbounded root is honoured");
        let child = tree
            .delegate(tree.root(), &ScopeRequest::inherit())
            .unwrap();

        let root_attempt = tree
            .dispatch(tree.root(), &spec("probe", "call-1"))
            .unwrap();
        let child_attempt = tree.dispatch(&child, &spec("probe", "call-1")).unwrap();

        assert_eq!(
            root_attempt.attempt_id.as_str(),
            root_attempt.reservation.invocation_id,
            "the ledger's invocation identity is the attempt identity"
        );
        assert_ne!(
            root_attempt.attempt_id, child_attempt.attempt_id,
            "a delegated subquestion may legitimately re-ask the same operation"
        );
        assert_eq!(tree.report(tree.root()).unwrap().calls, 2);
    }

    fn inquiry() -> InquiryId {
        InquiryId("q".to_string())
    }

    fn attempt() -> AttemptId {
        AttemptId("a".to_string())
    }

    fn ledger_error() -> BudgetError {
        BudgetError::ConcurrencyExceeded {
            in_flight: 2,
            limit: 2,
        }
    }

    #[test]
    fn every_limit_axis_has_its_wire_label() {
        let axes = [
            (LimitAxis::Depth, "depth"),
            (LimitAxis::Inquiries, "inquiries"),
            (LimitAxis::Calls, "calls"),
            (LimitAxis::Concurrent, "concurrent"),
            (LimitAxis::WallMillis, "wall_millis"),
            (LimitAxis::OutputBytes, "output_bytes"),
        ];
        for (axis, label) in axes {
            assert_eq!(axis.to_string(), label);
            assert_eq!(serde_json::to_value(axis).unwrap(), json!(label));
        }
    }

    #[test]
    fn every_delegate_error_message_is_pinned() {
        let cases = [
            (
                DelegateError::Widened {
                    axis: LimitAxis::Calls,
                    requested: 5,
                    ceiling: 3,
                },
                "child scope widens calls: 5 requested against a ceiling of 3",
            ),
            (
                DelegateError::CapabilityNotGranted {
                    capability: "net".to_string(),
                },
                "capability 'net' was never granted to the parent scope",
            ),
            (
                DelegateError::DepthExhausted {
                    inquiry: inquiry(),
                    max_depth: 0,
                },
                "inquiry 'q' cannot delegate again at depth bound 0",
            ),
            (
                DelegateError::InquiriesExhausted {
                    inquiry: inquiry(),
                    max_inquiries: 4,
                },
                "inquiry 'q' subtree already holds 4 inquiries",
            ),
            (
                DelegateError::ScopeCeilingReached {
                    inquiry: inquiry(),
                    ceiling: 4096,
                },
                "inquiry 'q' cannot grow: the tree holds its ceiling of 4096 scopes",
            ),
            (
                DelegateError::DeadlineExceeded { inquiry: inquiry() },
                "inquiry 'q' has spent its wall-time budget",
            ),
            (
                DelegateError::DeadlineUnrepresentable {
                    inquiry: inquiry(),
                    requested_millis: 9,
                },
                "inquiry 'q' requested a 9 ms window that cannot be represented as a deadline",
            ),
            (
                DelegateError::UnknownInquiry { inquiry: inquiry() },
                "unknown inquiry 'q'",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn every_dispatch_error_message_is_pinned() {
        let cases = [
            (
                DispatchError::Scope {
                    axis: LimitAxis::Concurrent,
                    used: 2,
                    limit: 2,
                },
                "concurrent bound reached: 2 used of 2",
            ),
            (
                DispatchError::OutputAllowanceExceeded {
                    requested: 10,
                    remaining: 4,
                },
                "output allowance 10 exceeds the 4 bytes left in this scope",
            ),
            (
                DispatchError::OutputAllowanceUndeclared {
                    inquiry: inquiry(),
                    bound: 64,
                },
                "inquiry 'q' holds an output bound of 64 bytes, so the attempt must declare an \
                 output allowance; 0 is a declaration of no payload, not of unbounded output",
            ),
            (
                DispatchError::CapabilityNotHeld {
                    inquiry: inquiry(),
                    capability: "net".to_string(),
                },
                "inquiry 'q' was never granted capability 'net' that this attempt requires",
            ),
            (
                DispatchError::DeadlineExceeded { inquiry: inquiry() },
                "inquiry 'q' has spent its wall-time budget",
            ),
            (
                DispatchError::DuplicateAttempt { attempt: attempt() },
                "attempt 'a' is already dispatched in this inquiry",
            ),
            (
                DispatchError::UnknownInquiry { inquiry: inquiry() },
                "unknown inquiry 'q'",
            ),
            (
                DispatchError::Ledger(ledger_error()),
                "shared ledger refused the reservation: concurrency limit 2 reached with 2 in flight",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn every_settle_error_message_is_pinned() {
        let cases = [
            (
                SettleError::UnknownAttempt { attempt: attempt() },
                "unknown attempt 'a'",
            ),
            (
                SettleError::UnboundHandle { attempt: attempt() },
                "handle for attempt 'a' is not the one this tree issued for it",
            ),
            (
                SettleError::UnrelatedReceipt {
                    attempt: attempt(),
                    expected: "probe".to_string(),
                    found: "other".to_string(),
                },
                "receipt for operation 'other' cannot settle attempt 'a', which called 'probe'",
            ),
            (
                SettleError::UnverifiedReceipt {
                    attempt: attempt(),
                    receipt_hash: "h1".to_string(),
                },
                "receipt 'h1' does not verify against its own contents, so it cannot settle \
                 attempt 'a'",
            ),
            (
                SettleError::InvalidCost {
                    attempt: attempt(),
                    reason: "negative".to_string(),
                },
                "receipt for attempt 'a' has an invalid cost: negative",
            ),
            (
                SettleError::ConflictingSettlement {
                    attempt: attempt(),
                    settled_hash: "h1".to_string(),
                    conflicting_hash: "h2".to_string(),
                },
                "attempt 'a' already settled with receipt 'h1'; receipt 'h2' cannot rewrite that \
                 outcome",
            ),
            (
                SettleError::ClosedAttempt { attempt: attempt() },
                "attempt 'a' is closed by an outcome other than a receipt",
            ),
            (
                SettleError::NotReleased { attempt: attempt() },
                "attempt 'a' is still in flight; release it as uncertain before writing it off",
            ),
            (
                SettleError::Ledger(ledger_error()),
                "shared ledger refused the settlement: concurrency limit 2 reached with 2 in flight",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn shifted_clock_measures_advance_without_sleeping() {
        let clock = ShiftedClock::new();
        let start = clock.now();
        clock.advance(250);
        assert_eq!(clock.now() - start, Duration::from_millis(250));
        assert_eq!(clock.offset_millis(), 250);
    }

    #[test]
    fn a_reservation_only_breach_is_not_reported_as_a_bound_breach() {
        // Reserved 30, no scope bound anywhere: over-delivery by 16 bytes, but
        // `over_bound_bytes` stays None so a host cannot mistake it for a
        // ceiling violation.
        assert_eq!(
            settlement_for(46, 30, None),
            Settlement::OverDelivered {
                output_bytes: 46,
                reserved_bytes: 30,
                over_reserved_bytes: 16,
                over_bound_bytes: None,
            }
        );
        // The same result inside a 40-byte scope breaches that bound by 6.
        assert_eq!(
            settlement_for(46, 30, Some(40)),
            Settlement::OverDelivered {
                output_bytes: 46,
                reserved_bytes: 30,
                over_reserved_bytes: 16,
                over_bound_bytes: Some(6),
            }
        );
        // Exactly at the reservation is admitted, and a scope bound the result
        // fits inside does not make it a breach.
        assert_eq!(
            settlement_for(30, 30, Some(25)),
            Settlement::Admitted {
                output_bytes: 30,
                reserved_bytes: 30,
            }
        );
    }
}
