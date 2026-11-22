//! A host-selected cvc5 SyGuS profile for finite grammars of pure unary integer terms.
//!
//! The typed API ([`Cvc5Synthesis`]) is the engine boundary: one problem, one
//! search, one independently validated outcome. [`SynthesisExecutor`] wires that
//! profile into the ordinary operation registry, so a plan step reaches the same
//! search through canonical JSON, a sealed receipt, and the shared budget and
//! binding rules. The operation selects the *problem*, never the executable: a
//! host attains an absolute binary plus deployment and source identities once,
//! and absent that attestation the kind reports `unavailable` instead of falling
//! through to a model or a cached value.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{ExecutionContext, ExecutionReceipt, OperationExecutor};
use crate::contracts::{check_json_bounds, CoverageScope, EvidenceClass};
use crate::graph::stable_hash;
use crate::workers::{TransportError, WorkerCommand};
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

pub(crate) const AFFORDANCE_ID: &str = "sygus.unary_integer";
/// The attested backend name on a receipt. The version slot carries the
/// deployment-bound identity, not the bare solver banner.
const EXECUTOR_ID: &str = "cvc5";
const PROFILE: &str = "cvc5_unary_integer_v1";
const VALIDATOR: &str = "affine_interval_endpoints_i128_v1";
const MAX_SEARCH_MS: u64 = 30_000;
const MAX_SEARCH: Duration = Duration::from_millis(MAX_SEARCH_MS);
/// Process start-up is charged to latency, never to a solver impossibility claim.
const SEARCH_STARTUP_ALLOWANCE_MS: u64 = 25;
/// MCP receipts do not carry a reusable artifact. Rust hosts can revalidate
/// saved typed reports separately; the durable dependency graph is not wired.
const REUSE_SCOPE: &str = "in_memory_report_only";
const ASSURANCE_NONE: &str = "none";
const ASSURANCE_SOLUTION: &str = "cvc5_search_plus_affine_endpoint_validation";
const ASSURANCE_INFEASIBLE: &str = "cvc5_infeasible_for_admitted_grammar";
const UNAVAILABLE: &str = "no host cvc5 synthesis capability is registered";

/// Formal reference function over mathematical integers: `scale * x + offset`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Affine {
    pub scale: i64,
    pub offset: i64,
}

impl Affine {
    fn at(self, x: i64) -> i128 {
        i128::from(self.scale) * i128::from(x) + i128::from(self.offset)
    }
}

/// Admitted grammar terminals. They have no imports, side effects, or overflow.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Term {
    Input,
    Negate,
    Increment,
    Decrement,
    Zero,
    One,
}

impl Term {
    const ALL: [Self; 6] = [
        Self::Input,
        Self::Negate,
        Self::Increment,
        Self::Decrement,
        Self::Zero,
        Self::One,
    ];

    /// The canonical grammar name on the operation wire.
    pub fn name(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Negate => "negate",
            Self::Increment => "increment",
            Self::Decrement => "decrement",
            Self::Zero => "zero",
            Self::One => "one",
        }
    }

    fn syntax(self) -> &'static str {
        match self {
            Self::Input => "x",
            Self::Negate => "(- x)",
            Self::Increment => "(+ x 1)",
            Self::Decrement => "(- x 1)",
            Self::Zero => "0",
            Self::One => "1",
        }
    }

    fn affine(self) -> Affine {
        let (scale, offset) = match self {
            Self::Input => (1, 0),
            Self::Negate => (-1, 0),
            Self::Increment => (1, 1),
            Self::Decrement => (1, -1),
            Self::Zero => (0, 0),
            Self::One => (0, 1),
        };
        Affine { scale, offset }
    }
}

/// The formal obligation applies to every integer in `lower..=upper`.
/// `source_revision` is the host's digest of the interpretation used to
/// produce this obligation (including applicable unit/entity mappings).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SynthesisProblem {
    pub specification: Affine,
    pub lower: i64,
    pub upper: i64,
    pub grammar: BTreeSet<Term>,
    pub source_revision: [u8; 32],
}

impl SynthesisProblem {
    pub fn identity(&self) -> String {
        stable_hash((PROFILE, self))
    }

