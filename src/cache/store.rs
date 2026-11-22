//! Durable artifact store with selective invalidation (CO-CACHE-03) and
//! distinct replay versus fresh recording (CO-CACHE-04).
//!
//! Layout, following the existing checkpoint and content-addressed
//! conventions: each recorded execution lives in its own private run
//! directory (`0o700`) holding `artifact.json`, a `lock` file for mutual
//! exclusion, and receipt objects under `objs/` addressed by
//! `sha256:<lower-hex>`. Objects are published atomically (temp file,
//! fsync, `persist_noclobber`, directory sync), every read rechecks the
//! digest, and the record is replaced by atomic rename — the same
//! discipline as [`crate::resumable::checkpoint`].
//!
//! Run identity: the directory name is the content address of the record's
//! complete immutable metadata — scope, operation identity (cache key and
//! operation id), the caller-supplied typed invocation id, the declared
//! dependencies, and the producing receipt's address and integrity hash.
//! The persisted record also carries a digest over the whole record
//! (metadata, revision and state together). Every read path — lookup,
//! replay, settlement, supersession and listing — re-verifies the whole
//! record digest, re-derives the metadata address and compares it with the
//! run directory name, and compares the receipt's own integrity hash with
//! the one recorded in the metadata. A record copied to another run
//! directory, an edited field, or a record paired with another run's
//! receipt is therefore refused as damage rather than served silently.
//! This binds accidents and cross-run mix-ups, not an adversary with full
//! write access to the private directory: the store has no signing key.
//!
//! Invocation identity keeps true repeated work distinct: two successful
//! executions that happen to produce byte-identical receipts are different
//! invocations and land on different runs, while a transport or storage
//! retry of the same invocation carries the same invocation id and
//! converges onto the same record, including after a crash between object
//! publication and record publication. One invocation id records at most
//! one execution per scope; a retry that brings different content is
//! refused as a conflict rather than silently adding a second answer for
//! the same invocation.
//!
//! Durable retraction markers close the gap a selective scan cannot cover.
//! `retract_source` and `retract_procedure` first publish a small private
//! marker under `marks/` — keyed by scope and by one exact typed
//! `(source, revision)` or `(procedure, version)` identity, content-addressed
//! and atomically published with the same helpers as everything else — and
//! then walk the visited runs. Because the marker is durable before the walk
//! begins, a retraction still holds when the pass later reports `Busy`, loses
//! the process mid-walk, or the affected run is recorded after the pass ran:
//! `lookup` and `replay` consult the markers for the identities each run
//! retained in its immutable metadata, so a retracted exact revision can
//! never yield a fresh hit even for a caller still holding an obsolete view.
//! Delivery settles the unreachable run under its own guard, which keeps one
//! durable representation of "retracted": a record with its cause, readable
//! by every later reader. Markers are monotone (nothing in this store clears
//! one) and exact-version scoped (they imply nothing about other revisions).
//!
//! The deliberate shape of that rule: markers deny freshness, they do not
//! block publication. A host may still record a new execution that declares
//! a retracted identity — its run simply can never be fresh. Refusing such
//! publication would make the store decide recomputation policy, which is
//! W10 (CO-INC-01, CO-INC-06) territory, and would give publication a
//! dependency on marker state it cannot validate.
//!
//! What this store deliberately does not do: it does not decide which run
//! is "the" current result for an operation (that is a maintenance-policy
//! question owned by W10), it does not resolve supersession chains
//! transitively, it does not compact or evict history, and it does not
//! apply incremental update rules. Settled history is immutable: an
//! invalidated or superseded run never returns to current, duplicate
//! settling operations are idempotent no-ops that return the recorded
//! history, and supersession edges are cycle-free by construction — a
//! successor must still be current while both runs' locks are held in
//! sorted path order, so no settled run can ever become the target of a
//! new edge and opposing simultaneous supersessions cannot deadlock.
//!
//! Scoping of freshness and maintenance, stated plainly so no caller
//! mistakes this store for a coordinator:
//!
//! * Selective scans (`retract_source`, `retract_procedure`, `runs`) apply
//!   to the recorded runs this store is visiting at walk time and are not
//!   atomic across runs. What a pass could not reach is covered by its
//!   marker rather than by a retry requirement: the retraction holds from
//!   the moment the marker is published. Markers are still not global
//!   tombstones — each names one scope and one exact typed identity, and
//!   they express nothing about other revisions, about retraction order,
//!   or about which run should replace a retracted answer.
//! * `lookup` freshness is always relative to the current authoritative
//!   dependency view the caller supplies, narrowed by durable markers:
//!   a view that still holds a retracted revision is obsolete, and the
//!   marker — not the caller's declaration — decides that the answer cannot
//!   be served. This store cannot know which run is "the" current result
//!   for an operation key, selects nothing among the runs sharing one key,
//!   and serves no implicit default.
//! * Cross-scope or cross-revision retraction logs, operation-key indexes,
//!   authoritative current-result selection, and atomic multi-run passes
//!   are W10 coordinator concerns (CO-INC-03/04/05). This module
//!   intentionally ships no second coordinator: the only durable retraction
//!   state it keeps is the per-scope, exact-identity marker described above.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{Builder, NamedTempFile};

use crate::contracts::{ContractError, InvocationId, OperationId, RevisionId, ScopeId, SourceId};
use crate::executors::ExecutionReceipt;
use crate::graph::stable_hash;
use crate::storage::{create_private_directory, sync_directory, FileLock};
use crate::{cache_key_for_operation, ExecutorKind, Operation};

use super::dependency::{evaluate, DependencyVersions, Freshness};

const VERSION: u32 = 1;
const RUN_ID_LENGTH: usize = 64;
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;
/// Bound on host-supplied free text carried inside durable records:
/// procedure identifiers and explicit invalidation notes.
const MAX_DECLARED_TEXT_BYTES: usize = 1024;
/// A marker names two bounded identities and nothing else; anything larger
/// at a marker address is damage.
const MAX_MARKER_BYTES: usize = 4 * 1024;
/// Private subdirectory holding durable retraction markers.
const MARKERS_DIRECTORY: &str = "marks";

/// The durable state of one recorded execution. State and revision are the
/// only mutable parts of a run; everything that identifies the recorded
/// execution lives in the immutable metadata and survives every settlement
/// unchanged.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ArtifactState {
    /// Produced by a recorded execution against the declared dependencies.
    /// Freshness is always relative to a consumer's declared view and is
    /// decided by [`FileDependencyCache::lookup`], never by this state
    /// alone.
    Current,
    /// Selectively invalidated. The producing receipt stays replayable
    /// through [`FileDependencyCache::replay`], but this artifact is never
    /// served fresh. Recomputation is a new `record_execution`, never a
    /// resurrection of this run.
    Invalidated { cause: InvalidationCause },
    /// Replaced by a newer recorded execution of the same operation
    /// identity, named here as a durable historical run reference. The old
    /// answer stays replayable and is never presented as current.
    Superseded { by: String },
}

