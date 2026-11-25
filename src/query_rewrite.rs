//! Explicit adapter to the pinned Rusty Red query-plan saturator.
//!
//! Architecture §13 names two candidate equality backends. The pure expression
//! profile ships as
//! [`EqualityExecutor`](crate::executors::EqualityExecutor); this module is the
//! second one: `rustyred-query-saturate`, reached by [`saturate`] with a typed
//! [`QueryRequest`] and the live registries it binds.
//!
//! What the adapter guarantees:
//!
//! * The input is Rusty Red query IR ([`upstream::QueryIr`]) plus live registry
//!   handles. A standalone operation, an operation DAG or query text is never
//!   read as this IR; lowering into it remains a separate gate.
//! * Identity is authoritative. The requested graph revision must equal the
//!   live access-method watermark and the watermark the handles advertise, and
//!   the cost model must be the one those registries currently yield
//!   ([`CostSnapshot`]: a content hash over graph version, scan/rank costs and
//!   layer descriptors). A stale or mismatched identity refuses before any
//!   search runs, and the snapshot is re-captured afterwards to show it did not
//!   move during the search.
//! * Search is bounded by node, iteration and wall-time allowances
//!   ([`SearchLimits`], with adapter ceilings). [`SearchRecord`] reports the
//!   actual stop reason, so a truncated search is never labelled a fixed point.
//! * The result carries the admitted library's rewrite steps plus this adapter's
//!   independent replay through that same library ([`check_replay`]), which is
//!   what [`Assurance::CheckedRewriteReplay`] names.
//!
//! What it does not guarantee, stated rather than implied:
//!
//! * No memory allowance and no host isolation. The pinned runner exposes only
//!   node, iteration and time limits, and saturation runs in this process, so
//!   [`UNVERIFIED_ALLOWANCES`] lists memory, host isolation and measured runtime
//!   as open. The adapter compensates with ceilings, not with a bound it cannot
//!   enforce.
//! * Replay is a rule-based check inside the admitted library. It is not an
//!   independently verified proof certificate, and it discharges structural
//!   equivalence of query-algebra terms only: extensional equivalence is not
//!   re-executed per request, and bag versus set behaviour, ordering and ties,
//!   and the determinism of live scorers ([`LiveDependency`]) are declared in
//!   [`Scope`], not discharged.
//! * Costs come from the bound cost snapshot, so a cheaper extracted plan is a
//!   proposal until real execution measures it.
//! * Nothing reaches this from the public runtime yet: there is no operation
//!   kind, no sealed receipt and no MCP route. Those and neutral lowering are
//!   recorded as open gates in
//!   `docs/plans/w9-equality/query-rewrite/RECORD.md`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contracts::check_json_bounds;
use rustyred_thg_core::{
    GraphStoreError, JoinBacking, JoinPlanPoint, Predicate, PredicateMode, QueryIr,
};
use rustyred_thg_query_saturate::{
    expr_to_query_ir, query_input_to_expr, replay_query_proof, saturate_query, CostSnapshot,
    ExtractionStrategy, ProofReplayReport, QueryPlanProof, RegistryHandles, SaturateConfig,
    SaturatedPlan, SaturationLimits,
};

/// Upstream types a request and its registry handles are built from, re-exported
/// so callers of this feature never name the pinned crates directly.
pub mod upstream {
    pub use rustyred_thg_core::{
        execute_query, validate_query_ir, AccessMethod, AccessMethodRegistry, AccessMethodRow,
        AmResult, Cost, Direction, FusionPolicy, GraphStoreError, GraphStoreResult, JoinBacking,
        JoinKind, JoinPlanPoint, JoinPredicate, LayerCardinality, LayerDescriptor, LayerDirection,
        LayerDurability, LayerId, LayerRegistry, Predicate, PredicateMode, Projection,
        ProvenanceSemiringKind, QueryIr, QueryRelation, RankOutcome, RankingAccessMethod,
        RankingRegistry, RegionRef, RelationalLens, ResolvedRow, RowChange, RowChangeKind, RowId,
        RowIdStream, ScalarBound, ScalarValue,
    };
    pub use rustyred_thg_query_saturate::proof::semantic_fingerprint;
    pub use rustyred_thg_query_saturate::rules::known_rule_ids;
    pub use rustyred_thg_query_saturate::{
        ensure_snapshot_current, expr_to_query_input, expr_to_query_ir, query_input_to_expr,
        query_ir_to_expr, replay_query_proof, rewrite_rules_v1, saturate_query, CostSnapshot,
        EncodedAttr, ExtractionStrategy, ProofReplayReport, ProofStep, QueryLang, QueryPlanProof,
        RegistryHandles, SaturateConfig, SaturatedPlan, SaturationLimits,
    };
}

