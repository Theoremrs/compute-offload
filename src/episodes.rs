//! Versioned neutral evaluation and training episodes (CO-LEARN-01 / T19).
//!
//! An episode is the reportable record of one accepted execution attempt: which
//! route ran and whether it came from a declared prior or a learned arm, which
//! model or backend version produced it, what scoped input it saw, what the
//! receipt measured, and any outcome a host observed from outside. The record is
//! neutral on purpose. It is the export seam required for cost estimation,
//! calibration, policy evaluation and procedure encoding; it decides nothing.
//!
//! Three rules keep the record honest:
//!
//! 1. Only internally consistent receipts are reported. A receipt whose
//!    `receipt_hash` does not match its content is refused and named in
//!    [`EpisodeBundle::refused_receipts`], so a half-written or altered record
//!    cannot enter a training set unnoticed. See the trust boundary below: that
//!    hash is integrity, not authenticity.
//! 2. Nothing is inferred. Raw confidence, calibrated fitness, solver status,
//!    evidence class, a passed verification or an output resembling an
//!    expectation never become an outcome. [`Episode::outcomes`] is filled only
//!    by [`ExternalObservation`]s a host supplies, and an unobserved episode
//!    keeps an empty list.
//! 3. Identity is exact and correlation follows run order. An episode is named
//!    by run, operation, attempt ordinal and receipt digest; an observation must
//!    name the run and the digest it describes. Any ambiguity fails closed:
//!    a digest more than one record presents is listed in
//!    [`EpisodeBundle::ambiguous_receipts`] and resolves to no episode at all,
//!    and a mis-keyed observation is refused with a reason in
//!    [`EpisodeBundle::unbound_observations`] rather than attached to the nearest
//!    episode or dropped.
//!
//! Correlation follows the receipt order of a single run, never the end state of
//! its bookkeeping. A consumer cites a producer digest only when that record
//! preceded it in run order and holds a bindable value; a refused record in
//! between leaves the dependency uncited rather than substituting an older one.
//! Attempt ordinals and positions count every record, including refused ones, so
//! dropping a bad record never renumbers or rewires what remains. Because the
//! run's resolved-input record holds one value per operation, it is attributed
//! only to the attempt it still describes, and only when something reached an
//! executor; every other attempt reports an [`AttributionGap`].
//!
//! ## Trust boundary
//!
//! `receipt_hash` proves that a record's content matches its own digest. It does
//! not prove the runtime produced that record: a caller holding the encoding can
//! rehash inputs it authored, and such a record passes the integrity check while
//! saying nothing about what actually ran. Everything here is therefore a
//! statement about the record set handed to [`export_episodes`], whose
//! provenance is the caller's responsibility. The same applies to
//! [`ExternalObservation`]: it is an observer's assertion about a digest, kept
//! verbatim with its `observer` and `evidence` and never checked against the
//! world. Where a record's own identity fields disagree with its sealed executor
//! tag, the episode reports both and declines only the joins that would need them
//! to agree; a legitimate operation-level backend override is reported the same
//! way, as a declaration, not treated as invalid.
//!
//! Exporting borrows everything and returns a value, so it cannot promote a
//! route: a host separately feeds outcomes to a calibrator and applies its own
//! grounding gate before treating a learned arm, procedure or policy as
//! validated. One boundary is recorded rather than papered over: receipts carry
//! no calibrator version, so an episode reports `fitness` without claiming which
//! calibrator produced it.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::binding::BindingError;
use crate::contracts::{ContractError, Coverage, EvidenceClass, QualityEvidence, RunId};
use crate::executors::{DegradedOutcome, ExecutionReceipt, ExecutionRun, ObservationAvailability};
use crate::feedback::{LearnedFeedback, Outcome};
use crate::graph::stable_hash;
use crate::{CostEstimate, ExecutorKind, OperationKind, PlannedOperation};

/// Wire version of the episode encoding. Additive fields are a minor bump;
/// removing, renaming or retyping a field is a major bump and a new contract.
pub const EPISODE_FORMAT_VERSION: &str = "co-episode-v0.1";

/// A caller-assigned run identity, validated and bounded by the planner
/// contract. Runs are never identified by position, timestamp or operation name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialOrd, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunIdentity(RunId);

impl RunIdentity {
    /// Parse a host run identity without normalization or truncation.
    pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
        RunId::new(value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<String> for RunIdentity {
    type Error = ContractError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<RunIdentity> for String {
    fn from(value: RunIdentity) -> Self {
        value.0.into()
    }
}

/// One run and the identity the caller attributes its episodes to.
pub struct RunSource<'a> {
    pub identity: RunIdentity,
    pub run: &'a ExecutionRun,
}

impl std::fmt::Debug for RunSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSource")
            .field("identity", &self.identity)
            .field("receipts", &self.run.receipts.len())
            .finish()
    }
}