impl ArtifactState {
    fn is_current(&self) -> bool {
        matches!(self, Self::Current)
    }
}

/// Why an artifact was settled out of the current view. The cause is
/// recorded for later inspection; it never changes what replay returns.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum InvalidationCause {
    /// A recorded source revision was retracted by a maintenance pass.
    SourceRetracted {
        source: SourceId,
        revision: RevisionId,
    },
    /// A recorded procedure version was retracted by a maintenance pass.
    ProcedureRetracted { procedure: String, version: String },
    /// The host retracted this artifact explicitly, with a bounded note.
    Explicit { note: String },
}

/// A durable retraction of one exact dependency identity in one scope.
///
/// This is a private store format, not a public handle: one small file
/// under `marks/` whose name is the content address of the marker itself,
/// published atomically with the same helpers as records and objects, and
/// never removed. A retraction pass publishes its marker before it walks,
/// so the retraction outlives a pass that later reports `Busy` or loses the
/// process, and it applies to runs that did not exist yet when the pass
/// ran.
///
/// Markers are monotone — retracting an identity twice converges on one
/// marker, and this store exposes no path that clears one — and exact-version
/// scoped: a marker names one `(source, revision)` or one
/// `(procedure, version)` pair and implies nothing about any other revision
/// of the same id, because ordering and retraction arithmetic belong to W10,
/// not here. Presence is decided against the identities an artifact actually
/// recorded, which its immutable metadata retains through settlement.
#[derive(Clone, Serialize, Deserialize)]
struct Marker {
    version: u32,
    scope: String,
    dependency: RetractedDependency,
}

/// The typed identity a marker retracts. Source and procedure namespaces are
/// distinct even when the same text appears in both.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RetractedDependency {
    Source { source: String, revision: String },
    Procedure { procedure: String, version: String },
}

impl Marker {
    fn source(scope: &ScopeId, source: &SourceId, revision: &RevisionId) -> Self {
        Self {
            version: VERSION,
            scope: scope.as_str().to_owned(),
            dependency: RetractedDependency::Source {
                source: source.as_str().to_owned(),
                revision: revision.as_str().to_owned(),
            },
        }
    }

    fn procedure(scope: &ScopeId, procedure: &str, version: &str) -> Self {
        Self {
            version: VERSION,
            scope: scope.as_str().to_owned(),
            dependency: RetractedDependency::Procedure {
                procedure: procedure.to_owned(),
                version: version.to_owned(),
            },
        }
    }

    /// Content address of the marker: its file name under `marks/`.
    fn address(&self) -> String {
        let body = stable_hash(self);
        body.strip_prefix("sha256:").unwrap_or(&body).to_owned()
    }

    /// The cause a settled artifact records for this retraction.
    fn cause(&self) -> Result<InvalidationCause, CacheError> {
        match &self.dependency {
            RetractedDependency::Source { source, revision } => {
                Ok(InvalidationCause::SourceRetracted {
                    source: SourceId::new(source).map_err(contract_error)?,
                    revision: RevisionId::new(revision).map_err(contract_error)?,
                })
            }
            RetractedDependency::Procedure { procedure, version } => {
                Ok(InvalidationCause::ProcedureRetracted {
                    procedure: procedure.clone(),
                    version: version.clone(),
                })
            }
        }
    }

    fn encodes(&self, dependency: &RetractedDependency) -> bool {
        self.dependency == *dependency
    }
}

/// The immutable identity of one recorded execution, fixed at recording
/// time and carried verbatim through every settlement. Its content address
/// is the run directory name.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Metadata {
    scope: String,
    cache_key: String,
    operation_id: String,
    /// Caller-supplied typed identity of the execution being recorded.
    invocation: String,
    dependencies: DependencyVersions,
    /// Content address of the receipt object in this run's `objs/`.
    receipt_object: RevisionId,
    /// Integrity hash recorded from the producing receipt.
    receipt_hash: String,
}

impl Metadata {
    /// The content address of the immutable metadata, in `sha256:` form.
    fn address(&self) -> String {
        stable_hash(serde_json::json!({
            "version": VERSION,
            "scope": self.scope,
            "cache_key": self.cache_key,
            "operation_id": self.operation_id,
            "invocation": self.invocation,
            "dependencies": self.dependencies,
            "receipt_object": self.receipt_object,
            "receipt_hash": self.receipt_hash,
        }))
    }

    /// The run directory name this metadata owns.
    fn run_id(&self) -> String {
        let address = self.address();
        address
            .strip_prefix("sha256:")
            .unwrap_or(&address)
            .to_owned()
    }
}

/// The durable record of one recorded execution, as returned by every
/// operation on the store. Everything except `revision` and `state` is
/// immutable recording-time metadata, integrity-bound to the run address,
/// so settlement cannot silently rewrite the identity it settles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactRecord {
    pub scope: ScopeId,
    /// Content address of the immutable metadata; also the run directory
    /// name.
    pub run_id: String,
    /// Monotonic per-run counter, advanced by each settling operation.
    pub revision: u64,
    /// Stable operation identity: kind, raw input, declared interpretation
    /// and quality policy, via the shared cache-key rule.
    pub cache_key: String,
    /// The producing operation id, informational. Identity is the cache
    /// key; two operations that differ only in id share one cache key.
    pub operation_id: String,
    /// The caller-supplied identity of the recorded execution.
    pub invocation: InvocationId,
    /// The dependencies declared at recording time, retained across every
    /// settlement so history stays auditable against what actually ran.
    pub dependencies: DependencyVersions,
    /// Content address of the producing receipt object.
    pub receipt_object: RevisionId,
    /// Integrity hash of the producing receipt, as recorded.
    pub receipt_hash: String,
    pub state: ArtifactState,
}

/// The outcome of looking an artifact up against a declared dependency
/// view. Only a current artifact can be fresh; settled history is reported
/// separately so a caller can never mistake it for the current view.
#[derive(Clone, Debug)]
pub enum LookupOutcome {
    /// Fresh at the declared view. The receipt is the recorded output of
    /// the producing execution, verified against its integrity digest and
    /// against the hash recorded in the run's immutable metadata.
    Fresh {
        artifact: ArtifactRecord,
        receipt: Box<ExecutionReceipt>,
    },
    /// Current, but the declared view does not hold the recorded
    /// dependencies at the recorded identity. The recorded receipt is
    /// returned so the caller can decide; this store never mutates an
    /// artifact as a side effect of reading it. A corrected answer is a
    /// fresh `record_execution`, and the stale run can then be settled as
    /// superseded.
    Stale {
        artifact: ArtifactRecord,
        receipt: Box<ExecutionReceipt>,
        freshness: Freshness,
    },
    /// The artifact was invalidated outright. Its producing receipt
    /// remains available through [`FileDependencyCache::replay`].
    Invalidated(ArtifactRecord),
    /// The artifact was superseded; the successor run id is in the state.
    Superseded(ArtifactRecord),
    /// No artifact with this run id in this store.
    Miss,
}

