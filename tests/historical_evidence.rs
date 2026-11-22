//! CO-INC-05 interoperability acceptance: historical evidence outlives the
//! live state that replaced it.
//!
//! Two stores the crate already ships, joined only through their public
//! surfaces. `FileCorpus` keeps immutable, content-addressed source revisions
//! inside host-issued snapshots and turns one authorized read into a portable
//! [`SourceCitation`] that a later grant can reopen. `FileDependencyCache`
//! records the receipt of an execution together with the exact source
//! revisions it declared, then settles that run out of the current view by an
//! explicit scoped retraction or a supersession.
//!
//! What this proves: once live state has moved to a newer revision, the old
//! answer and the original source bytes it was materialized from are both
//! still recoverable — in a second OS process that inherited nothing — and
//! each recovery binds the other: the revision identity the cache recorded is
//! the digest of the bytes the corpus hands back, and the answer recomputed
//! from those bytes is exactly the recorded answer. Neither store serves the
//! old result as fresh, and the live snapshot refuses the historical bytes
//! instead of substituting them.
//!
//! What this deliberately does not prove: storage compaction or eviction.
//! Nothing here deletes a run, a retraction marker, an object or a snapshot —
//! `cache` ships no compaction path and `FileCorpus` retains old objects by
//! design — so the mechanism under test is live replacement plus historical
//! replay, which is the half of CO-INC-05 the existing stores can honestly
//! accept today.

use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use compute_offload::cache::{
    ArtifactRecord, ArtifactState, DependencyVersions, FileDependencyCache, Freshness,
    InvalidationCause, LookupOutcome, ReplayOutcome, StaleReason,
};
use compute_offload::contracts::{
    InvocationId, RevisionId, RunId, SchemaId, ScopeId, SourceId, SourceRef,
};
use compute_offload::corpus::{
    CorpusAccess, CorpusError, CorpusLimits, FileCorpus, MetadataQuery, PublishSource,
    Representation, SourceCitation,
};
use compute_offload::executors::ExecutionReceipt;
use compute_offload::{CostEstimate, ExecutorKind, Operation, OperationKind};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wait_timeout::ChildExt;

const CHILD_ROOT: &str = "OFFLOAD_HISTORICAL_EVIDENCE_TEST_ROOT";

/// One source id, held at two revisions in the fixtures below.
const DOC: &str = "doc-a";

/// The exact bytes published before live state moved on. Small on purpose:
/// this fixture is about identity, not volume.
const ORIGINAL: &str = concat!(
    "Region north, quarter 3.\n",
    "SLA target 99.5 percent.\n",
    "Incident 4471 was reopened after the maintenance window closed.\n",
);

/// The exact bytes that replaced [`ORIGINAL`] in the live snapshot.
const REPLACEMENT: &str = concat!(
    "Region north, quarter 3.\n",
    "SLA target 99.9 percent.\n",
    "Incident 4471 was closed.\n",
    "Incident 4480 was closed as a duplicate.\n",
);

/// Bounded grants; the fixture bodies fit the byte allowance with room to
/// spare, so a limit can only ever refuse what this store must refuse.
fn limits() -> CorpusLimits {
    CorpusLimits {
        max_bytes: 4096,
        max_sources: NonZeroUsize::new(4).unwrap(),
    }
}

fn scope(name: &str) -> ScopeId {
    ScopeId::new(name).expect("valid scope")
}

fn run_id() -> RunId {
    RunId::new("run-1").expect("valid run")
}

fn source(id: &str) -> SourceId {
    SourceId::new(id).expect("valid source id")
}

fn revision(id: &str) -> RevisionId {
    RevisionId::new(id).expect("valid revision id")
}

fn invocation(id: &str) -> InvocationId {
    InvocationId::new(id).expect("valid invocation")
}

/// The revision identity `FileCorpus` assigns a body: `sha256:` over the exact
/// bytes, in the form both the corpus and the cache record. Recomputing it in
/// a test is the independent check that a recovered body really is the one a
/// recorded dependency identity names.
fn revision_of(bytes: &[u8]) -> RevisionId {
    RevisionId::new(format!("sha256:{:x}", Sha256::digest(bytes)))
        .expect("a digest is a valid revision identity")
}

