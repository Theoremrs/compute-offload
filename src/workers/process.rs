//! Newline-delimited control frames for trusted, host-installed workers.
//!
//! The timeout covers pipe I/O and direct-child exit. The process inherits no
//! environment from the coordinator. It still runs with the OS identity and
//! permissions of the host, and must own the lifecycle of its descendants.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::child::{self, Managed, SuperviseError};
use crate::contracts::MAX_CONTROL_BYTES;

/// An executable and arguments selected by the host. Keep credentials in the
/// host's inference service. Workers receive only the protocol data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerCommand {
    program: PathBuf,
    args: Vec<OsString>,
}

impl WorkerCommand {
    /// Select an absolute executable path. Launch never invokes a shell or
    /// searches PATH on the caller's behalf.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub(crate) fn identity(&self) -> String {
        let arguments: Vec<_> = self
            .args
            .iter()
            .map(|argument| argument.as_encoded_bytes())
            .collect();
        crate::graph::stable_hash((self.program.as_os_str().as_encoded_bytes(), arguments))
    }

    /// Exchange one fixed script for bounded, newline-delimited text. Require
    /// stdout EOF and a clean exit before interpreting any backend result.
    pub(crate) fn run_text(&self, script: &str, timeout: Duration) -> WorkerResult<String> {
        let mut process = self.start(timeout)?;
        let sent = process.send_script(script);
        if matches!(sent, Err(TransportError::Timeout)) {
            return Err(TransportError::Timeout);
        }
        drop(process.writer.take());
        let bytes = process.read_lines()?;
        // A solver that exits before reading stdin can close the pipe while
        // we are writing. Prefer its explicit failure status to the write error.
        process.wait_for_clean_exit()?;
        sent?;
        String::from_utf8(bytes)
            .map_err(|_| TransportError::InvalidFrame("non-UTF-8 output".into()))
    }

    /// Exchange exactly one JSON frame each way: send an already-encoded
    /// request, read one reply, then require stdout EOF and a clean exit before
    /// the reply is returned. A second frame is `UnexpectedOutput`, none is
    /// `UnexpectedEof`. The caller encodes first with [`encode`], so a request
    /// that cannot be framed is refused before any process starts.
    pub(crate) fn exchange<Reply: DeserializeOwned>(
        &self,
        frame: Vec<u8>,
        timeout: Duration,
    ) -> WorkerResult<Reply> {
        let mut process = self.start(timeout)?;
        let sent = process.send_encoded(frame);
        if matches!(sent, Err(TransportError::Timeout)) {
            return Err(TransportError::Timeout);
        }
        let reply = process.receive();
        // A worker that exits before reading closes the pipe under the write.
        // Prefer its explicit failure status to the write error, as run_text does.
        if let Err(exit @ TransportError::Exit(_)) = reply {
            return Err(exit);
        }
        sent?;
        let reply = reply?;
        process.finish()?;
        Ok(reply)
    }

    pub(super) fn start(&self, timeout: Duration) -> Result<WorkerProcess, TransportError> {
        if !self.program.is_absolute() {
            return Err(TransportError::InvalidCommand);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(TransportError::InvalidCommand)?;
        remaining(deadline)?;
        let mut child = Managed::new(
            Command::new(&self.program)
                .args(&self.args)
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| TransportError::Spawn(error.to_string()))?,
        );
        remaining(deadline)?;
        let stdin = child.stdin().expect("worker stdin is piped");
        let stdout = child.stdout().expect("worker stdout is piped");
        Ok(WorkerProcess {
            child,
            writer: Some(spawn_writer(stdin)?),
            reader: spawn_reader(stdout)?,
            deadline,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TransportError {
    #[error("invalid worker executable or timeout")]
    InvalidCommand,
    #[error("worker deadline elapsed")]
    Timeout,
    #[error("could not launch the worker: {0}")]
    Spawn(String),
    #[error("worker {stage}: {reason}")]
    Io { stage: String, reason: String },
    #[error("worker frame exceeds 1 MiB")]
    FrameTooLarge,
    #[error("worker frame is missing its newline")]
    TruncatedFrame,
    #[error("invalid worker frame: {0}")]
    InvalidFrame(String),
    #[error("worker stream ended before the next frame")]
    UnexpectedEof,
    #[error("worker wrote another frame after completion")]
    UnexpectedOutput,
    #[error(fmt = exit_status)]
    Exit(Option<i32>),
}

fn exit_status(code: &Option<i32>, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match code {
        Some(code) => write!(formatter, "worker exited with status {code}"),
        None => write!(formatter, "worker terminated without an exit code"),
    }
}

type WorkerResult<T> = Result<T, TransportError>;

pub(super) struct WorkerProcess {
    child: Managed,
    writer: Option<Sender<WriteRequest>>,
    reader: Receiver<WorkerResult<Option<Vec<u8>>>>,
    deadline: Instant,
}

impl WorkerProcess {
    pub(super) fn remaining(&self) -> WorkerResult<Duration> {
        remaining(self.deadline)
    }

    pub(super) fn send<T: Serialize>(&mut self, frame: &T) -> WorkerResult<()> {
        self.remaining()?;
        self.send_encoded(encode(frame)?)
    }

    pub(super) fn send_encoded(&mut self, frame: Vec<u8>) -> WorkerResult<()> {
        self.remaining()?;
        let (completion, written) = mpsc::channel();
        self.writer
            .as_ref()
            .ok_or(TransportError::UnexpectedEof)?
            .send(WriteRequest { frame, completion })
            .map_err(|_| TransportError::UnexpectedEof)?;
        await_event(&written, self.deadline)?
    }

    pub(super) fn receive<T: DeserializeOwned>(&mut self) -> WorkerResult<T> {
        let Some(bytes) = await_event(&self.reader, self.deadline)?? else {
            drop(self.writer.take());
            self.wait_for_clean_exit()?;
            return Err(TransportError::UnexpectedEof);
        };
        serde_json::from_slice(&bytes).map_err(|error| {
            TransportError::InvalidFrame(format!(
                "JSON could not be decoded at column {}",
                error.column()
            ))
        })
    }

    /// Close the request stream, require clean output EOF and wait for the
    /// worker's exit. A final frame is committed only after this succeeds.
    pub(super) fn finish(mut self) -> WorkerResult<()> {
        drop(self.writer.take());
        if await_event(&self.reader, self.deadline)??.is_some() {
            return Err(TransportError::UnexpectedOutput);
        }
        self.wait_for_clean_exit()
    }

    /// Write a whole script to stdin; an empty one writes nothing.
    fn send_script(&mut self, script: &str) -> WorkerResult<()> {
        if script.is_empty() {
            return Ok(());
        }
        self.send_encoded(script.as_bytes().to_vec())
    }

    /// Every line the worker writes until stdout closes, each ending in a
    /// newline, bounded by [`MAX_CONTROL_BYTES`] in all.
    fn read_lines(&self) -> WorkerResult<Vec<u8>> {
        let mut bytes = Vec::new();
        while let Some(line) = await_event(&self.reader, self.deadline)?? {
            if bytes.len() + line.len() + 1 > MAX_CONTROL_BYTES {
                return Err(TransportError::FrameTooLarge);
            }
            bytes.extend_from_slice(&line);
            bytes.push(b'\n');
        }
        Ok(bytes)
    }

    fn wait_for_clean_exit(&mut self) -> WorkerResult<()> {
        let status = self.child.wait_until(self.deadline).map_err(supervision)?;
        if status.success() {
            Ok(())
        } else {
            Err(TransportError::Exit(status.code()))
        }
    }
}

fn remaining(deadline: Instant) -> WorkerResult<Duration> {
    child::remaining(deadline).map_err(supervision)
}

/// Map the shared supervision outcome onto the worker protocol's error space.
/// A deadline stays a deadline, so an overdue worker is never reported as an I/O
/// failure or a clean exit.
fn supervision(error: SuperviseError) -> TransportError {
    match error {
        SuperviseError::Deadline => TransportError::Timeout,
        SuperviseError::Io { source, stage } => transport_io(stage, source),
    }
}

fn await_event<T>(events: &Receiver<T>, deadline: Instant) -> WorkerResult<T> {
    let event = events
        .recv_timeout(remaining(deadline)?)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => TransportError::Timeout,
            RecvTimeoutError::Disconnected => TransportError::UnexpectedEof,
        })?;
    remaining(deadline)?;
    Ok(event)
}

fn transport_io(stage: &'static str, error: io::Error) -> TransportError {
    TransportError::Io {
        stage: stage.into(),
        reason: error.to_string(),
    }
}

struct WriteRequest {
    frame: Vec<u8>,
    completion: Sender<WorkerResult<()>>,
}

fn spawn_writer(mut stdin: ChildStdin) -> WorkerResult<Sender<WriteRequest>> {
    let (requests, receiver) = mpsc::channel::<WriteRequest>();
    thread::Builder::new()
        .name("offload-worker-stdin".into())
        .spawn(move || {
            for request in receiver {
                let result = stdin
                    .write_all(&request.frame)
                    .map_err(|error| transport_io("stdin", error));
                let failed = result.is_err();
                if request.completion.send(result).is_err() || failed {
                    break;
                }
            }
        })
        .map_err(|error| transport_io("stdin thread", error))?;
    Ok(requests)
}

fn spawn_reader(stdout: ChildStdout) -> WorkerResult<Receiver<WorkerResult<Option<Vec<u8>>>>> {
    let (frames, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("offload-worker-stdout".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let result = read_frame(&mut reader);
                let done = !matches!(result, Ok(Some(_)));
                if frames.send(result).is_err() || done {
                    break;
                }
            }
        })
        .map_err(|error| transport_io("stdout thread", error))?;
    Ok(receiver)
}