/// Pinned upstream revision this adapter's identity claims against.
pub const BACKEND_REVISION: &str = "bf6e58ef633de88ae6e0816a9ac43db0bce6b942";
/// The single rewrite library this adapter admits, as the pinned engine names it.
pub const RULE_LIBRARY: &str = "query-rewrite-library-v1";

// Ceilings, not allowances the caller may exceed. The pinned runner has no
// memory limit and no process isolation, so these bound what one in-process
// search can cost; they are an honest substitute for a memory allowance, not
// an implementation of one.
const MAX_NODE_LIMIT: usize = 1 << 20;
const MAX_ITERATION_LIMIT: usize = 64;
const MAX_TIME_LIMIT_MS: u64 = 10_000;

/// Resource allowances that cannot be discharged for this backend, declared on
/// every result rather than assumed away.
pub const UNVERIFIED_ALLOWANCES: &[&str] = &["memory", "host isolation", "measured runtime"];

/// Why a request produced no plan. Each variant keeps a different cause
/// distinct: a malformed request is not a stale registry, and neither is an
/// engine failure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum Refusal {
    /// The request is not a well-formed, bounded query rewrite request.
    #[error("invalid query rewrite request: {message}")]
    Request { message: String },
    /// Graph revision or cost-model identity is absent, mismatched or stale.
    #[error(
        "query rewrite identity refused {requested_version} (registry: {registry_version:?}): {error}"
    )]
    Identity {
        registry_version: Option<u64>,
        requested_version: u64,
        error: String,
    },
    /// The request carries an IR field this backend's lowering cannot preserve.
    #[error("unsupported query IR field {field}: {reason}")]
    Unsupported { field: &'static str, reason: String },
    /// The proof declares a rewrite library other than the admitted one.
    #[error("proof declares library {declared}, not the admitted {installed}")]
    Library {
        installed: &'static str,
        declared: String,
    },
    /// The admitted library's replay of the recorded steps did not verify.
    #[error("checked rewrite replay failed{}: {message}", at_step(.failed_step))]
    Replay {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        failed_step: Option<usize>,
    },
    /// The pinned engine refused or failed during the bounded search.
    #[error("pinned engine refused ({code}): {message}")]
    Engine { code: String, message: String },
    /// The pinned runner reported a stop reason this adapter cannot classify.
    #[error("cannot report the actual search stop reason: {reason:?}")]
    Unreported { reason: String },
    /// The pinned lowering cannot encode and decode the declared IR as one
    /// term, so the searched expression is not attributable to the request.
    #[error("query IR cannot be lowered: {detail}")]
    Lowering { detail: String },
    /// A rewritten plan changed something outside the admitted rewrite region.
    #[error("rewritten plan is outside the admitted region: {detail}")]
    Shape { detail: String },
    /// A cross-check between the request, the engine's terms and the reported
    /// plan disagreed, so no result is trusted.
    #[error("adapter invariant {what} does not hold: {detail}")]
    Invariant { what: &'static str, detail: String },
}

impl Refusal {
    fn identity(registries: &RegistryHandles<'_>, request: &QueryRequest, error: String) -> Self {
        Self::Identity {
            registry_version: registries.access_methods.indexed_graph_version(),
            requested_version: request.graph_version,
            error,
        }
    }

    fn engine(error: GraphStoreError) -> Self {
        Self::Engine {
            code: error.code.clone(),
            message: error.message.clone(),
        }
    }
}

/// The step a replay failure names, as the suffix its message carries.
fn at_step(failed_step: &Option<usize>) -> String {
    failed_step
        .map(|step| format!(" at step {step}"))
        .unwrap_or_default()
}

/// Maps an upstream failure to the gate that actually owns it. Codes from the
/// IR validator describe a request the caller can fix; codes from the term
/// encoder describe IR this backend cannot carry in both directions; anything
/// else is a registry or search fault.
fn match_engine(error: GraphStoreError) -> Refusal {
    match error.code.as_str() {
        "invalid_query_saturate_term"
        | "invalid_query_proof_term"
        | "empty_query_expression"
        | "unsupported_query_union"
        | "multi_layer_rank_undefined" => Refusal::Lowering {
            detail: error.message,
        },
        "empty_relational_query"
        | "invalid_query_relation_alias"
        | "invalid_query_relation"
        | "duplicate_query_relation_alias"
        | "unknown_query_join_alias"
        | "unknown_query_projection_alias"
        | "unknown_weighted_fusion_method" => Refusal::Request {
            message: format!("{}: {}", error.code, error.message),
        },
        _ => Refusal::engine(error),
    }
}

/// Search allowances for one bounded saturation. Every field must be at least 1
/// and no more than the adapter ceiling, because the pinned runner has no memory
/// allowance and no host isolation to fall back on.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SearchLimits {
    pub node_limit: usize,
    pub iteration_limit: usize,
    pub time_limit_ms: u64,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            node_limit: 100_000,
            iteration_limit: 20,
            time_limit_ms: 1_000,
        }
    }
}

