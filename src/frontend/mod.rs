//! The automatic semantic frontend: a compiler from an agent's task to grounded
//! obligations the planner can execute.
//!
//! The harness hands every task to [`Frontend::compile`]. A detection cascade
//! decides, cheapest stage first, whether the task holds work an exact operator
//! can do:
//!
//! 1. **Structural.** A lowerer recognizes explicit structure (an operation DAG,
//!    or a host form such as SQL) and lowers it deterministically.
//! 2. **Retrieval.** The [`CapabilityIndex`] nominates executable capabilities.
//!    Nothing nominated means ordinary conversation, which passes without any
//!    model call.
//! 3. **Learned.** An optional [`OpportunityScorer`] can pass a task retrieval
//!    nominated.
//! 4. **Formulation.** A focused request, carrying only the nominated kinds, asks
//!    the host's model to formulate the work. [`Frontend::resume`] validates the
//!    emission and lowers it.
//!
//! [`execute`] runs ready obligations through the planner and separates
//! receipted evidence from unresolved obligations. The direct model route stays
//! valid: a pass, an empty emission, or a model-routed operation all leave the
//! work with the model.

mod exact;
mod execute;
mod index;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decompose::{self, DecomposeError};
use crate::executors::ExecutorRegistry;
use crate::graph::{stable_hash, GraphSnapshot};
use crate::{Operation, OperationKind, OperationPlanner};

pub use execute::{
    execute, render_context, Evidence, ObligationOutcome, Unresolved, UnresolvedReason,
};
pub use index::{
    assurance, Availability, CapabilityDescriptor, CapabilityIndex, CapabilityMatch, Embedder,
    ALL_KINDS,
};

/// The version of [`FormulationState`] this build writes and accepts.
const FORMULATION_STATE_VERSION: u32 = 1;

/// The structured key the built-in lowerer reads an explicit DAG from.
pub const OPERATIONS_KEY: &str = "operations";

/// One task as the harness sees it: the text the agent is working on and any
/// structure that came with it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskState {
    pub task_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub structured: BTreeMap<String, Value>,
}

impl TaskState {
    pub fn new(task_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            text: text.into(),
            structured: BTreeMap::new(),
        }
    }

    pub fn with_structured(mut self, key: impl Into<String>, value: Value) -> Self {
        self.structured.insert(key.into(), value);
        self
    }
}

/// The cascade stage that made a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Structural,
    Retrieval,
    Learned,
    Formulation,
}

/// What the deciding stage concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Leave the task to the model.
    Pass,
    /// Lowered to obligations.
    Lower,
    /// Ask the host's model to formulate.
    Formulate,
}

/// A replayable account of one detection decision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetectionRecord {
    pub task_id: String,
    pub task_hash: String,
    pub decided_by: Stage,
    pub decision: Decision,
    pub matches: Vec<CapabilityMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_score: Option<f64>,
    pub record_hash: String,
}

impl DetectionRecord {
    fn new(
        task: &TaskState,
        decided_by: Stage,
        decision: Decision,
        matches: Vec<CapabilityMatch>,
        learned_score: Option<f64>,
    ) -> Self {
        let mut record = Self {
            task_id: task.task_id.clone(),
            task_hash: stable_hash(task),
            decided_by,
            decision,
            matches,
            learned_score,
            record_hash: String::new(),
        };
        record.record_hash = stable_hash(&record);
        record
    }
}

/// What the task asked for and how the frontend read it. The task's objective
/// is kept verbatim; a model restatement sits beside it, never in its place.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Grounding {
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpretation: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub assumptions: Vec<String>,
    #[serde(default)]
    pub ambiguities: Vec<String>,
    #[serde(default)]
    pub acceptance: Vec<String>,
}

/// Work the planner can execute, with the grounding it answers to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Obligation {
    pub id: String,
    pub origin: Stage,
    pub grounding: Grounding,
    pub operations: Vec<Operation>,
}

/// A focused formulation request: only the nominated kinds' guidance, and an
/// output schema whose kinds are exactly those plus the model route.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FormulationRequest {
    pub task_id: String,
    pub capabilities: Vec<OperationKind>,
    pub prompt: String,
    pub output_schema: Value,
}

