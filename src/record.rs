//! Typed-record preparation behind a host-installed CUE backend (CO-CAP-02,
//! CO-CAP-03; a T22 slice).
//!
//! A host declares *one record* as bounded typed fields — names, types, optional
//! defaults, which are required — then supplies sourced observations. CUE unifies
//! them and reports where they disagree or leave a field open, so a caller can see
//! which source statement produced which constraint before any solver runs. The
//! profile is reusable, not a workload vocabulary: no objective, no inferred
//! quantity, no arithmetic, no acceptance condition, and no field names are baked
//! in.
//!
//! Three rules the rest of the module exists to keep:
//!
//! 1. **Stated alternatives are never collapsed.** A field a source left open
//!    between admitted values stays `Alternatives` and yields no record — even
//!    though CUE prints a unique value for it and exits 0. Printing a resolved
//!    value is what unification does, not evidence the source chose one. What it
//!    narrowed to is reported as `unified`, apart from `value`, so a caller has to
//!    decide rather than inherit it.
//! 2. **No record for an incomplete record.** `Preparation::record` is `Some` only
//!    when everything resolved, so an incomplete record has nothing to read.
//! 3. **Columns are not guessed.** CUE prints `file:line:column`; only the line is
//!    used, resolved through the emission map, and CUE's message text is kept
//!    verbatim beside it so the attribution is checkable and the unverified part is
//!    not consumed.
//!
//! A caller supplies no CUE text, imports, expressions, process arguments or an
//! executable path. Observed values are serialized through JSON, which is also the
//! CUE literal form for scalars, so a source value can only become a literal. The
//! executable is the host's, selected by absolute path or found on PATH and then
//! version-probed; only [`TESTED_SERIES`] is accepted, so an untested backend
//! reports [`Refusal::Unsupported`] instead of having its diagnostics format
//! assumed.
//!
//! Admission checks shape and vocabulary only. Whether a stated value is *inside* a
//! declared range is CUE's call, so a bound violation stays an engine verdict
//! carrying its source instead of becoming an error about the request.
//!
//! Not delivered: planning, MCP, a shared wire schema, multi-record input. This is
//! the typed host entry point only, so the capability is reviewable before those
//! surfaces exist.

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use crate::child::{self, Managed, SuperviseError};
use crate::graph::stable_hash;

pub const CONTRACT: &str = "compute-offload.typed-record/v1";
/// The one CUE language series this lowering and diagnostic parsing were tested
/// against. A different series reports [`Refusal::Unsupported`].
pub const TESTED_SERIES: &str = "v0.17";
pub const MAX_FIELDS: usize = 32;
pub const MAX_OBSERVATIONS: usize = 256;
pub const MAX_MEMBERS: usize = 8;
const MAX_MEMBER_BYTES: usize = 128;

const WRAPPER: &str = "record";
const INSTANCE: &str = "record.cue";
const MODULE: &str = "cue.mod/module.cue";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const EVAL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STREAM: usize = 262_144;
/// Retained CUE text per diagnostic. The verdict is always computed over the full
/// parse; only what a result carries is bounded, and `truncated` states the cut.
const RETAINED_LINES: usize = 16;
/// A CUE module root must declare a language version, and a file instance can
/// inherit one from an ancestor directory's `cue.mod`. Declaring the tested series
/// in the working root keeps the evaluation on the syntax this lowering emits,
/// whatever sits above it on the host. Derived from [`TESTED_SERIES`] so the
/// pinned series has one source of truth.
fn module_root() -> String {
    format!("module: \"local.computeoffload/record\"\nlanguage: version: \"{TESTED_SERIES}.0\"\n")
}

/// How a field's value is represented.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldType {
    /// Exact signed integers within an inclusive bound.
    Integral { min: i64, max: i64 },
    /// Finite floating point within an inclusive bound. Distinct from `Integral`: a
    /// whole-number literal is a different representation, not a coercion.
    Float { min: f64, max: f64 },
    /// One of a declared set of strings.
    Enumeration { of: Vec<String> },
    /// True or false.
    Flag,
}