impl SearchLimits {
    fn upstream(self) -> Result<SaturationLimits, Refusal> {
        let bounded = |name: &str, value: u64, ceiling: u64| {
            if value == 0 {
                return Err(Refusal::Request {
                    message: format!("{name} must be at least 1; 0 means unbounded to the runner"),
                });
            }
            if value > ceiling {
                return Err(Refusal::Request {
                    message: format!("{name} {value} exceeds the adapter ceiling {ceiling}"),
                });
            }
            Ok(())
        };
        bounded("node_limit", self.node_limit as u64, MAX_NODE_LIMIT as u64)?;
        bounded(
            "iteration_limit",
            self.iteration_limit as u64,
            MAX_ITERATION_LIMIT as u64,
        )?;
        bounded("time_limit_ms", self.time_limit_ms, MAX_TIME_LIMIT_MS)?;
        Ok(SaturationLimits {
            node_limit: self.node_limit,
            iter_limit: self.iteration_limit,
            time_limit_ms: self.time_limit_ms,
        })
    }
}

/// The actual reason a bounded search stopped. `FixedPoint` is only reported
/// when the runner saturated; anything else means the candidate may be
/// truncated, and [`SearchRecord::truncated`] says so.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    FixedPoint,
    IterationLimit,
    NodeLimit,
    TimeLimit,
}

/// Classifies the stop reason the pinned runner reports, which `{:?}` formats
/// with its data (`IterationLimit(1)`, `NodeLimit(100000)`, `TimeLimit(1)`).
///
/// Anything the adapter cannot name is refused rather than flattened into a
/// generic truncation: Architecture §13 asks for the *actual* stop reason, and
/// an unclassified reason is one this adapter cannot report. That fails closed
/// if upstream adds a reason, which is the intended behaviour.
pub fn classify_stop_reason(reported: &str) -> Result<StopReason, Refusal> {
    let kind = reported.split_once('(').map_or(reported, |(head, _)| head);
    match kind {
        "Saturated" => Ok(StopReason::FixedPoint),
        "IterationLimit" => Ok(StopReason::IterationLimit),
        "NodeLimit" => Ok(StopReason::NodeLimit),
        "TimeLimit" => Ok(StopReason::TimeLimit),
        _ => Err(Refusal::Unreported {
            reason: reported.to_string(),
        }),
    }
}

/// What a rewrite result assures.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Assurance {
    /// The recorded steps were replayed through the same admitted library, by
    /// the engine and again by this adapter. This is a rule-based check, not an
    /// independently verified proof certificate.
    CheckedRewriteReplay,
}

/// Rule families from the admitted library that this query's shape can reach.
/// Listing a region says where a rewrite may fire, not that one did.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Region {
    SetAlgebra,
    LayerAlgebra,
    PredicateAlgebra,
    TopKAlgebra,
}