/// The outcome of replaying a recorded receipt. Replay is a pure read: it
/// returns exactly what was recorded, never refreshes freshness, and never
/// writes.
#[derive(Clone, Debug)]
pub enum ReplayOutcome {
    /// The artifact is still current in the durable sense; the receipt is
    /// the recorded output of the producing execution. Whether it is fresh
    /// for a particular consumer is decided by [`LookupOutcome`].
    Current {
        artifact: ArtifactRecord,
        receipt: Box<ExecutionReceipt>,
    },
    /// The historical answer, returned intact, naming the run that
    /// replaced it. The caller must not present this as the current view.
    Superseded {
        artifact: ArtifactRecord,
        by: String,
        receipt: Box<ExecutionReceipt>,
    },
    /// The answer recorded before selective invalidation, returned intact
    /// with the cause that settled it.
    Invalidated {
        artifact: ArtifactRecord,
        cause: InvalidationCause,
        receipt: Box<ExecutionReceipt>,
    },
}

/// What one selective maintenance pass touched. Runs of other scopes and
/// non-run entries are not considered. Damaged records abort the pass with
/// a typed error rather than being silently skipped.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MaintenanceReport {
    /// Runs newly settled by this pass, in walk order.
    pub invalidated: Vec<String>,
    /// Runs already settled before this pass; their recorded history was
    /// left untouched. Duplicate passes converge here.
    pub already_settled: Vec<String>,
    /// Runs left current: unrelated reusable work, whose recorded
    /// dependencies did not include the retracted identity.
    pub preserved_current: Vec<String>,
}

/// Typed storage and protocol failures.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheError {
    InvalidHandle,
    NotFound,
    ScopeMismatch,
    /// The request cannot be honored against recorded history without
    /// claiming semantics this store does not have.
    Conflict(String),
    /// The host supplied an identity or declared text this store cannot
    /// record.
    InvalidInput(String),
    /// Another holder is advancing this run; retry the operation.
    Busy,
    InvalidRecord(String),
    Contract(Box<ContractError>),
    Storage(String),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHandle => f.write_str("invalid or unsupported cache run id"),
            Self::NotFound => f.write_str("cache artifact not found"),
            Self::ScopeMismatch => f.write_str("cache artifact belongs to another session"),
            Self::Conflict(detail) => write!(f, "cache history conflict: {detail}"),
            Self::InvalidInput(detail) => write!(f, "invalid cache input: {detail}"),
            Self::Busy => f.write_str("cache artifact is being advanced"),
            Self::InvalidRecord(detail) => write!(f, "invalid cache record: {detail}"),
            Self::Contract(error) => write!(f, "invalid cache contract: {error}"),
            Self::Storage(detail) => write!(f, "cache storage: {detail}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(error: io::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

fn not_found(error: io::Error) -> CacheError {
    match error.kind() {
        io::ErrorKind::NotFound => CacheError::NotFound,
        _ => error.into(),
    }
}

fn invalid_record(detail: impl Into<String>) -> CacheError {
    CacheError::InvalidRecord(detail.into())
}

fn contract_error(error: ContractError) -> CacheError {
    CacheError::Contract(Box::new(error))
}

/// The persisted form: immutable metadata, mutable state, and a digest
/// over the whole record so settlement is itself integrity-bound.
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    version: u32,
    metadata: Metadata,
    revision: u64,
    state: ArtifactState,
    record_hash: String,
}

impl Record {
    fn new(metadata: Metadata, revision: u64, state: ArtifactState) -> Self {
        let mut record = Self {
            version: VERSION,
            metadata,
            revision,
            state,
            record_hash: String::new(),
        };
        record.record_hash = record.digest();
        record
    }

    /// Digest over every field but the digest itself.
    fn digest(&self) -> String {
        stable_hash(serde_json::json!({
            "version": self.version,
            "metadata": self.metadata,
            "revision": self.revision,
            "state": self.state,
        }))
    }

    /// Verify the record against the identity it claims: version, whole-
    /// record digest, caller scope, and re-derived metadata address equal
    /// to the run directory name it was read from.
    fn verify(&self, scope: &ScopeId, run_id: &str) -> Result<(), CacheError> {
        if self.version != VERSION {
            return Err(invalid_record(format!(
                "unsupported version {}",
                self.version
            )));
        }
        if self.record_hash != self.digest() {
            return Err(invalid_record(
                "record does not match its own integrity digest",
            ));
        }
        if self.metadata.scope != scope.as_str() {
            return Err(CacheError::ScopeMismatch);
        }
        if self.metadata.run_id() != run_id {
            return Err(invalid_record(
                "record metadata does not match its run address",
            ));
        }
        Ok(())
    }

    fn into_artifact(self, run_id: &str) -> Result<ArtifactRecord, CacheError> {
        Ok(ArtifactRecord {
            scope: ScopeId::new(&self.metadata.scope).map_err(contract_error)?,
            run_id: run_id.to_owned(),
            revision: self.revision,
            cache_key: self.metadata.cache_key,
            operation_id: self.metadata.operation_id,
            invocation: InvocationId::new(&self.metadata.invocation).map_err(contract_error)?,
            dependencies: self.metadata.dependencies,
            receipt_object: self.metadata.receipt_object,
            receipt_hash: self.metadata.receipt_hash,
            state: self.state,
        })
    }
}

/// Durable store of derived artifacts with tracked dependencies.
#[derive(Clone, Debug)]
pub struct FileDependencyCache {
    root: PathBuf,
}

