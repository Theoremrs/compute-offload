//! Bounded, snapshot-scoped corpus access. Hosts publish source bodies and
//! issue grants out of band. Handles and citations are portable identifiers:
//! [`SourceCitation`] pairs one handle with one source range so a fact can name
//! the exact bytes it was materialized from, and [`FileCorpus::reopen`] reads
//! those bytes back only under a grant the host issued now.

mod files;

use std::io::Read;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use std::{fmt, io};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::contracts::{
    AdapterId, ContractVersion, RelationHandle, RelationId, RevisionId, RunId, SchemaId, ScopeId,
    SourceId, SourceLocator, SourceRef, MAX_CONTROL_BYTES,
};
use crate::stable_hash;

const ADAPTER: &str = "compute-offload.file-corpus";
const SNAPSHOT_SCHEMA: &str = "compute-offload.corpus-snapshot.v1";
const CHUNK_BYTES: usize = 64 * 1024;
const MAX_CHUNKS: usize = MAX_CONTROL_BYTES / 80;
pub const MAX_LITERAL_BYTES: usize = 256;
pub const MAX_LITERAL_MATCHES: usize = 128;

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Representation {
    Raw,
    Text,
    Table,
    GraphProjection,
}

/// Host-assigned source metadata. A materialized representation owns its
/// content revision. Derived representations cite the originals in `sources`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublishSource {
    pub id: SourceId,
    pub schema: SchemaId,
    pub representation: Representation,
    pub extraction_version: RevisionId,
    pub segmentation_version: RevisionId,
    pub sources: Vec<SourceRef>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceMetadata {
    pub source: SourceRef,
    pub schema: SchemaId,
    pub representation: Representation,
    pub extraction_version: RevisionId,
    pub segmentation_version: RevisionId,
    pub sources: Vec<SourceRef>,
    pub byte_len: u64,
}

/// One authorized read: the range it covered and the bytes it returned.
///
/// This is a response, not a credential. Both fields are public, so anyone can
/// build one; agreeing with a citation's `SourceRef` therefore says nothing about
/// content. Nothing here or in [`crate::context`] trusts caller-supplied bytes —
/// a context fact reopens its citation through [`FileCorpus::reopen`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRead {
    pub source: SourceRef,
    pub bytes: Vec<u8>,
}

/// A source range inside one snapshot, bound to the grant that authorized
/// reading it: the handle it was issued under, and the source revision and
/// locator it names. Carrying no authority, it is the identifier a context fact
/// cites so an omission can name what to fetch again. Reopening needs the same
/// store plus a live grant the host chose under its current policy; this record
/// only says which grant the bytes belonged to, and its fields are private so
/// only [`FileCorpus::cite`] can fill them in this process.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCitation {
    handle: RelationHandle,
    source: SourceRef,
}

impl SourceCitation {
    /// The handle the cited read was authorized under. Identification, not
    /// authorization.
    pub fn handle(&self) -> &RelationHandle {
        &self.handle
    }

    /// The source revision and range the cited text covers.
    pub fn source(&self) -> &SourceRef {
        &self.source
    }
}

