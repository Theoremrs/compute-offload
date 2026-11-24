//! Filesystem continuation at synthesis frontiers. The host owns the storage
//! directory and supplies the authenticated scope and live runtime services.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::{Builder, NamedTempFile};

use crate::executors::{ExecutionRun, ExecutorRegistry};
use crate::storage::{create_private_directory, sync_directory, FileLock};
use crate::OperationPlanner;

use super::adaptive::{append_fragment, AppendCheckpointError};
use super::overlap::{self, OverlapCheckpointError, OverlapProgress};
use super::{
    continue_execution, decode_state, prepare_resume, ExecutionOutcome, PendingSynthesis,
    ResumeError, SynthesisResult,
};

const VERSION: u32 = 1;
const TOKEN_PREFIX: &str = "offload-checkpoint:";
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;
const RUN_ID_LENGTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum CheckpointStatus {
    Pending(Box<PendingSynthesis>),
    Finished(Box<ExecutionOutcome>),
    /// The reply batch and its accounting were committed. An executor could
    /// have been dispatched before process loss, so continuation is refused.
    Interrupted(Box<ExecutionRun>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum CheckpointError {
    #[error("invalid or unsupported checkpoint handle")]
    InvalidHandle,
    #[error("checkpoint not found")]
    NotFound,
    #[error("checkpoint belongs to another session")]
    ScopeMismatch,
    #[error("checkpoint is being advanced")]
    Busy,
    #[error("checkpoint revision has already been superseded")]
    Stale,
    #[error("checkpoint was interrupted after dispatch admission")]
    Interrupted,
    #[error("invalid checkpoint record: {0}")]
    InvalidRecord(String),
    #[error("checkpoint storage: {0}")]
    Storage(String),
    #[error(transparent)]
    Reply(ResumeError),
}

impl From<io::Error> for CheckpointError {
    fn from(error: io::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct FileCheckpointStore {
    root: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    scope: String,
    revision: u64,
    status: CheckpointStatus,
}

impl FileCheckpointStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CheckpointError> {
        create_private_directory(root.as_ref())?;
        Ok(Self {
            root: root.as_ref().canonicalize()?,
        })
    }

    /// Replace a host-generated portable request state with a scoped reference.
    /// Only trusted hosts should call this method. Portable state is data with
    /// an integrity digest, with no credential or authority of its own.
    pub fn save(
        &self,
        scope: &str,
        pending: PendingSynthesis,
    ) -> Result<PendingSynthesis, CheckpointError> {
        decode_state(&pending.request_state).map_err(CheckpointError::Reply)?;
        let mut builder = Builder::new();
        builder.prefix("").rand_bytes(RUN_ID_LENGTH);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir_in(&self.root)?;
        let run = directory
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(CheckpointError::InvalidHandle)?
            .to_owned();
        let record = Record {
            version: VERSION,
            scope: scope.to_owned(),
            revision: 0,
            status: CheckpointStatus::Pending(Box::new(pending)),
        };
        RunDirectory {
            path: directory.path().to_owned(),
        }
        .write(&record)?;
        drop(directory.keep());
        sync_directory(&self.root)?;
        match record.into_status(&run) {
            CheckpointStatus::Pending(pending) => Ok(*pending),
            _ => unreachable!("the newly saved record is pending"),
        }
    }

    /// Inspect the latest state using any issued revision of this run. This
    /// also recovers a pending or final response lost after a successful commit.
    pub fn status(&self, scope: &str, handle: &str) -> Result<CheckpointStatus, CheckpointError> {
        let token = Token::parse(handle)?;
        let directory = self.run_directory(token.run);
        let _lock = directory.lock()?;
        let record = directory.read(scope)?;
        if token.revision > record.revision {
            return Err(CheckpointError::Stale);
        }
        Ok(record.into_status(token.run))
    }

    /// Commit one reply batch for the current revision before admitting any
    /// further executor work. A stale revision can never dispatch a second time.
    pub fn resume(
        &self,
        scope: &str,
        handle: &str,
        results: Vec<SynthesisResult>,
        registry: &ExecutorRegistry,
        planner: &OperationPlanner,
    ) -> Result<ExecutionOutcome, CheckpointError> {
        let token = Token::parse(handle)?;
        let directory = self.run_directory(token.run);
        let _lock = directory.lock()?;
        let mut record = directory.read(scope)?;
        let pending = record.pending(token.revision)?;
        let (state, budget) =
            prepare_resume(&pending.request_state, results).map_err(CheckpointError::Reply)?;

        record.status =
            CheckpointStatus::Interrupted(Box::new(state.clone().into_run(budget.as_ref())));
        directory.write(&record)?;
        let outcome = continue_execution(state, budget.as_ref(), registry, planner);
        record.revision += 1;
        record.status = status_after(outcome);
        directory.write(&record)?;
        Ok(outcome_of(record.into_status(token.run)))
    }

    /// Append one bounded fragment of pure operations to a current durable
    /// synthesis checkpoint (CO-RUN-03). The host authorizes the extension and
    /// supplies the live services it already granted to the run; a client that
    /// only holds a handle cannot widen the run's work list.
    ///
    /// Nothing is dispatched and no budget is reserved. The outstanding
    /// frontier, its replies, the recorded receipts and the run's budget and
    /// scope are carried into the next revision unchanged, so the appended
    /// unstarted work runs only after the correlated replies arrive via
    /// [`Self::resume`]. A stale or duplicate revision, a finished run and an
    /// interrupted dispatch are all refused before the fragment is examined.
    ///
    /// The wrapper keeps the store's own refusals (`InvalidHandle`, `Stale`,
    /// `ScopeMismatch`, `Busy`, `Interrupted`, record and storage) exactly as
    /// they are reported elsewhere, separate from the fragment diagnostic.
    pub fn append(
        &self,
        scope: &str,
        handle: &str,
        fragment: &Value,
        registry: &ExecutorRegistry,
        planner: &OperationPlanner,
    ) -> Result<PendingSynthesis, AppendCheckpointError> {
        let token = Token::parse(handle)?;
        let directory = self.run_directory(token.run);
        let _lock = directory.lock()?;
        let mut record = directory.read(scope)?;
        let pending = record.pending(token.revision)?.clone();
        let request_state = append_fragment(&pending.request_state, fragment, registry, planner)?;
        record.revision += 1;
        record.status = CheckpointStatus::Pending(Box::new(PendingSynthesis {
            requests: pending.requests,
            request_state,
        }));
        directory.write(&record)?;
        match record.into_status(token.run) {
            CheckpointStatus::Pending(pending) => Ok(*pending),
            _ => unreachable!("the appended record is pending"),
        }
    }

    /// Advance a bounded ready subset of the run's shipped deterministic local
    /// CPU work while a synthesis request is outstanding (CO-RUN-05 in-run
    /// overlap). This is the same run, not a second one: the outstanding
    /// synthesis requests, their reservations and the plan are carried through
    /// untouched, and nothing is re-issued or re-routed.
    ///
    /// The host authorizes the advance but supplies no service to it. Dispatch
    /// runs on the shipped recomputation registry against the routes
    /// the run already recorded, so caller-provided code, a model, a solver
    /// process, a learned arm, a cache and a semantic worker cannot reach an
    /// early dispatch - and `limit` is how many operations this call may commit,
    /// bounding overlap work by the caller as well as by the frontier. Only
    /// operations already ready at this frontier, and not appended afterwards,
    /// are candidates; each is bound, reserved, executed and reconciled through
    /// the run's own accounting path.
    ///
    /// Progress commits under the run's existing exclusive lock at the *same*
    /// revision, because a revision names the pending request set and an overlap
    /// does not change it: the handle this call was made with stays valid for the
    /// reply batch it was issued with. Appends and reply acceptance still advance
    /// the revision as before, so a handle either of them superseded is still
    /// refused here. A call that records nothing writes nothing.
    ///
    /// The returned progress is the call's response, not durable state: if it is
    /// lost after a successful commit, the receipts it reported are still in the
    /// record and reach the host through the reply path. See
    /// [`crate::resumable::overlap`] for what a crash inside this call may
    /// recompute and what spend it leaves unacknowledged.
    pub fn advance_ready_cpu(
        &self,
        scope: &str,
        handle: &str,
        limit: NonZeroUsize,
    ) -> Result<OverlapProgress, OverlapCheckpointError> {
        let token = Token::parse(handle)?;
        let directory = self.run_directory(token.run);
        let _lock = directory.lock()?;
        let mut record = directory.read(scope)?;
        let pending = record.pending(token.revision)?.clone();
        let (request_state, progress) = overlap::advance(&pending.request_state, limit)?;
        let Some(request_state) = request_state else {
            // Nothing was recorded, so the frontier stands exactly as it is.
            return Ok(progress);
        };
        record.status = CheckpointStatus::Pending(Box::new(PendingSynthesis {
            requests: pending.requests,
            request_state,
        }));
        directory.write(&record)?;
        Ok(progress)
    }

    fn run_directory(&self, run: &str) -> RunDirectory {
        RunDirectory {
            path: self.root.join(run),
        }
    }
}

impl Record {
    fn pending(&self, revision: u64) -> Result<&PendingSynthesis, CheckpointError> {
        if revision != self.revision || revision == u64::MAX {
            return Err(CheckpointError::Stale);
        }
        match &self.status {
            CheckpointStatus::Pending(pending) => Ok(pending),
            CheckpointStatus::Interrupted(_) => Err(CheckpointError::Interrupted),
            CheckpointStatus::Finished(_) => Err(CheckpointError::Stale),
        }
    }

    fn into_status(mut self, run: &str) -> CheckpointStatus {
        if let CheckpointStatus::Pending(pending) = &mut self.status {
            pending.request_state = format!("{TOKEN_PREFIX}{VERSION}:{run}:{}", self.revision);
        }
        self.status
    }
}

struct Token<'a> {
    run: &'a str,
    revision: u64,
}

impl<'a> Token<'a> {
    fn parse(handle: &'a str) -> Result<Self, CheckpointError> {
        let Some((version, run, revision)) = handle.strip_prefix(TOKEN_PREFIX).and_then(|handle| {
            let (version, rest) = handle.split_once(':')?;
            let (run, revision) = rest.split_once(':')?;
            Some((version, run, revision))
        }) else {
            return Err(CheckpointError::InvalidHandle);
        };
        if version.parse::<u32>().ok() != Some(VERSION)
            || run.len() != RUN_ID_LENGTH
            || !run.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(CheckpointError::InvalidHandle);
        }
        let revision = revision
            .parse()
            .map_err(|_| CheckpointError::InvalidHandle)?;
        Ok(Self { run, revision })
    }
}

struct RunDirectory {
    path: PathBuf,
}

impl RunDirectory {
    fn lock(&self) -> Result<FileLock, CheckpointError> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.path.join("lock"))
            .map_err(not_found)?;
        match FileLock::try_exclusive(lock) {
            Ok(lock) => Ok(lock),
            Err(TryLockError::WouldBlock) => Err(CheckpointError::Busy),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn read(&self, scope: &str) -> Result<Record, CheckpointError> {
        let file = File::open(self.path.join("record.json")).map_err(not_found)?;
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(CheckpointError::InvalidRecord("record is oversized".into()));
        }
        let record: Record = serde_json::from_slice(&bytes)
            .map_err(|error| CheckpointError::InvalidRecord(error.to_string()))?;
        if record.version != VERSION {
            return Err(CheckpointError::InvalidRecord(format!(
                "unsupported version {}",
                record.version
            )));
        }
        if record.scope != scope {
            return Err(CheckpointError::ScopeMismatch);
        }
        Ok(record)
    }

    fn write(&self, record: &Record) -> Result<(), CheckpointError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|error| CheckpointError::InvalidRecord(error.to_string()))?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(CheckpointError::InvalidRecord("record is oversized".into()));
        }
        let mut file = NamedTempFile::new_in(&self.path)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(self.path.join("record.json"))
            .map_err(|error| error.error)?;
        sync_directory(&self.path)?;
        Ok(())
    }
}

