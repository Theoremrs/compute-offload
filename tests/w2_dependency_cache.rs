//! W2 durable selective invalidation and honest replay (CO-CACHE-03,
//! CO-CACHE-04), with the historical-receipt recovery W10 maintenance
//! depends on (CO-INC-03 idempotency, CO-INC-05 historical evidence).
//!
//! Everything here goes through the public `compute_offload::cache` surface:
//! recorded executions under typed invocation identities, dependency-relative
//! lookup against unique views, settlement by source or procedure retraction,
//! cycle-free supersession, integrity-bound persisted records, replay after
//! invalidation, and replay recovered by a second OS process reading the same
//! directory.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use compute_offload::binding::BindingError;
use compute_offload::cache::{
    ArtifactRecord, ArtifactState, CacheError, DependencyVersions, FileDependencyCache, Freshness,
    InvalidationCause, LookupOutcome, ReplayOutcome, StaleReason,
};
use compute_offload::contracts::{InvocationId, RevisionId, ScopeId, SourceId};
use compute_offload::executors::ExecutionReceipt;
use compute_offload::{CostEstimate, ExecutorKind, Operation, OperationKind};
use serde_json::json;
use wait_timeout::ChildExt;

const CHILD_ROOT: &str = "OFFLOAD_W2_CACHE_TEST_ROOT";

fn scope(name: &str) -> ScopeId {
    ScopeId::new(name).expect("valid scope")
}

fn source(id: &str) -> SourceId {
    SourceId::new(id).expect("valid source id")
}

fn revision(id: &str) -> RevisionId {
    RevisionId::new(id).expect("valid revision id")
}

fn invocation(id: &str) -> InvocationId {
    InvocationId::new(id).expect("valid invocation id")
}

fn dependencies(sources: &[(&str, &str)], procedures: &[(&str, &str)]) -> DependencyVersions {
    DependencyVersions::new(
        sources
            .iter()
            .map(|(id, rev)| (source(id), revision(rev)))
            .collect(),
        procedures
            .iter()
            .map(|(id, ver)| ((*id).to_owned(), (*ver).to_owned()))
            .collect(),
    )
}

/// An operation whose identity covers the declared interpretation, so a
/// changed model or schema cannot reuse another entry. CO-CACHE-01 identity
/// is the base this durable store inherits, not something it redefines.
fn operation(id: &str, model: &str) -> Operation {
    Operation {
        input_key: json!({ "document": id }),
        interpretation: json!({ "model": model, "schema": "s1" }),
        ..Operation::new(id, OperationKind::NeuralSynthesis)
    }
}

fn receipt(operation: &Operation, answer: &str) -> ExecutionReceipt {
    ExecutionReceipt::finalize_with_model(
        operation,
        ExecutorKind::CheapModel,
        Some("m1".into()),
        CostEstimate {
            quality: 0.6,
            ..CostEstimate::default()
        },
        json!({ "answer": answer }),
    )
}

fn record(
    cache: &FileDependencyCache,
    scope: &ScopeId,
    id: &str,
    invocation_id: &str,
    answer: &str,
    sources: &[(&str, &str)],
    procedures: &[(&str, &str)],
) -> ArtifactRecord {
    let operation = operation(id, "m1");
    cache
        .record_execution(
            scope,
            &operation,
            &invocation(invocation_id),
            &dependencies(sources, procedures),
            &receipt(&operation, answer),
        )
        .expect("recording a fresh execution succeeds")
}

fn answer(receipt: &ExecutionReceipt) -> String {
    receipt.output["answer"]
        .as_str()
        .expect("the recorded answer")
        .to_owned()
}

fn explicit(note: &str) -> InvalidationCause {
    InvalidationCause::Explicit {
        note: note.to_owned(),
    }
}

fn unknown_run() -> String {
    "f".repeat(64)
}

fn is_fresh(
    cache: &FileDependencyCache,
    scope: &ScopeId,
    artifact: &ArtifactRecord,
    view: &DependencyVersions,
) -> bool {
    matches!(
        cache.lookup(scope, &artifact.run_id, view).unwrap(),
        LookupOutcome::Fresh { .. }
    )
}

fn run_path(store_root: &Path, artifact: &ArtifactRecord) -> std::path::PathBuf {
    store_root.join("cache").join(&artifact.run_id)
}

fn record_json(store_root: &Path, artifact: &ArtifactRecord) -> serde_json::Value {
    let bytes = fs::read(run_path(store_root, artifact).join("artifact.json")).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Stable comparison for id lists whose walk order is content-addressed.
fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

// Detail-carrying refusals, unwrapped so an assertion can name the reason
// the store gave. A refusal of another variant is itself a test failure.
fn conflict_detail(error: CacheError) -> String {
    match error {
        CacheError::Conflict(detail) => detail,
        other => panic!("expected a conflict refusal, found {other:?}"),
    }
}

fn invalid_input_detail(error: CacheError) -> String {
    match error {
        CacheError::InvalidInput(detail) => detail,
        other => panic!("expected an invalid-input refusal, found {other:?}"),
    }
}

fn invalid_record_detail(error: CacheError) -> String {
    match error {
        CacheError::InvalidRecord(detail) => detail,
        other => panic!("expected an invalid-record refusal, found {other:?}"),
    }
}

#[test]
fn retracting_a_source_invalidates_only_the_artifacts_that_recorded_it() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");

    let on_a = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "from-a",
        &[("doc-a", "r1")],
        &[],
    );
    let on_b = record(
        &cache,
        &scope,
        "summarize",
        "i-2",
        "from-b",
        &[("doc-b", "r1")],
        &[],
    );
    let on_both = record(
        &cache,
        &scope,
        "join",
        "i-3",
        "from-both",
        &[("doc-a", "r1"), ("doc-b", "r1")],
        &[("extractor", "v1")],
    );
    let held = dependencies(&[("doc-a", "r1"), ("doc-b", "r1")], &[("extractor", "v1")]);
    assert!(
        is_fresh(&cache, &scope, &on_a, &held)
            && is_fresh(&cache, &scope, &on_b, &held)
            && is_fresh(&cache, &scope, &on_both, &held)
    );

    let report = cache
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    let mut invalidated = report.invalidated;
    invalidated.sort();
    assert_eq!(
        invalidated,
        sorted(vec![on_a.run_id.clone(), on_both.run_id.clone()])
    );
    assert_eq!(report.preserved_current, vec![on_b.run_id.clone()]);
    assert!(report.already_settled.is_empty());

    // Affected artifacts are never served fresh again; unrelated work stays
    // reusable at the very same view.
    assert!(matches!(
        cache.lookup(&scope, &on_a.run_id, &held).unwrap(),
        LookupOutcome::Invalidated(_)
    ));
    assert!(matches!(
        cache.lookup(&scope, &on_both.run_id, &held).unwrap(),
        LookupOutcome::Invalidated(_)
    ));
    assert!(is_fresh(&cache, &scope, &on_b, &held));

    // Historical receipts survive selective invalidation with their recorded
    // output and cause intact. The pass recomputed and amended nothing.
    for (artifact, expected) in [(&on_a, "from-a"), (&on_both, "from-both")] {
        let ReplayOutcome::Invalidated {
            cause,
            receipt: historical,
            ..
        } = cache.replay(&scope, &artifact.run_id).unwrap()
        else {
            panic!("an invalidated run must replay as invalidated history");
        };
        assert_eq!(answer(&historical), expected);
        assert!(
            historical.verify_hash(),
            "a replayed receipt keeps its integrity"
        );
        assert_eq!(
            cause,
            InvalidationCause::SourceRetracted {
                source: source("doc-a"),
                revision: revision("r1"),
            }
        );
    }

    // A duplicate pass converges on recorded history and changes nothing.
    let repeat = cache
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    assert!(repeat.invalidated.is_empty());
    let mut settled = repeat.already_settled;
    settled.sort();
    assert_eq!(
        settled,
        sorted(vec![on_a.run_id.clone(), on_both.run_id.clone()])
    );
    assert_eq!(repeat.preserved_current, vec![on_b.run_id.clone()]);
    assert_eq!(cache.runs(&scope).unwrap().len(), 3);

    // Retracting an identity no current run recorded settles nothing, and
    // already-settled runs that do not match the retracted identity are not
    // counted in this pass's report at all.
    let unrelated = cache
        .retract_source(&scope, &source("doc-c"), &revision("r9"))
        .unwrap();
    assert!(unrelated.invalidated.is_empty());
    assert!(unrelated.already_settled.is_empty());
    assert_eq!(unrelated.preserved_current, vec![on_b.run_id.clone()]);
    assert!(is_fresh(&cache, &scope, &on_b, &held));
}