    fn script(&self) -> String {
        let grammar = self
            .grammar
            .iter()
            .map(|term| term.syntax())
            .collect::<Vec<_>>()
            .join(" ");
        let lower = numeral(self.lower);
        let upper = numeral(self.upper);
        let scale = numeral(self.specification.scale);
        let offset = numeral(self.specification.offset);
        format!(
            "(set-logic LIA)\n\
             (synth-fun f ((x Int)) Int ((I Int)) ((I Int ({grammar}))))\n\
             (declare-var x Int)\n\
             (constraint (=> (and (<= {lower} x) (<= x {upper})) (= (f x) (+ (* {scale} x) {offset}))))\n\
             (check-synth)\n(exit)\n"
        )
    }
}

fn numeral(value: i64) -> String {
    if value < 0 {
        format!("(- {})", value.unsigned_abs())
    } else {
        value.to_string()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SynthesisLimits {
    /// Wall deadline of the search subprocess, not a solver impossibility claim.
    pub search_timeout: Duration,
    /// One comparison for a singleton assumption, otherwise two.
    pub validation_checks: u8,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "status",
    content = "term",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SynthesisOutcome {
    Solution(Term),
    /// cvc5 reported infeasibility within this grammar and formal obligation.
    NoSolution,
    Unknown,
    Timeout,
}

/// A scoped solver result. Only a solution can be reused as an artifact;
/// serialized reports are inspectable, not reusable without revalidation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SynthesisRun {
    profile: &'static str,
    problem: SynthesisProblem,
    problem_id: String,
    backend_identity: String,
    backend_version: String,
    validator: Option<&'static str>,
    outcome: SynthesisOutcome,
}

impl SynthesisRun {
    pub fn outcome(&self) -> &SynthesisOutcome {
        &self.outcome
    }

    pub fn problem_id(&self) -> &str {
        &self.problem_id
    }

    pub fn backend_identity(&self) -> &str {
        &self.backend_identity
    }

    pub fn validator(&self) -> Option<&str> {
        self.validator
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum SynthesisError {
    InvalidProblem,
    InvalidSearchBudget,
    ValidationBudget,
    OutsideGrammar,
    Counterexample { input: i64 },
    Protocol,
    Transport(TransportError),
}

impl fmt::Display for SynthesisError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProblem => write!(formatter, "expected a nonempty interval and grammar"),
            Self::InvalidSearchBudget => write!(formatter, "expected a search budget in (0, 30s]"),
            Self::ValidationBudget => write!(formatter, "insufficient endpoint validation checks"),
            Self::OutsideGrammar => write!(formatter, "candidate is outside the admitted grammar"),
            Self::Counterexample { input } => {
                write!(
                    formatter,
                    "candidate violates the specification at x = {input}"
                )
            }
            Self::Protocol => write!(formatter, "unexpected cvc5 response"),
            Self::Transport(error) => write!(formatter, "cvc5 transport: {error}"),
        }
    }
}

impl std::error::Error for SynthesisError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactError {
    NoValidatedArtifact,
    Stale,
    OutsideAssumptions,
}

impl fmt::Display for ArtifactError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoValidatedArtifact => "only a validated solution can be reused",
            Self::Stale => "artifact problem or deployment changed",
            Self::OutsideAssumptions => "input is outside the validated interval",
        })
    }
}

impl std::error::Error for ArtifactError {}

/// Comparisons the independent validator needs for the widest obligation this
/// profile admits: one for a singleton interval, two otherwise.
const VALIDATION_CHECKS: u8 = 2;

/// Bounds the work saved bytes can cause before a single field is read. A real
/// report is a few hundred bytes, so this is generous yet still finite.
const MAX_REPORT_BYTES: usize = 8 * 1024;

/// The saved form of a [`SynthesisRun`]. It mirrors the emitted JSON with owned
/// strings; deserialization grants a report no trust. [`Cvc5Synthesis::readmit`]
/// checks the current obligation and deployment and independently validates the
/// stored term. Matching metadata does not authenticate who generated it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredReport {
    profile: String,
    problem: SynthesisProblem,
    problem_id: String,
    backend_identity: String,
    backend_version: String,
    validator: Option<String>,
    outcome: SynthesisOutcome,
}

fn parse_report(stored: &[u8]) -> Result<StoredReport, ReadmitError> {
    if stored.is_empty() || stored.len() > MAX_REPORT_BYTES {
        return Err(ReadmitError::Malformed);
    }
    let text = std::str::from_utf8(stored).map_err(|_| ReadmitError::Malformed)?;
    serde_json::from_str(text).map_err(|_| ReadmitError::Malformed)
}