/// The durable status recording where an execution stopped.
fn status_after(outcome: ExecutionOutcome) -> CheckpointStatus {
    match outcome {
        ExecutionOutcome::PendingSynthesis(pending) => CheckpointStatus::Pending(Box::new(pending)),
        terminal => CheckpointStatus::Finished(Box::new(terminal)),
    }
}

/// The outcome a status saved at an execution boundary reports.
fn outcome_of(status: CheckpointStatus) -> ExecutionOutcome {
    match status {
        CheckpointStatus::Pending(pending) => ExecutionOutcome::PendingSynthesis(*pending),
        CheckpointStatus::Finished(outcome) => *outcome,
        CheckpointStatus::Interrupted(_) => unreachable!("the execution boundary was reached"),
    }
}

fn not_found(error: io::Error) -> CheckpointError {
    match error.kind() {
        io::ErrorKind::NotFound => CheckpointError::NotFound,
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_checkpoint_error_message_is_pinned() {
        let cases = [
            (
                CheckpointError::InvalidHandle,
                "invalid or unsupported checkpoint handle",
            ),
            (CheckpointError::NotFound, "checkpoint not found"),
            (
                CheckpointError::ScopeMismatch,
                "checkpoint belongs to another session",
            ),
            (CheckpointError::Busy, "checkpoint is being advanced"),
            (
                CheckpointError::Stale,
                "checkpoint revision has already been superseded",
            ),
            (
                CheckpointError::Interrupted,
                "checkpoint was interrupted after dispatch admission",
            ),
            (
                CheckpointError::InvalidRecord("oversized".to_string()),
                "invalid checkpoint record: oversized",
            ),
            (
                CheckpointError::Storage("disk full".to_string()),
                "checkpoint storage: disk full",
            ),
            (
                CheckpointError::Reply(ResumeError::IntegrityMismatch),
                "request state integrity check failed",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn only_a_missing_file_reads_as_a_missing_checkpoint() {
        assert_eq!(
            not_found(io::Error::from(io::ErrorKind::NotFound)),
            CheckpointError::NotFound
        );
        assert_eq!(
            not_found(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            CheckpointError::Storage("denied".to_string())
        );
    }
}
