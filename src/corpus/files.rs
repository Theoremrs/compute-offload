//! Content-addressed storage for the file corpus. No client-supplied path
//! components reach the filesystem. Shared-root writers only publish objects
//! atomically, and readers recheck the digest before using bytes.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::contracts::{RevisionId, MAX_CONTROL_BYTES};

use super::{revision_id, CorpusError};

pub(super) fn open(root: &Path) -> Result<PathBuf, CorpusError> {
    fs::create_dir_all(root).map_err(|error| CorpusError::io("create root", error))?;
    let root = root
        .canonicalize()
        .map_err(|error| CorpusError::io("resolve root", error))?;
    for name in ["chunks", "sources", "snapshots"] {
        ensure_directory(&root.join(name))?;
    }
    sync_directory(&root)?;
    Ok(root)
}

fn ensure_directory(path: &Path) -> Result<(), CorpusError> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)
                .map_err(|error| CorpusError::io("inspect directory", error))?;
            if metadata.is_dir() {
                return Ok(());
            }
            Err(CorpusError::corrupt("object directory is not a directory"))
        }
        Err(error) => Err(CorpusError::io("create directory", error)),
    }
}

fn address(digest: &RevisionId) -> Result<&str, CorpusError> {
    digest
        .as_str()
        .strip_prefix("sha256:")
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or(CorpusError::InvalidHandle)
}

pub(super) fn get(
    root: &Path,
    name: &str,
    digest: &RevisionId,
    limit: usize,
    missing: CorpusError,
) -> Result<Vec<u8>, CorpusError> {
    let path = root.join(name).join(address(digest)?);
    check_object(&path, limit, missing)?;
    let mut content = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut content))
        .map_err(|error| CorpusError::io("read object", error))?;
    if content.len() > limit || revision_id(Sha256::digest(&content))? != *digest {
        return Err(CorpusError::corrupt("object digest mismatch"));
    }
    Ok(content)
}

/// Admits only a regular file no longer than `limit`; an absent one is `missing`.
fn check_object(path: &Path, limit: usize, missing: CorpusError) -> Result<(), CorpusError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(missing),
        Err(error) => return Err(CorpusError::io("inspect object", error)),
    };
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(CorpusError::corrupt("invalid object type or length"));
    }
    Ok(())
}

pub(super) fn get_json<T: DeserializeOwned>(
    root: &Path,
    name: &str,
    digest: &RevisionId,
    missing: CorpusError,
) -> Result<T, CorpusError> {
    let data = get(root, name, digest, MAX_CONTROL_BYTES, missing)?;
    serde_json::from_slice(&data).map_err(|error| CorpusError::corrupt(error.to_string()))
}

pub(super) fn put(root: &Path, name: &str, data: &[u8]) -> Result<RevisionId, CorpusError> {
    let digest = revision_id(Sha256::digest(data))?;
    let directory = root.join(name);
    let destination = directory.join(address(&digest)?);
    let mut temp = NamedTempFile::new_in(&directory)
        .map_err(|error| CorpusError::io("create pending object", error))?;
    temp.write_all(data)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|error| CorpusError::io("write object", error))?;
    if let Err(error) = temp.persist_noclobber(destination) {
        if error.error.kind() != io::ErrorKind::AlreadyExists {
            return Err(CorpusError::io("publish object", error.error));
        }
        // Another writer published the same content first; admit it only
        // after rechecking its digest.
        get(
            root,
            name,
            &digest,
            data.len(),
            CorpusError::corrupt("published object disappeared"),
        )?;
    }
    sync_directory(&directory)?;
    Ok(digest)
}

pub(super) fn put_json<T: Serialize>(
    root: &Path,
    name: &str,
    value: &T,
) -> Result<RevisionId, CorpusError> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| CorpusError::corrupt(error.to_string()))?;
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(CorpusError::limit(
            "metadata_bytes",
            MAX_CONTROL_BYTES as u64,
        ));
    }
    put(root, name, &bytes)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), CorpusError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| CorpusError::io("sync directory", error))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), CorpusError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = open(temp.path()).expect("open store");
        (temp, root)
    }

    fn fetch(root: &Path, digest: &RevisionId, limit: usize) -> Result<Vec<u8>, CorpusError> {
        get(root, "chunks", digest, limit, CorpusError::UnknownSource)
    }

    fn corrupt(reason: &str) -> CorpusError {
        CorpusError::corrupt(reason)
    }

    #[test]
    fn get_returns_only_a_bounded_object_whose_digest_matches() {
        let (_temp, root) = store();
        let digest = put(&root, "chunks", b"alpha").expect("publish object");
        assert_eq!(fetch(&root, &digest, 5), Ok(b"alpha".to_vec()));
        assert_eq!(
            fetch(&root, &digest, 4),
            Err(corrupt("invalid object type or length"))
        );
        let invalid = RevisionId::new("sha256:ABC").expect("revision id");
        assert_eq!(fetch(&root, &invalid, 5), Err(CorpusError::InvalidHandle));
        let absent = revision_id(Sha256::digest(b"beta")).expect("digest");
        assert_eq!(fetch(&root, &absent, 5), Err(CorpusError::UnknownSource));
        let path = root.join("chunks").join(address(&absent).expect("address"));
        fs::create_dir(&path).expect("directory in place of an object");
        assert_eq!(
            fetch(&root, &absent, 5),
            Err(corrupt("invalid object type or length"))
        );
        fs::remove_dir(&path).expect("remove directory");
        fs::write(&path, b"gamma").expect("object with the wrong content");
        assert_eq!(
            fetch(&root, &absent, 5),
            Err(corrupt("object digest mismatch"))
        );
    }

    #[test]
    fn get_reports_an_object_that_cannot_be_inspected() {
        let (_temp, root) = store();
        let digest = revision_id(Sha256::digest(b"alpha")).expect("digest");
        assert!(matches!(
            get(&root, "absent/dir", &digest, 5, CorpusError::UnknownSource),
            Err(CorpusError::UnknownSource)
        ));
        fs::write(root.join("file"), b"").expect("file in place of a directory");
        assert!(matches!(
            get(&root, "file", &digest, 5, CorpusError::UnknownSource),
            Err(CorpusError::Io { operation, .. }) if operation == "inspect object"
        ));
    }

    #[test]
    fn put_converges_on_an_object_another_writer_published() {
        let (_temp, root) = store();
        let first = put(&root, "chunks", b"alpha").expect("first publish");
        assert_eq!(put(&root, "chunks", b"alpha"), Ok(first.clone()));
        let path = root.join("chunks").join(address(&first).expect("address"));
        fs::write(&path, b"omega").expect("tamper with the published object");
        assert_eq!(
            put(&root, "chunks", b"alpha"),
            Err(corrupt("object digest mismatch"))
        );
        fs::remove_file(&path).expect("remove object");
        fs::create_dir(&path).expect("directory in place of the object");
        assert_eq!(
            put(&root, "chunks", b"alpha"),
            Err(corrupt("invalid object type or length"))
        );
        assert!(matches!(
            put(&root, "absent", b"alpha"),
            Err(CorpusError::Io { operation, .. }) if operation == "create pending object"
        ));
    }
}
