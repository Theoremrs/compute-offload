use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

use compute_offload::contracts::{
    RelationHandle, RevisionId, RunId, SchemaId, ScopeId, SourceId, SourceLocator, SourceRef,
};
use compute_offload::corpus::{
    CorpusError, CorpusLimits, FileCorpus, MetadataQuery, PublishSource, Representation,
};

fn source(id: &str, representation: Representation, sources: Vec<SourceRef>) -> PublishSource {
    PublishSource {
        id: SourceId::new(id).unwrap(),
        schema: SchemaId::new("test.source.v1").unwrap(),
        representation,
        extraction_version: RevisionId::new("extract-v1").unwrap(),
        segmentation_version: RevisionId::new("segments-v1").unwrap(),
        sources,
    }
}

fn range(source: &SourceRef, start: u64, end: u64) -> SourceRef {
    SourceRef {
        locator: SourceLocator::Bytes { start, end },
        ..source.clone()
    }
}

fn corpus_limits(bytes: u64, sources: usize) -> CorpusLimits {
    CorpusLimits {
        max_bytes: bytes,
        max_sources: NonZeroUsize::new(sources).unwrap(),
    }
}

#[test]
fn filtered_metadata_and_chunked_reads_preserve_exact_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let corpus = FileCorpus::open(temp.path()).unwrap();
    let mut body = vec![b'.'; 2 * 1024 * 1024];
    let marker = b"Statement present only in the original";
    let start = 64 * 1024 - 5;
    let end = start + marker.len();
    body[start..end].copy_from_slice(marker);

    let raw = corpus
        .publish_source(
            source("report", Representation::Raw, vec![]),
            body.as_slice(),
        )
        .unwrap();
    let citation = range(&raw, start as u64, end as u64);
    let text = corpus
        .publish_source(
            source("report.text", Representation::Text, vec![raw.clone()]),
            body.as_slice(),
        )
        .unwrap();
    let table = corpus
        .publish_source(
            source("report.table", Representation::Table, vec![raw.clone()]),
            b"year,2026".as_slice(),
        )
        .unwrap();
    let graph = corpus
        .publish_source(
            source(
                "report.graph",
                Representation::GraphProjection,
                vec![range(&raw, 0, 4)],
            ),
            b"{}".as_slice(),
        )
        .unwrap();
    assert_eq!(
        corpus.publish_snapshot(std::slice::from_ref(&graph)),
        Err(CorpusError::MissingLineage)
    );
    assert_eq!(
        corpus.publish_snapshot(std::slice::from_ref(&citation)),
        Err(CorpusError::SnapshotRequiresWholeSource)
    );

    let snapshot = corpus
        .publish_snapshot(&[graph.clone(), raw.clone(), text.clone(), table.clone()])
        .unwrap();
    let reordered = corpus
        .publish_snapshot(&[raw.clone(), raw.clone(), text, table, graph])
        .unwrap();
    assert_eq!(snapshot, reordered);

    let run = RunId::new("research").unwrap();
    let scope = ScopeId::new("reports").unwrap();
    let grant = corpus
        .grant(run.clone(), scope, snapshot, corpus_limits(48, 2))
        .unwrap();
    let handle = grant.handle();
    let first = corpus
        .inspect(&grant, &run, handle, &MetadataQuery::default())
        .unwrap();
    assert_eq!(first.sources.len(), 2);
    let following = corpus
        .inspect(
            &grant,
            &run,
            handle,
            &MetadataQuery {
                after: first.next,
                ..MetadataQuery::default()
            },
        )
        .unwrap();
    assert_eq!(following.sources.len(), 2);
    assert_eq!(following.next, None);

    let graph_only = corpus
        .inspect(
            &grant,
            &run,
            handle,
            &MetadataQuery {
                representation: Some(Representation::GraphProjection),
                ..MetadataQuery::default()
            },
        )
        .unwrap();
    assert_eq!(graph_only.sources.len(), 1);
    assert_eq!(graph_only.sources[0].sources, [range(&raw, 0, 4)]);

    assert_eq!(
        corpus.read(&grant, &run, handle, &citation).unwrap().bytes,
        marker
    );
    assert!(matches!(
        corpus.read(&grant, &run, handle, &raw),
        Err(CorpusError::LimitExceeded { .. })
    ));
    let split = start as u64 + 7;
    let batch = corpus
        .read_batch(
            &grant,
            &run,
            handle,
            &[
                range(&raw, start as u64, split),
                range(&raw, split, end as u64),
            ],
        )
        .unwrap();
    assert_eq!(
        batch
            .into_iter()
            .flat_map(|part| part.bytes)
            .collect::<Vec<_>>(),
        marker
    );
    assert!(matches!(
        corpus.read_batch(&grant, &run, handle, &[citation.clone(), citation]),
        Err(CorpusError::LimitExceeded { .. })
    ));
    assert_eq!(
        corpus.read(&grant, &run, handle, &range(&raw, end as u64, end as u64)),
        Err(CorpusError::InvalidRange)
    );
}