/// Why saved bytes cannot become an artifact. The classes stay apart on
/// purpose: uninterpretable input, a report that bears no proved solution, a
/// report bound to another obligation or deployment, a stored candidate the
/// independent validator rejects, and an input beyond the proved interval. None
/// is a solver outcome, and re-admission never starts a new search.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum ReadmitError {
    Malformed,
    NoValidatedArtifact,
    Stale,
    FalseSolution(SynthesisError),
    OutsideAssumptions,
}

impl fmt::Display for ReadmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => write!(
                formatter,
                "saved bytes are not one bounded report in the admitted shape"
            ),
            Self::NoValidatedArtifact => write!(
                formatter,
                "report carries no validated solution to re-admit"
            ),
            Self::Stale => write!(
                formatter,
                "report belongs to another obligation or deployment"
            ),
            Self::FalseSolution(error) => write!(
                formatter,
                "stored candidate was proved false on re-validation: {error}"
            ),
            Self::OutsideAssumptions => {
                write!(formatter, "input is outside the interval the report proves")
            }
        }
    }
}

impl std::error::Error for ReadmitError {}

/// Connection to a trusted host-installed cvc5 deployment. Reconnect with a
/// new deployment digest if the executable or its build is replaced.
#[derive(Clone, Debug)]
pub struct Cvc5Synthesis {
    command: WorkerCommand,
    backend_identity: String,
    version: String,
}