impl FieldType {
    /// One conjunct per line, so a cited line names exactly one constraint.
    fn conjuncts(&self) -> Vec<String> {
        match self {
            Self::Integral { min, max } => {
                vec!["int".into(), format!(">={min}"), format!("<={max}")]
            }
            Self::Float { min, max } => vec![
                "float".into(),
                format!("<={}", cue_float(*max)),
                format!(">={}", cue_float(*min)),
            ],
            Self::Enumeration { of } => {
                vec![of
                    .iter()
                    .map(|m| json!(m).to_string())
                    .collect::<Vec<_>>()
                    .join(" | ")]
            }
            Self::Flag => vec!["bool".into()],
        }
    }

    /// Serialize one observed value in CUE literal form, refusing a value that is
    /// not this representation. Vocabulary membership is checked here; range
    /// membership is CUE's call.
    fn literal(&self, value: &Value) -> Result<String, String> {
        match self {
            Self::Integral { .. } => value
                .as_i64()
                .filter(|_| value.is_i64() || value.is_u64())
                .map(|number| number.to_string())
                .ok_or_else(|| "needs a JSON integer".to_string()),
            Self::Float { .. } => value
                .as_f64()
                .filter(|_| value.is_f64())
                .filter(|number| number.is_finite())
                .map(cue_float)
                .ok_or_else(|| "needs a JSON float".to_string()),
            Self::Enumeration { of } => value
                .as_str()
                .filter(|text| of.iter().any(|member| member == text))
                .map(|text| json!(text).to_string())
                .ok_or_else(|| "needs a declared enumeration member".to_string()),
            Self::Flag => value
                .as_bool()
                .map(|flag| json!(flag).to_string())
                .ok_or_else(|| "needs a JSON bool".to_string()),
        }
    }

    fn valid(&self) -> Result<(), String> {
        match self {
            Self::Integral { min, max } if max < min => Err("has an inverted bound".into()),
            Self::Float { min, max } if !min.is_finite() || !max.is_finite() || max < min => {
                Err("requires finite ordered bounds".into())
            }
            Self::Enumeration { of } if of.is_empty() || of.len() > MAX_MEMBERS => {
                Err(format!("needs 1..={MAX_MEMBERS} members"))
            }
            Self::Enumeration { of } if of.iter().any(|member| member.len() > MAX_MEMBER_BYTES) => {
                Err(format!("has a member exceeding {MAX_MEMBER_BYTES} bytes"))
            }
            Self::Enumeration { of }
                if of.iter().collect::<std::collections::BTreeSet<_>>().len() != of.len() =>
            {
                Err("repeats an enumeration member".into())
            }
            _ => Ok(()),
        }
    }
}

/// Serialize a float in CUE literal form. `serde_json` always keeps a decimal
/// point or exponent for an `f64`, and CUE accepts both spellings against a
/// `float` conjunct, so no normalization is needed to keep the representation.
fn cue_float(number: f64) -> String {
    serde_json::to_string(&number).unwrap_or_else(|_| number.to_string())
}

/// One caller-declared field.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub name: String,
    pub kind: FieldType,
    /// Required fields are emitted unconditionally. An optional field with no
    /// observation is omitted entirely, so its absence stays absent rather than
    /// becoming an incomplete value that blocks a concrete record.
    pub required: bool,
    /// Applied only when no source states a value or alternatives, so a declared
    /// uncertainty is never resolved by a default.
    pub default: Option<Value>,
}

/// The record shape, supplied entirely by the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordSpec {
    /// Names the record for a reader; it never reaches the CUE text.
    pub label: String,
    pub fields: Vec<Field>,
}

/// What one source said about one field.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    /// Identifies where the statement came from, so every emitted line stays
    /// attributable. Never interpolated into CUE.
    pub source_id: String,
    /// The source's own words, retained verbatim beside every line it produced.
    pub statement: String,
    pub field: String,
    pub content: Content,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    /// A value the source stated.
    Value(Value),
    /// Values the source left open between. This is unresolved input, and it is
    /// never collapsed into whichever one unification happens to print.
    Alternatives(Vec<Value>),
}

/// Why a call produced no record verdict. Every variant means the engine gave no
/// assessable answer about the caller's record.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// Not a well-formed declaration or observation set.
    Invalid(String),
    /// No usable CUE backend here.
    Unavailable(String),
    /// A backend exists but is outside [`TESTED_SERIES`].
    Unsupported(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(formatter, "invalid record input: {message}"),
            Self::Unavailable(message) => write!(formatter, "CUE backend unavailable: {message}"),
            Self::Unsupported(message) => {
                write!(
                    formatter,
                    "CUE backend outside the tested series {TESTED_SERIES}: {message}"
                )
            }
        }
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !matches!(
            name,
            "if" | "for"
                | "in"
                | "let"
                | "true"
                | "false"
                | "null"
                | "package"
                | "import"
                | "div"
                | "mod"
                | "quo"
                | "rem"
        )
}