/// A live subsystem whose call a rewrite cannot reorder or re-score.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LiveDependency {
    /// A rank-mode predicate (kNN, rank-mode text or rank-mode expand) served
    /// by the live `RankingRegistry`. The library may reorder the set operands
    /// feeding it; it cannot change the scorer call, its tie-breaking or its
    /// calibration.
    RankingScorer,
}

/// Declared semantic scope of one request, including what remains unverified.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Scope {
    /// The IR the request is written in. Lowering into it from standalone
    /// operations is not part of this adapter.
    pub ir: &'static str,
    /// The domain the admitted rules preserve.
    pub semantic_domain: &'static str,
    pub admitted_regions: Vec<Region>,
    pub live_dependencies: Vec<LiveDependency>,
    /// Declarations this slice cannot discharge for the admitted regions.
    pub unverified: Vec<&'static str>,
}

const STRUCTURAL_ONLY: &str =
    "structural term equivalence only; extensional equivalence is not re-executed per request";
const BAG_VS_SET: &str = "bag/order/tie behaviour";
const RANKER_DETERMINISM: &str = "ranker determinism";

/// Declares the semantic scope of one query IR, derived from its shape.
pub fn declared_scope(query: &QueryIr) -> Scope {
    let shape = Shape::of(query);
    let mut unverified = vec![STRUCTURAL_ONLY, BAG_VS_SET];
    if shape.rank {
        unverified.push(RANKER_DETERMINISM);
    }
    unverified.extend(UNVERIFIED_ALLOWANCES);
    Scope {
        ir: "rusty-red-query-ir",
        semantic_domain: "relational-algebra",
        admitted_regions: shape.regions(query),
        live_dependencies: shape
            .rank
            .then_some(LiveDependency::RankingScorer)
            .into_iter()
            .collect(),
        unverified,
    }
}

/// What a query's regions depend on.
///
/// One pass collects it, rather than rescanning the predicate list per region.
/// A predicate can belong to several regions at once: a rank-mode expand is both
/// layer algebra and top-k.
#[derive(Default)]
struct Shape {
    expand: bool,
    scalars: bool,
    rank: bool,
    /// Set laws need something to commute: several filter sources in one
    /// relation, or one expand over several layers, which the lowering splits
    /// into a union.
    set_algebra: bool,
}

impl Shape {
    fn of(query: &QueryIr) -> Self {
        let mut shape = Self::default();
        for relation in &query.relations {
            let mut filters = 0;
            for predicate in &relation.predicates {
                filters += usize::from(shape.observe(predicate));
            }
            shape.set_algebra |= filters > 1;
        }
        shape
    }

    /// Records one predicate and says whether it is a filter rather than a ranker.
    fn observe(&mut self, predicate: &Predicate) -> bool {
        let ranked = is_rank_mode(predicate);
        self.rank |= ranked;
        match predicate {
            Predicate::Expand { layers, .. } => {
                self.expand = true;
                self.set_algebra |= layers.len() > 1;
            }
            Predicate::Equals { .. } | Predicate::Range { .. } | Predicate::Prefix { .. } => {
                self.scalars = true;
            }
            _ => {}
        }
        !ranked
    }

    fn regions(&self, query: &QueryIr) -> Vec<Region> {
        [
            (
                query.relations.len() > 1 || self.set_algebra,
                Region::SetAlgebra,
            ),
            (self.expand, Region::LayerAlgebra),
            (self.scalars, Region::PredicateAlgebra),
            (query.limit.is_some() || self.rank, Region::TopKAlgebra),
        ]
        .into_iter()
        .filter_map(|(admitted, region)| admitted.then_some(region))
        .collect()
    }
}

fn is_rank_mode(predicate: &Predicate) -> bool {
    match predicate {
        Predicate::Knn { .. } => true,
        Predicate::TextMatch { mode, .. } | Predicate::Expand { mode, .. } => {
            *mode == PredicateMode::Rank
        }
        _ => false,
    }
}