impl FileDependencyCache {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CacheError> {
        let root = root.as_ref();
        if root.exists() && !root.is_dir() {
            return Err(invalid_record("cache root is not a directory"));
        }
        create_private_directory(root)?;
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    /// Record the output of one fresh execution, under the caller's typed
    /// invocation identity, against the declared source and procedure
    /// dependencies. Returns the durable artifact.
    ///
    /// This is the only write path for new computations. Receipt replay,
    /// recomputation and incremental update stay distinct here: a receipt
    /// produced by a cache hit is a replay of earlier work and recording
    /// one is rejected with [`CacheError::Conflict`], so a replayed answer
    /// can never be booked as a new execution. A receipt whose integrity
    /// digest does not verify, and a receipt that does not describe this
    /// operation, are rejected the same way.
    ///
    /// The invocation id participates in the run's content address. Two
    /// distinct successful executions stay distinct even when their
    /// receipts are byte-identical; a retry of the same invocation
    /// converges onto the same record, including after a crash between
    /// object publication and record publication. Recording different
    /// content under an invocation id this scope already recorded is a
    /// conflict — one invocation never yields two divergent answers.
    pub fn record_execution(
        &self,
        scope: &ScopeId,
        operation: &Operation,
        invocation: &InvocationId,
        dependencies: &DependencyVersions,
        receipt: &ExecutionReceipt,
    ) -> Result<ArtifactRecord, CacheError> {
        validate_dependencies(dependencies)?;
        // The durable record keeps the producing operation id verbatim, so
        // it must already be a valid typed identity, not a placeholder.
        OperationId::new(&operation.operation_id)
            .map_err(|error| CacheError::InvalidInput(format!("operation id: {error}")))?;
        if receipt.executor == ExecutorKind::Cache {
            return Err(CacheError::Conflict(
                "a cache-hit receipt replays earlier work and cannot be recorded as an execution"
                    .into(),
            ));
        }
        if !receipt.verify_hash() {
            return Err(CacheError::Conflict(format!(
                "receipt {} failed integrity verification",
                receipt.receipt_hash
            )));
        }
        if receipt.operation_id != operation.operation_id || receipt.kind != operation.kind {
            return Err(CacheError::Conflict(
                "the producing receipt does not describe this operation".into(),
            ));
        }
        // Failed, blocked, budget-refused or unavailable producer outcomes
        // are not cache-reusable work: booking one would serve a non-result
        // as a hit later. The same rule `crate::binding` applies when
        // consuming receipts, applied at recording.
        if crate::binding::producer_failed(receipt) {
            return Err(CacheError::Conflict(
                "a failed, blocked or unavailable producer outcome cannot be recorded as a cache-reusable execution".into(),
            ));
        }
        let receipt_bytes = serde_json::to_vec(receipt)
            .map_err(|error| invalid_record(format!("encode receipt: {error}")))?;
        if receipt_bytes.len() > MAX_RECORD_BYTES {
            return Err(invalid_record("receipt object is oversized"));
        }
        let metadata = Metadata {
            scope: scope.as_str().to_owned(),
            cache_key: cache_key_for_operation(operation),
            operation_id: operation.operation_id.clone(),
            invocation: invocation.as_str().to_owned(),
            dependencies: dependencies.clone(),
            receipt_object: revision_id(&Sha256::digest(&receipt_bytes)),
            receipt_hash: receipt.receipt_hash.clone(),
        };
        let run_id = metadata.run_id();
        let directory = self.run(&run_id)?;
        create_private_directory(&directory.path)?;
        // Publication is serialized by this run's guard lock. A retry of
        // the same invocation — including after the run was settled by a
        // concurrent maintenance pass — converges here on the settled
        // record instead of racing a second publication.
        let _lock = directory.lock()?;
        if let Some(record) = directory.read_verified(scope, &run_id)? {
            // One invocation, one execution: the recorded answer stands,
            // whatever its current durable state.
            return record.into_artifact(&run_id);
        }
        if self.occupy_invocation(scope, &run_id, invocation)? {
            // Another run of this scope already carries this invocation id
            // with different content. Converging retries never reach here:
            // identical content produces the same run id and was excluded
            // by the record check above.
            return Err(CacheError::Conflict(format!(
                "invocation {} is already recorded in this scope with different content",
                invocation.as_str()
            )));
        }
        directory.put_object(&receipt_bytes)?;
        let record = Record::new(metadata, 0, ArtifactState::Current);
        directory.publish_record(&encode_record(&record)?)?;
        sync_directory(&self.root)?;
        record.into_artifact(&run_id)
    }

    /// Evaluate one artifact against a declared dependency view. Only a
    /// current artifact whose recorded dependencies are all held at the
    /// recorded identity and are not covered by a durable retraction marker
    /// is fresh; settled history is reported as such and is never served as
    /// a hit. Reading never ages an artifact on a mere view mismatch and
    /// never creates a supersession edge. The one write this path can make
    /// is delivering an invalidation the caller already committed in a
    /// retraction marker; a run contended while that happens reports
    /// [`CacheError::Busy`] rather than serving a retracted answer.
    ///
    /// The view must be the caller's current authoritative one: at most
    /// one revision per source and one version per procedure. An ambiguous
    /// view is refused with a typed error rather than letting one artifact
    /// be fresh against several declared versions.
    pub fn lookup(
        &self,
        scope: &ScopeId,
        run_id: &str,
        view: &DependencyVersions,
    ) -> Result<LookupOutcome, CacheError> {
        validate_run_id(run_id)?;
        validate_dependencies(view)?;
        let directory = self.run(run_id)?;
        let Some(record) = directory.read_verified(scope, run_id)? else {
            return Ok(LookupOutcome::Miss);
        };
        // A retracted exact identity never supports a fresh hit, however
        // well the supplied view matches: deliver the durable retraction
        // first, then decide against the caller's view.
        let record = self.deliver_retraction(scope, run_id, record)?;
        let artifact = record.clone().into_artifact(run_id)?;
        // Settled history is reported as such, before any dependency
        // evaluation: it is never a hit, however well the view matches.
        match &record.state {
            ArtifactState::Invalidated { .. } => Ok(LookupOutcome::Invalidated(artifact)),
            ArtifactState::Superseded { .. } => Ok(LookupOutcome::Superseded(artifact)),
            ArtifactState::Current => {
                let receipt = directory.receipt(&artifact)?;
                Ok(match evaluate(&artifact.dependencies, view) {
                    Freshness::Fresh => LookupOutcome::Fresh {
                        artifact,
                        receipt: Box::new(receipt),
                    },
                    freshness => LookupOutcome::Stale {
                        artifact,
                        receipt: Box::new(receipt),
                        freshness,
                    },
                })
            }
        }
    }

    /// Return the receipt recorded for a run, whatever its durable state.
    /// Replay reads the recorded bytes; it does not re-run or rewrite the
    /// answer. A settled artifact replays identically to how it replays
    /// while current — the recorded output is unchanged — and only the
    /// accompanying verdict differs, saying plainly that the answer is
    /// historical. A run covered by a durable retraction marker replays with
    /// that invalidation indicated, exactly as it does after the retraction
    /// pass reached it; a marker never turns history into a supersession.
    pub fn replay(&self, scope: &ScopeId, run_id: &str) -> Result<ReplayOutcome, CacheError> {
        validate_run_id(run_id)?;
        let directory = self.run(run_id)?;
        let record = directory
            .read_verified(scope, run_id)?
            .ok_or(CacheError::NotFound)?;
        // Historical replay stays available for a retracted run with its
        // invalidation indicated; the recorded receipt is unchanged.
        let record = self.deliver_retraction(scope, run_id, record)?;
        let artifact = record.clone().into_artifact(run_id)?;
        let receipt = directory.receipt(&artifact)?;
        Ok(match &record.state {
            ArtifactState::Current => ReplayOutcome::Current {
                artifact,
                receipt: Box::new(receipt),
            },
            ArtifactState::Superseded { by } => ReplayOutcome::Superseded {
                artifact,
                by: by.clone(),
                receipt: Box::new(receipt),
            },
            ArtifactState::Invalidated { cause } => ReplayOutcome::Invalidated {
                artifact,
                cause: cause.clone(),
                receipt: Box::new(receipt),
            },
        })
    }