fn admit(spec: &RecordSpec, observations: &[Observation]) -> Result<(), Refusal> {
    let bad = |field: &str, reason: String| Refusal::Invalid(format!("field `{field}` {reason}"));
    if !valid_name(&spec.label) {
        return Err(Refusal::Invalid(
            "the record label must be an identifier".into(),
        ));
    }
    if spec.fields.is_empty() || spec.fields.len() > MAX_FIELDS {
        return Err(Refusal::Invalid(format!(
            "a record needs 1..={MAX_FIELDS} fields"
        )));
    }
    let mut names = std::collections::BTreeSet::new();
    for field in &spec.fields {
        if !valid_name(&field.name) {
            return Err(bad(&field.name, "is not an admitted name".into()));
        }
        if !names.insert(&field.name) {
            return Err(bad(&field.name, "is declared twice".into()));
        }
        field
            .kind
            .valid()
            .map_err(|reason| bad(&field.name, reason))?;
        if let Some(default) = &field.default {
            field
                .kind
                .literal(default)
                .map_err(|reason| bad(&field.name, format!("default {reason}")))?;
        }
    }
    if observations.len() > MAX_OBSERVATIONS {
        return Err(Refusal::Invalid(format!(
            "at most {MAX_OBSERVATIONS} observations"
        )));
    }
    for observation in observations {
        if observation.source_id.len() > 128
            || crate::contracts::SourceId::new(observation.source_id.as_str()).is_err()
        {
            return Err(Refusal::Invalid(
                "every observation needs a bounded source id".into(),
            ));
        }
        if observation.statement.trim().is_empty() || observation.statement.len() > 512 {
            return Err(Refusal::Invalid(format!(
                "observation from `{}` needs 1..=512 bytes of source text",
                observation.source_id
            )));
        }
        let Some(field) = spec
            .fields
            .iter()
            .find(|field| field.name == observation.field)
        else {
            return Err(Refusal::Invalid(format!(
                "`{}` is not a declared field; preparation cannot invent an undeclared fact",
                observation.field
            )));
        };
        match &observation.content {
            Content::Value(value) => {
                field
                    .kind
                    .literal(value)
                    .map_err(|reason| bad(&field.name, format!("stated value {reason}")))?;
            }
            Content::Alternatives(values) => {
                if values.len() < 2 || values.len() > MAX_MEMBERS {
                    return Err(bad(
                        &field.name,
                        format!("must leave 2..={MAX_MEMBERS} values open"),
                    ));
                }
                for (index, value) in values.iter().enumerate() {
                    if values[..index].contains(value) {
                        return Err(bad(&field.name, "repeats an alternative".into()));
                    }
                    field
                        .kind
                        .literal(value)
                        .map_err(|reason| bad(&field.name, format!("alternative {reason}")))?;
                }
            }
        }
    }
    Ok(())
}

/// How an emitted line was produced.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Constraint,
    Default,
    Stated,
    Alternative,
}

/// An emitted line and the interpretation step that produced it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Line {
    pub line: usize,
    pub field: String,
    pub role: Role,
    /// The full `name: expression` text as written to the instance.
    pub text: String,
    pub source_id: Option<String>,
    pub statement: Option<String>,
}

struct Emission {
    text: String,
    lines: Vec<Line>,
}