#[test]
fn a_changed_dependency_is_stale_on_read_and_mutated_by_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let artifact = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "old-answer",
        &[("doc-a", "r1")],
        &[],
    );

    // The host holds doc-a at another revision, so the recorded answer is
    // not a fresh hit for that view.
    let newer = dependencies(&[("doc-a", "r2")], &[]);
    let LookupOutcome::Stale {
        receipt: recorded,
        freshness,
        ..
    } = cache.lookup(&scope, &artifact.run_id, &newer).unwrap()
    else {
        panic!("a changed source cannot be a fresh hit");
    };
    assert_eq!(answer(&recorded), "old-answer");
    assert_eq!(
        freshness,
        Freshness::Stale(StaleReason::MissingDependencies(vec![(
            "doc-a".into(),
            "r1".into()
        )]))
    );

    // The stale read aged nothing: the artifact is still current, and still
    // fresh for a view that holds the recorded revision.
    assert!(is_fresh(
        &cache,
        &scope,
        &artifact,
        &dependencies(&[("doc-a", "r1")], &[])
    ));

    // A corrected procedure has the same selective effect: only the runs
    // that recorded it are settled.
    let procedure_dependent = record(
        &cache,
        &scope,
        "extract",
        "i-2",
        "entities",
        &[],
        &[("entity-linker", "v1")],
    );
    let unrelated = record(
        &cache,
        &scope,
        "count",
        "i-3",
        "rows",
        &[("doc-a", "r1")],
        &[],
    );
    let report = cache
        .retract_procedure(&scope, "entity-linker", "v1")
        .unwrap();
    assert_eq!(report.invalidated, vec![procedure_dependent.run_id.clone()]);
    assert_eq!(report.preserved_current.len(), 2);
    assert!(report.already_settled.is_empty());
    assert!(is_fresh(
        &cache,
        &scope,
        &unrelated,
        &dependencies(&[("doc-a", "r1")], &[])
    ));
    let ReplayOutcome::Invalidated {
        receipt: historical,
        cause,
        artifact: settled,
    } = cache.replay(&scope, &procedure_dependent.run_id).unwrap()
    else {
        panic!("the corrected run replays as history");
    };
    assert_eq!(answer(&historical), "entities");
    assert_eq!(
        cause,
        InvalidationCause::ProcedureRetracted {
            procedure: "entity-linker".into(),
            version: "v1".into(),
        }
    );
    // The settled record retains the dependencies it was produced from.
    assert_eq!(
        settled.dependencies,
        dependencies(&[], &[("entity-linker", "v1")])
    );
}

fn marker_paths(store_root: &Path) -> Vec<std::path::PathBuf> {
    let directory = store_root.join("cache").join("marks");
    let mut paths: Vec<std::path::PathBuf> = match fs::read_dir(&directory) {
        Ok(entries) => entries
            .map(|entry| entry.expect("readable marker entry").path())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("listing markers: {error}"),
    };
    paths.sort();
    paths
}

#[test]
fn a_marker_denies_freshness_to_publications_that_arrive_after_the_pass() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let obsolete = dependencies(&[("doc-a", "r1")], &[]);

    // Retract before any run exists: the shape of a pass that published its
    // retraction and then lost the process before doing anything else. The
    // walk finds nothing, yet the retraction is already durable.
    let empty = cache
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    assert!(empty.invalidated.is_empty());
    assert!(empty.already_settled.is_empty());
    assert!(empty.preserved_current.is_empty());
    assert_eq!(marker_paths(root).len(), 1);

    // A publication that arrives afterwards is accepted — denying
    // publication is W10 policy, not this store's — but it can never be a
    // fresh hit, even for a caller whose view still holds the retracted
    // revision exactly.
    let late = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "from-retracted",
        &[("doc-a", "r1")],
        &[],
    );
    let LookupOutcome::Invalidated(settled) =
        cache.lookup(&scope, &late.run_id, &obsolete).unwrap()
    else {
        panic!("a retracted exact revision cannot yield a fresh hit");
    };
    assert_eq!(settled.revision, 1, "delivery settled the run once");
    assert!(
        matches!(settled.state, ArtifactState::Invalidated { .. }),
        "no automatic supersession: the delivery records invalidation"
    );
    assert_eq!(
        settled.dependencies, obsolete,
        "the retained identity is what matched"
    );

    // The historical receipt survives, with the invalidation and its
    // attributed cause indicated rather than hidden.
    let ReplayOutcome::Invalidated {
        cause,
        receipt: historical,
        artifact,
    } = cache.replay(&scope, &late.run_id).unwrap()
    else {
        panic!("a retracted answer stays replayable as history");
    };
    assert_eq!(answer(&historical), "from-retracted");
    assert!(historical.verify_hash());
    assert_eq!(artifact.revision, 1);
    assert_eq!(
        cause,
        InvalidationCause::SourceRetracted {
            source: source("doc-a"),
            revision: revision("r1"),
        }
    );

    // A retraction is consumed by nothing: a second publication under the
    // same retracted identity is equally unable to serve a hit.
    let second_late = record(
        &cache,
        &scope,
        "summarize",
        "i-2",
        "also-retracted",
        &[("doc-a", "r1")],
        &[],
    );
    assert!(matches!(
        cache
            .lookup(&scope, &second_late.run_id, &obsolete)
            .unwrap(),
        LookupOutcome::Invalidated(_)
    ));

    // Exact-version scope: another revision of the same source is untouched
    // by this marker, however it is recorded.
    let newer = record(
        &cache,
        &scope,
        "count",
        "i-3",
        "current",
        &[("doc-a", "r2")],
        &[],
    );
    assert!(is_fresh(
        &cache,
        &scope,
        &newer,
        &dependencies(&[("doc-a", "r2")], &[])
    ));
    // Same operation identity at an unretracted revision, for the successor
    // checks below.
    let current_rank = record(
        &cache,
        &scope,
        "rank",
        "i-5",
        "still-valid",
        &[("doc-a", "r2")],
        &[],
    );

    // Repeating the retraction converges on the one marker and adds no
    // index state, and the already-delivered runs report as settled.
    let repeat = cache
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    assert_eq!(marker_paths(root).len(), 1, "markers are monotone");
    assert!(repeat.invalidated.is_empty());
    assert_eq!(
        sorted(repeat.already_settled),
        sorted(vec![late.run_id.clone(), second_late.run_id.clone()])
    );
    assert_eq!(
        sorted(repeat.preserved_current),
        sorted(vec![newer.run_id.clone(), current_rank.run_id.clone()])
    );

    // No edge is created for a retracted run, in either direction: it is
    // settled history, and a settled run cannot be booked as a successor.
    assert!(matches!(
        cache.supersede(&scope, &late.run_id, &current_rank.run_id),
        Err(CacheError::Conflict(_))
    ));
    let blocked = conflict_detail(
        cache
            .supersede(&scope, &current_rank.run_id, &late.run_id)
            .unwrap_err(),
    );
    assert!(
        blocked.contains("must still be current"),
        "a retracted run cannot be booked as a successor: {blocked}"
    );

    // The procedure namespace behaves the same way, and one marker file is
    // published per distinct identity.
    cache.retract_procedure(&scope, "extractor", "v1").unwrap();
    let procedure_run = record(
        &cache,
        &scope,
        "extract",
        "i-4",
        "entities",
        &[],
        &[("extractor", "v1")],
    );
    let ReplayOutcome::Invalidated { cause, .. } =
        cache.replay(&scope, &procedure_run.run_id).unwrap()
    else {
        panic!("a retracted procedure version cannot serve a fresh answer");
    };
    assert_eq!(
        answer_from_replay(&cache, &scope, &procedure_run),
        "entities"
    );
    assert_eq!(
        cause,
        InvalidationCause::ProcedureRetracted {
            procedure: "extractor".into(),
            version: "v1".into(),
        }
    );
    assert_eq!(
        marker_paths(root).len(),
        2,
        "one marker per distinct identity"
    );
}