    /// Settle one artifact by run id. A current run becomes invalidated;
    /// duplicate invalidations are idempotent no-ops returning the recorded
    /// history; a superseded run is settled in the other direction and
    /// cannot be invalidated.
    ///
    /// Attribution is checked against the run's retained dependencies: a
    /// source- or procedure-retraction cause may only name an identity the
    /// artifact actually recorded. A tombstone must not claim it was
    /// invalidated by a dependency it never had; an explicit host note
    /// carries no such claim.
    pub fn invalidate(
        &self,
        scope: &ScopeId,
        run_id: &str,
        cause: InvalidationCause,
    ) -> Result<ArtifactRecord, CacheError> {
        validate_run_id(run_id)?;
        validate_cause_text(&cause)?;
        let directory = self.run(run_id)?;
        let _lock = directory.lock()?;
        let record = directory
            .read_verified(scope, run_id)?
            .ok_or(CacheError::NotFound)?;
        match &record.state {
            ArtifactState::Current => (),
            ArtifactState::Invalidated { .. } => {
                // Idempotent repeat: the recorded cause stands, unchanged.
                return record.into_artifact(run_id);
            }
            ArtifactState::Superseded { .. } => {
                return Err(CacheError::Conflict(
                    "a superseded run is settled history and cannot be invalidated".into(),
                ))
            }
        }
        if !cause_attributable(&cause, &record.metadata.dependencies) {
            return Err(CacheError::Conflict(
                "the invalidation cause names a dependency this artifact did not record".into(),
            ));
        }
        directory
            .advance(&record, ArtifactState::Invalidated { cause })
            .and_then(|record| record.into_artifact(run_id))
    }

    /// Book a newer recorded execution as the successor of an older run
    /// sharing the same operation identity. The older answer stays replayable
    /// as explicit history naming the successor run. Duplicate supersessions
    /// onto the same successor are idempotent no-ops even if the successor
    /// has since been settled; redirecting a settled chain, self-supersession,
    /// a missing successor, a successor of another operation identity, and a
    /// successor that is no longer current are all refused. Because a
    /// successor must be current at booking time and every edge settles its
    /// own source, an edge can never close a cycle: creating `a -> b` settles
    /// `a`, so `b -> a` can never be booked afterwards, in either direction
    /// of time. Successors are direct references only — this store does not
    /// resolve chains transitively, because revision order is W10 (CO-INC-03)
    /// semantics.
    ///
    /// Both per-run locks are held in sorted path order while the edge is
    /// checked and written, so opposing simultaneous supersessions over the
    /// same pair cannot deadlock: whichever arrives second either reports
    /// `Busy` on the contended lock or converges on the winner's recorded
    /// history. A settled source is refused before the successor is touched,
    /// so the refusal for an already-settled run does not depend on whether
    /// the named successor exists.
    pub fn supersede(
        &self,
        scope: &ScopeId,
        run_id: &str,
        by: &str,
    ) -> Result<ArtifactRecord, CacheError> {
        validate_run_id(run_id)?;
        validate_run_id(by)?;
        if run_id == by {
            return Err(CacheError::Conflict("a run cannot supersede itself".into()));
        }
        let directory = self.run(run_id)?;
        let successor_directory = self.run(by)?;
        // Settled history is never rewritten, whatever successor was named.
        // This unlocked read only decides refusals; the booking itself
        // re-reads under the lock pair below.
        if let Some(record) = directory.read_scoped(scope, run_id)? {
            if !record.state.is_current() {
                return self.settled_supersession(&record, run_id, by);
            }
        }
        // Locks are taken in sorted path order over the pair, so two
        // opposing supersessions cannot deadlock. Each record is then read
        // from its own directory, never from the pair slot it happened to
        // occupy.
        let (first, second) = if directory.path <= successor_directory.path {
            (&directory, &successor_directory)
        } else {
            (&successor_directory, &directory)
        };
        let _first_lock = first.lock()?;
        let _second_lock = second.lock()?;

        let record = directory
            .read_verified(scope, run_id)?
            .ok_or(CacheError::NotFound)?;
        if !record.state.is_current() {
            // A concurrent settler won the race; converge on its history.
            return self.settled_supersession(&record, run_id, by);
        }
        let successor = successor_directory
            .read_verified(scope, by)?
            .ok_or(CacheError::NotFound)?;
        if successor.metadata.cache_key != record.metadata.cache_key {
            return Err(CacheError::Conflict(
                "the successor run is a different operation identity".into(),
            ));
        }
        if !successor.state.is_current() {
            // A settled successor cannot receive a new edge; that is how
            // cycles stay unrepresentable.
            return Err(CacheError::Conflict(
                "a supersession target must still be current; a corrected answer is a new run"
                    .into(),
            ));
        }
        directory
            .advance(&record, ArtifactState::Superseded { by: by.to_owned() })
            .and_then(|record| record.into_artifact(run_id))
    }

    /// What a supersession request against an already-settled run reports.
    /// The recorded edge, if any, is history: repeating it is an idempotent
    /// no-op even when the successor has since been settled, while any other
    /// settlement or direction is refused rather than reinterpreted.
    fn settled_supersession(
        &self,
        record: &Record,
        run_id: &str,
        by: &str,
    ) -> Result<ArtifactRecord, CacheError> {
        match &record.state {
            ArtifactState::Superseded { by: existing } if existing == by => {
                record.clone().into_artifact(run_id)
            }
            ArtifactState::Superseded { by: existing } => Err(CacheError::Conflict(format!(
                "the run is already settled as superseded by {existing}"
            ))),
            _ => Err(CacheError::Conflict(
                "an invalidated tombstone is not rewritten into a supersession chain".into(),
            )),
        }
    }

