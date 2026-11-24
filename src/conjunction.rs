//! One positive conjunction over source-labelled assertions, through a pinned
//! ProbLog deployment (CO-STAT-01, CO-STAT-02; a T30 slice).
//!
//! Three rules the module exists to keep:
//!
//! 1. **Dependence is declared, never inferred.** Every source must state
//!    [`Dependency::SharedLatent`] — one latent behind all that source said, so
//!    two claims from it are as likely as one — or
//!    [`Dependency::IndependentPerUniqueAssertion`], one latent per distinct
//!    proposition. A source that states nothing is refused, because silence that
//!    multiplies into independence is what CO-STAT-01 forbids. Across sources
//!    independence is its own declaration, and a correlated source set is
//!    refused rather than approximated by it.
//! 2. **One key, one observation.** `(source, proposition)` identifies an
//!    assertion, so repeating it adds no evidence under either model, and two
//!    priors for one key is a refusal — never an average, never a tie-break. A
//!    shared latent carries one prior for its whole source, because one Boolean
//!    variable cannot hold two probabilities.
//! 3. **No accepted number means no number.** A missing, off-pin, late or
//!    malformed backend yields [`Error`]. `0.0` is what a model produced, never
//!    a stand-in for an assessment that did not happen.
//!
//! The emitted model is indexed facts and one conjunction query, so no caller
//! text reaches Prolog: this is a positive conjunction, not conditioning,
//! negation, disjunction, recursion or arbitrary Prolog.
//!
//! Who enforces what. The version pin, the exact shape of the emitted model, and
//! the compiled weights agreeing with the admitted priors are enforced inside
//! the trusted pinned worker (`workers/problog/worker.py`), in one place each.
//! This module adds what a worker cannot decide for itself: admission before
//! dispatch, the data and deployment revisions a result is bound to, and a reply
//! that is a probability. A direct-child deadline is not a general sandbox.
//!
//! Not delivered: planning, MCP, an operation kind, a wire schema, calibration,
//! evidence, several conjunctions per call, or any source model beyond the two
//! declarations above.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::contracts::SourceId;
use crate::graph::stable_hash;
use crate::workers::{TransportError, WorkerCommand};

pub const CONTRACT: &str = "compute-offload.problog-conjunction/v1";
const PROFILE: &str = "problog_source_conjunction_v1";
/// The one compiler this profile uses. It is not a request field, so nothing on
/// the wire can select a backend outside the lifecycle argument in the worker.
const COMPILER: &str = "sdd";
const SEMIRING: &str = "prob";

pub const MAX_SOURCES: usize = 32;
pub const MAX_ASSERTIONS: usize = 64;
const MAX_ALLOWANCE: Duration = Duration::from_secs(30);

/// Why there is no probability. Every kind means no backend value was
/// accepted; they differ in what a host should do next.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The declaration set is not admissible. Raised before any process is
    /// dispatched, so a refusal never consumes a compile allowance.
    InvalidDeclarationSet,
    /// A dependency model this profile recognises but does not compile, refused
    /// rather than approximated by the nearest supported one.
    UnsupportedSemantics,
    /// No usable pinned deployment, or the worker reports its install is outside
    /// the pin it was qualified against. Says nothing about the claims.
    BackendUnavailable,
    /// A backend ran and produced nothing reportable: late, malformed, or a
    /// reply that is not a probability for the model that was admitted.
    Indeterminate,
}

impl ErrorKind {
    /// The stable wire code for this kind.
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidDeclarationSet => "invalid_declaration_set",
            Self::UnsupportedSemantics => "unsupported_semantics",
            Self::BackendUnavailable => "backend_unavailable",
            Self::Indeterminate => "indeterminate",
        }
    }
}

/// A refusal: its kind, a human-readable detail, and the transport failure
/// behind it when there was one, kept as [`std::error::Error::source`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error {
    kind: ErrorKind,
    detail: String,
    source: Option<TransportError>,
}

impl Error {
    fn new(kind: ErrorKind, detail: String) -> Self {
        Self {
            kind,
            detail,
            source: None,
        }
    }

    fn invalid(detail: String) -> Self {
        Self::new(ErrorKind::InvalidDeclarationSet, detail)
    }

    fn unsupported(detail: String) -> Self {
        Self::new(ErrorKind::UnsupportedSemantics, detail)
    }

    fn unavailable(detail: String) -> Self {
        Self::new(ErrorKind::BackendUnavailable, detail)
    }

    fn indeterminate(detail: String) -> Self {
        Self::new(ErrorKind::Indeterminate, detail)
    }

    fn caused_by(mut self, source: TransportError) -> Self {
        self.source = Some(source);
        self
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// The transport failure behind this refusal, typed.
    pub fn transport(&self) -> Option<&TransportError> {
        self.source.as_ref()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = match self.kind {
            ErrorKind::InvalidDeclarationSet => "invalid declaration set",
            ErrorKind::UnsupportedSemantics => "unsupported semantics",
            ErrorKind::BackendUnavailable => "ProbLog backend unavailable",
            ErrorKind::Indeterminate => "no probability assessed",
        };
        write!(formatter, "{prefix}: {}", self.detail)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// How one source's own assertions relate to each other.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum Dependency {
    /// One latent behind everything this source stated, so its assertions are
    /// the same event and a second claim adds no confidence.
    SharedLatent,
    /// One latent per distinct `(source, proposition)`. Repeats still add
    /// nothing; different propositions from one source become independent, and
    /// that is the source's declaration to make, not this profile's default.
    IndependentPerUniqueAssertion,
}

impl Dependency {
    fn label(self) -> &'static str {
        match self {
            Self::SharedLatent => "shared_latent",
            Self::IndependentPerUniqueAssertion => "independent_per_unique_assertion",
        }
    }
}

/// What one source said about one proposition.
#[derive(Clone, Debug, PartialEq)]
pub struct Assertion {
    pub source: SourceId,
    /// The proposition asserted. Both id fields use the repository's one
    /// bounded-identifier rule, so a key is comparable across them.
    pub proposition: SourceId,
    /// A host-declared prior probability, strictly between 0 and 1. The
    /// profile does not infer a prior from confidence scores or calibrate it.
    pub prior: f64,
}

/// A conjunction over source-labelled assertions.
///
/// Deliberately exhaustive: hosts build it with a struct literal, and a new
/// declaration axis must break them so they decide it rather than inherit a
/// default.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    /// One dependency declaration per source. A source absent from this list is
    /// refused rather than treated as independent.
    pub sources: Vec<(SourceId, Dependency)>,
    pub assertions: Vec<Assertion>,
    /// Independence between different sources, which this profile compiles only
    /// when it is stated. `false` asks for correlated sources and is refused.
    pub independent_across_sources: bool,
    /// Digest of the source snapshot the priors were read from (CO-STAT-01 data
    /// revision). Required and non-zero: an unset identity must not become a
    /// valid-looking revision.
    pub data_revision: [u8; 32],
}

