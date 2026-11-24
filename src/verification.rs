//! Verify a fixed Boolean acceptance formula with the shipped SMT executor.
//!
//! [`VerificationContract`] admits bounded, quantifier-free [`Formula`] values
//! and at most one pin per variable, so the recorded inputs are consistent.
//! A refutation checks `inputs and not acceptance`. An attributed `unsat`
//! means the formula holds; a `sat` only establishes a violation if the
//! reported model, completed with the recorded pins, falsifies the formula.
//! [`CandidateRun`] can check one additional assignment without replacing
//! the primary result or modifying its formula and inputs.
//!
//! [`VerificationRun`] separates solver attempts, domain verdict, evidence and
//! coverage. Results are solver evidence, not proofs or certificates. A missing
//! backend, invalid contribution or failed dialogue does not decide the condition.
//!
//! [`VerifyBudget`] governs admission before each dialogue. The contract also
//! supplies a per-dialogue solver limit; the run clock does not interrupt a
//! solver already running. Attempts report elapsed wall time, not CPU time.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contracts::{Coverage, CoverageScope, EvidenceClass};
use crate::executors::smt;
use crate::executors::{ExecutionContext, OperationExecutor, SmtExecutor};
use crate::graph::stable_hash;
use crate::{Operation, OperationKind};

const LOGIC: &str = "QF_UF";
const AFFORDANCE: &str = "smt.check";
const MAX_VARIABLES: usize = 32;
const MAX_NODES: usize = 128;
const MAX_DEPTH: usize = 16;
const MAX_NAME_LENGTH: usize = 64;
const DEFAULT_TIME_LIMIT_MS: u64 = 5_000;
const MAX_TIME_LIMIT_MS: u64 = 60_000;
/// One primary dialogue plus at most one candidate re-check.
const DEFAULT_MAX_DIALOGUES: u32 = 2;
const DEFAULT_WALL_CLOCK_MS: u64 = 60_000;
const CANDIDATE_PREFIX: &str = "candidate";
const SOLVER_VARIABLE_PREFIX: &str = "co_var_";

/// Why a term, variable or assignment could not be constructed. This is the whole
/// admission rule. It is an error carried in a `Result`, never a wire payload, so it
/// reports through [`fmt::Display`] rather than serde.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Rejected {
    #[error("variable `{name}`: {detail}")]
    InvalidVariableName { name: String, detail: String },
    /// Also the refusal of a second pin on one variable, which would make the
    /// recorded inputs unsatisfiable and every refutation vacuously `unsat`.
    #[error("variable `{0}` declared twice")]
    DuplicateVariable(String),
    #[error("more than {0} variables")]
    TooManyVariables(usize),
    /// Reaching this requires a constructor, because the term interior is private:
    /// an unbounded term cannot be built at all.
    #[error("nesting exceeds {0}")]
    TooDeep(usize),
    #[error("formula exceeds {0} nodes")]
    TooLarge(usize),
    /// `and`/`or` need at least one operand; use [`Formula::constant`] for a unit.
    #[error("`{0}` needs an operand")]
    EmptyNary(&'static str),
    /// A re-check needs at least one new pin.
    #[error("a candidate needs a new assignment")]
    EmptyCandidate,
    /// A candidate may not introduce a symbol the condition never declared, nor
    /// re-pin a recorded input to force the refutation `unsat`.
    #[error("`{0}` is not declared")]
    UndeclaredVariable(String),
    #[error("`{0}` assigned twice")]
    DuplicateAssignment(String),
    #[error("`{0}` is a recorded input")]
    InputAlreadyRecorded(String),
}

/// One declared Boolean variable.
///
/// No interior and no serde: a name becomes a `Variable` only through [`Variable::new`],
/// which accepts an ASCII letter followed by ASCII letters, digits, `_`, `-`,
/// or `.`. The solver uses a private namespace so backend keywords and named
/// assertions cannot collide with these names.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Variable(String);

impl Variable {
    pub fn new(name: impl Into<String>) -> Result<Self, Rejected> {
        let name = name.into();
        let bad = |detail: &str| {
            Err(Rejected::InvalidVariableName {
                name: name.clone(),
                detail: detail.to_string(),
            })
        };
        if name.is_empty() {
            return bad("empty");
        }
        if name.len() > MAX_NAME_LENGTH {
            return bad("too long");
        }
        if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return bad("must start with an ASCII letter");
        }
        if !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        {
            return bad("uses a non-simple-symbol character");
        }
        Ok(Self(name))
    }

    pub fn name(&self) -> &str {
        &self.0
    }

    fn solver_name(&self) -> String {
        format!("{SOLVER_VARIABLE_PREFIX}{}", self.name())
    }
}

/// One recorded input assumption: a declared variable pinned to a value. Private
/// interior, so an `Input` only exists through [`Input::new`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Input(Variable, bool);

impl Input {
    pub fn new(variable: &Variable, value: bool) -> Self {
        Self(variable.clone(), value)
    }

    pub fn variable(&self) -> &Variable {
        &self.0
    }

    pub fn value(&self) -> bool {
        self.1
    }

    fn render(&self) -> String {
        if self.1 {
            self.0.solver_name()
        } else {
            format!("(not {})", self.0.solver_name())
        }
    }
}

/// A variable's value in a reported assignment.
///
/// Plain output data, deliberately not the private [`Input`] type: an assignment is
/// something a caller reads back, and making it deserializable would let a reply
/// carry a name that never passed validation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Assignment {
    pub variable: String,
    pub value: bool,
}

impl From<&Input> for Assignment {
    fn from(input: &Input) -> Self {
        Self {
            variable: input.0.name().to_string(),
            value: input.1,
        }
    }
}

/// The bounded Boolean term behind [`Formula`]'s opaque exterior.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Term {
    Constant(bool),
    Variable(Variable),
    Not(Box<Term>),
    And(Vec<Term>),
    Or(Vec<Term>),
    Implies(Box<(Term, Term)>),
}

/// An opaque Boolean term. Its interior is private and it has no serde, so the only
/// terms that exist are ones the constructors here built and validated. That is the
/// admission rule: no caller can assemble an empty conjunction, an unbounded spine
/// or a term in a theory this profile does not decide.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Formula(Term);

impl Formula {
    pub fn variable(name: impl Into<String>) -> Result<Self, Rejected> {
        Ok(Self(Term::Variable(Variable::new(name)?)))
    }

    pub const fn constant(value: bool) -> Self {
        Self(Term::Constant(value))
    }

    /// Negation, collapsing a double negation so repeated rewriting cannot grow a
    /// term. Like every other node-adding constructor it validates, so a term already
    /// at the depth limit cannot become one level deeper. It returns a `Result`, which
    /// is why this is not `std::ops::Not`.
    pub fn negated(self) -> Result<Self, Rejected> {
        let term = match self.0 {
            Term::Not(inner) => Self(*inner),
            other => Self(Term::Not(Box::new(other))),
        };
        term.checked()?;
        Ok(term)
    }

    pub fn and(operands: impl IntoIterator<Item = Formula>) -> Result<Self, Rejected> {
        Self::nary("and", operands)
    }

    pub fn or(operands: impl IntoIterator<Item = Formula>) -> Result<Self, Rejected> {
        Self::nary("or", operands)
    }

    pub fn implies(self, then: Formula) -> Result<Self, Rejected> {
        let term = Self(Term::Implies(Box::new((self.0, then.0))));
        term.checked()?;
        Ok(term)
    }

    fn nary(
        operator: &'static str,
        operands: impl IntoIterator<Item = Formula>,
    ) -> Result<Self, Rejected> {
        let terms: Vec<Term> = operands
            .into_iter()
            .take(MAX_NODES + 1)
            .map(|operand| operand.0)
            .collect();
        match terms.as_slice() {
            [] => return Err(Rejected::EmptyNary(operator)),
            [single] => return Ok(Self(single.clone())),
            _ => {}
        }
        let term = Self(if operator == "and" {
            Term::And(terms)
        } else {
            Term::Or(terms)
        });
        term.checked()?;
        Ok(term)
    }

    /// Validate bounds. Every child was validated by its own constructor, so this
    /// walks at most one node deeper than the bound it enforces, and the traversal
    /// cannot be unbounded because only these constructors build a term.
    fn checked(&self) -> Result<(), Rejected> {
        if self.0.nodes() > MAX_NODES {
            return Err(Rejected::TooLarge(MAX_NODES));
        }
        if self.0.depth() > MAX_DEPTH {
            return Err(Rejected::TooDeep(MAX_DEPTH));
        }
        Ok(())
    }

    pub fn variables(&self, into: &mut BTreeSet<Variable>) {
        self.0.variables(into)
    }

    /// Render as an SMT-LIB term. Total over every constructible term, and its
    /// recursion is bounded by [`MAX_DEPTH`] because only the constructors can build
    /// a term.
    fn render(&self) -> String {
        self.0.render()
    }

    /// Evaluate under `lookup`, which returns `None` for a variable it cannot bind.
    /// `Some(false)` from a candidate assignment is a genuine falsification whatever
    /// the unbound variables hold.
    fn evaluate(&self, lookup: &dyn Fn(&str) -> Option<bool>) -> Option<bool> {
        self.0.evaluate(lookup)
    }
}

impl Term {
    fn nodes(&self) -> usize {
        match self {
            Self::Constant(_) | Self::Variable(_) => 1,
            Self::Not(inner) => inner.nodes() + 1,
            Self::And(operands) | Self::Or(operands) => {
                operands.iter().map(Self::nodes).sum::<usize>() + 1
            }
            Self::Implies(pair) => pair.0.nodes() + pair.1.nodes() + 1,
        }
    }

    /// Every arm counts its own level, so no spine grows past the bound unrefused.
    fn depth(&self) -> usize {
        match self {
            Self::Constant(_) | Self::Variable(_) => 1,
            Self::Not(inner) => inner.depth() + 1,
            Self::And(operands) | Self::Or(operands) => {
                operands.iter().map(Self::depth).max().unwrap_or(0) + 1
            }
            Self::Implies(pair) => pair.0.depth().max(pair.1.depth()) + 1,
        }
    }

    fn variables(&self, into: &mut BTreeSet<Variable>) {
        match self {
            Self::Constant(_) => {}
            Self::Variable(variable) => {
                into.insert(variable.clone());
            }
            Self::Not(inner) => inner.variables(into),
            Self::And(operands) | Self::Or(operands) => {
                for operand in operands {
                    operand.variables(into);
                }
            }
            Self::Implies(pair) => {
                pair.0.variables(into);
                pair.1.variables(into);
            }
        }
    }