    /// Selectively invalidate every current run of the scope that recorded
    /// the given source revision as a dependency — the "updated document"
    /// direction of CO-CACHE-03. Runs that do not depend on it stay current
    /// and reusable; runs already settled keep their history untouched. The
    /// pass matches recorded identities exactly and performs no retraction
    /// arithmetic: nothing is recomputed or partially amended, because the
    /// crate ships no update rule with defined and validated semantics.
    ///
    /// The scope-and-revision marker is published before the walk, so the
    /// retraction holds even when this call returns
    /// [`CacheError::Busy`] or the process is lost mid-pass; the runs it
    /// could not settle are invalidated by their next read. Retrying the
    /// same retraction converges on the one marker.
    pub fn retract_source(
        &self,
        scope: &ScopeId,
        source: &SourceId,
        revision: &RevisionId,
    ) -> Result<MaintenanceReport, CacheError> {
        let marker = Marker::source(scope, source, revision);
        // Publish the retraction before walking, so a pass that later
        // reports `Busy` or loses the process still leaves the identity
        // unable to support a fresh hit.
        self.publish_marker(&marker)?;
        self.settle_matching(
            scope,
            |dependencies| {
                dependencies
                    .sources()
                    .any(|(id, rev)| id == source && rev == revision)
            },
            || marker.cause(),
        )
    }

    /// Selectively invalidate every current run of the scope that recorded
    /// the given procedure version as a dependency — the "corrected
    /// extraction or procedure" direction. Same marker-first durability and
    /// the same convergence and preservation semantics as
    /// [`Self::retract_source`].
    pub fn retract_procedure(
        &self,
        scope: &ScopeId,
        procedure: &str,
        version: &str,
    ) -> Result<MaintenanceReport, CacheError> {
        validate_declared_text("procedure id", procedure)?;
        validate_declared_text("procedure version", version)?;
        let marker = Marker::procedure(scope, procedure, version);
        self.publish_marker(&marker)?;
        let (match_procedure, match_version) = (procedure.to_owned(), version.to_owned());
        self.settle_matching(
            scope,
            move |dependencies| {
                dependencies
                    .procedures()
                    .any(|(id, ver)| id == &match_procedure && ver == &match_version)
            },
            || marker.cause(),
        )
    }

    /// Publish one retraction marker atomically at its content address.
    /// Markers are monotone: repeating a retraction converges on the
    /// published marker, and no operation on this store removes one. Only
    /// compaction or eviction by W10 (CO-INC-05) retires them.
    fn publish_marker(&self, marker: &Marker) -> Result<(), CacheError> {
        let directory = self.root.join(MARKERS_DIRECTORY);
        create_private_directory(&directory)?;
        let bytes = serde_json::to_vec(marker)
            .map_err(|error| invalid_record(format!("encode marker: {error}")))?;
        if bytes.len() > MAX_MARKER_BYTES {
            return Err(invalid_record("marker is oversized"));
        }
        let destination = directory.join(marker.address());
        let mut temp = pending_file(&directory)?;
        write_durable(&mut temp, &bytes)?;
        match temp.persist_noclobber(&destination) {
            Ok(_) => (),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                // The first publication wins. Identical content converges;
                // different content at a content address is damage.
                let existing = read_marker_bytes(&directory, &marker.address())?
                    .ok_or_else(|| invalid_record("published marker disappeared"))?;
                if existing != bytes {
                    return Err(invalid_record(
                        "a different marker occupies this retraction address",
                    ));
                }
            }
            Err(error) => return Err(error.error.into()),
        }
        sync_directory(&directory)?;
        Ok(())
    }

    /// The first retracted identity among the dependencies an artifact
    /// recorded, as the cause its settlement should report. Presence is
    /// exact: other revisions of the same source, other versions of the
    /// same procedure, and other scopes' markers do not apply. A marker
    /// file that cannot be verified is damage and aborts the decision
    /// rather than being treated as absent.
    fn retracted_identity(
        &self,
        scope: &ScopeId,
        dependencies: &DependencyVersions,
    ) -> Result<Option<InvalidationCause>, CacheError> {
        for (source, revision) in dependencies.sources() {
            if self.marker_applies(&Marker::source(scope, source, revision))? {
                return Ok(Some(InvalidationCause::SourceRetracted {
                    source: source.clone(),
                    revision: revision.clone(),
                }));
            }
        }
        for (procedure, version) in dependencies.procedures() {
            if self.marker_applies(&Marker::procedure(scope, procedure, version))? {
                return Ok(Some(InvalidationCause::ProcedureRetracted {
                    procedure: procedure.clone(),
                    version: version.clone(),
                }));
            }
        }
        Ok(None)
    }

    fn marker_applies(&self, marker: &Marker) -> Result<bool, CacheError> {
        let directory = self.root.join(MARKERS_DIRECTORY);
        let Some(bytes) = read_marker_bytes(&directory, &marker.address())? else {
            return Ok(false);
        };
        let stored: Marker = serde_json::from_slice(&bytes)
            .map_err(|error| invalid_record(format!("decode marker: {error}")))?;
        if stored.version != VERSION {
            return Err(invalid_record(format!(
                "unsupported marker version {}",
                stored.version
            )));
        }
        if stored.scope != marker.scope || !stored.encodes(&marker.dependency) {
            return Err(invalid_record("marker does not match its own address"));
        }
        Ok(true)
    }

    /// Deliver a durable retraction to a run the retraction pass could not
    /// reach — because it saw `Busy`, lost the process mid-walk, or the run
    /// was recorded after the pass visited. This is the only read path that
    /// can write, and it writes only the invalidation an explicit
    /// `retract_source`/`retract_procedure` call already committed for an
    /// identity this run recorded. It never creates a supersession edge,
    /// never settles a run on a mere view mismatch, and settles nothing the
    /// caller has not retracted.
    ///
    /// Settling under the run's guard keeps one durable representation of
    /// "retracted": a settled record with its cause, which replay and every
    /// later reader see identically. A contended run reports `Busy` instead
    /// of serving a retracted answer.
    fn deliver_retraction(
        &self,
        scope: &ScopeId,
        run_id: &str,
        record: Record,
    ) -> Result<Record, CacheError> {
        if !record.state.is_current() {
            return Ok(record);
        }
        let Some(cause) = self.retracted_identity(scope, &record.metadata.dependencies)? else {
            return Ok(record);
        };
        let directory = self.run(run_id)?;
        let _lock = directory.lock()?;
        match directory.read_verified(scope, run_id)? {
            Some(record) if record.state.is_current() => {
                directory.advance(&record, ArtifactState::Invalidated { cause })
            }
            Some(record) => Ok(record),
            None => Err(CacheError::NotFound),
        }
    }

    /// List the run ids this store holds for the scope, in walk order.
    /// Inspection only: it changes nothing and claims nothing about
    /// freshness, which is always relative to a declared view and to durable
    /// retraction markers — a run still listed as current may already be
    /// unretractable-in-fact and will not serve a hit. Every run of this
    /// scope is integrity-verified during the walk, so a copied or edited
    /// record is reported as damage rather than listed; another scope's run
    /// is skipped unexamined. Maintenance passes walk every run of the
    /// store, so this is the honest cost of selective invalidation at this
    /// size; compaction and eviction of runs and markers remain W10
    /// (CO-INC-05).
    pub fn runs(&self, scope: &ScopeId) -> Result<Vec<String>, CacheError> {
        let mut runs = Vec::new();
        for run_id in self.walk()? {
            if self.run(&run_id)?.read_scoped(scope, &run_id)?.is_some() {
                runs.push(run_id);
            }
        }
        Ok(runs)
    }