/// Emit the instance: declared constraints, then a default for an unsourced field,
/// then each observation on its own line. One conjunct per line is what lets a cited
/// line resolve to exactly one constraint and therefore one source.
fn emit(spec: &RecordSpec, observations: &[Observation]) -> Emission {
    let mut rows: Vec<(&str, Role, String, Option<&Observation>)> = Vec::new();
    for field in &spec.fields {
        let sourced: Vec<&Observation> = observations
            .iter()
            .filter(|observation| observation.field == field.name)
            .collect();
        let stated = sourced
            .iter()
            .any(|item| matches!(item.content, Content::Value(_)));
        let open = sourced
            .iter()
            .any(|item| matches!(item.content, Content::Alternatives(_)));
        if !field.required && field.default.is_none() && sourced.is_empty() {
            continue;
        }
        for conjunct in field.kind.conjuncts() {
            rows.push((&field.name, Role::Constraint, conjunct, None));
        }
        // A default is suppressed whenever a source stated a value or left
        // alternatives open, so it cannot silently resolve stated uncertainty.
        if let (Some(default), false, false) = (&field.default, stated, open) {
            if let Ok(literal) = field.kind.literal(default) {
                rows.push((&field.name, Role::Default, literal, None));
            }
        }
        for item in sourced {
            let (body, role) = match &item.content {
                Content::Value(value) => {
                    (field.kind.literal(value).unwrap_or_default(), Role::Stated)
                }
                Content::Alternatives(values) => (
                    values
                        .iter()
                        .map(|value| field.kind.literal(value).unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join(" | "),
                    Role::Alternative,
                ),
            };
            rows.push((&field.name, role, body, Some(item)));
        }
    }
    let mut text = format!("{WRAPPER}: {{\n");
    let lines = rows
        .into_iter()
        .enumerate()
        .map(|(index, (field, role, body, source))| {
            let statement = format!("{field}: {body}");
            text.push_str(&format!("\t{statement}\n"));
            Line {
                // +2: the wrapper opens the file, and CUE positions are 1-based.
                line: index + 2,
                field: field.to_string(),
                role,
                text: statement,
                source_id: source.map(|item| item.source_id.clone()),
                statement: source.map(|item| item.statement.clone()),
            }
        })
        .collect();
    text.push_str("}\n");
    Emission { text, lines }
}

/// The caller's input, resolved against the declared shape. The versioned
/// interpretation identity: revising a declaration, a statement or a value changes
/// the revision rather than silently changing a record already under preparation
/// (CO-CAP-02).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Interpretation {
    pub contract: String,
    pub revision: String,
    /// The declaration as admitted: types, bounds, defaults and requirement. It is
    /// part of the identity because two declarations can emit identical lines while
    /// meaning different things, e.g. an absent default versus a null one.
    pub fields: Vec<Value>,
    /// Every emitted line and the source that produced it, so a reader can see how
    /// a statement became a constraint and a diagnostic traces back to it.
    pub lines: Vec<Line>,
}

fn interpret(spec: &RecordSpec, emission: &Emission) -> Interpretation {
    let fields = spec
        .fields
        .iter()
        .map(|field| {
            json!({
                "name": field.name,
                "type": field.kind,
                "required": field.required,
                "default": field.default,
            })
        })
        .collect::<Vec<_>>();
    let revision = stable_hash(json!({
        "contract": CONTRACT,
        "label": spec.label,
        "fields": fields,
        "lines": emission.lines,
        "text": emission.text,
    }));
    Interpretation {
        contract: CONTRACT.to_string(),
        revision,
        fields,
        lines: emission.lines.clone(),
    }
}

/// A host-selected, version-probed CUE executable. It carries no argument list: a
/// caller cannot steer how the engine runs, only which pinned binary the host chose.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Backend {
    program: PathBuf,
    version: String,
    series: String,
}

impl Backend {
    /// Use an absolute path the host selected. The version is still probed, so a
    /// wrong-but-present executable reports `Unsupported` rather than running.
    pub fn pinned(program: impl Into<PathBuf>) -> Result<Self, Refusal> {
        let program = program.into();
        if !program.is_absolute() {
            return Err(Refusal::Unavailable(
                "the host must select an absolute path".into(),
            ));
        }
        Self::probe(program)
    }

