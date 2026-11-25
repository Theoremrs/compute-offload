//! Bounded positive-reachability derived views: the first honest W10 slice.
//!
//! One view over one host-supplied base relation: base rows `edge(src, dst)`, each under a
//! stable host-assigned [`FactId`], and conclusions `path(src, dst)` maintained under a
//! single pinned positive Datalog program ([`ViewDefinition`]). A consumer delivers numbered
//! [`Update`]s, reads the full derived output, and asks which source revision the view is
//! complete through ([`IncrementalView::snapshot_at`]).
//!
//! # Maintained incrementally, never rebuilt by re-evaluating the snapshot
//!
//! - the base relation, by stable fact identity, so an insert, a retraction and a correction
//!   are map operations rather than scans;
//! - the conclusion set and *every* support the pinned program offers for each conclusion
//!   ([`Support`] names the premise that justified it]), so a conclusion with another
//!   independent derivation survives the removal of one of its premises;
//! - the reverse indexes in `State`, which confine a retraction to the conclusions and
//!   dependent context handles the removed premise actually reaches;
//! - applied update identities, the completed frontier and the held revisions.
//!
//! # What falls back, and how much
//!
//! - **A retraction repairs its affected region by deleting and re-deriving it.** Every
//!   conclusion that cited the removed row, closed under the program's own join, is deleted and
//!   then re-derived from the surviving base rows; whatever cannot be re-derived is a genuine
//!   retraction, and a conclusion that still has an independent derivation comes back. Deleting
//!   the whole region rather than decrementing each conclusion's support set one at a time is
//!   what makes this sound: inside a positive cycle two conclusions can otherwise keep
//!   justifying each other after the only real path into the cycle is gone. Unaffected
//!   conclusions are never revisited. This is affected-source recomputation over retained state
//!   (DRed), not a general differential-dataflow engine, not the Differential Dataflow prototype
//!   named in the architecture's Section 12 catalog, and it takes no new engine dependency.
//! - **`CO-INC-01` fresh equivalence is a consumer comparison.** No revision re-evaluates the
//!   snapshot ([`Maintenance::whole_snapshot_reevaluated`] is always `false`), so this view
//!   cannot assert agreement about itself. [`Assurance`] publishes the rule-pack and fact-pack
//!   identities pinning the exact program and complete base snapshot a fresh evaluation must
//!   reproduce, and `tests/incremental_view.rs` performs that comparison against the pinned
//!   Datalog runtime and the shipped `DatalogExecutor` reachability operation at every
//!   revision.
//! - **The snapshot's content identity is re-hashed each revision**
//!   ([`IncrementalView::fact_pack`]) because it is that comparison handle: hashing, not
//!   evaluation.
//! - **A revision that breaches a ceiling is rolled back, not truncated**, so state and the
//!   frontier move together or not at all. The rollback copy is a clone of retained maps
//!   bounded by the ceilings, not a re-evaluation; an undo journal would avoid it and is the
//!   follow-up if the copy ever shows in measurements.
//!
//! # Deliberately out of scope
//!
//! - **One program, pinned.** [`ViewDefinition::parse`] admits byte-identical reachability text
//!   and refuses everything else, naming the first line that differs. There is no rule parser
//!   and no claim about any other program: negation, aggregates, extra relations and
//!   non-`String` columns cannot be expressed, so [`ViewError::UnsupportedSemantics`] is a
//!   refusal, not a best-effort approximation. `CO-INC-06` is met for this bounded shape by that
//!   refusal plus the decline path; general stratified negation is not delivered.
//! - **Durability is deferred, so this slice is partial on `CO-INC-03` and `CO-INC-05`.**
//!   Applied identities, the frontier and derived state live in process memory only; no restart
//!   recovery exists. The `resumable::FileCheckpointStore` already in the crate models a
//!   synthesis run's reply lifecycle (`PendingSynthesis`, `SynthesisResult`, locked run
//!   directories), not a view's base snapshot and support state, so reusing it would bend
//!   another component's record vocabulary instead of reusing a capability. Duplicate and
//!   out-of-order policy is therefore in-process only. What *is* bounded rather than left to grow
//!   quietly: the replay identity of every accepted revision is retained in full and the view
//!   refuses further admissions at [`ViewBudget::max_accepted_updates`], instead of forgetting an
//!   identity and letting a retry re-apply it.
//! - **A learned or interpretive change is never answered incrementally.** An [`Update`] carrying
//!   [`SemanticChange`]s is declined with the conclusions and context handles it affects
//!   enumerated, leaving exact state and the frontier where they were.
//! - Historical snapshots are not retained: a revision below the frontier is
//!   [`Snapshot::Superseded`], never served from live state, so a current view cannot pretend to
//!   be a historical answer.
//! - Nothing here resolves a corpus handle, authorizes execution, or claims a source is true.
//!   Conclusions are logical consequences of the base rows the host supplied.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::contracts::{BackendId, ContractError, InvocationId, ReceiptId, RelationId, RowId};
use crate::executors::REACHABILITY_RULES;

/// The backend whose semantics every assurance reports. A backend that re-evaluated a whole
/// snapshot would advertise a different identity rather than report incremental work.
pub const VIEW_BACKEND: &str = "compute-offload.incremental.reachability";

/// Version of those semantics. Bump when the advertised rules change, so a consumer can tell
/// which rules produced an assurance.
pub const VIEW_BACKEND_VERSION: &str = "v1";

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn backend_id() -> BackendId {
    BackendId::new(VIEW_BACKEND).expect("VIEW_BACKEND is a valid backend identity")
}

/// The crate's validated identifier rule, reused rather than reinvented.
macro_rules! identities {
    ($($(#[$meta:meta])* $name:ident => $inner:ident),+ $(,)?) => {$(
        $(#[$meta])*
        #[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name($inner);
        impl $name {
            /// Parse a host-assigned identifier without normalization or truncation.
            pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
                Ok(Self($inner::new(value)?))
            }
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0.as_str())
            }
        }
    )+};
}

identities! {
    /// A derived view identity. A view is a relation, so it carries the crate's relation
    /// identity rather than a new one.
    ViewId => RelationId,
    /// Stable base-row identity. It outlives the row's endpoints: a correction keeps it.
    FactId => RowId,
    /// One delivered update. Retries are recognised by this identity.
    UpdateId => InvocationId,
}

/// A node identity, validated by the crate's identifier rule so it is bounded and can never
/// smuggle a structured value.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NodeId(String);

impl NodeId {
    pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
        let value = value.into();
        crate::contracts::SourceId::new(value.clone())?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for NodeId {
    type Error = ContractError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<NodeId> for String {
    fn from(value: NodeId) -> Self {
        value.0
    }
}

/// A conclusion's identity is the pair itself, never a position in a collection.
pub type Pair = (NodeId, NodeId);

/// The conclusions one retraction deleted, each with the supports it held.
type DeletedRegion = BTreeMap<Pair, BTreeSet<Support>>;

/// One change to the base relation, under a stable fact identity. A row the view already
/// holds, or already lacks, moves nothing; see [`Applied::unchanged`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Insert {
        fact: FactId,
        src: NodeId,
        dst: NodeId,
    },
    Retract {
        fact: FactId,
    },
    /// Retarget an existing row while keeping its identity. An entity merge or corrected
    /// extraction is a correction, not a delete plus an insert under a new identity.
    Correct {
        fact: FactId,
        src: NodeId,
        dst: NodeId,
    },
}