/// An explicit query rewrite request: Rusty Red query IR, the graph revision it
/// is planned against, an optional expected cost-model identity, and the search
/// bounds.
///
/// Unknown fields are refused, so a standalone operation, an operation DAG or a
/// graph snapshot cannot be deserialized as this request. The cost-model
/// identity is *not* a field here: it is whatever the supplied registries
/// currently yield, optionally checked against the caller's expectation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    pub query: QueryIr,
    pub graph_version: u64,
    pub expected_snapshot_ref: Option<String>,
    pub limits: SearchLimits,
}

impl QueryRequest {
    /// Parses a typed request from a control-plane JSON value.
    pub fn parse(input: &Value) -> Result<Self, Refusal> {
        check_json_bounds(input).map_err(|error| Refusal::Request {
            message: error.to_string(),
        })?;
        let request = Self::deserialize(input).map_err(|error| Refusal::Request {
            message: error.to_string(),
        })?;
        request.validate()?;
        Ok(request)
    }

    /// Checks the request shape without touching the registries.
    pub fn validate(&self) -> Result<(), Refusal> {
        self.limits.upstream().map(|_| ())?;
        rustyred_thg_core::validate_query_ir(&self.query).map_err(|error| Refusal::Request {
            message: format!("{}: {}", error.code, error.message),
        })?;
        reject_reset_fields(&self.query)
    }
}

// The pinned lowering encodes only the IR fields it knows. These five are not
// encoded, so a request that sets one would silently plan at the native floor
// instead; refusing names the field rather than pretending it took effect.
fn reject_reset_fields(query: &QueryIr) -> Result<(), Refusal> {
    let reset = |field: &'static str, value: &dyn std::fmt::Debug| {
        Err(Refusal::Unsupported {
            field,
            reason: format!(
                "the pinned Rusty Red lowering does not encode {field} ({value:?}) into query \
                 IR, so it would be reset to the native floor; it cannot be honoured here"
            ),
        })
    };
    if query.join_plan_point != JoinPlanPoint::default() {
        return reset("join_plan_point", &query.join_plan_point);
    }
    if query.join_backing != JoinBacking::default() {
        return reset("join_backing", &query.join_backing);
    }
    if query.join_candidate.is_some() {
        return reset("join_candidate", &query.join_candidate);
    }
    if query.join_steering_reason.is_some() {
        return reset("join_steering_reason", &query.join_steering_reason);
    }
    if query.join_observation_count.is_some() {
        return reset("join_observation_count", &query.join_observation_count);
    }
    Ok(())
}

/// Authoritative identity a result was produced under.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QueryIdentity {
    /// Pinned upstream revision whose API produced this result.
    pub backend_revision: &'static str,
    /// The single rewrite library admitted for the search.
    pub rule_library: &'static str,
    /// Graph revision, agreed between the request and the live watermark.
    pub graph_version: u64,
    /// Content hash of the cost model the live registries yielded.
    pub cost_snapshot_ref: String,
    /// The engine's input term, re-encoded from the declared IR by this adapter.
    pub input_term: String,
}

/// What the bounded search actually did. The pinned runner reports no node or
/// iteration counts, so the record states the requested bounds, the actual stop
/// reason and the rewrite step count, and nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SearchRecord {
    pub limits: SearchLimits,
    pub stop_reason: StopReason,
    pub saturated: bool,
    pub truncated: bool,
    pub rewrite_steps: usize,
}

/// A bounded, checked query rewrite result.
#[derive(Clone, Debug, Serialize)]
pub struct QueryRewrite {
    pub identity: QueryIdentity,
    /// The IR the caller declared.
    pub declared: QueryIr,
    /// The plan the engine extracted, decoded back to Rusty Red query IR.
    pub rewritten: QueryIr,
    pub extracted_term: String,
    /// Cost of the declared plan under the bound cost snapshot.
    pub input_cost: f64,
    /// Cost of the extracted plan under the same snapshot. Cheaper is a
    /// proposal, not a measured improvement.
    pub extracted_cost: f64,
    /// The admitted library's recorded steps, as the engine produced them.
    pub proof: QueryPlanProof,
    /// This adapter's independent replay of those steps through the same library.
    pub replay: ProofReplayReport,
    pub search: SearchRecord,
    pub assurance: Assurance,
    pub scope: Scope,
}