    /// Find `cue` on the host's PATH and probe it.
    pub fn discover() -> Result<Self, Refusal> {
        let program = std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("cue"))
                    .find(|candidate| executable_file(candidate))
            })
            .ok_or_else(|| Refusal::Unavailable("no `cue` executable on PATH".into()))?;
        let program = program
            .canonicalize()
            .map_err(|error| Refusal::Unavailable(format!("locate `cue`: {error}")))?;
        Self::pinned(program)
    }

    fn probe(program: PathBuf) -> Result<Self, Refusal> {
        let outcome = run(&program, &["version"], None, Instant::now() + PROBE_TIMEOUT)?;
        if !outcome.success() {
            return Err(Refusal::Unavailable("`cue version` did not succeed".into()));
        }
        let version = outcome
            .stdout
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("cue version "))
            .ok_or_else(|| Refusal::Unavailable("`cue version` printed no version line".into()))?
            .to_string();
        // Only the major and minor components are compared: a patch release within
        // a series shares its diagnostics format.
        let series = outcome
            .stdout
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("CUE language version "))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|text| {
                let (major, rest) = text.split_once('.')?;
                Some(format!("{major}.{}", rest.split('.').next()?))
            })
            .ok_or_else(|| Refusal::Unsupported("no language version was reported".into()))?;
        if series != TESTED_SERIES {
            return Err(Refusal::Unsupported(format!(
                "{version} reports series {series}"
            )));
        }
        Ok(Self {
            program,
            version,
            series,
        })
    }

    pub fn describe(&self) -> Value {
        json!({
            "id": "cue",
            "program": self.program.to_string_lossy(),
            "version": self.version,
            "series": self.series,
        })
    }
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

struct Outcome {
    stderr: String,
    stdout: String,
    success: bool,
}

impl Outcome {
    fn success(&self) -> bool {
        self.success
    }
}

/// Run one child under the shared supervision rule, reading both streams on
/// separate threads so a chatty engine cannot deadlock against the deadline.
/// Output past [`MAX_STREAM`] is reported as unavailable, never silently truncated
/// into a verdict.
fn run(
    program: &Path,
    args: &[&str],
    hermetic_root: Option<&Path>,
    deadline: Instant,
) -> Result<Outcome, Refusal> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(root) = hermetic_root {
        command
            .current_dir(root)
            .env("HOME", root)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"));
    }
    let mut child = Managed::new(
        command
            .spawn()
            .map_err(|error| Refusal::Unavailable(format!("spawn: {error}")))?,
    );
    let stdout = drain(child.stdout().expect("piped stdout"));
    let stderr = drain(child.stderr().expect("piped stderr"));
    let status = child.wait_until(deadline).map_err(|error| match error {
        SuperviseError::Deadline => deadline_refusal(),
        SuperviseError::Io { source, stage } => Refusal::Unavailable(format!("{stage}: {source}")),
    })?;
    Ok(Outcome {
        stderr: collect(stderr, deadline)?,
        stdout: collect(stdout, deadline)?,
        success: status.success(),
    })
}

/// Read a stream on its own thread, one byte past the bound so an overrun is
/// distinguishable from a stream that exactly equals it.
fn drain(reader: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let result = reader
            .take((MAX_STREAM + 1) as u64)
            .read_to_end(&mut buffer)
            .map(|_| buffer);
        let _ = sender.send(result);
    });
    receiver
}

fn collect(receiver: Receiver<io::Result<Vec<u8>>>, deadline: Instant) -> Result<String, Refusal> {
    let remaining = child::remaining(deadline).map_err(|_| deadline_refusal())?;
    let bytes = receiver
        .recv_timeout(remaining)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => deadline_refusal(),
            mpsc::RecvTimeoutError::Disconnected => {
                Refusal::Unavailable("output reader exited".into())
            }
        })?
        .map_err(|error| Refusal::Unavailable(format!("read output: {error}")))?;
    if bytes.len() > MAX_STREAM {
        return Err(Refusal::Unavailable(
            "the backend exceeded the output bound".into(),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| Refusal::Unavailable("the backend returned non-UTF-8 output".into()))
}

fn deadline_refusal() -> Refusal {
    Refusal::Unavailable("the backend exceeded its deadline".into())
}

/// How a field stands after CUE unifies the declaration with the observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// A source stated it and the engine resolved it.
    Stated,
    /// No source stated it; the declared default filled it.
    Defaulted,
    /// A source left it open between values. Unresolved **even when the engine
    /// printed a unique value**, so stated uncertainty is never collapsed.
    Alternatives,
    /// Required, unsourced and no default: the record cannot be completed.
    Missing,
    /// Optional, unsourced and no default: deliberately absent from the record,
    /// which is a completed answer about this field, not an unresolved one.
    Absent,
    /// The observations contradict the declaration or each other.
    Conflicting,
    /// The engine printed no value for this field and made no report about it, so
    /// nothing is claimed. Reached for a stated field only when the record as a
    /// whole was non-concrete, so the engine resolved nothing.
    Unassessed,
}

