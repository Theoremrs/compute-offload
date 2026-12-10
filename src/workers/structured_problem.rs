//! A bounded scalar profile for preparing a versioned problem interpretation.
//!
//! The host supplies constraints and provenance. The optional worker checks
//! the declared scalar domains and observations. Reports retain the exact
//! inputs and distinguish provisional inputs from selected values.

use std::collections::BTreeSet;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::contracts::{validate_source, FieldId, ProblemId, SourceRef};
use crate::graph::stable_hash;

use super::process::{encode, WorkerProcess};
use super::{TransportError, WorkerCommand};

const VERSION: u16 = 1;
const CUE_VERSION: &str = "v0.17.1";
const CAPABILITY: &str = "structured_problem.prepare";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FIELDS: usize = 128;
const MAX_OBSERVATIONS: usize = 32;
const MAX_SOURCES: usize = 16;
const MAX_ASSUMPTIONS: usize = 32;
const MAX_NOTE_BYTES: usize = 4_096;
const MAX_UNIT_BYTES: usize = 128;
const MAX_TEXT_BYTES: usize = 32_768;
const MAX_NUMBER_BYTES: usize = 128;

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredProblem {
    pub version: u16,
    pub id: ProblemId,
    pub objective: String,
    #[serde(default)]
    pub assumptions: Vec<String>,
    pub fields: Vec<ProblemField>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProblemField {
    pub id: FieldId,
    pub kind: ScalarKind,
    #[serde(default)]
    pub nullable: bool,
    pub minimum: Option<String>,
    pub maximum: Option<String>,
    pub unit: Option<String>,
    #[serde(default)]
    pub constraint_sources: Vec<SourceRef>,
    #[serde(rename = "default")]
    pub default_value: Option<DeclaredDefault>,
    #[serde(default)]
    pub observations: Vec<Observation>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScalarKind {
    Boolean,
    Text,
    Integer,
    Decimal,
}

/// Numerical values use strings to preserve precision and fixed-point scale
/// across hosts and workers.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ScalarValue {
    Null,
    Boolean(bool),
    Text(String),
    Integer(
        #[schemars(length(min = 1, max = 128), regex(pattern = r"^-?(0|[1-9][0-9]*)$"))] String,
    ),
    Decimal(
        #[schemars(
            length(min = 3, max = 128),
            regex(pattern = r"^-?(0|[1-9][0-9]*)\.[0-9]+$")
        )]
        String,
    ),
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredDefault {
    pub value: ScalarValue,
    #[serde(default)]
    pub sources: Vec<SourceRef>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub basis: ObservationBasis,
    pub value: ScalarValue,
    #[serde(default)]
    pub sources: Vec<SourceRef>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationBasis {
    Observed,
    Uncertain,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProblemManifest {
    pub protocol: u16,
    pub capability: String,
    pub operation_version: u16,
    pub engine: String,
    pub engine_version: String,
    pub adapter_version: u16,
    pub max_fields: usize,
    pub max_observations_per_field: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedProblem {
    /// Digest of the entire admitted interpretation, including source revisions.
    pub revision: String,
    pub interpretation: StructuredProblem,
    pub manifest: ProblemManifest,
    pub fields: Vec<FieldAssessment>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FieldAssessment {
    pub id: FieldId,
    pub state: FieldState,
    /// Observed or explicitly defaulted values only. Null is a tagged value.
    pub value: Option<ScalarValue>,
    pub issues: Vec<FieldIssue>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldState {
    Observed,
    Defaulted,
    Missing,
    Uncertain,
    Conflicting,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldIssue {
    DomainConflict,
    ObservationConflict,
    DefaultConflict,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum PreparationError {
    #[error("unsupported problem version {0}")]
    UnsupportedVersion(u16),
    #[error("invalid problem at {path}: {reason}")]
    InvalidInput { path: String, reason: String },
    #[error("structured problem worker is unavailable")]
    Unavailable,
    #[error("incompatible structured problem worker manifest")]
    IncompatibleManifest,
    #[error("structured problem worker returned an invalid result")]
    InvalidWorkerResult,
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Negotiate the installed profile without sending problem data.
pub fn discover_profile(
    command: Option<&WorkerCommand>,
) -> Result<ProblemManifest, PreparationError> {
    let (worker, manifest) = open_profile(command)?;
    worker.finish()?;
    Ok(manifest)
}

/// Check the supplied scalar interpretation with the pinned CUE profile.
/// The result reports field-level consistency and provenance for this
/// interpretation. It does not attest to source truth or solve the objective.
pub fn prepare_problem(
    problem: &StructuredProblem,
    command: Option<&WorkerCommand>,
) -> Result<PreparedProblem, PreparationError> {
    validate(problem)?;
    encode(problem).map_err(|error| invalid_input("problem", error.to_string()))?;
    let revision = stable_hash(problem);
    let frame = encode(&WorkerRequest {
        kind: "prepare",
        request_id: &revision,
        fields: problem.fields.iter().map(WorkerField::from).collect(),
    })?;
    let (mut worker, manifest) = open_profile(command)?;
    let result = exchange_prepare(&mut worker, frame)?;
    worker.finish()?;
    let fields = result.assess(problem, &revision)?;
    Ok(PreparedProblem {
        revision,
        interpretation: problem.clone(),
        manifest,
        fields,
    })
}

fn open_profile(
    command: Option<&WorkerCommand>,
) -> Result<(WorkerProcess, ProblemManifest), PreparationError> {
    let mut worker = command
        .ok_or(PreparationError::Unavailable)?
        .start(TIMEOUT)?;
    let Hello { kind, manifest } = worker.receive()?;
    if kind != "hello" || !manifest.matches() {
        return Err(PreparationError::IncompatibleManifest);
    }
    Ok((worker, manifest))
}

/// Send the encoded request frame and read the single result frame. A worker
/// that exits before reading closes stdin under the write; prefer its explicit
/// exit status to the resulting broken-pipe error, matching `WorkerCommand::exchange`.
fn exchange_prepare(
    worker: &mut WorkerProcess,
    frame: Vec<u8>,
) -> Result<WorkerResult, TransportError> {
    let sent = worker.send_encoded(frame);
    if matches!(sent, Err(TransportError::Timeout)) {
        return Err(TransportError::Timeout);
    }
    let result = worker.receive::<WorkerResult>();
    if let Err(exit @ TransportError::Exit(_)) = result {
        return Err(exit);
    }
    sent?;
    result
}

#[derive(Deserialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    #[serde(flatten)]
    manifest: ProblemManifest,
}

impl ProblemManifest {
    fn matches(&self) -> bool {
        self.protocol == VERSION
            && self.capability == CAPABILITY
            && self.operation_version == VERSION
            && self.engine == "cue"
            && self.engine_version == CUE_VERSION
            && self.adapter_version == VERSION
            && self.max_fields == MAX_FIELDS
            && self.max_observations_per_field == MAX_OBSERVATIONS
    }
}

#[derive(Serialize)]
struct WorkerRequest<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: &'a str,
    fields: Vec<WorkerField<'a>>,
}

#[derive(Serialize)]
struct WorkerField<'a> {
    id: &'a FieldId,
    kind: ScalarKind,
    nullable: bool,
    minimum: Option<&'a str>,
    maximum: Option<&'a str>,
    default: Option<&'a ScalarValue>,
    observations: Vec<&'a ScalarValue>,
}

impl<'a> From<&'a ProblemField> for WorkerField<'a> {
    fn from(field: &'a ProblemField) -> Self {
        Self {
            id: &field.id,
            kind: field.kind,
            nullable: field.nullable,
            minimum: field.minimum.as_deref(),
            maximum: field.maximum.as_deref(),
            default: field.default_value.as_ref().map(|value| &value.value),
            observations: field.observed().collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerResult {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    fields: Vec<FieldFacts>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldFacts {
    id: FieldId,
    domain_valid: bool,
    observations_valid: bool,
    default_valid: bool,
}

impl WorkerResult {
    fn assess(
        self,
        problem: &StructuredProblem,
        request_id: &str,
    ) -> Result<Vec<FieldAssessment>, PreparationError> {
        let expected_fields = problem.fields.iter().map(|field| &field.id);
        if self.kind != "result"
            || self.request_id != request_id
            || !expected_fields.eq(self.fields.iter().map(|field| &field.id))
        {
            return Err(PreparationError::InvalidWorkerResult);
        }
        problem
            .fields
            .iter()
            .zip(self.fields)
            .map(|(field, facts)| facts.assess(field))
            .collect()
    }
}

impl FieldFacts {
    fn assess(self, field: &ProblemField) -> Result<FieldAssessment, PreparationError> {
        let observed = field.observed().next();
        self.check_consistency(field, observed.is_some())?;
        let issues = self.issues();
        let (state, value) = select_outcome(field, observed, !issues.is_empty());
        Ok(FieldAssessment {
            id: field.id.clone(),
            state,
            value: value.cloned(),
            issues,
        })
    }

    fn check_consistency(
        &self,
        field: &ProblemField,
        has_observed: bool,
    ) -> Result<(), PreparationError> {
        if self.spurious_conflict(field, has_observed) || self.impossible_satisfaction(field) {
            return Err(PreparationError::InvalidWorkerResult);
        }
        Ok(())
    }

    fn spurious_conflict(&self, field: &ProblemField, has_observed: bool) -> bool {
        (!self.observations_valid && !has_observed)
            || (!self.default_valid && field.default_value.is_none())
    }

    fn impossible_satisfaction(&self, field: &ProblemField) -> bool {
        if self.domain_valid {
            return false;
        }
        let inadmissible = |value: &ScalarValue| !(field.nullable && *value == ScalarValue::Null);
        let impossible_observed = self.observations_valid && field.observed().any(inadmissible);
        let impossible_default = self.default_valid
            && field
                .default_value
                .as_ref()
                .is_some_and(|default| inadmissible(&default.value));
        impossible_observed || impossible_default
    }

    fn issues(&self) -> Vec<FieldIssue> {
        [
            (self.domain_valid, FieldIssue::DomainConflict),
            (self.observations_valid, FieldIssue::ObservationConflict),
            (self.default_valid, FieldIssue::DefaultConflict),
        ]
        .into_iter()
        .filter_map(|(valid, issue)| (!valid).then_some(issue))
        .collect()
    }
}

fn select_outcome<'a>(
    field: &'a ProblemField,
    observed: Option<&'a ScalarValue>,
    has_issues: bool,
) -> (FieldState, Option<&'a ScalarValue>) {
    if has_issues {
        (FieldState::Conflicting, None)
    } else if let Some(value) = observed {
        (FieldState::Observed, Some(value))
    } else if !field.observations.is_empty() {
        (FieldState::Uncertain, None)
    } else if let Some(default) = &field.default_value {
        (FieldState::Defaulted, Some(&default.value))
    } else {
        (FieldState::Missing, None)
    }
}

impl ProblemField {
    fn observed(&self) -> impl Iterator<Item = &ScalarValue> {
        self.observations
            .iter()
            .filter(|value| value.basis == ObservationBasis::Observed)
            .map(|observation| &observation.value)
    }

    fn validate(&self, path: &str) -> Result<(), PreparationError> {
        self.validate_bounds(path)?;
        self.validate_unit(path)?;
        validate_sources(
            &self.constraint_sources,
            &format!("{path}.constraint_sources"),
        )?;
        self.validate_default(path)?;
        self.validate_observations(path)
    }

    fn validate_bounds(&self, path: &str) -> Result<(), PreparationError> {
        for (name, bound) in [("minimum", &self.minimum), ("maximum", &self.maximum)] {
            if bound
                .as_ref()
                .is_some_and(|bound| !valid_number(self.kind, bound))
            {
                return Err(invalid_input(
                    format!("{path}.{name}"),
                    "expected an exact numeric bound of the declared kind",
                ));
            }
        }
        Ok(())
    }

    fn validate_unit(&self, path: &str) -> Result<(), PreparationError> {
        if self
            .unit
            .as_ref()
            .is_some_and(|unit| unit.trim().is_empty() || unit.len() > MAX_UNIT_BYTES)
        {
            return Err(invalid_input(
                format!("{path}.unit"),
                "unit must contain 1 to 128 bytes",
            ));
        }
        Ok(())
    }

    fn validate_default(&self, path: &str) -> Result<(), PreparationError> {
        if let Some(default) = &self.default_value {
            default.value.validate(&format!("{path}.default.value"))?;
            validate_sources(&default.sources, &format!("{path}.default.sources"))?;
        }
        Ok(())
    }

    fn validate_observations(&self, path: &str) -> Result<(), PreparationError> {
        if self.observations.len() > MAX_OBSERVATIONS {
            return Err(invalid_input(
                format!("{path}.observations"),
                "at most 32 observations per field",
            ));
        }
        for (index, observation) in self.observations.iter().enumerate() {
            let path = format!("{path}.observations[{index}]");
            observation.value.validate(&format!("{path}.value"))?;
            if observation.basis == ObservationBasis::Observed && observation.sources.is_empty() {
                return Err(invalid_input(
                    format!("{path}.sources"),
                    "an observed input requires source provenance",
                ));
            }
            validate_sources(&observation.sources, &format!("{path}.sources"))?;
        }
        Ok(())
    }
}

impl ScalarValue {
    fn validate(&self, path: &str) -> Result<(), PreparationError> {
        let valid = match self {
            Self::Integer(value) => valid_number(ScalarKind::Integer, value),
            Self::Decimal(value) => valid_number(ScalarKind::Decimal, value),
            Self::Text(value) => value.len() <= MAX_TEXT_BYTES,
            Self::Boolean(_) | Self::Null => true,
        };
        if valid {
            Ok(())
        } else {
            Err(invalid_input(
                path,
                "invalid exact numeric spelling or oversized text",
            ))
        }
    }
}

fn validate(problem: &StructuredProblem) -> Result<(), PreparationError> {
    if problem.version != VERSION {
        return Err(PreparationError::UnsupportedVersion(problem.version));
    }
    validate_description(problem)?;
    validate_fields(&problem.fields)
}

fn validate_fields(fields: &[ProblemField]) -> Result<(), PreparationError> {
    if fields.is_empty() || fields.len() > MAX_FIELDS {
        return Err(invalid_input("fields", "expected 1 to 128 fields"));
    }
    let mut ids = BTreeSet::new();
    for (index, field) in fields.iter().enumerate() {
        let path = format!("fields[{index}]");
        if !ids.insert(&field.id) {
            return Err(invalid_input(
                format!("{path}.id"),
                "field id must be unique",
            ));
        }
        field.validate(&path)?;
    }
    Ok(())
}

fn validate_description(problem: &StructuredProblem) -> Result<(), PreparationError> {
    if problem.objective.trim().is_empty() || problem.objective.len() > MAX_NOTE_BYTES {
        return Err(invalid_input(
            "objective",
            "objective must contain 1 to 4096 bytes",
        ));
    }
    if problem.assumptions.len() > MAX_ASSUMPTIONS
        || problem
            .assumptions
            .iter()
            .any(|note| note.len() > MAX_NOTE_BYTES)
    {
        return Err(invalid_input(
            "assumptions",
            "at most 32 assumptions of 4096 bytes each",
        ));
    }
    Ok(())
}

fn validate_sources(sources: &[SourceRef], path: &str) -> Result<(), PreparationError> {
    if sources.len() > MAX_SOURCES {
        return Err(invalid_input(path, "at most 16 source references"));
    }
    for (index, source) in sources.iter().enumerate() {
        validate_source(source)
            .map_err(|error| invalid_input(format!("{path}[{index}]"), error.message))?;
    }
    Ok(())
}

fn valid_number(kind: ScalarKind, value: &str) -> bool {
    if value.len() > MAX_NUMBER_BYTES {
        return false;
    }
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    match kind {
        ScalarKind::Integer => valid_integer_digits(unsigned),
        ScalarKind::Decimal => unsigned
            .split_once('.')
            .is_some_and(|(whole, fraction)| valid_integer_digits(whole) && ascii_digits(fraction)),
        ScalarKind::Boolean | ScalarKind::Text => false,
    }
}

fn ascii_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_integer_digits(value: &str) -> bool {
    ascii_digits(value) && (value == "0" || !value.starts_with('0'))
}

fn invalid_input(path: impl Into<String>, reason: impl Into<String>) -> PreparationError {
    PreparationError::InvalidInput {
        path: path.into(),
        reason: reason.into(),
    }
}