#[test]
fn literal_search_returns_revision_bound_matches_with_only_range_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = FileCorpus::open(dir.path()).unwrap();
    let mut body = vec![b'.'; 64 * 1024 - 3];
    let first = body.len() as u64;
    let phrase = "café";
    body.extend_from_slice(format!("{phrase} / {phrase} / {phrase}").as_bytes());
    let text = corpus
        .publish_source(
            source("transcript", Representation::Text, vec![]),
            body.as_slice(),
        )
        .unwrap();
    let graph = corpus
        .publish_source(
            source(
                "projection",
                Representation::GraphProjection,
                vec![text.clone()],
            ),
            b"{}".as_slice(),
        )
        .unwrap();
    let snapshot = corpus.publish_snapshot(&[text.clone(), graph]).unwrap();
    let run = RunId::new("run").unwrap();
    let access = corpus
        .grant(
            run.clone(),
            ScopeId::new("scope").unwrap(),
            snapshot,
            corpus_limits(40, 2),
        )
        .unwrap();
    let handle = access.handle();
    let bounded = range(&text, first - 1, body.len() as u64);
    let result = corpus
        .find_literal(
            &access,
            &run,
            handle,
            std::slice::from_ref(&bounded),
            phrase,
            NonZeroUsize::new(2).unwrap(),
        )
        .unwrap();
    assert_eq!(result.ranges, [bounded]);
    assert!(result.truncated);
    let second = first + phrase.len() as u64 + 3;
    assert_eq!(
        result.matches,
        [
            range(&text, first, first + phrase.len() as u64),
            range(&text, second, second + phrase.len() as u64),
        ]
    );
    assert_eq!(
        corpus
            .read(&access, &run, handle, &result.matches[0])
            .unwrap()
            .bytes,
        phrase.as_bytes()
    );

    let outside = range(&text, 0, 10);
    let negative = corpus
        .find_literal(
            &access,
            &run,
            handle,
            std::slice::from_ref(&outside),
            phrase,
            NonZeroUsize::MIN,
        )
        .unwrap();
    assert_eq!(negative.ranges, std::slice::from_ref(&outside));
    assert!(negative.matches.is_empty());
    assert!(!negative.truncated);
    assert_eq!(
        corpus.find_literal(
            &access,
            &RunId::new("other-run").unwrap(),
            handle,
            &[outside],
            phrase,
            NonZeroUsize::MIN
        ),
        Err(CorpusError::ScopeDenied)
    );
    assert!(matches!(
        corpus.find_literal(&access, &run, handle, &[text], phrase, NonZeroUsize::MIN),
        Err(CorpusError::LimitExceeded { .. })
    ));
}