impl State {
    /// Whether the field stands resolved enough for a concrete record: absent by
    /// declaration counts, since an optional field needs no value.
    fn resolved(self) -> bool {
        matches!(self, Self::Stated | Self::Defaulted | Self::Absent)
    }
}

/// A CUE diagnostic. Its message and text are CUE's own, kept verbatim; the
/// citation is what this module can actually verify.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Diagnostic {
    /// `incomplete_value`, `conflicting_values`, `bound_violation`,
    /// `empty_disjunction` or `unrecognized`.
    pub kind: String,
    pub field: Option<String>,
    pub message: String,
    /// CUE's lines for this diagnostic, bounded by `RETAINED_LINES`.
    pub text: Vec<String>,
    pub truncated: bool,
    /// Emitted lines CUE cited, resolved to their sources. The column CUE printed
    /// is carried as written and is not interpreted.
    pub cited: Vec<Value>,
}

/// One field's outcome, with the sources that produced it. CUE's own reports sit on
/// [`Preparation::diagnostics`], keyed by field, rather than being copied per field.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FieldVerdict {
    pub name: String,
    pub state: State,
    pub sources: Vec<String>,
    /// The engine's value, present only where the field is genuinely resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// The values a source left open, retained exactly as stated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<Vec<Value>>,
    /// What unification narrowed those alternatives to. Recorded apart from
    /// `value` so it cannot be read as a resolved field without a caller decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unified: Option<Value>,
}

/// The outcome of one preparation.
///
/// One shape, with the record itself as the only thing that differs: `record` is
/// `Some` exactly when every required field resolved and no field was left open by
/// a source. An unresolved preparation therefore has no record to read, which is
/// how "no record is offered for an incomplete record" is enforced by the type
/// rather than by a caller remembering a variant.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Preparation {
    pub backend: Value,
    /// CUE's own reports.
    pub diagnostics: Vec<Diagnostic>,
    pub fields: Vec<FieldVerdict>,
    pub interpretation: Interpretation,
    /// The resolved record, or `None` when the record is incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Value>,
}

impl Preparation {
    pub fn is_complete(&self) -> bool {
        self.record.is_some()
    }

    pub fn status(&self) -> &'static str {
        if self.is_complete() {
            "concrete"
        } else {
            "unresolved"
        }
    }

    pub fn revision(&self) -> &str {
        &self.interpretation.revision
    }
}

/// Recognize only the forms this profile can actually produce. It emits no
/// arithmetic and no comprehensions, so a non-concrete operand cannot appear; an
/// unrecognized form reports no verdict rather than being guessed at.
fn classify(message: &str) -> &'static str {
    let text = message.trim_start();
    if text.starts_with("incomplete value") {
        "incomplete_value"
    } else if text.starts_with("conflicting values") {
        "conflicting_values"
    } else if text.contains("out of bound") {
        "bound_violation"
    } else if text.contains(" errors in empty disjunction") {
        "empty_disjunction"
    } else {
        "unrecognized"
    }
}

const CONFLICT: [&str; 3] = ["conflicting_values", "bound_violation", "empty_disjunction"];

fn conflicts(kind: &str) -> bool {
    CONFLICT.contains(&kind)
}

/// One CUE stderr report. CUE nests an empty-disjunction container's children under
/// the same path, so they are one report about one field, not several claims.
struct Report {
    field: Option<String>,
    kind: &'static str,
    lines: Vec<usize>,
    message: String,
    text: Vec<String>,
}

fn parse(stderr: &str) -> Vec<Report> {
    let mut reports: Vec<Report> = Vec::new();
    for line in stderr.lines().filter(|line| !line.trim().is_empty()) {
        if let Some(position) = cited_line(line) {
            if let Some(report) = reports.last_mut() {
                if !report.lines.contains(&position) {
                    report.lines.push(position);
                }
                keep(&mut report.text, line);
            }
            continue;
        }
        let Some((path, message)) = line.split_once(": ") else {
            continue;
        };
        let field = path
            .strip_prefix(&format!("{WRAPPER}."))
            .map(str::to_string);
        let message = message.trim_end_matches(':').to_string();
        let kind = classify(&message);
        let mut text = Vec::new();
        keep(&mut text, line);
        // A child of an open container joins it rather than starting a new report.
        if let Some(report) = reports.last_mut() {
            if report.kind == "empty_disjunction" && report.field == field {
                keep(&mut report.text, line);
                report.message.push_str(" / ");
                report.message.push_str(&message);
                continue;
            }
        }
        reports.push(Report {
            field,
            kind,
            lines: Vec::new(),
            message,
            text,
        });
    }
    reports
}

