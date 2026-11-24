//! Durable selective invalidation for derived artifacts (CO-CACHE-03) and
//! honest replay versus fresh execution (CO-CACHE-04).
//!
//! This module is intentionally narrow. It supplies what W10 maintenance
//! requires as a prerequisite and nothing more:
//!
//! * artifacts record the source revisions and procedure versions they were
//!   produced from, so an update to one dependency invalidates exactly the
//!   affected artifacts and leaves unrelated reusable work fresh; the
//!   recorded dependency identities are retained verbatim across every
//!   settlement, so history stays auditable against what actually ran;
//! * invalidated history is never destroyed. The producing receipt of every
//!   recorded execution stays replayable after invalidation and after the
//!   owning process exits, and replay reports the recorded output together
//!   with an explicit freshness verdict, so a historical answer is never
//!   presented as the current one;
//! * replaying a receipt, recording a fresh execution and incrementally
//!   updating a maintained view are distinct operations with distinct
//!   entries. A receipt produced by a cache hit cannot be recorded as a new
//!   execution, and neither can a failed, blocked or unavailable producer
//!   outcome; a fresh stochastic inference is recorded under its own typed
//!   invocation identity, so two executions are distinct runs even when
//!   their receipts are byte-identical, while retries of one invocation
//!   converge onto the one record — including a retry that arrives after
//!   the run was already settled, which returns the settled record;
//! * every persisted record is integrity-bound: the run directory name is
//!   the content address of its immutable metadata, the record carries a
//!   digest over metadata, revision and state together, and every read
//!   path (lookup, replay, settlement, supersession, listing) re-verifies
//!   both plus the receipt's own hash before returning anything. A copied,
//!   spliced or edited record is refused as damage, never served silently;
//! * supersession edges are cycle-free by construction: the successor must
//!   still be current while both runs' locks are held in sorted path
//!   order, and a duplicate supersession stays an idempotent no-op even if
//!   the successor settled afterwards;
//! * a retraction is durable before it is scanned: `retract_source` and
//!   `retract_procedure` first publish a private per-scope marker keyed by
//!   one exact typed `(source, revision)` or `(procedure, version)` identity
//!   and then walk the runs they can see, so a pass that hits `Busy`, crashes
//!   mid-walk, or precedes a publication still cannot leave the retracted
//!   revision able to serve a fresh hit. Markers are monotone and
//!   exact-version scoped; `lookup` and `replay` consult them, settle the run
//!   under its own guard, and report the invalidation with its cause while
//!   the recorded receipt stays replayable.
//!
//! It deliberately does not define corpus or entity semantics. Source ids,
//! revisions, procedure ids and revisions are opaque
//! [`contracts`](crate::contracts) identities owned by the host. Nothing
//! here resolves entity merges, orders retractions, retains alternative
//! supports or compacts state; those remain W10 (CO-INC-01..06). In
//! particular, [`CacheMaintenance::MaintainedDelta`](crate::CacheMaintenance::MaintainedDelta)
//! entries are recorded
//! and invalidated like any other artifact, but this store never advances
//! one: the crate ships no update rule with defined and validated
//! semantics, and the in-memory
//! [`migrate_maintained_delta`](crate::InMemoryComputationCache::migrate_maintained_delta)
//! re-tag is host-asserted bookkeeping that this durable store does not
//! mirror. The only maintenance path recorded here is invalidation followed
//! by a freshly recorded execution, or replay of history.
//!
//! Freshness and scans are scoped honestly, because this module ships no
//! second coordinator: selective scans settle only the recorded runs a pass
//! visits (they are not atomic across runs), and what a pass cannot reach is
//! covered by the marker it published first rather than by a retry
//! requirement. `lookup` decides freshness against the current authoritative
//! dependency view the caller supplies — at most one revision per source and
//! one version per procedure, ambiguous views refused with a typed error —
//! narrowed by the durable markers for the identities a run retained. Among
//! the several runs that may share one operation key the store selects none,
//! and it never replaces a retracted answer on its own. Cross-scope or
//! cross-revision retraction logs, operation-key indexing, current-result
//! selection, atomic multi-run passes, and compaction or eviction of runs and
//! markers are W10 (CO-INC-03..05) coordinator work.

mod dependency;
mod store;

pub use dependency::{DependencyVersions, Freshness, StaleReason};
pub use store::{
    ArtifactRecord, ArtifactState, CacheError, FileDependencyCache, InvalidationCause,
    LookupOutcome, MaintenanceReport, ReplayOutcome,
};
