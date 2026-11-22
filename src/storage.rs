//! Filesystem primitives shared by host-private runtime stores.

use std::fs::{DirBuilder, File, TryLockError};
use std::io;
use std::path::Path;

/// Exclusive lock limited to this guard's scope even when fork temporarily
/// inherits the underlying open file description.
pub(crate) struct FileLock {
    file: File,
}

impl FileLock {
    pub(crate) fn try_exclusive(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Closing alone may leave the lock held until a forked child execs.
        // Drop cannot return an error; closing remains the fallback.
        let _ = self.file.unlock();
    }
}

pub(crate) fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut directory = DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory.create(path)
}

#[cfg(unix)]
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn lock_scope_ends_even_if_another_descriptor_refers_to_the_file_description() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let owner = file.reopen().unwrap();
        // A duplicate models the descriptor a concurrent fork temporarily
        // inherits before close-on-exec. It is intentionally kept alive.
        let inherited = owner.try_clone().unwrap();
        let guard = FileLock::try_exclusive(owner).unwrap();
        assert!(matches!(
            FileLock::try_exclusive(file.reopen().unwrap()),
            Err(TryLockError::WouldBlock)
        ));
        drop(guard);
        assert!(FileLock::try_exclusive(file.reopen().unwrap()).is_ok());
        drop(inherited);
    }
}