/// What [`Frontend::resume`] needs to accept an emission, content-hashed so a
/// state changed in transit is refused.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FormulationState {
    pub version: u32,
    pub task: TaskState,
    pub matches: Vec<CapabilityMatch>,
    pub state_hash: String,
}

impl FormulationState {
    fn new(task: TaskState, matches: Vec<CapabilityMatch>) -> Self {
        let mut state = Self {
            version: FORMULATION_STATE_VERSION,
            task,
            matches,
            state_hash: String::new(),
        };
        state.state_hash = state.computed_hash();
        state
    }

    fn computed_hash(&self) -> String {
        stable_hash((self.version, &self.task, &self.matches))
    }

    fn verify(&self) -> Result<(), FrontendError> {
        if self.version != FORMULATION_STATE_VERSION {
            return Err(FrontendError::UnsupportedVersion(self.version));
        }
        if self.state_hash != self.computed_hash() {
            return Err(FrontendError::IntegrityMismatch);
        }
        Ok(())
    }

    fn admits(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::NeuralSynthesis || self.matches.iter().any(|m| m.kind == *kind)
    }
}

/// The result of compiling or resuming one task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Compilation {
    /// Leave the task to the model.
    Pass { record: DetectionRecord },
    /// Obligations ready for [`execute`].
    Ready {
        obligations: Vec<Obligation>,
        record: DetectionRecord,
    },
    /// Send `request` to the host's model, then [`Frontend::resume`] with
    /// `state` and its emission.
    NeedsFormulation {
        request: Box<FormulationRequest>,
        state: Box<FormulationState>,
        record: DetectionRecord,
    },
}

/// Why a task could not be compiled. Each says what to fix.
#[derive(Clone, Debug, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum FrontendError {
    #[error("explicit structure did not lower: {0}")]
    Lowering(DecomposeError),
    /// A host lowerer recognized its structure, which is malformed.
    #[error("host structure '{structure}' did not lower: {reason}")]
    HostLowering { structure: String, reason: String },
    #[error("formulation emission is invalid: {0}")]
    Emission(DecomposeError),
    #[error("operation '{operation_id}' uses {kind:?}, which formulation did not offer")]
    UnselectedKind {
        operation_id: String,
        kind: OperationKind,
    },
    #[error("grounding field '{field}' must be {expected}")]
    InvalidGrounding {
        field: &'static str,
        expected: &'static str,
    },
    #[error("formulation state does not match its hash")]
    IntegrityMismatch,
    #[error("formulation state version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("operation graph has no pending synthesis requests")]
    NoPendingSynthesis,
    #[error("synthesis continuation failed: {0}")]
    Synthesis(#[from] crate::resumable::ResumeError),
}

/// What a host does next with a task, after any ready work has run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Offload {
    /// Leave the task to the model.
    Pass { record: DetectionRecord },
    /// Ready obligations made progress. Use [`render_context`] for the
    /// evidence and answer any pending synthesis requests.
    Executed {
        outcomes: Vec<ObligationOutcome>,
        record: DetectionRecord,
    },
    /// Send `request` to the host's model, then [`Frontend::offload_resume`].
    NeedsFormulation {
        request: Box<FormulationRequest>,
        state: Box<FormulationState>,
        record: DetectionRecord,
    },
}

/// The host services ready obligations run on.
pub struct Runtime<'a> {
    pub snapshot: Option<GraphSnapshot>,
    pub planner: &'a OperationPlanner,
    pub registry: &'a ExecutorRegistry,
}

impl Runtime<'_> {
    /// Execute a compilation previously admitted by the host.
    ///
    /// A host can inspect the operations, choose the admitted graph snapshot,
    /// and check for an existing outcome before running ready obligations.
    ///
    /// # Errors
    /// Returns a typed error if synthesis progress cannot be recovered.
    pub fn run(&self, compilation: Compilation) -> Result<Offload, FrontendError> {
        Ok(match compilation {
            Compilation::Pass { record } => Offload::Pass { record },
            Compilation::Ready {
                obligations,
                record,
            } => Offload::Executed {
                outcomes: obligations
                    .into_iter()
                    .map(|obligation| execute::start(obligation, self))
                    .collect::<Result<_, _>>()?,
                record,
            },
            Compilation::NeedsFormulation {
                request,
                state,
                record,
            } => Offload::NeedsFormulation {
                request,
                state,
                record,
            },
        })
    }
}