impl Change {
    fn fact(&self) -> &FactId {
        match self {
            Self::Insert { fact, .. } | Self::Retract { fact } | Self::Correct { fact, .. } => fact,
        }
    }
}

/// A change to interpretation, evidence class or a learned judgment. The view holds no such
/// artifact, so it can only name what revising one would affect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticChange {
    /// Host-declared semantic axis, for example `learned_judgment`.
    pub kind: String,
    /// The row whose interpretation changed, when the change is scoped to one row.
    pub target: Option<FactId>,
    /// The host's own description, for the receipt that records the decline.
    pub detail: String,
}

/// One revision of maintenance work, with the revision number the host assigned it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub sequence: u64,
    pub id: UpdateId,
    #[serde(default)]
    pub changes: Vec<Change>,
    #[serde(default)]
    pub semantic: Vec<SemanticChange>,
}

fn exact_update_digest(update: &Update) -> String {
    debug_assert!(update.semantic.is_empty());
    digest(&serde_json::to_vec(update).expect("an exact update serializes"))
}

/// Ceilings on the bounded shape. A view never truncates or partially applies a revision:
/// breaching a ceiling refuses it as [`UpdateOutcome::Incomplete`], leaves the frontier where it
/// was and keeps the revision pending for an honest retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewBudget {
    pub max_base_facts: usize,
    pub max_derived_facts: usize,
    pub max_supports_per_conclusion: usize,
    pub max_changes_per_update: usize,
    pub max_pending_updates: usize,
    /// Total revisions whose identity and payload digest the view retains. Reaching it refuses
    /// new revisions with [`ViewError::LimitExceeded`] on axis `accepted_updates` while every
    /// already-applied identity stays recognised, so duplicate prevention never degrades to
    /// "forget and re-apply".
    pub max_accepted_updates: usize,
    pub max_context_refs: usize,
    /// Logical worklist events and support visits, not measured CPU or a
    /// wall-clock deadline. Retained-state cloning is bounded separately by
    /// the limits on the size of the view.
    pub max_work_per_revision: u64,
}

impl Default for ViewBudget {
    fn default() -> Self {
        Self {
            max_base_facts: 512,
            max_derived_facts: 4096,
            max_supports_per_conclusion: 32,
            max_changes_per_update: 16,
            max_pending_updates: 16,
            max_accepted_updates: 4096,
            max_context_refs: 64,
            max_work_per_revision: 262_144,
        }
    }
}

/// Why a conclusion holds, under the pinned program.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    /// The base rule: the conclusion is a base row.
    Fact { fact: FactId },
    /// The transitive rule with `edge(src, via)` as the edge premise and `path(via, dst)` as the
    /// path premise. Naming the edge makes the conclusion's own premise addressable, so a
    /// retraction finds exactly the supports it invalidates.
    Join { via: NodeId, edge: FactId },
}

/// A base row as a consumer sees it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BaseRow {
    pub id: FactId,
    pub src: NodeId,
    pub dst: NodeId,
}

/// A derived conclusion with every support the view retained for it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PathRow {
    pub src: NodeId,
    pub dst: NodeId,
    pub supports: Vec<Support>,
}

/// A context artifact that cites one derived conclusion. The handle stays with the host; the
/// view keeps only the dependency, so a retraction can invalidate it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRef {
    pub receipt: ReceiptId,
    pub src: NodeId,
    pub dst: NodeId,
}

/// What a revision actually touched: the maintained-versus-recomputed split, observable per
/// revision instead of only in prose.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Maintenance {
    /// Distinct base rows the revision examined, including a retry that changed nothing.
    pub base_rows_touched: usize,
    /// Conclusions examined for invalidation plus conclusions whose support set changed.
    pub conclusions_examined: usize,
    /// Conclusions the view still holds with exactly the derivations they had before the
    /// delivery. Counted from the retained maps, so no conclusion is re-evaluated to produce it.
    pub conclusions_preserved: usize,
    /// Always `false` for [`VIEW_BACKEND`].
    pub whole_snapshot_reevaluated: bool,
}

/// The identities a consumer needs to reproduce the `CO-INC-01` fresh comparison.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assurance {
    /// Which maintenance semantics produced this assurance, as a typed identity.
    pub backend: BackendId,
    pub backend_version: String,
    /// Pinned program identity; equal to the rule pack the shipped evaluator reports.
    pub rule_pack: String,
    /// Content identity of the complete base snapshot at `revision`, in canonical order.
    pub fact_pack: String,
    pub revision: u64,
    pub maintained: Maintenance,
}

/// A revision applied by maintenance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Applied {
    /// The revision the consumer delivered.
    pub revision: u64,
    /// The source revision the view is complete through, after draining held revisions that
    /// became contiguous with this one.
    pub frontier: u64,
    /// Held revisions folded in after this one, in order.
    pub drained: Vec<u64>,
    /// The base rows that moved, in delivery order. A revision drained into this delivery keeps
    /// its own entries, so the log shows both sides of a movement that cancelled out later instead
    /// of hiding it; the derived sets above are netted because a consumer reconstructs the derived
    /// output from them.
    pub base: Vec<Change>,
    /// Rows a change restated: an identical insert, a retraction of an absent row, or a
    /// correction to the endpoints the row already had.
    pub unchanged: Vec<FactId>,
    pub inserted: Vec<PathRow>,
    /// Conclusions the view stopped deriving over this delivery, each carrying every support it
    /// held at the delivery's start. Under a positive cycle a conclusion can hold several
    /// derivations that all depend on the same removed path, so this is the set it held rather
    /// than a single witness picked arbitrarily.
    pub retracted: Vec<PathRow>,
    /// Conclusions the view derived both before and after this delivery, with different
    /// derivations. A conclusion the affected-region pass deleted and re-derived identically is
    /// not here: it never moved, it was only repaired around.
    pub supports_changed: Vec<Pair>,
    pub invalidated_context: Vec<ReceiptId>,
    pub assurance: Assurance,
}

/// One delivery's outcome. Each variant is a documented policy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum UpdateOutcome {
    /// Maintenance applied the revision. Boxed because this is the one bulky variant, so a
    /// consumer that only needs the outcome does not pay for it on every delivery; the wire
    /// shape is unchanged.
    Applied(Box<Applied>),
    /// Held because an earlier revision has not arrived. `waiting` names every held identity,
    /// so a gap is never invisible.
    Deferred {
        revision: u64,
        frontier: u64,
        waiting: Vec<Pending>,
    },
    /// Recognised as a delivery the view already applied; nothing moved.
    Duplicate { revision: u64, frontier: u64 },
    /// Unanswerable incrementally. State and frontier do not move; the named artifacts are the
    /// host's recomputation obligation.
    Declined {
        revision: u64,
        frontier: u64,
        reason: DeclineReason,
        /// Conclusions whose derivations depend on the changed rows, or every conclusion the
        /// view holds when a change is not scoped to one row.
        affected_paths: Vec<Pair>,
        /// Context handles citing those conclusions.
        affected_context: Vec<ReceiptId>,
    },
    /// Refused for exceeding the bounded shape, rolled back, and left pending.
    Incomplete {
        requested: u64,
        frontier: u64,
        reason: IncompleteReason,
    },
}