/// A host-attested pinned deployment. The command is fixed here, so request data
/// cannot name an executable, an argument or a compiler.
#[derive(Clone, Debug)]
pub struct Backend {
    command: WorkerCommand,
    /// The interpreter and adapter the host selected, carried into the report.
    program: Value,
    identity: String,
}

impl Backend {
    /// Bind absolute interpreter and adapter paths plus a real deployment
    /// digest. The version pin is not re-checked here: the worker refuses its
    /// own off-pin install on every call, so that rule lives in one place.
    pub fn pinned(
        interpreter: PathBuf,
        adapter: PathBuf,
        deployment_revision: [u8; 32],
    ) -> Result<Self, Error> {
        for (what, path) in [("interpreter", &interpreter), ("adapter", &adapter)] {
            if !path.is_absolute() || !path.is_file() {
                return Err(Error::unavailable(format!(
                    "the {what} must be an existing absolute path the host trusts"
                )));
            }
        }
        // The digest names the host's install, so an unset one is a deployment
        // matter, not a fault in any declaration.
        let deployment = revision(deployment_revision).ok_or_else(|| {
            Error::unavailable(format!("the deployment revision {UNSET_REVISION}"))
        })?;
        let command = WorkerCommand::new(&interpreter)
            .arg("-I")
            .arg("-B")
            .arg(&adapter);
        let identity = stable_hash((
            PROFILE,
            COMPILER,
            SEMIRING,
            command.identity(),
            deployment_revision,
        ));
        Ok(Self {
            program: json!({
                "id": "problog",
                "compiler": COMPILER,
                "semiring": SEMIRING,
                "interpreter": interpreter.to_string_lossy(),
                "adapter": adapter.to_string_lossy(),
                "deployment_revision": deployment,
                "backend_identity": identity,
            }),
            command,
            identity,
        })
    }

    pub fn backend_identity(&self) -> &str {
        &self.identity
    }

    /// Admit the declarations, compile them through the pinned backend, and
    /// return the conjunction's probability with the record it stands on.
    pub fn assess(&self, problem: &Problem, allowance: Duration) -> Result<Assessment, Error> {
        if allowance < Duration::from_millis(1) || allowance > MAX_ALLOWANCE {
            return Err(Error::invalid(format!(
                "the compile allowance must be in 1..={} ms, got {} ms",
                MAX_ALLOWANCE.as_millis(),
                allowance.as_millis()
            )));
        }
        if !problem.independent_across_sources {
            return Err(Error::unsupported(
                "correlated sources are outside this profile: it compiles one latent per \
                 source and independence between sources, and will not treat a declared \
                 correlation as independence"
                    .into(),
            ));
        }
        let data_revision = revision(problem.data_revision)
            .ok_or_else(|| Error::invalid(format!("the data revision {UNSET_REVISION}")))?;
        let model = admit(problem)?;
        let request = json!({
            "protocol": CONTRACT,
            // The text and the structure travel separately, so the worker can
            // prove the model it compiles is the admitted one, and a prior its
            // own numeral read cannot carry is refused instead of rounded.
            "program": model.program,
            "latents": model.latents.iter().map(|p| format!("{p:e}")).collect::<Vec<_>>(),
            "assignments": model.assignments,
        });
        let reply = read_reply(&self.call(&request, allowance)?, &model)?;
        let probability = reply.probability;
        // Host-attested deployment facts, plus what the worker said its install
        // actually is: one backend object, no second version gate in Rust.
        let mut backend = self.program.as_object().cloned().ok_or_else(|| {
            Error::indeterminate("the backend description is not an object".into())
        })?;
        backend.insert("versions".to_string(), json!(reply.versions));
        Ok(Assessment {
            probability,
            report: json!({
                "contract": CONTRACT,
                "profile": PROFILE,
                "model_identity": identity(&model, &data_revision),
                "data_revision": data_revision,
                "backend": backend,
                "assumptions": {
                    "cross_source": "declared_independent",
                    "sources": model.sources,
                    "duplication": "one_assertion_per_source_and_proposition",
                    "prior_status": "host_declared_not_calibrated",
                    "conditioning": "none",
                    "negation": "none",
                },
                "limits": {
                    "representation": "binary64_ieee754",
                    "arithmetic": "structured compile and weighted model count, in the \
                     backend's own floating arithmetic",
                    "exact_certificate": false,
                    "interval_or_error_bound": false,
                    "source_ambiguity": "not resolved; no source validation is performed",
                    "statistical_uncertainty": "not estimated; nothing here fits a model to data",
                    "numerical_error": "present and unbounded",
                    "monte_carlo_error": "not applicable; the inference does not sample",
                    "compile_allowance_ms": allowance.as_millis() as u64,
                    "supervision": "direct child only, not OS isolation",
                },
                "diagnostics": diagnostics(&model),
                "adequacy": adequacy(),
                "assertions": model.assertions,
                "model": {
                    "latents": reply.latents,
                    "emitted_bytes": model.program.len(),
                    "emitted_program": model.program,
                    "sdd_variables": reply.sdd_variables,
                    "sdd_nodes": reply.sdd_nodes,
                },
                "probability": probability,
                "probability_bits": reply.probability_bits,
            }),
        })
    }

    /// One JSON frame in, one out, stdout EOF and a clean exit before any
    /// result is interpreted. Framing happens before the process starts, so a
    /// model too large for the transport is refused without dispatch.
    fn call(&self, request: &Value, allowance: Duration) -> Result<Value, Error> {
        let frame = crate::workers::encode(request).map_err(|error| {
            Error::invalid("the emitted model cannot be framed for the transport".into())
                .caused_by(error)
        })?;
        let reply: Value = self
            .command
            .exchange(frame, allowance)
            .map_err(|error| transport_failure(error, allowance))?;
        if reply.get("protocol") != Some(&json!(CONTRACT)) {
            return Err(Error::indeterminate(format!(
                "the reply protocol {:?} is not {CONTRACT}",
                reply.get("protocol")
            )));
        }
        reply_status(reply)
    }
}