/// Publish one raw source body. The returned reference carries the corpus's
/// own content addresses: `revision` for the body, `extraction` for the index
/// that lists its chunks.
fn publish(corpus: &FileCorpus, id: &str, body: &str) -> SourceRef {
    corpus
        .publish_source(
            PublishSource {
                id: source(id),
                schema: SchemaId::new("test.source.v1").unwrap(),
                representation: Representation::Raw,
                extraction_version: revision("extract-v1"),
                segmentation_version: revision("segments-v1"),
                sources: vec![],
            },
            body.as_bytes(),
        )
        .expect("publishing a bounded raw body succeeds")
}

fn grant(corpus: &FileCorpus, snapshot: &RevisionId, run: &RunId, scope: &ScopeId) -> CorpusAccess {
    corpus
        .grant(run.clone(), scope.clone(), snapshot.clone(), limits())
        .expect("the host can grant a snapshot it published")
}

/// Resolve one recorded dependency identity inside one snapshot, using that
/// snapshot's own metadata. The snapshot — not the caller — supplies the
/// extraction index and the whole-source locator a read needs, which is why
/// a cache record's `(source, revision)` pair is not by itself a read.
fn entry_at(
    corpus: &FileCorpus,
    access: &CorpusAccess,
    run: &RunId,
    id: &SourceId,
    wanted: &RevisionId,
) -> Result<SourceRef, CorpusError> {
    let page = corpus.inspect(
        access,
        run,
        access.handle(),
        &MetadataQuery {
            source_id: Some(id.clone()),
            ..MetadataQuery::default()
        },
    )?;
    assert!(
        page.next.is_none(),
        "the fixture's snapshot fits one metadata page"
    );
    let mut matches = page
        .sources
        .iter()
        .filter(|entry| entry.source.revision == *wanted);
    let entry = matches.next().ok_or(CorpusError::UnknownSource)?;
    assert!(
        matches.next().is_none(),
        "this snapshot holds {DOC} at one revision"
    );
    Ok(entry.source.clone())
}

/// The answer, derived from the exact bytes one citation covers rather than
/// labeled by the fixture, so a recovery can be checked by re-deriving it.
fn answer_over(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("fixture bodies are UTF-8");
    let sla = text
        .lines()
        .find_map(|line| line.strip_prefix("SLA target "))
        .expect("every fixture body carries an SLA line")
        .to_owned();
    json!({ "sla": sla, "incidents": text.matches("Incident ").count() })
}

/// One operation identity, fixed across revisions: the interpretation and raw
/// input it covers are what make the two runs the same work, so supersession
/// between them is admissible and the revision difference is only a
/// dependency the record declares.
fn operation() -> Operation {
    Operation {
        input_key: json!({ "document": DOC }),
        interpretation: json!({ "model": "m1", "schema": "s1" }),
        ..Operation::new("report.sla", OperationKind::NeuralSynthesis)
    }
}

fn receipt(operation: &Operation, answer: &Value) -> ExecutionReceipt {
    ExecutionReceipt::finalize_with_model(
        operation,
        ExecutorKind::CheapModel,
        Some("m1".into()),
        CostEstimate {
            quality: 0.6,
            ..CostEstimate::default()
        },
        answer.clone(),
    )
}

fn view(id: &SourceId, revision: &RevisionId) -> DependencyVersions {
    DependencyVersions::new(vec![(id.clone(), revision.clone())], vec![])
}

fn record(
    cache: &FileDependencyCache,
    scope: &ScopeId,
    invocation_id: &str,
    from: &SourceRef,
    answer: &Value,
) -> ArtifactRecord {
    let operation = operation();
    cache
        .record_execution(
            scope,
            &operation,
            &invocation(invocation_id),
            &view(&from.id, &from.revision),
            &receipt(&operation, answer),
        )
        .expect("recording a fresh execution succeeds")
}

/// The one source dependency a recorded run declared, as the durable record
/// retains it. Settlement never rewrites it, so history stays auditable
/// against what actually ran.
fn sole_dependency(artifact: &ArtifactRecord) -> (SourceId, RevisionId) {
    let mut sources = artifact.dependencies.sources().cloned();
    let only = sources
        .next()
        .expect("the recorded run declared a source dependency");
    assert!(
        sources.next().is_none(),
        "the recorded run declared exactly one source"
    );
    only
}