/// Recognizes explicit structure in a task and lowers it without a model.
/// `None` means the structure is not this lowerer's.
pub trait StructuralLowerer: Send + Sync {
    fn lower(&self, task: &TaskState) -> Option<Result<Vec<Obligation>, FrontendError>>;
}

/// Lowers an operation DAG supplied under [`OPERATIONS_KEY`].
pub struct OperationDagLowerer;

impl StructuralLowerer for OperationDagLowerer {
    fn lower(&self, task: &TaskState) -> Option<Result<Vec<Obligation>, FrontendError>> {
        let operations = task.structured.get(OPERATIONS_KEY)?;
        let emission = serde_json::json!({ OPERATIONS_KEY: operations });
        Some(
            decompose::validate_operation_dag(&emission)
                .map(|operations| {
                    vec![Obligation {
                        id: format!("{}:structural", task.task_id),
                        origin: Stage::Structural,
                        grounding: Grounding {
                            objective: task.text.clone(),
                            sources: vec![format!("structured:{OPERATIONS_KEY}")],
                            ..Grounding::default()
                        },
                        operations,
                    }]
                })
                .map_err(FrontendError::Lowering),
        )
    }
}

/// A learned estimate that a task retrieval nominated is worth formulating.
/// `None` abstains.
pub trait OpportunityScorer: Send + Sync {
    fn score(&self, task: &TaskState, matches: &[CapabilityMatch]) -> Option<f64>;
}

/// Floors for each cascade stage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetectionPolicy {
    /// Minimum BM25 score for lexical retrieval to nominate a capability.
    pub lexical_floor: f32,
    /// A capability must also score at least this fraction of the best lexical
    /// score, so formulation sees only the strong candidates.
    pub relative_floor: f32,
    /// Minimum cosine similarity for an embedder to nominate a capability.
    pub semantic_floor: f32,
    /// A learned score below this passes the task.
    pub learned_floor: f64,
    /// At most this many capabilities are offered to formulation.
    pub max_capabilities: usize,
}

impl Default for DetectionPolicy {
    fn default() -> Self {
        Self {
            lexical_floor: 3.0,
            relative_floor: 0.5,
            semantic_floor: 0.75,
            learned_floor: 0.5,
            max_capabilities: 4,
        }
    }
}

/// The detection cascade and the lowering it leads to.
pub struct Frontend {
    index: CapabilityIndex,
    lowerers: Vec<Box<dyn StructuralLowerer>>,
    scorer: Option<Box<dyn OpportunityScorer>>,
    policy: DetectionPolicy,
}

impl Frontend {
    /// A frontend with the built-in structural lowerers and default detection floors.
    pub fn new(index: CapabilityIndex) -> Self {
        Self {
            index,
            lowerers: vec![Box::new(OperationDagLowerer)],
            scorer: None,
            policy: DetectionPolicy::default(),
        }
        .with_lowerer(Box::new(exact::ExactLowerer::Numeric))
        .with_lowerer(Box::new(exact::ExactLowerer::SetIntersection))
        .with_lowerer(Box::new(exact::ExactLowerer::ShortestPath))
        .with_lowerer(Box::new(exact::ExactLowerer::ConstraintCheck))
    }

    /// Add a host lowerer, tried after the ones already installed.
    pub fn with_lowerer(mut self, lowerer: Box<dyn StructuralLowerer>) -> Self {
        self.lowerers.push(lowerer);
        self
    }

    pub fn with_scorer(mut self, scorer: Box<dyn OpportunityScorer>) -> Self {
        self.scorer = Some(scorer);
        self
    }