    fn render(&self) -> String {
        match self {
            Self::Constant(value) => value.to_string(),
            Self::Variable(variable) => variable.solver_name(),
            Self::Not(inner) => format!("(not {})", inner.render()),
            Self::And(operands) => format!("(and {})", join(operands)),
            Self::Or(operands) => format!("(or {})", join(operands)),
            Self::Implies(pair) => format!("(=> {} {})", pair.0.render(), pair.1.render()),
        }
    }

    fn evaluate(&self, lookup: &dyn Fn(&str) -> Option<bool>) -> Option<bool> {
        match self {
            Self::Constant(value) => Some(*value),
            Self::Variable(variable) => lookup(variable.name()),
            Self::Not(inner) => inner.evaluate(lookup).map(|value| !value),
            Self::And(operands) => decided_by(operands, lookup, false),
            Self::Or(operands) => decided_by(operands, lookup, true),
            Self::Implies(pair) => implication(pair.0.evaluate(lookup), pair.1.evaluate(lookup)),
        }
    }
}

/// Three-valued `and` (`dominant` false) or `or` (`dominant` true), so a partial
/// model still decides what it fixes: one operand reading `dominant` settles the
/// term however the rest read, and propagating the unknown instead would discard
/// a checkable counterexample. Otherwise the term is `!dominant` only when every
/// operand was known.
fn decided_by(
    operands: &[Term],
    lookup: &dyn Fn(&str) -> Option<bool>,
    dominant: bool,
) -> Option<bool> {
    let mut unknown = false;
    for operand in operands {
        match operand.evaluate(lookup) {
            Some(value) if value == dominant => return Some(dominant),
            Some(_) => {}
            None => unknown = true,
        }
    }
    (!unknown).then_some(!dominant)
}

/// Three-valued `=>`: a false premise or a true conclusion settles it.
fn implication(premise: Option<bool>, conclusion: Option<bool>) -> Option<bool> {
    match (premise, conclusion) {
        (Some(false), _) | (_, Some(true)) => Some(true),
        (Some(true), Some(false)) => Some(false),
        _ => None,
    }
}

fn join(operands: &[Term]) -> String {
    operands
        .iter()
        .map(Term::render)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The domain outcome of one question.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "verdict")]
pub enum Verdict {
    /// The acceptance formula follows under the submitted pins. `support` names
    /// recorded inputs in the unsatisfiable core; `candidate_support` names proposed
    /// assignments in the core of a candidate check.
    Holds {
        support: Vec<Assignment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidate_support: Vec<Assignment>,
        evidence: Evidence,
    },
    /// The recorded inputs admit a valuation that falsifies the acceptance formula.
    /// The assignment is the engine's own model, checked here against the fixed
    /// formula and inputs before it is reported.
    Violated {
        counterexample: Counterexample,
        evidence: Evidence,
    },
    /// No conclusion about the condition. Every non-domain status lands here.
    Unresolved { reason: Unresolved },
}

/// Why a run reached no conclusion. Kept distinct because a timeout, an unavailable
/// solver, a malformed problem and a false predicate are four different facts a
/// repair loop must not conflate (CO-VER-01).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum Unresolved {
    /// The solver was given the problem and reported a resource limit.
    Timeout { evidence: Evidence },
    /// The solver answered `unknown` for a non-resource-limit reason.
    Unknown {
        detail: String,
        evidence: Option<Evidence>,
    },
    /// A host reported the dialogue cancelled. This controller does not cancel a
    /// running solver; see the module documentation.
    Cancelled { detail: String },
    /// The solver parsed the problem and rejected it.
    Invalid { detail: String },
    /// The invocation produced no answer at all: spawn, pipe, protocol or exit.
    Fault { detail: String },
    /// The reply did not identify the problem it answers, so it attributes to nothing
    /// and establishes no outcome.
    Correlation { detail: String },
    /// The solver answered `sat`, but its assignment agrees with the recorded inputs
    /// and does not falsify the acceptance formula, so no counterexample can be
    /// reported without inventing one. Carries no witness.
    Unwitnessed { detail: String, evidence: Evidence },
    /// Budget or clock stopped the run before a dialogue started. No engine answer is
    /// implied.
    NotAttempted { detail: String },
    /// No probed solver serves the selected backend and limits. Declined before
    /// expenditure, so the condition was never evaluated.
    Unavailable { backend: String, detail: String },
}

/// The checked artifact an answer is attributable to, and the handles a later
/// explanation can be checked against (CO-VER-05). Built once per dialogue from the
/// engine's own receipt, so an attempt and its verdict name the same artifact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Evidence {
    pub affordance: String,
    /// The logic the answer is valid for.
    pub logic: String,
    pub backend: String,
    pub backend_version: String,
    /// Hash of the script as the engine's own preparer computed it.
    pub problem_hash: String,
    /// Hash of the sealed execution receipt for this dialogue.
    pub receipt_hash: String,
    /// Dialogue bounds the problem was actually compiled under, from the backend
    /// configuration that ran it.
    pub time_limit_ms: u64,
}

/// A valuation the engine's own model produced, checked against the condition.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Counterexample {
    pub assignment: Vec<Assignment>,
    pub scope: WitnessScope,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "scope")]
pub enum WitnessScope {
    /// Every declared variable is bound, so this is one complete valuation.
    Total,
    /// The model left these declared variables unbound. The falsification holds for
    /// some value of each; saying so beats pretending otherwise.
    PartiallyFree { unbound: Vec<String> },
}

/// Raw engine outcome per dialogue: the invocation-lifecycle axis.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineStatus {
    Sat,
    Unsat,
    Timeout,
    Unknown,
    Cancelled,
    /// The solver answered, but rejected the problem.
    Invalid,
    /// The invocation produced no answer (spawn, pipe, protocol, unexpected exit).
    Fault,
}

/// One spent dialogue, and the artifact it is attributable to.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Attempt {
    /// Zero for the primary dialogue, one for a candidate re-check.
    pub index: u32,
    pub status: EngineStatus,
    pub evidence: Evidence,
    /// Wall time this module spent in the dialogue, measured here. No solver CPU
    /// cost is recorded: the executor's figure is a synthetic work estimate.
    pub elapsed_ms: u64,
    pub detail: Option<String>,
}

/// An immutable acceptance condition: one formula, read under recorded inputs.
/// There is no text constructor and no interior to edit; a condition cannot express
/// a theory outside this profile, and a caller cannot weaken one by editing a string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationContract {
    acceptance: Formula,
    inputs: Vec<Input>,
    /// Exactly the variables the acceptance formula and inputs mention, sorted.
    declared: Vec<Variable>,
    backend: Option<String>,
    time_limit_ms: u64,
}

impl VerificationContract {
    pub fn new(
        acceptance: Formula,
        inputs: impl IntoIterator<Item = Input>,
    ) -> Result<Self, Rejected> {
        let mut inputs: Vec<Input> = inputs.into_iter().take(MAX_VARIABLES + 1).collect();
        if inputs.len() > MAX_VARIABLES {
            return Err(Rejected::TooManyVariables(MAX_VARIABLES));
        }
        let mut pinned = BTreeSet::new();
        for input in &inputs {
            if !pinned.insert(input.0.clone()) {
                return Err(Rejected::DuplicateVariable(input.0.name().to_string()));
            }
        }
        inputs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut declared = BTreeSet::new();
        acceptance.variables(&mut declared);
        for input in &inputs {
            declared.insert(input.0.clone());
        }
        if declared.len() > MAX_VARIABLES {
            return Err(Rejected::TooManyVariables(MAX_VARIABLES));
        }
        Ok(Self {
            acceptance,
            inputs,
            declared: declared.into_iter().collect(),
            backend: None,
            time_limit_ms: DEFAULT_TIME_LIMIT_MS,
        })
    }

    /// Request a backend id. A controller that does not hold it reports it unavailable.
    #[must_use]
    pub fn with_backend(mut self, backend: &str) -> Self {
        self.backend = Some(backend.to_string());
        self
    }

    /// Set the solver dialogue limit, clamped to 1–60,000 ms. The solver
    /// version probe has a separate timeout.
    #[must_use]
    pub fn with_time_limit_ms(mut self, time_limit_ms: u64) -> Self {
        self.time_limit_ms = time_limit_ms.clamp(1, MAX_TIME_LIMIT_MS);
        self
    }

    pub fn acceptance(&self) -> &Formula {
        &self.acceptance
    }

    pub fn inputs(&self) -> &[Input] {
        &self.inputs
    }

    /// Every variable the condition can be read against. A counterexample is total
    /// exactly when the model binds all of these.
    pub fn declared(&self) -> &[Variable] {
        &self.declared
    }

    pub fn backend(&self) -> Option<&str> {
        self.backend.as_deref()
    }

    pub fn time_limit_ms(&self) -> u64 {
        self.time_limit_ms
    }

    /// Identity of the acceptance condition. Excludes the backend and the dialogue
    /// limit: which binary checks a condition, and how long it may take, are not part
    /// of what it requires. Two contracts with equal hashes carry the same condition
    /// whatever their shape, which is how a caller detects that a "repair" restated
    /// the same question (CO-VER-03).
    pub fn condition_hash(&self) -> String {
        stable_hash(Value::Array(vec![
            Value::String(LOGIC.to_string()),
            Value::String(self.acceptance.render()),
            Value::Array(
                self.inputs
                    .iter()
                    .map(|input| {
                        Value::Array(vec![
                            Value::String(input.0.name().to_string()),
                            Value::Bool(input.1),
                        ])
                    })
                    .collect(),
            ),
        ]))
    }

    /// Author one host-proposed assignment **against this condition**. The returned
    /// candidate carries this condition's hash, so it cannot be replayed against a
    /// different contract: an assignment built on one condition and used on another
    /// could pin a variable the other never recorded and manufacture `unsat`.
    pub fn candidate(
        &self,
        assignments: impl IntoIterator<Item = Input>,
    ) -> Result<Candidate, Rejected> {
        let mut assignments: Vec<Input> = assignments.into_iter().take(MAX_VARIABLES + 1).collect();
        if assignments.is_empty() {
            return Err(Rejected::EmptyCandidate);
        }
        if assignments.len() > MAX_VARIABLES {
            return Err(Rejected::TooManyVariables(MAX_VARIABLES));
        }
        let mut seen = BTreeSet::new();
        for assignment in &assignments {
            if !self.declared.contains(assignment.variable()) {
                return Err(Rejected::UndeclaredVariable(
                    assignment.0.name().to_string(),
                ));
            }
            if !seen.insert(assignment.0.clone()) {
                return Err(Rejected::DuplicateAssignment(
                    assignment.0.name().to_string(),
                ));
            }
            if self
                .inputs
                .iter()
                .any(|input| input.0 == *assignment.variable())
            {
                return Err(Rejected::InputAlreadyRecorded(
                    assignment.0.name().to_string(),
                ));
            }
        }
        assignments.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(Candidate {
            condition_hash: self.condition_hash(),
            assignments,
        })
    }
}