#[test]
fn an_old_answer_and_its_original_source_bytes_recover_in_a_separate_process() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        recover_in_child(Path::new(&root));
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let corpus = FileCorpus::open(root.join("corpus")).unwrap();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let run = run_id();

    // The answer as it was produced: materialized from `doc-a` at its
    // original revision, under a grant on the snapshot that held it.
    let original = publish(&corpus, DOC, ORIGINAL);
    assert_eq!(original.revision, revision_of(ORIGINAL.as_bytes()));
    let old_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&original))
        .unwrap();
    let historical = grant(&corpus, &old_snapshot, &run, &scope);
    let citation = corpus
        .cite(&historical, &run, historical.handle(), &original)
        .unwrap();
    let read = corpus.reopen(&historical, &run, &citation).unwrap();
    assert_eq!(read.bytes, ORIGINAL.as_bytes());
    let recorded_answer = answer_over(&read.bytes);

    let artifact = record(&cache, &scope, "i-old", &original, &recorded_answer);
    assert!(matches!(
        cache
            .lookup(
                &scope,
                &artifact.run_id,
                &view(&original.id, &original.revision)
            )
            .unwrap(),
        LookupOutcome::Fresh { .. }
    ));

    // Live state switches to a newer revision: new bytes, a new snapshot and
    // a new grant. The old run is current in the store, so the first thing a
    // live view learns about it is that it is stale — and reading that ages
    // nothing.
    let replacement = publish(&corpus, DOC, REPLACEMENT);
    let live_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&replacement))
        .unwrap();
    let live = grant(&corpus, &live_snapshot, &run, &scope);
    let live_view = view(&replacement.id, &replacement.revision);
    let LookupOutcome::Stale {
        receipt: still_recorded,
        freshness,
        ..
    } = cache.lookup(&scope, &artifact.run_id, &live_view).unwrap()
    else {
        panic!("a newer revision cannot make the old answer a fresh hit");
    };
    assert_eq!(still_recorded.output, recorded_answer);
    assert_eq!(
        freshness,
        Freshness::Stale(StaleReason::MissingDependencies(vec![(
            DOC.to_owned(),
            original.revision.as_str().to_owned()
        )]))
    );
    assert!(matches!(
        cache
            .lookup(
                &scope,
                &artifact.run_id,
                &view(&original.id, &original.revision)
            )
            .unwrap(),
        LookupOutcome::Fresh { .. }
    ));

    // The host then retracts the exact old revision for this scope, which is
    // what turns the stale answer into durable history rather than a run that
    // merely looks old to one caller.
    let pass = cache
        .retract_source(&scope, &original.id, &original.revision)
        .unwrap();
    assert_eq!(pass.invalidated, vec![artifact.run_id.clone()]);
    assert!(pass.already_settled.is_empty() && pass.preserved_current.is_empty());
    assert!(matches!(
        cache.lookup(&scope, &artifact.run_id, &live_view).unwrap(),
        LookupOutcome::Invalidated(_)
    ));

    // The live view cannot read the historical bytes under any handle it
    // holds, and cannot name them as a dependency it does.
    assert!(matches!(
        corpus.reopen(&live, &run, &citation),
        Err(CorpusError::StaleSnapshot)
    ));
    assert!(matches!(
        corpus.cite(&live, &run, live.handle(), &original),
        Err(CorpusError::UnknownSource)
    ));
    assert!(matches!(
        entry_at(&corpus, &live, &run, &original.id, &original.revision),
        Err(CorpusError::UnknownSource)
    ));

    // Hand the child identifiers only. The bodies, the answer and the
    // historical revision stay unknown to it as fixtures: it recovers the
    // recorded revision from the cache record and the extraction address from
    // the snapshot. The retained snapshot digest is host knowledge, which is
    // exactly what a historical grant needs.
    fs::write(root.join("claim-run"), run.as_str()).unwrap();
    fs::write(root.join("claim-scope"), scope.as_str()).unwrap();
    fs::write(root.join("claim-source"), DOC).unwrap();
    fs::write(root.join("claim-record"), &artifact.run_id).unwrap();
    fs::write(root.join("claim-old-snapshot"), old_snapshot.as_str()).unwrap();
    fs::write(root.join("claim-live-snapshot"), live_snapshot.as_str()).unwrap();
    fs::write(
        root.join("claim-citation"),
        serde_json::to_vec(&citation).unwrap(),
    )
    .unwrap();

    invoke_child(root);

    // A second process, with no in-memory state from this one, reported what
    // it recovered from the same two directories.
    assert_eq!(
        fs::read(root.join("child-source")).unwrap(),
        ORIGINAL.as_bytes()
    );
    assert_eq!(
        fs::read_to_string(root.join("child-revision")).unwrap(),
        original.revision.as_str()
    );
    let recovered = fs::read_to_string(root.join("child-answer")).unwrap();
    assert_eq!(
        recovered,
        fs::read_to_string(root.join("child-derived")).unwrap()
    );
    assert_eq!(recovered, recorded_answer.to_string());
    assert_eq!(
        fs::read_to_string(root.join("child-live-answer")).unwrap(),
        answer_over(REPLACEMENT.as_bytes()).to_string()
    );
    assert_eq!(
        fs::read_to_string(root.join("child-state")).unwrap(),
        "invalidated"
    );
    assert_eq!(
        fs::read_to_string(root.join("child-cause")).unwrap(),
        "source-retracted"
    );
    assert_eq!(
        fs::read_to_string(root.join("child-invocation")).unwrap(),
        "i-old"
    );
    assert_eq!(fs::read_to_string(root.join("child-runs")).unwrap(), "1");
}