/// A ground-truth label from outside the runtime, about one exact receipt.
/// Supplying one is the only way an episode gains an outcome.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExternalObservation {
    /// The run whose action was observed, as the caller assigned it.
    pub run: RunIdentity,
    /// The exact receipt hash this label describes.
    pub receipt_hash: String,
    /// The operation the observer saw; cross-checked against that receipt, so a
    /// pairing mistake surfaces instead of silently correlating.
    pub operation_id: String,
    pub outcome: Outcome,
    /// What produced the label: a test run, a verification harness, a reviewer.
    pub observer: String,
    /// Content hash of the external evidence, when the observer has any.
    pub evidence: Option<String>,
}

/// Why an export was refused outright.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExportError {
    /// Two run sources claimed the same identity, so no bundle could be trusted.
    DuplicateRunId { run_id: String },
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateRunId { run_id } => {
                write!(f, "duplicate run identity '{run_id}' in one export")
            }
        }
    }
}

impl std::error::Error for ExportError {}

/// Whether a receipt was refused, and why it cannot be reported.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptRefusal {
    /// The record carries no hash, so nothing seals it.
    Unsigned,
    /// The hash does not match the content this receipt now holds.
    Unverified,
}

/// A refused receipt, named with its position in run order so a caller can
/// repair or quarantine the record.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RefusedReceipt {
    pub run_id: String,
    pub operation_id: String,
    pub receipt_hash: String,
    /// Zero-based index among all of this run's receipts, refusals included.
    pub position: u32,
    pub reason: ReceiptRefusal,
}

/// Why an observation could not be bound to one episode of this export.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationRefusal {
    /// No run source in this export carries that run identity.
    UnknownRun,
    /// More than one record in that run presents this digest, accepted or refused,
    /// so naming it does not select an attempt. Fail closed rather than attach the
    /// label to whichever record was scanned first.
    AmbiguousReceipt,
    /// That run produced no accepted receipt with that hash.
    UnknownReceipt,
    /// The named receipt was refused, so it has no episode to hold the label.
    RefusedReceipt,
    /// The hash belongs to a different operation than the observer named.
    OperationConflict,
}

/// A digest one run presents more than once, so no label or lookup can resolve
/// which attempt it names. The episodes themselves are still reported.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AmbiguousDigest {
    pub run_id: String,
    pub receipt_hash: String,
    /// How many records in that run present this digest.
    pub occurrences: u32,
}

/// An observation this export refused, kept with its reason rather than dropped.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UnboundObservation {
    pub run_id: String,
    pub operation_id: String,
    pub receipt_hash: String,
    pub observer: String,
    pub reason: ObservationRefusal,
}

/// Where the executed route came from, read off the receipt's own executor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteOrigin {
    /// A declared arm: exact CPU affordance, model or verification route.
    Prior,
    /// A registered learned arm, named by executor id and version.
    Learned,
    /// A cache replay of earlier work. Counting it as a fresh observation would
    /// inflate whatever evidence it is later used for.
    Replay,
}

/// The route this attempt ran, as the receipt records it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RouteIdentity {
    pub origin: RouteOrigin,
    pub executor: ExecutorKind,
}

/// Producer identity the receipt retains: model, learned artifact or neither.
/// Every field is what the record says about itself. Integrity and identity are
/// audited separately: a record whose flat fields disagree with its executor tag
/// is still reported, and only the joins that would need them to agree report
/// nothing.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProducerIdentity {
    pub model_id: Option<String>,
    pub executor_id: Option<String>,
    pub executor_version: Option<String>,
    /// The affordance the plan declared for the step this receipt answers to,
    /// absent when the receipt's executor is not the one that step selected. A
    /// receipt records an executor kind, not a backend, so an operation-level
    /// solver override stays invisible here: this names what the plan declared,
    /// which a caller can compare against, not an attestation of which backend ran.
    pub declared_affordance_id: Option<String>,
}

/// Why an attempt carries no attributed input.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionGap {
    /// A later record for the same operation exists, so the run's single
    /// resolved-input entry now describes that record.
    Superseded,
    /// Nothing reached an executor: a binding failure left an unresolved template,
    /// or the dispatch was refused before it started.
    NeverDispatched,
    /// This attempt is the run's last record for the operation, but the run holds
    /// no resolved-input entry for it.
    Unrecorded,
}

/// The input the run can still attribute to this attempt.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AttributedInput {
    Unattributed {
        reason: AttributionGap,
    },
    /// The exact post-binding value handed to the executor.
    Resolved {
        value: Value,
        hash: String,
    },
}