#[test]
fn grant_binds_scope_run_expiry_and_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let corpus = FileCorpus::open(temp.path()).unwrap();
    let published = corpus
        .publish_source(
            source("record", Representation::Text, vec![]),
            b"old".as_slice(),
        )
        .unwrap();
    let snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&published))
        .unwrap();
    let mut changed = source("record", Representation::Text, vec![]);
    changed.segmentation_version = RevisionId::new("segments-v2").unwrap();
    let resegmented = corpus.publish_source(changed, b"old".as_slice()).unwrap();
    assert_eq!(published.revision, resegmented.revision);
    assert_ne!(published.extraction, resegmented.extraction);
    let replaced = corpus
        .publish_source(
            source("record", Representation::Text, vec![]),
            b"new".as_slice(),
        )
        .unwrap();
    let latest_snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&replaced))
        .unwrap();

    let run = RunId::new("run").unwrap();
    let other_run = RunId::new("run-other").unwrap();
    let scope = ScopeId::new("scope").unwrap();
    let old = corpus
        .grant(
            run.clone(),
            scope.clone(),
            snapshot,
            CorpusLimits::default(),
        )
        .unwrap();
    let latest = corpus
        .grant(
            run.clone(),
            scope.clone(),
            latest_snapshot,
            CorpusLimits::default(),
        )
        .unwrap();
    let delegated = corpus
        .grant(
            other_run.clone(),
            scope,
            old.handle().snapshot.clone(),
            CorpusLimits::default(),
        )
        .unwrap();
    let mut forged = old.handle().clone();
    forged.scope = ScopeId::new("scope-other").unwrap();

    assert_eq!(
        corpus.read(&old, &run, old.handle(), &replaced),
        Err(CorpusError::UnknownSource)
    );
    assert_eq!(
        corpus.read(&old, &run, old.handle(), &resegmented),
        Err(CorpusError::UnknownSource)
    );
    assert_eq!(
        corpus.read(&old, &run, latest.handle(), &published),
        Err(CorpusError::StaleSnapshot)
    );
    assert_eq!(
        corpus.read(&old, &run, &forged, &published),
        Err(CorpusError::ScopeDenied)
    );
    assert_eq!(
        corpus.read(&old, &other_run, old.handle(), &published),
        Err(CorpusError::ScopeDenied)
    );
    assert_eq!(
        corpus.read(&delegated, &other_run, old.handle(), &published),
        Err(CorpusError::InvalidHandle)
    );
    assert_eq!(
        corpus
            .read(&delegated, &other_run, delegated.handle(), &published)
            .unwrap()
            .bytes,
        b"old"
    );
    let expired = old.expiring_at(SystemTime::UNIX_EPOCH);
    assert_eq!(
        corpus.read(&expired, &run, expired.handle(), &published),
        Err(CorpusError::Expired)
    );
}

#[test]
fn reopen_from_child_process() {
    const CHILD_ROOT: &str = "COMPUTE_OFFLOAD_CORPUS_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        verify_persisted_source(Path::new(&root));
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let corpus = FileCorpus::open(temp.path()).unwrap();
    let source = corpus
        .publish_source(
            source("record", Representation::Text, vec![]),
            b"historic".as_slice(),
        )
        .unwrap();
    let snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&source))
        .unwrap();
    let run = RunId::new("restart-run").unwrap();
    let scope = ScopeId::new("restart-scope").unwrap();
    let grant = corpus
        .grant(run.clone(), scope, snapshot, CorpusLimits::default())
        .unwrap();
    let request = (run, grant.handle(), source);
    fs::write(
        temp.path().join("restart.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "reopen_from_child_process"])
        .env(CHILD_ROOT, temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn verify_persisted_source(root: &Path) {
    let request = fs::read(root.join("restart.json")).unwrap();
    let (run, handle, source): (RunId, RelationHandle, SourceRef) =
        serde_json::from_slice(&request).unwrap();
    let reopened = FileCorpus::open(root).unwrap();
    let grant = reopened
        .grant(
            run.clone(),
            handle.scope.clone(),
            handle.snapshot.clone(),
            CorpusLimits::default(),
        )
        .unwrap();
    assert_eq!(
        reopened.read(&grant, &run, &handle, &source).unwrap().bytes,
        b"historic"
    );
    let chunk = fs::read_dir(root.join("chunks"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(chunk, b"tampered").unwrap();
    assert!(matches!(
        reopened.read(&grant, &run, &handle, &source),
        Err(CorpusError::Corrupt { .. })
    ));
}