fn invoke_child(root: &Path) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "an_old_answer_and_its_original_source_bytes_recover_in_a_separate_process",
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

/// One process per recovery: the child resolves the recorded answer and the
/// recorded source bytes against each other, using only identifiers handed to
/// it and the two durable directories.
fn recover_in_child(root: &Path) {
    let claim = |name: &str| fs::read_to_string(root.join(name)).expect("a handed identifier");
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let corpus = FileCorpus::open(root.join("corpus")).unwrap();
    let scope = scope(&claim("claim-scope"));
    let run = RunId::new(claim("claim-run")).expect("handed run");
    let id = source(&claim("claim-source"));

    // The receipt survives settlement as history, naming the exact revision
    // it declared and the cause that retired it.
    let run_address = claim("claim-record");
    let ReplayOutcome::Invalidated {
        artifact,
        cause,
        receipt,
    } = cache.replay(&scope, &run_address).unwrap()
    else {
        panic!("the retired run must replay as history");
    };
    assert!(
        receipt.verify_hash(),
        "a recovered receipt keeps its integrity"
    );
    assert!(matches!(artifact.state, ArtifactState::Invalidated { .. }));
    let (recorded_id, recorded_revision) = sole_dependency(&artifact);
    assert_eq!(recorded_id, id);
    assert_eq!(
        cause,
        InvalidationCause::SourceRetracted {
            source: recorded_id.clone(),
            revision: recorded_revision.clone(),
        }
    );

    // Resolve that recorded identity through the snapshot the host retained.
    // The snapshot supplies the extraction index, so the caller invents
    // nothing but the revision it is already holding.
    let historical = grant(
        &corpus,
        &revision(&claim("claim-old-snapshot")),
        &run,
        &scope,
    );
    let cited = entry_at(&corpus, &historical, &run, &recorded_id, &recorded_revision)
        .expect("the retained snapshot holds the recorded revision");
    let read = corpus
        .reopen(
            &historical,
            &run,
            &corpus
                .cite(&historical, &run, historical.handle(), &cited)
                .unwrap(),
        )
        .unwrap();

    // The linkage is evidence, not assertion: the identity the cache recorded
    // is the digest of exactly these bytes, and the answer recomputed from
    // them is the recorded answer.
    assert_eq!(revision_of(&read.bytes), recorded_revision);
    assert_eq!(cited.revision, recorded_revision);
    assert_eq!(answer_over(&read.bytes), receipt.output);

    // The citation is a portable identifier: carried across a process
    // boundary it still resolves under a historical grant, and it authorizes
    // nothing under the live one.
    let carried: SourceCitation =
        serde_json::from_slice(&fs::read(root.join("claim-citation")).unwrap()).unwrap();
    assert_eq!(
        corpus.reopen(&historical, &run, &carried).unwrap().bytes,
        read.bytes
    );

    // Under live state, the same run is still not fresh and the historical
    // bytes are still not readable: the current view says so instead of
    // pretending to be the old one.
    let live = grant(
        &corpus,
        &revision(&claim("claim-live-snapshot")),
        &run,
        &scope,
    );
    assert!(matches!(
        corpus.reopen(&live, &run, &carried),
        Err(CorpusError::StaleSnapshot)
    ));
    assert!(matches!(
        corpus.cite(&live, &run, live.handle(), &cited),
        Err(CorpusError::UnknownSource)
    ));
    // What the live view holds comes from the live snapshot's own metadata,
    // not from an assumption: it is a different revision than the record
    // declares, so it cannot be the basis the recorded answer was materialized
    // from, and the retired run stays retired for it.
    let page = corpus
        .inspect(
            &live,
            &run,
            live.handle(),
            &MetadataQuery {
                source_id: Some(recorded_id.clone()),
                ..MetadataQuery::default()
            },
        )
        .unwrap();
    assert!(page.next.is_none() && page.sources.len() == 1);
    let live_entry = page.sources[0].source.clone();
    assert_ne!(live_entry.revision, recorded_revision);
    assert!(matches!(
        cache
            .lookup(
                &scope,
                &run_address,
                &view(&recorded_id, &live_entry.revision)
            )
            .unwrap(),
        LookupOutcome::Invalidated(_)
    ));
    let live_answer = answer_over(
        &corpus
            .reopen(
                &live,
                &run,
                &corpus
                    .cite(&live, &run, live.handle(), &live_entry)
                    .unwrap(),
            )
            .unwrap()
            .bytes,
    );
    assert_ne!(
        live_answer, receipt.output,
        "the live view answers from different bytes"
    );

    fs::write(root.join("child-source"), &read.bytes).unwrap();
    fs::write(root.join("child-revision"), recorded_revision.as_str()).unwrap();
    fs::write(root.join("child-answer"), receipt.output.to_string()).unwrap();
    fs::write(
        root.join("child-derived"),
        answer_over(&read.bytes).to_string(),
    )
    .unwrap();
    fs::write(root.join("child-live-answer"), live_answer.to_string()).unwrap();
    fs::write(root.join("child-state"), "invalidated").unwrap();
    fs::write(root.join("child-cause"), "source-retracted").unwrap();
    fs::write(root.join("child-invocation"), artifact.invocation.as_str()).unwrap();
    fs::write(
        root.join("child-runs"),
        cache.runs(&scope).unwrap().len().to_string(),
    )
    .unwrap();
}