/// One declared dependency and the record this run can cite for it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InputProducer {
    pub operation_id: String,
    /// Absent when the run supports no citation: the dependency had not run yet
    /// at this point in run order, produced no episode, or produced a record with
    /// no usable value. An older record is never substituted for the one that
    /// actually fed this attempt.
    pub receipt_hash: Option<String>,
}

/// Scoped input facts: what the operation declared, what the run attributed, and
/// how far the evaluated domain reached.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ScopedInput {
    /// Source-graph version the plan was made against.
    pub graph_version: u64,
    /// The plan step's input template, null when the run recorded no step.
    pub declared: Value,
    pub attributed: AttributedInput,
    /// Evaluated domain and omissions from the receipt; no scope claim when the
    /// receipt carries none.
    pub coverage: Option<Coverage>,
    pub producers: Vec<InputProducer>,
}

/// What the receipt measured, with every signal kept in its own field.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionFacts {
    pub cost: CostEstimate,
    /// Calibrated probability, never a substitute for `cost.quality`.
    pub fitness: Option<f64>,
    /// Raw confidence the learned arm reported on this input. Reported only when
    /// the run supports one exact join: this receipt's own identity fields agree
    /// with its executor tag, exactly one accepted record presents that route
    /// identity for this operation, exactly one feedback entry matches, and the
    /// value is finite.
    pub raw_confidence: Option<f64>,
    pub evidence: Vec<EvidenceClass>,
    pub quality_reports: Vec<QualityEvidence>,
    pub degraded: Option<DegradedOutcome>,
    pub cpu_time_observation: ObservationAvailability,
    pub error: Option<BindingError>,
    pub output: Value,
}

/// One externally observed label for this attempt. Several observers may report
/// on the same action; disagreement is preserved, not resolved.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExternalOutcome {
    pub outcome: Outcome,
    pub observer: String,
    pub evidence: Option<String>,
}

/// The reportable record of one accepted execution attempt.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Episode {
    /// Stable across exports of the same run record; names run, attempt and
    /// receipt content together.
    pub episode_id: String,
    pub run_id: String,
    pub operation_id: String,
    /// Zero-based order among this run's records for the operation. Refused
    /// records keep their slot, so an attempt ordinal never shifts when another
    /// record is dropped from the report.
    pub attempt: u32,
    pub receipt_hash: String,
    /// The preceding attempt for this operation, when that record was itself
    /// reported. A refused record in between leaves this absent rather than
    /// splicing over the gap.
    pub predecessor_receipt_hash: Option<String>,
    pub kind: OperationKind,
    pub route: RouteIdentity,
    pub producer: ProducerIdentity,
    pub input: ScopedInput,
    pub execution: ExecutionFacts,
    pub outcomes: Vec<ExternalOutcome>,
}

/// A versioned export: the episodes, and every record or label this export could
/// not report.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EpisodeBundle {
    pub format_version: String,
    pub episodes: Vec<Episode>,
    pub refused_receipts: Vec<RefusedReceipt>,
    /// Digests that name more than one record in one run. Lookups and label joins
    /// on these fail closed.
    pub ambiguous_receipts: Vec<AmbiguousDigest>,
    pub unbound_observations: Vec<UnboundObservation>,
}

impl EpisodeBundle {
    /// The single episode one exact run identity and digest names, or nothing
    /// when the digest is absent or shared by several records.
    pub fn find(&self, run_id: &str, receipt_hash: &str) -> Option<&Episode> {
        if self
            .ambiguous_receipts
            .iter()
            .any(|ambiguous| ambiguous.run_id == run_id && ambiguous.receipt_hash == receipt_hash)
        {
            return None;
        }
        self.episodes
            .iter()
            .find(|episode| episode.run_id == run_id && episode.receipt_hash == receipt_hash)
    }
}