/// Replays recorded rewrite steps through the admitted library, refusing a
/// proof that declares any other library version.
pub fn check_replay(proof: &QueryPlanProof) -> Result<ProofReplayReport, Refusal> {
    if proof.library != RULE_LIBRARY {
        return Err(Refusal::Library {
            installed: RULE_LIBRARY,
            declared: proof.library.clone(),
        });
    }
    Ok(replay_query_proof(proof))
}

/// Encodes declared IR into the term the pinned engine searches, and refuses
/// unless that term decodes back to the identical IR.
///
/// Returns the input term. The pinned lowering is the adapter's only route from
/// query IR to an egg term, so a shape whose encoded term does not decode to the
/// IR the caller declared is a shape this adapter cannot account for: refusing
/// beats planning a term that is not the request. Identity (graph revision, cost
/// model) is *not* judged here, because both args are inputs to the encoder and
/// would always agree with its output; only the live registries can decide
/// whether an identity is authoritative, and that is [`saturate`]'s gate.
///
/// This is also a re-validation gate: a stored result's declared IR must still
/// lower to its recorded input term before the result is reused.
pub fn check_lowering(
    query: &QueryIr,
    graph_version: u64,
    cost_snapshot_ref: &str,
) -> Result<String, Refusal> {
    let term = query_input_to_expr(query, graph_version, cost_snapshot_ref.to_string())
        .map_err(match_engine)?;
    let round_trip = expr_to_query_ir(&term).map_err(match_engine)?;
    if round_trip.body != *query {
        return Err(Refusal::Lowering {
            detail: "the pinned lowering decodes to IR other than the declared query".to_string(),
        });
    }
    Ok(term.to_string())
}

/// Refuses unless a rewritten plan keeps every part of the query the admitted
/// rule library is not allowed to change.
///
/// The library rewrites set, layer, predicate and top-k algebra inside one
/// relation. Relation identities, joins, projection, fusion, semiring, limit and
/// the pinned revision are outside that region, and every rank-mode (live
/// scorer) predicate must survive verbatim. A result that fails this check came
/// from a term this adapter cannot attribute to the declared query.
pub fn check_plan_shape(declared: &QueryIr, plan: &QueryIr) -> Result<(), Refusal> {
    let changed = |what: &str, detail: String| Refusal::Shape {
        detail: format!("{what}: {detail}"),
    };
    if plan.relations.len() != declared.relations.len() {
        return Err(changed(
            "relation count",
            format!("{} -> {}", declared.relations.len(), plan.relations.len()),
        ));
    }
    for (declared, plan) in declared.relations.iter().zip(plan.relations.iter()) {
        if declared.alias != plan.alias || declared.relation != plan.relation {
            return Err(changed(
                "relation identity",
                format!(
                    "{}:{} -> {}:{}",
                    declared.alias, declared.relation, plan.alias, plan.relation
                ),
            ));
        }
        let declared_scorers = declared.predicates.iter().filter(|p| is_rank_mode(p));
        let plan_scorers = plan.predicates.iter().filter(|p| is_rank_mode(p));
        if !declared_scorers.eq(plan_scorers) {
            return Err(changed(
                "live scorer calls",
                "the rewrite changed their order, number or parameters".to_string(),
            ));
        }
    }
    for (field, same) in [
        ("joins", plan.joins == declared.joins),
        ("projection", plan.projection == declared.projection),
        ("limit", plan.limit == declared.limit),
        ("fusion", plan.fusion == declared.fusion),
        ("semiring", plan.semiring == declared.semiring),
        (
            "pinned_graph_version",
            plan.pinned_graph_version == declared.pinned_graph_version,
        ),
    ] {
        if !same {
            return Err(changed(
                field,
                "the rewrite changed the output shape".to_string(),
            ));
        }
    }
    Ok(())
}