#[test]
fn a_superseded_answer_keeps_its_evidence_while_its_successor_is_live() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let corpus = FileCorpus::open(root.join("corpus")).unwrap();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let run = run_id();

    let original = publish(&corpus, DOC, ORIGINAL);
    let old_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&original))
        .unwrap();
    let historical = grant(&corpus, &old_snapshot, &run, &scope);
    let citation = corpus
        .cite(&historical, &run, historical.handle(), &original)
        .unwrap();
    let old_answer = answer_over(&corpus.reopen(&historical, &run, &citation).unwrap().bytes);
    let retired = record(&cache, &scope, "i-old", &original, &old_answer);

    // Live state moves by recording the newer answer and booking it as the
    // successor, which is the replacement direction no retraction marker is
    // involved in.
    let replacement = publish(&corpus, DOC, REPLACEMENT);
    let live_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&replacement))
        .unwrap();
    let live = grant(&corpus, &live_snapshot, &run, &scope);
    let live_citation = corpus
        .cite(&live, &run, live.handle(), &replacement)
        .unwrap();
    let live_answer = answer_over(&corpus.reopen(&live, &run, &live_citation).unwrap().bytes);
    let current = record(&cache, &scope, "i-new", &replacement, &live_answer);
    let settled = cache
        .supersede(&scope, &retired.run_id, &current.run_id)
        .unwrap();
    let ArtifactState::Superseded { by } = &settled.state else {
        panic!("the booked run is superseded history");
    };
    assert_eq!(by, &current.run_id);

    // Only the successor is live: the old answer is reported as history and
    // never as a hit, while the successor serves the live bytes' answer.
    let live_view = view(&replacement.id, &replacement.revision);
    assert!(matches!(
        cache.lookup(&scope, &retired.run_id, &live_view).unwrap(),
        LookupOutcome::Superseded(_)
    ));
    let LookupOutcome::Fresh {
        receipt: serving, ..
    } = cache.lookup(&scope, &current.run_id, &live_view).unwrap()
    else {
        panic!("the successor is the live result");
    };
    assert_eq!(serving.output, live_answer);
    assert_ne!(live_answer, old_answer);

    // The old answer replays with its successor named, and its original
    // bytes still resolve to it through the snapshot that held them.
    let ReplayOutcome::Superseded {
        receipt: historical_receipt,
        by,
        artifact,
    } = cache.replay(&scope, &retired.run_id).unwrap()
    else {
        panic!("the retired answer stays replayable");
    };
    assert_eq!(by, current.run_id);
    assert!(historical_receipt.verify_hash());
    assert_eq!(historical_receipt.output, old_answer);
    let (recorded_id, recorded_revision) = sole_dependency(&artifact);
    let cited = entry_at(&corpus, &historical, &run, &recorded_id, &recorded_revision).unwrap();
    let recovered = corpus
        .reopen(
            &historical,
            &run,
            &corpus
                .cite(&historical, &run, historical.handle(), &cited)
                .unwrap(),
        )
        .unwrap();
    assert_eq!(recovered.bytes, ORIGINAL.as_bytes());
    assert_eq!(revision_of(&recovered.bytes), recorded_revision);
    assert_eq!(answer_over(&recovered.bytes), historical_receipt.output);

    // The live snapshot cannot supply the historical evidence in either
    // direction: not through the citation, and not as a source reference.
    assert!(matches!(
        corpus.reopen(&live, &run, &citation),
        Err(CorpusError::StaleSnapshot)
    ));
    assert!(matches!(
        corpus.cite(&live, &run, live.handle(), &cited),
        Err(CorpusError::UnknownSource)
    ));
}

