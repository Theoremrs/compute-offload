//! One shared rule for supervising a spawned direct child.
//!
//! Every host-installed engine here runs as a child of this process, so the
//! lifecycle obligations are the same and are stated once: a deadline is polled
//! rather than trusted to the child, and a child that has not exited by the time
//! its handle is dropped is killed and reaped. Extracted from the semantic worker
//! transport so an engine adapter cannot grow a second process framework.
//!
//! Deliberately narrow: this owns exit waiting and reaping only. Stream framing,
//! request protocols and result typing stay with each caller.

use std::io;
use std::process::{Child, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Why waiting for a child did not produce an exit status.
#[derive(Debug)]
pub(crate) enum SuperviseError {
    /// The deadline elapsed while the child was still running.
    Deadline,
    Io {
        source: io::Error,
        stage: &'static str,
    },
}

/// Time left before a deadline, refusing an already-elapsed one.
pub(crate) fn remaining(deadline: Instant) -> Result<Duration, SuperviseError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(SuperviseError::Deadline)
}

/// A spawned child that is reaped if a caller returns before it exits, including
/// on panic unwinding.
pub(crate) struct Managed(Child);

impl Managed {
    pub(crate) fn new(child: Child) -> Self {
        Self(child)
    }

    pub(crate) fn stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.0.stdin.take()
    }

    pub(crate) fn stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.0.stdout.take()
    }

    pub(crate) fn stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.0.stderr.take()
    }

    /// Poll until the child exits or the deadline elapses. A deadline does not
    /// itself kill the child: the caller decides whether an overdue child is
    /// reaped now or dropped, and `Drop` guarantees the reap either way.
    pub(crate) fn wait_until(&mut self, deadline: Instant) -> Result<ExitStatus, SuperviseError> {
        loop {
            let remaining = remaining(deadline)?;
            if let Some(status) = self.0.try_wait().map_err(|source| SuperviseError::Io {
                source,
                stage: "wait",
            })? {
                return Ok(status);
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        }
    }

    /// Kill and reap now, so an overdue or abandoned child cannot outlive the
    /// result that reports it.
    pub(crate) fn terminate(&mut self) {
        if self.0.kill().is_ok() {
            let _ = self.0.wait();
        } else {
            let _ = self.0.try_wait();
        }
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        self.terminate();
    }
}