fn answer_from_replay(
    cache: &FileDependencyCache,
    scope: &ScopeId,
    artifact: &ArtifactRecord,
) -> String {
    match cache.replay(scope, &artifact.run_id).unwrap() {
        ReplayOutcome::Current { receipt, .. }
        | ReplayOutcome::Superseded { receipt, .. }
        | ReplayOutcome::Invalidated { receipt, .. } => answer(&receipt),
    }
}

#[test]
fn a_contended_pass_publishes_its_marker_before_reporting_busy() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let obsolete = dependencies(&[("doc-a", "r1")], &[]);
    let before = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "older-answer",
        &[("doc-a", "r1")],
        &[],
    );

    // Hold the run's guard so the pass cannot settle it.
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("cache").join(&before.run_id).join("lock"))
        .unwrap();
    held.try_lock().unwrap();
    assert!(matches!(
        cache.retract_source(&scope, &source("doc-a"), &revision("r1")),
        Err(CacheError::Busy)
    ));
    // The retraction outlived the failed pass.
    assert_eq!(marker_paths(root).len(), 1);

    // While the run is contended, no path serves its retracted answer: the
    // read reports Busy instead of falling back to a fresh hit.
    assert!(matches!(
        cache.lookup(&scope, &before.run_id, &obsolete),
        Err(CacheError::Busy)
    ));
    assert!(matches!(
        cache.replay(&scope, &before.run_id),
        Err(CacheError::Busy)
    ));

    // Publications made during the contended window, which no pass ever
    // visited, are already covered by the marker. Unrelated work stays
    // reusable throughout.
    let during = record(
        &cache,
        &scope,
        "summarize",
        "i-2",
        "during-the-window",
        &[("doc-a", "r1")],
        &[],
    );
    let unrelated = record(
        &cache,
        &scope,
        "count",
        "i-3",
        "other",
        &[("doc-b", "r1")],
        &[],
    );
    assert!(is_fresh(
        &cache,
        &scope,
        &unrelated,
        &dependencies(&[("doc-b", "r1")], &[])
    ));
    assert!(matches!(
        cache.lookup(&scope, &during.run_id, &obsolete).unwrap(),
        LookupOutcome::Invalidated(_)
    ));

    // Once the guard frees, the run the pass could not reach is delivered
    // the same invalidation, with its receipt intact as history.
    drop(held);
    let ReplayOutcome::Invalidated {
        artifact,
        receipt,
        cause,
    } = cache.replay(&scope, &before.run_id).unwrap()
    else {
        panic!("the blocked run replays as invalidated history once settleable");
    };
    assert_eq!(answer(&receipt), "older-answer");
    assert!(receipt.verify_hash());
    assert_eq!(artifact.revision, 1, "one settlement happened");
    assert_eq!(
        cause,
        InvalidationCause::SourceRetracted {
            source: source("doc-a"),
            revision: revision("r1"),
        }
    );
    assert!(matches!(
        cache.lookup(&scope, &before.run_id, &obsolete).unwrap(),
        LookupOutcome::Invalidated(_)
    ));

    // The retried pass now sees both runs it missed as settled history, and
    // still leaves the unrelated run current.
    let report = cache
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    assert!(report.invalidated.is_empty());
    assert_eq!(
        sorted(report.already_settled),
        sorted(vec![before.run_id.clone(), during.run_id.clone()])
    );
    assert_eq!(report.preserved_current, vec![unrelated.run_id.clone()]);
    assert_eq!(marker_paths(root).len(), 1);
}

#[test]
fn markers_are_exact_to_scope_source_and_procedure_identity() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let mine = scope("tenant-a");
    let theirs = scope("tenant-b");

    cache
        .retract_source(&mine, &source("doc-a"), &revision("r1"))
        .unwrap();

    // Scope isolation: the same typed identity in another session is not
    // retracted by this marker, and its runs stay reusable.
    let other_session = record(
        &cache,
        &theirs,
        "rank",
        "i-1",
        "their-answer",
        &[("doc-a", "r1")],
        &[],
    );
    assert!(is_fresh(
        &cache,
        &theirs,
        &other_session,
        &dependencies(&[("doc-a", "r1")], &[])
    ));
    assert_eq!(
        answer_from_replay(&cache, &theirs, &other_session),
        "their-answer"
    );
    assert_eq!(marker_paths(root).len(), 1, "one marker, one scope");

    // Identity isolation within the retracted scope.
    let same_source_other_revision = record(
        &cache,
        &mine,
        "rank",
        "i-1",
        "newer",
        &[("doc-a", "r2")],
        &[],
    );
    let other_source = record(
        &cache,
        &mine,
        "summarize",
        "i-2",
        "other",
        &[("doc-b", "r1")],
        &[],
    );
    let unaffected = record(
        &cache,
        &mine,
        "join",
        "i-3",
        "both-docs",
        &[("doc-b", "r1"), ("doc-c", "r1")],
        &[("extractor", "v1")],
    );
    for artifact in [&same_source_other_revision, &other_source, &unaffected] {
        assert!(matches!(
            cache
                .lookup(&mine, &artifact.run_id, &artifact.dependencies)
                .unwrap(),
            LookupOutcome::Fresh { .. }
        ));
    }

    // Typed namespaces are distinct: a procedure marker does not reach a
    // source identity spelled with the same text, and vice versa.
    let neutral = scope("tenant-c");
    cache.retract_procedure(&neutral, "doc-a", "r1").unwrap();
    let source_shaped = record(
        &cache,
        &neutral,
        "rank",
        "i-1",
        "source-shaped",
        &[("doc-a", "r1")],
        &[],
    );
    assert!(is_fresh(
        &cache,
        &neutral,
        &source_shaped,
        &source_shaped.dependencies
    ));
    let procedure_shaped = record(
        &cache,
        &neutral,
        "summarize",
        "i-2",
        "procedure-shaped",
        &[],
        &[("doc-a", "r1")],
    );
    assert!(matches!(
        cache
            .lookup(
                &neutral,
                &procedure_shaped.run_id,
                &procedure_shaped.dependencies
            )
            .unwrap(),
        LookupOutcome::Invalidated(_)
    ));
}

#[test]
fn a_damaged_marker_is_refused_rather_than_treated_as_absent() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-d");
    cache
        .retract_source(&scope, &source("doc-z"), &revision("r9"))
        .unwrap();
    let awaiting = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "awaiting-verdict",
        &[("doc-z", "r9")],
        &[],
    );
    let markers = marker_paths(root);
    assert_eq!(markers.len(), 1);
    let damaged = markers[0].clone();

    // An unverifiable marker is damage, not evidence of absence: the
    // retracted answer cannot be silently restored to freshness.
    fs::write(&damaged, b"{ not-a-marker").unwrap();
    assert!(matches!(
        cache.lookup(&scope, &awaiting.run_id, &awaiting.dependencies),
        Err(CacheError::InvalidRecord(_))
    ));
    assert!(matches!(
        cache.replay(&scope, &awaiting.run_id),
        Err(CacheError::InvalidRecord(_))
    ));

    // Restoring the marker resumes the denial; the run was never served
    // fresh while its retraction was unreadable.
    fs::remove_file(&damaged).unwrap();
    cache
        .retract_source(&scope, &source("doc-z"), &revision("r9"))
        .unwrap();
    assert!(matches!(
        cache
            .lookup(&scope, &awaiting.run_id, &awaiting.dependencies)
            .unwrap(),
        LookupOutcome::Invalidated(_)
    ));
}

