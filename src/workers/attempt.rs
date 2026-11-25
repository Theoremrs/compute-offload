//! Durable semantic-filter attempts for an authenticated host scope.
//!
//! A lock held until completion serializes each attempt across processes.
//! Atomic files retain the binding, a reservation before dispatch, its
//! observed receipt before the worker receives a reply, and the final result.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::contracts::ValidatedPlan;
use crate::graph::stable_hash;
use crate::storage::{create_private_directory, sync_directory, FileLock};

use super::inference::MAX_CALLS;
use super::{FilterExecution, FilterRequest, WorkerCall, WorkerError, WorkerProfile};

const VERSION: u32 = 1;
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkerAttemptStatus {
    Completed(Box<FilterExecution>),
    /// The coordinator stopped before it committed the final result.
    /// Any call without a receipt represents unresolved provider exposure.
    Interrupted {
        calls: Vec<WorkerCall>,
    },
}

/// A host-private, filesystem-backed store. The host supplies an authenticated
/// scope that survives restarts and controls access to the storage directory.
#[derive(Clone, Debug)]
pub struct FileWorkerAttemptStore {
    root: PathBuf,
}

impl FileWorkerAttemptStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, WorkerError> {
        create_private_directory(root.as_ref())?;
        Ok(Self {
            root: root.as_ref().canonicalize()?,
        })
    }

    /// Recover a committed result or the calls left by an interrupted attempt.
    /// A caller outside the original authenticated scope sees no record.
    /// An attempt still running returns AttemptBusy.
    pub fn status(
        &self,
        scope: &str,
        plan: &ValidatedPlan,
        request: &FilterRequest,
    ) -> Result<Option<WorkerAttemptStatus>, WorkerError> {
        let path = self.path(scope, plan, request)?;
        let Some(attempt) = LockedAttempt::open(path)? else {
            return Ok(None);
        };
        let Some(binding) = attempt.binding()? else {
            return Ok(None);
        };
        binding.check_request(plan, request)?;
        if let Some(execution) = attempt.completed(plan, request)? {
            return Ok(Some(WorkerAttemptStatus::Completed(Box::new(execution))));
        }
        let calls = attempt.calls()?;
        Ok(Some(WorkerAttemptStatus::Interrupted { calls }))
    }

    pub(super) fn lock(
        &self,
        scope: &str,
        plan: &ValidatedPlan,
        request: &FilterRequest,
    ) -> Result<LockedAttempt, WorkerError> {
        let path = self.path(scope, plan, request)?;
        create_private_directory(&path)?;
        sync_directory(&self.root)?;
        LockedAttempt::open(path)?
            .ok_or_else(|| WorkerError::AttemptStorage("attempt directory disappeared".into()))
    }

    fn path(
        &self,
        scope: &str,
        plan: &ValidatedPlan,
        request: &FilterRequest,
    ) -> Result<PathBuf, WorkerError> {
        if scope.is_empty() || scope.len() > 1024 {
            return Err(WorkerError::InvalidInput(
                "attempt scope is empty or oversized".into(),
            ));
        }
        let key = stable_hash((
            scope,
            &plan.plan().identity,
            &request.fragment,
            &request.invocation,
        ));
        Ok(self.root.join(key.trim_start_matches("sha256:")))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u32,
    request: String,
    profile: String,
}

impl Binding {
    fn check_request(
        &self,
        plan: &ValidatedPlan,
        request: &FilterRequest,
    ) -> Result<(), WorkerError> {
        if self.version != VERSION {
            return Err(WorkerError::AttemptStorage(format!(
                "unsupported attempt version {}",
                self.version
            )));
        }
        if self.request != stable_hash((plan.plan(), request)) {
            return Err(WorkerError::AttemptConflict);
        }
        Ok(())
    }
}

pub(super) struct LockedAttempt {
    path: PathBuf,
    _lock: FileLock,
}