/// One host-proposed assignment, bound to the condition that authorized it: an added
/// constraint on the same question, never a rewrite of the condition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    condition_hash: String,
    assignments: Vec<Input>,
}

impl Candidate {
    /// The condition this candidate was authorized against.
    pub fn condition_hash(&self) -> &str {
        &self.condition_hash
    }
}

/// A compiled dialogue: the payload to send, and the hash that attributes a reply.
struct Problem {
    input: Value,
    hash: String,
    /// Assertion id for each constraint the problem asserts besides the negated
    /// acceptance formula.
    support_ids: BTreeMap<String, Input>,
}

impl Problem {
    fn input(&self) -> &Value {
        &self.input
    }

    /// Hash of that payload, as the engine's own preparer computed it. An engine must
    /// echo this for its reply to attribute to anything.
    fn hash(&self) -> &str {
        &self.hash
    }
}

/// Compile one question. The candidate variant asserts the same negated acceptance
/// formula under the same recorded inputs plus the host assignment; the condition
/// itself is untouched in both. Infallible: see the module documentation.
fn compile(contract: &VerificationContract, candidate: Option<&Candidate>) -> Problem {
    let mut commands = vec![format!("(set-logic {LOGIC})")];
    for variable in contract.declared() {
        commands.push(format!("(declare-const {} Bool)", variable.solver_name()));
    }
    let mut support_ids = BTreeMap::new();
    for (index, input) in contract.inputs().iter().enumerate() {
        let id = format!("input{index}");
        commands.push(format!("(assert (! {} :named {id}))", input.render()));
        support_ids.insert(id, input.clone());
    }
    if let Some(candidate) = candidate {
        for (index, assignment) in candidate.assignments.iter().enumerate() {
            let id = format!("{CANDIDATE_PREFIX}{index}");
            commands.push(format!("(assert (! {} :named {id}))", assignment.render()));
            support_ids.insert(id, assignment.clone());
        }
    }
    commands.push(format!(
        "(assert (! (not {}) :named refute))",
        contract.acceptance().render()
    ));
    let prepared = smt::prepare_script(&commands.join("\n"))
        .expect("typed terms render only to commands the engine's preparer allows");
    Problem {
        input: serde_json::json!({ "script": prepared.body() }),
        hash: prepared.formula_hash().to_string(),
        support_ids,
    }
}

/// One engine answer, before the controller decides what it may mean.
#[derive(Clone, Debug, PartialEq)]
struct EngineReply {
    status: EngineStatus,
    /// The problem hash the engine computed. Must equal the hash the controller
    /// handed out, or the reply attributes to nothing.
    problem_hash: String,
    /// Assertion ids the engine named in its unsat core.
    core: Vec<String>,
    /// Literal Boolean bindings the engine's model produced, keyed by symbol.
    bindings: BTreeMap<String, bool>,
    backend: String,
    backend_version: String,
    receipt_hash: String,
    time_limit_ms: u64,
    elapsed_ms: u64,
    detail: Option<String>,
}

/// The seam a dialogue runs against. Private on purpose: an answer is only
/// trustworthy if this module built the problem and the reply, so a host supplies a
/// backend selection, not an engine.
trait VerificationEngine: Send + Sync {
    /// Whether a probed solver serves the contract's backend and limit selection.
    /// Checked before anything is compiled or spent.
    fn provides(&self, contract: &VerificationContract) -> Option<String>;

    /// Run exactly one bounded dialogue, reporting the settings it ran under.
    fn solve(&self, problem: &Problem, contract: &VerificationContract) -> EngineReply;
}

/// The shipped engine: the existing exact SMT executor, unchanged.
struct SmtEngine {
    /// Backend id this engine holds. One engine serves exactly one backend, because
    /// every dialogue it runs reports that backend; selecting another is declined
    /// rather than quietly answered here.
    config: smt::SmtBackendConfig,
}

impl SmtEngine {
    fn discover(backend: Option<&str>) -> Option<Self> {
        let config = match backend {
            Some(name) => smt::discover_backend_named(name, DEFAULT_TIME_LIMIT_MS, 0),
            None => smt::discover_backend(DEFAULT_TIME_LIMIT_MS, 0),
        }?;
        config.backend_id()?;
        Some(Self { config })
    }
}

impl VerificationEngine for SmtEngine {
    fn provides(&self, contract: &VerificationContract) -> Option<String> {
        // `time_limit_ms` needs no check here: it selects the configuration the
        // dialogue actually runs under, so it is honoured rather than stored.
        let backend = self
            .config
            .backend_id()
            .expect("discovery requires a known backend");
        match contract.backend() {
            Some(wanted) if wanted != backend => {
                Some(format!("this engine holds {backend}, not {wanted}"))
            }
            _ => None,
        }
    }

    fn solve(&self, problem: &Problem, contract: &VerificationContract) -> EngineReply {
        let mut config = self.config.clone();
        config.time_limit_ms = contract.time_limit_ms();
        let mut operation = Operation::new("verification.check", OperationKind::ConstraintCheck);
        operation.input_key = problem.input().clone();
        let started = Instant::now();
        let configured_limit = config.time_limit_ms;
        let receipt = SmtExecutor::new(config).execute(&operation, &ExecutionContext::default());
        let output = &receipt.output;
        let text = |field: &str| {
            output
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        EngineReply {
            status: engine_status(output),
            problem_hash: text("formula_hash").to_string(),
            core: core_ids(output),
            bindings: literal_bindings(output.get("model")),
            backend: text("backend").to_string(),
            backend_version: text("backend_version").to_string(),
            receipt_hash: receipt.receipt_hash.clone(),
            time_limit_ms: output
                .pointer("/limits/time_limit_ms")
                .and_then(Value::as_u64)
                .unwrap_or(configured_limit),
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: output
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string),
        }
    }
}

/// The engine status a receipt's `status` names. `invalid` splits by whether a
/// solver answered at all: a process fault before the solver starts has no
/// backend version.
fn engine_status(output: &Value) -> EngineStatus {
    let unanswered = output
        .get("backend_version")
        .is_none_or(|value| value.is_null());
    match output.get("status").and_then(Value::as_str) {
        Some("sat") => EngineStatus::Sat,
        Some("unsat") => EngineStatus::Unsat,
        Some("timeout") => EngineStatus::Timeout,
        Some("unknown") => EngineStatus::Unknown,
        Some("cancelled") => EngineStatus::Cancelled,
        Some("invalid") if unanswered => EngineStatus::Fault,
        Some("invalid") => EngineStatus::Invalid,
        _ => EngineStatus::Fault,
    }
}

/// Assertion ids of the receipt's unsat core, if it carries one.
fn core_ids(output: &Value) -> Vec<String> {
    output
        .get("core")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Read only literal Boolean bindings of the engine's model.
///
/// The model JSON is `{"smtlib": .., "bindings": {..}}`, and the map also carries
/// this module's own assertion symbols. Keep only nullary Boolean literals in
/// the variable namespace and restore their caller-facing names.
fn literal_bindings(model: Option<&Value>) -> BTreeMap<String, bool> {
    let mut literals = BTreeMap::new();
    let Some(entries) = model
        .and_then(|model| model.get("bindings"))
        .and_then(Value::as_object)
    else {
        return literals;
    };
    for (symbol, entry) in entries {
        let Some(variable) = symbol.strip_prefix(SOLVER_VARIABLE_PREFIX) else {
            continue;
        };
        let nullary = entry
            .get("arguments")
            .and_then(Value::as_array)
            .is_some_and(|arguments| arguments.is_empty());
        if nullary && entry.get("sort").and_then(Value::as_str) == Some("Bool") {
            if let Some(value) = entry.get("value").and_then(Value::as_bool) {
                literals.insert(variable.to_owned(), value);
            }
        }
    }
    literals
}

fn evidence(reply: &EngineReply) -> Evidence {
    Evidence {
        affordance: AFFORDANCE.to_string(),
        logic: LOGIC.to_string(),
        backend: reply.backend.clone(),
        backend_version: reply.backend_version.clone(),
        problem_hash: reply.problem_hash.clone(),
        receipt_hash: reply.receipt_hash.clone(),
        time_limit_ms: reply.time_limit_ms,
    }
}

/// Turn one reply into a domain outcome, or into the reason it is not one.
///
/// The soundness-critical function, and free of engine trust. `Unsat` is the only arm
/// that produces `Holds`; `Sat` produces `Violated` only after its assignment is
/// evaluated here against the fixed formula and inputs. No wildcard, so a status
/// added to [`EngineStatus`] later fails to compile.
fn interpret(contract: &VerificationContract, problem: &Problem, reply: &EngineReply) -> Verdict {
    // Attribution first: a reply carrying a stale hash is a correlation failure, not
    // a hold, whichever status it claims.
    if reply.problem_hash != problem.hash() {
        return uncorrelated(problem, reply);
    }
    let evidence = evidence(reply);
    match reply.status {
        EngineStatus::Unsat => {
            let (support, candidate_support) = support(problem, &reply.core);
            Verdict::Holds {
                support,
                candidate_support,
                evidence,
            }
        }
        EngineStatus::Sat => checked_sat(contract, problem, reply, evidence),
        EngineStatus::Timeout => Verdict::Unresolved {
            reason: Unresolved::Timeout { evidence },
        },
        EngineStatus::Unknown => Verdict::Unresolved {
            reason: Unresolved::Unknown {
                detail: detail(reply),
                evidence: Some(evidence),
            },
        },
        EngineStatus::Cancelled => Verdict::Unresolved {
            reason: Unresolved::Cancelled {
                detail: detail(reply),
            },
        },
        EngineStatus::Invalid => Verdict::Unresolved {
            reason: Unresolved::Invalid {
                detail: detail(reply),
            },
        },
        EngineStatus::Fault => Verdict::Unresolved {
            reason: Unresolved::Fault {
                detail: detail(reply),
            },
        },
    }
}

/// A reply carrying another problem's hash, named as the correlation failure it is.
fn uncorrelated(problem: &Problem, reply: &EngineReply) -> Verdict {
    let named = if reply.problem_hash.is_empty() {
        "(none)"
    } else {
        &reply.problem_hash
    };
    Verdict::Unresolved {
        reason: Unresolved::Correlation {
            detail: format!(
                "reply named problem {named} for the problem sent as {}",
                problem.hash()
            ),
        },
    }
}

/// A `sat` reply violates only with a witness checked here; otherwise it is
/// unwitnessed.
fn checked_sat(
    contract: &VerificationContract,
    problem: &Problem,
    reply: &EngineReply,
    evidence: Evidence,
) -> Verdict {
    match witness(contract, problem, reply) {
        Some(counterexample) => Verdict::Violated {
            counterexample,
            evidence,
        },
        None => Verdict::Unresolved {
            reason: Unresolved::Unwitnessed {
                detail: "the model's assignment does not falsify the acceptance \
                 formula under the recorded inputs"
                    .to_string(),
                evidence,
            },
        },
    }
}

/// Accept a `sat` model as a counterexample only when it can be checked: it must
/// agree with every recorded input and falsify the acceptance formula. A model that
/// contradicts a pin, satisfies the formula, or leaves it undetermined is no witness,
/// and reporting one would be an unwitnessed claim about the condition.
fn witness(
    contract: &VerificationContract,
    problem: &Problem,
    reply: &EngineReply,
) -> Option<Counterexample> {
    let mut bindings = reply.bindings.clone();
    for input in problem.support_ids.values() {
        if bindings
            .insert(input.variable().name().to_owned(), input.value())
            .is_some_and(|reported| reported != input.value())
        {
            return None;
        }
    }
    let lookup = |name: &str| bindings.get(name).copied();
    if contract.acceptance().evaluate(&lookup) != Some(false) {
        return None;
    }
    let assignment: Vec<Assignment> = contract
        .declared()
        .iter()
        .filter_map(|variable| {
            lookup(variable.name()).map(|value| Assignment {
                variable: variable.name().to_string(),
                value,
            })
        })
        .collect();
    let unbound: Vec<String> = contract
        .declared()
        .iter()
        .filter(|variable| lookup(variable.name()).is_none())
        .map(|variable| variable.name().to_string())
        .collect();
    Some(Counterexample {
        assignment,
        scope: if unbound.is_empty() {
            WitnessScope::Total
        } else {
            WitnessScope::PartiallyFree { unbound }
        },
    })
}

fn detail(reply: &EngineReply) -> String {
    reply.detail.clone().unwrap_or_default()
}

/// The recorded constraints the engine's own core named, in core order. An id the
/// problem never defined is dropped rather than guessed.
fn support(problem: &Problem, core: &[String]) -> (Vec<Assignment>, Vec<Assignment>) {
    let mut recorded = Vec::new();
    let mut proposed = Vec::new();
    for id in core {
        if let Some(input) = problem.support_ids.get(id) {
            let assignments = if id.starts_with(CANDIDATE_PREFIX) {
                &mut proposed
            } else {
                &mut recorded
            };
            assignments.push(Assignment::from(input));
        }
    }
    (recorded, proposed)
}

/// Why a budget refused one more dialogue. Small on purpose: it is the `Err` side of
/// an internal check, and becomes a [`Unresolved::NotAttempted`] carrying no engine
/// answer at all.
enum Refused {
    Dialogues(u32),
    WallClock(u64),
}

impl From<Refused> for Unresolved {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Dialogues(limit) => Self::NotAttempted {
                detail: format!("dialogue budget of {limit} exhausted"),
            },
            Refused::WallClock(limit) => Self::NotAttempted {
                detail: format!("wall-clock budget of {limit} ms exhausted"),
            },
        }
    }
}