#[test]
fn distinct_invocations_keep_repeated_work_distinct_and_retries_converge() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let op = operation("rank", "m1");
    let deps = dependencies(&[("doc-a", "r1")], &[]);
    // Two actual successful executions whose receipts are byte-identical.
    let producing = receipt(&op, "same-answer");

    let first = cache
        .record_execution(&scope, &op, &invocation("i-1"), &deps, &producing)
        .unwrap();
    let second = cache
        .record_execution(&scope, &op, &invocation("i-2"), &deps, &producing)
        .unwrap();
    assert_ne!(
        first.run_id, second.run_id,
        "true repeated work must not converge on one run"
    );
    assert_eq!(first.cache_key, second.cache_key);
    assert_eq!(first.invocation, invocation("i-1"));
    assert_eq!(second.invocation, invocation("i-2"));
    assert_eq!(first.receipt_hash, second.receipt_hash);
    assert_eq!(first.receipt_object, second.receipt_object);
    assert_eq!(cache.runs(&scope).unwrap().len(), 2);

    // A transport or storage retry of one invocation converges onto the
    // same record, changing nothing.
    let retry = cache
        .record_execution(&scope, &op, &invocation("i-1"), &deps, &producing)
        .unwrap();
    assert_eq!(retry, first);
    assert_eq!(cache.runs(&scope).unwrap().len(), 2);

    // Different content under an already-recorded invocation is refused:
    // one invocation never yields two divergent answers.
    assert!(matches!(
        cache.record_execution(
            &scope,
            &op,
            &invocation("i-1"),
            &deps,
            &receipt(&op, "other-answer"),
        ),
        Err(CacheError::Conflict(_))
    ));
    assert!(matches!(
        cache.record_execution(
            &scope,
            &op,
            &invocation("i-1"),
            &dependencies(&[("doc-a", "r2")], &[]),
            &producing,
        ),
        Err(CacheError::Conflict(_))
    ));
    // Neither rejected attempt added listed state.
    assert_eq!(cache.runs(&scope).unwrap().len(), 2);

    // Publication is serialized by the run's guard: a retry of an
    // invocation whose run was already settled returns the settled record
    // rather than republishing a fresh one.
    cache
        .invalidate(&scope, &first.run_id, explicit("host retraction"))
        .unwrap();
    let after_settlement = cache
        .record_execution(&scope, &op, &invocation("i-1"), &deps, &producing)
        .unwrap();
    assert_eq!(after_settlement.run_id, first.run_id);
    assert_eq!(after_settlement.revision, first.revision + 1);
    assert!(matches!(
        after_settlement.state,
        ArtifactState::Invalidated { .. }
    ));
    // The settled answer is unchanged and still replayable as history.
    let ReplayOutcome::Invalidated {
        receipt: historical,
        ..
    } = cache.replay(&scope, &first.run_id).unwrap()
    else {
        panic!("the retry did not resurrect the run");
    };
    assert_eq!(answer(&historical), "same-answer");
    assert_eq!(cache.runs(&scope).unwrap().len(), 2);

    // Loss between receipt-object publication and record publication leaves
    // nothing half-readable, and the retry lands on the same run.
    let path = run_path(root, &second);
    fs::remove_file(path.join("artifact.json")).unwrap();
    assert!(matches!(
        cache.lookup(&scope, &second.run_id, &deps).unwrap(),
        LookupOutcome::Miss
    ));
    assert!(matches!(
        cache.replay(&scope, &second.run_id),
        Err(CacheError::NotFound)
    ));
    let recovered = cache
        .record_execution(&scope, &op, &invocation("i-2"), &deps, &producing)
        .unwrap();
    assert_eq!(recovered, second, "the retry republishes the same record");
    assert_eq!(cache.runs(&scope).unwrap().len(), 2);
}

#[test]
fn replay_recording_and_settlement_remain_distinct_operations() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let op = operation("rank", "m1");
    let deps = dependencies(&[("doc-a", "r1")], &[]);

    // A fresh stochastic inference is recorded as its own execution.
    let first = cache
        .record_execution(
            &scope,
            &op,
            &invocation("i-1"),
            &deps,
            &receipt(&op, "roll-one"),
        )
        .unwrap();
    let second = cache
        .record_execution(
            &scope,
            &op,
            &invocation("i-2"),
            &deps,
            &receipt(&op, "roll-two"),
        )
        .unwrap();
    assert_ne!(first.run_id, second.run_id, "a new inference is new state");

    // Replay returns exactly the recorded output, without re-running,
    // re-aging or rewriting anything.
    let ReplayOutcome::Current {
        receipt: replayed,
        artifact,
    } = cache.replay(&scope, &first.run_id).unwrap()
    else {
        panic!("a current run replays as current");
    };
    assert_eq!(answer(&replayed), "roll-one");
    assert_eq!(artifact.revision, first.revision);
    let ReplayOutcome::Current { receipt: again, .. } =
        cache.replay(&scope, &first.run_id).unwrap()
    else {
        panic!("replay is repeatable");
    };
    assert_eq!(again.receipt_hash, replayed.receipt_hash);

    // A cache hit is a replay of earlier work, never a new execution.
    let hit = ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::Cache,
        None,
        CostEstimate::default(),
        json!({ "answer": "roll-two" }),
    );
    assert!(matches!(
        cache.record_execution(&scope, &op, &invocation("i-3"), &deps, &hit),
        Err(CacheError::Conflict(_))
    ));

    // A receipt that fails its own integrity check is refused, so a tampered
    // answer cannot be booked as recorded work.
    let mut tampered = receipt(&op, "forged");
    tampered.output = json!({ "answer": "rewritten" });
    assert!(!tampered.verify_hash());
    assert!(matches!(
        cache.record_execution(&scope, &op, &invocation("i-3"), &deps, &tampered),
        Err(CacheError::Conflict(_))
    ));

    // A receipt that does not describe the operation is refused too.
    let other = operation("elsewhere", "m1");
    assert!(matches!(
        cache.record_execution(
            &scope,
            &other,
            &invocation("i-4"),
            &deps,
            &receipt(&op, "mis")
        ),
        Err(CacheError::Conflict(_))
    ));

    // Booking a successor keeps the older answer as explicit history.
    let settled = cache
        .supersede(&scope, &first.run_id, &second.run_id)
        .unwrap();
    let ArtifactState::Superseded { by } = &settled.state else {
        panic!("supersession records the successor");
    };
    assert_eq!(by, &second.run_id);
    assert!(matches!(
        cache.lookup(&scope, &first.run_id, &deps).unwrap(),
        LookupOutcome::Superseded(_)
    ));
    let ReplayOutcome::Superseded {
        receipt: historical,
        by,
        ..
    } = cache.replay(&scope, &first.run_id).unwrap()
    else {
        panic!("the superseded answer stays replayable");
    };
    assert_eq!(answer(&historical), "roll-one");
    assert_eq!(by, second.run_id);

    // The two settlement directions stay distinct rather than collapsing
    // into one "not fresh" flag.
    assert!(matches!(
        cache.invalidate(&scope, &first.run_id, explicit("late")),
        Err(CacheError::Conflict(_))
    ));
    let tombstone = cache
        .invalidate(&scope, &second.run_id, explicit("retracted"))
        .unwrap();
    assert!(matches!(
        cache.supersede(&scope, &second.run_id, &unknown_run()),
        Err(CacheError::Conflict(_))
    ));
    // Duplicate invalidation is an idempotent no-op returning the recorded
    // history, whatever cause the repeat supplies.
    let repeated = cache
        .invalidate(&scope, &second.run_id, explicit("again"))
        .unwrap();
    assert_eq!(repeated.revision, tombstone.revision);
    let ReplayOutcome::Invalidated { cause, .. } = cache.replay(&scope, &second.run_id).unwrap()
    else {
        panic!("the tombstone still replays its recorded answer");
    };
    assert_eq!(
        cause,
        explicit("retracted"),
        "a duplicate invalidation did not rewrite the recorded cause"
    );
}