#[test]
fn a_dependency_identity_no_snapshot_held_resolves_no_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let corpus = FileCorpus::open(root.join("corpus")).unwrap();
    let cache = FileDependencyCache::open(root.join("cache")).unwrap();
    let scope = scope("tenant-a");
    let run = run_id();

    let original = publish(&corpus, DOC, ORIGINAL);
    let old_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&original))
        .unwrap();
    let historical = grant(&corpus, &old_snapshot, &run, &scope);
    let answer = answer_over(
        &corpus
            .reopen(
                &historical,
                &run,
                &corpus
                    .cite(&historical, &run, historical.handle(), &original)
                    .unwrap(),
            )
            .unwrap()
            .bytes,
    );
    let artifact = record(&cache, &scope, "i-old", &original, &answer);

    // Identities are the host's: the store records a source revision it was
    // given, and no snapshot needs to have held it. So a recovery that
    // resolves must be resolved *from* a snapshot, and a revision no snapshot
    // holds yields no bytes rather than the nearest ones.
    let unheld = revision(&format!("sha256:{}", "0".repeat(64)));
    assert!(matches!(
        entry_at(&corpus, &historical, &run, &original.id, &unheld),
        Err(CorpusError::UnknownSource)
    ));
    assert!(matches!(
        corpus.cite(
            &historical,
            &run,
            historical.handle(),
            &SourceRef {
                revision: unheld.clone(),
                ..original.clone()
            }
        ),
        Err(CorpusError::UnknownSource)
    ));

    // The recorded identity is the digest of the original body, and nothing
    // else satisfies it. After live state moves on, the live body matches its
    // own identity and not the recorded one, so it reproduces neither the
    // recorded answer nor the evidence obligation the record declares.
    let (recorded_id, recorded_revision) = sole_dependency(&artifact);
    assert_eq!(recorded_revision, revision_of(ORIGINAL.as_bytes()));
    cache
        .retract_source(&scope, &recorded_id, &recorded_revision)
        .unwrap();
    let ReplayOutcome::Invalidated {
        artifact: settled,
        receipt,
        ..
    } = cache.replay(&scope, &artifact.run_id).unwrap()
    else {
        panic!("the retired answer stays replayable");
    };
    assert_eq!(receipt.output, answer);
    assert_eq!(sole_dependency(&settled).1, recorded_revision);

    let live = publish(&corpus, DOC, REPLACEMENT);
    assert_ne!(live.revision, recorded_revision);
    let live_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&live))
        .unwrap();
    let live_grant = grant(&corpus, &live_snapshot, &run, &scope);
    let live_bytes = corpus
        .reopen(
            &live_grant,
            &run,
            &corpus
                .cite(&live_grant, &run, live_grant.handle(), &live)
                .unwrap(),
        )
        .unwrap()
        .bytes;
    assert_eq!(revision_of(&live_bytes), live.revision);
    assert_ne!(answer_over(&live_bytes), receipt.output);
    assert!(matches!(
        entry_at(&corpus, &live_grant, &run, &live.id, &recorded_revision),
        Err(CorpusError::UnknownSource)
    ));
}
