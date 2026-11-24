//! SMT-LIB2 preparation and subprocess dialogue for `ConstraintCheck`.
//!
//! This module intentionally has no link-time solver dependency. Hosts discover
//! either Z3 or cvc5, then pass a concrete [`SmtBackendConfig`] to the driver.
//! User scripts are parsed before execution: only the declaration/definition,
//! logic, and assertion commands needed by the executor are retained. Solver
//! options and query commands are always supplied by this module.
//!
//! Only a reply the backend actually made becomes an outcome.
//! [`SmtStatus::Invalid`] is therefore the backend's own rejection of the problem
//! or of a follow-up, and it always carries the probed version of the solver that
//! made the reply. A dialogue that closes stdout before the reply it owes -- the
//! check-sat answer, the model, or the unsat core -- attributes nothing to any
//! version and is reported as an [`SmtError`] naming what was observed, so a
//! caller can separate a solver that refused from one that never answered.

use std::collections::BTreeSet;
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const POLL_INTERVAL: Duration = Duration::from_millis(2);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const ALLOWED_COMMANDS: &[&str] = &[
    "declare-const",
    "declare-fun",
    "declare-sort",
    "define-fun",
    "assert",
    "set-logic",
];

/// Complete process configuration for one SMT solver invocation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SmtBackendConfig {
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub time_limit_ms: u64,
    pub seed: u64,
}

impl SmtBackendConfig {
    /// Build the standard stdin configuration for a discovered solver binary.
    pub fn for_binary(binary: PathBuf, time_limit_ms: u64, seed: u64) -> Self {
        let name = binary_name(&binary);
        let args = if name.contains("z3") {
            vec!["-in".to_string(), "-smt2".to_string()]
        } else if name.contains("cvc5") {
            vec!["--lang=smt2".to_string(), "--incremental".to_string()]
        } else {
            Vec::new()
        };
        Self {
            binary,
            args,
            time_limit_ms,
            seed,
        }
    }

    /// Stable allowlisted backend id inferred from the host-owned executable.
    pub fn backend_id(&self) -> Option<&'static str> {
        let name = binary_name(&self.binary);
        if name.contains("z3") {
            Some("z3")
        } else if name.contains("cvc5") {
            Some("cvc5")
        } else {
            None
        }
    }
}

/// Find the first usable backend in the required Z3, then cvc5 order.
pub fn discover_backend(time_limit_ms: u64, seed: u64) -> Option<SmtBackendConfig> {
    ["z3", "cvc5"]
        .into_iter()
        .find_map(|name| discover_backend_named(name, time_limit_ms, seed))
}

/// Discover one allowlisted backend by its stable id. The operation contract
/// can select between these ids, but it can never provide an executable path.
pub fn discover_backend_named(
    backend: &str,
    time_limit_ms: u64,
    seed: u64,
) -> Option<SmtBackendConfig> {
    if !matches!(backend, "z3" | "cvc5") {
        return None;
    }
    let binary = find_binary(backend)?;
    let config = SmtBackendConfig::for_binary(binary, time_limit_ms, seed);
    probe_version(&config).ok()?;
    Some(config)
}

/// Result category returned by either supported SMT backend.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmtStatus {
    Sat,
    Unsat,
    Unknown,
    Timeout,
    Cancelled,
    /// The backend answered and rejected the problem or a follow-up reply. A
    /// reply that never arrived is an [`SmtError`], never this variant.
    Invalid,
}

/// Backend-neutral result of one SMT dialogue.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SmtOutcome {
    pub status: SmtStatus,
    pub model: Option<Value>,
    pub core: Vec<String>,
    pub backend: String,
    /// Version of the backend whose own reply this outcome reports, taken from the
    /// probe. Empty only for a cancelled dialogue, which made no reply.
    pub backend_version: String,
    #[serde(skip)]
    pub cancellation_reason: Option<String>,
}

/// One named assertion in claim-set input form.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SmtClaim {
    pub claim_id: String,
    pub formula: String,
}

/// Canonical, validated commands ready for option injection and execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PreparedScript {
    body: String,
    assertion_ids: Vec<String>,
    formula_hash: String,
}

impl PreparedScript {
    pub fn body(&self) -> &str {
        &self.body
    }

    pub fn assertion_ids(&self) -> &[String] {
        &self.assertion_ids
    }

    pub fn formula_hash(&self) -> &str {
        &self.formula_hash
    }
}

/// Failures in preparation, process control, or solver protocol handling.
#[derive(Debug)]
pub enum SmtError {
    InvalidInput {
        message: String,
    },
    MalformedScript {
        message: String,
    },
    DisallowedCommand {
        command: String,
    },
    InvalidAssertionId {
        assertion_id: String,
    },
    DuplicateAssertionId {
        assertion_id: String,
    },
    InvalidConfig {
        message: String,
    },
    Spawn {
        binary: PathBuf,
        source: io::Error,
    },
    Io {
        stage: &'static str,
        source: io::Error,
    },
    VersionProbe {
        binary: PathBuf,
        message: String,
    },
    UnsupportedBackend {
        binary: PathBuf,
        version: String,
    },
    Protocol {
        message: String,
    },
    SolverExit {
        code: Option<i32>,
        stderr: String,
    },
    Cancelled {
        reason: String,
    },
}

impl SmtError {
    /// Stable explanation suitable for an `invalid` execution receipt.
    pub fn receipt_message(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for SmtError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput { message } => write!(formatter, "invalid SMT input: {message}"),
            Self::MalformedScript { message } => {
                write!(formatter, "malformed SMT-LIB script: {message}")
            }
            Self::DisallowedCommand { command } => {
                write!(formatter, "disallowed SMT-LIB command: {command}")
            }
            Self::InvalidAssertionId { assertion_id } => {
                write!(formatter, "invalid SMT assertion id: {assertion_id}")
            }
            Self::DuplicateAssertionId { assertion_id } => {
                write!(formatter, "duplicate SMT assertion id: {assertion_id}")
            }
            Self::InvalidConfig { message } => write!(formatter, "invalid SMT config: {message}"),
            Self::Spawn { binary, source } => {
                write!(
                    formatter,
                    "spawn SMT backend {}: {source}",
                    binary.display()
                )
            }
            Self::Io { stage, source } => write!(formatter, "SMT {stage}: {source}"),
            Self::VersionProbe { binary, message } => write!(
                formatter,
                "probe SMT backend version {}: {message}",
                binary.display()
            ),
            Self::UnsupportedBackend { binary, version } => write!(
                formatter,
                "unsupported SMT backend {} ({version})",
                binary.display()
            ),
            Self::Protocol { message } => write!(formatter, "invalid SMT response: {message}"),
            Self::SolverExit { code, stderr } => {
                write!(formatter, "SMT backend exited with {code:?}")?;
                if !stderr.is_empty() {
                    write!(formatter, ": {stderr}")?;
                }
                Ok(())
            }
            Self::Cancelled { reason } => write!(formatter, "SMT execution cancelled: {reason}"),
        }
    }
}

impl std::error::Error for SmtError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Prepare either the claim array or script form accepted by `ConstraintCheck`.
pub fn prepare_input(input: &Value) -> Result<PreparedScript, SmtError> {
    match input {
        Value::Array(_) => {
            let claims: Vec<SmtClaim> =
                serde_json::from_value(input.clone()).map_err(|error| SmtError::InvalidInput {
                    message: format!("claim-set form: {error}"),
                })?;
            prepare_claims(&claims)
        }
        Value::String(script) => prepare_script(script),
        Value::Object(object) => {
            if let Some(script) = object.get("script").and_then(Value::as_str) {
                prepare_script(script)
            } else if let Some(claims) = object.get("claims") {
                prepare_input(claims)
            } else {
                Err(SmtError::InvalidInput {
                    message: "expected a claim array or an object containing `script` or `claims`"
                        .to_string(),
                })
            }
        }
        _ => Err(SmtError::InvalidInput {
            message: "expected a claim array or SMT-LIB script".to_string(),
        }),
    }
}

/// Convert claim-set input into canonical named assertions.
pub fn prepare_claims(claims: &[SmtClaim]) -> Result<PreparedScript, SmtError> {
    if claims.is_empty() {
        return Err(SmtError::InvalidInput {
            message: "claim-set form requires at least one claim".to_string(),
        });
    }

    let mut ids = Vec::with_capacity(claims.len());
    let mut seen = BTreeSet::new();
    let mut commands = Vec::with_capacity(claims.len());
    for claim in claims {
        if !seen.insert(claim.claim_id.clone()) {
            return Err(SmtError::DuplicateAssertionId {
                assertion_id: claim.claim_id.clone(),
            });
        }
        let symbol = render_assertion_symbol(&claim.claim_id)?;
        let formula = parse_single_expression(&claim.formula)?;
        commands.push(format!("(assert (! {} :named {symbol}))", formula.render()));
        ids.push(claim.claim_id.clone());
    }
    Ok(finalize_prepared(commands, ids))
}