/// Shared, monotonic accounting for one run.
///
/// Cloning shares the ledger, so a delegated call cannot buy itself a fresh allowance
/// (CO-VER-04). Bounds are consulted *before* a dialogue starts; see the module
/// documentation for why the clock cannot interrupt a running solver.
#[derive(Clone)]
pub struct VerifyBudget {
    max_dialogues: u32,
    wall_clock_ms: u64,
    ledger: Arc<Mutex<(u32, Option<Instant>)>>,
}

impl VerifyBudget {
    /// `max_dialogues` caps every dialogue a run starts, primary or candidate.
    pub fn new(max_dialogues: u32, wall_clock_ms: u64) -> Self {
        Self {
            max_dialogues,
            wall_clock_ms,
            ledger: Arc::new(Mutex::new((0, None))),
        }
    }

    /// Reserve one dialogue under the same lock hold as the increment, so a shared
    /// ledger cannot be pushed past its cap by a delegated call. The clock starts
    /// here, so a zero budget refuses the first dialogue rather than permitting it.
    fn charge(&self) -> Result<(), Refused> {
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if ledger.0 >= self.max_dialogues {
            return Err(Refused::Dialogues(self.max_dialogues));
        }
        let now = Instant::now();
        let deadline = (*ledger.1.get_or_insert(now))
            .checked_add(Duration::from_millis(self.wall_clock_ms))
            .unwrap_or(now);
        if now >= deadline {
            return Err(Refused::WallClock(self.wall_clock_ms));
        }
        ledger.0 += 1;
        Ok(())
    }
}

impl Default for VerifyBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_DIALOGUES, DEFAULT_WALL_CLOCK_MS)
    }
}

impl fmt::Debug for VerifyBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyBudget")
            .field("max_dialogues", &self.max_dialogues)
            .field("wall_clock_ms", &self.wall_clock_ms)
            .finish()
    }
}

/// Whether the run decided the contract's condition. One condition means one unit of
/// coverage, so a decided run is `Full` and anything else is `Unknown`.
///
/// Derived from the verdict, not the raw engine status: a reply that reached `sat` or
/// `unsat` but failed attribution or witness checking decides nothing, and counting it
/// as coverage would let a run claim it evaluated a condition it drew no conclusion
/// from.
fn coverage(verdict: &Verdict, contract: &VerificationContract) -> Coverage {
    let decided = matches!(verdict, Verdict::Holds { .. } | Verdict::Violated { .. });
    Coverage {
        scope: if decided {
            CoverageScope::Full
        } else {
            CoverageScope::Unknown
        },
        evaluated: u64::from(decided),
        total: Some(1),
        omissions: if decided {
            Vec::new()
        } else {
            contract
                .declared()
                .iter()
                .map(|variable| variable.name().to_string())
                .collect()
        },
    }
}

/// The result of one bounded verification.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct VerificationRun {
    pub condition_hash: String,
    pub verdict: Verdict,
    pub attempts: Vec<Attempt>,
    /// Whether this run decided the condition.
    pub coverage: Coverage,
}

impl VerificationRun {
    /// The evidence class the conclusion rests on, so a consumer can tell exact solver
    /// output from a non-answer (CO-VER-05).
    pub fn evidence_class(&self) -> EvidenceClass {
        match &self.verdict {
            Verdict::Holds { .. } | Verdict::Violated { .. } => EvidenceClass::SolverResult,
            Verdict::Unresolved { .. } => EvidenceClass::Unresolved,
        }
    }
}

/// The result of one primary question plus at most one candidate re-check. Reported as
/// a pair on purpose: a candidate that holds does not make the condition as written
/// hold, so only `primary` says what was actually accepted (CO-VER-03).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CandidateRun {
    pub primary: VerificationRun,
    pub candidate: VerificationRun,
}

impl CandidateRun {
    /// True only when the condition holds as written, ignoring the candidate.
    pub fn holds_as_written(&self) -> bool {
        matches!(self.primary.verdict, Verdict::Holds { .. })
    }
}

/// The controller: one immutable condition, one budget, one attributable answer. It
/// owns the shipped exact engine, so a caller selects a backend and limits but cannot
/// supply answers.
pub struct VerificationController {
    engine: Arc<dyn VerificationEngine>,
}

impl VerificationController {
    /// Discover the host's exact solver. `None` means no probed backend exists, so no
    /// controller can be built: a host fact, never a verdict.
    pub fn discover() -> Option<Self> {
        Self::discover_for(None)
    }

    /// Discover one installed backend by id (`z3` or `cvc5`), without fallback.
    pub fn discover_named(backend: &str) -> Option<Self> {
        Self::discover_for(Some(backend))
    }

    fn discover_for(backend: Option<&str>) -> Option<Self> {
        SmtEngine::discover(backend).map(|engine| Self {
            engine: Arc::new(engine),
        })
    }

    /// Build a controller over a scripted engine. Test-only: the engine seam is
    /// crate-private, so a production caller cannot supply answers, only a backend
    /// and limit selection.
    #[cfg(test)]
    fn test_engine(engine: Arc<dyn VerificationEngine>) -> Self {
        Self { engine }
    }

    /// Ask the condition as written. One dialogue.
    pub fn verify(
        &self,
        contract: &VerificationContract,
        budget: &VerifyBudget,
    ) -> VerificationRun {
        let (verdict, attempts) = self.ask(contract, None, 0, budget);
        VerificationRun {
            condition_hash: contract.condition_hash(),
            coverage: coverage(&verdict, contract),
            verdict,
            attempts,
        }
    }

    /// Ask the condition twice: as written, then under one host-proposed assignment.
    /// The contract is never modified, the candidate must have been authorized against
    /// it, and the candidate result never replaces the primary verdict.
    pub fn verify_with_candidate(
        &self,
        contract: &VerificationContract,
        candidate: &Candidate,
        budget: &VerifyBudget,
    ) -> CandidateRun {
        let primary = self.verify(contract, budget);
        // A candidate carried from another condition could pin a variable this one
        // never recorded and so force the refutation `unsat`: decline it rather than
        // spend a dialogue that would answer a different question.
        if candidate.condition_hash != contract.condition_hash() {
            let reason = Unresolved::Correlation {
                detail: format!(
                    "candidate was authorized against {}, not {}",
                    candidate.condition_hash,
                    contract.condition_hash()
                ),
            };
            return CandidateRun {
                candidate: VerificationRun {
                    condition_hash: contract.condition_hash(),
                    coverage: coverage(
                        &Verdict::Unresolved {
                            reason: reason.clone(),
                        },
                        contract,
                    ),
                    verdict: Verdict::Unresolved { reason },
                    attempts: Vec::new(),
                },
                primary,
            };
        }
        let (verdict, attempts) = self.ask(contract, Some(candidate), 1, budget);
        CandidateRun {
            candidate: VerificationRun {
                condition_hash: contract.condition_hash(),
                coverage: coverage(&verdict, contract),
                verdict,
                attempts,
            },
            primary,
        }
    }