/// Classify a failed exchange, keeping the transport error as the source.
fn transport_failure(error: TransportError, allowance: Duration) -> Error {
    match error {
        // A deadline stays a deadline: it says nothing about the model.
        TransportError::Timeout => Error::indeterminate(format!(
            "the worker exceeded its {} ms allowance before returning a value",
            allowance.as_millis()
        )),
        // A backend that never started is a deployment matter.
        TransportError::Spawn(_) | TransportError::InvalidCommand => {
            Error::unavailable("could not start the worker".into())
        }
        _ => Error::indeterminate("the worker exchange failed".into()),
    }
    .caused_by(error)
}

/// Pass an `ok` reply through; any other status becomes its typed error.
fn reply_status(reply: Value) -> Result<Value, Error> {
    let reason = |reply: &Value| {
        reply
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("the worker gave no reason")
            .to_string()
    };
    match reply.get("status").and_then(Value::as_str) {
        Some("ok") => Ok(reply),
        Some("unsupported") => Err(Error::unsupported(reason(&reply))),
        Some("unavailable") => Err(Error::unavailable(reason(&reply))),
        Some(other) => Err(Error::indeterminate(format!(
            "worker status {other}: {}",
            reason(&reply)
        ))),
        None => Err(Error::indeterminate("the reply carries no status".into())),
    }
}

/// What an `ok` reply must say, parsed once where it enters. Counts are
/// unsigned and the versions are a name-to-version map, so a reply that is not
/// shaped like a compile never reaches the receipt.
#[derive(Debug, Deserialize)]
struct Reply {
    probability: f64,
    probability_bits: String,
    versions: BTreeMap<String, String>,
    latents: u64,
    sdd_variables: u64,
    sdd_nodes: u64,
}

/// Accept a worker reply only if it is a normal binary64 probability strictly
/// inside (0, 1), agrees with its own bit pattern, and describes the model that
/// was admitted.
fn read_reply(reply: &Value, model: &Model) -> Result<Reply, Error> {
    let reply = Reply::deserialize(reply)
        .map_err(|error| Error::indeterminate(format!("the reply is malformed: {error}")))?;
    // A subnormal has already lost significand bits to underflow, so it is not
    // the full-precision value the report's bit pattern promises. Refusing it
    // with zero keeps underflow from passing as either evidence or a value.
    if !(reply.probability.is_normal() && reply.probability < 1.0) {
        return Err(Error::indeterminate(format!(
            "the backend returned {:e}, which is underflow or outside this positive, \
             non-certain model",
            reply.probability
        )));
    }
    // The reply states the value twice, as a number and as its bits. Asking
    // them to agree is what lets the report promise that the number below is
    // the number the backend computed, unrounded.
    if reply.probability_bits != format!("{:016x}", reply.probability.to_bits()) {
        return Err(Error::indeterminate(
            "the reply's probability does not match its own bit pattern".into(),
        ));
    }
    if reply.latents != model.latents.len() as u64 {
        return Err(Error::indeterminate(format!(
            "the worker compiled {} latents for a model that admits {}",
            reply.latents,
            model.latents.len()
        )));
    }
    Ok(reply)
}

/// An assessed conjunction: the number, and the one scoped report of what it
/// stands on. Built only by [`Backend::assess`], so the number and the report
/// cannot disagree.
#[derive(Clone, Debug, PartialEq)]
pub struct Assessment {
    probability: f64,
    report: Value,
}

impl Assessment {
    /// P(all admitted assertions), as the backend computed it.
    pub fn probability(&self) -> f64 {
        self.probability
    }

    /// The serializable record a receipt carries.
    pub fn report(&self) -> &Value {
        &self.report
    }

    pub fn model_identity(&self) -> &str {
        self.report["model_identity"].as_str().unwrap_or_default()
    }
}

/// The admitted model: latents in emitted order, the latent each assertion uses,
/// the internal text, and what each source declared.
#[derive(Debug)]
struct Model {
    latents: Vec<f64>,
    assignments: Vec<u64>,
    program: String,
    sources: Vec<Value>,
    assertions: Vec<Value>,
}

/// Collapse repeated keys, lay out latents, emit the internal model. Nothing
/// here touches a backend, so every refusal is reachable before a process exists.
fn admit(problem: &Problem) -> Result<Model, Error> {
    check_counts(problem)?;
    let declared = declared_sources(problem)?;
    let unique = unique_assertions(problem, &declared)?;
    let mut model = Model {
        latents: Vec::new(),
        assignments: Vec::new(),
        program: String::new(),
        sources: Vec::new(),
        assertions: Vec::new(),
    };
    for (source, &dependency) in &declared {
        let keys: Vec<_> = unique
            .iter()
            .filter(|((key_source, _), _)| key_source == source)
            .collect();
        lay_out_source(&mut model, source, dependency, &keys)?;
    }
    model.program = program(&model.latents, &model.assignments);
    Ok(model)
}

fn check_counts(problem: &Problem) -> Result<(), Error> {
    if problem.sources.is_empty() || problem.sources.len() > MAX_SOURCES {
        return Err(Error::invalid(format!(
            "1..={MAX_SOURCES} source declarations, got {}",
            problem.sources.len()
        )));
    }
    if problem.assertions.is_empty() || problem.assertions.len() > MAX_ASSERTIONS {
        return Err(Error::invalid(format!(
            "1..={MAX_ASSERTIONS} assertions, got {}",
            problem.assertions.len()
        )));
    }
    Ok(())
}

fn declared_sources(problem: &Problem) -> Result<BTreeMap<&SourceId, Dependency>, Error> {
    let mut declared: BTreeMap<&SourceId, Dependency> = BTreeMap::new();
    for (source, dependency) in &problem.sources {
        if declared.insert(source, *dependency).is_some() {
            return Err(Error::invalid(format!(
                "source `{}` is declared twice; one dependency model per source, stated once",
                source.as_str()
            )));
        }
    }
    Ok(declared)
}

/// One unique `(source, proposition)` key's prior and how often it was stated.
struct Stated {
    prior: f64,
    statements: u64,
}

type Key<'a> = (&'a SourceId, &'a SourceId);