/// Validate and canonicalize the script input form.
pub fn prepare_script(script: &str) -> Result<PreparedScript, SmtError> {
    let expressions = parse_expressions(script)?;
    if expressions.is_empty() {
        return Err(SmtError::InvalidInput {
            message: "script form requires at least one command".to_string(),
        });
    }

    let mut commands = Vec::new();
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    let mut generated_index = 0usize;
    for expression in expressions {
        let list = expression
            .as_list()
            .ok_or_else(|| SmtError::MalformedScript {
                message: "every top-level form must be a command list".to_string(),
            })?;
        let command =
            list.first()
                .and_then(SExpr::as_atom)
                .ok_or_else(|| SmtError::MalformedScript {
                    message: "command head must be a symbol".to_string(),
                })?;
        if !ALLOWED_COMMANDS.contains(&command) {
            return Err(SmtError::DisallowedCommand {
                command: command.to_string(),
            });
        }
        if command != "assert" {
            commands.push(expression.render());
            continue;
        }
        if list.len() != 2 {
            return Err(SmtError::MalformedScript {
                message: "assert expects exactly one formula".to_string(),
            });
        }

        generated_index += 1;
        let generated = format!("assertion_{generated_index:04}");
        let (id, rendered) = name_script_assertion(&list[1], &generated)?;
        if !seen.insert(id.clone()) {
            return Err(SmtError::DuplicateAssertionId { assertion_id: id });
        }
        ids.push(id);
        commands.push(rendered);
    }

    Ok(finalize_prepared(commands, ids))
}

/// Probe `--version`; the exact first nonempty line is stored in receipts.
pub fn probe_version(config: &SmtBackendConfig) -> Result<String, SmtError> {
    probe_version_controlled(config, &never_cancelled)
}

fn probe_version_controlled(
    config: &SmtBackendConfig,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<String, SmtError> {
    if let Some(reason) = cancellation() {
        return Err(SmtError::Cancelled { reason });
    }
    let mut child = Command::new(&config.binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| SmtError::Spawn {
            binary: config.binary.clone(),
            source,
        })?;
    let deadline = Instant::now() + VERSION_PROBE_TIMEOUT;
    match wait_until(&mut child, deadline, cancellation)? {
        WaitResult::Exited(_) => {}
        WaitResult::TimedOut => {
            terminate_child(&mut child);
            return Err(SmtError::VersionProbe {
                binary: config.binary.clone(),
                message: format!("timed out after {} ms", VERSION_PROBE_TIMEOUT.as_millis()),
            });
        }
        WaitResult::Cancelled(reason) => {
            terminate_child(&mut child);
            return Err(SmtError::Cancelled { reason });
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|source| SmtError::VersionProbe {
            binary: config.binary.clone(),
            message: source.to_string(),
        })?;
    if !output.status.success() {
        return Err(SmtError::VersionProbe {
            binary: config.binary.clone(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string();
    if version.is_empty() {
        return Err(SmtError::VersionProbe {
            binary: config.binary.clone(),
            message: "empty version output".to_string(),
        });
    }
    Ok(version)
}

/// Execute one interactive check-sat dialogue over solver stdin/stdout.
pub fn run_dialogue(
    config: &SmtBackendConfig,
    script: &PreparedScript,
) -> Result<SmtOutcome, SmtError> {
    run_dialogue_controlled(config, script, &never_cancelled)
}

/// Execute one interactive dialogue while polling a host-owned cancellation
/// boundary. A cancellation terminates and reaps the native solver before the
/// function returns a typed terminal outcome.
pub fn run_dialogue_controlled(
    config: &SmtBackendConfig,
    script: &PreparedScript,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<SmtOutcome, SmtError> {
    if config.time_limit_ms == 0 {
        return Err(SmtError::InvalidConfig {
            message: "time_limit_ms must be greater than zero".to_string(),
        });
    }

    let backend_version = match probe_version_controlled(config, cancellation) {
        Ok(version) => version,
        Err(SmtError::Cancelled { reason }) => return Ok(cancelled_outcome(reason)),
        Err(error) => return Err(error),
    };
    let backend = backend_id(&config.binary, &backend_version).ok_or_else(|| {
        SmtError::UnsupportedBackend {
            binary: config.binary.clone(),
            version: backend_version.clone(),
        }
    })?;
    if let Some(reason) = cancellation() {
        return Ok(cancelled_outcome(reason));
    }
    let mut child = SolverChild::new(
        Command::new(&config.binary)
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| SmtError::Spawn {
                binary: config.binary.clone(),
                source,
            })?,
    );
    let stdin = child.stdin.take().ok_or_else(|| SmtError::Protocol {
        message: "solver stdin pipe was not created".to_string(),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| SmtError::Protocol {
        message: "solver stdout pipe was not created".to_string(),
    })?;
    let stderr = child.stderr.take().ok_or_else(|| SmtError::Protocol {
        message: "solver stderr pipe was not created".to_string(),
    })?;
    let stdout_rx = spawn_line_reader(stdout);
    let stderr_reader = spawn_byte_reader(stderr);
    let deadline = Instant::now() + Duration::from_millis(config.time_limit_ms);
    let mut stdin = Some(stdin);

    macro_rules! write_before_deadline {
        ($bytes:expr, $stage:literal) => {{
            let current = stdin
                .take()
                .expect("solver stdin remains present until the dialogue exits");
            match write_solver_until(current, $bytes, $stage, deadline, cancellation) {
                Ok(next) => stdin = Some(next),
                Err(TimedWriteError::Timeout) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Ok(outcome(
                        SmtStatus::Timeout,
                        backend.clone(),
                        backend_version.clone(),
                    ));
                }
                Err(TimedWriteError::Io(error)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Err(SmtError::Io {
                        stage: $stage,
                        source: error,
                    });
                }
                Err(TimedWriteError::Cancelled(reason)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Ok(cancelled_outcome(reason));
                }
            }
        }};
    }

    let dialogue = render_dialogue_prefix(&backend, config, script);
    write_before_deadline!(dialogue.into_bytes(), "write dialogue prefix");
    write_before_deadline!(b"(check-sat)\n".to_vec(), "write check-sat");

    let initial = match read_status(&stdout_rx, deadline, cancellation) {
        Ok(status) => status,
        Err(ReadResponseError::Timeout) => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Ok(outcome(SmtStatus::Timeout, backend, backend_version));
        }
        Err(ReadResponseError::Eof) => {
            return finish_early_exit(
                &mut child,
                stderr_reader,
                deadline,
                backend,
                backend_version,
                cancellation,
            )
        }
        Err(ReadResponseError::Io(message)) => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Err(SmtError::Protocol { message });
        }
        Err(ReadResponseError::Cancelled(reason)) => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Ok(cancelled_outcome(reason));
        }
    };

    let mut result = outcome(initial, backend.clone(), backend_version.clone());
    match initial {
        SmtStatus::Sat => {
            write_before_deadline!(b"(get-model)\n".to_vec(), "write get-model");
            match read_sexpr_response(&stdout_rx, deadline, cancellation) {
                Ok(response) if response.trim_start().starts_with("(error") => {
                    result.status = SmtStatus::Invalid;
                }
                Ok(response) => result.model = Some(parse_model(&response)?),
                Err(ReadResponseError::Timeout) => result.status = SmtStatus::Timeout,
                // The solver answered `sat`, then closed stdout, so the model never
                // arrived. That absence is nobody's rejection, and the child is
                // killed here, so its exit code would report our termination rather
                // than a fault of the backend's. Name the reply that went missing.
                Err(ReadResponseError::Eof) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Err(SmtError::Protocol {
                        message: "solver closed stdout before the model reply".to_string(),
                    });
                }
                Err(ReadResponseError::Io(message)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Err(SmtError::Protocol { message });
                }
                Err(ReadResponseError::Cancelled(reason)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Ok(cancelled_outcome(reason));
                }
            }
        }
        SmtStatus::Unsat => {
            write_before_deadline!(b"(get-unsat-core)\n".to_vec(), "write get-unsat-core");
            match read_sexpr_response(&stdout_rx, deadline, cancellation) {
                Ok(response) if response.trim_start().starts_with("(error") => {
                    result.status = SmtStatus::Invalid;
                }
                Ok(response) => result.core = parse_core(&response, script.assertion_ids())?,
                Err(ReadResponseError::Timeout) => result.status = SmtStatus::Timeout,
                // As for the model: a core that never arrived is not a rejection,
                // and the support it would have named stays unattributed.
                Err(ReadResponseError::Eof) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Err(SmtError::Protocol {
                        message: "solver closed stdout before the unsat core reply".to_string(),
                    });
                }
                Err(ReadResponseError::Io(message)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Err(SmtError::Protocol { message });
                }
                Err(ReadResponseError::Cancelled(reason)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Ok(cancelled_outcome(reason));
                }
            }
        }
        SmtStatus::Unknown => {
            write_before_deadline!(
                b"(get-info :reason-unknown)\n".to_vec(),
                "write reason-unknown query"
            );
            match read_sexpr_response(&stdout_rx, deadline, cancellation) {
                Ok(reason) if is_timeout_reason(&reason) => result.status = SmtStatus::Timeout,
                Ok(_) => {}
                Err(ReadResponseError::Timeout) => result.status = SmtStatus::Timeout,
                // The backend already answered `unknown`, which is what this
                // verdict attributes to. A missing explanation enriches nothing, so
                // the reply stands rather than becoming a fault.
                Err(ReadResponseError::Eof) => {}
                Err(ReadResponseError::Io(message)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Err(SmtError::Protocol { message });
                }
                Err(ReadResponseError::Cancelled(reason)) => {
                    terminate_child(&mut child);
                    let _ = stderr_reader.join();
                    return Ok(cancelled_outcome(reason));
                }
            }
        }
        SmtStatus::Timeout | SmtStatus::Cancelled | SmtStatus::Invalid => {}
    }

    if result.status == SmtStatus::Timeout {
        terminate_child(&mut child);
        let _ = stderr_reader.join();
        return Ok(result);
    }

    let Some(current) = stdin.take() else {
        return Err(SmtError::Protocol {
            message: "solver stdin disappeared before exit".to_string(),
        });
    };
    match write_solver_until(
        current,
        b"(exit)\n".to_vec(),
        "write exit",
        deadline,
        cancellation,
    ) {
        Ok(next) => drop(next),
        Err(TimedWriteError::Timeout) => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Ok(result);
        }
        Err(TimedWriteError::Io(_)) => {}
        Err(TimedWriteError::Cancelled(reason)) => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Ok(cancelled_outcome(reason));
        }
    }
    let exit = wait_until(&mut child, deadline, cancellation)?;
    match exit {
        WaitResult::TimedOut => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Ok(result);
        }
        WaitResult::Cancelled(reason) => {
            terminate_child(&mut child);
            let _ = stderr_reader.join();
            return Ok(cancelled_outcome(reason));
        }
        WaitResult::Exited(_) => {}
    }
    let stderr = join_byte_reader(stderr_reader, "stderr")?;
    match exit {
        WaitResult::TimedOut => unreachable!("timeout returned before joining stderr"),
        WaitResult::Cancelled(_) => unreachable!("cancellation returned before joining stderr"),
        WaitResult::Exited(status) if status.success() => Ok(result),
        // A solver that rejected the problem may also exit nonzero. Its reply is
        // still its own, so the outcome stays an attributed `invalid` rather than
        // becoming an exit fault.
        WaitResult::Exited(_status) if result.status == SmtStatus::Invalid => Ok(result),
        WaitResult::Exited(status) => Err(SmtError::SolverExit {
            code: status.code(),
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        }),
    }
}