fn keep(text: &mut Vec<String>, line: &str) {
    if text.len() < RETAINED_LINES {
        text.push(line.to_string());
    }
}

/// Pull the line number out of an indented `    record.cue:12:14` position. Only an
/// indented line is a position, so a message ending in digits cannot be mistaken
/// for one. The column is deliberately not returned: this module cannot verify
/// CUE's column convention against its own emission, so consuming it would be a
/// guess.
fn cited_line(line: &str) -> Option<usize> {
    if !line.starts_with([' ', '\t']) {
        return None;
    }
    // `./record.cue:7:6` has three colon-separated fields. The last is the column
    // and is deliberately discarded; the one before it is the line. Taking the
    // last field would cite the column as a line number, which is a real
    // off-by-position the emission map would then silently miss.
    let (left, column) = line.trim().rsplit_once(':')?;
    let (file, number) = left.rsplit_once(':')?;
    if file.strip_prefix("./").unwrap_or(file) == INSTANCE
        && column.parse::<usize>().is_ok()
        && number.bytes().all(|byte| byte.is_ascii_digit())
    {
        number.parse().ok()
    } else {
        None
    }
}

/// Resolve CUE's cited lines through the emission plan, so a diagnostic names the
/// source statement behind a line rather than a bare offset.
fn cite(lines: &[usize], emission: &Emission) -> Vec<Value> {
    lines
        .iter()
        .filter_map(|number| {
            emission
                .lines
                .iter()
                .find(|entry| entry.line == *number)
                .map(|entry| {
                    json!({
                        "line": entry.line,
                        "field": entry.field,
                        "role": entry.role,
                        "text": entry.text,
                        "source_id": entry.source_id,
                        "statement": entry.statement,
                    })
                })
        })
        .collect()
}

fn diagnostic(report: &Report, emission: &Emission) -> Diagnostic {
    Diagnostic {
        cited: cite(&report.lines, emission),
        field: report.field.clone(),
        kind: report.kind.to_string(),
        message: report.message.clone(),
        text: report.text.clone(),
        truncated: report.text.len() >= RETAINED_LINES,
    }
}

/// Prepare one caller-declared record through the host's CUE backend. This is the
/// first valid entry point: a typed host API, reachable before any planning, MCP or
/// shared-schema surface, so the capability can be reviewed on its own.
pub fn prepare(
    backend: &Backend,
    spec: &RecordSpec,
    observations: &[Observation],
) -> Result<Preparation, Refusal> {
    admit(spec, observations)?;
    let emission = emit(spec, observations);
    let interpretation = interpret(spec, &emission);
    let outcome = evaluate(backend, &emission.text)?;
    Ok(verdict(
        backend,
        spec,
        observations,
        &emission,
        interpretation,
        &outcome,
    ))
}

/// Write the instance into a throwaway module root and evaluate it. The root is not
/// cosmetic: a file instance can inherit a language version from an ancestor
/// `cue.mod`, so the pinned declaration keeps the syntax ours.
fn evaluate(backend: &Backend, text: &str) -> Result<Outcome, Refusal> {
    let root = tempfile::tempdir()
        .map_err(|error| Refusal::Unavailable(format!("create working directory: {error}")))?;
    std::fs::create_dir_all(root.path().join("cue.mod"))
        .map_err(|error| Refusal::Unavailable(format!("create module root: {error}")))?;
    std::fs::write(root.path().join(MODULE), module_root())
        .map_err(|error| Refusal::Unavailable(format!("write module root: {error}")))?;
    std::fs::write(root.path().join(INSTANCE), text)
        .map_err(|error| Refusal::Unavailable(format!("write instance: {error}")))?;
    run(
        &backend.program,
        &["eval", "-c", "--out", "json", INSTANCE],
        Some(root.path()),
        Instant::now() + EVAL_TIMEOUT,
    )
}