fn unique_assertions<'a>(
    problem: &'a Problem,
    declared: &BTreeMap<&SourceId, Dependency>,
) -> Result<BTreeMap<Key<'a>, Stated>, Error> {
    let mut unique: BTreeMap<Key<'a>, Stated> = BTreeMap::new();
    for assertion in &problem.assertions {
        admit_assertion(assertion, declared)?;
        match unique.get_mut(&(&assertion.source, &assertion.proposition)) {
            None => {
                unique.insert(
                    (&assertion.source, &assertion.proposition),
                    Stated {
                        prior: assertion.prior,
                        statements: 1,
                    },
                );
            }
            // A repeat of the same key is the same observation under either
            // model, so only its statement count moves.
            Some(stated) if stated.prior.to_bits() == assertion.prior.to_bits() => {
                stated.statements += 1;
            }
            Some(stated) => {
                return Err(Error::invalid(format!(
                    "source `{}` states proposition `{}` with different priors, {} and {}; \
                     one key is one assertion, so a conflicting prior is refused",
                    assertion.source.as_str(),
                    assertion.proposition.as_str(),
                    stated.prior,
                    assertion.prior
                )));
            }
        }
    }
    Ok(unique)
}

fn admit_assertion(
    assertion: &Assertion,
    declared: &BTreeMap<&SourceId, Dependency>,
) -> Result<(), Error> {
    if !declared.contains_key(&assertion.source) {
        return Err(Error::invalid(format!(
            "source `{}` states proposition `{}` but declares no dependency model; \
             independence is never a default",
            assertion.source.as_str(),
            assertion.proposition.as_str()
        )));
    }
    // Boundary priors are out of scope. All admitted conjunctions have a
    // mathematically positive probability strictly below one.
    if !(assertion.prior.is_finite() && 0.0 < assertion.prior && assertion.prior < 1.0) {
        return Err(Error::invalid(format!(
            "the prior for `{}`/`{}` must be finite and strictly between 0 and 1, got {}",
            assertion.source.as_str(),
            assertion.proposition.as_str(),
            assertion.prior
        )));
    }
    Ok(())
}