#[test]
fn supersession_edges_cannot_form_cycles() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let deps = dependencies(&[("doc-a", "r1")], &[]);
    let a = record(
        &cache,
        &scope,
        "rank",
        "i-a",
        "answer-a",
        &[("doc-a", "r1")],
        &[],
    );
    let b = record(
        &cache,
        &scope,
        "rank",
        "i-b",
        "answer-b",
        &[("doc-a", "r1")],
        &[],
    );
    let c = record(
        &cache,
        &scope,
        "rank",
        "i-c",
        "answer-c",
        &[("doc-a", "r1")],
        &[],
    );

    // A run cannot supersede itself.
    assert!(matches!(
        cache.supersede(&scope, &a.run_id, &a.run_id),
        Err(CacheError::Conflict(_))
    ));

    // a -> b books while both are current; the reverse edge is then
    // impossible because b — its only possible predecessor target — stands,
    // but a is settled and a settled run can never receive a new edge.
    cache.supersede(&scope, &a.run_id, &b.run_id).unwrap();
    let closed = conflict_detail(cache.supersede(&scope, &b.run_id, &a.run_id).unwrap_err());
    assert!(
        closed.contains("must still be current"),
        "closing the two-run cycle must be refused, got: {closed}"
    );

    // Longer chains book while each target is current ...
    cache.supersede(&scope, &b.run_id, &c.run_id).unwrap();
    // ... and the closing edge c -> a is refused: a is settled history.
    assert!(matches!(
        cache.supersede(&scope, &c.run_id, &a.run_id),
        Err(CacheError::Conflict(_))
    ));
    // c -> b would also close a cycle and is refused: b settled when it
    // booked b -> c.
    assert!(matches!(
        cache.supersede(&scope, &c.run_id, &b.run_id),
        Err(CacheError::Conflict(_))
    ));

    // Every edge survives as direct, verifiable history; none resolved
    // transitively.
    for (source, successor, expected) in [(&a, &b, "answer-a"), (&b, &c, "answer-b")] {
        let ReplayOutcome::Superseded { by, receipt, .. } =
            cache.replay(&scope, &source.run_id).unwrap()
        else {
            panic!("run {} lost its recorded answer", source.run_id);
        };
        assert_eq!(by, successor.run_id);
        assert_eq!(answer(&receipt), expected);
    }
    let lookup = cache.lookup(&scope, &c.run_id, &deps).unwrap();
    assert!(matches!(lookup, LookupOutcome::Fresh { .. }));

    // A duplicate supersession is an idempotent no-op even after the
    // successor itself settled: the recorded edge is the history.
    cache
        .invalidate(&scope, &c.run_id, explicit("retracted"))
        .unwrap();
    let repeat = cache.supersede(&scope, &b.run_id, &c.run_id).unwrap();
    assert_eq!(repeat.revision, 1, "the recorded edge was not rewritten");
    let ReplayOutcome::Superseded { by, .. } = cache.replay(&scope, &b.run_id).unwrap() else {
        panic!("b keeps its recorded successor");
    };
    assert_eq!(by, c.run_id);

    // A successor of a different operation identity cannot be booked.
    let other = record(
        &cache,
        &scope,
        "summarize",
        "i-d",
        "other",
        &[("doc-a", "r1")],
        &[],
    );
    let fresh = record(
        &cache,
        &scope,
        "rank",
        "i-e",
        "answer-e",
        &[("doc-a", "r1")],
        &[],
    );
    let mismatch = conflict_detail(
        cache
            .supersede(&scope, &fresh.run_id, &other.run_id)
            .unwrap_err(),
    );
    assert!(
        mismatch.contains("different operation identity"),
        "a successor of another operation identity is refused: {mismatch}"
    );
    // A missing successor is not-found, not an invented edge.
    assert!(matches!(
        cache.supersede(&scope, &fresh.run_id, &unknown_run()),
        Err(CacheError::NotFound)
    ));
}

#[test]
fn failed_blocked_and_unavailable_outcomes_are_not_cache_reusable() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let op = operation("rank", "m1");
    let deps = dependencies(&[("doc-a", "r1")], &[]);

    // A typed producer failure on the receipt itself, honestly hashed.
    let mut errored = receipt(&op, "never");
    errored.error = Some(BindingError::ProducerFailed {
        operation_id: "rank".into(),
    });
    errored.receipt_hash = errored.computed_hash();
    assert!(errored.verify_hash());
    assert!(matches!(
        cache.record_execution(&scope, &op, &invocation("i-err"), &deps, &errored),
        Err(CacheError::Conflict(_))
    ));

    // Output-shaped non-results, which the binding layer refuses to consume,
    // must not be bookable as cache-reusable work either.
    for (marker, inv) in [
        ("error", "i-out-err"),
        ("blocked", "i-blk"),
        ("budget_refused", "i-bud"),
    ] {
        let failing = ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CheapModel,
            Some("m1".into()),
            CostEstimate::default(),
            json!({ marker: "engine unavailable" }),
        );
        assert!(failing.verify_hash());
        assert!(
            matches!(
                cache.record_execution(&scope, &op, &invocation(inv), &deps, &failing),
                Err(CacheError::Conflict(_))
            ),
            "a {marker}-shaped outcome must never be booked as cache-reusable"
        );
    }

    // None of the refusals added listed state.
    assert!(cache.runs(&scope).unwrap().is_empty());

    // An honest result still records normally through the same path.
    let good = record(
        &cache,
        &scope,
        "rank",
        "i-ok",
        "real",
        &[("doc-a", "r1")],
        &[],
    );
    assert_eq!(cache.runs(&scope).unwrap(), vec![good.run_id.clone()]);
    assert!(is_fresh(
        &cache,
        &scope,
        &good,
        &dependencies(&[("doc-a", "r1")], &[])
    ));
}

#[test]
fn ambiguous_dependency_declarations_are_refused_on_both_sides() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let op = operation("rank", "m1");

    // A recording that holds two revisions of one source is not a valid
    // declaration of what the execution ran against.
    for ambiguous in [
        dependencies(&[("doc-a", "r1"), ("doc-a", "r2")], &[]),
        dependencies(&[], &[("extractor", "v1"), ("extractor", "v2")]),
    ] {
        let refusal = cache.record_execution(
            &scope,
            &op,
            &invocation("i-1"),
            &ambiguous,
            &receipt(&op, "x"),
        );
        let detail = invalid_input_detail(refusal.unwrap_err());
        assert!(
            detail.contains("multiple versions"),
            "an ambiguous stored declaration must be refused, got: {detail}"
        );
    }
    assert!(cache.runs(&scope).unwrap().is_empty());

    let artifact = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "answer",
        &[("doc-a", "r1")],
        &[("extractor", "v1")],
    );

    // A view declaring two versions for one id cannot make any artifact
    // fresh — including fresh "against both". The typed refusal names the
    // ambiguous ids rather than picking a version.
    let ambiguous_view = dependencies(&[("doc-a", "r1"), ("doc-a", "r2")], &[]);
    let error = cache
        .lookup(&scope, &artifact.run_id, &ambiguous_view)
        .unwrap_err();
    let detail = invalid_input_detail(error);
    assert!(
        detail.contains("doc-a"),
        "the typed refusal names the ambiguous id, got: {detail}"
    );
    let ambiguous_procedure = dependencies(&[], &[("extractor", "v1"), ("extractor", "v2")]);
    let detail = invalid_input_detail(
        cache
            .lookup(&scope, &artifact.run_id, &ambiguous_procedure)
            .unwrap_err(),
    );
    assert!(
        detail.contains("extractor"),
        "a procedure ambiguity is named too, got: {detail}"
    );

    // The refusal is an input problem before any storage read: it applies
    // to an unknown run id too, and a valid view over the recorded identity
    // is still fresh while another revision is still stale.
    assert!(matches!(
        cache.lookup(&scope, &unknown_run(), &ambiguous_view),
        Err(CacheError::InvalidInput(_))
    ));
    assert!(matches!(
        cache
            .lookup(
                &scope,
                &artifact.run_id,
                &dependencies(&[("doc-a", "r2")], &[])
            )
            .unwrap(),
        LookupOutcome::Stale { .. }
    ));
    assert!(is_fresh(
        &cache,
        &scope,
        &artifact,
        &dependencies(&[("doc-a", "r1")], &[("extractor", "v1")])
    ));
}