impl UpdateOutcome {
    pub fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate { .. })
    }

    /// The source revision through which the view is complete after this delivery.
    pub fn frontier(&self) -> u64 {
        match self {
            Self::Applied(applied) => applied.frontier,
            Self::Deferred { frontier, .. }
            | Self::Duplicate { frontier, .. }
            | Self::Declined { frontier, .. }
            | Self::Incomplete { frontier, .. } => *frontier,
        }
    }
}

/// A held revision, identified by the delivery the view is holding.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub id: UpdateId,
    pub sequence: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclineReason {
    /// No validated incremental rule exists for these axes. Every axis in the update is named,
    /// because the affected artifacts reported are closed over all of them.
    UnsupportedSemantic { kinds: Vec<String> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncompleteReason {
    BaseCeiling { limit: usize },
    DerivedCeiling { limit: usize },
    SupportCeiling { limit: usize },
    WorkCeiling { limit: u64 },
}

/// The answer to "through which revision is this view complete?".
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Snapshot {
    /// No earlier revision is outstanding; at the frontier, processing is complete through
    /// `revision`. The only variant a consumer may treat as current.
    Current { revision: u64, assurance: Assurance },
    /// The requested revision is not processed. `frontier` says where processing really is
    /// complete and `waiting` names the held identities.
    Pending {
        requested: u64,
        frontier: u64,
        waiting: Vec<Pending>,
    },
    /// The requested revision predates the frontier. Historical snapshots are not retained
    /// (`CO-INC-05`), so a current view never presents itself as a historical answer.
    Superseded { requested: u64, frontier: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum ViewError {
    /// The requested program is not the pinned one, so its semantics are unadvertised.
    #[error("unsupported semantics: {reason}")]
    UnsupportedSemantics { reason: String },
    /// The delivery asks for more than admission allows. Unlike [`UpdateOutcome::Incomplete`],
    /// nothing was attempted: the revision is refused before it can touch state and stays
    /// available for an honest retry.
    #[error("view {axis} exceeds {maximum}")]
    LimitExceeded { axis: String, maximum: u64 },
    /// One update identity carried two payloads, two identities claimed one revision slot, or a
    /// delivery reuses a committed slot.
    #[error("revision {slot} is already claimed by {claimed}")]
    UpdateIdentityConflict { slot: u64, claimed: UpdateId },
    /// A change names a row the view does not hold.
    #[error("unknown base fact {fact}")]
    UnknownFact { fact: FactId },
    /// An insert reuses a live identity for different endpoints, which a `Correct` expresses.
    #[error("base fact {fact} already holds different endpoints")]
    FactIdentityConflict { fact: FactId },
    /// A context handle named a conclusion the view does not derive.
    #[error("no derived conclusion {src} to {dst} to cite")]
    UnknownPath { src: NodeId, dst: NodeId },
}

impl ViewError {
    fn limit(axis: &str, maximum: u64) -> Self {
        Self::LimitExceeded {
            axis: axis.into(),
            maximum,
        }
    }
}

/// The one program a view maintains, with its content identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewDefinition {
    id: ViewId,
    program: String,
    rule_pack: String,
}

impl ViewDefinition {
    /// The canonical bounded shape: positive reachability under the pinned program.
    pub fn reachability(id: ViewId) -> Self {
        Self::parse(id, REACHABILITY_RULES)
            .expect("the pinned program is by definition the shape this view admits")
    }

    /// Admit only byte-identical reachability text. Anything else is refused with the first line
    /// that differs, so an unadvertised program is never approximated: this view has no parser
    /// and makes no claim about any other program's semantics.
    pub fn parse(id: ViewId, program: &str) -> Result<Self, ViewError> {
        if program != REACHABILITY_RULES {
            let pinned: Vec<&str> = REACHABILITY_RULES.lines().collect();
            let given: Vec<&str> = program.lines().collect();
            let differing = pinned
                .iter()
                .zip(given.iter())
                .find(|(one, other)| one != other)
                .map(|(one, _)| *one)
                .unwrap_or_else(|| pinned[given.len().min(pinned.len() - 1)]);
            return Err(ViewError::UnsupportedSemantics {
                reason: format!(
                    "this view advertises exactly the pinned positive reachability program; the \
                     given text differs at `{differing}`, whose incremental semantics are not \
                     established here"
                ),
            });
        }
        Ok(Self {
            id,
            program: program.to_owned(),
            rule_pack: digest(program.as_bytes()),
        })
    }

    pub fn id(&self) -> &ViewId {
        &self.id
    }

    /// The exact program text whose bytes [`ViewDefinition::rule_pack`] identifies.
    pub fn rules_text(&self) -> &str {
        &self.program
    }

    /// The rule-pack identity the pinned Datalog evaluator reports for this program.
    pub fn rule_pack(&self) -> &str {
        &self.rule_pack
    }
}

/// The bounded derived state. Every index is a function of `base` and `paths`, so a revision
/// that breaches a ceiling can be abandoned by restoring the single copy taken before it.
#[derive(Clone, Debug, Default)]
struct State {
    base: BTreeMap<FactId, Pair>,
    /// A conclusion is a member exactly when its support set is non-empty.
    paths: BTreeMap<Pair, BTreeSet<Support>>,
    context: BTreeMap<Pair, BTreeSet<ReceiptId>>,
    /// Base rows by destination node: the edges that can join onto a new conclusion.
    edges_into: BTreeMap<NodeId, BTreeSet<(NodeId, FactId)>>,
    /// Derived conclusions by source node.
    paths_out_of: BTreeMap<NodeId, BTreeSet<NodeId>>,
    /// Conclusions citing a base row, paired with the support that cites it.
    by_fact: BTreeMap<FactId, BTreeSet<(Pair, Support)>>,
    /// Conclusions citing a derived conclusion as their path premise, with that support.
    by_path: BTreeMap<Pair, BTreeSet<(Pair, Support)>>,
}

/// One worklist event while a revision saturates.
#[derive(Clone, Debug)]
enum Event {
    /// A base row the revision added, whose enabled joins are not yet explored.
    Edge(FactId, Pair),
    /// A conclusion the revision derived, whose enabled joins are not yet explored.
    Path(Pair),
}

/// What a revision moved, accumulated as it maintains state and discarded if it rolls back.
///
/// The derived-set movement a delivery reports is not accumulated here: an affected-region pass
/// deletes and re-derives conclusions within one revision, so transient bookkeeping would record
/// a re-derived conclusion as a fresh insert. [`Delta`] tracks only what the maintenance passes
/// actually visited, and [`IncrementalView::apply`] reports movement by diffing the derived set
/// before and after the whole delivery.
#[derive(Debug, Default)]
struct Delta {
    base: Vec<Change>,
    unchanged: Vec<FactId>,
    invalidated: BTreeSet<ReceiptId>,
    /// Conclusions examined while deleting and repairing an affected region.
    examined: BTreeSet<Pair>,
    /// Conclusions whose support set a maintenance pass changed.
    moved: BTreeSet<Pair>,
    visited: BTreeSet<FactId>,
    work: u64,
}

impl Delta {
    fn charge(&mut self, limit: u64) -> Result<(), Attempt> {
        if self.work >= limit {
            return Err(Attempt::Over(IncompleteReason::WorkCeiling { limit }));
        }
        self.work += 1;
        Ok(())
    }

    fn maintenance(
        &self,
        before: &BTreeMap<Pair, BTreeSet<Support>>,
        state: &State,
    ) -> Maintenance {
        // Conclusions the view still holds with exactly the derivations they had before the
        // delivery. Counted from the retained maps, so no conclusion is re-evaluated to produce
        // this figure.
        let preserved = state
            .paths
            .iter()
            .filter(|(key, supports)| before.get(*key) == Some(supports))
            .count();
        Maintenance {
            base_rows_touched: self.visited.len(),
            conclusions_examined: self.examined.union(&self.moved).count(),
            conclusions_preserved: preserved,
            whole_snapshot_reevaluated: false,
        }
    }

    /// Fold a drained held revision's work into the delivered revision's accounting.
    fn absorb(&mut self, other: Delta) {
        self.base.extend(other.base);
        self.unchanged.extend(other.unchanged);
        self.invalidated.extend(other.invalidated);
        self.examined.extend(other.examined);
        self.moved.extend(other.moved);
        self.visited.extend(other.visited);
        self.work += other.work;
    }
}

/// Why a revision could not be applied, after it was attempted.
#[derive(Debug)]
enum Attempt {
    /// The revision would exceed a ceiling; the view rolled it back.
    Over(IncompleteReason),
    /// The revision names something the view does not hold, or contradicts itself.
    Bad(ViewError),
}

#[derive(Clone, Debug)]
struct AcceptedUpdate {
    sequence: u64,
    changes: usize,
    digest: String,
}

/// A bounded positive-reachability view over one host-supplied base relation.
#[derive(Clone, Debug)]
pub struct IncrementalView {
    definition: ViewDefinition,
    budgets: ViewBudget,
    state: State,
    /// Source revision through which processing is complete.
    frontier: u64,
    /// Held exact revisions, keyed by the slot they fill.
    pending: BTreeMap<u64, Update>,
    /// Retain one replay identity for every committed slot.
    applied: BTreeMap<UpdateId, AcceptedUpdate>,
    last: Maintenance,
}

impl IncrementalView {
    /// Open an empty view over an admitted definition.
    pub fn open(definition: ViewDefinition, budgets: ViewBudget) -> Self {
        Self {
            definition,
            budgets,
            state: State::default(),
            frontier: 0,
            pending: BTreeMap::new(),
            applied: BTreeMap::new(),
            last: Maintenance {
                base_rows_touched: 0,
                conclusions_examined: 0,
                conclusions_preserved: 0,
                whole_snapshot_reevaluated: false,
            },
        }
    }

    pub fn definition(&self) -> &ViewDefinition {
        &self.definition
    }

    /// Raise or lower the ceilings. A revision refused as [`UpdateOutcome::Incomplete`] can be
    /// retried unchanged once a ceiling allows it.
    pub fn set_budgets(&mut self, budgets: ViewBudget) {
        self.budgets = budgets;
    }

    /// The source revision through which processing is complete.
    pub fn frontier(&self) -> u64 {
        self.frontier
    }

    /// Held revisions, in slot order, so a gap is never invisible to a consumer.
    pub fn pending(&self) -> Vec<Pending> {
        self.pending
            .values()
            .map(|update| Pending {
                id: update.id.clone(),
                sequence: update.sequence,
            })
            .collect()
    }

    /// The complete base snapshot, in canonical fact-identity order.
    pub fn base(&self) -> Vec<BaseRow> {
        self.state
            .base
            .iter()
            .map(|(id, (src, dst))| BaseRow {
                id: id.clone(),
                src: src.clone(),
                dst: dst.clone(),
            })
            .collect()
    }

    /// The full derived output, each conclusion with every support the pinned program offers for
    /// it, in canonical pair order.
    pub fn paths(&self) -> Vec<PathRow> {
        self.state
            .paths
            .iter()
            .map(|((src, dst), supports)| PathRow {
                src: src.clone(),
                dst: dst.clone(),
                supports: supports.iter().cloned().collect(),
            })
            .collect()
    }

    /// One conclusion's retained supports, or `None` when the view does not derive it.
    pub fn path(&self, src: &NodeId, dst: &NodeId) -> Option<PathRow> {
        let key = (src.clone(), dst.clone());
        let supports = self.state.paths.get(&key)?;
        Some(PathRow {
            src: src.clone(),
            dst: dst.clone(),
            supports: supports.iter().cloned().collect(),
        })
    }

    /// Content identity of the complete base snapshot at the frontier. Built through the pinned
    /// evaluator's own `datalog::FactPack`, so a consumer's fresh comparison uses the encoding
    /// the evaluator reads rather than a look-alike.
    /// Whether the view derives a conclusion, without copying its supports.
    pub fn derives(&self, src: &NodeId, dst: &NodeId) -> bool {
        self.state.paths.contains_key(&(src.clone(), dst.clone()))
    }

    pub fn fact_pack(&self) -> String {
        let rows: Vec<Vec<serde_json::Value>> = self
            .base()
            .iter()
            .map(|row| vec![json!(row.src.to_string()), json!(row.dst.to_string())])
            .collect();
        ::datalog::FactPack::new(BTreeMap::from([("edge".to_string(), rows)]))
            .hash
            .to_string()
    }

    /// The assurance the view reports at its frontier. Before any revision this names revision 0,
    /// which no consumer may treat as a completed source revision.
    pub fn assurance(&self) -> Assurance {
        Assurance {
            backend: backend_id(),
            backend_version: VIEW_BACKEND_VERSION.to_string(),
            rule_pack: self.definition.rule_pack.clone(),
            fact_pack: self.fact_pack(),
            revision: self.frontier,
            maintained: self.last,
        }
    }

    /// Through which revision is this view complete?
    pub fn snapshot_at(&self, revision: u64) -> Snapshot {
        match revision.cmp(&self.frontier) {
            std::cmp::Ordering::Equal if self.frontier != 0 => Snapshot::Current {
                revision,
                assurance: self.assurance(),
            },
            std::cmp::Ordering::Less => Snapshot::Superseded {
                requested: revision,
                frontier: self.frontier,
            },
            _ => Snapshot::Pending {
                requested: revision,
                frontier: self.frontier,
                waiting: self.pending(),
            },
        }
    }

    /// Record that a context artifact cites one derived conclusion. The handle must cite
    /// something the view derives, so a packet cannot register against a conclusion the view
    /// never produced.
    pub fn attach_context(&mut self, reference: ContextRef) -> Result<(), ViewError> {
        if !self
            .state
            .paths
            .contains_key(&(reference.src.clone(), reference.dst.clone()))
        {
            return Err(ViewError::UnknownPath {
                src: reference.src.clone(),
                dst: reference.dst.clone(),
            });
        }
        let tracked: usize = self.state.context.values().map(BTreeSet::len).sum();
        if tracked >= self.budgets.max_context_refs {
            return Err(ViewError::limit(
                "context_refs",
                self.budgets.max_context_refs as u64,
            ));
        }
        self.state
            .context
            .entry((reference.src, reference.dst))
            .or_default()
            .insert(reference.receipt);
        Ok(())
    }

    /// The context handles the view tracks, in conclusion order.
    pub fn context(&self) -> Vec<ContextRef> {
        self.state
            .context
            .iter()
            .flat_map(|((src, dst), receipts)| {
                receipts.iter().map(move |receipt| ContextRef {
                    receipt: receipt.clone(),
                    src: src.clone(),
                    dst: dst.clone(),
                })
            })
            .collect()
    }

    /// Deliver one revision. Every [`UpdateOutcome`] variant is a documented policy.
    pub fn apply(&mut self, update: &Update) -> Result<UpdateOutcome, ViewError> {
        if let Some(accepted) = self.applied.get(&update.id) {
            return self.replay(update, accepted);
        }
        self.admit(update)?;
        self.check_slot(update)?;
        // A semantic update is declined before it can enter the exact queue.
        if !update.semantic.is_empty() {
            return Ok(self.decline(update));
        }
        if update.sequence != self.frontier + 1 {
            return self.defer(update);
        }
        self.apply_contiguous(update)
    }

    fn replay(
        &self,
        update: &Update,
        accepted: &AcceptedUpdate,
    ) -> Result<UpdateOutcome, ViewError> {
        // Committed exact payloads still replay under lowered ceilings. Check
        // their original shape before serializing a purported duplicate.
        if accepted.sequence == update.sequence
            && update.semantic.is_empty()
            && accepted.changes == update.changes.len()
            && accepted.digest == exact_update_digest(update)
        {
            Ok(UpdateOutcome::Duplicate {
                revision: accepted.sequence,
                frontier: self.frontier,
            })
        } else {
            Err(ViewError::UpdateIdentityConflict {
                slot: accepted.sequence,
                claimed: update.id.clone(),
            })
        }
    }

    fn check_slot(&self, update: &Update) -> Result<(), ViewError> {
        if update.sequence <= self.frontier {
            // The slot is committed under another identity; a late arrival cannot rewrite a
            // frontier the view already reported as complete.
            return Err(ViewError::UpdateIdentityConflict {
                slot: update.sequence,
                claimed: update.id.clone(),
            });
        }
        if let Some(held) = self
            .pending
            .values()
            .find(|held| held.id == update.id && held.sequence != update.sequence)
        {
            return Err(ViewError::UpdateIdentityConflict {
                slot: held.sequence,
                claimed: update.id.clone(),
            });
        }
        if let Some(held) = self
            .pending
            .get(&update.sequence)
            .filter(|held| *held != update)
        {
            return Err(ViewError::UpdateIdentityConflict {
                slot: update.sequence,
                claimed: held.id.clone(),
            });
        }
        Ok(())
    }

    fn defer(&mut self, update: &Update) -> Result<UpdateOutcome, ViewError> {
        // An exact redelivery reports the same gap without claiming a new slot.
        if !self.pending.contains_key(&update.sequence) {
            if self.pending.len() >= self.budgets.max_pending_updates {
                return Err(ViewError::limit(
                    "pending_updates",
                    self.budgets.max_pending_updates as u64,
                ));
            }
            self.pending.insert(update.sequence, update.clone());
        }
        Ok(UpdateOutcome::Deferred {
            revision: update.sequence,
            frontier: self.frontier,
            waiting: self.pending(),
        })
    }

    fn apply_contiguous(&mut self, update: &Update) -> Result<UpdateOutcome, ViewError> {
        // The slot is contiguous and its payload is settled: consume any held copy so a retry
        // after a raised ceiling applies exactly what was delivered. Every entry in `pending` is
        // an exact update, because a semantic one was declined above before it could be queued.
        self.pending.remove(&update.sequence);
        // The derived set as this delivery starts. Movement is reported by diffing against the
        // set the delivery ends with, because an affected-region pass deletes and re-derives
        // conclusions inside one revision: accumulated transients would report a re-derived
        // conclusion as a fresh insert, and a drained revision could cancel an earlier one.
        let before = self.state.paths.clone();
        let mut delta = match self.attempt(update) {
            Ok(delta) => delta,
            Err(Attempt::Over(reason)) => {
                self.pending.insert(update.sequence, update.clone());
                return Ok(UpdateOutcome::Incomplete {
                    requested: update.sequence,
                    frontier: self.frontier,
                    reason,
                });
            }
            // A revision that names something the view does not hold is rolled back and its slot
            // released rather than held: the payload is definitively invalid, so keeping it would
            // wedge the revision against the only correction the host can offer, which is a new
            // identity carrying the fixed payload.
            Err(Attempt::Bad(error)) => return Err(error),
        };
        self.commit(update);
        let drained = self.drain(&mut delta);
        self.last = delta.maintenance(&before, &self.state);
        Ok(UpdateOutcome::Applied(Box::new(Applied {
            revision: update.sequence,
            frontier: self.frontier,
            drained,
            base: delta.base,
            unchanged: delta.unchanged,
            inserted: self
                .state
                .paths
                .keys()
                .filter(|key| !before.contains_key(key))
                .map(|key| self.row(key))
                .collect(),
            retracted: before
                .iter()
                .filter(|(key, _)| !self.state.paths.contains_key(key))
                .map(|((src, dst), supports)| PathRow {
                    src: src.clone(),
                    dst: dst.clone(),
                    supports: supports.iter().cloned().collect(),
                })
                .collect(),
            supports_changed: self
                .state
                .paths
                .iter()
                .filter(|(key, supports)| before.get(*key).is_some_and(|held| held != *supports))
                .map(|((src, dst), _)| (src.clone(), dst.clone()))
                .collect(),
            invalidated_context: delta.invalidated.into_iter().collect(),
            assurance: self.assurance(),
        })))
    }

    fn drain(&mut self, delta: &mut Delta) -> Vec<u64> {
        let mut drained = Vec::new();
        while let Some(held) = self.pending.get(&(self.frontier + 1)) {
            // Recheck delivery ceilings, which may have been lowered while
            // this revision waited for a gap.
            if self.admit(held).is_err() {
                break;
            }
            let held = held.clone();
            match self.attempt(&held) {
                Ok(more) => {
                    self.pending.remove(&held.sequence);
                    self.commit(&held);
                    delta.absorb(more);
                    drained.push(held.sequence);
                }
                Err(Attempt::Over(_)) => break,
                Err(Attempt::Bad(_)) => {
                    // Leave the slot open for a corrected delivery.
                    self.pending.remove(&held.sequence);
                    break;
                }
            }
        }
        drained
    }

    /// Structural admission only: a delivery that cannot even be considered is refused before it
    /// touches state, and stays available for an honest retry.
    fn admit(&self, update: &Update) -> Result<(), ViewError> {
        let size = update.changes.len().saturating_add(update.semantic.len());
        if size > self.budgets.max_changes_per_update {
            return Err(ViewError::limit(
                "changes_per_update",
                self.budgets.max_changes_per_update as u64,
            ));
        }
        // The replay identity of every accepted revision is retained for the life of the view,
        // which is what makes a retry a duplicate rather than a second application. That history
        // is therefore bounded in total rather than left to grow without a ceiling: once the cap
        // is reached the view refuses new revisions and keeps recognising old ones.
        if self.applied.len() >= self.budgets.max_accepted_updates {
            return Err(ViewError::limit(
                "accepted_updates",
                self.budgets.max_accepted_updates as u64,
            ));
        }
        let mut named = BTreeSet::new();
        for change in &update.changes {
            if !named.insert(change.fact()) {
                return Err(ViewError::UpdateIdentityConflict {
                    slot: update.sequence,
                    claimed: update.id.clone(),
                });
            }
        }
        Ok(())
    }

    /// The policy for an update carrying interpretation or judgment changes. The view holds no
    /// such artifact and has no validated rule for revising one, so it answers nothing and names
    /// what the host must recompute. The slot stays open: filling it later with an exact change is
    /// what advances the frontier.
    fn decline(&self, update: &Update) -> UpdateOutcome {
        let mut seeds: BTreeSet<Pair> = BTreeSet::new();
        let mut global = false;
        for change in &update.semantic {
            match &change.target {
                None => global = true,
                Some(fact) => seeds.extend(
                    self.state
                        .by_fact
                        .get(fact)
                        .into_iter()
                        .flatten()
                        .map(|(key, _)| key.clone()),
                ),
            }
        }
        let affected = if global {
            self.state.paths.keys().cloned().collect()
        } else {
            // A conclusion whose derivation depends on an affected conclusion is itself affected,
            // so the enumeration is closed under the program's own join.
            let mut closure = seeds.clone();
            let mut queue: VecDeque<Pair> = seeds.into_iter().collect();
            while let Some(premise) = queue.pop_front() {
                for (dependent, _) in self.state.by_path.get(&premise).into_iter().flatten() {
                    if closure.insert(dependent.clone()) {
                        queue.push_back(dependent.clone());
                    }
                }
            }
            closure
        };
        UpdateOutcome::Declined {
            revision: update.sequence,
            frontier: self.frontier,
            reason: DeclineReason::UnsupportedSemantic {
                kinds: update
                    .semantic
                    .iter()
                    .map(|change| change.kind.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            affected_paths: affected.clone().into_iter().collect(),
            affected_context: self
                .state
                .context
                .iter()
                .filter(|(key, _)| affected.contains(key))
                .flat_map(|(_, receipts)| receipts.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }

    fn commit(&mut self, update: &Update) {
        self.applied.insert(
            update.id.clone(),
            AcceptedUpdate {
                sequence: update.sequence,
                changes: update.changes.len(),
                digest: exact_update_digest(update),
            },
        );
        self.frontier = self.frontier.max(update.sequence);
    }

    fn row(&self, key: &Pair) -> PathRow {
        PathRow {
            src: key.0.clone(),
            dst: key.1.clone(),
            supports: self
                .state
                .paths
                .get(key)
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
        }
    }

    /// Apply one revision against a copy of the retained state, restoring that copy if the
    /// revision breaches a ceiling or names something the view does not hold.
    fn attempt(&mut self, update: &Update) -> Result<Delta, Attempt> {
        let saved = self.state.clone();
        let mut delta = Delta::default();
        let mut queue: VecDeque<Event> = VecDeque::new();
        let applied = update
            .changes
            .iter()
            .try_for_each(|change| self.step(change, &mut delta, &mut queue));
        let saturated = applied.and_then(|()| self.saturate(&mut delta, &mut queue));
        if let Err(error) = saturated {
            self.state = saved;
            return Err(error);
        }
        self.check_invariants();
        Ok(delta)
    }

    fn step(
        &mut self,
        change: &Change,
        delta: &mut Delta,
        queue: &mut VecDeque<Event>,
    ) -> Result<(), Attempt> {
        match change {
            Change::Insert { fact, src, dst } => {
                self.insert_fact(change, (fact, src, dst), delta, queue)
            }
            Change::Retract { fact } => self.retract_fact(change, fact, delta),
            Change::Correct { fact, src, dst } => {
                self.correct_fact(change, (fact, src, dst), delta, queue)
            }
        }
    }

    fn insert_fact(
        &mut self,
        change: &Change,
        (fact, src, dst): (&FactId, &NodeId, &NodeId),
        delta: &mut Delta,
        queue: &mut VecDeque<Event>,
    ) -> Result<(), Attempt> {
        let key = (src.clone(), dst.clone());
        delta.visited.insert(fact.clone());
        if let Some(existing) = self.state.base.get(fact) {
            if *existing == key {
                delta.unchanged.push(fact.clone());
                return Ok(());
            }
            return Err(Attempt::Bad(ViewError::FactIdentityConflict {
                fact: fact.clone(),
            }));
        }
        if self.state.base.len() + 1 > self.budgets.max_base_facts {
            return Err(Attempt::Over(IncompleteReason::BaseCeiling {
                limit: self.budgets.max_base_facts,
            }));
        }
        self.state.base.insert(fact.clone(), key.clone());
        self.state
            .edges_into
            .entry(dst.clone())
            .or_default()
            .insert((src.clone(), fact.clone()));
        delta.base.push(change.clone());
        queue.push_back(Event::Edge(fact.clone(), key));
        Ok(())
    }

    fn retract_fact(
        &mut self,
        change: &Change,
        fact: &FactId,
        delta: &mut Delta,
    ) -> Result<(), Attempt> {
        delta.visited.insert(fact.clone());
        let Some(key) = self.state.base.remove(fact) else {
            delta.unchanged.push(fact.clone());
            return Ok(());
        };
        if let Some(rows) = self.state.edges_into.get_mut(&key.1) {
            rows.remove(&(key.0.clone(), fact.clone()));
            if rows.is_empty() {
                self.state.edges_into.remove(&key.1);
            }
        }
        delta.base.push(change.clone());
        let citing = self.state.by_fact.remove(fact).unwrap_or_default();
        self.redrop_region(citing, delta)
    }

    fn correct_fact(
        &mut self,
        change: &Change,
        (fact, src, dst): (&FactId, &NodeId, &NodeId),
        delta: &mut Delta,
        queue: &mut VecDeque<Event>,
    ) -> Result<(), Attempt> {
        let Some(from) = self.state.base.get(fact).cloned() else {
            return Err(Attempt::Bad(ViewError::UnknownFact { fact: fact.clone() }));
        };
        delta.visited.insert(fact.clone());
        if from == (src.clone(), dst.clone()) {
            // The correction restates what the row already holds, so no support is
            // disturbed.
            delta.unchanged.push(fact.clone());
            return Ok(());
        }
        self.step(&Change::Retract { fact: fact.clone() }, delta, queue)?;
        self.step(
            &Change::Insert {
                fact: fact.clone(),
                src: src.clone(),
                dst: dst.clone(),
            },
            delta,
            queue,
        )?;
        // One move of one row, not two host-visible edits.
        delta.base.retain(|entry| entry.fact() != fact);
        delta.unchanged.retain(|id| id != fact);
        delta.base.push(change.clone());
        Ok(())
    }

    /// Record one support of one conclusion. Adding a support never removes work: the
    /// conclusion's other derivations stay.
    fn add_support(
        &mut self,
        key: Pair,
        support: Support,
        delta: &mut Delta,
        queue: &mut VecDeque<Event>,
    ) -> Result<(), Attempt> {
        delta.charge(self.budgets.max_work_per_revision)?;
        let created = !self.state.paths.contains_key(&key);
        if created && self.state.paths.len() + 1 > self.budgets.max_derived_facts {
            return Err(Attempt::Over(IncompleteReason::DerivedCeiling {
                limit: self.budgets.max_derived_facts,
            }));
        }
        if !self
            .state
            .paths
            .entry(key.clone())
            .or_default()
            .insert(support.clone())
        {
            // Already recorded, so there is nothing to index or propagate: a repeated derivation
            // is not new work.
            return Ok(());
        }
        if self.state.paths[&key].len() > self.budgets.max_supports_per_conclusion {
            return Err(Attempt::Over(IncompleteReason::SupportCeiling {
                limit: self.budgets.max_supports_per_conclusion,
            }));
        }
        self.link(&key, &support);
        delta.moved.insert(key.clone());
        if created {
            self.state
                .paths_out_of
                .entry(key.0.clone())
                .or_default()
                .insert(key.1.clone());
            queue.push_back(Event::Path(key));
        }
        Ok(())
    }

    fn link(&mut self, key: &Pair, support: &Support) {
        match support {
            Support::Fact { fact } => {
                self.state
                    .by_fact
                    .entry(fact.clone())
                    .or_default()
                    .insert((key.clone(), support.clone()));
            }
            Support::Join { via, edge } => {
                self.state
                    .by_fact
                    .entry(edge.clone())
                    .or_default()
                    .insert((key.clone(), support.clone()));
                self.state
                    .by_path
                    .entry((via.clone(), key.1.clone()))
                    .or_default()
                    .insert((key.clone(), support.clone()));
            }
        }
    }

    /// Affected-region deletion and re-derivation (DRed) for a retraction.
    ///
    /// Every conclusion that cited the removed row, *closed under the program's own join*, is
    /// deleted and then re-derived from the surviving base rows. The closure is what makes this
    /// sound: decrementing each conclusion's support set one at a time lets two conclusions
    /// inside a positive cycle keep justifying each other after the only real path into the
    /// cycle is gone. With `a -> b`, `b -> a`, `b -> c` and `b -> c` retracted, per-support
    /// decrement leaves `(a, c)` justified by `path(b, c)` and `(b, c)` justified by
    /// `path(a, c)`; deleting the pair together and re-deriving from the surviving rows retracts
    /// both, which is what fresh evaluation of the surviving snapshot returns.
    ///
    /// The region is exactly the set of conclusions that could be affected, so unaffected
    /// conclusions are never revisited. The soundness argument is the *order*: the whole region
    /// is deleted from `paths` and its indexes first, and only then re-derived. A conclusion that
    /// comes back does so from a base row that survived or a path premise that has itself already
    /// been re-derived in this pass, so the re-derivation is the least fixed point over the
    /// revised snapshot -- the same set fresh evaluation returns. Decrementing one conclusion's
    /// support set at a time instead never deletes the cycle-internal justifications, so two
    /// conclusions can keep each other alive.
    ///
    /// Because the region is closed under `by_path`, every join a re-derived region member enables
    /// also targets a region member, so the existing saturation worklist drives the re-derivation
    /// without touching anything outside the region.
    fn redrop_region(
        &mut self,
        citing: BTreeSet<(Pair, Support)>,
        delta: &mut Delta,
    ) -> Result<(), Attempt> {
        let region = self.delete_region(citing, delta)?;
        self.rederive_region(&region, delta)?;
        // A region member the re-derivation could not restore is genuinely gone, so the context
        // that cited it is invalidated with it. One that came back keeps its handles.
        for key in region.keys() {
            if !self.state.paths.contains_key(key) {
                if let Some(receipts) = self.state.context.remove(key) {
                    delta.invalidated.extend(receipts);
                }
            }
        }
        Ok(())
    }

    /// Delete every conclusion citing the retracted row, closed under the program's join, and
    /// return each with the supports it held.
    fn delete_region(
        &mut self,
        citing: BTreeSet<(Pair, Support)>,
        delta: &mut Delta,
    ) -> Result<DeletedRegion, Attempt> {
        let mut region = DeletedRegion::new();
        let mut seeds: VecDeque<Pair> = citing.iter().map(|(key, _)| key.clone()).collect();
        while let Some(key) = seeds.pop_front() {
            if region.contains_key(&key) {
                continue;
            }
            delta.charge(self.budgets.max_work_per_revision)?;
            let Some(supports) = self.state.paths.remove(&key) else {
                continue;
            };
            // Dependents of this conclusion are still in the region queue, so their index entries
            // are taken before the links below are broken.
            let dependents = self.state.by_path.remove(&key).unwrap_or_default();
            delta.examined.insert(key.clone());
            delta.moved.insert(key.clone());
            for support in &supports {
                delta.charge(self.budgets.max_work_per_revision)?;
                self.unlink(&key, support);
            }
            self.forget_conclusion(&key);
            seeds.extend(dependents.into_iter().map(|(dependent, _)| dependent));
            region.insert(key, supports);
        }
        Ok(region)
    }

    /// Drop a deleted conclusion from the out-of index.
    fn forget_conclusion(&mut self, key: &Pair) {
        if let Some(targets) = self.state.paths_out_of.get_mut(&key.0) {
            targets.remove(&key.1);
            if targets.is_empty() {
                self.state.paths_out_of.remove(&key.0);
            }
        }
    }

    /// Re-derive the region. A recorded support is usable again only when its own premises
    /// still hold: a base row that survived, or a path premise the view derives again. The
    /// region members deleted above are absent from `paths`, so a cycle-internal justification
    /// cannot be re-adopted until the premise that supplies it has itself been re-derived.
    fn rederive_region(
        &mut self,
        region: &DeletedRegion,
        delta: &mut Delta,
    ) -> Result<(), Attempt> {
        let mut queue: VecDeque<Event> = VecDeque::new();
        for (key, support) in region
            .iter()
            .flat_map(|(key, supports)| supports.iter().map(move |support| (key, support)))
        {
            delta.charge(self.budgets.max_work_per_revision)?;
            if self.support_usable(key, support) {
                self.add_support(key.clone(), support.clone(), delta, &mut queue)?;
            }
        }
        self.saturate(delta, &mut queue)
    }

    fn support_usable(&self, key: &Pair, support: &Support) -> bool {
        match support {
            Support::Fact { fact } => self.state.base.contains_key(fact),
            Support::Join { via, edge } => {
                let premise = (via.clone(), key.1.clone());
                self.state.base.contains_key(edge) && self.state.paths.contains_key(&premise)
            }
        }
    }

    fn unlink(&mut self, key: &Pair, support: &Support) {
        // Remove exactly the indexed (conclusion, support) pair. A conclusion can cite one base
        // row through several distinct supports -- inside a cycle, `(a, b)` holds both the `Fact`
        // support of an edge and a `Join` support through it -- so dropping every pair for the
        // conclusion would orphan a surviving derivation.
        let pair = (key.clone(), support.clone());
        let cite = |map: &mut BTreeMap<FactId, BTreeSet<(Pair, Support)>>, fact: &FactId| {
            if let Some(citing) = map.get_mut(fact) {
                citing.remove(&pair);
                if citing.is_empty() {
                    map.remove(fact);
                }
            }
        };
        match support {
            Support::Fact { fact } => cite(&mut self.state.by_fact, fact),
            Support::Join { via, edge } => {
                cite(&mut self.state.by_fact, edge);
                let premise = (via.clone(), key.1.clone());
                if let Some(dependents) = self.state.by_path.get_mut(&premise) {
                    dependents.remove(&pair);
                    if dependents.is_empty() {
                        self.state.by_path.remove(&premise);
                    }
                }
            }
        }
    }

    /// Explore the joins each new base row and each new conclusion enables, to the fixed point of
    /// the pinned program.
    fn saturate(&mut self, delta: &mut Delta, queue: &mut VecDeque<Event>) -> Result<(), Attempt> {
        while let Some(event) = queue.pop_front() {
            delta.charge(self.budgets.max_work_per_revision)?;
            match event {
                Event::Edge(fact, pair) => self.on_edge(fact, pair, delta, queue)?,
                Event::Path(pair) => self.on_path(pair, delta, queue)?,
            }
        }
        Ok(())
    }

    /// A new base edge supports its own path and joins onto every path out of its head.
    fn on_edge(
        &mut self,
        fact: FactId,
        (src, dst): Pair,
        delta: &mut Delta,
        queue: &mut VecDeque<Event>,
    ) -> Result<(), Attempt> {
        self.add_support(
            (src.clone(), dst.clone()),
            Support::Fact { fact: fact.clone() },
            delta,
            queue,
        )?;
        let targets: Vec<NodeId> = self
            .state
            .paths_out_of
            .get(&dst)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        for target in targets {
            self.add_support(
                (src.clone(), target),
                Support::Join {
                    via: dst.clone(),
                    edge: fact.clone(),
                },
                delta,
                queue,
            )?;
        }
        Ok(())
    }

    /// A new path joins every base edge into its tail.
    fn on_path(
        &mut self,
        (src, dst): Pair,
        delta: &mut Delta,
        queue: &mut VecDeque<Event>,
    ) -> Result<(), Attempt> {
        let origins: Vec<(NodeId, FactId)> = self
            .state
            .edges_into
            .get(&src)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        for (origin, fact) in origins {
            self.add_support(
                (origin, dst.clone()),
                Support::Join {
                    via: src.clone(),
                    edge: fact,
                },
                delta,
                queue,
            )?;
        }
        Ok(())
    }

    /// The invariants the consumer's fresh comparison rests on, checked in debug builds before the
    /// view reports a revision complete.
    fn check_invariants(&self) {
        let support_holds = |key: &Pair, support: &Support| match support {
            Support::Fact { fact } => self.state.base.get(fact) == Some(key),
            Support::Join { via, edge } => {
                self.state.base.get(edge) == Some(&(key.0.clone(), via.clone()))
                    && self.state.paths.contains_key(&(via.clone(), key.1.clone()))
            }
        };
        debug_assert!(
            self.state
                .paths
                .iter()
                .all(|(key, supports)| !supports.is_empty()
                    && supports.iter().all(|support| support_holds(key, support))),
            "a derived conclusion lost a support or gained an unsupported one"
        );
        debug_assert!(
            self.state
                .by_fact
                .iter()
                .all(|(fact, citing)| self.state.base.contains_key(fact)
                    && !citing.is_empty()
                    && citing.iter().all(|(key, support)| self
                        .state
                        .paths
                        .get(key)
                        .is_some_and(|supports| supports.contains(support)))),
            "the base-row reverse index drifted from the supports it indexes"
        );
        debug_assert!(
            self.state.by_path.iter().all(|(premise, dependents)| {
                !dependents.is_empty()
                    && self.state.paths.contains_key(premise)
                    && dependents.iter().all(|(key, support)| {
                        self.state
                            .paths
                            .get(key)
                            .is_some_and(|supports| supports.contains(support))
                    })
            }),
            "the path-premise reverse index drifted from the conclusions it indexes"
        );
        debug_assert!(
            self.state
                .paths_out_of
                .iter()
                .all(|(src, targets)| !targets.is_empty()
                    && targets
                        .iter()
                        .all(|dst| self.state.paths.contains_key(&(src.clone(), dst.clone())))),
            "the conclusion index drifted from the derived set"
        );
        debug_assert!(
            self.state
                .edges_into
                .iter()
                .all(|(dst, rows)| !rows.is_empty()
                    && rows.iter().all(|(src, fact)| self.state.base.get(fact)
                        == Some(&(src.clone(), dst.clone())))),
            "the edge index drifted from the base snapshot"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_view_error_reads_as_its_fixed_message() {
        let fact = FactId::new("row-1").expect("valid fact id");
        let cases = [
            (
                ViewError::UnsupportedSemantics {
                    reason: "not pinned".into(),
                },
                "unsupported semantics: not pinned",
            ),
            (ViewError::limit("changes", 8), "view changes exceeds 8"),
            (
                ViewError::UpdateIdentityConflict {
                    slot: 3,
                    claimed: UpdateId::new("update-1").expect("valid update id"),
                },
                "revision 3 is already claimed by update-1",
            ),
            (
                ViewError::UnknownFact { fact: fact.clone() },
                "unknown base fact row-1",
            ),
            (
                ViewError::FactIdentityConflict { fact },
                "base fact row-1 already holds different endpoints",
            ),
            (
                ViewError::UnknownPath {
                    src: NodeId::new("a").expect("valid node"),
                    dst: NodeId::new("b").expect("valid node"),
                },
                "no derived conclusion a to b to cite",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }
}