/// Lay out one declared source's latents, its source row and its assertion rows.
fn lay_out_source(
    model: &mut Model,
    source: &SourceId,
    dependency: Dependency,
    keys: &[(&Key<'_>, &Stated)],
) -> Result<(), Error> {
    if keys.is_empty() {
        return Err(Error::invalid(format!(
            "source `{}` declares {} but asserts nothing; an unused declaration is an \
             assumption with no model behind it",
            source.as_str(),
            dependency.label()
        )));
    }
    let first = model.latents.len();
    if dependency == Dependency::SharedLatent {
        model.latents.push(shared_prior(source, keys)?);
    } else {
        model
            .latents
            .extend(keys.iter().map(|(_, stated)| stated.prior));
    }
    model.sources.push(json!({
        "source": source.as_str(),
        "dependency": dependency.label(),
        "latents": (model.latents.len() - first) as u64,
        "assertions": keys.len() as u64,
    }));
    for (offset, ((_, proposition), stated)) in keys.iter().enumerate() {
        let latent = match dependency {
            Dependency::SharedLatent => first,
            Dependency::IndependentPerUniqueAssertion => first + offset,
        } as u64;
        model.assignments.push(latent);
        // The prior travels as its exact bits, not as a decimal: two priors
        // that print alike but differ in bits must not look alike here.
        model.assertions.push(json!({
            "source": source.as_str(),
            "proposition": proposition.as_str(),
            "prior_bits": format!("{:016x}", stated.prior.to_bits()),
            "statements": stated.statements,
            "latent": latent,
        }));
    }
    Ok(())
}

/// The one prior a shared latent holds, or a refusal naming the first that differs.
fn shared_prior(source: &SourceId, keys: &[(&Key<'_>, &Stated)]) -> Result<f64, Error> {
    let shared = keys[0].1.prior;
    if let Some(((_, proposition), stated)) = keys
        .iter()
        .find(|(_, stated)| stated.prior.to_bits() != shared.to_bits())
    {
        return Err(Error::invalid(format!(
            "source `{}` declares a shared latent but states {} for `{}` and {} for \
             `{}`; one latent holds one probability",
            source.as_str(),
            shared,
            keys[0].0 .1.as_str(),
            stated.prior,
            proposition.as_str()
        )));
    }
    Ok(shared)
}

/// The one place internal syntax is produced: weighted facts over indexed
/// latents, one rule per assertion, one conjunction. No identifier text
/// appears, so nothing a caller wrote can reach Prolog as text.
fn program(latents: &[f64], assignments: &[u64]) -> String {
    let mut program = String::new();
    for (index, prior) in latents.iter().enumerate() {
        program.push_str(&format!("{prior:e}::c{index}.\n"));
    }
    for (index, latent) in assignments.iter().enumerate() {
        program.push_str(&format!("p{index} :- c{latent}.\n"));
    }
    let query: Vec<String> = (0..assignments.len())
        .map(|index| format!("p{index}"))
        .collect();
    program.push_str(&format!("q :- {}.\nquery(q).\n", query.join(",")));
    program
}

/// What each diagnostic family can say about this profile (CO-STAT-03). The
/// conjunction is one compiled count over independent latents, so nothing
/// iterates or samples (no convergence), nothing is fitted (no residuals), and
/// the profile receives no observations to check a prediction against. What it
/// can report is sensitivity: every latent is required by the query, so the
/// probability is the product of the latent priors, and its derivative with
/// respect to one prior is the product of all the others. That figure follows
/// from the admitted structure alone; it is computed here, not by the backend.
fn diagnostics(model: &Model) -> Value {
    let latents: Vec<Value> = model
        .latents
        .iter()
        .enumerate()
        .map(|(index, prior)| {
            let derivative: f64 = model
                .latents
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != index)
                .map(|(_, other)| other)
                .product();
            json!({"latent": format!("c{index}"), "prior": prior, "derivative": derivative})
        })
        .collect();
    json!({
        "convergence": {
            "state": "not_applicable",
            "reason": "exact knowledge compilation; nothing iterates or samples",
        },
        "residuals": {
            "state": "not_applicable",
            "reason": "no model is fitted to data",
        },
        "predictive_check": {
            "state": "unavailable",
            "reason": "the profile receives no observations to check a prediction against",
        },
        "sensitivity": {
            "state": "supported",
            "method": "first-order derivative of the conjunction with respect to each \
                       latent prior, from the admitted structure, in binary64",
            "latents": latents,
        },
    })
}

/// The profile's adequacy gate. A completed compile establishes the number the
/// declarations imply, not that the declarations describe the world, so the
/// gate is never passed by process success.
fn adequacy() -> Value {
    json!({
        "state": "not_established",
        "reasons": [
            "priors are host-declared, not calibrated",
            "no predictive check against observations was possible",
        ],
        "causal_queries": "unresolved",
    })
}

/// The deterministic model identity (CO-STAT-01): profile, data revision, every
/// source's declaration and every admitted assertion with its prior's exact bits
/// and latent index. It is computed from the declarations alone, so two hosts
/// reach the same string without contacting a backend, and repeating an
/// assertion does not move it: repetition adds no observation, so it is not part
/// of the model. A prior's last bit, a dependency declaration or the data
/// revision does change it.
fn identity(model: &Model, data_revision: &str) -> String {
    stable_hash(json!({
        "contract": CONTRACT,
        "profile": PROFILE,
        "semiring": SEMIRING,
        "data_revision": data_revision,
        "cross_source": "declared_independent",
        "sources": model.sources,
        "assertions": model.assertions.iter().map(|assertion| {
            json!({
                "source": assertion["source"],
                "proposition": assertion["proposition"],
                "prior_bits": assertion["prior_bits"],
                "latent": assertion["latent"],
            })
        }).collect::<Vec<_>>(),
    }))
}

const UNSET_REVISION: &str = "must be a real digest of what it names; zero means unset";

/// Bind a revision digest into the report. A zero digest means unset, so it must
/// never become a valid-looking revision (CO-STAT-01, CO-DATA-02); the caller
/// decides whose fault an unset digest is.
fn revision(value: [u8; 32]) -> Option<String> {
    if value.iter().all(|byte| *byte == 0) {
        return None;
    }
    let mut text = String::from("sha256:");
    for byte in value {
        text.push_str(&format!("{byte:02x}"));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: [u8; 32] = [7u8; 32];

    fn id(value: &str) -> SourceId {
        SourceId::new(value).unwrap()
    }

    fn assertion(source: &str, proposition: &str, prior: f64) -> Assertion {
        Assertion {
            source: id(source),
            proposition: id(proposition),
            prior,
        }
    }

    /// One source stating 0.9 for two propositions: the profile's fixture.
    fn fixture(dependency: Dependency) -> Problem {
        Problem {
            sources: vec![(id("s0"), dependency)],
            assertions: vec![assertion("s0", "p0", 0.9), assertion("s0", "p1", 0.9)],
            independent_across_sources: true,
            data_revision: DATA,
        }
    }

    /// The identity a result carries for these declarations.
    fn ident(problem: &Problem) -> String {
        let model = admit(problem).unwrap();
        identity(&model, &revision(problem.data_revision).unwrap())
    }

    #[test]
    fn a_shared_latent_emits_one_weight_over_both_propositions() {
        let model = admit(&fixture(Dependency::SharedLatent)).unwrap();
        assert_eq!(model.latents, vec![0.9]);
        assert_eq!(model.assignments, vec![0, 0]);
        assert_eq!(
            model.program,
            "9e-1::c0.\np0 :- c0.\np1 :- c0.\nq :- p0,p1.\nquery(q).\n"
        );
        assert_eq!(model.sources[0]["latents"], json!(1));
        assert_eq!(model.sources[0]["assertions"], json!(2));
    }

    #[test]
    fn explicit_independence_emits_one_weight_per_proposition() {
        let model = admit(&fixture(Dependency::IndependentPerUniqueAssertion)).unwrap();
        assert_eq!(model.latents, vec![0.9, 0.9]);
        assert_eq!(model.assignments, vec![0, 1]);
        assert_eq!(
            model.program,
            "9e-1::c0.\n9e-1::c1.\np0 :- c0.\np1 :- c1.\nq :- p0,p1.\nquery(q).\n"
        );
    }

    #[test]
    fn repeating_an_assertion_adds_no_observation_under_either_model() {
        for dependency in [
            Dependency::SharedLatent,
            Dependency::IndependentPerUniqueAssertion,
        ] {
            let once = fixture(dependency);
            let mut thrice = fixture(dependency);
            thrice.assertions.push(assertion("s0", "p0", 0.9));
            thrice.assertions.push(assertion("s0", "p0", 0.9));
            let one = admit(&once).unwrap();
            let many = admit(&thrice).unwrap();
            assert_eq!(one.program, many.program);
            assert_eq!(one.latents, many.latents);
            assert_eq!(one.assignments, many.assignments);
            assert_eq!(
                ident(&once),
                ident(&thrice),
                "repetition does not change the model"
            );
            assert_eq!(many.assertions[0]["statements"], json!(3));
            assert_eq!(one.assertions[0]["statements"], json!(1));
        }
    }

    #[test]
    fn one_key_with_two_priors_is_refused_not_combined() {
        let mut problem = fixture(Dependency::IndependentPerUniqueAssertion);
        problem.assertions.push(assertion("s0", "p0", 0.8));
        let error = admit(&problem).unwrap_err();
        assert_eq!(error.code(), "invalid_declaration_set");
        assert!(
            error.to_string().contains("different priors, 0.9 and 0.8"),
            "{error}"
        );
    }

    #[test]
    fn an_undeclared_source_is_refused_instead_of_becoming_independent() {
        let problem = Problem {
            assertions: vec![assertion("s0", "p0", 0.9), assertion("s1", "p1", 0.9)],
            ..fixture(Dependency::SharedLatent)
        };
        let error = admit(&problem).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("independence is never a default"),
            "{error}"
        );
    }

    #[test]
    fn a_shared_latent_refuses_two_confidences_from_one_source() {
        let problem = Problem {
            assertions: vec![assertion("s0", "p0", 0.9), assertion("s0", "p1", 0.7)],
            ..fixture(Dependency::SharedLatent)
        };
        assert!(
            admit(&problem)
                .unwrap_err()
                .to_string()
                .contains("one latent holds one probability"),
            "{}",
            admit(&problem).unwrap_err()
        );
    }

    #[test]
    fn a_shared_latent_refusal_names_the_first_key_and_the_first_that_differs() {
        let problem = Problem {
            assertions: vec![
                assertion("s0", "p1", 0.9),
                assertion("s0", "p0", 0.9),
                assertion("s0", "p2", 0.7),
                assertion("s0", "p3", 0.6),
            ],
            ..fixture(Dependency::SharedLatent)
        };
        assert_eq!(
            admit(&problem).unwrap_err().to_string(),
            "invalid declaration set: source `s0` declares a shared latent but states 0.9 for \
             `p0` and 0.7 for `p2`; one latent holds one probability"
        );
    }

    #[test]
    fn declaration_shape_and_prior_errors_are_typed() {
        for (subject, expected) in [
            (
                Problem {
                    sources: vec![],
                    ..fixture(Dependency::SharedLatent)
                },
                "1..=32 source declarations",
            ),
            (
                Problem {
                    assertions: vec![],
                    ..fixture(Dependency::SharedLatent)
                },
                "1..=64 assertions",
            ),
            (
                Problem {
                    sources: vec![
                        (id("s0"), Dependency::SharedLatent),
                        (id("s0"), Dependency::SharedLatent),
                    ],
                    ..fixture(Dependency::SharedLatent)
                },
                "declared twice",
            ),
            (
                Problem {
                    sources: vec![
                        (id("s0"), Dependency::SharedLatent),
                        (id("s1"), Dependency::SharedLatent),
                    ],
                    ..fixture(Dependency::SharedLatent)
                },
                "asserts nothing",
            ),
        ] {
            let error = admit(&subject).unwrap_err();
            assert_eq!(error.code(), "invalid_declaration_set");
            assert!(error.to_string().contains(expected), "{error}");
        }
        let wide = Problem {
            assertions: (0..=MAX_ASSERTIONS)
                .map(|index| assertion("s0", &format!("p{index}"), 0.9))
                .collect(),
            ..fixture(Dependency::IndependentPerUniqueAssertion)
        };
        assert!(admit(&wide).unwrap_err().to_string().contains("1..=64"));
        for prior in [0.0, 1.0, -0.2, 1.4, f64::NAN, f64::INFINITY] {
            let subject = Problem {
                assertions: vec![assertion("s0", "p0", prior)],
                ..fixture(Dependency::SharedLatent)
            };
            assert_eq!(
                admit(&subject).unwrap_err().code(),
                "invalid_declaration_set"
            );
        }
    }

    #[test]
    fn identity_is_canonical_and_follows_every_declared_axis() {
        let shared = fixture(Dependency::SharedLatent);
        let independent = fixture(Dependency::IndependentPerUniqueAssertion);
        let mut reversed = shared.clone();
        reversed.assertions.reverse();
        // Input order cannot move the identity: the model is canonical.
        assert_eq!(ident(&shared), ident(&reversed));
        assert_eq!(ident(&shared).len(), 71);
        // A different dependency declaration, a prior's last bit, or the data
        // revision is a different model.
        let mut adjacent = independent.clone();
        adjacent.assertions[1].prior = f64::from_bits(0.9f64.to_bits() + 1);
        let mut revised = independent.clone();
        revised.data_revision = [8u8; 32];
        for other in [independent.clone(), adjacent, revised] {
            assert_ne!(ident(&shared), ident(&other));
        }
    }

    #[test]
    fn mixed_models_lay_out_latents_in_canonical_source_order() {
        let problem = Problem {
            sources: vec![
                (id("b"), Dependency::IndependentPerUniqueAssertion),
                (id("a"), Dependency::SharedLatent),
            ],
            assertions: vec![
                assertion("b", "p1", 0.8),
                assertion("a", "p1", 0.9),
                assertion("b", "p0", 0.7),
                assertion("a", "p0", 0.9),
            ],
            ..fixture(Dependency::SharedLatent)
        };
        let model = admit(&problem).unwrap();
        assert_eq!(model.latents, vec![0.9, 0.7, 0.8]);
        assert_eq!(model.assignments, vec![0, 0, 1, 2]);
        assert_eq!(
            model.program,
            "9e-1::c0.\n7e-1::c1.\n8e-1::c2.\np0 :- c0.\np1 :- c0.\np2 :- c1.\np3 :- c2.\n\
             q :- p0,p1,p2,p3.\nquery(q).\n"
        );
        assert_eq!(model.sources[0]["latents"], json!(1));
        assert_eq!(model.sources[1]["latents"], json!(2));
    }

    /// Each diagnostic family says whether this profile supports it. Only the
    /// one that can say something does: the conjunction is the product of its
    /// latent priors, so its first-order sensitivity to one prior is the
    /// product of all the others.
    #[test]
    fn diagnostics_state_what_this_profile_can_and_cannot_check() {
        let problem = Problem {
            sources: vec![
                (id("b"), Dependency::IndependentPerUniqueAssertion),
                (id("a"), Dependency::SharedLatent),
            ],
            assertions: vec![
                assertion("b", "p1", 0.8),
                assertion("a", "p1", 0.9),
                assertion("b", "p0", 0.7),
                assertion("a", "p0", 0.9),
            ],
            ..fixture(Dependency::SharedLatent)
        };
        let model = admit(&problem).unwrap();

        let diagnostics = diagnostics(&model);

        assert_eq!(diagnostics["convergence"]["state"], "not_applicable");
        assert_eq!(diagnostics["residuals"]["state"], "not_applicable");
        assert_eq!(diagnostics["predictive_check"]["state"], "unavailable");
        let sensitivity = &diagnostics["sensitivity"];
        assert_eq!(sensitivity["state"], "supported");
        assert_eq!(
            sensitivity["latents"],
            json!([
                {"latent": "c0", "prior": 0.9, "derivative": 0.7 * 0.8},
                {"latent": "c1", "prior": 0.7, "derivative": 0.9 * 0.8},
                {"latent": "c2", "prior": 0.8, "derivative": 0.9 * 0.7},
            ])
        );
    }

    /// A compile that succeeded is not an adequate model: the priors are
    /// declared, nothing was checked against data, and no causal question is
    /// identified by a conjunction of declared beliefs.
    #[test]
    fn process_success_never_establishes_adequacy() {
        let adequacy = adequacy();

        assert_eq!(adequacy["state"], "not_established");
        assert_eq!(adequacy["causal_queries"], "unresolved");
        assert!(adequacy["reasons"]
            .as_array()
            .is_some_and(|reasons| !reasons.is_empty()));
    }

    /// A binding and an allowance are validated before any process exists, so a
    /// refusal cannot consume a compile allowance.
    #[test]
    fn admission_and_binding_fail_before_dispatch() {
        let shell = PathBuf::from("/bin/sh");
        assert_eq!(
            Backend::pinned(PathBuf::from("python3"), shell.clone(), DATA)
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );
        assert_eq!(
            Backend::pinned(shell.clone(), PathBuf::from("x"), DATA)
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );
        // An unset deployment digest is the host's deployment, not the claims.
        assert_eq!(
            Backend::pinned(shell.clone(), shell.clone(), [0u8; 32])
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );
        let backend = Backend::pinned(shell.clone(), shell, DATA).unwrap();
        assert_eq!(backend.backend_identity().len(), 71);
        let problem = fixture(Dependency::SharedLatent);
        for (allowance, expected) in [
            (Duration::ZERO, "invalid_declaration_set"),
            (
                MAX_ALLOWANCE + Duration::from_millis(1),
                "invalid_declaration_set",
            ),
        ] {
            assert_eq!(
                backend.assess(&problem, allowance).unwrap_err().code(),
                expected
            );
        }
        let mut correlated = problem.clone();
        correlated.independent_across_sources = false;
        assert_eq!(
            backend
                .assess(&correlated, Duration::from_secs(1))
                .unwrap_err()
                .code(),
            "unsupported_semantics"
        );
        let mut revision = problem.clone();
        revision.data_revision = [0u8; 32];
        assert_eq!(
            backend
                .assess(&revision, Duration::from_secs(1))
                .unwrap_err()
                .code(),
            "invalid_declaration_set"
        );
    }

    fn backend_running(program: &str, script: &str) -> Backend {
        Backend {
            command: WorkerCommand::new(program).arg("-c").arg(script),
            program: json!({}),
            identity: String::new(),
        }
    }

    #[test]
    fn a_transport_failure_keeps_its_kind_and_its_typed_source() {
        use std::error::Error as _;
        let request = json!({"protocol": CONTRACT});
        let cases = [
            (
                backend_running("/bin/sh", "sleep 5"),
                ErrorKind::Indeterminate,
                TransportError::Timeout,
            ),
            (
                backend_running("/nonexistent/problog-python", ""),
                ErrorKind::BackendUnavailable,
                TransportError::Spawn(String::new()),
            ),
            (
                backend_running("/bin/sh", "read line; echo '{}'; echo '{}'"),
                ErrorKind::Indeterminate,
                TransportError::UnexpectedOutput,
            ),
        ];
        for (backend, kind, transport) in cases {
            let error = backend
                .call(&request, Duration::from_millis(300))
                .unwrap_err();
            assert_eq!(error.kind(), kind, "{error}");
            let kept = error.transport().expect("the transport error is kept");
            assert_eq!(
                std::mem::discriminant(kept),
                std::mem::discriminant(&transport),
                "{kept:?}"
            );
            assert!(error.source().is_some());
        }
        let oversized = json!({"blob": "x".repeat(crate::contracts::MAX_CONTROL_BYTES)});
        let error = backend_running("/nonexistent/never-started", "")
            .call(&oversized, Duration::from_millis(300))
            .unwrap_err();
        // Refused while framing, before a process could be spawned.
        assert_eq!(error.kind(), ErrorKind::InvalidDeclarationSet, "{error}");
        assert_eq!(error.transport(), Some(&TransportError::FrameTooLarge));
    }

    fn reply(probability: f64, latents: u64) -> Value {
        json!({
            "status": "ok",
            "versions": {"problog": "2.2.6"},
            "probability": probability,
            "probability_bits": format!("{:016x}", probability.to_bits()),
            "latents": latents,
            "sdd_variables": 3,
            "sdd_nodes": 4,
        })
    }

    #[test]
    fn a_well_formed_reply_for_the_admitted_model_is_read() {
        let model = admit(&fixture(Dependency::IndependentPerUniqueAssertion)).unwrap();
        let read = read_reply(&reply(0.81, 2), &model).unwrap();
        assert_eq!(read.probability.to_bits(), 0.81f64.to_bits());
        assert_eq!(read.sdd_variables, 3);
        assert_eq!(read.sdd_nodes, 4);
        assert_eq!(read.versions["problog"], "2.2.6");
    }

    /// 21 independent priors of 1e-15 multiply to about 1e-315, a subnormal
    /// whose significand has already lost most of its bits. Such a value is
    /// underflow, not a binary64 probability, and must not be reported as one.
    #[test]
    fn a_subnormal_probability_is_refused_as_underflow() {
        let model = admit(&fixture(Dependency::IndependentPerUniqueAssertion)).unwrap();
        let underflow = (0..21).fold(1.0f64, |product, _| product * 1e-15);
        assert!(underflow > 0.0 && !underflow.is_normal());
        for value in [underflow, f64::MIN_POSITIVE / 2.0, 0.0, 1.0, f64::NAN] {
            assert_eq!(
                read_reply(&reply(value, 2), &model).unwrap_err().code(),
                "indeterminate",
                "{value:e}"
            );
        }
        assert!(read_reply(&reply(f64::MIN_POSITIVE, 2), &model).is_ok());
    }

    /// The receipt repeats what the worker says it compiled, so a reply for a
    /// different model, or counts that are not counts, carry no value.
    #[test]
    fn a_reply_that_does_not_describe_the_admitted_model_is_refused() {
        let model = admit(&fixture(Dependency::IndependentPerUniqueAssertion)).unwrap();
        let mut wrong = vec![reply(0.81, 7), reply(0.81, 2), reply(0.81, 2)];
        wrong[1]["sdd_nodes"] = json!(-1);
        wrong[2]["versions"] = json!(null);
        let mut mismatched = reply(0.81, 2);
        mismatched["probability_bits"] = json!("0");
        wrong.push(mismatched);
        for bad in wrong {
            assert_eq!(
                read_reply(&bad, &model).unwrap_err().code(),
                "indeterminate",
                "{bad}"
            );
        }
    }

    #[test]
    fn the_emitted_numeral_parses_back_to_the_admitted_bits() {
        for prior in [
            0.9,
            0.81,
            0.1,
            1e-15,
            f64::EPSILON,
            5e-324,
            0.500_000_000_000_000_1,
        ] {
            let text = format!("{prior:e}");
            assert_eq!(
                text.parse::<f64>().unwrap().to_bits(),
                prior.to_bits(),
                "{text}"
            );
        }
    }

    /// A pinned backend whose "interpreter" is a shell script: it reads the one
    /// request frame, keeps a copy beside itself, then runs `then`.
    fn worker(then: &str) -> (tempfile::TempDir, Backend) {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("temp dir");
        let script = directory.path().join("worker");
        let request = directory.path().join("request.json");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nIFS= read -r request\nprintf '%s' \"$request\" > '{}'\n{then}\n",
                request.display()
            ),
        )
        .expect("write the worker");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make the worker executable");
        let backend = Backend::pinned(script.clone(), script, [9u8; 32]).expect("pinned");
        (directory, backend)
    }

    fn replying(reply: &Value) -> String {
        format!("printf '%s\\n' '{reply}'")
    }

    fn ok_reply() -> Value {
        json!({
            "protocol": CONTRACT,
            "status": "ok",
            "probability": 0.9,
            "probability_bits": format!("{:016x}", 0.9f64.to_bits()),
            "versions": {"problog": "2.2.6"},
            "latents": 1,
            "sdd_variables": 1,
            "sdd_nodes": 3,
        })
    }

    #[test]
    fn an_ok_reply_becomes_the_probability_and_the_report_it_stands_on() {
        let (directory, backend) = worker(&replying(&ok_reply()));
        let problem = fixture(Dependency::SharedLatent);
        let assessment = backend
            .assess(&problem, Duration::from_secs(30))
            .expect("assessed");
        let model = admit(&problem).unwrap();

        let request: Value = serde_json::from_slice(
            &std::fs::read(directory.path().join("request.json")).expect("request kept"),
        )
        .expect("request is JSON");
        assert_eq!(
            request,
            json!({
                "protocol": CONTRACT,
                "program": model.program,
                "latents": ["9e-1"],
                "assignments": [0, 0],
            })
        );

        assert_eq!(assessment.probability(), 0.9);
        assert_eq!(assessment.model_identity(), ident(&problem));
        let report = assessment.report();
        assert_eq!(report["probability"], json!(0.9));
        assert_eq!(report["probability_bits"], ok_reply()["probability_bits"]);
        assert_eq!(report["data_revision"], json!(revision(DATA).unwrap()));
        assert_eq!(report["backend"]["versions"], json!({"problog": "2.2.6"}));
        assert_eq!(
            report["backend"]["backend_identity"],
            json!(backend.backend_identity())
        );
        assert_eq!(report["limits"]["compile_allowance_ms"], json!(30_000));
        assert_eq!(
            report["model"],
            json!({
                "latents": 1,
                "emitted_bytes": model.program.len(),
                "emitted_program": model.program,
                "sdd_variables": 1,
                "sdd_nodes": 3,
            })
        );
    }

    #[test]
    fn declarations_are_refused_before_a_worker_is_asked() {
        // The worker would fail loudly, so each refusal below is the admission's.
        let (_directory, backend) = worker("exit 9");
        let refuse = |problem: &Problem, allowance: Duration| {
            backend
                .assess(problem, allowance)
                .expect_err("refused")
                .to_string()
        };
        let problem = fixture(Dependency::SharedLatent);
        assert_eq!(
            refuse(&problem, Duration::ZERO),
            "invalid declaration set: the compile allowance must be in 1..=30000 ms, got 0 ms"
        );
        assert_eq!(
            refuse(&problem, Duration::from_millis(30_001)),
            "invalid declaration set: the compile allowance must be in 1..=30000 ms, got \
             30001 ms"
        );
        let correlated = Problem {
            independent_across_sources: false,
            ..problem.clone()
        };
        assert!(refuse(&correlated, Duration::from_secs(1))
            .starts_with("unsupported semantics: correlated sources are outside this profile"));
        let unset = Problem {
            data_revision: [0; 32],
            ..problem.clone()
        };
        assert_eq!(
            refuse(&unset, Duration::from_secs(1)),
            format!("invalid declaration set: the data revision {UNSET_REVISION}")
        );
        let undeclared = Problem {
            sources: Vec::new(),
            ..problem
        };
        assert_eq!(
            backend
                .assess(&undeclared, Duration::from_secs(1))
                .expect_err("refused")
                .kind(),
            ErrorKind::InvalidDeclarationSet
        );
    }

    #[test]
    fn the_shortest_allowance_is_admitted_and_then_spent() {
        let (_directory, backend) = worker("exec /bin/sleep 5");
        let error = backend
            .assess(&fixture(Dependency::SharedLatent), Duration::from_millis(1))
            .expect_err("no worker answers within a millisecond");
        assert_ne!(error.kind(), ErrorKind::InvalidDeclarationSet);
    }

    #[test]
    fn reply_statuses_and_transport_failures_stay_typed() {
        let reply = |fields: Value| replying(&fields);
        // A replying worker gets an allowance no loaded host will spend; only the
        // worker that never replies is held to a short one.
        let ample = Duration::from_secs(20);
        let cases = [
            (
                reply(json!({"protocol": CONTRACT, "status": "unsupported", "detail": "no"})),
                "unsupported semantics: no",
                None,
            ),
            (
                reply(json!({"protocol": CONTRACT, "status": "unavailable", "detail": "off pin"})),
                "ProbLog backend unavailable: off pin",
                None,
            ),
            (
                reply(json!({"protocol": CONTRACT, "status": "odd"})),
                "no probability assessed: worker status odd: the worker gave no reason",
                None,
            ),
            (
                reply(json!({"protocol": CONTRACT})),
                "no probability assessed: the reply carries no status",
                None,
            ),
            (
                reply(json!({"protocol": "other/v0", "status": "ok"})),
                "no probability assessed: the reply protocol Some(String(\"other/v0\")) is not \
                 compute-offload.problog-conjunction/v1",
                None,
            ),
            (
                reply(json!({"status": "ok"})),
                "no probability assessed: the reply protocol None is not \
                 compute-offload.problog-conjunction/v1",
                None,
            ),
            (
                reply(json!({"protocol": CONTRACT, "status": "ok", "probability": 0.5})),
                "no probability assessed: the reply is malformed",
                None,
            ),
            (
                "exit 3".to_string(),
                "no probability assessed: the worker exchange failed",
                Some(TransportError::Exit(Some(3))),
            ),
            (
                "exec /bin/sleep 30".to_string(),
                "no probability assessed: the worker exceeded its 300 ms allowance before \
                 returning a value",
                Some(TransportError::Timeout),
            ),
        ];
        for (then, expected, transport) in cases {
            let (_directory, backend) = worker(&then);
            let allowance = if transport == Some(TransportError::Timeout) {
                Duration::from_millis(300)
            } else {
                ample
            };
            let error = backend
                .assess(&fixture(Dependency::SharedLatent), allowance)
                .expect_err(expected);
            assert!(
                error.to_string().starts_with(expected),
                "{error} for {then}"
            );
            assert_eq!(error.transport(), transport.as_ref(), "{then}");
        }
    }

    #[test]
    fn a_worker_that_cannot_start_is_a_deployment_matter() {
        use std::os::unix::fs::PermissionsExt;
        let (directory, backend) = worker("exit 0");
        let script = directory.path().join("worker");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
            .expect("drop the execute bit");
        let error = backend
            .assess(&fixture(Dependency::SharedLatent), Duration::from_secs(5))
            .expect_err("cannot start");
        assert_eq!(
            error.to_string(),
            "ProbLog backend unavailable: could not start the worker"
        );
        assert!(matches!(error.transport(), Some(TransportError::Spawn(_))));
    }
}