fn outcome(status: SmtStatus, backend: String, backend_version: String) -> SmtOutcome {
    SmtOutcome {
        status,
        model: None,
        core: Vec::new(),
        backend,
        backend_version,
        cancellation_reason: None,
    }
}

fn cancelled_outcome(reason: String) -> SmtOutcome {
    SmtOutcome {
        status: SmtStatus::Cancelled,
        model: None,
        core: Vec::new(),
        backend: String::new(),
        backend_version: String::new(),
        cancellation_reason: Some(reason),
    }
}

fn never_cancelled() -> Option<String> {
    None
}

fn finalize_prepared(commands: Vec<String>, assertion_ids: Vec<String>) -> PreparedScript {
    let mut body = commands.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    let digest = Sha256::digest(body.as_bytes());
    PreparedScript {
        body,
        assertion_ids,
        formula_hash: format!("sha256:{digest:x}"),
    }
}

fn name_script_assertion(formula: &SExpr, generated: &str) -> Result<(String, String), SmtError> {
    if let Some(annotation) = formula.as_list() {
        if annotation.first().and_then(SExpr::as_atom) == Some("!") {
            let mut index = 2usize;
            while index < annotation.len() {
                if annotation[index].as_atom() == Some(":named") {
                    let raw_id = annotation
                        .get(index + 1)
                        .and_then(SExpr::as_atom)
                        .ok_or_else(|| SmtError::MalformedScript {
                            message: ":named must be followed by a symbol".to_string(),
                        })?;
                    let id = normalize_symbol(raw_id)?;
                    return Ok((id, format!("(assert {})", formula.render())));
                }
                index += 1;
            }
        }
    }
    Ok((
        generated.to_string(),
        format!("(assert (! {} :named {generated}))", formula.render()),
    ))
}

fn render_assertion_symbol(id: &str) -> Result<String, SmtError> {
    if id.is_empty() || id.contains('|') || id.contains('\\') || id.chars().any(char::is_control) {
        return Err(SmtError::InvalidAssertionId {
            assertion_id: id.to_string(),
        });
    }
    let simple = id.chars().enumerate().all(|(index, character)| {
        is_simple_symbol_character(character) && (index > 0 || !character.is_ascii_digit())
    });
    let reserved = matches!(
        id,
        "true"
            | "false"
            | "let"
            | "forall"
            | "exists"
            | "match"
            | "par"
            | "_"
            | "!"
            | "as"
            | "BINARY"
            | "DECIMAL"
            | "HEXADECIMAL"
            | "NUMERAL"
            | "STRING"
    );
    if simple && !reserved {
        Ok(id.to_string())
    } else {
        Ok(format!("|{id}|"))
    }
}

fn is_simple_symbol_character(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '~' | '!'
                | '@'
                | '$'
                | '%'
                | '^'
                | '&'
                | '*'
                | '_'
                | '-'
                | '+'
                | '='
                | '<'
                | '>'
                | '.'
                | '?'
                | '/'
        )
}

fn normalize_symbol(raw: &str) -> Result<String, SmtError> {
    if raw.starts_with('|') && raw.ends_with('|') && raw.len() >= 2 {
        let id = &raw[1..raw.len() - 1];
        if id.contains('|') || id.contains('\\') {
            return Err(SmtError::InvalidAssertionId {
                assertion_id: raw.to_string(),
            });
        }
        Ok(id.to_string())
    } else {
        render_assertion_symbol(raw)?;
        Ok(raw.to_string())
    }
}

fn render_dialogue_prefix(
    backend: &str,
    config: &SmtBackendConfig,
    script: &PreparedScript,
) -> String {
    let mut options = vec![
        "(set-option :produce-unsat-cores true)".to_string(),
        "(set-option :produce-models true)".to_string(),
    ];
    if backend == "z3" {
        options.extend([
            format!("(set-option :timeout {})", config.time_limit_ms),
            format!("(set-option :random-seed {})", config.seed),
            format!("(set-option :smt.random_seed {})", config.seed),
            "(set-option :smt.threads 1)".to_string(),
        ]);
    } else {
        options.extend([
            format!("(set-option :tlimit-per {})", config.time_limit_ms),
            format!("(set-option :seed {})", config.seed),
            "(set-option :portfolio-jobs 1)".to_string(),
            "(set-option :minimal-unsat-cores true)".to_string(),
        ]);
    }
    let mut dialogue = options.join("\n");
    dialogue.push('\n');
    dialogue.push_str(script.body());
    dialogue
}

fn backend_id(binary: &Path, version: &str) -> Option<String> {
    let binary = binary_name(binary);
    let version_lower = version.to_ascii_lowercase();
    if binary.contains("z3") || version_lower.contains("z3") {
        Some("z3".to_string())
    } else if binary.contains("cvc5") || version_lower.contains("cvc5") {
        Some("cvc5".to_string())
    } else {
        None
    }
}

fn binary_name(binary: &Path) -> String {
    binary
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn find_binary(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 && is_executable_file(candidate) {
        return Some(candidate.to_path_buf());
    }
    env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|directory| directory.join(name))
            .find(|candidate| is_executable_file(candidate))
    })
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

enum TimedWriteError {
    Timeout,
    Cancelled(String),
    Io(io::Error),
}

fn write_solver_until(
    mut stdin: ChildStdin,
    bytes: Vec<u8>,
    _stage: &'static str,
    deadline: Instant,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<ChildStdin, TimedWriteError> {
    if let Some(reason) = cancellation() {
        return Err(TimedWriteError::Cancelled(reason));
    }
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = stdin.write_all(&bytes).and_then(|()| stdin.flush());
        let _ = sender.send((stdin, result));
    });
    loop {
        if let Some(reason) = cancellation() {
            return Err(TimedWriteError::Cancelled(reason));
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(TimedWriteError::Timeout)?;
        match receiver.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok((stdin, Ok(()))) => return Ok(stdin),
            Ok((_stdin, Err(error))) => return Err(TimedWriteError::Io(error)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(TimedWriteError::Io(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "solver stdin writer disconnected",
                )))
            }
        }
    }
}

enum ReaderEvent {
    Line(String),
    Io(String),
    Eof,
}

fn spawn_line_reader<R>(reader: R) -> Receiver<ReaderEvent>
where
    R: Read + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = sender.send(ReaderEvent::Eof);
                    break;
                }
                Ok(_) => {
                    if sender.send(ReaderEvent::Line(line)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.send(ReaderEvent::Io(error.to_string()));
                    break;
                }
            }
        }
    });
    receiver
}

fn spawn_byte_reader<R>(mut reader: R) -> thread::JoinHandle<io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut output = Vec::new();
        reader.read_to_end(&mut output)?;
        Ok(output)
    })
}

fn join_byte_reader(
    reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    name: &'static str,
) -> Result<Vec<u8>, SmtError> {
    reader
        .join()
        .map_err(|_| SmtError::Protocol {
            message: format!("{name} reader panicked"),
        })?
        .map_err(|source| SmtError::Io {
            stage: "read solver pipe",
            source,
        })
}

#[derive(Debug)]
enum ReadResponseError {
    Timeout,
    Cancelled(String),
    Eof,
    Io(String),
}