#[test]
fn immutable_metadata_survives_settlement_and_refuses_copied_or_edited_records() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let deps = dependencies(&[("doc-a", "r1")], &[("extractor", "v1")]);
    let op = operation("rank", "m1");
    let producing = receipt(&op, "answer");
    let artifact = cache
        .record_execution(&scope, &op, &invocation("i-1"), &deps, &producing)
        .unwrap();
    let sibling = record(
        &cache,
        &scope,
        "summarize",
        "i-2",
        "other",
        &[("doc-b", "r1")],
        &[],
    );

    // The persisted metadata is the full immutable identity.
    let before = record_json(root, &artifact);
    let metadata = before["metadata"].clone();
    assert_eq!(metadata["invocation"], "i-1");
    assert_eq!(metadata["operation_id"], "rank");
    assert_eq!(metadata["scope"], "tenant-a");
    assert_eq!(metadata["receipt_hash"], producing.receipt_hash);
    assert_eq!(
        metadata["dependencies"],
        serde_json::to_value(&deps).unwrap()
    );
    assert_eq!(artifact.receipt_hash, producing.receipt_hash);
    assert_eq!(artifact.dependencies, deps);
    assert_eq!(artifact.invocation, invocation("i-1"));

    // Settlement advances revision and state only; the metadata persists
    // verbatim, and the whole-record digest is recomputed so the settlement
    // itself is integrity-bound.
    cache
        .invalidate(&scope, &artifact.run_id, explicit("host retraction"))
        .unwrap();
    let after = record_json(root, &artifact);
    assert_eq!(
        after["metadata"], metadata,
        "settled metadata must persist verbatim"
    );
    assert_eq!(after["revision"], 1);
    assert_ne!(after["record_hash"], before["record_hash"]);
    let ReplayOutcome::Invalidated {
        artifact: settled,
        receipt: historical,
        ..
    } = cache.replay(&scope, &artifact.run_id).unwrap()
    else {
        panic!("the invalidated run replays as history");
    };
    assert_eq!(
        settled.dependencies, deps,
        "dependencies are retained across settlement"
    );
    assert_eq!(settled.invocation, invocation("i-1"));
    assert_eq!(settled.receipt_hash, producing.receipt_hash);
    assert_eq!(settled.receipt_object, artifact.receipt_object);
    assert_eq!(settled.cache_key, artifact.cache_key);
    assert_eq!(settled.operation_id, artifact.operation_id);
    assert_eq!(answer(&historical), "answer");

    // A record copied from another run — even a perfectly self-consistent
    // one — is refused on every read path: lookup, replay, settlement,
    // supersession, maintenance and listing. Its metadata address does not
    // match the directory it now sits in.
    let donor = run_path(root, &artifact).join("artifact.json");
    let victim = run_path(root, &sibling);
    let pristine_sibling = fs::read(victim.join("artifact.json")).unwrap();
    fs::copy(&donor, victim.join("artifact.json")).unwrap();
    let copied = invalid_record_detail(cache.lookup(&scope, &sibling.run_id, &deps).unwrap_err());
    assert!(
        copied.contains("run address"),
        "a copied record is refused by address binding, got: {copied}"
    );
    assert!(matches!(
        cache.replay(&scope, &sibling.run_id),
        Err(CacheError::InvalidRecord(_))
    ));
    assert!(matches!(
        cache.invalidate(&scope, &sibling.run_id, explicit("note")),
        Err(CacheError::InvalidRecord(_))
    ));
    assert!(matches!(
        cache.supersede(&scope, &sibling.run_id, &artifact.run_id),
        Err(CacheError::InvalidRecord(_))
    ));
    assert!(
        matches!(
            cache.retract_source(&scope, &source("doc-none"), &revision("r0")),
            Err(CacheError::InvalidRecord(_))
        ),
        "a pass aborts on damaged even for an identity no run recorded"
    );
    assert!(matches!(
        cache.runs(&scope),
        Err(CacheError::InvalidRecord(_))
    ));
    // The donor run is untouched and still serves its own history.
    assert!(matches!(
        cache.replay(&scope, &artifact.run_id),
        Ok(ReplayOutcome::Invalidated { .. })
    ));
    fs::write(victim.join("artifact.json"), &pristine_sibling).unwrap();
    assert!(is_fresh(
        &cache,
        &scope,
        &sibling,
        &dependencies(&[("doc-b", "r1")], &[])
    ));

    // An edited record — one field changed with the digest left as-is —
    // fails the whole-record check instead of being served.
    let pristine_donor = fs::read(&donor).unwrap();
    let text = String::from_utf8(pristine_donor.clone()).unwrap();
    let edited = text.replace("\"invocation\":\"i-1\"", "\"invocation\":\"i-9\"");
    assert_ne!(edited, text);
    fs::write(&donor, edited.as_bytes()).unwrap();
    let refusal = invalid_record_detail(cache.lookup(&scope, &artifact.run_id, &deps).unwrap_err());
    assert!(
        refusal.contains("integrity digest"),
        "an edited field fails the whole-record digest: {refusal}"
    );
    fs::write(&donor, &pristine_donor).unwrap();
    assert!(matches!(
        cache.replay(&scope, &artifact.run_id),
        Ok(ReplayOutcome::Invalidated { .. })
    ));
}

#[test]
fn direct_invalidation_cannot_attribute_an_unrecorded_retraction() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let artifact = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "answer",
        &[("doc-a", "r1")],
        &[("extractor", "v1")],
    );

    // A tombstone must not claim it was invalidated by a dependency the
    // artifact never recorded.
    let refusal = conflict_detail(
        cache
            .invalidate(
                &scope,
                &artifact.run_id,
                InvalidationCause::SourceRetracted {
                    source: source("doc-b"),
                    revision: revision("r1"),
                },
            )
            .unwrap_err(),
    );
    assert!(
        refusal.contains("did not record"),
        "misattributed source retraction is refused: {refusal}"
    );
    assert!(matches!(
        cache.invalidate(
            &scope,
            &artifact.run_id,
            InvalidationCause::SourceRetracted {
                source: source("doc-a"),
                revision: revision("r2"),
            },
        ),
        Err(CacheError::Conflict(_))
    ));
    assert!(matches!(
        cache.invalidate(
            &scope,
            &artifact.run_id,
            InvalidationCause::ProcedureRetracted {
                procedure: "entity-linker".into(),
                version: "v1".into(),
            },
        ),
        Err(CacheError::Conflict(_))
    ));
    // The refusals settled nothing.
    assert!(is_fresh(
        &cache,
        &scope,
        &artifact,
        &dependencies(&[("doc-a", "r1")], &[("extractor", "v1")])
    ));

    // Attributed causes settle normally; an explicit host note carries no
    // dependency claim and is always admissible.
    cache
        .invalidate(
            &scope,
            &artifact.run_id,
            InvalidationCause::SourceRetracted {
                source: source("doc-a"),
                revision: revision("r1"),
            },
        )
        .unwrap();
    let other = record(
        &cache,
        &scope,
        "summarize",
        "i-2",
        "x",
        &[("doc-b", "r1")],
        &[],
    );
    cache
        .invalidate(&scope, &other.run_id, explicit("host retraction"))
        .unwrap();
    let ReplayOutcome::Invalidated { cause, .. } = cache.replay(&scope, &other.run_id).unwrap()
    else {
        panic!("the noted tombstone replays as history");
    };
    assert_eq!(cause, explicit("host retraction"));
}