impl Cvc5Synthesis {
    pub fn connect(binary: PathBuf, deployment_revision: [u8; 32]) -> Result<Self, SynthesisError> {
        let output = WorkerCommand::new(&binary)
            .arg("--version")
            .run_text("", Duration::from_secs(2))
            .map_err(SynthesisError::Transport)?;
        let version = output
            .lines()
            .next()
            .filter(|line| {
                line.strip_prefix("This is cvc5 version ")
                    .is_some_and(|rest| !rest.is_empty())
            })
            .ok_or(SynthesisError::Protocol)?
            .to_string();
        let command = WorkerCommand::new(binary)
            .arg("--lang=sygus2")
            .arg("--seed=0");
        Ok(Self {
            backend_identity: stable_hash((
                PROFILE,
                &version,
                deployment_revision,
                command.identity(),
            )),
            command,
            version,
        })
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// This connection's deployment-bound identity: solver version, the host's
    /// deployment digest, and the fixed command.
    pub fn backend_identity(&self) -> &str {
        &self.backend_identity
    }

    pub fn synthesize(
        &self,
        problem: &SynthesisProblem,
        limits: SynthesisLimits,
    ) -> Result<SynthesisRun, SynthesisError> {
        validate_request(problem, limits)?;
        let outcome = self.search(problem, limits)?;
        Ok(SynthesisRun {
            profile: PROFILE,
            problem: problem.clone(),
            problem_id: problem.identity(),
            backend_identity: self.backend_identity.clone(),
            backend_version: self.version.clone(),
            validator: matches!(outcome, SynthesisOutcome::Solution(_)).then_some(VALIDATOR),
            outcome,
        })
    }

    fn search(
        &self,
        problem: &SynthesisProblem,
        limits: SynthesisLimits,
    ) -> Result<SynthesisOutcome, SynthesisError> {
        let stdout = match self
            .command
            .run_text(&problem.script(), limits.search_timeout)
        {
            Ok(stdout) => stdout,
            Err(TransportError::Timeout) => return Ok(SynthesisOutcome::Timeout),
            Err(error) => return Err(SynthesisError::Transport(error)),
        };
        Ok(match decode(&stdout)? {
            SolverReply::NoSolution => SynthesisOutcome::NoSolution,
            SolverReply::Unknown => SynthesisOutcome::Unknown,
            SolverReply::Candidate(term) => {
                accept_candidate(problem, term, limits.validation_checks)?;
                SynthesisOutcome::Solution(term)
            }
        })
    }

    /// Only execute the data-only term with identical semantics and deployment.
    pub fn reuse(
        &self,
        problem: &SynthesisProblem,
        run: &SynthesisRun,
        input: i64,
    ) -> Result<i128, ArtifactError> {
        let SynthesisOutcome::Solution(term) = run.outcome else {
            return Err(ArtifactError::NoValidatedArtifact);
        };
        if run.problem != *problem || run.backend_identity != self.backend_identity {
            return Err(ArtifactError::Stale);
        }
        evaluate_in_scope(problem, term, input).ok_or(ArtifactError::OutsideAssumptions)
    }

    /// Re-admit saved bytes as this connection's in-memory artifact and
    /// evaluate the candidate at `input`.
    ///
    /// Nothing in the bytes is believed. The obligation is compared
    /// field-for-field with `problem`, the problem identity is recomputed by the
    /// same rule that minted it, and the deployment must be this connection's,
    /// so self-consistent bytes for some other problem are still refused. The
    /// stored candidate then faces the very grammar and end-point validation a
    /// live search faces: the proof is re-run here instead of inherited from the
    /// file, which is why a hash never proves anything on its own. No subprocess
    /// starts and no generated code runs — only the six admitted data-only
    /// terms have semantics. This checks the term, not who produced the report.
    ///
    /// This is not a durable artifact store. A re-admitted candidate holds only
    /// for `problem`'s interval and this deployment, exactly as a report that
    /// never left memory.
    pub fn readmit(
        &self,
        problem: &SynthesisProblem,
        stored: &[u8],
        input: i64,
    ) -> Result<i128, ReadmitError> {
        let report = parse_report(stored)?;
        if report.profile != PROFILE
            || report.problem != *problem
            || report.problem_id != problem.identity()
            || report.backend_identity != self.backend_identity
            || report.backend_version != self.version
        {
            return Err(ReadmitError::Stale);
        }
        let SynthesisOutcome::Solution(term) = report.outcome else {
            return Err(ReadmitError::NoValidatedArtifact);
        };
        if report.validator.as_deref() != Some(VALIDATOR) {
            return Err(ReadmitError::NoValidatedArtifact);
        }
        accept_candidate(problem, term, VALIDATION_CHECKS).map_err(ReadmitError::FalseSolution)?;
        evaluate_in_scope(problem, term, input).ok_or(ReadmitError::OutsideAssumptions)
    }
}

fn evaluate_in_scope(problem: &SynthesisProblem, term: Term, input: i64) -> Option<i128> {
    (problem.lower..=problem.upper)
        .contains(&input)
        .then(|| term.affine().at(input))
}

fn validate_problem(problem: &SynthesisProblem) -> Result<(), SynthesisError> {
    if problem.lower > problem.upper || problem.grammar.is_empty() {
        return Err(SynthesisError::InvalidProblem);
    }
    Ok(())
}

fn validate_request(
    problem: &SynthesisProblem,
    limits: SynthesisLimits,
) -> Result<(), SynthesisError> {
    validate_problem(problem)?;
    if limits.search_timeout.is_zero() || limits.search_timeout > MAX_SEARCH {
        return Err(SynthesisError::InvalidSearchBudget);
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum SolverReply {
    Candidate(Term),
    NoSolution,
    Unknown,
}

fn decode(stdout: &str) -> Result<SolverReply, SynthesisError> {
    if stdout.len() > 4096 {
        return Err(SynthesisError::Protocol);
    }
    let text = stdout.replace('(', " ( ").replace(')', " ) ");
    let tokens: Vec<_> = text.split_ascii_whitespace().collect();
    match tokens.as_slice() {
        ["infeasible"] => return Ok(SolverReply::NoSolution),
        ["fail" | "unknown"] => return Ok(SolverReply::Unknown),
        _ => {}
    }
    let prefix = [
        "(",
        "(",
        "define-fun",
        "f",
        "(",
        "(",
        "x",
        "Int",
        ")",
        ")",
        "Int",
    ];
    let body = tokens
        .strip_prefix(&prefix)
        .and_then(|tokens| tokens.strip_suffix(&[")", ")"]))
        .filter(|tokens| single_expression(tokens))
        .ok_or(SynthesisError::Protocol)?;
    Term::ALL
        .into_iter()
        .find(|term| {
            let text = term.syntax().replace('(', " ( ").replace(')', " ) ");
            body.iter().copied().eq(text.split_ascii_whitespace())
        })
        .map(SolverReply::Candidate)
        .ok_or(SynthesisError::OutsideGrammar)
}

fn single_expression(tokens: &[&str]) -> bool {
    match tokens {
        [token] => !matches!(*token, "(" | ")"),
        ["(", inner @ .., ")"] => !inner.is_empty() && balanced_inside_list(inner),
        _ => false,
    }
}

fn balanced_inside_list(tokens: &[&str]) -> bool {
    let mut depth = 0usize;
    for &token in tokens {
        if token == "(" {
            depth += 1;
        } else if token == ")" {
            let Some(remaining) = depth.checked_sub(1) else {
                return false;
            };
            depth = remaining;
        }
    }
    depth == 0
}

fn accept_candidate(
    problem: &SynthesisProblem,
    term: Term,
    allowance: u8,
) -> Result<(), SynthesisError> {
    validate_problem(problem)?;
    if !problem.grammar.contains(&term) {
        return Err(SynthesisError::OutsideGrammar);
    }
    let endpoints = [problem.lower, problem.upper];
    let checks = if problem.lower == problem.upper { 1 } else { 2 };
    if usize::from(allowance) < checks {
        return Err(SynthesisError::ValidationBudget);
    }
    // The difference of two affine functions is affine. Zero at both extremes
    // implies zero across the entire interval, not just at example inputs.
    for &input in &endpoints[..checks] {
        if term.affine().at(input) != problem.specification.at(input) {
            return Err(SynthesisError::Counterexample { input });
        }
    }
    Ok(())
}

/// Why a host capability cannot be installed. This is a deployment diagnosis,
/// never a solver outcome: a missing or broken cvc5 is not reported as a
/// limitation of the posed problem.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CapabilityError {
    RelativeBinary,
    UnsetDeploymentRevision,
    UnsetSourceRevision,
    Connect(SynthesisError),
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeBinary => write!(
                formatter,
                "the cvc5 executable must be an absolute path the host trusts"
            ),
            Self::UnsetDeploymentRevision => write!(
                formatter,
                "the cvc5 deployment revision must be a real digest of the installed build"
            ),
            Self::UnsetSourceRevision => write!(
                formatter,
                "the source revision must be a real digest of the interpretation problems name"
            ),
            Self::Connect(error) => write!(formatter, "cvc5 deployment: {error}"),
        }
    }
}