/// Every run's id, refusing an export that names the same run twice.
fn distinct_run_ids(runs: &[RunSource<'_>]) -> Result<BTreeSet<String>, ExportError> {
    let mut run_ids: BTreeSet<String> = BTreeSet::new();
    for source in runs {
        let run_id = source.identity.as_str().to_string();
        if !run_ids.insert(run_id.clone()) {
            return Err(ExportError::DuplicateRunId { run_id });
        }
    }
    Ok(run_ids)
}
/// Export neutral episodes for every accepted receipt in `runs`, attaching only
/// the observations in `observations` that name an exact episode.
///
/// Refusing a receipt or an observation is reported in the bundle, never silent.
/// This function takes no mutable runtime state, so reporting an outcome cannot
/// change admission, calibration or any later route choice.
pub fn export_episodes(
    runs: &[RunSource<'_>],
    observations: &[ExternalObservation],
) -> Result<EpisodeBundle, ExportError> {
    let run_ids = distinct_run_ids(runs)?;

    let mut episodes: Vec<Episode> = Vec::new();
    let mut refused_receipts: Vec<RefusedReceipt> = Vec::new();
    let mut ambiguous_receipts: Vec<AmbiguousDigest> = Vec::new();
    let mut refused_hashes: BTreeSet<(String, String)> = BTreeSet::new();
    // (run, digest) -> episode index, cleared for any digest more than one record
    // presents, so no lookup or label can resolve to a first-match guess.
    let mut by_hash: BTreeMap<(String, String), usize> = BTreeMap::new();
    for source in runs {
        let run_id = source.identity.as_str().to_string();
        let scan = scan_run(source.run, &run_id);
        refused_receipts.extend(scan.refusals.iter().cloned());
        for digest in &scan.refused_digests {
            refused_hashes.insert((run_id.clone(), digest.clone()));
        }
        for attempt in &scan.attempts {
            let episode = episode_for(source.run, &run_id, attempt, &scan);
            by_hash
                .entry((run_id.clone(), episode.receipt_hash.clone()))
                .or_insert(episodes.len());
            episodes.push(episode);
        }
        for (digest, occurrences) in scan.digests.iter().filter(|(_, count)| **count > 1) {
            by_hash.remove(&(run_id.clone(), digest.clone()));
            ambiguous_receipts.push(AmbiguousDigest {
                run_id: run_id.clone(),
                receipt_hash: digest.clone(),
                occurrences: *occurrences,
            });
        }
    }

    let mut unbound_observations = Vec::new();
    for observation in observations {
        match bind(
            observation,
            &run_ids,
            &ambiguous_receipts,
            &refused_hashes,
            &by_hash,
            &episodes,
        ) {
            Ok(index) => episodes[index].outcomes.push(ExternalOutcome {
                outcome: observation.outcome,
                observer: observation.observer.clone(),
                evidence: observation.evidence.clone(),
            }),
            Err(reason) => unbound_observations.push(UnboundObservation {
                run_id: observation.run.as_str().to_string(),
                operation_id: observation.operation_id.clone(),
                receipt_hash: observation.receipt_hash.clone(),
                observer: observation.observer.clone(),
                reason,
            }),
        }
    }

    Ok(EpisodeBundle {
        format_version: EPISODE_FORMAT_VERSION.to_string(),
        episodes,
        refused_receipts,
        ambiguous_receipts,
        unbound_observations,
    })
}

/// One integrity-valid receipt with the identity its position in run order gives
/// it.
struct Attempt<'a> {
    receipt: &'a ExecutionReceipt,
    /// Index among all of this run's receipts, refusals included.
    position: u32,
    /// Ordinal among all records for this operation, refusals included.
    attempt: u32,
    /// The record this attempt superseded, when that record was itself reported.
    /// A refused record in between leaves this absent rather than splicing over
    /// the gap to an older attempt.
    predecessor: Option<&'a str>,
    step: Option<&'a PlannedOperation>,
    /// Citable producer hashes for declared dependencies at this position.
    parents: Vec<InputProducer>,
}

/// What one run's receipt order supports.
struct RunScan<'a> {
    attempts: Vec<Attempt<'a>>,
    refusals: Vec<RefusedReceipt>,
    refused_digests: BTreeSet<String>,
    /// Digest -> number of records presenting it, refusals included. Empty digests
    /// are unnamable and so are not counted.
    digests: BTreeMap<String, u32>,
    /// Operation -> position of the run's last record for it, refusals included.
    last_record: BTreeMap<&'a str, u32>,
    /// All records presenting each learned identity, including refusals.
    learned_records: BTreeMap<(&'a str, &'a str, &'a str), u32>,
}

/// Walk one run's receipts in execution order in a single pass, refusing anything
/// that does not seal while keeping every record's ordinal and position.
fn scan_run<'a>(run: &'a ExecutionRun, run_id: &str) -> RunScan<'a> {
    let mut scan = RunScan {
        attempts: Vec::new(),
        refusals: Vec::new(),
        refused_digests: BTreeSet::new(),
        digests: BTreeMap::new(),
        last_record: BTreeMap::new(),
        learned_records: BTreeMap::new(),
    };
    let mut ordinals: BTreeMap<&'a str, u32> = BTreeMap::new();
    // Two per-operation cursors, because the two questions differ. `citable` asks
    // which record a dependent could bind to; `reported` asks which record this
    // attempt superseded. A refused record clears both, so neither skips the gap.
    let mut citable: BTreeMap<&'a str, Option<&'a str>> = BTreeMap::new();
    let mut reported: BTreeMap<&'a str, Option<&'a str>> = BTreeMap::new();
    let mut steps = BTreeMap::new();
    for step in &run.plan.steps {
        steps
            .entry(step.operation.operation_id.as_str())
            .or_insert(step);
    }

    for (index, receipt) in run.receipts.iter().enumerate() {
        let position = index as u32;
        let operation_id = receipt.operation_id.as_str();
        ordinals.insert(
            operation_id,
            ordinals.get(operation_id).copied().unwrap_or(0) + 1,
        );
        scan.last_record.insert(operation_id, position);
        if !receipt.receipt_hash.is_empty() {
            *scan
                .digests
                .entry(receipt.receipt_hash.clone())
                .or_insert(0) += 1;
        }
        if let ExecutorKind::Learned {
            executor_id,
            version,
        } = &receipt.executor
        {
            *scan
                .learned_records
                .entry((operation_id, executor_id.as_str(), version.as_str()))
                .or_insert(0) += 1;
        }

        if let Some(reason) = refusal_reason(receipt) {
            if !receipt.receipt_hash.is_empty() {
                scan.refused_digests.insert(receipt.receipt_hash.clone());
            }
            scan.refusals.push(RefusedReceipt {
                run_id: run_id.to_string(),
                operation_id: operation_id.to_string(),
                receipt_hash: receipt.receipt_hash.clone(),
                position,
                reason,
            });
            // A record that cannot be cited also blocks citing an older one, so
            // nothing splices across the gap.
            citable.insert(operation_id, None);
            reported.insert(operation_id, None);
            continue;
        }

        let step = steps.get(operation_id).copied();
        let parents = step
            .into_iter()
            .flat_map(|step| &step.operation.dependencies)
            .map(|dependency| InputProducer {
                operation_id: dependency.clone(),
                receipt_hash: citable
                    .get(dependency.as_str())
                    .copied()
                    .flatten()
                    .map(str::to_string),
            })
            .collect();
        scan.attempts.push(Attempt {
            receipt,
            position,
            attempt: ordinals[operation_id] - 1,
            predecessor: reported.get(operation_id).copied().flatten(),
            step,
            parents,
        });
        reported.insert(operation_id, Some(receipt.receipt_hash.as_str()));
        citable.insert(
            operation_id,
            citable_producer(receipt).then_some(receipt.receipt_hash.as_str()),
        );
    }
    scan
}