#[test]
fn settling_is_contended_under_a_holder_and_converges_across_threads() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("cache");
    let cache = FileDependencyCache::open(&root).unwrap();
    let scope = scope("tenant-a");
    let view = dependencies(&[("doc-a", "r1")], &[]);
    let artifact = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "answer",
        &[("doc-a", "r1")],
        &[],
    );

    // Another holder advancing the run is reported as busy, not damage, and
    // a read that needs no guard still serves the recorded answer.
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(&artifact.run_id).join("lock"))
        .unwrap();
    held.try_lock().unwrap();
    assert!(is_fresh(&cache, &scope, &artifact, &view));
    assert!(matches!(
        cache.invalidate(&scope, &artifact.run_id, explicit("while busy")),
        Err(CacheError::Busy)
    ));
    assert!(matches!(
        cache.retract_source(&scope, &source("doc-a"), &revision("r1")),
        Err(CacheError::Busy)
    ));
    // The failed pass published its marker before the walk reached the
    // contended run, so the retraction now outranks any view the caller
    // supplies.
    assert_eq!(marker_paths(directory.path()).len(), 1);
    assert!(matches!(
        cache.record_execution(
            &scope,
            &operation("rank", "m1"),
            &invocation("i-1"),
            &view,
            &receipt(&operation("rank", "m1"), "answer")
        ),
        Err(CacheError::Busy)
    ));
    // While the run stays contended, a retracted answer is refused as busy
    // rather than degraded into a fresh hit.
    assert!(matches!(
        cache.lookup(&scope, &artifact.run_id, &view),
        Err(CacheError::Busy)
    ));
    assert!(matches!(
        cache.replay(&scope, &artifact.run_id),
        Err(CacheError::Busy)
    ));
    drop(held);

    // Concurrent settlers of one matching run: every one that gets through
    // reports the same settled history, the revision advances exactly once,
    // and any remaining contenders see busy rather than corrupting state.
    let shared = Arc::new(cache);
    let run_id = artifact.run_id.clone();
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let cache = Arc::clone(&shared);
        let scope = scope.clone();
        let run_id = run_id.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            cache.invalidate(&scope, &run_id, explicit("contended"))
        }));
    }
    let mut settled_revisions = Vec::new();
    let mut busy = 0;
    for handle in handles {
        match handle.join().unwrap() {
            Ok(artifact) => settled_revisions.push(artifact.revision),
            Err(CacheError::Busy) => busy += 1,
            Err(other) => panic!("unexpected settling failure: {other:?}"),
        }
    }
    assert!(
        !settled_revisions.is_empty(),
        "one settler advanced the run"
    );
    assert_eq!(
        settled_revisions,
        vec![1; settled_revisions.len()],
        "duplicate settling is idempotent and advances the revision once"
    );
    assert_eq!(settled_revisions.len() + busy, 4);

    let settled = shared
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    assert!(settled.invalidated.is_empty());
    assert_eq!(settled.already_settled, vec![run_id.clone()]);
    let ReplayOutcome::Invalidated {
        receipt: historical,
        artifact,
        ..
    } = shared.replay(&scope, &run_id).unwrap()
    else {
        panic!("the contended run keeps its recorded answer as history");
    };
    assert_eq!(answer(&historical), "answer");
    assert_eq!(artifact.revision, 1, "exactly one advancement happened");
}

#[test]
fn opposing_supersessions_of_one_pair_neither_deadlock_nor_cycle_both() {
    let directory = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(directory.path().join("cache")).unwrap();
    let scope = scope("tenant-a");
    let a = record(
        &cache,
        &scope,
        "rank",
        "i-a",
        "answer-a",
        &[("doc-a", "r1")],
        &[],
    );
    let b = record(
        &cache,
        &scope,
        "rank",
        "i-b",
        "answer-b",
        &[("doc-a", "r1")],
        &[],
    );

    // Two threads book opposite edges of the same pair at the same moment.
    // Locks are taken in sorted path order, so this cannot deadlock: one
    // edge books, the other converges on a typed refusal or sees busy.
    let shared = Arc::new(cache);
    let barrier = Arc::new(Barrier::new(2));
    let first = {
        let cache = Arc::clone(&shared);
        let scope = scope.clone();
        let (a, b) = (a.run_id.clone(), b.run_id.clone());
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            barrier.wait();
            cache.supersede(&scope, &a, &b)
        })
    };
    let second = {
        let cache = Arc::clone(&shared);
        let scope = scope.clone();
        let (a, b) = (a.run_id.clone(), b.run_id.clone());
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            barrier.wait();
            cache.supersede(&scope, &b, &a)
        })
    };
    let first = first.join().unwrap();
    let second = second.join().unwrap();
    let booked = [&first, &second]
        .iter()
        .filter(|result| result.is_ok())
        .count();
    assert_eq!(booked, 1, "exactly one edge of the pair can book");
    for result in [&first, &second] {
        assert!(matches!(
            result,
            Ok(_) | Err(CacheError::Conflict(_)) | Err(CacheError::Busy)
        ));
    }

    // The durable state holds one edge, never a cycle: the winner's
    // successor stayed current, the loser kept its own recorded answer.
    let (winner, successor) = match (&first, &second) {
        (Ok(winner), _) => (winner, &b),
        (_, Ok(winner)) => (winner, &a),
        _ => panic!("a booked edge was expected"),
    };
    let ArtifactState::Superseded { by } = &winner.state else {
        panic!("the booked result is a supersession");
    };
    assert_eq!(by, &successor.run_id);
    assert!(matches!(
        shared
            .lookup(
                &scope,
                &successor.run_id,
                &dependencies(&[("doc-a", "r1")], &[])
            )
            .unwrap(),
        LookupOutcome::Fresh { .. }
    ));
}

#[test]
fn records_are_scoped_and_damage_is_reported_rather_than_guessed() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("cache");
    let cache = FileDependencyCache::open(&root).unwrap();
    let mine = scope("tenant-a");
    let theirs = scope("tenant-b");
    let artifact = record(
        &cache,
        &mine,
        "rank",
        "i-1",
        "answer",
        &[("doc-a", "r1")],
        &[],
    );

    // Another session's artifact is not readable through this scope, and is
    // not part of this scope's maintenance or listing.
    assert!(matches!(
        cache.lookup(
            &theirs,
            &artifact.run_id,
            &dependencies(&[("doc-a", "r1")], &[])
        ),
        Err(CacheError::ScopeMismatch)
    ));
    assert!(matches!(
        cache.replay(&theirs, &artifact.run_id),
        Err(CacheError::ScopeMismatch)
    ));
    assert!(cache.runs(&theirs).unwrap().is_empty());
    let pass = cache
        .retract_source(&theirs, &source("doc-a"), &revision("r1"))
        .unwrap();
    assert!(
        pass.invalidated.is_empty()
            && pass.already_settled.is_empty()
            && pass.preserved_current.is_empty(),
        "another scope's run is not this scope's maintenance at all"
    );
    assert!(matches!(
        cache.invalidate(&theirs, &artifact.run_id, explicit("note")),
        Err(CacheError::ScopeMismatch)
    ));
    // Recording under the other scope is a different run identity even for
    // one invocation and one receipt.
    let op = operation("rank", "m1");
    let cross = cache
        .record_execution(
            &theirs,
            &op,
            &invocation("i-1"),
            &dependencies(&[("doc-a", "r1")], &[]),
            &receipt(&op, "answer"),
        )
        .unwrap();
    assert_ne!(cross.run_id, artifact.run_id);
    assert_eq!(cache.runs(&theirs).unwrap(), vec![cross.run_id.clone()]);
    assert!(matches!(
        cache.lookup(&mine, &cross.run_id, &DependencyVersions::default()),
        Err(CacheError::ScopeMismatch)
    ));

    // Malformed run ids are rejected before any filesystem access; unknown
    // well-formed run ids are misses or not-found, never damage.
    assert!(matches!(
        cache.invalidate(&mine, "not-a-run-id", explicit("note")),
        Err(CacheError::InvalidHandle)
    ));
    assert!(matches!(
        cache.replay(&mine, &unknown_run()),
        Err(CacheError::NotFound)
    ));
    assert!(matches!(
        cache
            .lookup(&mine, &unknown_run(), &DependencyVersions::default())
            .unwrap(),
        LookupOutcome::Miss
    ));

    let path = root.join(&artifact.run_id);
    let record_bytes = fs::read(path.join("artifact.json")).unwrap();
    let object_path = path.join("objs").join(
        artifact
            .receipt_object
            .as_str()
            .strip_prefix("sha256:")
            .unwrap(),
    );
    let object_bytes = fs::read(&object_path).unwrap();

    // A record that cannot be parsed is damage, not an absent artifact.
    fs::write(path.join("artifact.json"), b"{ not-json").unwrap();
    assert!(matches!(
        cache.lookup(&mine, &artifact.run_id, &DependencyVersions::default()),
        Err(CacheError::InvalidRecord(_))
    ));
    fs::write(path.join("artifact.json"), &record_bytes).unwrap();

    // An unsupported record version is refused instead of reinterpreted.
    let text = String::from_utf8(record_bytes.clone()).unwrap();
    let upgraded = text.replace("\"version\":1", "\"version\":2");
    assert_ne!(upgraded, text);
    fs::write(path.join("artifact.json"), upgraded.as_bytes()).unwrap();
    assert!(matches!(
        cache.lookup(&mine, &artifact.run_id, &DependencyVersions::default()),
        Err(CacheError::InvalidRecord(_))
    ));
    fs::write(path.join("artifact.json"), &record_bytes).unwrap();

    // Bytes at a content address that do not match the address are damage.
    fs::write(&object_path, b"{ \"rewritten\": true }").unwrap();
    assert!(matches!(
        cache.replay(&mine, &artifact.run_id),
        Err(CacheError::InvalidRecord(_))
    ));
    fs::write(&object_path, &object_bytes).unwrap();

    // A verified record that promises an absent object is damage too, not
    // a miss the caller could act on by retrying.
    fs::remove_file(&object_path).unwrap();
    let refusal = invalid_record_detail(cache.replay(&mine, &artifact.run_id).unwrap_err());
    assert!(
        refusal.contains("missing"),
        "a promised absent object is damage, not a miss: {refusal}"
    );
    assert!(matches!(
        cache.lookup(
            &mine,
            &artifact.run_id,
            &dependencies(&[("doc-a", "r1")], &[])
        ),
        Err(CacheError::InvalidRecord(_))
    ));
    fs::write(&object_path, &object_bytes).unwrap();
    assert!(matches!(
        cache.replay(&mine, &artifact.run_id),
        Ok(ReplayOutcome::Current { .. })
    ));

    // Non-run entries in the root are ignored by maintenance and listing.
    fs::create_dir_all(root.join("stray")).unwrap();
    fs::write(root.join("stray").join("artifact.json"), b"{}".as_slice()).unwrap();
    fs::write(root.join("notes.txt"), b"ignored").unwrap();
    assert!(cache.runs(&mine).unwrap().contains(&artifact.run_id));
    assert_eq!(cache.runs(&mine).unwrap().len(), 1);
}