/// Literal byte matches and their requested scope. An untruncated result
/// covers exactly `ranges`, not the rest of a source or snapshot.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiteralMatches {
    pub ranges: Vec<SourceRef>,
    pub matches: Vec<SourceRef>,
    /// An additional hit was found and the search stopped at the match limit.
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataQuery {
    pub source_id: Option<SourceId>,
    pub representation: Option<Representation>,
    pub after: Option<SourceRef>,
    pub limit: Option<NonZeroUsize>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataPage {
    pub sources: Vec<SourceMetadata>,
    /// Pass as `after` with the same handle and filter to continue.
    pub next: Option<SourceRef>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CorpusLimits {
    pub max_bytes: u64,
    pub max_sources: NonZeroUsize,
}

impl Default for CorpusLimits {
    fn default() -> Self {
        Self {
            max_bytes: 512 * 1024,
            max_sources: NonZeroUsize::new(128).unwrap(),
        }
    }
}

/// In-process authorization issued by the host. On restart the host can
/// reissue the grant under its current policy. Deserializing a handle alone
/// never authorizes a read.
#[derive(Clone, Debug)]
pub struct CorpusAccess {
    root: PathBuf,
    run: RunId,
    handle: RelationHandle,
    limits: CorpusLimits,
    expires_at: Option<SystemTime>,
    entries: Arc<[SourceMetadata]>,
}

impl CorpusAccess {
    pub fn handle(&self) -> &RelationHandle {
        &self.handle
    }

    /// Apply an expiration to this grant without changing its wire handle.
    pub fn expiring_at(mut self, deadline: SystemTime) -> Self {
        self.expires_at = Some(self.expires_at.map_or(deadline, |old| old.min(deadline)));
        self
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum CorpusError {
    #[error("corpus grant does not authorize this run or scope")]
    ScopeDenied,
    #[error("corpus grant expired")]
    Expired,
    #[error("corpus snapshot does not match the grant or is absent")]
    StaleSnapshot,
    #[error("invalid corpus handle")]
    InvalidHandle,
    #[error("source revision is outside this corpus snapshot")]
    UnknownSource,
    #[error("file corpus supports whole and byte locators")]
    UnsupportedLocator,
    #[error("snapshot members must name whole source revisions")]
    SnapshotRequiresWholeSource,
    #[error("source byte range is outside the revision")]
    InvalidRange,
    #[error("literal search requires a phrase and source ranges")]
    EmptySearch,
    #[error("derived source lacks resolvable source lineage")]
    MissingLineage,
    #[error("corpus {axis} exceeds {maximum}")]
    LimitExceeded { axis: String, maximum: u64 },
    #[error("corrupt corpus object: {reason}")]
    Corrupt { reason: String },
    #[error("corpus {operation}: {reason}")]
    Io { operation: String, reason: String },
}

impl CorpusError {
    fn corrupt(reason: impl Into<String>) -> Self {
        Self::Corrupt {
            reason: reason.into(),
        }
    }

    fn io(operation: &str, error: io::Error) -> Self {
        Self::Io {
            operation: operation.into(),
            reason: error.to_string(),
        }
    }

    fn limit(axis: &str, maximum: u64) -> Self {
        Self::LimitExceeded {
            axis: axis.into(),
            maximum,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceIndex {
    version: ContractVersion,
    input: PublishSource,
    revision: RevisionId,
    byte_len: u64,
    chunks: Vec<RevisionId>,
}

impl SourceIndex {
    fn metadata(&self, extraction: RevisionId) -> SourceMetadata {
        SourceMetadata {
            source: SourceRef {
                id: self.input.id.clone(),
                revision: self.revision.clone(),
                extraction,
                locator: SourceLocator::Whole,
            },
            schema: self.input.schema.clone(),
            representation: self.input.representation,
            extraction_version: self.input.extraction_version.clone(),
            segmentation_version: self.input.segmentation_version.clone(),
            sources: self.input.sources.clone(),
            byte_len: self.byte_len,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnapshotIndex {
    version: ContractVersion,
    entries: Vec<SourceMetadata>,
}

/// Content-addressed filesystem adapter. Its directory is controlled by the
/// host. Guests use these methods through a scoped grant; they require no OS
/// access to the directory. The host retains old objects for historical reads.
#[derive(Clone, Debug)]
pub struct FileCorpus {
    root: PathBuf,
}

impl FileCorpus {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CorpusError> {
        Ok(Self {
            root: files::open(root.as_ref())?,
        })
    }

    /// Stream a source body into independently verified chunks. Publishing does
    /// not make it visible until a host includes it in an immutable snapshot.
    pub fn publish_source(
        &self,
        input: PublishSource,
        body: impl io::Read,
    ) -> Result<SourceRef, CorpusError> {
        if input.representation == Representation::GraphProjection && input.sources.is_empty() {
            return Err(CorpusError::MissingLineage);
        }
        let (revision, byte_len, chunks) = self.write_body(body)?;
        let index = SourceIndex {
            version: ContractVersion::V1,
            input,
            revision,
            byte_len,
            chunks,
        };
        let digest = files::put_json(&self.root, "sources", &index)?;
        Ok(index.metadata(digest).source)
    }

    fn write_body(
        &self,
        mut body: impl io::Read,
    ) -> Result<(RevisionId, u64, Vec<RevisionId>), CorpusError> {
        let mut chunks = Vec::new();
        let mut hasher = Sha256::new();
        let mut byte_len = 0;
        let mut buffer = Vec::with_capacity(CHUNK_BYTES);
        loop {
            buffer.clear();
            io::Read::take(&mut body, CHUNK_BYTES as u64)
                .read_to_end(&mut buffer)
                .map_err(|error| CorpusError::io("read input", error))?;
            if buffer.is_empty() {
                return Ok((revision_id(hasher.finalize())?, byte_len, chunks));
            }
            if chunks.len() == MAX_CHUNKS {
                return Err(CorpusError::limit(
                    "source_bytes",
                    (MAX_CHUNKS * CHUNK_BYTES) as u64,
                ));
            }
            hasher.update(&buffer);
            byte_len += buffer.len() as u64;
            chunks.push(files::put(&self.root, "chunks", &buffer)?);
        }
    }

    /// Host publication of a fixed source set. Every cited input of a derived
    /// representation must be available in the same snapshot at its locator.
    pub fn publish_snapshot(&self, sources: &[SourceRef]) -> Result<RevisionId, CorpusError> {
        if sources.len() > MAX_CONTROL_BYTES / 128 {
            return Err(CorpusError::limit(
                "snapshot_sources",
                (MAX_CONTROL_BYTES / 128) as u64,
            ));
        }
        let mut sources = sources.to_vec();
        if sources
            .iter()
            .any(|source| source.locator != SourceLocator::Whole)
        {
            return Err(CorpusError::SnapshotRequiresWholeSource);
        }
        sources.sort_unstable();
        sources.dedup();
        let mut entries = Vec::with_capacity(sources.len());
        let mut bytes = 0;
        for source in sources {
            let metadata = self.source_index(&source)?.metadata(source.extraction);
            bytes += serde_json::to_vec(&metadata)
                .map_err(|error| CorpusError::corrupt(error.to_string()))?
                .len();
            check_limit("metadata_bytes", bytes as u64, MAX_CONTROL_BYTES as u64)?;
            entries.push(metadata);
        }
        validate_lineage(&entries)?;
        files::put_json(
            &self.root,
            "snapshots",
            &SnapshotIndex {
                version: ContractVersion::V1,
                entries,
            },
        )
    }

    pub fn grant(
        &self,
        run: RunId,
        scope: ScopeId,
        snapshot: RevisionId,
        limits: CorpusLimits,
    ) -> Result<CorpusAccess, CorpusError> {
        let index: SnapshotIndex = files::get_json(
            &self.root,
            "snapshots",
            &snapshot,
            CorpusError::StaleSnapshot,
        )?;
        let id = stable_hash((ADAPTER, &snapshot, &run, &scope));
        let handle = RelationHandle {
            id: RelationId::new(id).map_err(invalid_identity)?,
            snapshot,
            scope,
            adapter: AdapterId::new(ADAPTER).map_err(invalid_identity)?,
            schema: SchemaId::new(SNAPSHOT_SCHEMA).map_err(invalid_identity)?,
        };
        Ok(CorpusAccess {
            root: self.root.clone(),
            run,
            handle,
            limits,
            expires_at: None,
            entries: index.entries.into(),
        })
    }

    /// Return a bounded metadata page without opening source bodies.
    pub fn inspect(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        query: &MetadataQuery,
    ) -> Result<MetadataPage, CorpusError> {
        self.check_access(access, run, handle)?;
        let limit = query.limit.unwrap_or(access.limits.max_sources);
        check_limit(
            "sources",
            limit.get() as u64,
            access.limits.max_sources.get() as u64,
        )?;
        let mut entries = access.entries.iter().filter(|entry| query.matches(entry));
        let sources: Vec<_> = entries.by_ref().take(limit.get()).cloned().collect();
        let next = entries
            .next()
            .and_then(|_| sources.last())
            .map(|entry| entry.source.clone());
        Ok(MetadataPage { sources, next })
    }

    /// Resolve metadata for an exact whole source under the current grant.
    pub(crate) fn inspect_source<'a>(
        &self,
        access: &'a CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        source: &SourceRef,
    ) -> Result<&'a SourceMetadata, CorpusError> {
        self.check_access(access, run, handle)?;
        if source.locator != SourceLocator::Whole {
            return Err(CorpusError::UnsupportedLocator);
        }
        find_source(&access.entries, source)
    }

    /// Resolve a bounded byte range or explicitly materialize a whole source.
    /// Only the chunks needed for the requested interval are opened.
    pub fn read(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        source: &SourceRef,
    ) -> Result<SourceRead, CorpusError> {
        self.read_cited(access, run, handle, source)
    }

    /// Bind a source range to the grant it is issued under, producing the
    /// identifier a context fact cites. This applies the same policy as
    /// [`Self::read`] — same store, run, scope, snapshot, expiry and handle, and
    /// a source the snapshot holds at a supported locator — and transfers no
    /// bytes. A citation names the whole source revision or one byte range of it,
    /// never a derived representation's own semantics.
    pub fn cite(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        source: &SourceRef,
    ) -> Result<SourceCitation, CorpusError> {
        self.check_access(access, run, handle)?;
        requested_range(&access.entries, source)?;
        Ok(SourceCitation {
            handle: handle.clone(),
            source: source.clone(),
        })
    }

    /// Read back exactly the bytes one citation covers, under a grant this host
    /// holds now. After a restart the store is reopened and the grant reissued
    /// from the current policy; the citation decides nothing. A snapshot or scope
    /// the new grant no longer carries is refused, and the new grant's byte limit
    /// applies to the reopened range rather than the one that sufficed before.
    ///
    /// Chunk digests are what make the result the cited bytes. The declared
    /// representation is not rechecked, so a range published as `Text` that holds
    /// non-UTF-8 bytes still returns them; refusing that content is the caller's
    /// boundary, not this read's.
    pub fn reopen(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        citation: &SourceCitation,
    ) -> Result<SourceRead, CorpusError> {
        self.read_cited(access, run, &citation.handle, &citation.source)
    }

    /// Resolve the entire batch and check aggregate admission before loading
    /// any bodies. Returns responses in the order of the requested locators.
    pub fn read_batch(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        sources: &[SourceRef],
    ) -> Result<Vec<SourceRead>, CorpusError> {
        self.check_access(access, run, handle)?;
        check_limit(
            "sources",
            sources.len() as u64,
            access.limits.max_sources.get() as u64,
        )?;
        let ranges = sources
            .iter()
            .map(|source| requested_range(&access.entries, source))
            .collect::<Result<Vec<_>, _>>()?;
        let total = ranges.iter().fold(0u64, |sum, range| {
            sum.saturating_add(range.end - range.start)
        });
        check_limit("transfer_bytes", total, access.limits.max_bytes)?;
        sources
            .iter()
            .zip(ranges)
            .map(|(source, range)| self.read_range(source, range))
            .collect()
    }

    /// Find exact UTF-8 byte sequences within explicitly selected sources or
    /// ranges. This does not normalize text, search across separate ranges, or
    /// infer any semantic conclusion. The grant's aggregate read limits apply
    /// before any bodies are loaded; hits cite exact offsets in each revision.
    pub fn find_literal(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        sources: &[SourceRef],
        phrase: &str,
        limit: NonZeroUsize,
    ) -> Result<LiteralMatches, CorpusError> {
        if sources.is_empty() || phrase.is_empty() {
            return Err(CorpusError::EmptySearch);
        }
        check_limit(
            "literal_bytes",
            phrase.len() as u64,
            MAX_LITERAL_BYTES as u64,
        )?;
        check_limit(
            "literal_matches",
            limit.get() as u64,
            MAX_LITERAL_MATCHES as u64,
        )?;
        let mut matches = Vec::new();
        let mut truncated = false;
        for read in self.read_batch(access, run, handle, sources)? {
            truncated = scan_literal(&read, phrase, limit.get(), &mut matches);
            if truncated {
                break;
            }
        }
        Ok(LiteralMatches {
            ranges: sources.to_vec(),
            matches,
            truncated,
        })
    }

    fn check_access(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
    ) -> Result<(), CorpusError> {
        if self.root != access.root || *run != access.run || handle.scope != access.handle.scope {
            return Err(CorpusError::ScopeDenied);
        }
        if access.expires_at.is_some_and(|at| SystemTime::now() >= at) {
            return Err(CorpusError::Expired);
        }
        if handle.snapshot != access.handle.snapshot {
            return Err(CorpusError::StaleSnapshot);
        }
        if *handle != access.handle {
            return Err(CorpusError::InvalidHandle);
        }
        Ok(())
    }

    fn read_cited(
        &self,
        access: &CorpusAccess,
        run: &RunId,
        handle: &RelationHandle,
        source: &SourceRef,
    ) -> Result<SourceRead, CorpusError> {
        self.check_access(access, run, handle)?;
        let range = requested_range(&access.entries, source)?;
        check_limit(
            "transfer_bytes",
            range.end - range.start,
            access.limits.max_bytes,
        )?;
        self.read_range(source, range)
    }

    fn source_index(&self, source: &SourceRef) -> Result<SourceIndex, CorpusError> {
        let index: SourceIndex = files::get_json(
            &self.root,
            "sources",
            &source.extraction,
            CorpusError::UnknownSource,
        )?;
        if index.input.id != source.id || index.revision != source.revision {
            return Err(CorpusError::UnknownSource);
        }
        Ok(index)
    }

    fn read_range(
        &self,
        source: &SourceRef,
        range: std::ops::Range<u64>,
    ) -> Result<SourceRead, CorpusError> {
        let index = self.source_index(source)?;
        let len = usize::try_from(range.end - range.start)
            .map_err(|_| CorpusError::limit("transfer_bytes", usize::MAX as u64))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| CorpusError::limit("transfer_allocation", len as u64))?;
        let mut offset = range.start;
        while offset < range.end {
            let start = (offset % CHUNK_BYTES as u64) as usize;
            let ordinal = (offset / CHUNK_BYTES as u64) as usize;
            let digest = index
                .chunks
                .get(ordinal)
                .ok_or_else(|| CorpusError::corrupt("missing source chunk"))?;
            let chunk = files::get(
                &self.root,
                "chunks",
                digest,
                CHUNK_BYTES,
                CorpusError::corrupt("missing source chunk"),
            )?;
            let take = (range.end - offset).min((CHUNK_BYTES - start) as u64) as usize;
            let slice = chunk
                .get(start..start + take)
                .ok_or_else(|| CorpusError::corrupt("truncated source chunk"))?;
            bytes.extend_from_slice(slice);
            offset += take as u64;
        }
        Ok(SourceRead {
            source: source.clone(),
            bytes,
        })
    }
}

impl MetadataQuery {
    fn matches(&self, entry: &SourceMetadata) -> bool {
        self.source_id
            .as_ref()
            .is_none_or(|id| entry.source.id == *id)
            && self
                .representation
                .is_none_or(|kind| entry.representation == kind)
            && self
                .after
                .as_ref()
                .is_none_or(|after| entry.source > *after)
    }
}

fn validate_lineage(entries: &[SourceMetadata]) -> Result<(), CorpusError> {
    for source in entries.iter().flat_map(|entry| &entry.sources) {
        requested_range(entries, source).map_err(|_| CorpusError::MissingLineage)?;
    }
    Ok(())
}

fn requested_range(
    entries: &[SourceMetadata],
    source: &SourceRef,
) -> Result<std::ops::Range<u64>, CorpusError> {
    let mut whole = source.clone();
    whole.locator = SourceLocator::Whole;
    let byte_len = find_source(entries, &whole)?.byte_len;
    match source.locator {
        SourceLocator::Whole => Ok(0..byte_len),
        SourceLocator::Bytes { start, end } if start < end && end <= byte_len => Ok(start..end),
        SourceLocator::Bytes { .. } => Err(CorpusError::InvalidRange),
        _ => Err(CorpusError::UnsupportedLocator),
    }
}

fn find_source<'a>(
    entries: &'a [SourceMetadata],
    whole: &SourceRef,
) -> Result<&'a SourceMetadata, CorpusError> {
    entries
        .binary_search_by(|entry| entry.source.cmp(whole))
        .map(|position| &entries[position])
        .map_err(|_| CorpusError::UnknownSource)
}

fn check_limit(axis: &str, requested: u64, maximum: u64) -> Result<(), CorpusError> {
    if requested > maximum {
        return Err(CorpusError::limit(axis, maximum));
    }
    Ok(())
}

fn revision_id(hash: impl fmt::LowerHex) -> Result<RevisionId, CorpusError> {
    RevisionId::new(format!("sha256:{hash:x}")).map_err(invalid_identity)
}

/// Cites each occurrence of `phrase` in one read, up to `limit` matches in
/// all. Returns true when a further occurrence was left out.
fn scan_literal(
    read: &SourceRead,
    phrase: &str,
    limit: usize,
    matches: &mut Vec<SourceRef>,
) -> bool {
    let origin = match read.source.locator {
        SourceLocator::Bytes { start, .. } => start,
        _ => 0, // read_batch only admitted byte ranges and whole sources.
    };
    for (offset, window) in read.bytes.windows(phrase.len()).enumerate() {
        if window != phrase.as_bytes() {
            continue;
        }
        if matches.len() == limit {
            return true;
        }
        let start = origin + offset as u64;
        matches.push(SourceRef {
            locator: SourceLocator::Bytes {
                start,
                end: start + phrase.len() as u64,
            },
            ..read.source.clone()
        });
    }
    false
}

fn invalid_identity(error: crate::contracts::ContractError) -> CorpusError {
    CorpusError::corrupt(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        corpus: FileCorpus,
        run: RunId,
        access: CorpusAccess,
        source: SourceRef,
    }

    fn fixture(body: &[u8]) -> Fixture {
        let temp = tempfile::tempdir().expect("temporary directory");
        let corpus = FileCorpus::open(temp.path()).expect("open corpus");
        let source = corpus
            .publish_source(
                PublishSource {
                    id: SourceId::new("report").expect("source id"),
                    schema: SchemaId::new("test.source.v1").expect("schema id"),
                    representation: Representation::Text,
                    extraction_version: RevisionId::new("extract-v1").expect("revision"),
                    segmentation_version: RevisionId::new("segments-v1").expect("revision"),
                    sources: vec![],
                },
                body,
            )
            .expect("publish source");
        let snapshot = corpus
            .publish_snapshot(std::slice::from_ref(&source))
            .expect("publish snapshot");
        let run = RunId::new("run").expect("run id");
        let access = corpus
            .grant(
                run.clone(),
                ScopeId::new("scope").expect("scope id"),
                snapshot,
                CorpusLimits::default(),
            )
            .expect("grant");
        Fixture {
            _temp: temp,
            corpus,
            run,
            access,
            source,
        }
    }

    fn bytes(source: &SourceRef, start: u64, end: u64) -> SourceRef {
        SourceRef {
            locator: SourceLocator::Bytes { start, end },
            ..source.clone()
        }
    }

    fn find(
        fixture: &Fixture,
        sources: &[SourceRef],
        phrase: &str,
        limit: usize,
    ) -> Result<LiteralMatches, CorpusError> {
        fixture.corpus.find_literal(
            &fixture.access,
            &fixture.run,
            fixture.access.handle(),
            sources,
            phrase,
            NonZeroUsize::new(limit).expect("non-zero limit"),
        )
    }

    #[test]
    fn every_corpus_error_message_is_pinned() {
        let cases = [
            (
                CorpusError::ScopeDenied,
                "corpus grant does not authorize this run or scope",
            ),
            (CorpusError::Expired, "corpus grant expired"),
            (
                CorpusError::StaleSnapshot,
                "corpus snapshot does not match the grant or is absent",
            ),
            (CorpusError::InvalidHandle, "invalid corpus handle"),
            (
                CorpusError::UnknownSource,
                "source revision is outside this corpus snapshot",
            ),
            (
                CorpusError::UnsupportedLocator,
                "file corpus supports whole and byte locators",
            ),
            (
                CorpusError::SnapshotRequiresWholeSource,
                "snapshot members must name whole source revisions",
            ),
            (
                CorpusError::InvalidRange,
                "source byte range is outside the revision",
            ),
            (
                CorpusError::EmptySearch,
                "literal search requires a phrase and source ranges",
            ),
            (
                CorpusError::MissingLineage,
                "derived source lacks resolvable source lineage",
            ),
            (
                CorpusError::limit("transfer_bytes", 48),
                "corpus transfer_bytes exceeds 48",
            ),
            (
                CorpusError::corrupt("object digest mismatch"),
                "corrupt corpus object: object digest mismatch",
            ),
            (
                CorpusError::io(
                    "read object",
                    io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
                ),
                "corpus read object: denied",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn inspect_source_resolves_only_a_granted_whole_source() {
        let fixture = fixture(b"alpha beta");
        let inspect = |run: &RunId, source: &SourceRef| {
            fixture
                .corpus
                .inspect_source(&fixture.access, run, fixture.access.handle(), source)
                .cloned()
        };
        let metadata = inspect(&fixture.run, &fixture.source).expect("granted whole source");
        assert_eq!(metadata.source, fixture.source);
        assert_eq!(metadata.byte_len, 10);
        assert_eq!(
            inspect(&fixture.run, &bytes(&fixture.source, 0, 4)),
            Err(CorpusError::UnsupportedLocator)
        );
        let unknown = SourceRef {
            id: SourceId::new("absent").expect("source id"),
            ..fixture.source.clone()
        };
        assert_eq!(
            inspect(&fixture.run, &unknown),
            Err(CorpusError::UnknownSource)
        );
        assert_eq!(
            inspect(&RunId::new("other").expect("run id"), &fixture.source),
            Err(CorpusError::ScopeDenied)
        );
    }

    #[test]
    fn find_literal_refuses_an_empty_or_oversized_search() {
        let fixture = fixture(b"alpha beta");
        let whole = std::slice::from_ref(&fixture.source);
        assert_eq!(
            find(&fixture, &[], "alpha", 1),
            Err(CorpusError::EmptySearch)
        );
        assert_eq!(find(&fixture, whole, "", 1), Err(CorpusError::EmptySearch));
        let long = "x".repeat(MAX_LITERAL_BYTES + 1);
        assert_eq!(
            find(&fixture, whole, &long, 1),
            Err(CorpusError::limit(
                "literal_bytes",
                MAX_LITERAL_BYTES as u64
            ))
        );
        assert!(find(&fixture, whole, &"x".repeat(MAX_LITERAL_BYTES), 1).is_ok());
        assert_eq!(
            find(&fixture, whole, "alpha", MAX_LITERAL_MATCHES + 1),
            Err(CorpusError::limit(
                "literal_matches",
                MAX_LITERAL_MATCHES as u64
            ))
        );
        assert!(find(&fixture, whole, "alpha", MAX_LITERAL_MATCHES).is_ok());
    }

    #[test]
    fn find_literal_cites_offsets_within_each_requested_range() {
        let fixture = fixture(b"ab ab ab");
        let whole = find(&fixture, std::slice::from_ref(&fixture.source), "ab", 3)
            .expect("whole-source search");
        assert_eq!(
            whole.matches,
            [
                bytes(&fixture.source, 0, 2),
                bytes(&fixture.source, 3, 5),
                bytes(&fixture.source, 6, 8),
            ]
        );
        assert!(!whole.truncated, "exactly the limit is not truncation");

        let ranges = [bytes(&fixture.source, 3, 8), bytes(&fixture.source, 0, 2)];
        let ranged = find(&fixture, &ranges, "ab", 3).expect("ranged search");
        assert_eq!(ranged.ranges, ranges);
        assert_eq!(
            ranged.matches,
            [
                bytes(&fixture.source, 3, 5),
                bytes(&fixture.source, 6, 8),
                bytes(&fixture.source, 0, 2),
            ]
        );
        assert!(!ranged.truncated);
    }

    #[test]
    fn find_literal_stops_every_range_at_the_match_limit() {
        let fixture = fixture(b"ab ab ab");
        let ranges = [bytes(&fixture.source, 0, 5), bytes(&fixture.source, 6, 8)];
        let first = find(&fixture, &ranges, "ab", 1).expect("limited search");
        assert_eq!(first.matches, [bytes(&fixture.source, 0, 2)]);
        assert!(first.truncated);

        let two = find(&fixture, &ranges, "ab", 2).expect("limited search");
        assert_eq!(
            two.matches,
            [bytes(&fixture.source, 0, 2), bytes(&fixture.source, 3, 5)]
        );
        assert!(
            two.truncated,
            "the next range's hit is the one past the limit"
        );
    }
}