/// Why a receipt cannot be reported, or nothing when its seal holds.
fn refusal_reason(receipt: &ExecutionReceipt) -> Option<ReceiptRefusal> {
    if receipt.receipt_hash.is_empty() {
        Some(ReceiptRefusal::Unsigned)
    } else if !receipt.verify_hash() {
        Some(ReceiptRefusal::Unverified)
    } else {
        None
    }
}

/// Whether this record holds a value a dependent could bind to. This is the
/// binder's own predicate, so an episode never cites a parent the runtime would
/// refuse to bind through: a binding failure, a pre-dispatch refusal or an
/// executor-reported error.
fn citable_producer(receipt: &ExecutionReceipt) -> bool {
    !crate::binding::producer_failed(receipt)
}

/// The runtime's non-dispatch shapes: an unresolved binding template, or a
/// dispatch refused before any executor ran. A host executor that ran and returned
/// an error payload is not one of these, so its resolved input stays attributed.
fn never_reached_an_executor(receipt: &ExecutionReceipt) -> bool {
    let output = &receipt.output;
    receipt.error.is_some()
        || output.get("blocked").is_some()
        || output.get("budget_refused").is_some()
        || output.get("prompt_refused").is_some()
        || matches!(
            output.get("status").and_then(Value::as_str),
            Some("unavailable" | "cache_unavailable")
        )
}