/// Runs one bounded, identity-bound rewrite through the pinned engine.
///
/// Every refusal path here precedes the search or discards its result: no plan
/// is returned whose graph revision, cost model, stop reason or replay this
/// adapter cannot account for.
pub fn saturate(
    request: &QueryRequest,
    registries: &RegistryHandles<'_>,
) -> Result<QueryRewrite, Refusal> {
    let (snapshot, input_term) = prepare(request, registries)?;
    let (plan, replay) = search(request, registries)?;
    let stop_reason = check_settled(request, registries, &snapshot, &plan, &input_term)?;
    let rewrite_steps = plan.proof.steps.len();

    Ok(QueryRewrite {
        identity: QueryIdentity {
            backend_revision: BACKEND_REVISION,
            rule_library: RULE_LIBRARY,
            graph_version: request.graph_version,
            cost_snapshot_ref: snapshot.snapshot_ref,
            input_term,
        },
        declared: request.query.clone(),
        rewritten: plan.query,
        extracted_term: plan.extracted_term,
        input_cost: plan.greedy_cost,
        extracted_cost: plan.extracted_cost,
        proof: plan.proof,
        replay,
        search: SearchRecord {
            limits: request.limits,
            saturated: stop_reason == StopReason::FixedPoint,
            truncated: stop_reason != StopReason::FixedPoint,
            stop_reason,
            rewrite_steps,
        },
        assurance: Assurance::CheckedRewriteReplay,
        scope: declared_scope(&request.query),
    })
}

/// Everything that must hold before the search spends a runner iteration: the
/// request shape, the live identity, the cost snapshot and this adapter's own
/// lowering of the declared IR, which it returns with the snapshot.
fn prepare(
    request: &QueryRequest,
    registries: &RegistryHandles<'_>,
) -> Result<(CostSnapshot, String), Refusal> {
    // One validation path for every entry point, so `parse` and a hand-built
    // request cannot disagree about what is admissible.
    request.validate()?;
    check_identity(request, registries)?;
    let snapshot = capture(request, registries)?;

    // Confirm this adapter's own encoding of the declared IR is the term the
    // engine will search, and that the lowering round-trips every field.
    let input_term = check_lowering(
        &request.query,
        request.graph_version,
        &snapshot.snapshot_ref,
    )?;
    Ok((snapshot, input_term))
}

/// Identity first: a search that cannot be attributed to a live graph and cost
/// model must not run. The registry's own watermark and the revision the
/// supplied handles advertise are separate facts: the first is what the indexes
/// were built for, the second is what the caller believes it is planning
/// against.
fn check_identity(request: &QueryRequest, registries: &RegistryHandles<'_>) -> Result<(), Refusal> {
    let watermark = registries.access_methods.indexed_graph_version();
    if watermark != Some(request.graph_version) {
        return Err(Refusal::identity(
            registries,
            request,
            format!(
                "access-method watermark is {watermark:?}, not the requested graph version {}",
                request.graph_version
            ),
        ));
    }
    if registries.current_graph_version != request.graph_version {
        return Err(Refusal::identity(
            registries,
            request,
            format!(
                "registry handles advertise graph version {} but the request asks for {}",
                registries.current_graph_version, request.graph_version
            ),
        ));
    }
    Ok(())
}

/// The bounded search and this adapter's replay of its proof, refusing a plan
/// whose replay does not verify.
fn search(
    request: &QueryRequest,
    registries: &RegistryHandles<'_>,
) -> Result<(SaturatedPlan, ProofReplayReport), Refusal> {
    let plan = saturate_query(
        &request.query,
        registries,
        &SaturateConfig {
            enabled: true,
            saturation: request.limits.upstream()?,
            extraction: ExtractionStrategy::DagAware,
        },
    )
    .map_err(Refusal::engine)?;
    let replay = check_replay(&plan.proof)?;
    if !replay.verified {
        return Err(Refusal::Replay {
            message: replay.message.clone(),
            failed_step: replay.failed_step,
        });
    }
    Ok((plan, replay))
}

/// What must still hold once the search has run, returning its stop reason.
fn check_settled(
    request: &QueryRequest,
    registries: &RegistryHandles<'_>,
    snapshot: &CostSnapshot,
    plan: &SaturatedPlan,
    input_term: &str,
) -> Result<StopReason, Refusal> {
    // The cost model must not have moved while the search ran. The engine
    // re-checks the revision; this re-checks the content it planned against.
    let settled = capture(request, registries)?;
    if settled.snapshot_ref != snapshot.snapshot_ref {
        return Err(Refusal::Invariant {
            what: "cost_snapshot_stable",
            detail: format!(
                "cost model moved during the search: {} -> {}",
                snapshot.snapshot_ref, settled.snapshot_ref
            ),
        });
    }
    let stop_reason = classify_stop_reason(&plan.proof.runner_stop_reason)?;
    check_plan_agrees(request, plan, input_term)?;
    Ok(stop_reason)
}