fn verdict(
    backend: &Backend,
    spec: &RecordSpec,
    observations: &[Observation],
    emission: &Emission,
    interpretation: Interpretation,
    outcome: &Outcome,
) -> Preparation {
    let reports = parse(&outcome.stderr);
    let printed = outcome
        .success()
        .then(|| printed_record(&outcome.stdout, spec))
        .flatten();
    let fields = field_verdicts(spec, observations, &reports, printed.as_ref());
    // A field a source left open stays unresolved even when the engine printed a
    // unique value for it, so no record is offered. An engine that printed nothing
    // admissible reports the same way.
    let record = printed.filter(|_| fields.iter().all(|field| field.state.resolved()));
    Preparation {
        backend: backend.describe(),
        diagnostics: reports
            .iter()
            .map(|report| diagnostic(report, emission))
            .collect(),
        fields,
        interpretation,
        record,
    }
}

/// Accept only a printed object whose keys are all declared fields and that carries
/// every required one. A shape this profile did not ask for is not reconstructed
/// into a record.
fn printed_record(stdout: &str, spec: &RecordSpec) -> Option<Value> {
    let mut root = serde_json::from_str::<Value>(stdout.trim()).ok()?;
    let record = root.as_object_mut()?.remove(WRAPPER)?;
    if !root.as_object()?.is_empty() {
        return None;
    }
    for (name, value) in record.as_object()? {
        let field = spec.fields.iter().find(|field| field.name == *name)?;
        if field.kind.literal(value).is_err() {
            return None;
        }
    }
    spec.fields
        .iter()
        .filter(|field| field.required)
        .all(|field| record.get(&field.name).is_some())
        .then_some(record)
}

/// One entry per declared field. Order matters: a source's own stated uncertainty
/// outranks whatever the engine printed, and a contradiction outranks both.
fn field_verdicts(
    spec: &RecordSpec,
    observations: &[Observation],
    reports: &[Report],
    printed: Option<&Value>,
) -> Vec<FieldVerdict> {
    spec.fields
        .iter()
        .map(|field| {
            let mine: Vec<&Observation> = observations
                .iter()
                .filter(|observation| observation.field == field.name)
                .collect();
            let mut open = Vec::new();
            for item in &mine {
                if let Content::Alternatives(values) = &item.content {
                    for value in values {
                        if !open.contains(value) {
                            open.push(value.clone());
                        }
                    }
                }
            }
            let value = printed.and_then(|record| record.get(&field.name)).cloned();
            let field_reports: Vec<&Report> = reports
                .iter()
                .filter(|report| report.field.as_deref() == Some(field.name.as_str()))
                .collect();
            // Mirrors the omission rule in `emit`, so a field absent from the
            // record is Absent rather than Missing or Unassessed.
            let absent = !field.required && mine.is_empty() && field.default.is_none();
            let state = if absent {
                State::Absent
            } else if field_reports.iter().any(|report| conflicts(report.kind)) {
                State::Conflicting
            } else if !open.is_empty() {
                State::Alternatives
            } else if mine
                .iter()
                .any(|item| matches!(item.content, Content::Value(_)))
                && value.is_some()
            {
                State::Stated
            } else if (mine.is_empty() && field.default.is_none())
                || field_reports
                    .iter()
                    .any(|report| report.kind == "incomplete_value")
            {
                State::Missing
            } else if field.default.is_some() && field.default == value {
                State::Defaulted
            } else {
                State::Unassessed
            };
            FieldVerdict {
                alternatives: (!open.is_empty()).then_some(open),
                name: field.name.clone(),
                sources: mine.iter().map(|item| item.source_id.clone()).collect(),
                state,
                // The printed value of an alternatives field is kept, but as
                // `unified`: an observation, not a resolution.
                unified: (state == State::Alternatives)
                    .then(|| value.clone())
                    .flatten(),
                value: state.resolved().then_some(value).flatten(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_deadline_covers_a_reader_that_has_not_closed() {
        let (_sender, receiver) = mpsc::sync_channel(1);
        let error = collect(receiver, Instant::now() + Duration::from_millis(10)).unwrap_err();
        assert_eq!(error, deadline_refusal());
    }

    #[test]
    fn a_diagnostic_cannot_claim_a_line_from_a_different_file() {
        assert_eq!(cited_line("    ./record.cue:7:14"), Some(7));
        assert_eq!(cited_line("    cue.mod/module.cue:7:14"), None);
        assert_eq!(cited_line("    ./record.cue:7:not_a_column"), None);
    }
}