    /// Compile and spend one dialogue, or explain why none was spent. A refusal
    /// contributes no attempt, so a run never reports a dialogue it did not have.
    fn ask(
        &self,
        contract: &VerificationContract,
        candidate: Option<&Candidate>,
        index: u32,
        budget: &VerifyBudget,
    ) -> (Verdict, Vec<Attempt>) {
        let unresolved = |reason: Unresolved| {
            (
                Verdict::Unresolved {
                    reason: reason.clone(),
                },
                Vec::new(),
            )
        };
        if let Some(detail) = self.engine.provides(contract) {
            return unresolved(Unresolved::Unavailable {
                backend: contract
                    .backend()
                    .unwrap_or("discovered-default")
                    .to_string(),
                detail,
            });
        }
        if let Err(refused) = budget.charge() {
            return unresolved(refused.into());
        }
        let problem = compile(contract, candidate);
        let reply = self.engine.solve(&problem, contract);
        let attempt = Attempt {
            index,
            status: reply.status,
            evidence: evidence(&reply),
            elapsed_ms: reply.elapsed_ms,
            detail: reply.detail.clone(),
        };
        (interpret(contract, &problem, &reply), vec![attempt])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A scripted dialogue partner. The engine seam is module-private, so it exists
    /// only to exercise the controller's rules against answers it cannot vouch for:
    /// a reply is whatever this says, and the controller must still attribute it.
    struct Fixture {
        replies: Mutex<Vec<EngineReply>>,
        serves: Option<&'static str>,
        dialogues: AtomicUsize,
    }

    impl Fixture {
        fn new(replies: Vec<EngineReply>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies),
                serves: None,
                dialogues: AtomicUsize::new(0),
            })
        }

        fn serving(replies: Vec<EngineReply>, serves: &'static str) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies),
                serves: Some(serves),
                dialogues: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.dialogues.load(Ordering::SeqCst)
        }
    }

    impl VerificationEngine for Fixture {
        fn provides(&self, contract: &VerificationContract) -> Option<String> {
            // `serves` is the one backend id this engine holds; `None` means it
            // stands for the host's discovered default, which is no named id. So a
            // selection matches only when it names exactly what this engine holds.
            if contract.backend() == self.serves {
                None
            } else {
                Some("this fixture holds a different backend".to_string())
            }
        }

        fn solve(&self, problem: &Problem, contract: &VerificationContract) -> EngineReply {
            self.dialogues.fetch_add(1, Ordering::SeqCst);
            let mut replies = self
                .replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(!replies.is_empty(), "engine asked with no reply scripted");
            let mut reply = if replies.len() == 1 {
                replies[0].clone()
            } else {
                replies.remove(0)
            };
            if reply.problem_hash.is_empty() {
                reply.problem_hash = problem.hash().to_string();
            }
            if reply.time_limit_ms == 0 {
                reply.time_limit_ms = contract.time_limit_ms();
            }
            reply
        }
    }

    fn reply(status: EngineStatus) -> EngineReply {
        EngineReply {
            status,
            problem_hash: String::new(),
            core: Vec::new(),
            bindings: BTreeMap::new(),
            backend: "fixture".to_string(),
            backend_version: "1.0".to_string(),
            receipt_hash: "sha256:fixture".to_string(),
            time_limit_ms: 0,
            elapsed_ms: 1,
            detail: None,
        }
    }

    fn with(mut reply: EngineReply, core: &[&str], bindings: &[(&str, bool)]) -> EngineReply {
        reply.core = core.iter().map(|id| id.to_string()).collect();
        reply.bindings = bindings
            .iter()
            .map(|(name, value)| ((*name).to_string(), *value))
            .collect();
        reply
    }

    fn detailed(mut reply: EngineReply, detail: &str) -> EngineReply {
        reply.detail = Some(detail.to_string());
        reply
    }

    fn var(name: &str) -> Variable {
        Variable::new(name).expect("test variable")
    }

    fn f(name: &str) -> Formula {
        Formula::variable(name).expect("test formula")
    }

    fn or(terms: impl IntoIterator<Item = Formula>) -> Formula {
        Formula::or(terms).expect("test or")
    }

    fn and(terms: impl IntoIterator<Item = Formula>) -> Formula {
        Formula::and(terms).expect("test and")
    }

    fn not(term: Formula) -> Formula {
        term.negated().expect("test negation is shallow")
    }

    fn contract(acceptance: Formula, pins: &[(&str, bool)]) -> VerificationContract {
        VerificationContract::new(
            acceptance,
            pins.iter().map(|(n, v)| Input::new(&var(n), *v)),
        )
        .expect("test contract")
    }

    /// `a` under no inputs: falsifiable, so `sat` is the honest answer.
    fn open() -> VerificationContract {
        contract(f("a"), &[])
    }

    /// `a or b` under `a`: entailed, so `unsat` is the honest answer.
    fn entailed() -> VerificationContract {
        contract(or([f("a"), f("b")]), &[("a", true)])
    }

    fn tag(verdict: &Verdict) -> String {
        serde_json::to_value(verdict).unwrap()["verdict"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn reason(verdict: &Verdict) -> String {
        serde_json::to_value(verdict).unwrap()["reason"]["reason"]
            .as_str()
            .unwrap()
            .to_string()
    }

    // ------------------------------------------------------------- admission

    #[test]
    fn only_the_constructors_can_make_a_term() {
        // The reviewed bypasses are compile-time errors now: `Formula` has no public
        // variants and `Variable` no serde, so an empty conjunction, an unbounded
        // spine and an unvalidated name cannot be assembled. What is left is the
        // bound the constructors enforce.
        assert_eq!(
            Formula::and(Vec::<Formula>::new()).err(),
            Some(Rejected::EmptyNary("and"))
        );
        let mut spine = f("p");
        let mut refused = None;
        for _ in 0..MAX_DEPTH + 2 {
            match Formula::and([spine.clone(), f("q")]) {
                Ok(term) => spine = term,
                Err(first) => {
                    refused = Some(first);
                    break;
                }
            }
        }
        assert_eq!(refused, Some(Rejected::TooDeep(MAX_DEPTH)));
        // `negated` adds a level too, so it validates like every other constructor.
        assert_eq!(
            spine.negated().err(),
            Some(Rejected::TooDeep(MAX_DEPTH)),
            "a term already at the bound cannot grow"
        );
        assert_eq!(not(not(f("p"))), f("p"), "and a double negation collapses");
        let wide: Vec<Formula> = (0..MAX_NODES + 2).map(|i| f(&format!("v{i}"))).collect();
        assert_eq!(Formula::or(wide).err(), Some(Rejected::TooLarge(MAX_NODES)));
        let many: Vec<Input> = (0..MAX_VARIABLES + 1)
            .map(|i| Input::new(&var(&format!("w{i}")), true))
            .collect();
        assert_eq!(
            VerificationContract::new(f("p"), many).err(),
            Some(Rejected::TooManyVariables(MAX_VARIABLES))
        );
    }

    #[test]
    fn malformed_names_are_rejected_at_construction() {
        for name in [
            "=>", "_", "!", "1st", "", "a b", "a|b", "-5", "+5", ".5", "@a",
        ] {
            assert!(
                Variable::new(name).is_err(),
                "`{name}` must not be a variable"
            );
        }
        for name in ["p", "flag_2", "a-b", "x.y", "exit", "refute", "and"] {
            assert!(Variable::new(name).is_ok(), "`{name}` should be usable");
        }
    }

    #[test]
    fn one_pin_per_variable_keeps_a_refutation_from_being_vacuous_truth() {
        assert_eq!(
            VerificationContract::new(
                f("a"),
                [Input::new(&var("a"), true), Input::new(&var("a"), false)]
            )
            .err(),
            Some(Rejected::DuplicateVariable("a".to_string())),
            "contradictory inputs would make every refutation `unsat` for nothing"
        );
    }

    #[test]
    fn every_constructible_shape_compiles_to_a_script_the_engine_accepts() {
        // Typed admission makes compilation failure unreachable, so `compile` carries
        // no failure status. This pins that invariant against the engine's own
        // preparer for every term shape instead.
        for acceptance in [
            f("p"),
            Formula::constant(true),
            not(Formula::constant(false)),
            and([f("p"), or([f("q"), f("r")])]),
            f("p").implies(f("q")).unwrap(),
        ] {
            let condition = contract(acceptance, &[("q", true)]);
            let script = compile(&condition, None).input;
            let body = script["script"].as_str().expect("script form");
            assert!(smt::prepare_script(body).is_ok(), "must prepare:\n{body}");
        }
    }

    #[test]
    fn a_typed_term_renders_to_exactly_what_the_solver_receives() {
        assert_eq!(
            and([
                not(f("p")),
                or([f("q"), f("r").implies(f("s")).unwrap()]),
                Formula::constant(false),
            ])
            .render(),
            "(and (not co_var_p) (or co_var_q (=> co_var_r co_var_s)) false)"
        );
    }

    // ----------------------------------------------------- verdict correctness

    #[test]
    fn only_unsat_holds_and_only_a_checked_sat_violates() {
        let cases: Vec<(EngineReply, &str)> = vec![
            (reply(EngineStatus::Unsat), "holds"),
            (
                with(reply(EngineStatus::Sat), &[], &[("a", false)]),
                "violated",
            ),
            (detailed(reply(EngineStatus::Timeout), "rl"), "unresolved"),
            (detailed(reply(EngineStatus::Unknown), "od"), "unresolved"),
            (detailed(reply(EngineStatus::Cancelled), "cd"), "unresolved"),
            (detailed(reply(EngineStatus::Invalid), "iv"), "unresolved"),
            (detailed(reply(EngineStatus::Fault), "ft"), "unresolved"),
        ];
        let mut tags = Vec::new();
        let mut reasons = Vec::new();
        for (scripted, expected_tag) in cases {
            let controller =
                VerificationController::test_engine(Fixture::new(vec![scripted.clone()]));
            let run = controller.verify(&open(), &VerifyBudget::default());
            assert_eq!(tag(&run.verdict), expected_tag, "{scripted:?}");
            tags.push(expected_tag.to_string());
            if expected_tag == "unresolved" {
                reasons.push(reason(&run.verdict));
            }
        }
        let unique: BTreeSet<&String> = tags.iter().collect();
        assert_eq!(unique.len(), 3, "the outcome axis collapsed: {tags:?}");
        // CO-VER-01: five non-domain statuses stay distinct from each other and from
        // a false predicate.
        assert_eq!(
            reasons.iter().collect::<BTreeSet<_>>().len(),
            reasons.len(),
            "non-domain statuses collapsed: {reasons:?}"
        );
        assert_eq!(
            reasons,
            vec!["timeout", "unknown", "cancelled", "invalid", "fault"]
        );
    }

    #[test]
    fn a_reply_that_misidentifies_the_problem_establishes_nothing() {
        let expected = compile(&open(), None).hash().to_string();
        for status in [EngineStatus::Unsat, EngineStatus::Sat] {
            let forged = EngineReply {
                problem_hash: "sha256:not-the-problem-i-was-handed".to_string(),
                ..with(reply(status), &["input0"], &[("a", false)])
            };
            let controller = VerificationController::test_engine(Fixture::new(vec![forged]));
            let run = controller.verify(&open(), &VerifyBudget::default());
            let Verdict::Unresolved {
                reason: Unresolved::Correlation { detail },
            } = &run.verdict
            else {
                panic!("{status:?} survived a hash mismatch: {:?}", run.verdict);
            };
            assert!(detail.contains(&expected), "{detail}");
            assert_eq!(run.evidence_class(), EvidenceClass::Unresolved);
            assert_eq!(run.coverage.scope, CoverageScope::Unknown);
            assert_eq!(run.coverage.evaluated, 0);
        }
    }

    #[test]
    fn a_sat_assignment_that_holds_the_formula_is_no_witness() {
        // The reviewed bypass: an engine answering `sat` with a valuation that
        // *satisfies* the acceptance formula. Labelling that a counterexample would
        // assert the condition fails when the assignment says it holds.
        let controller = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Sat),
            &[],
            &[("a", true)],
        )]));
        let run = controller.verify(&open(), &VerifyBudget::default());
        assert!(
            matches!(&run.verdict, Verdict::Unresolved {
                reason: Unresolved::Unwitnessed { detail, .. }
            } if detail.contains("does not falsify")),
            "{:?}",
            run.verdict
        );
        assert_eq!(run.coverage.evaluated, 0);
        assert_eq!(run.evidence_class(), EvidenceClass::Unresolved);
    }

    #[test]
    fn a_sat_assignment_contradicting_a_recorded_input_is_no_witness() {
        // Pins are not negotiable: a model that flips one describes a different
        // condition, so it cannot falsify this one.
        let controller = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Sat),
            &[],
            &[("a", false), ("b", true)],
        )]));
        let condition = contract(or([f("a"), f("b")]), &[("a", true)]);
        let run = controller.verify(&condition, &VerifyBudget::default());
        assert!(
            matches!(
                &run.verdict,
                Verdict::Unresolved {
                    reason: Unresolved::Unwitnessed { .. }
                }
            ),
            "{:?}",
            run.verdict
        );
    }

    #[test]
    fn a_sat_model_that_leaves_the_formula_undetermined_is_no_witness() {
        let controller = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Sat),
            &[],
            &[("unrelated", true)],
        )]));
        let run = controller.verify(&open(), &VerifyBudget::default());
        assert!(
            matches!(
                &run.verdict,
                Verdict::Unresolved {
                    reason: Unresolved::Unwitnessed { .. }
                }
            ),
            "{:?}",
            run.verdict
        );
    }

    #[test]
    fn a_sat_assignment_falsifying_the_formula_is_a_witness() {
        // The accepted direction, to prove the checks above are not just rejecting
        // every model: `a` false under no pins really does falsify `a`.
        let controller = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Sat),
            &[],
            &[("a", false)],
        )]));
        let run = controller.verify(&open(), &VerifyBudget::default());
        let Verdict::Violated { counterexample, .. } = &run.verdict else {
            panic!("{:?}", run.verdict);
        };
        assert_eq!(
            counterexample.assignment,
            vec![Assignment {
                variable: "a".to_string(),
                value: false
            }]
        );
        assert_eq!(counterexample.scope, WitnessScope::Total);
        assert_eq!(run.evidence_class(), EvidenceClass::SolverResult);
    }

    #[test]
    fn a_sat_assignment_must_respect_candidate_pins() {
        let condition = open();
        let candidate = condition.candidate([Input::new(&var("a"), true)]).unwrap();
        let model = with(reply(EngineStatus::Sat), &[], &[("a", false)]);
        let controller =
            VerificationController::test_engine(Fixture::new(vec![model.clone(), model]));
        let run =
            controller.verify_with_candidate(&condition, &candidate, &VerifyBudget::default());
        assert!(matches!(run.primary.verdict, Verdict::Violated { .. }));
        assert!(matches!(
            run.candidate.verdict,
            Verdict::Unresolved {
                reason: Unresolved::Unwitnessed { .. }
            }
        ));
    }

    #[test]
    fn a_constant_false_has_a_total_empty_witness() {
        let controller =
            VerificationController::test_engine(Fixture::new(vec![reply(EngineStatus::Sat)]));
        let run = controller.verify(
            &contract(Formula::constant(false), &[]),
            &VerifyBudget::default(),
        );
        let Verdict::Violated { counterexample, .. } = run.verdict else {
            panic!("{:?}", run.verdict);
        };
        assert!(counterexample.assignment.is_empty());
        assert_eq!(counterexample.scope, WitnessScope::Total);
    }

    #[test]
    fn a_partial_model_names_the_variables_it_left_free() {
        let controller = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Sat),
            &[],
            &[("a", false)],
        )]));
        let run = controller.verify(
            &contract(and([f("a"), f("b")]), &[]),
            &VerifyBudget::default(),
        );
        let Verdict::Violated { counterexample, .. } = &run.verdict else {
            panic!("{:?}", run.verdict);
        };
        assert_eq!(
            counterexample.scope,
            WitnessScope::PartiallyFree {
                unbound: vec!["b".to_string()]
            }
        );
    }

    #[test]
    fn support_names_the_core_inputs_and_drops_undefined_ids() {
        let controller = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Unsat),
            &["input0"],
            &[],
        )]));
        let run = controller.verify(&entailed(), &VerifyBudget::default());
        assert!(
            matches!(&run.verdict, Verdict::Holds { support, .. } if *support
                == vec![Assignment { variable: "a".to_string(), value: true }]),
            "{:?}",
            run.verdict
        );
        // An id the problem never defined is dropped, not guessed.
        let bogus = VerificationController::test_engine(Fixture::new(vec![with(
            reply(EngineStatus::Unsat),
            &["invented"],
            &[],
        )]));
        let run = bogus.verify(&entailed(), &VerifyBudget::default());
        assert!(
            matches!(&run.verdict, Verdict::Holds { support, .. } if support.is_empty()),
            "{:?}",
            run.verdict
        );
    }

    #[test]
    fn an_attempt_and_its_verdict_name_the_same_checked_artifact() {
        let controller =
            VerificationController::test_engine(Fixture::new(vec![reply(EngineStatus::Unsat)]));
        let run = controller.verify(&open(), &VerifyBudget::default());
        let Verdict::Holds { evidence, .. } = &run.verdict else {
            panic!("{:?}", run.verdict)
        };
        assert_eq!(
            &run.attempts[0].evidence, evidence,
            "one artifact, named identically"
        );
        assert_eq!(evidence.problem_hash, compile(&open(), None).hash());
        assert_eq!(evidence.logic, LOGIC);
        assert_eq!(evidence.affordance, AFFORDANCE);
        assert_eq!(evidence.time_limit_ms, open().time_limit_ms());
        assert_eq!(run.attempts[0].index, 0);
        let verdict = serde_json::to_value(&run.verdict).unwrap();
        for fabricated in ["passed", "proof", "certificate", "confidence", "valid"] {
            assert!(verdict.get(fabricated).is_none(), "{fabricated}");
        }
        assert_eq!(
            verdict["evidence"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from_iter([
                "affordance",
                "backend",
                "backend_version",
                "logic",
                "problem_hash",
                "receipt_hash",
                "time_limit_ms"
            ]),
            "evidence names only what was checked"
        );
        // The executor's cpu figure is a synthetic work estimate, so no attempt
        // reports it as an observation; only wall time measured here appears.
        let attempt = serde_json::to_value(&run.attempts[0]).unwrap();
        for unobserved in ["engine_cpu_ms", "cpu_ms", "solver_cpu"] {
            assert!(attempt.get(unobserved).is_none(), "{unobserved}");
        }
        assert!(attempt.get("elapsed_ms").is_some());

        // A packet a caller stores must reload as the same outcome (CO-VER-05).
        let encoded = serde_json::to_string(&run).unwrap();
        assert_eq!(
            serde_json::from_str::<VerificationRun>(&encoded).unwrap(),
            run
        );
    }

    // ---------------------------------------------------------------- budget

    #[test]
    fn a_shared_ledger_cannot_be_reset_by_a_delegated_call() {
        let budget = VerifyBudget::new(2, 60_000);
        let fixture = Fixture::new(vec![reply(EngineStatus::Unsat)]);
        let controller = VerificationController::test_engine(fixture.clone());
        let condition = open();
        assert_eq!(controller.verify(&condition, &budget).attempts.len(), 1);
        assert_eq!(
            controller
                .verify(&condition, &budget.clone())
                .attempts
                .len(),
            1
        );
        let third = controller.verify(&condition, &budget);
        assert_eq!(
            third.verdict,
            Verdict::Unresolved {
                reason: Unresolved::NotAttempted {
                    detail: "dialogue budget of 2 exhausted".to_string()
                }
            }
        );
        assert!(
            third.attempts.is_empty(),
            "an unspent call invents no attempt"
        );
        assert_eq!(fixture.count(), 2, "only two dialogues actually ran");
    }

    #[test]
    fn wall_clock_stops_a_run_before_the_next_dialogue_and_says_so() {
        let fixture = Fixture::new(vec![reply(EngineStatus::Unsat)]);
        let run = VerificationController::test_engine(fixture.clone())
            .verify(&open(), &VerifyBudget::new(4, 0));
        assert_eq!(
            run.verdict,
            Verdict::Unresolved {
                reason: Unresolved::NotAttempted {
                    detail: "wall-clock budget of 0 ms exhausted".to_string()
                }
            },
            "a clock stop is a stop, never an engine answer"
        );
        assert!(run.attempts.is_empty());
        assert_eq!(fixture.count(), 0);
    }

    #[test]
    fn candidate_dialogues_share_one_budget_with_the_primary() {
        let fixture = Fixture::new(vec![
            with(reply(EngineStatus::Sat), &[], &[("a", false)]),
            reply(EngineStatus::Unsat),
        ]);
        let condition = open();
        let candidate = condition.candidate([Input::new(&var("a"), true)]).unwrap();
        let run = VerificationController::test_engine(fixture.clone()).verify_with_candidate(
            &condition,
            &candidate,
            &VerifyBudget::new(1, 60_000),
        );
        assert!(
            matches!(&run.candidate.verdict, Verdict::Unresolved {
                reason: Unresolved::NotAttempted { detail }
            } if detail == "dialogue budget of 1 exhausted"),
            "{:?}",
            run.candidate.verdict
        );
        assert!(run.candidate.attempts.is_empty());
        assert!(matches!(run.primary.verdict, Verdict::Violated { .. }));
        assert!(!run.holds_as_written());
        assert_eq!(fixture.count(), 1, "only the primary dialogue ran");
    }

    // ------------------------------------------------------------- candidate

    #[test]
    fn a_candidate_is_reported_beside_the_primary_verdict() {
        let fixture = Fixture::new(vec![
            with(reply(EngineStatus::Sat), &[], &[("a", false)]),
            reply(EngineStatus::Unsat),
        ]);
        let condition = open();
        let candidate = condition.candidate([Input::new(&var("a"), true)]).unwrap();
        let run = VerificationController::test_engine(fixture).verify_with_candidate(
            &condition,
            &candidate,
            &VerifyBudget::default(),
        );
        assert!(matches!(run.primary.verdict, Verdict::Violated { .. }));
        assert!(matches!(run.candidate.verdict, Verdict::Holds { .. }));
        assert!(
            !run.holds_as_written(),
            "a holding candidate does not accept the condition"
        );
        assert_eq!(run.primary.condition_hash, condition.condition_hash());
        assert_eq!(run.candidate.attempts[0].index, 1);
        assert_eq!(candidate.condition_hash(), condition.condition_hash());
    }

    #[test]
    fn a_candidate_built_on_another_condition_is_declined() {
        // The reviewed bypass: replaying a candidate across contracts could pin a
        // variable the other never recorded and manufacture `unsat`.
        let first = open();
        let candidate = first.candidate([Input::new(&var("a"), true)]).unwrap();
        let other = contract(or([f("a"), f("b")]), &[("b", false)]);
        assert_ne!(first.condition_hash(), other.condition_hash());
        let fixture = Fixture::new(vec![reply(EngineStatus::Unsat)]);
        let run = VerificationController::test_engine(fixture.clone()).verify_with_candidate(
            &other,
            &candidate,
            &VerifyBudget::default(),
        );
        assert!(
            matches!(&run.candidate.verdict, Verdict::Unresolved {
                reason: Unresolved::Correlation { detail }
            } if detail.contains("authorized against")),
            "{:?}",
            run.candidate.verdict
        );
        assert!(run.candidate.attempts.is_empty());
        assert_eq!(
            fixture.count(),
            1,
            "only the primary ran; the candidate was not spent"
        );
    }

    #[test]
    fn a_candidate_keeps_the_formula_and_inputs_identical() {
        let condition = entailed();
        let primary = compile(&condition, None);
        let candidate = condition.candidate([Input::new(&var("b"), true)]).unwrap();
        let revised = compile(&condition, Some(&candidate));
        let primary_script = primary.input()["script"].as_str().unwrap().to_string();
        let revised_script = revised.input()["script"].as_str().unwrap().to_string();
        assert_ne!(
            primary.hash(),
            revised.hash(),
            "the candidate adds a constraint"
        );
        for line in primary_script.lines() {
            assert!(
                revised_script.contains(line),
                "the revised problem dropped a line of the original:\n{line}"
            );
        }
        assert!(revised_script.contains("(assert (! co_var_b :named candidate0))"));
        assert!(revised_script.contains("(assert (! (not (or co_var_a co_var_b)) :named refute))"));
    }

    #[test]
    fn a_candidate_cannot_restate_repin_or_extend_the_condition() {
        let condition = entailed();
        assert_eq!(
            condition.candidate([]).err(),
            Some(Rejected::EmptyCandidate)
        );
        assert_eq!(
            condition
                .candidate([Input::new(&var("b"), true), Input::new(&var("b"), false)])
                .err(),
            Some(Rejected::DuplicateAssignment("b".to_string()))
        );
        assert_eq!(
            condition.candidate([Input::new(&var("a"), false)]).err(),
            Some(Rejected::InputAlreadyRecorded("a".to_string())),
            "re-pinning a recorded input could force the refutation `unsat`"
        );
        assert_eq!(
            condition.candidate([Input::new(&var("ghost"), true)]).err(),
            Some(Rejected::UndeclaredVariable("ghost".to_string())),
            "a candidate may not introduce a symbol"
        );
    }

    #[test]
    fn the_condition_hash_ignores_host_selection_and_tracks_acceptance() {
        let base = entailed();
        let shifted = base.clone().with_backend("cvc5").with_time_limit_ms(11);
        assert_eq!(base.condition_hash(), shifted.condition_hash());
        let a = contract(f("p"), &[("b", false), ("a", true)]);
        let b = contract(f("p"), &[("a", true), ("b", false)]);
        assert_eq!(a.condition_hash(), b.condition_hash());
        assert_eq!(compile(&a, None).hash(), compile(&b, None).hash());
        for different in [
            contract(f("a"), &[("a", true)]),
            contract(or([f("a"), f("b")]), &[("a", false)]),
            contract(or([f("a"), f("b"), f("c")]), &[("a", true)]),
        ] {
            assert_ne!(base.condition_hash(), different.condition_hash());
        }
    }

    // --------------------------------------------------------- availability

    #[test]
    fn an_unserved_backend_selection_is_declined_before_any_dialogue() {
        // A fixture holding cvc5 cannot answer the default, and one holding nothing
        // named cannot answer a named selection: both decline before expenditure.
        for (held, wanted) in [(Some("cvc5"), None), (None, Some("z3"))] {
            let fixture = match held {
                Some(id) => Fixture::serving(vec![reply(EngineStatus::Unsat)], id),
                None => Fixture::new(vec![reply(EngineStatus::Unsat)]),
            };
            let condition = match wanted {
                Some(id) => open().with_backend(id),
                None => open(),
            };
            let run = VerificationController::test_engine(fixture.clone())
                .verify(&condition, &VerifyBudget::default());
            assert!(
                matches!(
                    &run.verdict,
                    Verdict::Unresolved {
                        reason: Unresolved::Unavailable { .. }
                    }
                ),
                "{held:?} asked for {wanted:?}: {:?}",
                run.verdict
            );
            assert_eq!(fixture.count(), 0, "nothing was spent");
            assert!(run.attempts.is_empty());
            assert_eq!(run.coverage.evaluated, 0);
        }
    }

    // ----------------------------------------------------------- real solver

    /// The real evidence for CO-VER-01/02/05: a typed condition checked by an actual
    /// solver, whose own model and core become the verdict's witness. Skipped with a
    /// printed reason when no probed backend exists.
    fn live() -> Option<VerificationController> {
        VerificationController::discover()
    }

    #[test]
    fn a_live_solver_violates_a_bare_condition_with_its_own_model() {
        let Some(controller) = live() else {
            eprintln!("no probed SMT backend; skipping the live assertion");
            return;
        };
        let condition = open().with_time_limit_ms(1_234);
        let run = controller.verify(&condition, &VerifyBudget::default());
        let Verdict::Violated {
            counterexample,
            evidence,
        } = &run.verdict
        else {
            panic!("expected violated, got {:?}", run.verdict);
        };
        assert_eq!(
            counterexample.assignment,
            vec![Assignment {
                variable: "a".to_string(),
                value: false
            }]
        );
        assert_eq!(counterexample.scope, WitnessScope::Total);
        assert!(
            matches!(evidence.backend.as_str(), "z3" | "cvc5"),
            "{}",
            evidence.backend
        );
        assert!(!evidence.backend_version.is_empty());
        assert!(evidence.problem_hash.starts_with("sha256:"));
        // The selected limit is the configuration the dialogue ran under, not a
        // stored value this module cannot honour.
        assert_eq!(evidence.time_limit_ms, 1_234);
        assert_eq!(run.attempts[0].evidence, *evidence);
        assert_eq!(run.evidence_class(), EvidenceClass::SolverResult);
        assert_eq!(run.coverage.scope, CoverageScope::Full);
        assert_eq!(run.attempts.len(), 1);

        // An implication acceptance formula, because a witness is now checked by
        // evaluating the term here: the model must really falsify it.
        let conditional = contract(f("a").implies(f("b")).unwrap(), &[("a", true)]);
        let run = controller.verify(&conditional, &VerifyBudget::default());
        let Verdict::Violated { counterexample, .. } = &run.verdict else {
            panic!("expected violated, got {:?}", run.verdict);
        };
        assert_eq!(
            counterexample.assignment,
            vec![
                Assignment {
                    variable: "a".to_string(),
                    value: true
                },
                Assignment {
                    variable: "b".to_string(),
                    value: false
                }
            ],
            "a model satisfying the premise and not the conclusion is a real witness"
        );
    }

    #[test]
    fn a_live_solver_entails_a_condition_and_reports_the_support_it_used() {
        let Some(controller) = live() else {
            eprintln!("no probed SMT backend; skipping the live assertion");
            return;
        };
        let run = controller.verify(&entailed(), &VerifyBudget::default());
        let Verdict::Holds { support, .. } = &run.verdict else {
            panic!("expected holds, got {:?}", run.verdict);
        };
        assert_eq!(
            support,
            &vec![Assignment {
                variable: "a".to_string(),
                value: true
            }],
            "the engine's own core decides which assumption the result rests on"
        );
    }

    #[test]
    fn a_live_candidate_recheck_is_reported_beside_the_primary_verdict() {
        let Some(controller) = live() else {
            eprintln!("no probed SMT backend; skipping the live assertion");
            return;
        };
        let condition = contract(and([f("a"), f("b")]), &[]);
        let candidate = condition
            .candidate([Input::new(&var("a"), true), Input::new(&var("b"), true)])
            .unwrap();
        let run =
            controller.verify_with_candidate(&condition, &candidate, &VerifyBudget::new(2, 60_000));
        assert!(matches!(run.primary.verdict, Verdict::Violated { .. }));
        let Verdict::Holds {
            support,
            candidate_support,
            ..
        } = &run.candidate.verdict
        else {
            panic!("{:?}", run.candidate.verdict);
        };
        assert!(support.is_empty());
        assert_eq!(
            candidate_support
                .iter()
                .map(|pin| (pin.variable.as_str(), pin.value))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([("a", true), ("b", true)])
        );
        assert!(!run.holds_as_written());
        assert_eq!(run.primary.attempts.len() + run.candidate.attempts.len(), 2);
    }

    #[test]
    fn a_live_engine_serves_only_the_backend_it_holds() {
        for (held, other) in [("z3", "cvc5"), ("cvc5", "z3")] {
            let Some(controller) = VerificationController::discover_named(held) else {
                assert!(
                    std::env::var_os("OFFLOAD_REQUIRE_VERIFICATION_SOLVERS").is_none(),
                    "required verification backend {held} was not found"
                );
                eprintln!("no probed {held}; skipping its live assertion");
                continue;
            };
            let run = controller.verify(&open().with_backend(other), &VerifyBudget::default());
            assert!(
                matches!(&run.verdict, Verdict::Unresolved {
                    reason: Unresolved::Unavailable { backend, .. }
                } if backend == other),
                "{:?}",
                run.verdict
            );
            assert!(run.attempts.is_empty());
            // `exit` is a command keyword in cvc5; it must remain an ordinary
            // caller-facing variable in the witness.
            let condition = contract(and([f("exit"), f("refute")]), &[]).with_backend(held);
            let run = controller.verify(&condition, &VerifyBudget::default());
            let Verdict::Violated {
                counterexample,
                evidence,
            } = &run.verdict
            else {
                panic!("{held}: {:?}", run.verdict);
            };
            assert_eq!(evidence.backend, held);
            assert!(counterexample
                .assignment
                .iter()
                .all(|pin| { matches!(pin.variable.as_str(), "exit" | "refute") }));
        }
    }

    // ------------------------------------------------------- pinned behaviour

    #[test]
    fn rejections_render_their_stable_messages() {
        let cases = [
            (
                Rejected::InvalidVariableName {
                    name: "1st".to_string(),
                    detail: "must start with a letter".to_string(),
                },
                "variable `1st`: must start with a letter",
            ),
            (
                Rejected::DuplicateVariable("a".to_string()),
                "variable `a` declared twice",
            ),
            (Rejected::TooManyVariables(64), "more than 64 variables"),
            (Rejected::TooDeep(32), "nesting exceeds 32"),
            (Rejected::TooLarge(512), "formula exceeds 512 nodes"),
            (Rejected::EmptyNary("or"), "`or` needs an operand"),
            (
                Rejected::EmptyCandidate,
                "a candidate needs a new assignment",
            ),
            (
                Rejected::UndeclaredVariable("z".to_string()),
                "`z` is not declared",
            ),
            (
                Rejected::DuplicateAssignment("b".to_string()),
                "`b` assigned twice",
            ),
            (
                Rejected::InputAlreadyRecorded("c".to_string()),
                "`c` is a recorded input",
            ),
        ];
        for (rejected, message) in cases {
            assert_eq!(rejected.to_string(), message);
            assert!(std::error::Error::source(&rejected).is_none());
        }
    }

    #[test]
    fn evaluation_is_three_valued_and_decides_what_a_partial_model_fixes() {
        // `t` is true, `f` false, `u` unbound.
        let lookup = |name: &str| match name {
            "t" => Some(true),
            "f" => Some(false),
            _ => None,
        };
        let eval = |formula: Formula| formula.evaluate(&lookup);
        let implies = |premise: &str, conclusion: &str| f(premise).implies(f(conclusion)).unwrap();
        assert_eq!(eval(Formula::constant(true)), Some(true));
        assert_eq!(eval(f("u")), None);
        assert_eq!(eval(not(f("t"))), Some(false));
        assert_eq!(eval(not(f("u"))), None);

        assert_eq!(eval(and([f("t"), f("t")])), Some(true));
        assert_eq!(
            eval(and([f("u"), f("f")])),
            Some(false),
            "false settles and"
        );
        assert_eq!(eval(and([f("t"), f("u")])), None);

        assert_eq!(eval(or([f("f"), f("f")])), Some(false));
        assert_eq!(eval(or([f("u"), f("t")])), Some(true), "true settles or");
        assert_eq!(eval(or([f("f"), f("u")])), None);

        assert_eq!(eval(implies("f", "u")), Some(true), "false premise");
        assert_eq!(eval(implies("u", "t")), Some(true), "true conclusion");
        assert_eq!(eval(implies("t", "f")), Some(false));
        assert_eq!(eval(implies("t", "u")), None);
        assert_eq!(eval(implies("u", "f")), None);
    }

    #[test]
    fn a_reply_naming_no_problem_says_so() {
        let condition = open();
        let problem = compile(&condition, None);
        let unnamed = reply(EngineStatus::Unsat);
        let Verdict::Unresolved {
            reason: Unresolved::Correlation { detail },
        } = interpret(&condition, &problem, &unnamed)
        else {
            panic!("an unattributed reply must not resolve");
        };
        assert_eq!(
            detail,
            format!(
                "reply named problem (none) for the problem sent as {}",
                problem.hash()
            )
        );
    }

    #[test]
    fn only_nullary_boolean_literals_in_the_variable_namespace_bind() {
        let model = serde_json::json!({
            "smtlib": "(...)",
            "bindings": {
                "co_var_a": {"arguments": [], "sort": "Bool", "value": true},
                "co_var_b": {"arguments": [], "sort": "Bool", "value": false},
                "co_var_f": {"arguments": [["x", "Bool"]], "sort": "Bool", "value": true},
                "co_var_n": {"arguments": [], "sort": "Int", "value": 3},
                "co_var_s": {"arguments": [], "sort": "Bool", "value": "(ite p true false)"},
                "co_var_w": {"sort": "Bool", "value": true},
                "refute": {"arguments": [], "sort": "Bool", "value": false},
            }
        });
        assert_eq!(
            literal_bindings(Some(&model)),
            BTreeMap::from([("a".to_string(), true), ("b".to_string(), false)])
        );
        assert!(literal_bindings(None).is_empty());
        assert!(literal_bindings(Some(&serde_json::json!({"smtlib": "()"}))).is_empty());
        assert!(literal_bindings(Some(&serde_json::json!({"bindings": []}))).is_empty());
    }

    #[test]
    fn a_receipt_status_maps_to_one_engine_status() {
        let status = |status: Value, version: Value| {
            engine_status(&serde_json::json!({"status": status, "backend_version": version}))
        };
        let answered = || Value::from("Z3 version 4.13.3");
        assert_eq!(status("sat".into(), answered()), EngineStatus::Sat);
        assert_eq!(status("unsat".into(), answered()), EngineStatus::Unsat);
        assert_eq!(status("timeout".into(), answered()), EngineStatus::Timeout);
        assert_eq!(status("unknown".into(), answered()), EngineStatus::Unknown);
        assert_eq!(
            status("cancelled".into(), Value::Null),
            EngineStatus::Cancelled
        );
        assert_eq!(status("invalid".into(), answered()), EngineStatus::Invalid);
        assert_eq!(status("invalid".into(), Value::Null), EngineStatus::Fault);
        assert_eq!(
            engine_status(&serde_json::json!({"status": "invalid"})),
            EngineStatus::Fault,
            "no version at all is a fault too"
        );
        assert_eq!(status("exploded".into(), answered()), EngineStatus::Fault);
        assert_eq!(status(Value::Null, answered()), EngineStatus::Fault);
        assert_eq!(
            core_ids(&serde_json::json!({"core": ["input0", 7, "refute"]})),
            vec!["input0", "refute"]
        );
        assert!(core_ids(&serde_json::json!({"core": "input0"})).is_empty());
    }

    // ------------------------------------------------- the shipped SMT engine

    /// The shipped engine over a scripted solver installed under the name `z3`, so
    /// the real executor dialogue runs without an installed backend.
    #[cfg(unix)]
    fn scripted(status: &str, payload: &str) -> (smt::tests::FakeSolver, SmtEngine) {
        let solver = smt::tests::FakeSolver::new("Z3 version 4.13.3", status, payload, None);
        let binary = solver.directory.join("z3");
        std::os::unix::fs::symlink(&solver.binary, &binary).expect("name the fixture z3");
        let mut config = solver.config(DEFAULT_TIME_LIMIT_MS, 0);
        config.binary = binary;
        (solver, SmtEngine { config })
    }

    #[cfg(unix)]
    #[test]
    fn the_shipped_engine_serves_only_the_backend_it_holds() {
        let (_solver, engine) = scripted("sat", "()");
        assert_eq!(engine.provides(&open()), None);
        assert_eq!(engine.provides(&open().with_backend("z3")), None);
        assert_eq!(
            engine.provides(&open().with_backend("cvc5")).as_deref(),
            Some("this engine holds z3, not cvc5")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_shipped_engine_reports_a_model_as_a_checked_counterexample() {
        let (_solver, engine) = scripted(
            "sat",
            "((define-fun co_var_a () Bool false) (define-fun refute () Bool true))",
        );
        let condition = open().with_time_limit_ms(1_234);
        let problem = compile(&condition, None);
        let answer = engine.solve(&problem, &condition);
        assert_eq!(answer.status, EngineStatus::Sat, "{answer:?}");
        assert_eq!(answer.problem_hash, problem.hash());
        assert_eq!(answer.bindings, BTreeMap::from([("a".to_string(), false)]));
        assert!(answer.core.is_empty());
        assert_eq!(answer.backend, "z3");
        assert_eq!(answer.backend_version, "Z3 version 4.13.3");
        assert_eq!(answer.time_limit_ms, 1_234);
        assert!(answer.receipt_hash.starts_with("sha256:"), "{answer:?}");
        assert_eq!(answer.detail, None);
        let Verdict::Violated { counterexample, .. } = interpret(&condition, &problem, &answer)
        else {
            panic!("a falsifying model must violate");
        };
        assert_eq!(
            counterexample.assignment,
            vec![Assignment {
                variable: "a".to_string(),
                value: false
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_shipped_engine_reports_its_core_as_support() {
        let (_solver, engine) = scripted("unsat", "(input0 refute)");
        let condition = entailed();
        let problem = compile(&condition, None);
        let answer = engine.solve(&problem, &condition);
        assert_eq!(answer.status, EngineStatus::Unsat, "{answer:?}");
        assert_eq!(answer.core, vec!["input0", "refute"]);
        assert!(answer.bindings.is_empty());
        let Verdict::Holds { support, .. } = interpret(&condition, &problem, &answer) else {
            panic!("an attributed unsat must hold");
        };
        assert_eq!(
            support,
            vec![Assignment {
                variable: "a".to_string(),
                value: true
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_shipped_engine_reports_an_unknown_without_a_claim() {
        let (_solver, engine) = scripted("unknown", "(:reason-unknown \"incomplete\")");
        let condition = open();
        let problem = compile(&condition, None);
        let answer = engine.solve(&problem, &condition);
        assert_eq!(answer.status, EngineStatus::Unknown, "{answer:?}");
        assert!(answer.core.is_empty());
        assert!(answer.bindings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_shipped_engine_separates_a_rejection_from_a_fault() {
        let (_solver, engine) = scripted("(error \"unsupported\")", "()");
        let condition = open();
        let problem = compile(&condition, None);
        let rejected = engine.solve(&problem, &condition);
        assert_eq!(rejected.status, EngineStatus::Invalid, "{rejected:?}");
        assert_eq!(rejected.backend_version, "Z3 version 4.13.3");
        // A solver rejection settles as `invalid` with no `error` text.
        assert_eq!(rejected.detail, None, "{rejected:?}");

        let (solver, mut engine) = scripted("sat", "()");
        engine.config.binary = solver.directory.join("missing").join("z3");
        let fault = engine.solve(&problem, &condition);
        assert_eq!(fault.status, EngineStatus::Fault, "{fault:?}");
        assert_eq!(fault.backend_version, "");
        assert!(fault.detail.is_some_and(|detail| !detail.is_empty()));
    }
}