fn episode_for(
    run: &ExecutionRun,
    run_id: &str,
    attempt: &Attempt<'_>,
    scan: &RunScan<'_>,
) -> Episode {
    let receipt = attempt.receipt;
    let operation_id = receipt.operation_id.as_str();
    let step = attempt.step;
    Episode {
        episode_id: episode_id(run_id, operation_id, attempt.attempt, &receipt.receipt_hash),
        run_id: run_id.to_string(),
        operation_id: operation_id.to_string(),
        attempt: attempt.attempt,
        receipt_hash: receipt.receipt_hash.clone(),
        predecessor_receipt_hash: attempt.predecessor.map(str::to_string),
        kind: receipt.kind.clone(),
        route: RouteIdentity {
            origin: route_origin(&receipt.executor),
            executor: receipt.executor.clone(),
        },
        producer: ProducerIdentity {
            model_id: receipt.model_id.clone(),
            executor_id: receipt.executor_id.clone(),
            executor_version: receipt.executor_version.clone(),
            declared_affordance_id: step
                .filter(|step| step.selected.executor == receipt.executor)
                .and_then(|step| step.selected.affordance_id.clone()),
        },
        input: ScopedInput {
            graph_version: run.plan.graph_version,
            declared: step
                .map(|step| step.operation.input_key.clone())
                .unwrap_or(Value::Null),
            attributed: attributed_input(run, attempt, scan),
            coverage: receipt.coverage.clone(),
            producers: attempt.parents.clone(),
        },
        execution: ExecutionFacts {
            cost: receipt.cost,
            fitness: receipt.fitness,
            raw_confidence: learned_raw_confidence(receipt, run, scan),
            evidence: receipt.evidence.clone(),
            quality_reports: receipt.quality_reports.clone(),
            degraded: receipt.degraded.clone(),
            cpu_time_observation: receipt.cpu_time_observation,
            error: receipt.error.clone(),
            output: receipt.output.clone(),
        },
        outcomes: Vec::new(),
    }
}

/// The run records one resolved input per operation, so only the attempt that
/// record still describes may read it, and only if something reached an executor.
fn attributed_input(
    run: &ExecutionRun,
    attempt: &Attempt<'_>,
    scan: &RunScan<'_>,
) -> AttributedInput {
    let receipt = attempt.receipt;
    if never_reached_an_executor(receipt) {
        return AttributedInput::Unattributed {
            reason: AttributionGap::NeverDispatched,
        };
    }
    let operation_id = receipt.operation_id.as_str();
    if scan.last_record.get(operation_id).copied() != Some(attempt.position) {
        return AttributedInput::Unattributed {
            reason: AttributionGap::Superseded,
        };
    }
    match run.resolved_inputs.get(operation_id) {
        Some(value) => AttributedInput::Resolved {
            value: value.clone(),
            hash: stable_hash(value),
        },
        None => AttributedInput::Unattributed {
            reason: AttributionGap::Unrecorded,
        },
    }
}

/// Route origin, read off the receipt's executor field rather than judged.
fn route_origin(executor: &ExecutorKind) -> RouteOrigin {
    match executor {
        ExecutorKind::Learned { .. } => RouteOrigin::Learned,
        ExecutorKind::Cache => RouteOrigin::Replay,
        _ => RouteOrigin::Prior,
    }
}

/// The raw confidence for one learned attempt, reported only when the run
/// supports exactly one join on both sides. The executor tag is the sealed
/// authority, so flat identity fields that disagree with it earn nothing; nor does
/// a route identity this run presents more than once, a feedback list with several
/// or no matches, or a value that is not a number.
fn learned_raw_confidence(
    receipt: &ExecutionReceipt,
    run: &ExecutionRun,
    scan: &RunScan<'_>,
) -> Option<f64> {
    let ExecutorKind::Learned {
        executor_id,
        version,
    } = &receipt.executor
    else {
        return None;
    };
    if receipt.executor_id.as_deref() != Some(executor_id.as_str())
        || receipt.executor_version.as_deref() != Some(version.as_str())
    {
        return None;
    }
    let operation_id = receipt.operation_id.as_str();
    let records = scan
        .learned_records
        .get(&(operation_id, executor_id.as_str(), version.as_str()))
        .copied()
        .unwrap_or(0);
    if records != 1 {
        return None;
    }
    unique_raw_confidence(&run.learned_feedback, operation_id, executor_id, version)
}

/// The single feedback value for one route identity, when there is exactly one
/// and it is finite.
fn unique_raw_confidence(
    feedback: &[LearnedFeedback],
    operation_id: &str,
    executor_id: &str,
    version: &str,
) -> Option<f64> {
    let mut matches = feedback.iter().filter(|sample| {
        sample.operation_id == operation_id
            && sample.executor_id == executor_id
            && sample.executor_version == version
    });
    let raw = matches.next()?.raw_confidence;
    if matches.next().is_some() || !raw.is_finite() {
        return None;
    }
    Some(raw)
}

fn episode_id(run_id: &str, operation_id: &str, attempt: u32, receipt_hash: &str) -> String {
    stable_hash(json!({
        "format_version": EPISODE_FORMAT_VERSION,
        "run_id": run_id,
        "operation_id": operation_id,
        "attempt": attempt,
        "receipt_hash": receipt_hash,
    }))
}

