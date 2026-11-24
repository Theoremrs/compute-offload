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
            Self::Enumeration { of } => valid_members(of),
            _ => Ok(()),
        }
    }
}

fn valid_members(of: &[String]) -> Result<(), String> {
    if of.is_empty() || of.len() > MAX_MEMBERS {
        return Err(format!("needs 1..={MAX_MEMBERS} members"));
    }
    if of.iter().any(|member| member.len() > MAX_MEMBER_BYTES) {
        return Err(format!("has a member exceeding {MAX_MEMBER_BYTES} bytes"));
    }
    if of.iter().collect::<std::collections::BTreeSet<_>>().len() != of.len() {
        return Err("repeats an enumeration member".into());
    }
    Ok(())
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
    admit_spec(spec)?;
    if observations.len() > MAX_OBSERVATIONS {
        return Err(Refusal::Invalid(format!(
            "at most {MAX_OBSERVATIONS} observations"
        )));
    }
    observations
        .iter()
        .try_for_each(|observation| admit_observation(spec, observation))
}

fn bad(field: &str, reason: String) -> Refusal {
    Refusal::Invalid(format!("field `{field}` {reason}"))
}

fn admit_spec(spec: &RecordSpec) -> Result<(), Refusal> {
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
        admit_declaration(field)?;
    }
    Ok(())
}

fn admit_declaration(field: &Field) -> Result<(), Refusal> {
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
    Ok(())
}

fn admit_observation(spec: &RecordSpec, observation: &Observation) -> Result<(), Refusal> {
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
        Content::Value(value) => field
            .kind
            .literal(value)
            .map(|_| ())
            .map_err(|reason| bad(&field.name, format!("stated value {reason}"))),
        Content::Alternatives(values) => admit_alternatives(field, values),
    }
}