impl std::error::Error for CapabilityError {}

/// The host's one-time attestation of an installed cvc5 deployment. Operation
/// data never names a binary, arguments, or either revision: the host supplies
/// them, and reconnects with new revisions when the installed build or the
/// interpretation changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SynthesisCapability {
    pub binary: PathBuf,
    /// Digest of the installed cvc5 build (version, flags, patches).
    pub deployment_revision: [u8; 32],
    /// Digest of the interpretation the problem statements are written against,
    /// including applicable unit and entity mappings.
    pub source_revision: [u8; 32],
}

/// Parse one canonical `sha256:<64 hex>` digest. A zero digest is rejected: an
/// unset identity must not silently become a valid-looking revision.
pub fn parse_digest(text: &str) -> Result<[u8; 32], String> {
    let hex = text
        .strip_prefix("sha256:")
        .ok_or_else(|| "expected `sha256:<64 hex digits>`".to_string())?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("`{text}` is not a sha256 digest"));
    }
    let mut revision = [0u8; 32];
    for (index, pair) in hex.as_bytes().chunks(2).enumerate() {
        let byte = std::str::from_utf8(pair).map_err(|_| format!("`{text}` is not a digest"))?;
        revision[index] =
            u8::from_str_radix(byte, 16).map_err(|_| format!("`{text}` is not a sha256 digest"))?;
    }
    if revision.iter().all(|byte| *byte == 0) {
        return Err("a zero digest means unset, not an identity".to_string());
    }
    Ok(revision)
}