    fn settle_matching(
        &self,
        scope: &ScopeId,
        matches: impl Fn(&DependencyVersions) -> bool,
        cause: impl Fn() -> Result<InvalidationCause, CacheError>,
    ) -> Result<MaintenanceReport, CacheError> {
        let mut report = MaintenanceReport::default();
        for run_id in self.walk()? {
            let directory = self.run(&run_id)?;
            let Some(record) = directory.read_scoped(scope, &run_id)? else {
                continue;
            };
            let matched = matches(&record.metadata.dependencies);
            if !record.state.is_current() {
                // Settled history is only this pass's business when it
                // matches the retracted identity; unrelated settled runs
                // are not counted in any bucket of this report.
                if matched {
                    report.already_settled.push(run_id);
                }
                continue;
            }
            if !matched {
                report.preserved_current.push(run_id);
                continue;
            }
            let _lock = directory.lock()?;
            // Re-read under the lock. Recorded dependencies never change
            // while a run is current, so only the state can have moved: a
            // concurrent settler wins and this pass converges onto its
            // history.
            match directory.read_scoped(scope, &run_id)? {
                Some(record) if record.state.is_current() => {
                    directory.advance(&record, ArtifactState::Invalidated { cause: cause()? })?;
                    report.invalidated.push(run_id);
                }
                Some(_) => report.already_settled.push(run_id),
                None => (),
            }
        }
        Ok(report)
    }

