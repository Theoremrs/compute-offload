//! Compute-offload planner: route exact work to CPU engines and spend model time
//! only on language.
//!
//! The core contract is small: decompose work into operations, consider cache,
//! CPU affordance, cheap model, and expensive model candidates, then choose the
//! cheapest executor that satisfies the declared quality floor. The trace is
//! replayable and carries the six axes from the reconciled plan: symbolic
//! offload, predicate pushdown, operator fusion, calibrated model cascade,
//! computation reuse, and verification offload.

pub mod frontier;
pub use frontier::{FrontierBindingKey, Precision};

pub mod binding;
pub mod budget;
pub mod budget_tree;
pub mod cache;
pub mod capabilities;
mod child;
pub mod conjunction;
pub mod context;
pub mod contracts;
pub mod corpus;
pub mod costs;
pub mod decompose;
pub mod enclosure;
pub mod episodes;
pub mod executors;
pub mod feedback;
pub mod frontend;
pub mod graph;
pub mod grounding;
pub mod incremental;
pub mod numeric;
#[cfg(feature = "query-rewrite")]
pub mod query_rewrite;
pub mod record;
pub mod recovery;
pub mod relational;
pub mod replan;
pub mod resumable;
mod storage;
pub mod verification;
pub mod workers;

pub use executors::learned::{
    BoundInputs, LearnedDomain, LearnedExecutor, LearnedOutput, LearnedRegistry, LearnedTransport,
};
pub use feedback::{Calibrator, DefaultCalibrator, Outcome};

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::graph::{
    label_propagation_communities, pagerank, paths_shortest_weighted, stable_hash, GraphSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const COMPUTE_OFFLOAD_FAMILY: &str = "compute_offload";
pub const COMPUTE_OFFLOAD_ROUTE_AFFORDANCE_ID: &str = "compute_offload.route_operation";
pub const COMPUTE_OFFLOAD_ENGINE_ID: &str = "compute-offload";

/// Note attached to a physical candidate whose cost came from the observed cost
/// store rather than a static default.
const OBSERVED_COST_NOTE: &str = "observed-cost";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OffloadAxis {
    SymbolicOffload,
    PredicatePushdown,
    OperatorFusion,
    ModelCascade,
    ComputationReuse,
    VerificationOffload,
    /// A rewrite produced by re-planning the remaining DAG from intermediate
    /// results, rather than committing to a plan fixed up front.
    OnlineReplan,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    PredicateFilter,
    /// Theorem-owned query; preserved as a distinct portable cost-history key.
    ContextQuery,
    /// Theorem-owned recall; preserved as a distinct portable cost-history key.
    ContextRecall,
    DatalogDerivation,
    ProbabilisticReliability,
    ConstraintCheck,
    ConstraintOptimize,
    GraphPageRank,
    GraphCommunity,
    GraphShortestPath,
    NeuralSynthesis,
    VerificationCheck,
    CodeSynthesisSurrogate,
    /// Host-sandboxed code execution. Its primary axis is symbolic offload, but
    /// no executor ships in this crate; a host provides one behind
    /// `executors::OperationExecutor`. Without an admitted host route, runtime
    /// execution reports unavailable; a planned model is not a code executor.
    CodeExec,
    /// Exact intersection of explicit admitted node-ID sets.
    SetIntersection,
    /// Exact common-neighbor sum of inverse log degree.
    AdamicAdar,
    /// Pure expression rewriting in an installed, versioned rule profile.
    EqualityRewrite,
    /// Bounded unary integer synthesis in a host-admitted cvc5 profile.
    UnarySynthesis,
    /// Exact binary rational arithmetic with declared units and representation.
    NumericCalculation,
}

impl OperationKind {
    pub fn primary_axis(&self) -> OffloadAxis {
        match self {
            Self::PredicateFilter | Self::ContextQuery | Self::ContextRecall => {
                OffloadAxis::PredicatePushdown
            }
            Self::NeuralSynthesis => OffloadAxis::ModelCascade,
            Self::VerificationCheck => OffloadAxis::VerificationOffload,
            Self::CodeSynthesisSurrogate => OffloadAxis::ComputationReuse,
            Self::DatalogDerivation
            | Self::ProbabilisticReliability
            | Self::ConstraintCheck
            | Self::ConstraintOptimize
            | Self::GraphPageRank
            | Self::GraphCommunity
            | Self::CodeExec
            | Self::GraphShortestPath
            | Self::SetIntersection
            | Self::AdamicAdar
            | Self::EqualityRewrite
            | Self::NumericCalculation
            | Self::UnarySynthesis => OffloadAxis::SymbolicOffload,
        }
    }

    fn is_filter(&self) -> bool {
        matches!(self, Self::PredicateFilter)
    }

    fn is_model_heavy(&self) -> bool {
        matches!(self, Self::NeuralSynthesis)
    }

    fn is_cpu_symbolic(&self) -> bool {
        matches!(
            self,
            Self::PredicateFilter
                | Self::DatalogDerivation
                | Self::ProbabilisticReliability
                | Self::ConstraintCheck
                | Self::ConstraintOptimize
                | Self::GraphPageRank
                | Self::GraphCommunity
                | Self::GraphShortestPath
                | Self::SetIntersection
                | Self::AdamicAdar
                | Self::NumericCalculation
                | Self::VerificationCheck
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorKind {
    Cache,
    CpuAffordance,
    CheapModel,
    ExpensiveModel,
    #[serde(rename = "verification_affordance")]
    Verification,
    Learned {
        executor_id: String,
        version: String,
    },
}

impl ExecutorKind {
    /// Source compatibility for the v0 exact verification arm.
    #[allow(non_upper_case_globals)]
    pub const VerificationAffordance: Self = Self::Verification;

    fn preference_rank(&self) -> u8 {
        match self {
            Self::Cache => 0,
            Self::CpuAffordance => 1,
            Self::Verification => 2,
            Self::Learned { .. } => 3,
            Self::CheapModel => 4,
            Self::ExpensiveModel => 5,
        }
    }

    fn is_model(&self) -> bool {
        matches!(self, Self::CheapModel | Self::ExpensiveModel)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CostEstimate {
    #[serde(default)]
    pub prompt_tokens: f64,
    #[serde(default)]
    pub completion_tokens: f64,
    #[serde(default)]
    pub gpu_seconds: f64,
    #[serde(default)]
    pub cpu_ms: f64,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub quality: f64,
}

impl CostEstimate {
    pub fn tokens(&self) -> f64 {
        self.prompt_tokens + self.completion_tokens
    }

    pub fn scaled_model_cost(mut self, factor: f64) -> Self {
        let factor = factor.max(0.0);
        self.prompt_tokens *= factor;
        self.completion_tokens *= factor;
        self.gpu_seconds *= factor;
        self
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct CostWeights {
    pub prompt_token: f64,
    pub completion_token: f64,
    pub gpu_second: f64,
    pub cpu_ms: f64,
    pub latency_ms: f64,
    #[serde(default = "default_injected_token")]
    pub injected_token: f64,
}

impl Default for CostWeights {
    fn default() -> Self {
        Self {
            prompt_token: 1.0,
            completion_token: 1.5,
            gpu_second: 50_000.0,
            cpu_ms: 0.01,
            latency_ms: 0.02,
            injected_token: 1.0,
        }
    }
}

impl CostWeights {
    pub fn weighted_cost(&self, cost: CostEstimate) -> f64 {
        cost.prompt_tokens * self.prompt_token
            + cost.completion_tokens * self.completion_token
            + cost.gpu_seconds * self.gpu_second
            + cost.cpu_ms * self.cpu_ms
            + cost.latency_ms * self.latency_ms
    }
}

/// Default token budget for an injected fact block. Facts beyond this
/// budget are dropped and `truncated` is set, so the injection cost the planner
/// prices stays bounded.
pub const DEFAULT_FACT_TOKEN_BUDGET: u64 = 800;

fn default_injected_token() -> f64 {
    1.0
}

/// A rough chars/4 estimate for raw fact text, not a bound on the rendered
/// request. Use a target tokenizer or an admitted bound for strict packing.
pub(crate) fn estimate_fact_tokens(text: &str) -> u64 {
    (text.trim().len() as f64 / 4.0).ceil() as u64
}

/// Canonical serialization of offloaded facts for injection into a synthesis
/// prompt. One fact per line, stable-sorted and deduplicated, then greedily
/// truncated to the facts that fit under `token_budget`. The injected token
/// count is recorded so the planner (`CostWeights::decide_injection`) and the
/// receipt can price the injection.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct FactBlock {
    pub facts: Vec<String>,
    pub injected_tokens: u64,
    pub truncated: bool,
    pub total_available: usize,
}

impl FactBlock {
    pub fn canonical(facts: impl IntoIterator<Item = String>, token_budget: u64) -> Self {
        let mut sorted: Vec<String> = facts
            .into_iter()
            .map(|fact| fact.trim().to_string())
            .filter(|fact| !fact.is_empty())
            .collect();
        sorted.sort();
        sorted.dedup();
        let total_available = sorted.len();
        let mut facts = Vec::new();
        let mut injected_tokens = 0u64;
        let mut truncated = false;
        for fact in sorted {
            let cost = estimate_fact_tokens(&fact) + 1; // +1 for the joining newline
            if injected_tokens + cost > token_budget {
                truncated = true;
                break;
            }
            injected_tokens += cost;
            facts.push(fact);
        }
        Self {
            facts,
            injected_tokens,
            truncated,
            total_available,
        }
    }

    /// The canonical one-fact-per-line string to inject into a prompt.
    pub fn render(&self) -> String {
        self.facts.join("\n")
    }
}

/// The offload-vs-pure decision for a mixed operation whose symbolic part can be
/// computed on CPU and injected into a downstream synthesis prompt. Offload
/// wins only when computing on CPU and paying to inject the facts is cheaper than
/// letting the model do the symbolic work in-prompt.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct InjectionDecision {
    pub offload: bool,
    pub offload_cost: f64,
    pub pure_cost: f64,
    pub injected_tokens: u64,
}

impl CostWeights {
    pub fn decide_injection(
        &self,
        cpu_cost: CostEstimate,
        injected_tokens: u64,
        residual_synthesis: CostEstimate,
        full_synthesis: CostEstimate,
    ) -> InjectionDecision {
        let offload_cost = self.weighted_cost(cpu_cost)
            + injected_tokens as f64 * self.injected_token
            + self.weighted_cost(residual_synthesis);
        let pure_cost = self.weighted_cost(full_synthesis);
        InjectionDecision {
            offload: offload_cost < pure_cost,
            offload_cost,
            pure_cost,
            injected_tokens,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PhysicalCandidate {
    pub executor: ExecutorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affordance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub cost: CostEstimate,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl PhysicalCandidate {
    pub fn cpu(affordance_id: impl Into<String>, cost: CostEstimate) -> Self {
        Self {
            executor: ExecutorKind::CpuAffordance,
            affordance_id: Some(affordance_id.into()),
            model_id: None,
            cost,
            notes: Vec::new(),
        }
    }

    pub fn model(executor: ExecutorKind, model_id: impl Into<String>, cost: CostEstimate) -> Self {
        Self {
            executor,
            affordance_id: None,
            model_id: Some(model_id.into()),
            cost,
            notes: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Operation {
    pub operation_id: String,
    pub kind: OperationKind,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_key: Value,
    #[serde(default)]
    pub estimated_rows: u64,
    #[serde(default = "default_selectivity")]
    pub selectivity: f64,
    #[serde(default)]
    pub quality_floor: f64,
    /// Explicit pre-dispatch quality policy. Absent keeps the v0 exploratory
    /// behavior: the floor is advisory and the best available route is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_policy: Option<contracts::QualityPolicy>,
    /// Declared interpretation dependencies (model, prompt/procedure version,
    /// output schema, extraction, scope, policy). Part of the cache identity.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub interpretation: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_key: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub candidates: Vec<PhysicalCandidate>,
}

impl Operation {
    pub fn new(operation_id: impl Into<String>, kind: OperationKind) -> Self {
        Self {
            operation_id: operation_id.into(),
            kind,
            description: String::new(),
            input_key: Value::Null,
            estimated_rows: 1,
            selectivity: 1.0,
            quality_floor: 0.0,
            quality_policy: None,
            interpretation: Value::Null,
            fusion_key: None,
            dependencies: Vec::new(),
            candidates: Vec::new(),
        }
    }

    pub fn with_candidate(mut self, candidate: PhysicalCandidate) -> Self {
        self.candidates.push(candidate);
        self
    }

    fn requires_local_execution(&self) -> bool {
        matches!(
            self.kind,
            OperationKind::EqualityRewrite | OperationKind::UnarySynthesis
        ) || executors::temporal::requested(self)
    }

    fn candidate_quality_floor(&self) -> f64 {
        let policy_minimum = match &self.quality_policy {
            Some(
                contracts::QualityPolicy::Require { minimum, .. }
                | contracts::QualityPolicy::PermitDegraded { minimum, .. },
            ) => f64::from(*minimum),
            _ => 0.0,
        };
        self.quality_floor.max(policy_minimum)
    }

    /// Only a binding to a filter's whole kept relation supplies row counts.
    /// Ordering edges, scalar bindings and arbitrary collections do not.
    fn filter_row_source(&self) -> Option<&str> {
        let (source, path) = binding::binding_parts(self.input_key.get("rows")?)?;
        (path == "/kept").then_some(source)
    }

    fn normalized(mut self) -> Self {
        if self.operation_id.trim().is_empty() {
            self.operation_id = stable_hash(json!({
                "kind": self.kind,
                "input_key": self.input_key
            }));
        }
        if self.estimated_rows == 0 {
            self.estimated_rows = 1;
        }
        self.selectivity = self.selectivity.clamp(0.0, 1.0);
        self.quality_floor = self.quality_floor.clamp(0.0, 1.0);
        self.dependencies = clean_strings(self.dependencies);
        if executors::temporal::requested(&self) {
            self.candidates = vec![temporal_candidate(&self)];
        } else if self.kind == OperationKind::EqualityRewrite {
            self.candidates = vec![PhysicalCandidate::cpu(
                executors::equality::AFFORDANCE_ID,
                CostEstimate {
                    cpu_ms: 5.0,
                    latency_ms: 20.0,
                    ..CostEstimate::default()
                },
            )];
        } else if self.kind == OperationKind::UnarySynthesis {
            self.candidates = vec![PhysicalCandidate::cpu(
                executors::sygus::AFFORDANCE_ID,
                executors::sygus::planned_cost(&self.input_key),
            )];
        } else if self.candidates.is_empty() {
            self.candidates = default_candidates(&self);
        }
        self
    }
}

fn default_selectivity() -> f64 {
    1.0
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PlannerConfig {
    #[serde(default)]
    pub graph_version: u64,
    #[serde(default)]
    pub cost_weights: CostWeights,
    /// Hypothetical follow-on cost ratio for fusion proposals. Never applied
    /// to a route's selected cost or budget without an executed batch.
    #[serde(default = "default_fusion_follow_on_cost_ratio")]
    pub fusion_follow_on_cost_ratio: f64,
    /// When present, candidate costs with at least `min_samples` observations are
    /// replaced by the observed estimate, and the ledger records the source.
    #[serde(default)]
    pub observed_costs: Option<costs::ObservedCostStore>,
    /// Enforceable allowances for this run. Absent means the host enforces no
    /// budget here; the run records reservations as unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<budget::BudgetLimits>,
    /// Opt-in synthesis prompt admission; persisted without host counters.
    #[serde(default, skip_serializing_if = "context::PromptPolicy::is_legacy")]
    pub prompt_policy: context::PromptPolicy,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            graph_version: 0,
            cost_weights: CostWeights::default(),
            fusion_follow_on_cost_ratio: default_fusion_follow_on_cost_ratio(),
            observed_costs: None,
            budget: None,
            prompt_policy: context::PromptPolicy::Legacy,
        }
    }
}

fn default_fusion_follow_on_cost_ratio() -> f64 {
    0.35
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct InMemoryComputationCache {
    pub entries: BTreeMap<String, CachedComputation>,
}

impl InMemoryComputationCache {
    pub fn put(
        &mut self,
        operation: &Operation,
        graph_version: u64,
        value: Value,
        provenance: Value,
    ) -> CachedComputation {
        let entry = Self::entry_for(
            &operation.clone().normalized(),
            graph_version,
            CacheMaintenance::Versioned,
            value,
            provenance,
        );
        self.insert_new(entry)
    }

    /// Store a producing receipt verbatim: value, quality, evidence class,
    /// quality reports and coverage all travel with the entry.
    pub fn put_receipt(
        &mut self,
        operation: &Operation,
        graph_version: u64,
        receipt: &executors::ExecutionReceipt,
    ) -> CachedComputation {
        let entry = Self::entry_from_receipt(operation, graph_version, receipt);
        self.insert_entry(entry.clone());
        entry
    }

    pub(crate) fn entry_from_receipt(
        operation: &Operation,
        graph_version: u64,
        receipt: &executors::ExecutionReceipt,
    ) -> CachedComputation {
        let mut entry = Self::entry_for(
            &operation.clone().normalized(),
            graph_version,
            CacheMaintenance::Versioned,
            receipt.output.clone(),
            json!({"source_receipt": receipt.receipt_hash}),
        );
        entry.quality = Some(receipt.cost.quality);
        entry.evidence = receipt.evidence.clone();
        entry.coverage = receipt.coverage.clone();
        entry.quality_reports = receipt.quality_reports.clone();
        entry.source_receipt = Some(receipt.receipt_hash.clone());
        entry
    }

    pub fn put_maintained(
        &mut self,
        operation: &Operation,
        graph_version: u64,
        value: Value,
        provenance: Value,
    ) -> CachedComputation {
        let mut entry = self.put(operation, graph_version, value, provenance);
        entry.maintenance = CacheMaintenance::MaintainedDelta;
        self.insert_entry(entry.clone());
        entry
    }

    fn insert_new(&mut self, entry: CachedComputation) -> CachedComputation {
        self.insert_entry(entry.clone());
        entry
    }

    fn entry_for(
        operation: &Operation,
        graph_version: u64,
        maintenance: CacheMaintenance,
        value: Value,
        provenance: Value,
    ) -> CachedComputation {
        CachedComputation {
            cache_key: cache_key_for_operation(operation),
            operation_id: operation.operation_id.clone(),
            operation_kind: operation.kind.clone(),
            input_hash: stable_hash(&operation.input_key),
            graph_version,
            maintenance,
            value,
            provenance,
            quality: None,
            evidence: Vec::new(),
            coverage: None,
            quality_reports: Vec::new(),
            source_receipt: None,
        }
    }

    pub fn insert_entry(&mut self, entry: CachedComputation) {
        self.entries.insert(entry.cache_key.clone(), entry);
    }

    /// A declared operation can identify a runtime replay only when it has
    /// no upstream inputs. Dependency receipts can change payload, context
    /// or evidence without changing the declared operation or graph revision.
    pub(crate) fn lookup_for_execution(
        &self,
        operation: &Operation,
        graph_version: u64,
    ) -> CacheLookup {
        if operation.dependencies.is_empty() {
            self.lookup(operation, graph_version)
        } else {
            CacheLookup {
                status: CacheLookupStatus::Miss,
                entry: None,
            }
        }
    }

    pub fn lookup(&self, operation: &Operation, graph_version: u64) -> CacheLookup {
        let key = cache_key_for_operation(operation);
        match self.entries.get(&key).cloned() {
            Some(entry) if entry.graph_version == graph_version => CacheLookup {
                status: CacheLookupStatus::Fresh,
                entry: Some(entry),
            },
            Some(entry) => CacheLookup {
                status: CacheLookupStatus::Stale,
                entry: Some(entry),
            },
            None => CacheLookup {
                status: CacheLookupStatus::Miss,
                entry: None,
            },
        }
    }

    pub fn migrate_maintained_delta(
        &mut self,
        operation: &Operation,
        graph_version: u64,
        value: Value,
        provenance: Value,
    ) -> Option<CachedComputation> {
        let key = cache_key_for_operation(operation);
        let entry = self.entries.get_mut(&key)?;
        if entry.maintenance != CacheMaintenance::MaintainedDelta {
            return None;
        }
        entry.graph_version = graph_version;
        entry.value = value;
        entry.provenance = provenance;
        Some(entry.clone())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CachedComputation {
    pub cache_key: String,
    pub operation_id: String,
    pub operation_kind: OperationKind,
    pub input_hash: String,
    pub graph_version: u64,
    #[serde(default)]
    pub maintenance: CacheMaintenance,
    pub value: Value,
    #[serde(default)]
    pub provenance: Value,
    /// Quality recorded by the producing receipt. Absent legacy entries carry
    /// no quality claim; a hit never invents 1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<contracts::EvidenceClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<contracts::Coverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quality_reports: Vec<contracts::QualityEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_receipt: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMaintenance {
    #[default]
    Versioned,
    MaintainedDelta,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheLookupStatus {
    Fresh,
    Stale,
    Miss,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CacheLookup {
    pub status: CacheLookupStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<CachedComputation>,
}

/// Cache identity covers the operation semantics, its resolved-or-declared
/// input, the declared interpretation dependencies and the quality policy.
/// Two operations that differ only in ID share an entry; a changed model,
/// prompt version, schema, extraction or scope does not.
pub fn cache_key_for_operation(operation: &Operation) -> String {
    stable_hash(json!({
        "kind": operation.kind,
        "input": operation.input_key,
        "interpretation": operation.interpretation,
        "quality_policy": operation.quality_policy,
    }))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OperationPlanner {
    #[serde(skip)]
    pub runtime: executors::learned::PlannerRuntime,
    pub config: PlannerConfig,
    #[serde(default)]
    pub cache: InMemoryComputationCache,
}

impl OperationPlanner {
    pub fn new(config: PlannerConfig) -> Self {
        Self {
            config,
            cache: InMemoryComputationCache::default(),
            runtime: executors::learned::PlannerRuntime::default(),
        }
    }

    /// Supply the host tokenizers referenced by a strict prompt policy.
    pub fn with_counters(mut self, counters: context::TokenCounters) -> Self {
        self.runtime.counters = counters;
        self
    }

    pub fn with_calibrator(mut self, calibrator: Arc<dyn Calibrator>) -> Self {
        self.runtime.calibrator = calibrator;
        self
    }

    pub fn with_learned_registry(mut self, registry: LearnedRegistry) -> Self {
        self.runtime.registry = registry;
        self
    }

    pub fn with_cache(mut self, cache: InMemoryComputationCache) -> Self {
        self.cache = cache;
        self
    }

    pub fn plan(&self, operations: Vec<Operation>) -> OffloadPlan {
        self.plan_with_filter_rows(operations, BTreeMap::new())
    }

    fn plan_with_filter_rows(
        &self,
        operations: Vec<Operation>,
        mut filter_rows: BTreeMap<String, u64>,
    ) -> OffloadPlan {
        let mut original = executors::with_binding_dependencies(operations)
            .into_iter()
            .map(Operation::normalized)
            .collect::<Vec<_>>();
        if let Some(store) = self.config.observed_costs.as_ref() {
            for operation in &mut original {
                apply_observed_costs(operation, store);
            }
        }
        let ordered = reorder_for_pushdown(original.clone());
        let mut rewrites = Vec::new();
        if ordered_ids(&ordered) != ordered_ids(&original) {
            rewrites.push(PlannerRewrite {
                axis: OffloadAxis::PredicatePushdown,
                description:
                    "cheap predicate filters moved before model-heavy operations where dependencies allow"
                        .to_string(),
                operation_ids: ordered_ids(&ordered),
            });
        }

        let mut steps = Vec::with_capacity(ordered.len());
        let mut totals = CostSummary::default();

        for operation in ordered {
            let input_rows = operation
                .filter_row_source()
                .and_then(|source| filter_rows.get(source).copied())
                .unwrap_or(operation.estimated_rows);
            let step = self.plan_step(operation, input_rows);
            if step.operation.kind.is_filter() {
                filter_rows.insert(
                    step.operation.operation_id.clone(),
                    step.output_rows_estimate,
                );
            }
            if let Some(rewrite) =
                fusion_proposal(steps.last(), &step, self.config.fusion_follow_on_cost_ratio)
            {
                rewrites.push(rewrite);
            }
            totals.add(step.baseline.cost, step.selected.cost);
            steps.push(step);
        }

        OffloadPlan {
            graph_version: self.config.graph_version,
            steps,
            rewrites,
            totals,
        }
    }

    /// Select a route using the cardinality of this operation's input only.
    fn plan_step(&self, operation: Operation, input_rows: u64) -> PlannedOperation {
        let cache_lookup = self
            .cache
            .lookup_for_execution(&operation, self.config.graph_version);
        let baseline = baseline_candidate(&operation);
        let row_factor = row_factor_for_operation(&operation, input_rows.max(1) as f64);
        let selected = self.choose_candidate(&operation, &cache_lookup, row_factor);
        let unavailable =
            executors::temporal::requested(&operation) && !executors::temporal::ARIES_AVAILABLE;
        let quality_floor_met = !unavailable
            && selected.cost.quality + f64::EPSILON >= operation.candidate_quality_floor();
        let blocked = (!unavailable)
            .then(|| quality_block(&operation, &selected))
            .flatten();
        let output_rows = if operation.kind.is_filter() {
            (input_rows as f64 * operation.selectivity).ceil().max(1.0) as u64
        } else {
            input_rows
        };
        let cost_source = if selected.notes.iter().any(|note| note == OBSERVED_COST_NOTE) {
            CostSource::Observed
        } else {
            CostSource::StaticDefault
        };
        let ledger_entry = LedgerEntry::from_decision(
            &operation,
            &baseline,
            &selected,
            self.config.graph_version,
            cost_source,
        );
        PlannedOperation {
            operation,
            baseline,
            selected,
            cache_status: cache_lookup.status,
            output_rows_estimate: output_rows,
            quality_floor_met,
            blocked,
            ledger_entry,
        }
    }

    fn choose_candidate(
        &self,
        operation: &Operation,
        cache_lookup: &CacheLookup,
        row_factor: f64,
    ) -> PhysicalCandidate {
        // Normalization supplies the only permissible route for this request
        // and cost observation can refine it before selection.
        if operation.requires_local_execution() {
            return operation.candidates[0].clone();
        }
        let mut candidates = self.eligible_declared_candidates(operation);
        if !operation.dependencies.is_empty() {
            candidates.retain(|candidate| candidate.executor != ExecutorKind::Cache);
        }
        candidates.extend(self.learned_candidates(operation, &candidates));
        if let Some(candidate) = cache_candidate(cache_lookup) {
            candidates.push(candidate);
        }
        candidates
            .into_iter()
            .map(|mut candidate| {
                if candidate.executor.is_model() {
                    candidate.cost = candidate.cost.scaled_model_cost(row_factor);
                }
                candidate
            })
            .min_by(|left, right| self.compare_candidates(operation, left, right))
            .unwrap_or_else(|| baseline_candidate(operation))
    }

    /// Declared candidates with learned arms filtered by registration,
    /// acceptance and calibrated floor, then calibrated in place.
    fn eligible_declared_candidates(&self, operation: &Operation) -> Vec<PhysicalCandidate> {
        operation
            .candidates
            .iter()
            .filter_map(|candidate| self.admit_declared_candidate(operation, candidate))
            .collect()
    }

    /// A declared learned arm is admitted on the lower of what the plan claims
    /// and the registered arm's own validation prior, so a plan can lower an
    /// arm's quality but never raise it past the floor. Others pass unchanged.
    fn admit_declared_candidate(
        &self,
        operation: &Operation,
        candidate: &PhysicalCandidate,
    ) -> Option<PhysicalCandidate> {
        let ExecutorKind::Learned {
            executor_id,
            version,
        } = &candidate.executor
        else {
            return Some(candidate.clone());
        };
        if executors::learned::was_handed_off(operation, executor_id, version) {
            return None;
        }
        let executor = self
            .runtime
            .registry
            .get(executor_id, version)
            .filter(|executor| executor.accepts(operation))?;
        let claimed = candidate
            .cost
            .quality
            .min(executor.prior_confidence(operation));
        if !claimed.is_finite() {
            return None;
        }
        let fitness = self
            .runtime
            .calibrator
            .fitness(&candidate.executor, claimed);
        (fitness + f64::EPSILON >= operation.candidate_quality_floor()).then(|| {
            let mut admitted = candidate.clone();
            admitted.cost.quality = fitness;
            admitted
        })
    }

    /// Registered learned executors that accept the operation and meet the
    /// floor on their validation-set prior, without speculative inference.
    fn learned_candidates(
        &self,
        operation: &Operation,
        declared: &[PhysicalCandidate],
    ) -> Vec<PhysicalCandidate> {
        let mut learned = Vec::new();
        for executor in self.runtime.registry.candidates(operation) {
            let kind = ExecutorKind::Learned {
                executor_id: executor.id().into(),
                version: executor.version().into(),
            };
            if declared.iter().any(|candidate| candidate.executor == kind) {
                continue;
            }
            let raw = executor.prior_confidence(operation);
            let fitness = self.runtime.calibrator.fitness(&kind, raw);
            if raw.is_finite()
                && fitness.is_finite()
                && fitness + f64::EPSILON >= operation.candidate_quality_floor()
                && !executors::learned::was_handed_off(operation, executor.id(), executor.version())
            {
                learned.push(PhysicalCandidate {
                    executor: kind,
                    affordance_id: None,
                    model_id: None,
                    cost: CostEstimate {
                        quality: fitness,
                        ..executor.estimated_cost(operation)
                    },
                    notes: vec!["calibrated-learned-executor".into()],
                });
            }
        }
        learned
    }

    fn compare_candidates(
        &self,
        operation: &Operation,
        left: &PhysicalCandidate,
        right: &PhysicalCandidate,
    ) -> Ordering {
        let floor = operation.candidate_quality_floor();
        let left_meets = left.cost.quality + f64::EPSILON >= floor;
        let right_meets = right.cost.quality + f64::EPSILON >= floor;
        match (left_meets, right_meets) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => right
                .cost
                .quality
                .partial_cmp(&left.cost.quality)
                .unwrap_or(Ordering::Equal)
                .then_with(|| {
                    let left_cost = self.config.cost_weights.weighted_cost(left.cost);
                    let right_cost = self.config.cost_weights.weighted_cost(right.cost);
                    left_cost
                        .partial_cmp(&right_cost)
                        .unwrap_or(Ordering::Equal)
                })
                .then_with(|| {
                    left.executor
                        .preference_rank()
                        .cmp(&right.executor.preference_rank())
                }),
            _ => {
                let left_cost = self.config.cost_weights.weighted_cost(left.cost);
                let right_cost = self.config.cost_weights.weighted_cost(right.cost);
                left_cost
                    .partial_cmp(&right_cost)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| {
                        left.executor
                            .preference_rank()
                            .cmp(&right.executor.preference_rank())
                    })
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OffloadPlan {
    pub graph_version: u64,
    pub steps: Vec<PlannedOperation>,
    pub rewrites: Vec<PlannerRewrite>,
    pub totals: CostSummary,
}

impl OffloadPlan {
    pub fn ledger_entries(&self) -> Vec<LedgerEntry> {
        self.steps
            .iter()
            .map(|step| step.ledger_entry.clone())
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PlannedOperation {
    pub operation: Operation,
    pub baseline: PhysicalCandidate,
    pub selected: PhysicalCandidate,
    pub cache_status: CacheLookupStatus,
    pub output_rows_estimate: u64,
    pub quality_floor_met: bool,
    /// Present when an explicit `require` policy has no eligible route. The
    /// runtime must not dispatch this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<QualityBlock>,
    pub ledger_entry: LedgerEntry,
}

/// Why a step was refused before dispatch under an explicit quality policy.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct QualityBlock {
    pub metric: String,
    pub minimum: f64,
    pub best_available_quality: f64,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PlannerRewrite {
    pub axis: OffloadAxis,
    pub description: String,
    pub operation_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CostSummary {
    pub baseline_prompt_tokens: f64,
    pub baseline_completion_tokens: f64,
    pub baseline_gpu_seconds: f64,
    pub selected_prompt_tokens: f64,
    pub selected_completion_tokens: f64,
    pub selected_gpu_seconds: f64,
    pub selected_cpu_ms: f64,
    pub tokens_saved: f64,
    pub gpu_seconds_saved: f64,
}

impl CostSummary {
    fn add(&mut self, baseline: CostEstimate, selected: CostEstimate) {
        self.baseline_prompt_tokens += baseline.prompt_tokens;
        self.baseline_completion_tokens += baseline.completion_tokens;
        self.baseline_gpu_seconds += baseline.gpu_seconds;
        self.selected_prompt_tokens += selected.prompt_tokens;
        self.selected_completion_tokens += selected.completion_tokens;
        self.selected_gpu_seconds += selected.gpu_seconds;
        self.selected_cpu_ms += selected.cpu_ms;
        self.tokens_saved = (self.baseline_prompt_tokens + self.baseline_completion_tokens
            - self.selected_prompt_tokens
            - self.selected_completion_tokens)
            .max(0.0);
        self.gpu_seconds_saved = (self.baseline_gpu_seconds - self.selected_gpu_seconds).max(0.0);
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct OffloadLedger {
    pub entries: Vec<LedgerEntry>,
}

impl OffloadLedger {
    pub fn record_plan(&mut self, plan: &OffloadPlan) {
        self.entries.extend(plan.ledger_entries());
    }

    pub fn totals(&self) -> CostSummary {
        let mut totals = CostSummary::default();
        for entry in &self.entries {
            totals.baseline_prompt_tokens += entry.baseline.prompt_tokens;
            totals.baseline_completion_tokens += entry.baseline.completion_tokens;
            totals.baseline_gpu_seconds += entry.baseline.gpu_seconds;
            totals.selected_prompt_tokens += entry.selected.prompt_tokens;
            totals.selected_completion_tokens += entry.selected.completion_tokens;
            totals.selected_gpu_seconds += entry.selected.gpu_seconds;
            totals.selected_cpu_ms += entry.selected.cpu_ms;
        }
        totals.tokens_saved = (totals.baseline_prompt_tokens + totals.baseline_completion_tokens
            - totals.selected_prompt_tokens
            - totals.selected_completion_tokens)
            .max(0.0);
        totals.gpu_seconds_saved =
            (totals.baseline_gpu_seconds - totals.selected_gpu_seconds).max(0.0);
        totals
    }
}

/// Where a cost estimate came from. Rides every [`LedgerEntry`] once D4 lands,
/// so a receipt never hides whether its numbers are invented or observed.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    #[default]
    StaticDefault,
    Observed,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LedgerEntry {
    pub ledger_id: String,
    pub graph_version: u64,
    pub operation_id: String,
    pub axis: OffloadAxis,
    pub selected_executor: ExecutorKind,
    pub baseline: CostEstimate,
    pub selected: CostEstimate,
    pub tokens_saved: f64,
    pub gpu_seconds_saved: f64,
    #[serde(default)]
    pub cost_source: CostSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injection_decision: Option<InjectionDecision>,
}

impl LedgerEntry {
    fn from_decision(
        operation: &Operation,
        baseline: &PhysicalCandidate,
        selected: &PhysicalCandidate,
        graph_version: u64,
        cost_source: CostSource,
    ) -> Self {
        let tokens_saved = (baseline.cost.tokens() - selected.cost.tokens()).max(0.0);
        let gpu_seconds_saved = (baseline.cost.gpu_seconds - selected.cost.gpu_seconds).max(0.0);
        let payload = json!({
            "graph_version": graph_version,
            "operation_id": operation.operation_id,
            "selected": selected.executor,
            "tokens_saved": tokens_saved,
            "gpu_seconds_saved": gpu_seconds_saved
        });
        Self {
            ledger_id: stable_hash(payload),
            graph_version,
            operation_id: operation.operation_id.clone(),
            axis: operation.kind.primary_axis(),
            selected_executor: selected.executor.clone(),
            baseline: baseline.cost,
            selected: selected.cost,
            tokens_saved,
            gpu_seconds_saved,
            cost_source,
            injection_decision: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CalibrationSample {
    pub raw_score: f64,
    pub observed_success: bool,
    #[serde(default = "default_weight")]
    pub weight: f64,
}

impl CalibrationSample {
    fn is_usable(&self) -> bool {
        self.raw_score.is_finite() && self.weight.is_finite() && self.weight > 0.0
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct CalibrationPoint {
    pub min_score: f64,
    pub max_score: f64,
    pub calibrated_probability: f64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct IsotonicCalibrator {
    pub points: Vec<CalibrationPoint>,
}

impl IsotonicCalibrator {
    pub fn fit(samples: &[CalibrationSample]) -> Self {
        let mut sorted: Vec<_> = samples.iter().filter(|sample| sample.is_usable()).collect();
        sorted.sort_by(|a, b| {
            a.raw_score
                .total_cmp(&b.raw_score)
                .then_with(|| a.weight.total_cmp(&b.weight))
                .then_with(|| a.observed_success.cmp(&b.observed_success))
        });

        // A common positive scale leaves the fit unchanged while preventing a
        // block's weight or weighted successes from overflowing on addition.
        let count = sorted.len() as f64;
        let weight_scale = if sorted
            .iter()
            .any(|sample| sample.weight > 0.5 * (f64::MAX / count))
        {
            0.5 / count
        } else {
            1.0
        };
        let mut blocks: Vec<IsotonicBlock> = Vec::new();
        for ties in sorted.chunk_by(|left, right| left.raw_score == right.raw_score) {
            let mut block = IsotonicBlock {
                min_score: ties[0].raw_score,
                max_score: ties[0].raw_score,
                weight: 0.0,
                weighted_success: 0.0,
            };
            for sample in ties {
                let weight = (sample.weight * weight_scale).max(f64::from_bits(1));
                block.weight += weight;
                if sample.observed_success {
                    block.weighted_success += weight;
                }
            }
            blocks.push(block);
            while blocks.len() >= 2 {
                let last = blocks.len() - 1;
                if blocks[last - 1].mean() <= blocks[last].mean() {
                    break;
                }
                let right = blocks.pop().expect("right block");
                let left = blocks.pop().expect("left block");
                blocks.push(left.merge(right));
            }
        }

        Self {
            points: blocks
                .into_iter()
                .map(|block| CalibrationPoint {
                    min_score: block.min_score,
                    max_score: block.max_score,
                    calibrated_probability: block.mean().clamp(0.0, 1.0),
                })
                .collect(),
        }
    }

    pub fn predict(&self, raw_score: f64) -> f64 {
        if !raw_score.is_finite() {
            return 0.0;
        }
        if self.points.is_empty() {
            return raw_score.clamp(0.0, 1.0);
        }
        for point in &self.points {
            if raw_score <= point.max_score {
                return point.calibrated_probability;
            }
        }
        self.points
            .last()
            .map(|point| point.calibrated_probability)
            .unwrap_or_else(|| raw_score.clamp(0.0, 1.0))
    }
}

#[derive(Clone, Copy, Debug)]
struct IsotonicBlock {
    min_score: f64,
    max_score: f64,
    weight: f64,
    weighted_success: f64,
}

impl IsotonicBlock {
    fn mean(&self) -> f64 {
        if self.weight <= 0.0 {
            0.0
        } else {
            self.weighted_success / self.weight
        }
    }

    fn merge(self, other: Self) -> Self {
        Self {
            min_score: self.min_score.min(other.min_score),
            max_score: self.max_score.max(other.max_score),
            weight: self.weight + other.weight,
            weighted_success: self.weighted_success + other.weighted_success,
        }
    }
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ModelCandidate {
    pub model_id: String,
    pub raw_confidence: f64,
    pub cost: CostEstimate,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CascadeDecision {
    pub selected_model_id: String,
    pub selected_cost: CostEstimate,
    pub calibrated_confidence: f64,
    pub escalated_models: Vec<String>,
    pub quality_floor_met: bool,
    /// The version of the calibrator that produced this decision, so a replay
    /// knows exactly which calibration was in effect.
    #[serde(default)]
    pub calibrator_version: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CascadeRouter {
    pub calibrator: IsotonicCalibrator,
    #[serde(default)]
    pub weights: CostWeights,
    /// Version of the calibrator, stamped onto every decision for replay.
    #[serde(default)]
    pub calibrator_version: u64,
}

impl CascadeRouter {
    pub fn route(
        &self,
        candidates: &[ModelCandidate],
        quality_floor: f64,
    ) -> Option<CascadeDecision> {
        let mut ordered: Vec<_> = candidates
            .iter()
            .filter(|candidate| candidate.raw_confidence.is_finite())
            .cloned()
            .collect();
        ordered.sort_by(|left, right| {
            self.weights
                .weighted_cost(left.cost)
                .partial_cmp(&self.weights.weighted_cost(right.cost))
                .unwrap_or(Ordering::Equal)
                .then_with(|| left.model_id.cmp(&right.model_id))
        });
        let mut escalated = Vec::new();
        let mut fallback: Option<(ModelCandidate, f64)> = None;
        for candidate in ordered {
            let calibrated = self.calibrator.predict(candidate.raw_confidence);
            let quality_floor_met = calibrated + f64::EPSILON >= quality_floor;
            if quality_floor_met {
                return Some(CascadeDecision {
                    selected_model_id: candidate.model_id,
                    selected_cost: candidate.cost,
                    calibrated_confidence: calibrated,
                    escalated_models: escalated,
                    quality_floor_met: true,
                    calibrator_version: self.calibrator_version,
                });
            }
            escalated.push(candidate.model_id.clone());
            if fallback
                .as_ref()
                .map(|(_, current)| calibrated > *current)
                .unwrap_or(true)
            {
                fallback = Some((candidate, calibrated));
            }
        }
        fallback.map(|(candidate, calibrated)| CascadeDecision {
            selected_model_id: candidate.model_id,
            selected_cost: candidate.cost,
            calibrated_confidence: calibrated,
            escalated_models: escalated,
            quality_floor_met: false,
            calibrator_version: self.calibrator_version,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RequiredEdge {
    pub from_id: String,
    pub edge_type: String,
    pub to_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClaimCheck {
    pub claim_id: String,
    #[serde(default)]
    pub required_node_ids: Vec<String>,
    #[serde(default)]
    pub required_edges: Vec<RequiredEdge>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VerificationIssue {
    pub claim_id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VerificationReceipt {
    pub receipt_hash: String,
    pub graph_version: u64,
    pub passed: bool,
    pub checked_claims: usize,
    pub issues: Vec<VerificationIssue>,
}

pub fn verify_claims_against_graph(
    snapshot: &GraphSnapshot,
    checks: &[ClaimCheck],
) -> VerificationReceipt {
    let (checked_claims, issues) = match validate_claim_obligations(checks) {
        Ok(()) => (checks.len(), graph_verification_issues(snapshot, checks)),
        Err(issue) => (0, vec![issue]),
    };
    let passed = issues.is_empty();
    let receipt_hash = stable_hash(json!({
        "snapshot": snapshot,
        "checks": checks,
        "passed": passed,
        "checked_claims": checked_claims,
        "issues": issues
    }));
    VerificationReceipt {
        receipt_hash,
        graph_version: snapshot.version,
        passed,
        checked_claims,
        issues,
    }
}

fn validate_claim_obligations(checks: &[ClaimCheck]) -> Result<(), VerificationIssue> {
    if checks.is_empty() {
        return Err(VerificationIssue {
            claim_id: String::new(),
            reason: "at least one structural obligation is required".into(),
        });
    }
    let mut ids = BTreeSet::new();
    for check in checks {
        if let Some(reason) = claim_obligation_issue(check, &mut ids) {
            return Err(VerificationIssue {
                claim_id: check.claim_id.clone(),
                reason: reason.into(),
            });
        }
    }
    Ok(())
}

/// Why one claim's obligation is malformed, given the claim IDs seen so far.
fn claim_obligation_issue<'a>(
    check: &'a ClaimCheck,
    ids: &mut BTreeSet<&'a str>,
) -> Option<&'static str> {
    if is_blank(&check.claim_id) || !ids.insert(check.claim_id.as_str()) {
        Some("claim IDs must be nonempty and unique")
    } else if check.required_node_ids.is_empty() && check.required_edges.is_empty() {
        Some("claim has no structural obligation")
    } else if requires_blank_identity(check) {
        Some("required node and edge identities must be nonempty")
    } else {
        None
    }
}

fn requires_blank_identity(check: &ClaimCheck) -> bool {
    check.required_node_ids.iter().any(|id| is_blank(id))
        || check.required_edges.iter().any(|edge| {
            is_blank(&edge.from_id) || is_blank(&edge.edge_type) || is_blank(&edge.to_id)
        })
}

fn is_blank(value: &str) -> bool {
    value.trim().is_empty()
}

fn graph_verification_issues(
    snapshot: &GraphSnapshot,
    checks: &[ClaimCheck],
) -> Vec<VerificationIssue> {
    let node_ids = snapshot
        .nodes
        .iter()
        .filter(|node| !node.tombstone)
        .map(|node| node.id.as_str())
        .collect::<BTreeSet<_>>();
    let edge_keys = snapshot
        .edges
        .iter()
        .filter(|edge| {
            !edge.tombstone
                && node_ids.contains(edge.from_id.as_str())
                && node_ids.contains(edge.to_id.as_str())
        })
        .map(|edge| {
            (
                edge.from_id.as_str(),
                edge.edge_type.as_str(),
                edge.to_id.as_str(),
            )
        })
        .collect::<BTreeSet<_>>();

    let mut issues = Vec::new();
    for check in checks {
        for required in &check.required_node_ids {
            if !node_ids.contains(required.as_str()) {
                issues.push(VerificationIssue {
                    claim_id: check.claim_id.clone(),
                    reason: format!("missing required node {required}"),
                });
            }
        }
        for required in &check.required_edges {
            let key = (
                required.from_id.as_str(),
                required.edge_type.as_str(),
                required.to_id.as_str(),
            );
            if !edge_keys.contains(&key) {
                issues.push(VerificationIssue {
                    claim_id: check.claim_id.clone(),
                    reason: format!(
                        "missing required edge {} -{}-> {}",
                        required.from_id, required.edge_type, required.to_id
                    ),
                });
            }
        }
    }

    issues
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum GraphAffordanceRequest {
    PageRank {
        #[serde(default = "default_pagerank_damping")]
        damping: f64,
        #[serde(default = "default_max_iter")]
        max_iter: usize,
        #[serde(default = "default_tolerance")]
        tolerance: f64,
    },
    Communities,
    ShortestPath {
        source: String,
        target: String,
        #[serde(default = "default_max_depth")]
        max_depth: usize,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct GraphAffordanceReceipt {
    pub receipt_hash: String,
    pub affordance_id: String,
    pub graph_version: u64,
    pub input_hash: String,
    pub payload: Value,
    pub cost: CostEstimate,
}

pub struct GraphAffordanceEngine;

impl GraphAffordanceEngine {
    pub fn run(
        snapshot: &GraphSnapshot,
        request: GraphAffordanceRequest,
    ) -> GraphAffordanceReceipt {
        let input_hash = stable_hash(json!({
            "graph_version": snapshot.version,
            "request": request
        }));
        let (affordance_id, payload) = match request {
            GraphAffordanceRequest::PageRank {
                damping,
                max_iter,
                tolerance,
            } => (
                "graph.pagerank".to_string(),
                json!({
                    "scores": pagerank(&snapshot.edges, damping, max_iter, tolerance),
                }),
            ),
            GraphAffordanceRequest::Communities => {
                let (communities, modularity) = label_propagation_communities(&snapshot.edges);
                (
                    "graph.communities".to_string(),
                    json!({
                        "communities": communities,
                        "modularity": modularity,
                    }),
                )
            }
            GraphAffordanceRequest::ShortestPath {
                source,
                target,
                max_depth,
            } => {
                let found = paths_shortest_weighted(&snapshot.edges, &source, &target, max_depth);
                (
                    "graph.shortest_path".to_string(),
                    json!({
                        "source": source,
                        "target": target,
                        "path": found.as_ref().map(|(path, _)| path.clone()).unwrap_or_default(),
                        "cost": found.map(|(_, cost)| cost),
                    }),
                )
            }
        };
        let mut receipt = GraphAffordanceReceipt {
            receipt_hash: String::new(),
            affordance_id,
            graph_version: snapshot.version,
            input_hash,
            payload,
            cost: CostEstimate {
                cpu_ms: snapshot.edges.len() as f64,
                quality: 1.0,
                ..CostEstimate::default()
            },
        };
        receipt.receipt_hash = stable_hash(json!({
            "affordance_id": receipt.affordance_id,
            "graph_version": receipt.graph_version,
            "input_hash": receipt.input_hash,
            "payload": receipt.payload,
        }));
        receipt
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PlannerInvocation {
    #[serde(default)]
    pub operations: Vec<Operation>,
    #[serde(default)]
    pub cache_entries: Vec<CachedComputation>,
    #[serde(default)]
    pub graph_version: Option<u64>,
    #[serde(default)]
    pub config: PlannerConfig,
}

pub fn plan_from_json(
    arguments: &Value,
    fallback_graph_version: u64,
) -> Result<OffloadPlan, String> {
    let mut invocation: PlannerInvocation =
        serde_json::from_value(arguments.clone()).map_err(|e| e.to_string())?;
    invocation.config.graph_version = fallback_graph_version;
    if invocation.operations.is_empty() {
        return Err("compute-offload planning requires at least one operation".to_string());
    }
    let mut cache = InMemoryComputationCache::default();
    for entry in invocation.cache_entries {
        cache.insert_entry(entry);
    }
    Ok(OperationPlanner::new(invocation.config)
        .with_cache(cache)
        .plan(invocation.operations))
}

fn apply_observed_costs(operation: &mut Operation, store: &costs::ObservedCostStore) {
    let temporal = executors::temporal::requested(operation);
    if temporal && !executors::temporal::ARIES_AVAILABLE {
        return;
    }
    let timing_only = operation.requires_local_execution();
    for candidate in &mut operation.candidates {
        if let Some(observed) = store.estimate_with_fallback(
            &operation.kind,
            &candidate.executor,
            candidate.model_id.as_deref(),
            candidate.cost,
        ) {
            if timing_only {
                // Timing observations do not establish solver-backed assurance.
                candidate.cost.cpu_ms = observed.cpu_ms;
                candidate.cost.latency_ms = observed.latency_ms;
            } else {
                candidate.cost = observed;
            }
            if !candidate
                .notes
                .iter()
                .any(|note| note == OBSERVED_COST_NOTE)
            {
                candidate.notes.push(OBSERVED_COST_NOTE.to_string());
            }
        }
    }
}

/// A fresh cache entry as a router arm, carrying its recorded quality. An
/// entry without recorded quality claims 0, never 1.0.
fn cache_candidate(cache_lookup: &CacheLookup) -> Option<PhysicalCandidate> {
    let entry = cache_lookup
        .entry
        .as_ref()
        .filter(|_| cache_lookup.status == CacheLookupStatus::Fresh)?;
    let mut notes = vec!["cache-as-router-arm".to_string()];
    if entry.quality.is_none() {
        notes.push("cache-quality-unrecorded".to_string());
    }
    Some(PhysicalCandidate {
        executor: ExecutorKind::Cache,
        affordance_id: Some("computation_cache".to_string()),
        model_id: None,
        cost: CostEstimate {
            quality: entry.quality.unwrap_or(0.0),
            ..CostEstimate::default()
        },
        notes,
    })
}

/// An explicit `require` policy blocks when the selected route's quality is
/// below the declared minimum. `permit_degraded` and absent policies never
/// block here; the runtime records the degraded outcome after execution.
#[must_use]
pub fn quality_block(operation: &Operation, selected: &PhysicalCandidate) -> Option<QualityBlock> {
    let contracts::QualityPolicy::Require { metric, minimum } =
        operation.quality_policy.as_ref()?
    else {
        return None;
    };
    let minimum = f64::from(*minimum);
    let quality = selected.cost.quality;
    if quality.is_finite() && quality + f64::EPSILON >= minimum {
        return None;
    }
    Some(QualityBlock {
        metric: metric.as_str().to_string(),
        minimum,
        best_available_quality: quality,
        reason: format!(
            "no eligible route meets the required {} minimum {minimum}; best available quality {quality}",
            metric.as_str()
        ),
    })
}

fn default_pagerank_damping() -> f64 {
    0.85
}

fn default_max_iter() -> usize {
    100
}

fn default_tolerance() -> f64 {
    1e-6
}

fn default_max_depth() -> usize {
    8
}

fn baseline_candidate(operation: &Operation) -> PhysicalCandidate {
    operation
        .candidates
        .iter()
        .find(|candidate| candidate.executor == ExecutorKind::ExpensiveModel)
        .cloned()
        .unwrap_or_else(|| {
            let rows = operation.estimated_rows.max(1) as f64;
            PhysicalCandidate::model(
                ExecutorKind::ExpensiveModel,
                "frontier-model",
                CostEstimate {
                    prompt_tokens: 600.0 + rows * 12.0,
                    completion_tokens: 250.0,
                    gpu_seconds: 0.08 + rows * 0.002,
                    latency_ms: 1_200.0,
                    quality: 0.92,
                    ..CostEstimate::default()
                },
            )
        })
}

fn temporal_candidate(operation: &Operation) -> PhysicalCandidate {
    let rows = operation.estimated_rows.max(1) as f64;
    let (cost, note) = if executors::temporal::ARIES_AVAILABLE {
        (
            CostEstimate {
                cpu_ms: 5.0 + rows,
                latency_ms: 20.0 + rows * 0.2,
                ..CostEstimate::default()
            },
            "solver feasibility and optimality reported separately",
        )
    } else {
        (
            CostEstimate::default(),
            "Aries is unavailable in this build",
        )
    };
    PhysicalCandidate {
        executor: ExecutorKind::CpuAffordance,
        affordance_id: cpu_affordance_id(operation).map(str::to_string),
        model_id: None,
        cost,
        notes: vec![note.to_string()],
    }
}

fn default_candidates(operation: &Operation) -> Vec<PhysicalCandidate> {
    let rows = operation.estimated_rows.max(1) as f64;
    let affordance_id = cpu_affordance_id(operation);
    if operation.kind.is_cpu_symbolic() && affordance_id.is_some() {
        let executor = if operation.kind == OperationKind::VerificationCheck {
            ExecutorKind::Verification
        } else {
            ExecutorKind::CpuAffordance
        };
        return vec![
            PhysicalCandidate {
                executor,
                affordance_id: affordance_id.map(str::to_string),
                model_id: None,
                cost: CostEstimate {
                    cpu_ms: 5.0 + rows,
                    latency_ms: 20.0 + rows * 0.2,
                    quality: 1.0,
                    ..CostEstimate::default()
                },
                notes: vec!["cpu-exact".to_string()],
            },
            baseline_candidate(operation),
        ];
    }
    vec![
        PhysicalCandidate::model(
            ExecutorKind::CheapModel,
            "cheap-model",
            CostEstimate {
                prompt_tokens: 200.0 + rows * 4.0,
                completion_tokens: 80.0,
                gpu_seconds: 0.02 + rows * 0.0005,
                latency_ms: 500.0,
                quality: 0.78,
                ..CostEstimate::default()
            },
        ),
        baseline_candidate(operation),
    ]
}

fn cpu_affordance_id(operation: &Operation) -> Option<&'static str> {
    match &operation.kind {
        OperationKind::PredicateFilter => Some("predicate.filter"),
        OperationKind::DatalogDerivation => Some("datalog.derive"),
        OperationKind::ProbabilisticReliability => Some("probabilistic.source_reliability"),
        OperationKind::GraphPageRank => Some("graph.pagerank"),
        OperationKind::GraphCommunity => Some("graph.communities"),
        OperationKind::GraphShortestPath => Some("graph.shortest_path"),
        OperationKind::SetIntersection => Some("set.intersection"),
        OperationKind::NumericCalculation => Some("numeric.calculate"),
        OperationKind::AdamicAdar => Some("graph.adamic_adar"),
        OperationKind::VerificationCheck => Some("verification.claim_check"),
        OperationKind::ConstraintCheck => {
            crate::executors::smt_backend_available_for(operation).then_some("smt.check")
        }
        OperationKind::ConstraintOptimize if executors::temporal::requested(operation) => {
            executors::temporal::ARIES_AVAILABLE.then_some("constraint.temporal")
        }
        OperationKind::ConstraintOptimize => cfg!(feature = "cp").then_some("constraint.optimize"),
        OperationKind::ContextQuery | OperationKind::ContextRecall => None,
        OperationKind::CodeSynthesisSurrogate => None,
        OperationKind::NeuralSynthesis => None,
        OperationKind::CodeExec => None,
        OperationKind::EqualityRewrite => Some(executors::equality::AFFORDANCE_ID),
        OperationKind::UnarySynthesis => Some(executors::sygus::AFFORDANCE_ID),
    }
}

fn fusion_proposal(
    previous: Option<&PlannedOperation>,
    current: &PlannedOperation,
    ratio: f64,
) -> Option<PlannerRewrite> {
    let previous = previous?;
    let key = current.operation.fusion_key.as_ref()?;
    let model = current.selected.model_id.as_ref()?;
    let independent = !current
        .operation
        .dependencies
        .contains(&previous.operation.operation_id);
    let same_route = previous.operation.fusion_key.as_ref() == Some(key)
        && previous.selected.model_id.as_ref() == Some(model)
        && previous.selected.executor == current.selected.executor;
    (independent && same_route && current.selected.executor.is_model()).then(|| PlannerRewrite {
        axis: OffloadAxis::OperatorFusion,
        description: format!(
            "fusion proposal only: hypothetical follow-on cost ratio {ratio:.2}; no combined invocation"
        ),
        operation_ids: vec![
            previous.operation.operation_id.clone(),
            current.operation.operation_id.clone(),
        ],
    })
}

fn reorder_for_pushdown(operations: Vec<Operation>) -> Vec<Operation> {
    let mut pending = operations;
    let mut complete = BTreeSet::new();
    let mut ordered = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let mut ready = pending
            .iter()
            .enumerate()
            .filter(|(_, op)| op.dependencies.iter().all(|dep| complete.contains(dep)))
            .map(|(index, op)| (index, operation_order_key(op)))
            .collect::<Vec<_>>();
        if ready.is_empty() {
            ordered.extend(pending);
            break;
        }
        ready.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        let index = ready[0].0;
        let op = pending.remove(index);
        complete.insert(op.operation_id.clone());
        ordered.push(op);
    }
    ordered
}

fn operation_order_key(operation: &Operation) -> (u8, u64) {
    if operation.kind.is_filter() {
        let selectivity_rank = (operation.selectivity * 1_000_000.0) as u64;
        (0, selectivity_rank)
    } else {
        (1, 0)
    }
}

fn ordered_ids(operations: &[Operation]) -> Vec<String> {
    operations
        .iter()
        .map(|operation| operation.operation_id.clone())
        .collect()
}

fn row_factor_for_operation(operation: &Operation, current_rows: f64) -> f64 {
    if operation.kind.is_model_heavy() {
        current_rows / operation.estimated_rows.max(1) as f64
    } else {
        1.0
    }
}

fn clean_strings(values: Vec<String>) -> Vec<String> {
    let mut out = values
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeRecord, NodeRecord};

    #[test]
    fn claim_obligations_must_name_unique_claims_with_nonempty_structure() {
        let edge = |from: &str, kind: &str, to: &str| RequiredEdge {
            from_id: from.into(),
            edge_type: kind.into(),
            to_id: to.into(),
        };
        let check = |id: &str, nodes: &[&str], edges: Vec<RequiredEdge>| ClaimCheck {
            claim_id: id.into(),
            required_node_ids: nodes.iter().map(|node| node.to_string()).collect(),
            required_edges: edges,
        };
        let issue = |id: &str, reason: &str| {
            Err(VerificationIssue {
                claim_id: id.into(),
                reason: reason.into(),
            })
        };
        assert_eq!(
            validate_claim_obligations(&[]),
            issue("", "at least one structural obligation is required")
        );
        let identities = "required node and edge identities must be nonempty";
        let cases = [
            (
                vec![check(" ", &["a"], vec![])],
                issue(" ", "claim IDs must be nonempty and unique"),
            ),
            (
                vec![check("c", &["a"], vec![]), check("c", &["b"], vec![])],
                issue("c", "claim IDs must be nonempty and unique"),
            ),
            (
                vec![check("c", &[], vec![])],
                issue("c", "claim has no structural obligation"),
            ),
            (
                vec![check("c", &["a", " "], vec![])],
                issue("c", identities),
            ),
            (
                vec![check("c", &[], vec![edge(" ", "t", "b")])],
                issue("c", identities),
            ),
            (
                vec![check("c", &[], vec![edge("a", " ", "b")])],
                issue("c", identities),
            ),
            (
                vec![check("c", &[], vec![edge("a", "t", " ")])],
                issue("c", identities),
            ),
            (
                vec![
                    check("c", &["a"], vec![]),
                    check("d", &[], vec![edge("a", "t", "b")]),
                ],
                Ok(()),
            ),
        ];
        for (checks, expected) in cases {
            assert_eq!(validate_claim_obligations(&checks), expected, "{checks:?}");
        }
    }

    #[test]
    fn every_fixed_cpu_operation_names_its_affordance() {
        let id = |kind: OperationKind| cpu_affordance_id(&Operation::new("op", kind));
        let fixed = [
            (OperationKind::PredicateFilter, "predicate.filter"),
            (OperationKind::DatalogDerivation, "datalog.derive"),
            (
                OperationKind::ProbabilisticReliability,
                "probabilistic.source_reliability",
            ),
            (OperationKind::GraphPageRank, "graph.pagerank"),
            (OperationKind::GraphCommunity, "graph.communities"),
            (OperationKind::GraphShortestPath, "graph.shortest_path"),
            (OperationKind::SetIntersection, "set.intersection"),
            (OperationKind::AdamicAdar, "graph.adamic_adar"),
            (OperationKind::VerificationCheck, "verification.claim_check"),
            (
                OperationKind::EqualityRewrite,
                executors::equality::AFFORDANCE_ID,
            ),
            (
                OperationKind::UnarySynthesis,
                executors::sygus::AFFORDANCE_ID,
            ),
        ];
        for (kind, affordance) in fixed {
            assert_eq!(id(kind.clone()), Some(affordance), "{kind:?}");
        }
        for kind in [
            OperationKind::CodeSynthesisSurrogate,
            OperationKind::NeuralSynthesis,
            OperationKind::CodeExec,
        ] {
            assert_eq!(id(kind.clone()), None, "{kind:?}");
        }
        assert_eq!(
            id(OperationKind::ConstraintOptimize),
            cfg!(feature = "cp").then_some("constraint.optimize")
        );
        let mut temporal = Operation::new("op", OperationKind::ConstraintOptimize);
        temporal.input_key = json!({"template": "temporal"});
        assert_eq!(
            cpu_affordance_id(&temporal),
            cfg!(feature = "aries").then_some("constraint.temporal")
        );
    }

    fn expensive_model() -> PhysicalCandidate {
        PhysicalCandidate::model(
            ExecutorKind::ExpensiveModel,
            "frontier",
            CostEstimate {
                prompt_tokens: 1_000.0,
                completion_tokens: 400.0,
                gpu_seconds: 2.0,
                quality: 0.94,
                ..CostEstimate::default()
            },
        )
    }

    fn cheap_model(quality: f64) -> PhysicalCandidate {
        PhysicalCandidate::model(
            ExecutorKind::CheapModel,
            "small",
            CostEstimate {
                prompt_tokens: 100.0,
                completion_tokens: 40.0,
                gpu_seconds: 0.1,
                quality,
                ..CostEstimate::default()
            },
        )
    }

    #[test]
    fn cache_is_router_arm_and_stale_cache_is_rejected() {
        let operation = Operation::new("summarize", OperationKind::NeuralSynthesis)
            .with_candidate(cheap_model(0.8))
            .with_candidate(expensive_model());
        let mut cache = InMemoryComputationCache::default();
        cache.put(
            &operation,
            7,
            json!({"answer": "cached"}),
            json!({"source": "test"}),
        );

        let fresh = OperationPlanner::new(PlannerConfig {
            graph_version: 7,
            ..Default::default()
        })
        .with_cache(cache.clone())
        .plan(vec![operation.clone()]);
        assert_eq!(fresh.steps[0].cache_status, CacheLookupStatus::Fresh);
        assert_eq!(fresh.steps[0].selected.executor, ExecutorKind::Cache);

        let stale = OperationPlanner::new(PlannerConfig {
            graph_version: 8,
            ..Default::default()
        })
        .with_cache(cache)
        .plan(vec![operation]);
        assert_eq!(stale.steps[0].cache_status, CacheLookupStatus::Stale);
        assert_ne!(stale.steps[0].selected.executor, ExecutorKind::Cache);
    }

    #[test]
    fn maintained_delta_migration_keeps_ppr_and_topology_fresh_without_broad_cache_reuse() {
        let ppr = Operation::new("stable-ppr", OperationKind::GraphPageRank);
        let topology = Operation::new("topology", OperationKind::GraphCommunity);
        let ordinary = Operation::new("summarize", OperationKind::NeuralSynthesis)
            .with_candidate(cheap_model(0.8))
            .with_candidate(expensive_model());
        let mut cache = InMemoryComputationCache::default();
        cache.put_maintained(
            &ppr,
            7,
            json!({"scores": {"a": 0.2}}),
            json!({"recompute_count": 0}),
        );
        cache.put_maintained(
            &topology,
            7,
            json!({"changed_node_ids": ["c", "d"]}),
            json!({"recompute_count": 0}),
        );
        cache.put(
            &ordinary,
            7,
            json!({"answer": "cached"}),
            json!({"source": "test"}),
        );

        cache.migrate_maintained_delta(
            &ppr,
            8,
            json!({"scores": {"a": 0.2, "b": 0.1}}),
            json!({"recompute_count": 0, "migration": "dynamic_ppr_delta"}),
        );
        cache.migrate_maintained_delta(
            &topology,
            8,
            json!({"changed_node_ids": ["c", "d"]}),
            json!({"recompute_count": 0, "migration": "incremental_topology"}),
        );

        let ppr_lookup = cache.lookup(&ppr, 8);
        let topology_lookup = cache.lookup(&topology, 8);
        let ordinary_lookup = cache.lookup(&ordinary, 8);

        assert_eq!(ppr_lookup.status, CacheLookupStatus::Fresh);
        assert_eq!(topology_lookup.status, CacheLookupStatus::Fresh);
        assert_eq!(ordinary_lookup.status, CacheLookupStatus::Stale);
        assert_eq!(
            ppr_lookup
                .entry
                .as_ref()
                .and_then(|entry| entry.provenance["recompute_count"].as_i64()),
            Some(0)
        );
        assert_eq!(
            topology_lookup
                .entry
                .as_ref()
                .and_then(|entry| entry.provenance["recompute_count"].as_i64()),
            Some(0)
        );
        assert_eq!(
            ordinary_lookup
                .entry
                .as_ref()
                .map(|entry| entry.maintenance),
            Some(CacheMaintenance::Versioned)
        );
    }

    #[test]
    fn predicate_pushdown_prunes_model_cost() {
        let synth = Operation {
            operation_id: "synth".to_string(),
            input_key: json!({"rows": {"$from": "filter", "path": "/kept"}}),
            kind: OperationKind::NeuralSynthesis,
            estimated_rows: 100,
            quality_floor: 0.7,
            candidates: vec![cheap_model(0.8), expensive_model()],
            ..Operation::new("", OperationKind::NeuralSynthesis)
        };
        let filter = Operation {
            operation_id: "filter".to_string(),
            kind: OperationKind::PredicateFilter,
            estimated_rows: 100,
            selectivity: 0.1,
            ..Operation::new("", OperationKind::PredicateFilter)
        };
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![synth, filter]);
        assert_eq!(plan.steps[0].operation.operation_id, "filter");
        let synth_step = plan
            .steps
            .iter()
            .find(|step| step.operation.operation_id == "synth")
            .unwrap();
        assert!(
            synth_step.selected.cost.prompt_tokens < 100.0,
            "model prompt tokens should scale down after pushdown"
        );
    }

    #[test]
    fn unrelated_filter_never_reduces_model_admission_cost() {
        let filter = Operation {
            operation_id: "unrelated".into(),
            estimated_rows: 10,
            selectivity: 0.1,
            ..Operation::new("", OperationKind::PredicateFilter)
        };
        let synth = Operation {
            estimated_rows: 100,
            candidates: vec![cheap_model(0.8)],
            ..Operation::new("synth", OperationKind::NeuralSynthesis)
        };
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![filter, synth]);
        assert_eq!(plan.steps[1].selected.cost.prompt_tokens, 100.0);
        assert_eq!(plan.steps[1].output_rows_estimate, 100);
    }

    #[test]
    fn non_filter_cpu_ops_do_not_push_down_or_shrink_model_cost() {
        let graph = Operation {
            operation_id: "rank".to_string(),
            kind: OperationKind::GraphPageRank,
            estimated_rows: 1,
            ..Operation::new("", OperationKind::GraphPageRank)
        };
        let synth = Operation {
            operation_id: "synth".to_string(),
            kind: OperationKind::NeuralSynthesis,
            estimated_rows: 1_000,
            quality_floor: 0.7,
            candidates: vec![cheap_model(0.8), expensive_model()],
            ..Operation::new("", OperationKind::NeuralSynthesis)
        };
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![graph, synth]);
        assert!(!plan
            .rewrites
            .iter()
            .any(|rewrite| rewrite.axis == OffloadAxis::PredicatePushdown));
        let synth_step = plan
            .steps
            .iter()
            .find(|step| step.operation.operation_id == "synth")
            .unwrap();
        assert_eq!(synth_step.selected.cost.prompt_tokens, 100.0);
    }

    #[test]
    fn planner_prefers_highest_quality_fallback_when_floor_is_unmet() {
        let operation = Operation {
            operation_id: "hard-synthesis".to_string(),
            kind: OperationKind::NeuralSynthesis,
            quality_floor: 0.99,
            candidates: vec![cheap_model(0.2), expensive_model()],
            ..Operation::new("", OperationKind::NeuralSynthesis)
        };
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![operation]);
        assert_eq!(
            plan.steps[0].selected.executor,
            ExecutorKind::ExpensiveModel
        );
        assert_eq!(plan.steps[0].selected.cost.quality, 0.94);
        assert!(!plan.steps[0].quality_floor_met);
    }

    #[test]
    fn a_fusion_proposal_does_not_discount_independent_invocations() {
        let first = Operation {
            operation_id: "classify-a".to_string(),
            kind: OperationKind::NeuralSynthesis,
            fusion_key: Some("classify".to_string()),
            candidates: vec![cheap_model(0.8), expensive_model()],
            ..Operation::new("", OperationKind::NeuralSynthesis)
        };
        let second = Operation {
            operation_id: "classify-b".to_string(),
            kind: OperationKind::NeuralSynthesis,
            fusion_key: Some("classify".to_string()),
            candidates: vec![cheap_model(0.8), expensive_model()],
            ..Operation::new("", OperationKind::NeuralSynthesis)
        };
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![first, second]);
        let proposal = plan
            .rewrites
            .iter()
            .find(|rewrite| rewrite.axis == OffloadAxis::OperatorFusion)
            .expect("proposal");
        assert!(proposal.description.contains("proposal only"));
        assert_eq!(proposal.operation_ids, ["classify-a", "classify-b"]);
        assert_eq!(plan.steps[1].selected.cost, plan.steps[0].selected.cost);
    }

    #[test]
    fn isotonic_cascade_uses_calibrated_confidence() {
        let calibrator = IsotonicCalibrator::fit(&[
            CalibrationSample {
                raw_score: 0.2,
                observed_success: true,
                weight: 1.0,
            },
            CalibrationSample {
                raw_score: 0.8,
                observed_success: false,
                weight: 1.0,
            },
            CalibrationSample {
                raw_score: 0.9,
                observed_success: true,
                weight: 1.0,
            },
        ]);
        let router = CascadeRouter {
            calibrator,
            weights: CostWeights::default(),
            calibrator_version: 0,
        };
        let decision = router
            .route(
                &[
                    ModelCandidate {
                        model_id: "cheap-uncalibrated".to_string(),
                        raw_confidence: 0.8,
                        cost: CostEstimate {
                            prompt_tokens: 10.0,
                            quality: 0.8,
                            ..CostEstimate::default()
                        },
                    },
                    ModelCandidate {
                        model_id: "frontier".to_string(),
                        raw_confidence: 0.95,
                        cost: CostEstimate {
                            prompt_tokens: 100.0,
                            quality: 0.95,
                            ..CostEstimate::default()
                        },
                    },
                ],
                0.6,
            )
            .unwrap();
        assert_eq!(decision.selected_model_id, "frontier");
        assert!(decision
            .escalated_models
            .contains(&"cheap-uncalibrated".to_string()));
    }

    #[test]
    fn verification_checks_claims_against_graph() {
        let snapshot = GraphSnapshot {
            version: 3,
            nodes: vec![
                NodeRecord::new("n:a", ["Thing"], json!({})),
                NodeRecord::new("n:b", ["Thing"], json!({})),
            ],
            edges: vec![EdgeRecord::new("e:ab", "n:a", "LINKS", "n:b", json!({}))],
        };
        let ok = verify_claims_against_graph(
            &snapshot,
            &[ClaimCheck {
                claim_id: "claim:1".to_string(),
                required_node_ids: vec!["n:a".to_string()],
                required_edges: vec![RequiredEdge {
                    from_id: "n:a".to_string(),
                    edge_type: "LINKS".to_string(),
                    to_id: "n:b".to_string(),
                }],
            }],
        );
        assert!(ok.passed);
        let bad = verify_claims_against_graph(
            &snapshot,
            &[ClaimCheck {
                claim_id: "claim:2".to_string(),
                required_node_ids: vec!["n:missing".to_string()],
                required_edges: Vec::new(),
            }],
        );
        assert!(!bad.passed);
        assert_eq!(bad.issues.len(), 1);
    }

    #[test]
    fn verification_binds_the_declared_obligation_and_live_edge() {
        let mut snapshot = GraphSnapshot {
            version: 3,
            nodes: vec![
                NodeRecord::new("a", ["Thing"], json!({})),
                NodeRecord::new("b", ["Thing"], json!({})),
            ],
            edges: vec![EdgeRecord::new("ab", "a", "LINKS", "b", json!({}))],
        };
        let edge = ClaimCheck {
            claim_id: "claim".into(),
            required_node_ids: Vec::new(),
            required_edges: vec![RequiredEdge {
                from_id: "a".into(),
                edge_type: "LINKS".into(),
                to_id: "b".into(),
            }],
        };
        let presence = ClaimCheck {
            required_node_ids: vec!["a".into()],
            required_edges: Vec::new(),
            ..edge.clone()
        };
        let original = verify_claims_against_graph(&snapshot, std::slice::from_ref(&edge));
        let node = verify_claims_against_graph(&snapshot, std::slice::from_ref(&presence));
        assert!(original.passed && node.passed);
        assert_ne!(original.receipt_hash, node.receipt_hash);
        snapshot.nodes[1].tombstone = true;
        let after = verify_claims_against_graph(&snapshot, &[edge]);
        assert!(
            !after.passed,
            "an edge with a retired endpoint is not active"
        );
        assert_eq!(after.checked_claims, 1);
        assert_eq!(after.issues.len(), 1);
    }

    #[test]
    fn graph_affordances_run_cpu_exact_receipts() {
        let snapshot = GraphSnapshot {
            version: 11,
            nodes: vec![
                NodeRecord::new("a", ["N"], json!({})),
                NodeRecord::new("b", ["N"], json!({})),
                NodeRecord::new("c", ["N"], json!({})),
            ],
            edges: vec![
                EdgeRecord::new("ab", "a", "LINKS", "b", json!({"confidence": 1.0})),
                EdgeRecord::new("bc", "b", "LINKS", "c", json!({"confidence": 1.0})),
            ],
        };
        let pagerank = GraphAffordanceEngine::run(
            &snapshot,
            GraphAffordanceRequest::PageRank {
                damping: 0.85,
                max_iter: 100,
                tolerance: 1e-9,
            },
        );
        assert_eq!(pagerank.affordance_id, "graph.pagerank");
        assert!(pagerank.payload["scores"]
            .as_object()
            .unwrap()
            .contains_key("a"));

        let path = GraphAffordanceEngine::run(
            &snapshot,
            GraphAffordanceRequest::ShortestPath {
                source: "a".to_string(),
                target: "c".to_string(),
                max_depth: 4,
            },
        );
        assert_eq!(path.payload["path"], json!(["a", "b", "c"]));
    }

    #[test]
    fn default_cpu_candidates_use_stable_affordance_ids() {
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![Operation {
            operation_id: "rank".to_string(),
            kind: OperationKind::GraphPageRank,
            estimated_rows: 5,
            ..Operation::new("", OperationKind::GraphPageRank)
        }]);
        assert_eq!(
            plan.steps[0].selected.affordance_id.as_deref(),
            Some("graph.pagerank")
        );
    }

    #[test]
    fn unsupported_symbolic_kinds_do_not_get_default_cpu_arm() {
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![Operation {
            operation_id: "unsupported".to_string(),
            kind: OperationKind::CodeSynthesisSurrogate,
            estimated_rows: 5,
            quality_floor: 0.0,
            ..Operation::new("", OperationKind::NeuralSynthesis)
        }]);
        assert_ne!(plan.steps[0].selected.executor, ExecutorKind::CpuAffordance);
        assert_eq!(plan.steps[0].selected.affordance_id, None);
    }

    #[test]
    fn constraint_check_candidate_tracks_host_binary_discovery() {
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![Operation {
            operation_id: "check".to_string(),
            kind: OperationKind::ConstraintCheck,
            estimated_rows: 1,
            quality_floor: 0.0,
            ..Operation::new("", OperationKind::ConstraintCheck)
        }]);
        let selected = &plan.steps[0].selected;
        if crate::executors::smt_backend_available() {
            assert_eq!(selected.executor, ExecutorKind::CpuAffordance);
            assert_eq!(selected.affordance_id.as_deref(), Some("smt.check"));
        } else {
            assert_ne!(selected.executor, ExecutorKind::CpuAffordance);
            assert_eq!(selected.affordance_id, None);
        }
    }

    #[test]
    fn constraint_optimize_candidate_tracks_cp_feature() {
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![Operation {
            operation_id: "pack".to_string(),
            kind: OperationKind::ConstraintOptimize,
            estimated_rows: 3,
            quality_floor: 0.0,
            ..Operation::new("", OperationKind::ConstraintOptimize)
        }]);
        let selected = &plan.steps[0].selected;
        if cfg!(feature = "cp") {
            assert_eq!(selected.executor, ExecutorKind::CpuAffordance);
            assert_eq!(
                selected.affordance_id.as_deref(),
                Some("constraint.optimize")
            );
        } else {
            assert_ne!(selected.executor, ExecutorKind::CpuAffordance);
            assert_eq!(selected.affordance_id, None);
        }
    }

    #[test]
    fn plan_from_json_uses_backend_graph_version() {
        let plan = plan_from_json(
            &json!({
                "graph_version": 1,
                "config": { "graph_version": 2 },
                "operations": [{
                    "operation_id": "rank",
                    "kind": "graph_page_rank",
                    "estimated_rows": 5
                }]
            }),
            9,
        )
        .unwrap();
        assert_eq!(plan.graph_version, 9);
        assert_eq!(plan.steps[0].ledger_entry.graph_version, 9);
    }

    #[test]
    fn fact_block_is_canonical_and_budgeted() {
        let block = FactBlock::canonical(
            ["b,c", "a,b", "a,b", "   ", "a,c"]
                .into_iter()
                .map(String::from),
            DEFAULT_FACT_TOKEN_BUDGET,
        );
        assert_eq!(
            block.facts,
            ["a,b", "a,c", "b,c"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(block.total_available, 3);
        assert!(block.injected_tokens > 0 && !block.truncated);

        let tight = FactBlock::canonical(
            ["aaaaaaaa,bbbbbbbb", "cccccccc,dddddddd"]
                .into_iter()
                .map(String::from),
            3,
        );
        assert!(tight.truncated);
        assert!(tight.facts.len() < 2);
    }

    #[test]
    fn oversized_fact_injection_declines_offload() {
        let weights = CostWeights::default();
        let cpu = CostEstimate {
            cpu_ms: 5.0,
            quality: 1.0,
            ..CostEstimate::default()
        };
        let residual = CostEstimate {
            prompt_tokens: 40.0,
            completion_tokens: 40.0,
            ..CostEstimate::default()
        };
        let full = CostEstimate {
            prompt_tokens: 120.0,
            completion_tokens: 80.0,
            ..CostEstimate::default()
        };
        let small = weights.decide_injection(cpu, 20, residual, full);
        assert!(small.offload, "small injection should offload: {small:?}");
        let big = weights.decide_injection(cpu, 100_000, residual, full);
        assert!(
            !big.offload,
            "oversized injection should decline offload: {big:?}"
        );
    }
}

#[doc = include_str!("../README.md")]
#[cfg(doctest)]
struct ReadmeDoctests;