fn read_frame(reader: &mut impl BufRead) -> WorkerResult<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_CONTROL_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|error| transport_io("stdout", error))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        return Ok(Some(bytes));
    }
    if bytes.len() > MAX_CONTROL_BYTES {
        Err(TransportError::FrameTooLarge)
    } else {
        Err(TransportError::TruncatedFrame)
    }
}

pub(crate) fn encode(frame: &impl Serialize) -> WorkerResult<Vec<u8>> {
    let mut output = FrameBuffer::default();
    serde_json::to_writer(&mut output, frame).map_err(|_| {
        if output.overflow {
            TransportError::FrameTooLarge
        } else {
            TransportError::InvalidFrame("could not encode a JSON frame".into())
        }
    })?;
    output.bytes.push(b'\n');
    Ok(output.bytes)
}

#[derive(Default)]
struct FrameBuffer {
    bytes: Vec<u8>,
    overflow: bool,
}

impl Write for FrameBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_CONTROL_BYTES - self.bytes.len() {
            self.overflow = true;
            return Err(io::Error::other("worker frame exceeds 1 MiB"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn script(command: &str) -> WorkerCommand {
        WorkerCommand::new("/bin/sh").arg("-c").arg(command)
    }

    #[test]
    fn every_transport_error_message_is_pinned() {
        let io = TransportError::Io {
            stage: "write".to_string(),
            reason: "broken pipe".to_string(),
        };
        let cases = [
            (
                TransportError::InvalidCommand,
                "invalid worker executable or timeout",
            ),
            (TransportError::Timeout, "worker deadline elapsed"),
            (
                TransportError::Spawn("denied".to_string()),
                "could not launch the worker: denied",
            ),
            (io, "worker write: broken pipe"),
            (TransportError::FrameTooLarge, "worker frame exceeds 1 MiB"),
            (
                TransportError::TruncatedFrame,
                "worker frame is missing its newline",
            ),
            (
                TransportError::InvalidFrame("not json".to_string()),
                "invalid worker frame: not json",
            ),
            (
                TransportError::UnexpectedEof,
                "worker stream ended before the next frame",
            ),
            (
                TransportError::UnexpectedOutput,
                "worker wrote another frame after completion",
            ),
            (TransportError::Exit(Some(7)), "worker exited with status 7"),
            (
                TransportError::Exit(None),
                "worker terminated without an exit code",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn exchanges_frames_and_closes_stdin_at_completion() {
        let mut worker = script(
            r#"printf '%s\n' '{"hello":true}'
printf '%s\n' 'dependency log' >&2
IFS= read -r request
printf '%s\n' "$request"
if IFS= read -r unwanted; then exit 3; fi"#,
        )
        .start(TEST_TIMEOUT)
        .unwrap();
        assert_eq!(worker.receive::<Value>().unwrap(), json!({"hello": true}));
        worker.send(&json!({"done": true})).unwrap();
        assert_eq!(worker.receive::<Value>().unwrap(), json!({"done": true}));
        worker.finish().unwrap();
    }

    #[test]
    fn requires_an_absolute_executable_and_clears_the_environment() {
        assert!(matches!(
            WorkerCommand::new("env").start(TEST_TIMEOUT),
            Err(TransportError::InvalidCommand)
        ));
        WorkerCommand::new("/usr/bin/env")
            .start(TEST_TIMEOUT)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn rejects_malformed_truncated_and_oversized_frames() {
        let cases = [
            (
                "printf '%s\\n' broken",
                TransportError::InvalidFrame(String::new()),
            ),
            ("printf '%s' '{}'", TransportError::TruncatedFrame),
            ("printf '%01048577d' 0", TransportError::FrameTooLarge),
        ];
        for (scenario, expected) in cases {
            let mut worker = script(scenario).start(TEST_TIMEOUT).unwrap();
            let actual = worker.receive::<Value>().unwrap_err();
            assert_eq!(
                std::mem::discriminant(&actual),
                std::mem::discriminant(&expected)
            );
        }

        let mut worker = script("exec /bin/sleep 30").start(TEST_TIMEOUT).unwrap();
        let oversized = "x".repeat(MAX_CONTROL_BYTES);
        assert_eq!(worker.send(&oversized), Err(TransportError::FrameTooLarge));
    }

    #[test]
    fn rejects_extra_output_and_failing_exit_after_result() {
        let mut extra_frame = script("printf '%s\\n' '{}' '{}'")
            .start(TEST_TIMEOUT)
            .unwrap();
        extra_frame.receive::<Value>().unwrap();
        assert_eq!(extra_frame.finish(), Err(TransportError::UnexpectedOutput));

        let mut failing_exit = script("printf '%s\\n' '{}'; exit 7")
            .start(TEST_TIMEOUT)
            .unwrap();
        failing_exit.receive::<Value>().unwrap();
        assert_eq!(failing_exit.finish(), Err(TransportError::Exit(Some(7))));
    }

    #[test]
    fn applies_one_deadline_to_read_write_and_exit() {
        const SHORT_TIMEOUT: Duration = Duration::from_millis(150);
        let stalled = WorkerCommand::new("/bin/sleep").arg("30");

        let mut reader = stalled.start(SHORT_TIMEOUT).unwrap();
        assert_eq!(reader.receive::<Value>(), Err(TransportError::Timeout));
        drop(reader);

        let mut writer = stalled.start(SHORT_TIMEOUT).unwrap();
        let full_frame = "x".repeat(MAX_CONTROL_BYTES - 2);
        let write_result = writer
            .send(&full_frame)
            .and_then(|()| writer.send(&full_frame));
        assert_eq!(write_result, Err(TransportError::Timeout));
        drop(writer);

        let stalled_exit = script("exec 1>&-; exec /bin/sleep 30")
            .start(SHORT_TIMEOUT)
            .unwrap();
        assert_eq!(stalled_exit.finish(), Err(TransportError::Timeout));
    }

    #[test]
    fn run_text_returns_every_output_line_of_a_clean_exit() {
        assert_eq!(
            script("cat").run_text("(check-sat)\n(exit)\n", TEST_TIMEOUT),
            Ok("(check-sat)\n(exit)\n".to_string())
        );
        assert_eq!(
            script("printf 'a\\nb\\n'").run_text("", TEST_TIMEOUT),
            Ok("a\nb\n".to_string())
        );
        assert_eq!(script("true").run_text("", TEST_TIMEOUT), Ok(String::new()));
    }

    #[test]
    fn run_text_refuses_oversized_or_non_utf8_output_and_failing_exits() {
        assert_eq!(
            script("awk 'BEGIN { line = sprintf(\"%4000s\", \"\"); for (i = 0; i < 300; i++) print line }'")
                .run_text("", TEST_TIMEOUT),
            Err(TransportError::FrameTooLarge)
        );
        // 256 lines of 4095 bytes and their newlines fill MAX_CONTROL_BYTES
        // exactly; one more byte on the last line is refused.
        let full = script(
            "awk 'BEGIN { line = sprintf(\"%4095s\", \"\"); for (i = 0; i < 256; i++) print line }'",
        )
        .run_text("", TEST_TIMEOUT)
        .expect("output of exactly the limit is accepted");
        assert_eq!(full.len(), MAX_CONTROL_BYTES);
        assert_eq!(
            script("awk 'BEGIN { line = sprintf(\"%4095s\", \"\"); for (i = 0; i < 255; i++) print line; print line \" \" }'")
                .run_text("", TEST_TIMEOUT),
            Err(TransportError::FrameTooLarge)
        );
        assert_eq!(
            script("printf '\\377\\n'").run_text("", TEST_TIMEOUT),
            Err(TransportError::InvalidFrame("non-UTF-8 output".into()))
        );
        // A worker that exits without reading stdin reports its own status,
        // not the write error its closed pipe caused.
        assert_eq!(
            script("exit 3").run_text(&"x".repeat(1 << 20), TEST_TIMEOUT),
            Err(TransportError::Exit(Some(3)))
        );
        assert_eq!(
            script("sleep 5").run_text("", Duration::from_millis(200)),
            Err(TransportError::Timeout)
        );
    }
}