fn digest_hex(revision: [u8; 32]) -> String {
    let mut text = String::from("sha256:");
    for byte in revision {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Canonical request. Integers arrive as decimal strings so a JSON reader that
/// uses IEEE-754 cannot silently round a domain bound or a specification
/// coefficient.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    profile: WireProfile,
    specification: WireAffine,
    lower: String,
    upper: String,
    grammar: Vec<Term>,
    #[serde(default)]
    search_timeout_ms: Option<u64>,
    #[serde(default)]
    expected_backend_identity: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireProfile {
    Cvc5UnaryIntegerV1,
}

impl WireProfile {
    fn canonical(self) -> &'static str {
        match self {
            Self::Cvc5UnaryIntegerV1 => PROFILE,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAffine {
    scale: String,
    offset: String,
}

/// One request that passed wire admission, in the typed form the engine boundary
/// already validates and searches.
struct Admitted {
    profile: &'static str,
    problem: SynthesisProblem,
    search_timeout: Duration,
    expected_backend_identity: Option<String>,
}

fn canonical_integer(text: &str) -> Result<i64, String> {
    let value: i64 = text
        .parse()
        .map_err(|_| format!("`{text}` is not a canonical signed-64-bit decimal"))?;
    if value.to_string() != text {
        return Err(format!("`{text}` is not a canonical signed-64-bit decimal"));
    }
    Ok(value)
}

/// The deadline a *plan* charges for this request. The planner must estimate
/// before it can admit anything, so an unreadable or absent explicit deadline
/// takes the profile ceiling rather than zero. `SynthesisExecutor::admit` is the
/// stricter rule: an explicit deadline outside 1..=30000 is refused instead of
/// being silently rounded to this estimate.
fn planned_deadline(input: &Value) -> Duration {
    let milliseconds = input
        .get("search_timeout_ms")
        .and_then(Value::as_u64)
        .filter(|value| (1..=MAX_SEARCH_MS).contains(value));
    Duration::from_millis(milliseconds.unwrap_or(MAX_SEARCH_MS))
}

/// The planner's estimate for the one route this kind admits. It charges the
/// planned search deadline as the CPU allowance and process start-up to latency,
/// so a refusal or an unobserved measurement cannot make synthesis look free.
pub(crate) fn planned_cost(input: &Value) -> CostEstimate {
    let deadline = planned_deadline(input).as_millis() as f64;
    CostEstimate {
        cpu_ms: deadline,
        latency_ms: deadline + SEARCH_STARTUP_ALLOWANCE_MS as f64,
        ..CostEstimate::default()
    }
}

fn endpoint_checks(problem: &SynthesisProblem) -> u64 {
    u64::from(problem.lower != problem.upper) + 1
}

/// The executor a host registers to serve [`OperationKind::UnarySynthesis`].
/// One attested deployment per instance; a host that trusts two installs
/// registers two executors and pins the one it means per operation.
#[derive(Clone)]
pub struct SynthesisExecutor {
    connection: Cvc5Synthesis,
    source_revision: [u8; 32],
}

impl fmt::Debug for SynthesisExecutor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SynthesisExecutor")
            .field("backend_identity", &self.connection.backend_identity())
            .field("version", &self.connection.version())
            .field("source_revision", &digest_hex(self.source_revision))
            .finish_non_exhaustive()
    }
}

impl SynthesisExecutor {
    /// Probe the attested deployment and install it as this executor's only
    /// backend. The probe is a version query, not a search, so a broken
    /// executable fails here as a deployment diagnosis rather than as an
    /// unknown result.
    pub fn connect(capability: &SynthesisCapability) -> Result<Self, CapabilityError> {
        if !capability.binary.is_absolute() {
            return Err(CapabilityError::RelativeBinary);
        }
        if capability.deployment_revision.iter().all(|byte| *byte == 0) {
            return Err(CapabilityError::UnsetDeploymentRevision);
        }
        if capability.source_revision.iter().all(|byte| *byte == 0) {
            return Err(CapabilityError::UnsetSourceRevision);
        }
        let connection =
            Cvc5Synthesis::connect(capability.binary.clone(), capability.deployment_revision)
                .map_err(CapabilityError::Connect)?;
        Ok(Self {
            connection,
            source_revision: capability.source_revision,
        })
    }

    /// The deployment-bound identity: solver version, the host's deployment
    /// digest, and the fixed command.
    pub fn backend_identity(&self) -> &str {
        self.connection.backend_identity()
    }

    pub fn version(&self) -> &str {
        self.connection.version()
    }

    /// The interpretation revision every problem from this executor names.
    pub fn source_revision(&self) -> String {
        digest_hex(self.source_revision)
    }

    /// The typed connection, so a host can use the typed report and reuse
    /// APIs directly. It cannot select another executable.
    pub fn connection(&self) -> &Cvc5Synthesis {
        &self.connection
    }

    /// Lower a canonical request to the typed problem, keeping the host's
    /// source revision. Errors name the offending field or value.
    fn admit(&self, input: &Value) -> Result<Admitted, String> {
        check_json_bounds(input).map_err(|error| error.to_string())?;
        let wire = WireRequest::deserialize(input).map_err(|error| error.to_string())?;
        let specification = Affine {
            scale: canonical_integer(&wire.specification.scale)
                .map_err(|error| format!("specification.scale: {error}"))?,
            offset: canonical_integer(&wire.specification.offset)
                .map_err(|error| format!("specification.offset: {error}"))?,
        };
        let lower = canonical_integer(&wire.lower).map_err(|error| format!("lower: {error}"))?;
        let upper = canonical_integer(&wire.upper).map_err(|error| format!("upper: {error}"))?;
        if lower > upper {
            return Err(format!("the interval {lower}..={upper} is empty"));
        }
        let grammar = wire.grammar.into_iter().collect::<BTreeSet<_>>();
        if grammar.is_empty() {
            return Err("the grammar must admit at least one term".to_string());
        }
        let search_timeout = match wire.search_timeout_ms {
            Some(milliseconds) if (1..=MAX_SEARCH_MS).contains(&milliseconds) => {
                Duration::from_millis(milliseconds)
            }
            Some(other) => {
                return Err(format!(
                    "search_timeout_ms must be in 1..={MAX_SEARCH_MS}, got {other}"
                ))
            }
            // An absent deadline is the profile ceiling, the same bound the
            // planner already reserved.
            None => MAX_SEARCH,
        };
        Ok(Admitted {
            profile: wire.profile.canonical(),
            problem: SynthesisProblem {
                specification,
                lower,
                upper,
                grammar,
                source_revision: self.source_revision,
            },
            search_timeout,
            expected_backend_identity: wire.expected_backend_identity,
        })
    }

    /// Admit the request, then run one search and prove or refute its candidate
    /// separately. Admission and the backend pin happen before any process is
    /// spawned, so a refusal never consumes a search allowance.
    fn verdict(&self, op: &Operation, input: &Value) -> ExecutionReceipt {
        let identity = self.connection.backend_identity();
        let admitted = match self.admit(input) {
            Ok(admitted) => admitted,
            Err(error) => {
                return stamped(
                    refusal(op, json!({"status": "invalid_input", "error": error})),
                    identity,
                )
            }
        };
        if admitted
            .expected_backend_identity
            .as_deref()
            .is_some_and(|expected| expected != identity)
        {
            return stamped(
                refusal(
                    op,
                    json!({
                        "status": "stale_backend",
                        "error": "the pinned cvc5 deployment is not the installed one",
                        "expected_backend_identity": admitted.expected_backend_identity,
                        "installed_backend_identity": identity,
                    }),
                ),
                identity,
            );
        }
        let limits = SynthesisLimits {
            search_timeout: admitted.search_timeout,
            // The validator needs one comparison for a singleton interval and
            // two otherwise. The operation cannot starve it, because a
            // candidate that was not proved is never a solution.
            validation_checks: VALIDATION_CHECKS,
        };
        let started = Instant::now();
        match self.connection.synthesize(&admitted.problem, limits) {
            Ok(run) => solved(op, &run, &self.connection, &admitted, started.elapsed()),
            Err(error) => failed(op, &admitted, &error, &self.connection, started.elapsed()),
        }
    }
}

impl OperationExecutor for SynthesisExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::UnarySynthesis
    }

    fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
        self.verdict(op, &op.input_key)
    }
}