fn read_status(
    receiver: &Receiver<ReaderEvent>,
    deadline: Instant,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<SmtStatus, ReadResponseError> {
    loop {
        let line = read_line(receiver, deadline, cancellation)?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "success" {
            continue;
        }
        return Ok(match trimmed {
            "sat" => SmtStatus::Sat,
            "unsat" => SmtStatus::Unsat,
            "unknown" => SmtStatus::Unknown,
            "timeout" => SmtStatus::Timeout,
            _ if trimmed.starts_with("(error") || trimmed == "unsupported" => SmtStatus::Invalid,
            _ => {
                return Err(ReadResponseError::Io(format!(
                    "unexpected check-sat response `{trimmed}`"
                )))
            }
        });
    }
}

fn read_sexpr_response(
    receiver: &Receiver<ReaderEvent>,
    deadline: Instant,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<String, ReadResponseError> {
    let mut response = String::new();
    loop {
        let line = read_line(receiver, deadline, cancellation)?;
        let trimmed = line.trim();
        if response.is_empty() && (trimmed.is_empty() || trimmed == "success") {
            continue;
        }
        response.push_str(&line);
        if expression_is_complete(&response) {
            return Ok(response);
        }
    }
}

fn read_line(
    receiver: &Receiver<ReaderEvent>,
    deadline: Instant,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<String, ReadResponseError> {
    loop {
        if let Some(reason) = cancellation() {
            return Err(ReadResponseError::Cancelled(reason));
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(ReadResponseError::Timeout)?;
        match receiver.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(ReaderEvent::Line(line)) => return Ok(line),
            Ok(ReaderEvent::Io(message)) => return Err(ReadResponseError::Io(message)),
            Ok(ReaderEvent::Eof) => return Err(ReadResponseError::Eof),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(ReadResponseError::Eof),
        }
    }
}

fn expression_is_complete(input: &str) -> bool {
    parse_expressions(input)
        .map(|expressions| expressions.len() == 1)
        .unwrap_or(false)
}

enum WaitResult {
    Exited(ExitStatus),
    TimedOut,
    Cancelled(String),
}

fn wait_until(
    child: &mut Child,
    deadline: Instant,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<WaitResult, SmtError> {
    loop {
        if let Some(reason) = cancellation() {
            return Ok(WaitResult::Cancelled(reason));
        }
        match child.try_wait().map_err(|source| SmtError::Io {
            stage: "wait",
            source,
        })? {
            Some(status) => return Ok(WaitResult::Exited(status)),
            None if Instant::now() >= deadline => return Ok(WaitResult::TimedOut),
            None => thread::sleep(POLL_INTERVAL),
        }
    }
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn finish_early_exit(
    child: &mut Child,
    stderr_reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    deadline: Instant,
    backend: String,
    backend_version: String,
    cancellation: &dyn Fn() -> Option<String>,
) -> Result<SmtOutcome, SmtError> {
    let status = match wait_until(child, deadline, cancellation)? {
        WaitResult::Exited(status) => status,
        WaitResult::TimedOut => {
            terminate_child(child);
            let _ = stderr_reader.join();
            return Ok(outcome(SmtStatus::Timeout, backend, backend_version));
        }
        WaitResult::Cancelled(reason) => {
            terminate_child(child);
            let _ = stderr_reader.join();
            return Ok(cancelled_outcome(reason));
        }
    };
    let stderr = join_byte_reader(stderr_reader, "stderr")?;
    // No check-sat reply ever reached us, so the dialogue attributes nothing to
    // the probed version: whether the process exited cleanly or crashed, its exit
    // is the observed cause of the missing answer and the only grounded
    // explanation available. Report it as a fault rather than an `invalid` reply
    // a caller would have to read as the solver refusing the problem.
    Err(SmtError::SolverExit {
        code: status.code(),
        stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
    })
}

struct SolverChild {
    child: Child,
}

impl SolverChild {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Deref for SolverChild {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

impl DerefMut for SolverChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl Drop for SolverChild {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn is_timeout_reason(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("timeout")
        || reason.contains("resourceout")
        || reason.contains("resource limit")
        || reason.contains("time limit")
}

fn parse_core(response: &str, assertion_ids: &[String]) -> Result<Vec<String>, SmtError> {
    let expression = parse_single_expression(response)?;
    let values = expression.as_list().ok_or_else(|| SmtError::Protocol {
        message: "unsat core response was not a list".to_string(),
    })?;
    let mut returned = BTreeSet::new();
    for value in values {
        let raw = value.as_atom().ok_or_else(|| SmtError::Protocol {
            message: "unsat core contained a non-symbol value".to_string(),
        })?;
        returned.insert(normalize_symbol(raw)?);
    }
    let known: BTreeSet<&str> = assertion_ids.iter().map(String::as_str).collect();
    if let Some(unknown) = returned.iter().find(|id| !known.contains(id.as_str())) {
        return Err(SmtError::Protocol {
            message: format!("unsat core referenced unknown assertion `{unknown}`"),
        });
    }
    Ok(assertion_ids
        .iter()
        .filter(|id| returned.contains(id.as_str()))
        .cloned()
        .collect())
}

fn parse_model(response: &str) -> Result<Value, SmtError> {
    let expression = parse_single_expression(response)?;
    let mut bindings = Map::new();
    collect_model_bindings(&expression, &mut bindings);
    Ok(json!({
        "smtlib": expression.render(),
        "bindings": bindings,
    }))
}

fn collect_model_bindings(expression: &SExpr, bindings: &mut Map<String, Value>) {
    let Some(values) = expression.as_list() else {
        return;
    };
    if values.first().and_then(SExpr::as_atom) == Some("define-fun") && values.len() >= 5 {
        if let Some(name) = values[1].as_atom() {
            let args = values[2].as_list().unwrap_or_default();
            let value = json!({
                "arguments": args.iter().map(SExpr::to_json).collect::<Vec<_>>(),
                "sort": values[3].render(),
                "value": values[4].to_json(),
            });
            bindings.insert(name.trim_matches('|').to_string(), value);
        }
    }
    for value in values {
        collect_model_bindings(value, bindings);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SExpr {
    Atom(String),
    List(Vec<SExpr>),
}

impl SExpr {
    fn as_atom(&self) -> Option<&str> {
        match self {
            Self::Atom(atom) => Some(atom),
            Self::List(_) => None,
        }
    }

    fn as_list(&self) -> Option<&[SExpr]> {
        match self {
            Self::Atom(_) => None,
            Self::List(values) => Some(values),
        }
    }

    fn render(&self) -> String {
        match self {
            Self::Atom(atom) => atom.clone(),
            Self::List(values) => format!(
                "({})",
                values
                    .iter()
                    .map(Self::render)
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::List(values) => Value::Array(values.iter().map(Self::to_json).collect()),
            Self::Atom(atom) if atom == "true" => Value::Bool(true),
            Self::Atom(atom) if atom == "false" => Value::Bool(false),
            Self::Atom(atom) => {
                if let Ok(integer) = atom.parse::<i64>() {
                    Value::from(integer)
                } else if let Ok(integer) = atom.parse::<u64>() {
                    Value::from(integer)
                } else if let Some(number) = atom
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                {
                    Value::Number(number)
                } else {
                    Value::String(unquote_smt_string(atom))
                }
            }
        }
    }
}

fn unquote_smt_string(atom: &str) -> String {
    if atom.starts_with('"') && atom.ends_with('"') && atom.len() >= 2 {
        atom[1..atom.len() - 1].replace("\"\"", "\"")
    } else if atom.starts_with('|') && atom.ends_with('|') && atom.len() >= 2 {
        atom[1..atom.len() - 1].to_string()
    } else {
        atom.to_string()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Token {
    Open,
    Close,
    Atom(String),
}

fn parse_single_expression(input: &str) -> Result<SExpr, SmtError> {
    let mut expressions = parse_expressions(input)?;
    if expressions.len() != 1 {
        return Err(SmtError::MalformedScript {
            message: format!("expected one expression, found {}", expressions.len()),
        });
    }
    Ok(expressions.remove(0))
}

fn parse_expressions(input: &str) -> Result<Vec<SExpr>, SmtError> {
    const MAX_SEXPR_DEPTH: usize = 256;

    let tokens = tokenize(input)?;
    let mut stack: Vec<Vec<SExpr>> = Vec::new();
    let mut expressions = Vec::new();
    for token in tokens {
        match token {
            Token::Open => {
                if stack.len() >= MAX_SEXPR_DEPTH {
                    return Err(SmtError::MalformedScript {
                        message: format!(
                            "S-expression nesting exceeds the limit of {MAX_SEXPR_DEPTH}"
                        ),
                    });
                }
                stack.push(Vec::new());
            }
            Token::Close => {
                let values = stack.pop().ok_or_else(|| SmtError::MalformedScript {
                    message: "unexpected closing parenthesis".to_string(),
                })?;
                let expression = SExpr::List(values);
                if let Some(parent) = stack.last_mut() {
                    parent.push(expression);
                } else {
                    expressions.push(expression);
                }
            }
            Token::Atom(atom) => {
                let expression = SExpr::Atom(atom);
                if let Some(parent) = stack.last_mut() {
                    parent.push(expression);
                } else {
                    expressions.push(expression);
                }
            }
        }
    }
    if !stack.is_empty() {
        return Err(SmtError::MalformedScript {
            message: "unclosed parenthesis".to_string(),
        });
    }
    Ok(expressions)
}

fn tokenize(input: &str) -> Result<Vec<Token>, SmtError> {
    let characters: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < characters.len() {
        match characters[index] {
            character if character.is_whitespace() => index += 1,
            ';' => {
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
            }
            '(' => {
                tokens.push(Token::Open);
                index += 1;
            }
            ')' => {
                tokens.push(Token::Close);
                index += 1;
            }
            '"' => {
                let start = index;
                index += 1;
                let mut closed = false;
                while index < characters.len() {
                    if characters[index] == '"' {
                        if characters.get(index + 1) == Some(&'"') {
                            index += 2;
                        } else {
                            index += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        index += 1;
                    }
                }
                if !closed {
                    return Err(SmtError::MalformedScript {
                        message: "unterminated string literal".to_string(),
                    });
                }
                tokens.push(Token::Atom(characters[start..index].iter().collect()));
            }
            '|' => {
                let start = index;
                index += 1;
                while index < characters.len() && characters[index] != '|' {
                    if characters[index] == '\\' {
                        return Err(SmtError::MalformedScript {
                            message: "backslash is not allowed in a quoted symbol".to_string(),
                        });
                    }
                    index += 1;
                }
                if index == characters.len() {
                    return Err(SmtError::MalformedScript {
                        message: "unterminated quoted symbol".to_string(),
                    });
                }
                index += 1;
                tokens.push(Token::Atom(characters[start..index].iter().collect()));
            }
            _ => {
                let start = index;
                while index < characters.len()
                    && !characters[index].is_whitespace()
                    && !matches!(characters[index], '(' | ')' | ';')
                {
                    index += 1;
                }
                tokens.push(Token::Atom(characters[start..index].iter().collect()));
            }
        }
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn claim_set_names_every_assertion_and_hashes_canonical_body() {
        let claims = vec![
            SmtClaim {
                claim_id: "claim-a".to_string(),
                formula: "(= 1 1)".to_string(),
            },
            SmtClaim {
                claim_id: "claim with space".to_string(),
                formula: "(not (= 1 2))".to_string(),
            },
        ];
        let prepared = prepare_claims(&claims).unwrap();
        assert_eq!(
            prepared.body(),
            "(assert (! (= 1 1) :named claim-a))\n(assert (! (not (= 1 2)) :named |claim with space|))\n"
        );
        assert_eq!(prepared.assertion_ids(), &["claim-a", "claim with space"]);
        assert!(prepared.formula_hash().starts_with("sha256:"));
        assert_eq!(prepared, prepare_claims(&claims).unwrap());
    }

    #[test]
    fn script_whitelist_names_assertions() {
        let prepared = prepare_script(
            "(set-logic QF_LIA)\n\
             (declare-const x Int)\n\
             (assert (> x 0))\n\
             (assert (! (< x 5) :named upper-bound))",
        )
        .unwrap();
        assert!(prepared
            .body()
            .contains("(assert (! (> x 0) :named assertion_0001))"));
        assert!(prepared
            .body()
            .contains("(assert (! (< x 5) :named upper-bound))"));
        assert_eq!(prepared.assertion_ids(), &["assertion_0001", "upper-bound"]);
    }

    #[test]
    fn script_rejects_disallowed_command_by_name() {
        for command in ["(set-option :timeout 1)", "(check-sat)", "(get-model)"] {
            let error = prepare_script(command).unwrap_err();
            assert!(matches!(error, SmtError::DisallowedCommand { .. }));
        }
    }

    #[test]
    fn parser_rejects_excessive_s_expression_depth() {
        let nested = format!("{}true{}", "(".repeat(257), ")".repeat(257));
        assert!(matches!(
            parse_single_expression(&nested),
            Err(SmtError::MalformedScript { ref message })
                if message.contains("nesting exceeds")
        ));
        let accepted = format!("{}true{}", "(".repeat(256), ")".repeat(256));
        assert!(parse_single_expression(&accepted).is_ok());
    }

    #[test]
    fn input_forms_accept_transparent_array_string_and_object_wrappers() {
        let claims = json!([{ "claim_id": "c1", "formula": "true" }]);
        assert_eq!(
            prepare_input(&claims).unwrap(),
            prepare_input(&json!({ "claims": claims })).unwrap()
        );
        assert_eq!(
            prepare_input(&json!("(assert true)")).unwrap(),
            prepare_input(&json!({ "script": "(assert true)" })).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn scripted_unsat_dialogue_injects_controls_and_canonicalizes_core() {
        let fake = FakeSolver::new(
            "Z3 version 4.13.3 - 64 bit",
            "unsat",
            "(claim-b claim-a)",
            None,
        );
        let prepared = prepare_claims(&[
            SmtClaim {
                claim_id: "claim-a".to_string(),
                formula: "true".to_string(),
            },
            SmtClaim {
                claim_id: "claim-b".to_string(),
                formula: "false".to_string(),
            },
        ])
        .unwrap();
        let config = fake.config(250, 17);
        let first = run_dialogue(&config, &prepared).unwrap();
        let second = run_dialogue(&config, &prepared).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.status, SmtStatus::Unsat);
        assert_eq!(first.core, vec!["claim-a", "claim-b"]);
        assert_eq!(first.backend, "z3");
        assert_eq!(first.backend_version, "Z3 version 4.13.3 - 64 bit");

        let transcript = fs::read_to_string(&fake.transcript).unwrap();
        assert!(transcript.contains("(set-option :produce-unsat-cores true)"));
        assert!(transcript.contains("(set-option :produce-models true)"));
        assert!(transcript.contains("(set-option :timeout 250)"));
        assert!(transcript.contains("(set-option :random-seed 17)"));
        assert!(transcript.contains("(set-option :smt.random_seed 17)"));
        assert!(transcript.contains("(set-option :smt.threads 1)"));
        assert!(transcript.contains("(get-unsat-core)"));
        assert!(!transcript.contains("(get-model)"));
    }

    #[cfg(unix)]
    #[test]
    fn scripted_sat_dialogue_parses_concrete_model_bindings() {
        let fake = FakeSolver::new(
            "This is cvc5 version 1.3.1",
            "sat",
            "(model (define-fun x () Int 7) (define-fun ok () Bool true))",
            None,
        );
        let prepared = prepare_script("(declare-const x Int) (assert (> x 0))").unwrap();
        let result = run_dialogue(&fake.config(300, 23), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Sat);
        assert_eq!(result.backend, "cvc5");
        let model = result.model.unwrap();
        assert_eq!(model["bindings"]["x"]["value"], json!(7));
        assert_eq!(model["bindings"]["ok"]["value"], json!(true));
        let transcript = fs::read_to_string(&fake.transcript).unwrap();
        assert!(transcript.contains("(set-option :tlimit-per 300)"));
        assert!(transcript.contains("(set-option :seed 23)"));
        assert!(transcript.contains("(set-option :portfolio-jobs 1)"));
        assert!(transcript.contains("(set-option :minimal-unsat-cores true)"));
        assert!(transcript.contains("(get-model)"));
    }

    #[cfg(unix)]
    #[test]
    fn solver_reported_timeout_and_supervisor_timeout_share_status() {
        let prepared = prepare_script("(assert true)").unwrap();
        let reported = FakeSolver::new(
            "Z3 version 4.13.3",
            "unknown",
            "(:reason-unknown \"timeout\")",
            None,
        );
        let result = run_dialogue(&reported.config(250, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Timeout);

        let wedged = FakeSolver::new("Z3 version 4.13.3", "", "", Some("wedge"));
        let started = Instant::now();
        let result = run_dialogue(&wedged.config(30, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn version_probe_terminates_a_wedged_backend() {
        let solver = FakeSolver::new("fake 1.0", "sat", "()", Some("version_wedge"));
        let started = Instant::now();

        let error = probe_version(&solver.config(5_000, 0)).unwrap_err();

        assert!(
            matches!(&error, SmtError::VersionProbe { message, .. } if message.starts_with("timed out after")),
            "{error:?}",
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[test]
    fn dialogue_timeout_covers_a_backend_that_never_drains_stdin() {
        let solver = FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("reader_wedge"));
        let prepared = PreparedScript {
            body: "(assert true)\n".repeat(200_000),
            assertion_ids: Vec::new(),
            formula_hash: "sha256:large-fixture".to_string(),
        };
        let started = Instant::now();

        let result = run_dialogue(&solver.config(30, 0), &prepared).unwrap();

        assert_eq!(result.status, SmtStatus::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn non_timeout_unknown_reason_remains_unknown() {
        let fake = FakeSolver::new(
            "Z3 version 4.13.3",
            "unknown",
            "(:reason-unknown \"incomplete\")",
            None,
        );
        let prepared = prepare_script("(assert true)").unwrap();
        let result = run_dialogue(&fake.config(250, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn solver_parse_failure_is_invalid_not_a_panic() {
        let fake = FakeSolver::new(
            "Z3 version 4.13.3",
            "(error \"invalid declaration\")",
            "",
            None,
        );
        let prepared = prepare_script("(assert true)").unwrap();
        let result = run_dialogue(&fake.config(250, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Invalid);
        // A rejection attributes to the solver that made it, so a caller can tell
        // this apart from a dialogue that never answered.
        assert_eq!(result.backend_version, "Z3 version 4.13.3");
        assert!(result.model.is_none());
        assert!(result.core.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn no_check_sat_answer_is_a_fault_not_an_invalid_reply() {
        let prepared = prepare_script("(assert true)").unwrap();

        // Exits cleanly without ever answering, so its status says nothing about
        // the problem and must not be read as a rejection of it.
        let silent = FakeSolver::new("Z3 version 4.13.3", "", "", Some("no_answer"));
        let error = run_dialogue(&silent.config(250, 1), &prepared).unwrap_err();
        assert!(
            matches!(&error, SmtError::SolverExit { code: Some(0), stderr } if stderr.is_empty()),
            "{error:?}",
        );
        assert_eq!(error.to_string(), "SMT backend exited with Some(0)");

        // The same dialogue after a crash that left a diagnostic: the diagnostic is
        // the observed cause of the missing answer.
        let crashed = FakeSolver::new("Z3 version 4.13.3", "", "", Some("crash"));
        let error = run_dialogue(&crashed.config(250, 1), &prepared).unwrap_err();
        assert!(
            matches!(&error, SmtError::SolverExit { code: Some(3), stderr }
                if stderr == "fake solver crashed"),
            "{error:?}",
        );
        assert_eq!(
            error.receipt_message(),
            "SMT backend exited with Some(3): fake solver crashed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_witness_reply_cut_short_is_a_fault_naming_the_reply() {
        let model = FakeSolver::new(
            "Z3 version 4.13.3",
            "sat",
            "(model (define-fun x () Bool",
            Some("truncated_witness"),
        );
        let prepared = prepare_script("(declare-const x Bool) (assert x)").unwrap();
        let error = run_dialogue(&model.config(250, 1), &prepared).unwrap_err();
        assert!(
            matches!(&error, SmtError::Protocol { message } if message == "solver closed stdout before the model reply"),
            "{error:?}",
        );

        let core = FakeSolver::new(
            "Z3 version 4.13.3",
            "unsat",
            "(claim-a",
            Some("truncated_witness"),
        );
        let prepared = prepare_claims(&[
            SmtClaim {
                claim_id: "claim-a".to_string(),
                formula: "true".to_string(),
            },
            SmtClaim {
                claim_id: "claim-b".to_string(),
                formula: "false".to_string(),
            },
        ])
        .unwrap();
        let error = run_dialogue(&core.config(250, 1), &prepared).unwrap_err();
        assert!(
            matches!(&error, SmtError::Protocol { message }
                if message == "solver closed stdout before the unsat core reply"),
            "{error:?}",
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_zero_time_limit_is_refused_before_any_process_starts() {
        let fake = FakeSolver::new("Z3 version 4.13.3", "sat", "()", None);
        let prepared = prepare_script("(assert true)").unwrap();
        let error = run_dialogue(&fake.config(0, 1), &prepared).unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid SMT config: time_limit_ms must be greater than zero"
        );
        assert!(!fake.transcript.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_backend_neither_z3_nor_cvc5_is_unsupported_after_its_probe() {
        let fake = FakeSolver::new("fake 1.0", "sat", "()", None);
        let prepared = prepare_script("(assert true)").unwrap();
        let error = run_dialogue(&fake.config(250, 1), &prepared).unwrap_err();
        assert!(
            matches!(&error, SmtError::UnsupportedBackend { version, .. } if version == "fake 1.0"),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "unsupported SMT backend {} (fake 1.0)",
                fake.binary.display()
            )
        );
        assert!(!fake.transcript.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_binary_is_a_spawn_error_with_its_source() {
        let config = SmtBackendConfig {
            binary: env::temp_dir().join("compute-offload-smt-no-such-solver"),
            args: Vec::new(),
            time_limit_ms: 250,
            seed: 1,
        };
        let prepared = prepare_script("(assert true)").unwrap();
        let error = run_dialogue(&config, &prepared).unwrap_err();
        assert!(matches!(error, SmtError::Spawn { .. }), "{error:?}");
        assert!(error
            .to_string()
            .starts_with(&format!("spawn SMT backend {}: ", config.binary.display())));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn version_probe_failures_name_what_the_probe_saw() {
        let failing = FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("version_fail"));
        let error = probe_version(&failing.config(250, 1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "probe SMT backend version {}: no version",
                failing.binary.display()
            )
        );
        assert!(std::error::Error::source(&error).is_none());

        let silent = FakeSolver::new("", "sat", "()", None);
        let error = probe_version(&silent.config(250, 1)).unwrap_err();
        assert!(
            matches!(&error, SmtError::VersionProbe { message, .. } if message == "empty version output"),
            "{error:?}"
        );

        let padded = FakeSolver::new("  Z3 version 4.13.3  ", "sat", "()", None);
        assert_eq!(
            probe_version(&padded.config(250, 1)).unwrap(),
            "Z3 version 4.13.3"
        );
    }

    #[cfg(unix)]
    #[test]
    fn follow_up_rejections_are_attributed_invalid_replies() {
        let model = FakeSolver::new(
            "Z3 version 4.13.3",
            "sat",
            "(error \"model generation is off\")",
            None,
        );
        let prepared = prepare_script("(declare-const x Bool) (assert x)").unwrap();
        let result = run_dialogue(&model.config(250, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Invalid);
        assert_eq!(result.backend_version, "Z3 version 4.13.3");
        assert!(result.model.is_none());
        assert!(fs::read_to_string(&model.transcript)
            .unwrap()
            .contains("(exit)"));

        let core = FakeSolver::new(
            "Z3 version 4.13.3",
            "unsat",
            "  (error \"unsat core generation is off\")",
            None,
        );
        let result = run_dialogue(&core.config(250, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Invalid);
        assert!(result.core.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn malformed_witnesses_are_protocol_faults() {
        let prepared = prepare_claims(&[SmtClaim {
            claim_id: "claim-a".to_string(),
            formula: "false".to_string(),
        }])
        .unwrap();
        for (payload, message) in [
            (
                "(claim-z)",
                "unsat core referenced unknown assertion `claim-z`",
            ),
            ("((claim-a))", "unsat core contained a non-symbol value"),
            ("claim-a", "unsat core response was not a list"),
        ] {
            let fake = FakeSolver::new("Z3 version 4.13.3", "unsat", payload, None);
            let error = run_dialogue(&fake.config(250, 1), &prepared).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("invalid SMT response: {message}")
            );
        }
        let quoted = FakeSolver::new("Z3 version 4.13.3", "unsat", "(|claim-a|)", None);
        let result = run_dialogue(&quoted.config(250, 1), &prepared).unwrap();
        assert_eq!(result.core, vec!["claim-a"]);

        let fake = FakeSolver::new("Z3 version 4.13.3", "maybe", "", None);
        let error = run_dialogue(&fake.config(250, 1), &prepared).unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid SMT response: unexpected check-sat response `maybe`"
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_sat_answers_map_to_their_status() {
        let prepared = prepare_script("(assert true)").unwrap();
        for (answer, status) in [
            ("timeout", SmtStatus::Timeout),
            ("unsupported", SmtStatus::Invalid),
        ] {
            let fake = FakeSolver::new("Z3 version 4.13.3", answer, "", None);
            let result = run_dialogue(&fake.config(250, 1), &prepared).unwrap();
            assert_eq!(result.status, status, "{answer}");
            assert_eq!(result.backend, "z3");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_exit_fault_follows_an_accepted_reply_but_not_a_rejection() {
        let prepared = prepare_script("(assert true)").unwrap();
        let accepted = FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("exit_fail"));
        let error = run_dialogue(&accepted.config(250, 1), &prepared).unwrap_err();
        assert_eq!(
            error.to_string(),
            "SMT backend exited with Some(5): exit refused"
        );

        let rejected = FakeSolver::new(
            "Z3 version 4.13.3",
            "(error \"bad\")",
            "",
            Some("exit_fail"),
        );
        let result = run_dialogue(&rejected.config(250, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Invalid);
    }

    #[cfg(unix)]
    #[test]
    fn an_unknown_whose_explanation_never_arrives_stays_unknown_until_exit() {
        let fake = FakeSolver::new(
            "Z3 version 4.13.3",
            "unknown",
            "",
            Some("truncated_witness"),
        );
        let prepared = prepare_script("(assert true)").unwrap();
        // The reason never arrives, so the verdict stands; the solver's own exit
        // status is then the fault the dialogue reports.
        let error = run_dialogue(&fake.config(250, 1), &prepared).unwrap_err();
        assert!(
            matches!(&error, SmtError::SolverExit { code: Some(7), .. }),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stalls_after_a_verdict_are_timeouts_that_keep_the_verdict() {
        let prepared = prepare_script("(assert true)").unwrap();
        let exit = FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("exit_wedge"));
        let result = run_dialogue(&exit.config(1_000, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Sat);
        assert!(result.model.is_some());

        let witness = FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("witness_wedge"));
        let result = run_dialogue(&witness.config(500, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Timeout);
        assert!(result.model.is_none());

        let unknown = FakeSolver::new("Z3 version 4.13.3", "unknown", "", Some("witness_wedge"));
        let result = run_dialogue(&unknown.config(500, 1), &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Timeout);
        assert_eq!(result.backend_version, "Z3 version 4.13.3");
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_at_every_step_reaps_the_solver_and_reports_cancelled() {
        let prepared = prepare_script("(assert true)").unwrap();
        let cancelled = |result: SmtOutcome| {
            assert_eq!(result.status, SmtStatus::Cancelled);
            assert_eq!(result.cancellation_reason.as_deref(), Some("host stop"));
            assert!(result.backend.is_empty() && result.backend_version.is_empty());
        };

        let fake = FakeSolver::new("Z3 version 4.13.3", "sat", "()", None);
        let always = || Some("host stop".to_string());
        cancelled(run_dialogue_controlled(&fake.config(5_000, 1), &prepared, &always).unwrap());
        assert!(matches!(
            probe_version_controlled(&fake.config(5_000, 1), &always),
            Err(SmtError::Cancelled { ref reason }) if reason == "host stop"
        ));
        assert!(!fake.transcript.exists());

        let probe = FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("version_wedge"));
        let started = Instant::now();
        let after_a_moment =
            || (started.elapsed() > Duration::from_millis(50)).then(|| "host stop".to_string());
        cancelled(
            run_dialogue_controlled(&probe.config(5_000, 1), &prepared, &after_a_moment).unwrap(),
        );

        let large = PreparedScript {
            body: "(assert true)\n".repeat(200_000),
            assertion_ids: Vec::new(),
            formula_hash: "sha256:large-fixture".to_string(),
        };
        for (behavior, status, marker, script) in [
            ("reader_wedge", "sat", "started", &large),
            ("wedge", "sat", "(check-sat)", &prepared),
            ("witness_wedge", "sat", "(get-model)", &prepared),
            ("witness_wedge", "unsat", "(get-unsat-core)", &prepared),
            (
                "witness_wedge",
                "unknown",
                "(get-info :reason-unknown)",
                &prepared,
            ),
            ("exit_wedge", "sat", "(exit)", &prepared),
        ] {
            let fake = FakeSolver::new("Z3 version 4.13.3", status, "()", Some(behavior));
            let parked = fake.cancel_after(marker);
            let started = Instant::now();
            let result = run_dialogue_controlled(&fake.config(5_000, 1), script, &parked).unwrap();
            assert!(started.elapsed() < Duration::from_secs(3), "{behavior}");
            cancelled(result);
        }
    }

    #[test]
    fn errors_render_their_stable_receipt_messages() {
        let io = || io::Error::other("pipe closed");
        for (error, message) in [
            (
                SmtError::InvalidInput {
                    message: "m".into(),
                },
                "invalid SMT input: m",
            ),
            (
                SmtError::MalformedScript {
                    message: "m".into(),
                },
                "malformed SMT-LIB script: m",
            ),
            (
                SmtError::DisallowedCommand {
                    command: "push".into(),
                },
                "disallowed SMT-LIB command: push",
            ),
            (
                SmtError::InvalidAssertionId {
                    assertion_id: "a|b".into(),
                },
                "invalid SMT assertion id: a|b",
            ),
            (
                SmtError::DuplicateAssertionId {
                    assertion_id: "a".into(),
                },
                "duplicate SMT assertion id: a",
            ),
            (
                SmtError::InvalidConfig {
                    message: "m".into(),
                },
                "invalid SMT config: m",
            ),
            (
                SmtError::Spawn {
                    binary: PathBuf::from("/bin/z3"),
                    source: io(),
                },
                "spawn SMT backend /bin/z3: pipe closed",
            ),
            (
                SmtError::Io {
                    stage: "write exit",
                    source: io(),
                },
                "SMT write exit: pipe closed",
            ),
            (
                SmtError::VersionProbe {
                    binary: PathBuf::from("/bin/z3"),
                    message: "m".into(),
                },
                "probe SMT backend version /bin/z3: m",
            ),
            (
                SmtError::UnsupportedBackend {
                    binary: PathBuf::from("/bin/z3"),
                    version: "v".into(),
                },
                "unsupported SMT backend /bin/z3 (v)",
            ),
            (
                SmtError::Protocol {
                    message: "m".into(),
                },
                "invalid SMT response: m",
            ),
            (
                SmtError::SolverExit {
                    code: None,
                    stderr: String::new(),
                },
                "SMT backend exited with None",
            ),
            (
                SmtError::SolverExit {
                    code: Some(2),
                    stderr: "boom".into(),
                },
                "SMT backend exited with Some(2): boom",
            ),
            (
                SmtError::Cancelled { reason: "r".into() },
                "SMT execution cancelled: r",
            ),
        ] {
            assert_eq!(error.receipt_message(), message);
            let sourced = matches!(error, SmtError::Spawn { .. } | SmtError::Io { .. });
            assert_eq!(
                std::error::Error::source(&error).map(ToString::to_string),
                sourced.then(|| "pipe closed".to_string()),
                "{message}"
            );
        }
    }

    #[test]
    fn input_forms_refuse_what_is_neither_claims_nor_a_script() {
        for (input, message) in [
            (
                json!(7),
                "invalid SMT input: expected a claim array or SMT-LIB script",
            ),
            (
                json!({ "other": true }),
                "invalid SMT input: expected a claim array or an object containing `script` or `claims`",
            ),
            (json!([]), "invalid SMT input: claim-set form requires at least one claim"),
            (json!({ "claims": [] }), "invalid SMT input: claim-set form requires at least one claim"),
        ] {
            assert_eq!(prepare_input(&input).unwrap_err().to_string(), message);
        }
        let error = prepare_input(&json!([{ "claim_id": "c1" }])).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("invalid SMT input: claim-set form: missing field `formula`"),
            "{error}"
        );
        assert_eq!(
            prepare_input(
                &json!({ "script": 3, "claims": [{ "claim_id": "c1", "formula": "true" }] })
            )
            .unwrap(),
            prepare_input(&json!([{ "claim_id": "c1", "formula": "true" }])).unwrap()
        );
    }

    #[test]
    fn script_form_refuses_each_malformed_command() {
        for (script, message) in [
            (
                "",
                "invalid SMT input: script form requires at least one command",
            ),
            (
                "; only a comment\n",
                "invalid SMT input: script form requires at least one command",
            ),
            (
                "true",
                "malformed SMT-LIB script: every top-level form must be a command list",
            ),
            (
                "((assert) true)",
                "malformed SMT-LIB script: command head must be a symbol",
            ),
            (
                "()",
                "malformed SMT-LIB script: command head must be a symbol",
            ),
            (
                "(assert)",
                "malformed SMT-LIB script: assert expects exactly one formula",
            ),
            (
                "(assert true false)",
                "malformed SMT-LIB script: assert expects exactly one formula",
            ),
            (
                "(assert (! true :named a)) (assert (! false :named |a|))",
                "duplicate SMT assertion id: a",
            ),
            (
                "(assert (! true :named))",
                "malformed SMT-LIB script: :named must be followed by a symbol",
            ),
            (
                "(assert (! true :named (a)))",
                "malformed SMT-LIB script: :named must be followed by a symbol",
            ),
            ("(push 1)", "disallowed SMT-LIB command: push"),
            (
                "(assert (! true :named a\\b))",
                "invalid SMT assertion id: a\\b",
            ),
        ] {
            assert_eq!(
                prepare_script(script).unwrap_err().to_string(),
                message,
                "{script}"
            );
        }
        let prepared = prepare_script(
            "(declare-sort S 0) (define-fun t () Bool true) (declare-fun f (Int) Int)\n\
             (assert (! t :pattern x :named |quoted id|)) (assert (! false :weight 1))",
        )
        .unwrap();
        assert_eq!(prepared.assertion_ids(), &["quoted id", "assertion_0002"]);
        assert_eq!(
            prepared.body(),
            "(declare-sort S 0)\n(define-fun t () Bool true)\n(declare-fun f (Int) Int)\n\
             (assert (! t :pattern x :named |quoted id|))\n\
             (assert (! (! false :weight 1) :named assertion_0002))\n"
        );
    }

    #[test]
    fn symbols_quote_only_when_they_must() {
        assert_eq!(
            render_assertion_symbol("plain-id.v2").unwrap(),
            "plain-id.v2"
        );
        for quoted in ["true", "NUMERAL", "_", "1st", "has space"] {
            assert_eq!(
                render_assertion_symbol(quoted).unwrap(),
                format!("|{quoted}|")
            );
        }
        for refused in ["", "a|b", "a\\b", "tab\there"] {
            assert!(
                matches!(
                    render_assertion_symbol(refused),
                    Err(SmtError::InvalidAssertionId { .. })
                ),
                "{refused:?}"
            );
        }
        assert_eq!(normalize_symbol("|spaced id|").unwrap(), "spaced id");
        assert_eq!(normalize_symbol("||").unwrap(), "");
        assert_eq!(normalize_symbol("plain").unwrap(), "plain");
        for refused in ["|a|b|", "|a\\b|", "|", "a\\b"] {
            assert!(
                matches!(normalize_symbol(refused), Err(SmtError::InvalidAssertionId { ref assertion_id }) if assertion_id == refused),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn tokenizer_reads_comments_strings_and_quoted_symbols() {
        let parsed = parse_expressions(
            "; leading comment\n(a \"say \"\"hi\"\" (not a list)\" |q (sym)| b;tail\n)\"\"",
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                SExpr::List(vec![
                    SExpr::Atom("a".into()),
                    SExpr::Atom("\"say \"\"hi\"\" (not a list)\"".into()),
                    SExpr::Atom("|q (sym)|".into()),
                    SExpr::Atom("b".into()),
                ]),
                SExpr::Atom("\"\"".into()),
            ]
        );
        assert_eq!(parse_expressions("; only\n").unwrap(), Vec::new());
        assert_eq!(
            parse_expressions("x;").unwrap(),
            vec![SExpr::Atom("x".into())]
        );
        for (input, message) in [
            ("\"open", "unterminated string literal"),
            (
                "\"ends with escaped quote\"\"",
                "unterminated string literal",
            ),
            ("|open", "unterminated quoted symbol"),
            ("|a\\b|", "backslash is not allowed in a quoted symbol"),
            ("(a", "unclosed parenthesis"),
            ("a)", "unexpected closing parenthesis"),
        ] {
            assert_eq!(
                parse_expressions(input).unwrap_err().to_string(),
                format!("malformed SMT-LIB script: {message}"),
                "{input}"
            );
        }
        assert_eq!(
            parse_single_expression("a b").unwrap_err().to_string(),
            "malformed SMT-LIB script: expected one expression, found 2"
        );
        assert!(!expression_is_complete("(a"));
        assert!(!expression_is_complete("a b"));
        assert!(expression_is_complete("(a)"));
    }

    #[test]
    fn model_values_become_typed_json() {
        let model = parse_model(
            "(model (define-fun |odd name| () String \"a \"\"q\"\"\") \
             (define-fun big () Int 18446744073709551615) (define-fun neg () Int -3) \
             (define-fun r () Real 0.5) (define-fun f ((x Int)) Bool false) \
             (define-fun s () Sym |quoted sym|) (define-fun u () U (as @u0 U)) \
             (define-fun nan () Real NaN) (define-fun short () Int))",
        )
        .unwrap();
        let bindings = &model["bindings"];
        assert_eq!(bindings["odd name"]["value"], json!("a \"q\""));
        assert_eq!(
            bindings["big"]["value"],
            json!(18_446_744_073_709_551_615_u64)
        );
        assert_eq!(bindings["neg"]["value"], json!(-3));
        assert_eq!(bindings["r"]["value"], json!(0.5));
        assert_eq!(bindings["f"]["value"], json!(false));
        assert_eq!(bindings["f"]["arguments"], json!([["x", "Int"]]));
        assert_eq!(bindings["f"]["sort"], json!("Bool"));
        assert_eq!(bindings["s"]["value"], json!("quoted sym"));
        assert_eq!(bindings["u"]["value"], json!(["as", "@u0", "U"]));
        assert_eq!(bindings["nan"]["value"], json!("NaN"));
        assert!(bindings.get("short").is_none());
        assert_eq!(unquote_smt_string("\""), "\"");
        assert_eq!(unquote_smt_string("|"), "|");
        assert_eq!(unquote_smt_string("plain"), "plain");
        assert_eq!(unquote_smt_string("\"\""), "");
        assert_eq!(unquote_smt_string("||"), "");
    }

    #[test]
    #[ignore = "requires a z3 binary on PATH"]
    fn real_z3_dialogue_when_installed() {
        let Some(binary) = find_binary("z3") else {
            eprintln!("z3 is not installed; skipping live solver assertion");
            return;
        };
        let config = SmtBackendConfig::for_binary(binary, 1_000, 7);
        let contradiction = prepare_script(
            "(set-logic QF_LIA)\n\
             (declare-const x Int)\n\
             (assert (! (= x 1) :named first-value))\n\
             (assert (! (= x 2) :named second-value))",
        )
        .unwrap();
        let unsat = run_dialogue(&config, &contradiction).unwrap();
        assert_eq!(unsat.status, SmtStatus::Unsat);
        assert_eq!(unsat.core, vec!["first-value", "second-value"]);

        let witness =
            prepare_script("(set-logic QF_LIA) (declare-const x Int) (assert (= x 4))").unwrap();
        let sat = run_dialogue(&config, &witness).unwrap();
        assert_eq!(sat.status, SmtStatus::Sat);
        assert_eq!(sat.model.unwrap()["bindings"]["x"]["value"], json!(4));
    }

    #[test]
    #[ignore = "requires a cvc5 binary on PATH"]
    fn real_cvc5_dialogue_when_installed() {
        let Some(binary) = find_binary("cvc5") else {
            eprintln!("cvc5 is not installed; skipping live solver assertion");
            return;
        };
        let config = SmtBackendConfig::for_binary(binary, 1_000, 7);
        let prepared =
            prepare_script("(set-logic QF_LIA) (declare-const x Int) (assert (= x 4))").unwrap();
        let result = run_dialogue(&config, &prepared).unwrap();
        assert_eq!(result.status, SmtStatus::Sat);
        assert_eq!(result.model.unwrap()["bindings"]["x"]["value"], json!(4));
    }

    #[cfg(unix)]
    struct FakeSolver {
        directory: PathBuf,
        binary: PathBuf,
        transcript: PathBuf,
    }

    #[cfg(unix)]
    impl FakeSolver {
        fn new(version: &str, status: &str, payload: &str, behavior: Option<&str>) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let directory =
                env::temp_dir().join(format!("compute-offload-smt-{}-{id}", std::process::id()));
            fs::create_dir_all(&directory).unwrap();
            let binary = directory.join("fake-solver");
            let transcript = directory.join("transcript.smt2");
            let hook = |name: &str, script: &'static str| {
                if behavior == Some(name) {
                    script
                } else {
                    ":"
                }
            };
            // A solver that closes stdout instead of answering `check-sat`: it
            // either exits quietly or crashes with a diagnostic, so the exit is
            // the fixture's own and not one we forced. A solver that dies
            // part-way through a witness reply instead of waiting for `(exit)`.
            // A solver that stalls a reply or its own exit, so a dialogue parks
            // in one step for a cancellation to find.
            let shell = format!(
                "#!/bin/sh\n\
                 if [ \"${{1:-}}\" = \"--version\" ]; then\n\
                   {version_wedge}\n\
                   {version_fail}\n\
                   printf '%s\\n' {version}\n\
                   exit 0\n\
                 fi\n\
                 printf 'started\\n' >> {transcript}\n\
                 {reader_wedge}\n\
                 while IFS= read -r line; do\n\
                   printf '%s\\n' \"$line\" >> {transcript}\n\
                   case \"$line\" in\n\
                     '(check-sat)') {wedge} ; {no_answer} ; {crash} ; printf '%s\\n' {status} ;;\n\
                     '(get-model)'|'(get-unsat-core)'|'(get-info :reason-unknown)') {witness_wedge} ; printf '%s\\n' {payload} ; {truncated_witness} ;;\n\
                     '(exit)') {exit_wedge} ; {exit_fail} ; exit 0 ;;\n\
                   esac\n\
                 done\n",
                version_wedge = hook("version_wedge", "exec sleep 5"),
                version_fail = hook("version_fail", "printf 'no version' >&2 ; exit 4"),
                version = shell_quote(version),
                transcript = shell_quote(&transcript.to_string_lossy()),
                reader_wedge = hook("reader_wedge", "exec sleep 5"),
                wedge = hook("wedge", "exec sleep 5"),
                no_answer = hook("no_answer", "exit 0"),
                crash = hook("crash", "printf 'fake solver crashed' >&2 ; exit 3"),
                status = shell_quote(status),
                witness_wedge = hook("witness_wedge", "exec sleep 5"),
                payload = shell_quote(payload),
                truncated_witness = hook("truncated_witness", "exit 7"),
                exit_wedge = hook("exit_wedge", "exec sleep 5"),
                exit_fail = hook("exit_fail", "printf 'exit refused' >&2 ; exit 5"),
            );
            // Keep the executable's writer out of the test process. On
            // Linux a parallel fork can inherit its descriptor until exec.
            let mut writer = Command::new("tee")
                .arg(&binary)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            writer
                .stdin
                .take()
                .unwrap()
                .write_all(shell.as_bytes())
                .unwrap();
            assert!(writer.wait().unwrap().success());
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                directory,
                binary,
                transcript,
            }
        }

        /// A cancellation that fires once the fixture has logged `marker` and
        /// a moment has passed since it was first seen, so the dialogue is
        /// parked in the step after that line rather than racing the write
        /// that produced it.
        fn cancel_after(&self, marker: &'static str) -> impl Fn() -> Option<String> {
            let transcript = self.transcript.clone();
            let seen = std::cell::Cell::new(None::<Instant>);
            move || {
                let logged = fs::read_to_string(&transcript)
                    .is_ok_and(|text| text.lines().any(|line| line == marker));
                if logged && seen.get().is_none() {
                    seen.set(Some(Instant::now()));
                }
                seen.get()
                    .filter(|at| at.elapsed() > Duration::from_millis(50))
                    .map(|_| "host stop".to_string())
            }
        }

        fn config(&self, time_limit_ms: u64, seed: u64) -> SmtBackendConfig {
            SmtBackendConfig {
                binary: self.binary.clone(),
                args: Vec::new(),
                time_limit_ms,
                seed,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for FakeSolver {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    #[cfg(unix)]
    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}