/// Bind an observation to the single episode its run identity and digest name, or
/// say why they cannot. A shared digest fails closed before anything else, and the
/// named operation must agree with the record, so a pairing mistake is reported
/// rather than silently correlated.
fn bind(
    observation: &ExternalObservation,
    run_ids: &BTreeSet<String>,
    ambiguous: &[AmbiguousDigest],
    refused_hashes: &BTreeSet<(String, String)>,
    by_hash: &BTreeMap<(String, String), usize>,
    episodes: &[Episode],
) -> Result<usize, ObservationRefusal> {
    let key = (
        observation.run.as_str().to_string(),
        observation.receipt_hash.clone(),
    );
    if !run_ids.contains(&key.0) {
        return Err(ObservationRefusal::UnknownRun);
    }
    if ambiguous
        .iter()
        .any(|entry| entry.run_id == key.0 && entry.receipt_hash == key.1)
    {
        return Err(ObservationRefusal::AmbiguousReceipt);
    }
    if let Some(&index) = by_hash.get(&key) {
        if episodes[index].operation_id != observation.operation_id {
            return Err(ObservationRefusal::OperationConflict);
        }
        return Ok(index);
    }
    // A refused receipt has no episode, so its label cannot be attached anywhere.
    if refused_hashes.contains(&key) {
        return Err(ObservationRefusal::RefusedReceipt);
    }
    Err(ObservationRefusal::UnknownReceipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::ExecutionReceipt;
    use crate::{Operation, OperationKind};
    use serde_json::json;

    fn receipt(operation_id: &str, executor: ExecutorKind) -> ExecutionReceipt {
        ExecutionReceipt::finalize_with_model(
            &Operation::new(operation_id, OperationKind::CodeExec),
            executor,
            None,
            crate::CostEstimate::default(),
            json!({}),
        )
    }

    #[test]
    fn route_origin_reads_the_executor_itself() {
        assert_eq!(
            route_origin(&ExecutorKind::Learned {
                executor_id: "arm".into(),
                version: "v1".into(),
            }),
            RouteOrigin::Learned
        );
        assert_eq!(route_origin(&ExecutorKind::Cache), RouteOrigin::Replay);
        assert_eq!(
            route_origin(&ExecutorKind::CpuAffordance),
            RouteOrigin::Prior
        );
        assert_eq!(
            route_origin(&ExecutorKind::ExpensiveModel),
            RouteOrigin::Prior
        );
        assert_eq!(
            route_origin(&ExecutorKind::Verification),
            RouteOrigin::Prior
        );
    }

    #[test]
    fn an_ambiguous_learned_join_reports_nothing() {
        let sample = |confidence: f64| LearnedFeedback {
            operation_id: "link".into(),
            executor_id: "arm".into(),
            executor_version: "v1".into(),
            raw_confidence: confidence,
            outcome: None,
        };
        assert_eq!(unique_raw_confidence(&[], "link", "arm", "v1"), None);
        assert_eq!(
            unique_raw_confidence(&[sample(0.4)], "link", "arm", "v1"),
            Some(0.4)
        );
        assert_eq!(
            unique_raw_confidence(&[sample(0.4), sample(0.9)], "link", "arm", "v1"),
            None,
            "two records for one route identity cannot be told apart"
        );
        assert_eq!(
            unique_raw_confidence(&[sample(f64::NAN)], "link", "arm", "v1"),
            None,
            "not a number is not a measurement"
        );
        assert_eq!(
            unique_raw_confidence(&[sample(f64::INFINITY)], "link", "arm", "v1"),
            None
        );
        assert_eq!(
            unique_raw_confidence(&[sample(0.4)], "other", "arm", "v1"),
            None
        );
        assert_eq!(
            unique_raw_confidence(&[sample(0.4)], "link", "arm", "v2"),
            None
        );
    }

    #[test]
    fn episode_identity_moves_with_every_correlation_component() {
        let base = episode_id("run-a", "link", 0, "sha256:abc");
        assert_eq!(base, episode_id("run-a", "link", 0, "sha256:abc"));
        for variant in [
            episode_id("run-b", "link", 0, "sha256:abc"),
            episode_id("run-a", "write", 0, "sha256:abc"),
            episode_id("run-a", "link", 1, "sha256:abc"),
            episode_id("run-a", "link", 0, "sha256:def"),
        ] {
            assert_ne!(base, variant);
        }
    }

    #[test]
    fn only_the_non_dispatch_shapes_lose_an_attributed_input() {
        let op = Operation::new("link", OperationKind::CodeExec);
        let built = |output: Value| {
            ExecutionReceipt::finalize_with_model(
                &op,
                ExecutorKind::CheapModel,
                None,
                crate::CostEstimate::default(),
                output,
            )
        };
        // A host arm that ran and returned an error payload did receive its input.
        assert!(!never_reached_an_executor(&built(json!({}))));
        assert!(!never_reached_an_executor(&built(
            json!({"error": "model refused"})
        )));
        // A binding failure, a pre-dispatch quality block and a typed
        // unavailability never reached an executor.
        assert!(never_reached_an_executor(&ExecutionReceipt::binding_error(
            &op,
            ExecutorKind::CheapModel,
            BindingError::UnknownProducer {
                operation_id: "ghost".into()
            }
        )));
        assert!(never_reached_an_executor(&ExecutionReceipt::blocked(
            &op,
            ExecutorKind::CheapModel,
            &crate::QualityBlock {
                metric: "quality".into(),
                minimum: 0.9,
                best_available_quality: 0.1,
                reason: "below the floor".into()
            }
        )));
        assert!(never_reached_an_executor(&built(json!({
            "status": "unavailable",
            "error": "no host executor"
        }))));
    }

    #[test]
    fn a_record_with_no_usable_value_is_never_cited_as_a_producer() {
        let op = Operation::new("rows", OperationKind::PredicateFilter);
        let produced = ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CpuAffordance,
            None,
            crate::CostEstimate::default(),
            json!({"kept": [1, 2]}),
        );
        assert!(citable_producer(&produced));
        // The same rule the binder uses, so citation and binding cannot disagree.
        assert!(!citable_producer(&ExecutionReceipt::binding_error(
            &op,
            ExecutorKind::CpuAffordance,
            BindingError::ProducerFailed {
                operation_id: "rows".into()
            }
        )));
        assert!(!citable_producer(&ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CpuAffordance,
            None,
            crate::CostEstimate::default(),
            json!({"error": "engine failed"})
        )));
    }

    #[test]
    fn run_identity_rejects_an_unusable_identity() {
        assert_eq!(
            RunIdentity::new("").unwrap_err().code,
            crate::contracts::ContractErrorCode::InvalidIdentity
        );
        assert_eq!(
            RunIdentity::new("run with space").unwrap_err().code,
            crate::contracts::ContractErrorCode::InvalidIdentity
        );
        assert_eq!(RunIdentity::new("run-a").unwrap().as_str(), "run-a");
        assert_eq!(
            String::from(RunIdentity::new("run-a").unwrap()),
            "run-a".to_string()
        );
    }

    #[test]
    fn a_run_source_set_twice_against_itself_is_refused() {
        let run = ExecutionRun {
            plan: crate::OffloadPlan {
                graph_version: 3,
                steps: Vec::new(),
                rewrites: Vec::new(),
                totals: crate::CostSummary::default(),
            },
            receipts: vec![
                receipt("link", ExecutorKind::CpuAffordance),
                receipt("link", ExecutorKind::ExpensiveModel),
            ],
            resolved_inputs: BTreeMap::new(),
            ledger: crate::OffloadLedger::default(),
            calibration_samples: Vec::new(),
            learned_feedback: Vec::new(),
            budget: None,
        };
        let bundle = export_episodes(
            &[RunSource {
                identity: RunIdentity::new("run-a").unwrap(),
                run: &run,
            }],
            &[],
        )
        .unwrap();
        assert_eq!(bundle.episodes.len(), 2);
        assert_eq!(bundle.episodes[0].attempt, 0);
        assert_eq!(bundle.episodes[1].attempt, 1);
        assert_eq!(
            bundle
                .episodes
                .iter()
                .map(|episode| episode.input.producers.len())
                .collect::<Vec<_>>(),
            vec![0, 0]
        );
        assert_eq!(
            bundle.episodes[1].predecessor_receipt_hash.as_deref(),
            Some(bundle.episodes[0].receipt_hash.as_str())
        );
        // The run's resolved-input record holds nothing, so the attempt it still
        // describes reports that gap instead of inventing an input.
        assert_eq!(
            bundle.episodes[0].input.attributed,
            AttributedInput::Unattributed {
                reason: AttributionGap::Superseded
            }
        );
        assert_eq!(
            bundle.episodes[1].input.attributed,
            AttributedInput::Unattributed {
                reason: AttributionGap::Unrecorded
            }
        );
        assert_eq!(bundle.episodes[0].input.graph_version, 3);
        assert_eq!(bundle.episodes[0].input.declared, Value::Null);
        assert!(bundle.ambiguous_receipts.is_empty());
        assert!(bundle
            .find("run-a", &bundle.episodes[1].receipt_hash)
            .is_some());

        let duplicate = export_episodes(
            &[
                RunSource {
                    identity: RunIdentity::new("run-a").unwrap(),
                    run: &run,
                },
                RunSource {
                    identity: RunIdentity::new("run-a").unwrap(),
                    run: &run,
                },
            ],
            &[],
        );
        assert_eq!(
            duplicate.unwrap_err(),
            ExportError::DuplicateRunId {
                run_id: "run-a".into()
            }
        );
    }
}