fn problem_json(profile: &str, problem: &SynthesisProblem) -> Value {
    json!({
        "profile": profile,
        "specification": {
            "scale": problem.specification.scale.to_string(),
            "offset": problem.specification.offset.to_string(),
        },
        "lower": problem.lower.to_string(),
        "upper": problem.upper.to_string(),
        "grammar": problem
            .grammar
            .iter()
            .map(|term| term.name())
            .collect::<Vec<_>>(),
        "source_revision": digest_hex(problem.source_revision),
    })
}

/// What every post-admission receipt says about the search it ran: the exact
/// obligation, the deployment that answered, and the deadline it enforced.
fn header(admitted: &Admitted, backend: &Cvc5Synthesis) -> Value {
    json!({
        "profile": admitted.profile,
        "problem": problem_json(admitted.profile, &admitted.problem),
        "problem_id": admitted.problem.identity(),
        "backend_identity": backend.backend_identity(),
        "backend_version": backend.version(),
        "search_deadline_ms": u64::try_from(admitted.search_timeout.as_millis())
            .unwrap_or(MAX_SEARCH_MS),
        "assurance": ASSURANCE_NONE,
    })
}

fn refusal(op: &Operation, output: Value) -> ExecutionReceipt {
    ExecutionReceipt::refused(op, ExecutorKind::CpuAffordance, output).with_unobserved_cpu()
}