/// The plan searched the declared term, its replay binds the extracted term, it
/// keeps the declared output shape and it costs no more than the input.
fn check_plan_agrees(
    request: &QueryRequest,
    plan: &SaturatedPlan,
    input_term: &str,
) -> Result<(), Refusal> {
    if plan.proof.input_term != input_term {
        return Err(Refusal::Invariant {
            what: "input_term_agrees",
            detail: format!(
                "the engine searched {} rather than the declared {}",
                plan.proof.input_term, input_term
            ),
        });
    }
    if plan.proof.output_term != plan.extracted_term {
        return Err(Refusal::Invariant {
            what: "output_term_agrees",
            detail: "the replay does not bind the extracted term".to_string(),
        });
    }
    check_plan_shape(&request.query, &plan.query)?;
    if plan.extracted_cost.total_cmp(&plan.greedy_cost) == std::cmp::Ordering::Greater {
        return Err(Refusal::Invariant {
            what: "extracted_cost_not_worse",
            detail: format!(
                "extraction returned {} against the input cost {}",
                plan.extracted_cost, plan.greedy_cost
            ),
        });
    }
    Ok(())
}

fn capture(
    request: &QueryRequest,
    registries: &RegistryHandles<'_>,
) -> Result<CostSnapshot, Refusal> {
    let snapshot = CostSnapshot::capture(
        &request.query,
        registries.access_methods,
        registries.ranking_methods,
        registries.layers,
    )
    .map_err(Refusal::engine)?;
    if let Some(expected) = &request.expected_snapshot_ref {
        if expected != &snapshot.snapshot_ref {
            return Err(Refusal::identity(
                registries,
                request,
                format!(
                    "expected cost snapshot {expected}, but the live registries yield {} \
                     (graph version {})",
                    snapshot.snapshot_ref, snapshot.indexed_graph_version
                ),
            ));
        }
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_reads_as_its_fixed_message() {
        let cases = [
            (
                Refusal::Request {
                    message: "m".into(),
                },
                "invalid query rewrite request: m",
            ),
            (
                Refusal::Identity {
                    registry_version: Some(4),
                    requested_version: 5,
                    error: "stale".into(),
                },
                "query rewrite identity refused 5 (registry: Some(4)): stale",
            ),
            (
                Refusal::Identity {
                    registry_version: None,
                    requested_version: 5,
                    error: "unset".into(),
                },
                "query rewrite identity refused 5 (registry: None): unset",
            ),
            (
                Refusal::Unsupported {
                    field: "join_backing",
                    reason: "reset".into(),
                },
                "unsupported query IR field join_backing: reset",
            ),
            (
                Refusal::Library {
                    installed: RULE_LIBRARY,
                    declared: "other-v2".into(),
                },
                "proof declares library other-v2, not the admitted query-rewrite-library-v1",
            ),
            (
                Refusal::Replay {
                    message: "bad step".into(),
                    failed_step: Some(2),
                },
                "checked rewrite replay failed at step 2: bad step",
            ),
            (
                Refusal::Replay {
                    message: "bad proof".into(),
                    failed_step: None,
                },
                "checked rewrite replay failed: bad proof",
            ),
            (
                Refusal::Engine {
                    code: "c".into(),
                    message: "m".into(),
                },
                "pinned engine refused (c): m",
            ),
            (
                Refusal::Unreported {
                    reason: "Other(1)".into(),
                },
                "cannot report the actual search stop reason: \"Other(1)\"",
            ),
            (
                Refusal::Lowering { detail: "d".into() },
                "query IR cannot be lowered: d",
            ),
            (
                Refusal::Shape { detail: "d".into() },
                "rewritten plan is outside the admitted region: d",
            ),
            (
                Refusal::Invariant {
                    what: "w",
                    detail: "d".into(),
                },
                "adapter invariant w does not hold: d",
            ),
        ];
        for (refusal, message) in cases {
            assert_eq!(refusal.to_string(), message);
            assert!(std::error::Error::source(&refusal).is_none());
        }
    }
}