fn admit_alternatives(field: &Field, values: &[Value]) -> Result<(), Refusal> {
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
    let rows: Vec<Row<'_>> = spec
        .fields
        .iter()
        .flat_map(|field| field_rows(field, observations))
        .collect();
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

/// One emitted line before numbering: field, role, expression and its source.
type Row<'a> = (&'a str, Role, String, Option<&'a Observation>);

/// One field's lines: its constraints, then a default for an unsourced field,
/// then each observation. An optional, unsourced field without a default emits
/// nothing.
fn field_rows<'a>(field: &'a Field, observations: &'a [Observation]) -> Vec<Row<'a>> {
    let sourced: Vec<&Observation> = observations
        .iter()
        .filter(|observation| observation.field == field.name)
        .collect();
    if !field.required && field.default.is_none() && sourced.is_empty() {
        return Vec::new();
    }
    let mut rows: Vec<Row<'a>> = field
        .kind
        .conjuncts()
        .into_iter()
        .map(|conjunct| (field.name.as_str(), Role::Constraint, conjunct, None))
        .collect();
    // A default is suppressed whenever a source stated a value or left
    // alternatives open, so it cannot silently resolve stated uncertainty.
    if let (Some(default), true) = (&field.default, sourced.is_empty()) {
        if let Ok(literal) = field.kind.literal(default) {
            rows.push((&field.name, Role::Default, literal, None));
        }
    }
    for item in sourced {
        let (body, role) = observed_row(field, &item.content);
        rows.push((&field.name, role, body, Some(item)));
    }
    rows
}

fn observed_row(field: &Field, content: &Content) -> (String, Role) {
    match content {
        Content::Value(value) => (field.kind.literal(value).unwrap_or_default(), Role::Stated),
        Content::Alternatives(values) => (
            values
                .iter()
                .map(|value| field.kind.literal(value).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" | "),
            Role::Alternative,
        ),
    }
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
    let record = wrapped_record(stdout)?;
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

/// The value under the wrapper key, when the printed object holds nothing else.
fn wrapped_record(stdout: &str) -> Option<Value> {
    let mut root = serde_json::from_str::<Value>(stdout.trim()).ok()?;
    let record = root.as_object_mut()?.remove(WRAPPER)?;
    root.as_object()?.is_empty().then_some(record)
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
            let open = open_values(&mine);
            let value = printed.and_then(|record| record.get(&field.name)).cloned();
            let field_reports: Vec<&Report> = reports
                .iter()
                .filter(|report| report.field.as_deref() == Some(field.name.as_str()))
                .collect();
            let state = field_state(field, &mine, &open, value.as_ref(), &field_reports);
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

/// Every value the field's sources left open, once each, in first-stated order.
fn open_values(mine: &[&Observation]) -> Vec<Value> {
    let mut open = Vec::new();
    for item in mine {
        if let Content::Alternatives(values) = &item.content {
            for value in values {
                if !open.contains(value) {
                    open.push(value.clone());
                }
            }
        }
    }
    open
}

fn field_state(
    field: &Field,
    mine: &[&Observation],
    open: &[Value],
    value: Option<&Value>,
    reports: &[&Report],
) -> State {
    // Mirrors the omission rule in `emit`, so a field absent from the record is
    // Absent rather than Missing or Unassessed.
    if !field.required && mine.is_empty() && field.default.is_none() {
        State::Absent
    } else if reports.iter().any(|report| conflicts(report.kind)) {
        State::Conflicting
    } else if !open.is_empty() {
        State::Alternatives
    } else if value.is_some()
        && mine
            .iter()
            .any(|item| matches!(item.content, Content::Value(_)))
    {
        State::Stated
    } else {
        unstated_state(field, mine, value, reports)
    }
}

/// A field no source resolved: missing, filled by its default, or unassessed.
fn unstated_state(
    field: &Field,
    mine: &[&Observation],
    value: Option<&Value>,
    reports: &[&Report],
) -> State {
    if (mine.is_empty() && field.default.is_none())
        || reports
            .iter()
            .any(|report| report.kind == "incomplete_value")
    {
        State::Missing
    } else if field.default.is_some() && field.default.as_ref() == value {
        State::Defaulted
    } else {
        State::Unassessed
    }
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

    // The stdout and stderr below were recorded from `cue eval -c --out json
    // record.cue` with CUE v0.17.1 (the tested series) over exactly the instance
    // text each case asserts `emit` produced, so they are the backend's own words
    // for that instance, not a hand-written guess at its format.

    fn field(name: &str, kind: FieldType, required: bool, default: Option<Value>) -> Field {
        Field {
            name: name.into(),
            kind,
            required,
            default,
        }
    }

    fn stated(source: &str, target: &str, value: Value) -> Observation {
        Observation {
            source_id: source.into(),
            statement: format!("{source} states {target}."),
            field: target.into(),
            content: Content::Value(value),
        }
    }

    fn open(source: &str, target: &str, values: Vec<Value>) -> Observation {
        Observation {
            source_id: source.into(),
            statement: format!("{source} leaves {target} open."),
            field: target.into(),
            content: Content::Alternatives(values),
        }
    }

    fn booking() -> RecordSpec {
        RecordSpec {
            label: "booking".into(),
            fields: vec![
                field(
                    "region",
                    FieldType::Enumeration {
                        of: vec!["eu".into(), "us".into(), "ap".into()],
                    },
                    true,
                    Some(json!("eu")),
                ),
                field("cpu", FieldType::Integral { min: 1, max: 512 }, true, None),
                field(
                    "disk_gib",
                    FieldType::Integral { min: 0, max: 8192 },
                    false,
                    None,
                ),
            ],
        }
    }

    fn eligibility() -> RecordSpec {
        RecordSpec {
            label: "eligibility".into(),
            fields: vec![
                field(
                    "dose_mg",
                    FieldType::Float {
                        min: 0.0,
                        max: 500.0,
                    },
                    true,
                    None,
                ),
                field(
                    "cohort",
                    FieldType::Enumeration {
                        of: vec!["A".into(), "B".into()],
                    },
                    true,
                    Some(json!("A")),
                ),
                field("consented", FieldType::Flag, true, None),
                field("excluded", FieldType::Flag, false, None),
            ],
        }
    }

    fn fixture_backend() -> Backend {
        Backend {
            program: PathBuf::from("/fixture/cue"),
            version: "cue version v0.17.1".into(),
            series: TESTED_SERIES.into(),
        }
    }

    /// Run the whole preparation over a recorded backend outcome, after pinning
    /// that `emit` wrote exactly the instance the outcome was recorded against.
    fn judged(
        spec: &RecordSpec,
        observations: &[Observation],
        instance: &str,
        outcome: (bool, &str, &str),
    ) -> Preparation {
        admit(spec, observations).expect("admissible");
        let emission = emit(spec, observations);
        assert_eq!(emission.text, instance);
        let interpretation = interpret(spec, &emission);
        let (success, stdout, stderr) = outcome;
        let outcome = Outcome {
            stderr: stderr.into(),
            stdout: stdout.into(),
            success,
        };
        verdict(
            &fixture_backend(),
            spec,
            observations,
            &emission,
            interpretation,
            &outcome,
        )
    }

    fn state_of(preparation: &Preparation, name: &str) -> State {
        preparation
            .fields
            .iter()
            .find(|entry| entry.name == name)
            .expect("a verdict per declared field")
            .state
    }

    fn verdict_of<'a>(preparation: &'a Preparation, name: &str) -> &'a FieldVerdict {
        preparation
            .fields
            .iter()
            .find(|entry| entry.name == name)
            .expect("a verdict per declared field")
    }

    #[test]
    fn a_fully_stated_record_is_concrete_and_omits_an_unsourced_optional_field() {
        let observations = [
            stated("ops-1", "region", json!("us")),
            stated("ops-1", "cpu", json!(8)),
        ];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"us\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n\tcpu: 8\n}\n",
            (
                true,
                "{\n    \"record\": {\n        \"region\": \"us\",\n        \"cpu\": 8\n    }\n}\n",
                "",
            ),
        );
        assert!(preparation.is_complete());
        assert_eq!(preparation.status(), "concrete");
        assert_eq!(preparation.record, Some(json!({"region": "us", "cpu": 8})));
        assert_eq!(state_of(&preparation, "region"), State::Stated);
        assert_eq!(state_of(&preparation, "cpu"), State::Stated);
        assert_eq!(state_of(&preparation, "disk_gib"), State::Absent);
        let region = verdict_of(&preparation, "region");
        assert_eq!(region.value, Some(json!("us")));
        assert_eq!(region.sources, vec!["ops-1".to_string()]);
        assert_eq!(region.alternatives, None);
        assert_eq!(region.unified, None);
        assert_eq!(verdict_of(&preparation, "disk_gib").value, None);
        assert!(preparation.diagnostics.is_empty());
        assert_eq!(preparation.backend["id"], json!("cue"));
        assert_eq!(preparation.revision(), preparation.interpretation.revision);
        let roles: Vec<Role> = preparation
            .interpretation
            .lines
            .iter()
            .map(|line| line.role)
            .collect();
        assert_eq!(
            roles,
            vec![
                Role::Constraint,
                Role::Stated,
                Role::Constraint,
                Role::Constraint,
                Role::Constraint,
                Role::Stated
            ]
        );
    }

    #[test]
    fn a_default_fills_an_unsourced_field_and_is_reported_as_defaulted() {
        let observations = [stated("ops-1", "cpu", json!(8))];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"eu\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n\tcpu: 8\n}\n",
            (
                true,
                "{\n    \"record\": {\n        \"region\": \"eu\",\n        \"cpu\": 8\n    }\n}\n",
                "",
            ),
        );
        assert!(preparation.is_complete());
        let region = verdict_of(&preparation, "region");
        assert_eq!(region.state, State::Defaulted);
        assert_eq!(region.value, Some(json!("eu")));
        assert!(region.sources.is_empty());
        let default = &preparation.interpretation.lines[1];
        assert_eq!(default.role, Role::Default);
        assert_eq!(default.text, "region: \"eu\"");
        assert_eq!(default.source_id, None);
    }

    #[test]
    fn an_unsourced_required_field_is_missing_and_a_stated_one_is_unassessed() {
        let observations = [stated("ops-1", "region", json!("us"))];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"us\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n}\n",
            (
                false,
                "",
                "record.cpu: incomplete value >=1 & <=512 & int\n",
            ),
        );
        assert!(!preparation.is_complete());
        assert_eq!(preparation.status(), "unresolved");
        assert_eq!(preparation.record, None);
        assert_eq!(state_of(&preparation, "cpu"), State::Missing);
        // The record as a whole was not concrete, so the engine printed nothing
        // for the stated field and nothing is claimed about it.
        assert_eq!(state_of(&preparation, "region"), State::Unassessed);
        assert_eq!(verdict_of(&preparation, "region").value, None);
        let [diagnostic] = preparation.diagnostics.as_slice() else {
            panic!("one report: {:?}", preparation.diagnostics);
        };
        assert_eq!(diagnostic.kind, "incomplete_value");
        assert_eq!(diagnostic.field.as_deref(), Some("cpu"));
        assert_eq!(diagnostic.message, "incomplete value >=1 & <=512 & int");
        assert!(diagnostic.cited.is_empty());
        assert!(!diagnostic.truncated);
    }

    #[test]
    fn a_bound_violation_is_conflicting_and_cites_the_constraint_and_its_source() {
        let observations = [
            stated("ops-1", "region", json!("us")),
            stated("ops-1", "cpu", json!(1000)),
        ];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"us\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n\tcpu: 1000\n}\n",
            (
                false,
                "",
                "record.cpu: invalid value 1000 (out of bound <=512):\n    ./record.cue:6:7\n    ./record.cue:7:7\n",
            ),
        );
        assert_eq!(state_of(&preparation, "cpu"), State::Conflicting);
        assert_eq!(verdict_of(&preparation, "cpu").value, None);
        let [diagnostic] = preparation.diagnostics.as_slice() else {
            panic!("one report: {:?}", preparation.diagnostics);
        };
        assert_eq!(diagnostic.kind, "bound_violation");
        assert_eq!(
            diagnostic.message,
            "invalid value 1000 (out of bound <=512)"
        );
        assert_eq!(diagnostic.text.len(), 3);
        assert_eq!(
            diagnostic.cited,
            vec![
                json!({
                    "line": 6, "field": "cpu", "role": "constraint", "text": "cpu: <=512",
                    "source_id": null, "statement": null,
                }),
                json!({
                    "line": 7, "field": "cpu", "role": "stated", "text": "cpu: 1000",
                    "source_id": "ops-1", "statement": "ops-1 states cpu.",
                }),
            ]
        );
    }

    #[test]
    fn an_empty_disjunction_is_one_report_joining_its_children() {
        let observations = [
            stated("ops-1", "region", json!("eu")),
            stated("ops-2", "region", json!("us")),
            stated("ops-1", "cpu", json!(8)),
        ];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"eu\"\n\tregion: \"us\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n\tcpu: 8\n}\n",
            (
                false,
                "",
                "record.region: 2 errors in empty disjunction:\nrecord.region: conflicting values \"ap\" and \"eu\":\n    ./record.cue:2:24\n    ./record.cue:3:10\nrecord.region: conflicting values \"us\" and \"eu\":\n    ./record.cue:3:10\n    ./record.cue:4:10\n",
            ),
        );
        assert_eq!(state_of(&preparation, "region"), State::Conflicting);
        assert_eq!(state_of(&preparation, "cpu"), State::Unassessed);
        let [diagnostic] = preparation.diagnostics.as_slice() else {
            panic!("one report: {:?}", preparation.diagnostics);
        };
        assert_eq!(diagnostic.kind, "empty_disjunction");
        assert_eq!(
            diagnostic.message,
            "2 errors in empty disjunction / conflicting values \"ap\" and \"eu\" / \
             conflicting values \"us\" and \"eu\""
        );
        assert_eq!(diagnostic.text.len(), 7);
        let lines: Vec<u64> = diagnostic
            .cited
            .iter()
            .map(|cited| cited["line"].as_u64().expect("a line"))
            .collect();
        assert_eq!(lines, vec![2, 3, 4]);
        let sources: Vec<&str> = diagnostic
            .cited
            .iter()
            .filter_map(|cited| cited["source_id"].as_str())
            .collect();
        assert_eq!(sources, vec!["ops-1", "ops-2"]);
    }

    #[test]
    fn stated_alternatives_stay_open_even_when_the_engine_prints_one_value() {
        let observations = [
            open("ops-1", "region", vec![json!("us"), json!("eu")]),
            stated("ops-2", "region", json!("us")),
            stated("ops-1", "cpu", json!(8)),
        ];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"us\" | \"eu\"\n\tregion: \"us\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n\tcpu: 8\n}\n",
            (
                true,
                "{\n    \"record\": {\n        \"region\": \"us\",\n        \"cpu\": 8\n    }\n}\n",
                "",
            ),
        );
        assert!(!preparation.is_complete());
        assert_eq!(preparation.record, None);
        let region = verdict_of(&preparation, "region");
        assert_eq!(region.state, State::Alternatives);
        assert_eq!(region.alternatives, Some(vec![json!("us"), json!("eu")]));
        assert_eq!(region.unified, Some(json!("us")));
        assert_eq!(region.value, None);
        assert_eq!(
            region.sources,
            vec!["ops-1".to_string(), "ops-2".to_string()]
        );
        assert_eq!(state_of(&preparation, "cpu"), State::Stated);
        assert_eq!(preparation.interpretation.lines[1].role, Role::Alternative);
    }

    #[test]
    fn alternatives_alone_are_open_without_a_unified_value() {
        let observations = [
            open("ops-1", "region", vec![json!("us"), json!("eu")]),
            open("ops-2", "region", vec![json!("eu"), json!("us")]),
            stated("ops-1", "cpu", json!(8)),
        ];
        let preparation = judged(
            &booking(),
            &observations,
            "record: {\n\tregion: \"eu\" | \"us\" | \"ap\"\n\tregion: \"us\" | \"eu\"\n\tregion: \"eu\" | \"us\"\n\tcpu: int\n\tcpu: >=1\n\tcpu: <=512\n\tcpu: 8\n}\n",
            (
                false,
                "",
                "record.region: incomplete value \"eu\" | \"us\"\n",
            ),
        );
        let region = verdict_of(&preparation, "region");
        assert_eq!(region.state, State::Alternatives);
        // Alternatives repeated across sources are listed once, in first-stated order.
        assert_eq!(region.alternatives, Some(vec![json!("us"), json!("eu")]));
        assert_eq!(region.unified, None);
        assert_eq!(state_of(&preparation, "cpu"), State::Unassessed);
        assert_eq!(preparation.diagnostics[0].kind, "incomplete_value");
    }

    #[test]
    fn a_second_domain_covers_float_flag_and_absent_optional_fields() {
        let observations = [
            stated("site-1", "dose_mg", json!(12.5)),
            stated("site-1", "consented", json!(true)),
        ];
        let preparation = judged(
            &eligibility(),
            &observations,
            "record: {\n\tdose_mg: float\n\tdose_mg: <=500.0\n\tdose_mg: >=0.0\n\tdose_mg: 12.5\n\tcohort: \"A\" | \"B\"\n\tcohort: \"A\"\n\tconsented: bool\n\tconsented: true\n}\n",
            (
                true,
                "{\n    \"record\": {\n        \"dose_mg\": 12.5,\n        \"cohort\": \"A\",\n        \"consented\": true\n    }\n}\n",
                "",
            ),
        );
        assert!(preparation.is_complete());
        assert_eq!(
            preparation.record,
            Some(json!({"dose_mg": 12.5, "cohort": "A", "consented": true}))
        );
        assert_eq!(state_of(&preparation, "dose_mg"), State::Stated);
        assert_eq!(state_of(&preparation, "cohort"), State::Defaulted);
        assert_eq!(state_of(&preparation, "consented"), State::Stated);
        assert_eq!(state_of(&preparation, "excluded"), State::Absent);
    }

    #[test]
    fn a_printed_value_that_differs_from_the_default_is_unassessed() {
        let spec = booking();
        let reports = parse("");
        let printed = json!({"region": "us", "cpu": 8});
        let fields = field_verdicts(
            &spec,
            &[stated("ops-1", "cpu", json!(8))],
            &reports,
            Some(&printed),
        );
        assert_eq!(fields[0].state, State::Unassessed);
        assert_eq!(fields[0].value, None);
    }

    #[test]
    fn an_optional_field_with_a_default_but_no_report_is_missing_when_unprinted() {
        let spec = RecordSpec {
            label: "booking".into(),
            fields: vec![field(
                "disk_gib",
                FieldType::Integral { min: 0, max: 8192 },
                false,
                Some(json!(10)),
            )],
        };
        let reports = parse("record.disk_gib: incomplete value >=0 & <=8192 & int\n");
        let fields = field_verdicts(&spec, &[], &reports, None);
        assert_eq!(fields[0].state, State::Missing);
        let fields = field_verdicts(&spec, &[], &[], None);
        assert_eq!(fields[0].state, State::Unassessed);
    }

    #[test]
    fn only_a_declared_object_carrying_every_required_field_is_a_record() {
        let spec = booking();
        assert_eq!(printed_record("not json", &spec), None);
        assert_eq!(printed_record("[1]", &spec), None);
        assert_eq!(printed_record(r#"{"other": {}}"#, &spec), None);
        assert_eq!(
            printed_record(r#"{"record": {"region": "us", "cpu": 8}, "x": 1}"#, &spec),
            None
        );
        assert_eq!(printed_record(r#"{"record": 7}"#, &spec), None);
        assert_eq!(
            printed_record(r#"{"record": {"region": "us", "cpu": 8, "gpu": 1}}"#, &spec),
            None
        );
        assert_eq!(
            printed_record(r#"{"record": {"region": "mars", "cpu": 8}}"#, &spec),
            None
        );
        assert_eq!(
            printed_record(r#"{"record": {"region": "us"}}"#, &spec),
            None
        );
        assert_eq!(
            printed_record(r#"  {"record": {"region": "us", "cpu": 8}}  "#, &spec),
            Some(json!({"region": "us", "cpu": 8}))
        );
        assert_eq!(
            printed_record(
                r#"{"record": {"region": "us", "cpu": 8, "disk_gib": 4}}"#,
                &spec
            ),
            Some(json!({"region": "us", "cpu": 8, "disk_gib": 4}))
        );
    }

    #[test]
    fn diagnostics_are_classified_by_their_leading_form_only() {
        assert_eq!(classify("incomplete value int"), "incomplete_value");
        assert_eq!(
            classify("  conflicting values 1 and 2"),
            "conflicting_values"
        );
        assert_eq!(
            classify("invalid value 9 (out of bound <=3)"),
            "bound_violation"
        );
        assert_eq!(
            classify("2 errors in empty disjunction"),
            "empty_disjunction"
        );
        assert_eq!(classify("something else"), "unrecognized");
        assert!(conflicts("bound_violation") && !conflicts("incomplete_value"));
    }

    #[test]
    fn parsing_skips_noise_and_bounds_the_retained_text() {
        // A position before any report, a line with no `: ` and a blank line are
        // all ignored; a repeated position is cited once.
        let reports = parse(
            "    ./record.cue:3:1\nnoise without separator\n\nrecord.cpu: conflicting values 1 and 2:\n    ./record.cue:4:7\n    ./record.cue:4:9\nother: unrecognized text\n",
        );
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].lines, vec![4]);
        assert_eq!(reports[0].field.as_deref(), Some("cpu"));
        assert_eq!(reports[0].kind, "conflicting_values");
        assert_eq!(reports[1].field, None);
        assert_eq!(reports[1].kind, "unrecognized");

        let long = std::iter::once("record.cpu: incomplete value int".to_string())
            .chain((1..=40).map(|line| format!("    ./record.cue:{line}:1")))
            .collect::<Vec<_>>()
            .join("\n");
        let reports = parse(&long);
        assert_eq!(reports[0].lines.len(), 40);
        assert_eq!(reports[0].text.len(), RETAINED_LINES);
        let emission = emit(&booking(), &[stated("ops-1", "cpu", json!(8))]);
        let diagnostic = diagnostic(&reports[0], &emission);
        assert!(diagnostic.truncated);
        // Only lines the emission holds are cited.
        assert_eq!(diagnostic.cited.len(), emission.lines.len());
    }

    #[test]
    fn refusals_name_their_cause() {
        assert_eq!(
            Refusal::Invalid("x".into()).to_string(),
            "invalid record input: x"
        );
        assert_eq!(
            Refusal::Unavailable("y".into()).to_string(),
            "CUE backend unavailable: y"
        );
        assert_eq!(
            Refusal::Unsupported("z".into()).to_string(),
            "CUE backend outside the tested series v0.17: z"
        );
    }

    #[test]
    fn conjuncts_put_one_constraint_per_line() {
        assert_eq!(
            FieldType::Integral { min: -1, max: 3 }.conjuncts(),
            vec!["int", ">=-1", "<=3"]
        );
        assert_eq!(
            FieldType::Float { min: 0.5, max: 2.0 }.conjuncts(),
            vec!["float", "<=2.0", ">=0.5"]
        );
        assert_eq!(
            FieldType::Enumeration {
                of: vec!["a".into(), "b\"c".into()]
            }
            .conjuncts(),
            vec![r#""a" | "b\"c""#]
        );
        assert_eq!(FieldType::Flag.conjuncts(), vec!["bool"]);
    }

    #[test]
    fn declared_types_refuse_inverted_or_unbounded_shapes() {
        let valid = |kind: FieldType| kind.valid();
        assert_eq!(
            valid(FieldType::Integral { min: 2, max: 1 }),
            Err("has an inverted bound".into())
        );
        assert_eq!(valid(FieldType::Integral { min: 1, max: 1 }), Ok(()));
        for (min, max) in [(f64::NAN, 1.0), (0.0, f64::INFINITY), (2.0, 1.0)] {
            assert_eq!(
                valid(FieldType::Float { min, max }),
                Err("requires finite ordered bounds".into())
            );
        }
        assert_eq!(valid(FieldType::Float { min: 1.0, max: 1.0 }), Ok(()));
        assert_eq!(
            valid(FieldType::Enumeration { of: vec![] }),
            Err("needs 1..=8 members".into())
        );
        assert_eq!(
            valid(FieldType::Enumeration {
                of: (0..9).map(|n| n.to_string()).collect()
            }),
            Err("needs 1..=8 members".into())
        );
        assert_eq!(
            valid(FieldType::Enumeration {
                of: vec!["x".repeat(129)]
            }),
            Err("has a member exceeding 128 bytes".into())
        );
        assert_eq!(
            valid(FieldType::Enumeration {
                of: vec!["x".repeat(128), "a".into(), "a".into()]
            }),
            Err("repeats an enumeration member".into())
        );
        assert_eq!(valid(FieldType::Flag), Ok(()));
    }

    #[test]
    fn evaluation_runs_in_a_pinned_module_root_with_the_emitted_instance() {
        // A fixture executable echoes back what `evaluate` wrote and how it was
        // invoked, so the hermetic root and its argument list are observable.
        let directory = tempfile::tempdir().expect("temp dir");
        let program = directory.path().join("cue");
        std::fs::write(
            &program,
            "#!/bin/sh\nprintf '%s|' \"$@\"\nprintf 'HOME=%s|' \"$HOME\"\ncat cue.mod/module.cue record.cue\nprintf 'diagnostic\\n' >&2\nexit 3\n",
        )
        .expect("write fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("make fixture executable");
        }
        let backend = Backend {
            program,
            ..fixture_backend()
        };
        let outcome = evaluate(&backend, "record: {\n}\n").expect("the fixture runs");
        assert!(!outcome.success());
        assert_eq!(outcome.stderr, "diagnostic\n");
        let (head, files) = outcome.stdout.split_once("HOME=").expect("home printed");
        assert_eq!(head, "eval|-c|--out|json|record.cue|");
        let (home, files) = files.split_once('|').expect("home terminated");
        assert!(!home.is_empty());
        assert_eq!(files, format!("{}record: {{\n}}\n", module_root()));

        let missing = Backend {
            program: directory.path().join("absent"),
            ..fixture_backend()
        };
        assert!(matches!(
            evaluate(&missing, "record: {}\n"),
            Err(Refusal::Unavailable(message)) if message.starts_with("spawn: ")
        ));
    }

    fn refusal(spec: &RecordSpec, observations: &[Observation]) -> String {
        match admit(spec, observations) {
            Err(Refusal::Invalid(message)) => message,
            other => panic!("expected an admission refusal, got {other:?}"),
        }
    }

    fn only(kind: FieldType, default: Option<Value>) -> RecordSpec {
        RecordSpec {
            label: "only".into(),
            fields: vec![field("only", kind, true, default)],
        }
    }

    #[test]
    fn admission_names_every_declaration_refusal() {
        let mut unlabeled = booking();
        unlabeled.label = "if".into();
        let empty = RecordSpec {
            label: "empty".into(),
            fields: vec![],
        };
        let mut crowded = booking();
        crowded.fields = (0..=MAX_FIELDS)
            .map(|index| field(&format!("f{index}"), FieldType::Flag, true, None))
            .collect();
        let named = |name: &str| RecordSpec {
            label: "named".into(),
            fields: vec![field(name, FieldType::Flag, true, None)],
        };
        let mut twice = booking();
        twice
            .fields
            .push(field("cpu", FieldType::Flag, false, None));
        let members = |of: Vec<String>| only(FieldType::Enumeration { of }, None);
        let cases = [
            (
                unlabeled,
                "the record label must be an identifier".to_string(),
            ),
            (empty, format!("a record needs 1..={MAX_FIELDS} fields")),
            (crowded, format!("a record needs 1..={MAX_FIELDS} fields")),
            (
                named("9lives"),
                "field `9lives` is not an admitted name".into(),
            ),
            (twice, "field `cpu` is declared twice".into()),
            (
                only(FieldType::Integral { min: 2, max: 1 }, None),
                "field `only` has an inverted bound".into(),
            ),
            (
                only(
                    FieldType::Float {
                        min: f64::NAN,
                        max: 1.0,
                    },
                    None,
                ),
                "field `only` requires finite ordered bounds".into(),
            ),
            (
                only(
                    FieldType::Float {
                        min: 0.0,
                        max: f64::INFINITY,
                    },
                    None,
                ),
                "field `only` requires finite ordered bounds".into(),
            ),
            (
                only(FieldType::Float { min: 1.0, max: 0.5 }, None),
                "field `only` requires finite ordered bounds".into(),
            ),
            (
                members(vec![]),
                format!("field `only` needs 1..={MAX_MEMBERS} members"),
            ),
            (
                members((0..=MAX_MEMBERS).map(|index| format!("m{index}")).collect()),
                format!("field `only` needs 1..={MAX_MEMBERS} members"),
            ),
            (
                members(vec!["x".repeat(MAX_MEMBER_BYTES + 1)]),
                format!("field `only` has a member exceeding {MAX_MEMBER_BYTES} bytes"),
            ),
            (
                members(vec!["a".into(), "a".into()]),
                "field `only` repeats an enumeration member".into(),
            ),
            (
                only(FieldType::Flag, Some(json!(1))),
                "field `only` default needs a JSON bool".into(),
            ),
        ];
        for (spec, expected) in cases {
            assert_eq!(refusal(&spec, &[]), expected);
        }
    }

    #[test]
    fn admission_accepts_every_declaration_at_its_bounds() {
        let full = RecordSpec {
            label: "full".into(),
            fields: (0..MAX_FIELDS)
                .map(|index| field(&format!("f{index}"), FieldType::Flag, true, None))
                .collect(),
        };
        let widest = only(
            FieldType::Enumeration {
                of: (0..MAX_MEMBERS)
                    .map(|index| format!("{index}{}", "x".repeat(MAX_MEMBER_BYTES - 1)))
                    .collect(),
            },
            None,
        );
        for spec in [
            full,
            widest,
            only(FieldType::Integral { min: 3, max: 3 }, Some(json!(3))),
            only(FieldType::Float { min: 0.5, max: 0.5 }, Some(json!(0.5))),
        ] {
            assert_eq!(admit(&spec, &[]), Ok(()), "{spec:?}");
        }
    }

    #[test]
    fn admission_names_every_observation_refusal() {
        let spec = booking();
        let mut unbounded = stated("s1", "cpu", json!(8));
        unbounded.source_id = "s".repeat(129);
        let mut silent = stated("s1", "cpu", json!(8));
        silent.statement = " \t".into();
        let mut verbose = stated("s1", "cpu", json!(8));
        verbose.statement = "x".repeat(513);
        let cases = [
            (
                vec![stated("", "cpu", json!(8))],
                "every observation needs a bounded source id".to_string(),
            ),
            (
                vec![unbounded],
                "every observation needs a bounded source id".into(),
            ),
            (
                vec![silent],
                "observation from `s1` needs 1..=512 bytes of source text".into(),
            ),
            (
                vec![verbose],
                "observation from `s1` needs 1..=512 bytes of source text".into(),
            ),
            (
                vec![stated("s1", "gpu", json!(1))],
                "`gpu` is not a declared field; preparation cannot invent an undeclared fact"
                    .into(),
            ),
            (
                vec![stated("s1", "cpu", json!("eight"))],
                "field `cpu` stated value needs a JSON integer".into(),
            ),
            (
                vec![open("s1", "region", vec![json!("us")])],
                format!("field `region` must leave 2..={MAX_MEMBERS} values open"),
            ),
            (
                vec![open("s1", "region", vec![json!("us"); MAX_MEMBERS + 1])],
                format!("field `region` must leave 2..={MAX_MEMBERS} values open"),
            ),
            (
                vec![open(
                    "s1",
                    "region",
                    vec![json!("us"), json!("eu"), json!("us")],
                )],
                "field `region` repeats an alternative".into(),
            ),
            (
                vec![open("s1", "region", vec![json!("us"), json!("mars")])],
                "field `region` alternative needs a declared enumeration member".into(),
            ),
            (
                vec![stated("s1", "cpu", json!(8)); MAX_OBSERVATIONS + 1],
                format!("at most {MAX_OBSERVATIONS} observations"),
            ),
        ];
        for (observations, expected) in cases {
            assert_eq!(refusal(&spec, &observations), expected);
        }
    }

    #[test]
    fn admission_accepts_every_observation_at_its_bounds() {
        let spec = only(
            FieldType::Enumeration {
                of: (0..MAX_MEMBERS).map(|index| format!("m{index}")).collect(),
            },
            None,
        );
        let mut longest = stated(&"s".repeat(128), "only", json!("m0"));
        longest.statement = "x".repeat(512);
        let widest = open(
            "s2",
            "only",
            (0..MAX_MEMBERS)
                .map(|index| json!(format!("m{index}")))
                .collect(),
        );
        let pair = open("s3", "only", vec![json!("m0"), json!("m1")]);
        let mut many = vec![longest, widest, pair];
        many.resize(MAX_OBSERVATIONS, stated("s4", "only", json!("m1")));
        assert_eq!(admit(&spec, &many), Ok(()));
    }
}