/// Name the installed backend on every receipt this executor produced, so a
/// rejection is attributable to a revision rather than to synthesis in general.
fn stamped(receipt: ExecutionReceipt, identity: &str) -> ExecutionReceipt {
    receipt.resealed(|receipt| {
        receipt.executor_id = Some(EXECUTOR_ID.into());
        receipt.executor_version = Some(identity.into());
    })
}

fn measured(cost: CostEstimate, elapsed: Duration) -> CostEstimate {
    CostEstimate {
        latency_ms: elapsed.as_secs_f64() * 1_000.0,
        ..cost
    }
}

fn solved(
    op: &Operation,
    run: &SynthesisRun,
    backend: &Cvc5Synthesis,
    admitted: &Admitted,
    elapsed: Duration,
) -> ExecutionReceipt {
    let mut output = header(admitted, backend);
    let (evidence, quality) = match run.outcome() {
        SynthesisOutcome::Solution(term) => {
            output["status"] = json!("solution");
            output["term"] = json!(term.name());
            output["validator"] = json!(VALIDATOR);
            output["assurance"] = json!(ASSURANCE_SOLUTION);
            output["artifact_reuse"] = json!(REUSE_SCOPE);
            (EvidenceClass::SolverResult, 1.0)
        }
        SynthesisOutcome::NoSolution => {
            output["status"] = json!("no_solution");
            output["assurance"] = json!(ASSURANCE_INFEASIBLE);
            (EvidenceClass::SolverResult, 0.0)
        }
        SynthesisOutcome::Unknown => {
            output["status"] = json!("unknown");
            output["error"] = json!("cvc5 returned fail or unknown for this grammar");
            (EvidenceClass::Unresolved, 0.0)
        }
        SynthesisOutcome::Timeout => {
            output["status"] = json!("timeout");
            output["error"] = json!("the search deadline was reached");
            (EvidenceClass::Unresolved, 0.0)
        }
    };
    let cost = measured(
        CostEstimate {
            quality,
            ..CostEstimate::default()
        },
        elapsed,
    );
    let receipt = ExecutionReceipt::finalize(op, ExecutorKind::CpuAffordance, cost, output)
        .with_evidence(vec![evidence])
        .with_unobserved_cpu();
    // Only a proved candidate has an evaluated domain, and the proof is
    // universal over the interval rather than a sample of it.
    let receipt = match run.outcome() {
        SynthesisOutcome::Solution(_) => receipt.with_coverage(
            CoverageScope::Full,
            endpoint_checks(&run.problem),
            None,
            Vec::new(),
        ),
        _ => receipt,
    };
    stamped(receipt, backend.backend_identity())
}

fn failed(
    op: &Operation,
    admitted: &Admitted,
    error: &SynthesisError,
    backend: &Cvc5Synthesis,
    elapsed: Duration,
) -> ExecutionReceipt {
    let (status, rejection) = match error {
        SynthesisError::InvalidProblem | SynthesisError::InvalidSearchBudget => {
            ("invalid_input", None)
        }
        SynthesisError::OutsideGrammar => (
            "invalid_candidate",
            Some(json!({"code": "outside_grammar"})),
        ),
        SynthesisError::Counterexample { input } => (
            "invalid_candidate",
            Some(json!({"code": "counterexample", "input": input.to_string()})),
        ),
        SynthesisError::ValidationBudget => (
            "invalid_candidate",
            Some(json!({"code": "validation_budget"})),
        ),
        SynthesisError::Protocol => ("protocol_failure", None),
        SynthesisError::Transport(TransportError::Timeout) => ("timeout", None),
        SynthesisError::Transport(_) => ("transport_failure", None),
    };
    let mut output = header(admitted, backend);
    output["status"] = json!(status);
    output["error"] = json!(error.to_string());
    if let Some(rejection) = rejection {
        output["rejection"] = rejection;
    }
    let cost = measured(CostEstimate::default(), elapsed);
    let receipt = ExecutionReceipt::finalize(op, ExecutorKind::CpuAffordance, cost, output)
        .with_evidence(vec![EvidenceClass::Unresolved])
        .with_unobserved_cpu();
    stamped(receipt, backend.backend_identity())
}

/// A typed refusal to run at all. It names the missing host capability and is
/// distinct from every solver outcome: no search ran, so nothing about the
/// grammar, the interval, or cvc5's completeness is asserted.
pub(crate) fn unavailable_receipt(op: &Operation) -> ExecutionReceipt {
    refusal(op, json!({"status": "unavailable", "error": UNAVAILABLE}))
}

#[cfg(test)]
mod tests;