    /// Whether this scope already records `invocation` on a different run.
    /// Retries of identical content share the run id and are excluded, so
    /// this only fires on genuinely divergent reuse of one invocation.
    /// The scan follows the same walk cost as maintenance; a store that
    /// grows past that needs W10 indexing, not a weaker identity rule.
    fn occupy_invocation(
        &self,
        scope: &ScopeId,
        run_id: &str,
        invocation: &InvocationId,
    ) -> Result<bool, CacheError> {
        for existing in self.walk()? {
            if existing == run_id {
                continue;
            }
            let Some(record) = self.run(&existing)?.read_scoped(scope, &existing)? else {
                continue;
            };
            if record.metadata.invocation == invocation.as_str() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn run(&self, run_id: &str) -> Result<RunDirectory, CacheError> {
        Ok(RunDirectory {
            path: self.root.join(run_id),
        })
    }

    fn walk(&self) -> Result<Vec<String>, CacheError> {
        let mut runs: Vec<String> = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(not_found)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if is_run_id(name) {
                runs.push(name.to_owned());
            }
        }
        runs.sort();
        Ok(runs)
    }
}

fn is_run_id(name: &str) -> bool {
    name.len() == RUN_ID_LENGTH
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_run_id(run_id: &str) -> Result<(), CacheError> {
    if is_run_id(run_id) {
        Ok(())
    } else {
        Err(CacheError::InvalidHandle)
    }
}

fn validate_declared_text(what: &str, text: &str) -> Result<(), CacheError> {
    if text.is_empty() {
        return Err(CacheError::InvalidInput(format!("{what} is empty")));
    }
    if text.len() > MAX_DECLARED_TEXT_BYTES {
        return Err(CacheError::InvalidInput(format!(
            "{what} exceeds {MAX_DECLARED_TEXT_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_dependencies(dependencies: &DependencyVersions) -> Result<(), CacheError> {
    // One identity per source and per procedure: a declaration holding
    // several revisions of the same id is not a statement of what ran or
    // what is held, so it is refused rather than resolved by picking one.
    let ambiguous = dependencies.ambiguous_ids();
    if !ambiguous.is_empty() {
        return Err(CacheError::InvalidInput(format!(
            "dependency declaration holds multiple versions for: {}",
            ambiguous.join(", ")
        )));
    }
    for (procedure, version) in dependencies.procedures() {
        validate_declared_text("procedure id", procedure)?;
        validate_declared_text("procedure version", version)?;
    }
    Ok(())
}

fn validate_cause_text(cause: &InvalidationCause) -> Result<(), CacheError> {
    match cause {
        InvalidationCause::Explicit { note } => validate_declared_text("invalidation note", note),
        InvalidationCause::ProcedureRetracted { procedure, version } => {
            validate_declared_text("procedure id", procedure)?;
            validate_declared_text("procedure version", version)
        }
        InvalidationCause::SourceRetracted { .. } => Ok(()),
    }
}

/// Whether a retraction cause can be truthfully attributed to an artifact:
/// the named identity must be one the artifact actually recorded.
fn cause_attributable(cause: &InvalidationCause, dependencies: &DependencyVersions) -> bool {
    match cause {
        InvalidationCause::Explicit { .. } => true,
        InvalidationCause::SourceRetracted { source, revision } => dependencies
            .sources()
            .any(|(id, rev)| id == source && rev == revision),
        InvalidationCause::ProcedureRetracted { procedure, version } => dependencies
            .procedures()
            .any(|(id, ver)| id == procedure && ver == version),
    }
}

fn encode_record(record: &Record) -> Result<Vec<u8>, CacheError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|error| invalid_record(format!("encode record: {error}")))?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(invalid_record("record is oversized"));
    }
    Ok(bytes)
}

struct RunDirectory {
    path: PathBuf,
}

impl RunDirectory {
    /// Take the run's advisory lock. Callers needing two acquire them in
    /// sorted path order so opposing operations cannot deadlock.
    fn lock(&self) -> Result<FileLock, CacheError> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.path.join("lock"))
            .map_err(not_found)?;
        match FileLock::try_exclusive(lock) {
            Ok(guard) => Ok(guard),
            Err(TryLockError::WouldBlock) => Err(CacheError::Busy),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// The record bytes, or `None` when this run has not been published.
    /// A present but unreadable record is damage and reported as such.
    fn raw_record(&self) -> Result<Option<Vec<u8>>, CacheError> {
        let file = match File::open(self.path.join("artifact.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(not_found(error)),
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(invalid_record("record is oversized"));
        }
        Ok(Some(bytes))
    }

    /// Read and fully verify this run's record: version, whole-record
    /// digest, scope binding and the re-derived metadata address against
    /// the directory name it was read from. Every read path goes through
    /// here, so a copied or edited record is refused rather than served.
    fn read_verified(&self, scope: &ScopeId, run_id: &str) -> Result<Option<Record>, CacheError> {
        let Some(bytes) = self.raw_record()? else {
            return Ok(None);
        };
        let record: Record =
            serde_json::from_slice(&bytes).map_err(|error| invalid_record(error.to_string()))?;
        record.verify(scope, run_id)?;
        Ok(Some(record))
    }

    /// A walk visit to another scope's run is not an error: that run is not
    /// part of this scope's maintenance or listing. Damage to this scope's
    /// records still aborts.
    fn read_scoped(&self, scope: &ScopeId, run_id: &str) -> Result<Option<Record>, CacheError> {
        match self.read_verified(scope, run_id) {
            Ok(record) => Ok(record),
            Err(CacheError::ScopeMismatch) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Publish the record exactly once. An existing record with the same
    /// bytes converges; different bytes at this content address are a
    /// conflict, never an overwrite.
    fn publish_record(&self, bytes: &[u8]) -> Result<(), CacheError> {
        let destination = self.path.join("artifact.json");
        match self.raw_record()? {
            Some(existing) if existing == bytes => return Ok(()),
            Some(_) => {
                return Err(CacheError::Conflict(
                    "a different record already occupies this run identity".into(),
                ))
            }
            None => (),
        }
        let mut temp = pending_file(&self.path)?;
        write_durable(&mut temp, bytes)?;
        match temp.persist_noclobber(&destination) {
            Ok(_) => (),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                // Lost a publication race. The winner's record is the same
                // bytes, because both derive from one content address.
                let existing = self
                    .raw_record()?
                    .ok_or_else(|| invalid_record("published record disappeared"))?;
                if existing != bytes {
                    return Err(CacheError::Conflict(
                        "a conflicting record occupied this run identity".into(),
                    ));
                }
            }
            Err(error) => return Err(error.error.into()),
        }
        sync_directory(&self.path)?;
        Ok(())
    }

    /// Atomically replace the record of a locked run with the next settled
    /// state, advancing the revision counter. The immutable metadata is
    /// carried verbatim and the whole-record digest is recomputed, so the
    /// settlement itself is integrity-bound and the identity it settles
    /// cannot be quietly rewritten on the way.
    fn advance(&self, record: &Record, state: ArtifactState) -> Result<Record, CacheError> {
        if record.revision == u64::MAX {
            return Err(CacheError::Conflict("run revision exhausted".into()));
        }
        let next = Record::new(record.metadata.clone(), record.revision + 1, state);
        let bytes = encode_record(&next)?;
        let mut temp = pending_file(&self.path)?;
        write_durable(&mut temp, &bytes)?;
        temp.persist(self.path.join("artifact.json"))
            .map_err(|error| error.error)?;
        sync_directory(&self.path)?;
        Ok(next)
    }

    fn put_object(&self, bytes: &[u8]) -> Result<RevisionId, CacheError> {
        let directory = self.path.join("objs");
        create_private_directory(&directory)?;
        let digest = revision_id(&Sha256::digest(bytes));
        let destination = directory.join(object_name(&digest)?);
        let mut temp = pending_file(&directory)?;
        write_durable(&mut temp, bytes)?;
        match temp.persist_noclobber(&destination) {
            Ok(_) => (),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                // Same address: verify the winner holds exactly these bytes.
                read_object(&directory, &digest, MAX_RECORD_BYTES)?;
            }
            Err(error) => return Err(error.error.into()),
        }
        sync_directory(&directory)?;
        Ok(digest)
    }

    /// Read and verify the receipt this artifact claims. Three checks must
    /// all hold before a hit or replay is returned: the object's content
    /// address, the receipt's own integrity digest, and agreement with the
    /// hash recorded in the run's immutable metadata. A receipt copied
    /// from another run, or an object swapped under a correct address,
    /// fails here instead of being served.
    fn receipt(&self, artifact: &ArtifactRecord) -> Result<ExecutionReceipt, CacheError> {
        let content = read_object(
            &self.path.join("objs"),
            &artifact.receipt_object,
            MAX_RECORD_BYTES,
        )
        .map_err(|error| match error {
            // A verified record promised this object; its absence is
            // damage to the run, not a miss the caller can act on.
            CacheError::NotFound => {
                invalid_record("recorded receipt object is missing from its run")
            }
            other => other,
        })?;
        let receipt: ExecutionReceipt = serde_json::from_slice(&content)
            .map_err(|error| invalid_record(format!("decode receipt: {error}")))?;
        if !receipt.verify_hash() {
            return Err(invalid_record(format!(
                "recorded receipt {} failed integrity verification",
                receipt.receipt_hash
            )));
        }
        if receipt.receipt_hash != artifact.receipt_hash {
            return Err(invalid_record(
                "receipt does not match the hash recorded in its run metadata",
            ));
        }
        Ok(receipt)
    }
}

fn read_marker_bytes(directory: &Path, name: &str) -> Result<Option<Vec<u8>>, CacheError> {
    if !is_run_id(name) {
        return Err(CacheError::InvalidHandle);
    }
    let path = directory.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        // An absent marker is the normal case, not damage. The markers
        // directory itself does not exist until the first retraction.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(not_found(error)),
    };
    if !metadata.is_file() {
        return Err(invalid_record("marker entry is not a file"));
    }
    if metadata.len() > MAX_MARKER_BYTES as u64 {
        return Err(invalid_record("marker is oversized"));
    }
    let mut bytes = Vec::new();
    match File::open(&path) {
        Ok(file) => {
            file.take(MAX_MARKER_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(not_found)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(not_found(error)),
    }
    Ok(Some(bytes))
}

fn read_object(directory: &Path, digest: &RevisionId, limit: usize) -> Result<Vec<u8>, CacheError> {
    let path = directory.join(object_name(digest)?);
    let metadata = fs::symlink_metadata(&path).map_err(not_found)?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Err(invalid_record("invalid object type or length"));
    }
    let mut content = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut content))
        .map_err(not_found)?;
    if revision_id(&Sha256::digest(&content)) != *digest {
        return Err(invalid_record("object digest mismatch"));
    }
    Ok(content)
}

fn pending_file(directory: &Path) -> Result<NamedTempFile, CacheError> {
    Builder::new()
        .prefix("pending-")
        .tempfile_in(directory)
        .map_err(CacheError::from)
}

fn write_durable(file: &mut NamedTempFile, bytes: &[u8]) -> Result<(), CacheError> {
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(())
}

fn object_name(digest: &RevisionId) -> Result<String, CacheError> {
    digest
        .as_str()
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && is_run_id(hex))
        .map(str::to_owned)
        .ok_or(CacheError::InvalidHandle)
}

fn revision_id(digest: &[u8]) -> RevisionId {
    let mut hex = String::from("sha256:");
    for byte in digest {
        hex.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        hex.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap_or('0'));
    }
    // 32 bytes of hex always satisfy the revision identifier contract.
    RevisionId::new(hex).expect("sha-256 hex is a valid revision identifier")
}