impl LockedAttempt {
    pub(super) fn open(path: PathBuf) -> Result<Option<Self>, WorkerError> {
        let lock = match OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join("lock"))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        match FileLock::try_exclusive(lock) {
            Ok(lock) => Ok(Some(Self { path, _lock: lock })),
            Err(TryLockError::WouldBlock) => Err(WorkerError::AttemptBusy),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(super) fn admit(
        &self,
        plan: &ValidatedPlan,
        request: &FilterRequest,
        profile: &WorkerProfile,
    ) -> Result<Option<FilterExecution>, WorkerError> {
        let profile_id = stable_hash((
            &profile.backend,
            &profile.models,
            profile.timeout,
            profile.command.identity(),
        ));
        if let Some(binding) = self.binding()? {
            binding.check_request(plan, request)?;
            if binding.profile != profile_id {
                return Err(WorkerError::AttemptConflict);
            }
            return self
                .completed(plan, request)?
                .ok_or(WorkerError::AttemptInterrupted)
                .map(Some);
        }
        self.write(
            "binding.json",
            &Binding {
                version: VERSION,
                request: stable_hash((plan.plan(), request)),
                profile: profile_id,
            },
        )?;
        Ok(None)
    }

    fn binding(&self) -> Result<Option<Binding>, WorkerError> {
        self.read("binding.json")
    }

    fn completed(
        &self,
        plan: &ValidatedPlan,
        request: &FilterRequest,
    ) -> Result<Option<FilterExecution>, WorkerError> {
        let Some(execution): Option<FilterExecution> = self.read("result.json")? else {
            return Ok(None);
        };
        let belongs_to_fragment = plan.plan().fragments.iter().any(|fragment| {
            fragment.id == request.fragment
                && fragment.operations.contains(&execution.result.operation)
        });
        if execution.result.invocation != request.invocation || !belongs_to_fragment {
            return Err(WorkerError::AttemptStorage(
                "stored result does not match its fragment or invocation".into(),
            ));
        }
        plan.validate_result(&execution.result)?;
        Ok(Some(execution))
    }

    pub(super) fn commit(&self, execution: &FilterExecution) -> Result<(), WorkerError> {
        self.write("result.json", execution)
    }

    pub(super) fn record_call(&self, index: usize, call: &WorkerCall) -> Result<(), WorkerError> {
        self.write(&call_filename(index), call)
    }

    pub(super) fn discard_call(&self, index: usize) -> Result<(), WorkerError> {
        fs::remove_file(self.path.join(call_filename(index)))?;
        sync_directory(&self.path)?;
        Ok(())
    }

    fn calls(&self) -> Result<Vec<WorkerCall>, WorkerError> {
        let mut calls = Vec::new();
        for index in 0..MAX_CALLS {
            let Some(call) = self.read(&call_filename(index))? else {
                break;
            };
            calls.push(call);
        }
        Ok(calls)
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, WorkerError> {
        let path = self.path.join(name);
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        check_size(bytes.len())?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(record_error)
    }

    fn write(&self, name: &str, record: &impl Serialize) -> Result<(), WorkerError> {
        let bytes = serde_json::to_vec(record).map_err(record_error)?;
        check_size(bytes.len())?;
        let mut temporary = NamedTempFile::new_in(&self.path)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(self.path.join(name))
            .map_err(|error| error.error)?;
        sync_directory(&self.path)?;
        Ok(())
    }
}

fn call_filename(index: usize) -> String {
    format!("call-{index}.json")
}

fn check_size(size: usize) -> Result<(), WorkerError> {
    if size > MAX_RECORD_BYTES {
        return Err(WorkerError::AttemptStorage(
            "attempt record is oversized".into(),
        ));
    }
    Ok(())
}

fn record_error(error: serde_json::Error) -> WorkerError {
    WorkerError::AttemptStorage(error.to_string())
}

impl From<io::Error> for WorkerError {
    fn from(error: io::Error) -> Self {
        Self::AttemptStorage(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{Reservation, SpendKind};
    use crate::CostEstimate;

    fn call() -> WorkerCall {
        WorkerCall {
            alias: "cheap".into(),
            model_id: "cheap-model".into(),
            reservation: Reservation {
                reservation_id: "r1".into(),
                operation_id: "filter".into(),
                invocation_id: "call".into(),
                kind: SpendKind::SemanticWork,
                estimated: CostEstimate::default(),
                estimated_dollars: None,
            },
            receipt: None,
        }
    }

    #[test]
    fn discarding_a_call_removes_only_its_journal_entry() {
        let directory = tempfile::tempdir().expect("attempt directory");
        let attempt = LockedAttempt::open(directory.path().to_path_buf())
            .expect("open attempt")
            .expect("attempt directory exists");
        attempt.record_call(0, &call()).expect("record first call");
        attempt.record_call(1, &call()).expect("record second call");
        attempt.discard_call(1).expect("discard second call");
        assert_eq!(attempt.calls().expect("read calls"), [call()]);
        assert!(matches!(
            attempt.discard_call(1),
            Err(WorkerError::AttemptStorage(_))
        ));
    }
}