    pub fn with_policy(mut self, policy: DetectionPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Run the detection cascade over `task`.
    ///
    /// # Errors
    ///
    /// [`FrontendError::Lowering`] or [`FrontendError::HostLowering`] when
    /// explicit structure is present but malformed, so the agent can correct
    /// it.
    pub fn compile(&self, task: &TaskState) -> Result<Compilation, FrontendError> {
        if let Some(lowered) = self.lowerers.iter().find_map(|l| l.lower(task)) {
            let record =
                DetectionRecord::new(task, Stage::Structural, Decision::Lower, vec![], None);
            return Ok(Compilation::Ready {
                obligations: lowered?,
                record,
            });
        }
        let matches = self.index.search(&task.text, &self.policy);
        if matches.is_empty() {
            let record =
                DetectionRecord::new(task, Stage::Retrieval, Decision::Pass, matches, None);
            return Ok(Compilation::Pass { record });
        }
        let score = self.scorer.as_ref().and_then(|s| s.score(task, &matches));
        let decided_by = if score.is_some() {
            Stage::Learned
        } else {
            Stage::Retrieval
        };
        if score.is_some_and(|s| s < self.policy.learned_floor) {
            let record = DetectionRecord::new(task, decided_by, Decision::Pass, matches, score);
            return Ok(Compilation::Pass { record });
        }
        let selected: Vec<OperationKind> = matches.iter().map(|m| m.kind.clone()).collect();
        let (prompt, output_schema) = self.index.formulation(task, &selected);
        let record = DetectionRecord::new(
            task,
            decided_by,
            Decision::Formulate,
            matches.clone(),
            score,
        );
        Ok(Compilation::NeedsFormulation {
            request: Box::new(FormulationRequest {
                task_id: task.task_id.clone(),
                capabilities: selected,
                prompt,
                output_schema,
            }),
            state: Box::new(FormulationState::new(task.clone(), matches)),
            record,
        })
    }

    /// [`Frontend::compile`], then run whatever is ready.
    ///
    /// # Errors
    ///
    /// As [`Frontend::compile`]. A malformed synthesis checkpoint also
    /// returns a typed execution-state error.
    pub fn offload(
        &self,
        task: &TaskState,
        runtime: &Runtime<'_>,
    ) -> Result<Offload, FrontendError> {
        self.compile(task)
            .and_then(|compilation| runtime.run(compilation))
    }

    /// [`Frontend::resume`], then run the lowered work.
    ///
    /// # Errors
    ///
    /// As [`Frontend::resume`]. A malformed synthesis checkpoint also
    /// returns a typed execution-state error.
    pub fn offload_resume(
        &self,
        state: &FormulationState,
        emission: &Value,
        runtime: &Runtime<'_>,
    ) -> Result<Offload, FrontendError> {
        self.resume(state, emission)
            .and_then(|compilation| runtime.run(compilation))
    }

    /// Accept the host model's emission for a formulation request.
    ///
    /// # Errors
    ///
    /// A changed or foreign-version state, an invalid DAG, a kind formulation
    /// did not offer, or malformed grounding fields.
    pub fn resume(
        &self,
        state: &FormulationState,
        emission: &Value,
    ) -> Result<Compilation, FrontendError> {
        state.verify()?;
        let task = &state.task;
        let record = |decision| {
            DetectionRecord::new(
                task,
                Stage::Formulation,
                decision,
                state.matches.clone(),
                None,
            )
        };
        if emission
            .get(OPERATIONS_KEY)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            return Ok(Compilation::Pass {
                record: record(Decision::Pass),
            });
        }
        let operations =
            decompose::validate_operation_dag(emission).map_err(FrontendError::Emission)?;
        if let Some(op) = operations.iter().find(|op| !state.admits(&op.kind)) {
            return Err(FrontendError::UnselectedKind {
                operation_id: op.operation_id.clone(),
                kind: op.kind.clone(),
            });
        }
        let grounding = Grounding {
            objective: task.text.clone(),
            interpretation: optional_string(emission, "objective")?,
            sources: vec!["formulation".into()],
            assumptions: strings(emission, "assumptions")?,
            ambiguities: strings(emission, "ambiguities")?,
            acceptance: strings(emission, "acceptance")?,
        };
        Ok(Compilation::Ready {
            obligations: vec![Obligation {
                id: format!("{}:formulated", task.task_id),
                origin: Stage::Formulation,
                grounding,
                operations,
            }],
            record: record(Decision::Lower),
        })
    }
}

fn optional_string(emission: &Value, field: &'static str) -> Result<Option<String>, FrontendError> {
    match emission.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(FrontendError::InvalidGrounding {
            field,
            expected: "a string",
        }),
    }
}

fn strings(emission: &Value, field: &'static str) -> Result<Vec<String>, FrontendError> {
    let invalid = FrontendError::InvalidGrounding {
        field,
        expected: "an array of strings",
    };
    match emission.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_string).ok_or(invalid.clone()))
            .collect(),
        Some(_) => Err(invalid),
    }
}