#[test]
fn an_invalidated_answer_is_still_recoverable_after_the_writer_process_dies() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        replay_in_child(Path::new(&root));
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let affected = record(
        &cache,
        &scope,
        "rank",
        "i-1",
        "historical",
        &[("doc-a", "r1")],
        &[],
    );
    let unrelated = record(
        &cache,
        &scope,
        "summarize",
        "i-2",
        "current",
        &[("doc-b", "r1")],
        &[],
    );
    cache
        .retract_source(&scope, &source("doc-a"), &revision("r1"))
        .unwrap();
    fs::write(root.join("affected"), &affected.run_id).unwrap();
    fs::write(root.join("unrelated"), &unrelated.run_id).unwrap();

    invoke_child(root);

    // The child read the same durable directory in a separate process and
    // reported what it recovered.
    assert_eq!(
        fs::read_to_string(root.join("child-affected")).unwrap(),
        "historical"
    );
    assert_eq!(
        fs::read_to_string(root.join("child-affected-state")).unwrap(),
        "invalidated"
    );
    assert_eq!(
        fs::read_to_string(root.join("child-affected-invocation")).unwrap(),
        "i-1"
    );
    assert_eq!(
        fs::read_to_string(root.join("child-unrelated")).unwrap(),
        "current"
    );
    assert_eq!(
        fs::read_to_string(root.join("child-unrelated-state")).unwrap(),
        "fresh"
    );
    assert_eq!(fs::read_to_string(root.join("child-runs")).unwrap(), "2");
}

fn invoke_child(root: &Path) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "an_invalidated_answer_is_still_recoverable_after_the_writer_process_dies",
        ])
        .env(CHILD_ROOT, root)
        .spawn()
        .unwrap();
    let status = child.wait_timeout(Duration::from_secs(60)).unwrap();
    if status.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert_eq!(status.map(|status| status.code()), Some(Some(0)));
}

/// A second OS process, with no in-memory state inherited from the writer,
/// recovers the invalidated receipt and the still-usable unrelated one.
fn replay_in_child(root: &Path) {
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let affected = fs::read_to_string(root.join("affected")).unwrap();
    let unrelated = fs::read_to_string(root.join("unrelated")).unwrap();

    let ReplayOutcome::Invalidated {
        artifact, receipt, ..
    } = cache.replay(&scope, &affected).unwrap()
    else {
        panic!("the child must recover the invalidated run as history");
    };
    assert_eq!(answer(&receipt), "historical");
    assert!(receipt.verify_hash());
    assert!(matches!(artifact.state, ArtifactState::Invalidated { .. }));
    assert_eq!(artifact.invocation, invocation("i-1"));
    assert_eq!(
        artifact.dependencies,
        dependencies(&[("doc-a", "r1")], &[]),
        "immutable metadata survives the process boundary"
    );
    fs::write(root.join("child-affected"), answer(&receipt)).unwrap();
    fs::write(root.join("child-affected-state"), "invalidated").unwrap();
    fs::write(root.join("child-affected-invocation"), "i-1").unwrap();

    let held = dependencies(&[("doc-b", "r1")], &[]);
    let LookupOutcome::Fresh { receipt, .. } = cache.lookup(&scope, &unrelated, &held).unwrap()
    else {
        panic!("unrelated work must survive another scope's retraction");
    };
    fs::write(root.join("child-unrelated"), answer(&receipt)).unwrap();
    fs::write(root.join("child-unrelated-state"), "fresh").unwrap();
    fs::write(
        root.join("child-runs"),
        cache.runs(&scope).unwrap().len().to_string(),
    )
    .unwrap();
}

#[test]
fn a_fresh_scoped_exact_artifact_is_reused_by_the_frontend_on_the_next_turn() {
    use compute_offload::contracts::EvidenceClass;
    use compute_offload::executors::{ExecutionContext, ExecutorRegistry};
    use compute_offload::frontend::{CapabilityIndex, Frontend, Offload, Runtime, TaskState};
    use compute_offload::{OperationPlanner, PlannerConfig};

    let temp = tempfile::tempdir().unwrap();
    let cache = FileDependencyCache::open(temp.path()).unwrap();
    let scope = scope("frontend");
    let inputs = dependencies(&[("records", "v1")], &[]);
    let operation = Operation {
        input_key: json!({"left": ["a", "b"], "right": ["b", "c"]}),
        ..Operation::new("turn-one", OperationKind::SetIntersection)
    };
    let registry = ExecutorRegistry::default();
    let original = registry
        .execute(&operation, &ExecutionContext::default())
        .unwrap();
    let recorded = cache
        .record_execution(
            &scope,
            &operation,
            &invocation("first-turn"),
            &inputs,
            &original,
        )
        .unwrap();

    let second = Operation {
        operation_id: "turn-two".into(),
        ..operation
    };
    let mut planner = OperationPlanner::new(PlannerConfig::default());
    let hit = cache
        .lookup_exact_computation(&scope, &recorded.run_id, &inputs, &second, 0)
        .unwrap()
        .expect("same operation and current inputs");
    assert_eq!(
        hit.source_receipt.as_deref(),
        Some(original.receipt_hash.as_str())
    );
    planner.cache.insert_entry(hit);
    let runtime = Runtime {
        registry: &registry,
        planner: &planner,
        snapshot: None,
    };
    let frontend = Frontend::new(CapabilityIndex::builtin(&registry));
    let task = TaskState::new("next-turn", "Use the stable overlap.")
        .with_structured("operations", json!([second]));
    let Offload::Executed { outcomes, .. } = frontend.offload(&task, &runtime).unwrap() else {
        panic!("expected the resumed conversation to get its exact evidence");
    };
    assert_eq!(outcomes[0].run.receipts[0].executor, ExecutorKind::Cache);
    assert_eq!(
        outcomes[0].evidence[0].classes,
        [EvidenceClass::ExactComputation]
    );
    assert_eq!(outcomes[0].evidence[0].value["intersection"], json!(["b"]));

    let stale = dependencies(&[("records", "v2")], &[]);
    assert!(cache
        .lookup_exact_computation(&scope, &recorded.run_id, &stale, &second, 0)
        .unwrap()
        .is_none());
    let changed = Operation {
        input_key: json!({"left": ["a"], "right": ["b"]}),
        ..second
    };
    assert!(cache
        .lookup_exact_computation(&scope, &recorded.run_id, &inputs, &changed, 0)
        .unwrap()
        .is_none());
}
