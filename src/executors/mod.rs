//! Reference executors for the CPU arms.
//!
//! The planner decides which executor should run each operation; this module is
//! the "also does" half: shipped implementations that actually compute the exact
//! answer on CPU and emit a measured [`ExecutionReceipt`]. A host wires its own
//! executors for arms this crate does not ship (notably [`OperationKind::CodeExec`],
//! which is a host sandbox concern) by implementing [`OperationExecutor`].
//!
//! Datalog delegates to rustyred-datalog's compiled or runtime backend and embeds
//! its actual DerivationReceipt. That arm records elapsed latency and evaluator
//! counters; CPU time is explicitly unobserved. Other executor accounting keeps
//! its existing contract.

mod constraint;
#[cfg(feature = "cp")]
pub mod cp;
mod datalog;
pub mod declared_entity;
pub use ::datalog::DerivationReceipt;
pub(crate) use datalog::REACHABILITY_RULES;
pub use datalog::{DatalogExecutor, DatalogInput};
pub(crate) mod equality;
pub use equality::EqualityExecutor;
pub mod learned;
mod numeric;
pub mod sets;
pub use sets::{AdamicAdarInput, SetExecutor, SetIntersectionInput, SetOperationOutput};
pub mod smt;
pub mod sygus;
pub use sygus::{CapabilityError, SynthesisCapability, SynthesisExecutor};
pub mod temporal;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(test)]
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::binding::{collect_binding_targets, resolve_bindings, BindingError};
use crate::budget::{BudgetError, BudgetLedger, Reservation, SpendKind};
use crate::context::{ContextPacket, ResolvedContext};
use crate::contracts::{Coverage, CoverageScope, EvidenceClass, QualityEvidence};
use crate::graph::{stable_hash, GraphSnapshot};
use crate::{
    verify_claims_against_graph, CalibrationSample, ClaimCheck, CostEstimate, ExecutorKind,
    GraphAffordanceEngine, GraphAffordanceRequest, OffloadLedger, Operation, OperationKind,
    QualityBlock, DEFAULT_FACT_TOKEN_BUDGET,
};

/// Context handed to every executor. Carries the graph snapshot the graph and
/// verification arms read; other arms ignore it.
#[derive(Clone, Debug, Default)]
pub struct ExecutionContext {
    pub snapshot: Option<GraphSnapshot>,
}

impl ExecutionContext {
    pub fn with_snapshot(snapshot: GraphSnapshot) -> Self {
        Self {
            snapshot: Some(snapshot),
        }
    }
}

/// Availability of a cost component; absent wire fields retain the v0 contract.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationAvailability {
    #[default]
    Observed,
    Unobserved,
}
impl ObservationAvailability {
    pub fn is_observed(&self) -> bool {
        *self == Self::Observed
    }
}

/// The measured result of running one operation on an exact executor.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionReceipt {
    pub operation_id: String,
    pub kind: OperationKind,
    pub executor: ExecutorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fitness: Option<f64>,
    pub cost: CostEstimate,
    #[serde(default, skip_serializing_if = "ObservationAvailability::is_observed")]
    pub cpu_time_observation: ObservationAvailability,
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BindingError>,
    /// How this result was obtained. Absent keeps the v0 receipt encoding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceClass>,
    /// Orthogonal quality reports; never a substitute for `cost.quality`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quality_reports: Vec<QualityEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Explicit authorization that this result is below the declared floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded: Option<DegradedOutcome>,
    pub receipt_hash: String,
}

/// A permitted-degraded outcome, recorded with the policy that allowed it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DegradedOutcome {
    pub metric: String,
    pub minimum: f64,
    pub achieved: f64,
    pub reason: String,
}

impl ExecutionReceipt {
    /// Build a receipt for a CPU/exact executor (no model id).
    fn finalize(op: &Operation, executor: ExecutorKind, cost: CostEstimate, output: Value) -> Self {
        Self::finalize_with_model(op, executor, None, cost, output)
    }

    /// Build a receipt, recording the model id when a model executed the
    /// operation. Hosts use this on the model path so the observed cost store
    /// can key by model.
    pub fn finalize_with_model(
        op: &Operation,
        executor: ExecutorKind,
        model_id: Option<String>,
        cost: CostEstimate,
        output: Value,
    ) -> Self {
        let mut receipt = Self {
            operation_id: op.operation_id.clone(),
            kind: op.kind.clone(),
            executor,
            model_id,
            executor_id: None,
            executor_version: None,
            fitness: None,
            cost,
            cpu_time_observation: ObservationAvailability::Observed,
            output,
            error: None,
            evidence: Vec::new(),
            quality_reports: Vec::new(),
            coverage: None,
            degraded: None,
            receipt_hash: String::new(),
        };
        receipt.receipt_hash = receipt.computed_hash();
        receipt
    }

    /// Record how the result was obtained and re-seal the receipt.
    #[must_use]
    pub fn with_evidence(self, evidence: Vec<EvidenceClass>) -> Self {
        self.resealed(|receipt| receipt.evidence = evidence)
    }

    /// Record the evaluated domain and re-seal the receipt.
    #[must_use]
    pub fn with_coverage(
        self,
        scope: CoverageScope,
        evaluated: u64,
        total: Option<u64>,
        omissions: Vec<String>,
    ) -> Self {
        self.resealed(|receipt| {
            receipt.coverage = Some(Coverage {
                scope,
                evaluated,
                total,
                omissions,
            });
        })
    }

    /// Attach orthogonal quality reports and re-seal the receipt.
    #[must_use]
    pub fn with_quality_reports(self, reports: Vec<QualityEvidence>) -> Self {
        self.resealed(|receipt| receipt.quality_reports = reports)
    }

    /// Mark an explicitly authorized degraded outcome and re-seal the receipt.
    #[must_use]
    pub fn with_degraded(self, degraded: DegradedOutcome) -> Self {
        self.resealed(|receipt| receipt.degraded = Some(degraded))
    }

    fn resealed(mut self, change: impl FnOnce(&mut Self)) -> Self {
        change(&mut self);
        self.receipt_hash = self.computed_hash();
        self
    }

    /// A refusal before dispatch: no executor ran, nothing was measured.
    pub(crate) fn blocked(op: &Operation, executor: ExecutorKind, block: &QualityBlock) -> Self {
        Self::refused(op, executor, json!({"blocked": block}))
    }

    /// A refused budget reservation: no executor ran.
    pub(crate) fn budget_refused(
        op: &Operation,
        executor: ExecutorKind,
        error: &BudgetError,
    ) -> Self {
        Self::refused(op, executor, json!({"budget_refused": error}))
    }

    /// A prompt refused admission before any budget hold or dispatch.
    pub(crate) fn prompt_refused(
        op: &Operation,
        executor: ExecutorKind,
        refusal: &crate::context::AdmissionRefusal,
    ) -> Self {
        Self::refused(op, executor, json!({"prompt_refused": refusal}))
    }

    fn refused(op: &Operation, executor: ExecutorKind, payload: Value) -> Self {
        Self::finalize(op, executor, CostEstimate::default(), payload)
            .with_evidence(vec![EvidenceClass::Unresolved])
            .with_unobserved_cpu()
    }

    /// A cache hit reusing the producing receipt's evidence verbatim.
    pub(crate) fn from_cache(op: &Operation, entry: &crate::CachedComputation) -> Self {
        let mut receipt = Self::finalize(
            op,
            ExecutorKind::Cache,
            CostEstimate {
                quality: entry.quality.unwrap_or(0.0),
                ..CostEstimate::default()
            },
            entry.value.clone(),
        );
        receipt.evidence = if entry.evidence.is_empty() {
            vec![EvidenceClass::Unresolved]
        } else {
            entry.evidence.clone()
        };
        receipt.quality_reports = entry.quality_reports.clone();
        receipt.coverage = entry.coverage.clone();
        receipt.with_unobserved_cpu()
    }

    /// Frozen v0 encoding; named v0.1 receipts canonicalize object key order.
    pub fn computed_hash(&self) -> String {
        let mut payload = self.hash_payload();
        // serde_json/preserve_order is unified by native server dependencies,
        // while small WASM builds use sorted maps. Hash the same order in both.
        if self.executor_id.is_some() || self.executor_version.is_some() || self.fitness.is_some() {
            payload.sort_all_objects();
        }
        stable_hash(payload)
    }

    pub fn with_unobserved_cpu(mut self) -> Self {
        self.cpu_time_observation = ObservationAvailability::Unobserved;
        self.receipt_hash = self.computed_hash();
        self
    }

    pub fn verify_hash(&self) -> bool {
        self.receipt_hash == self.computed_hash()
            // Retain verification of receipts minted by the former native
            // insertion-order encoding. Every field still participates.
            || self.receipt_hash == stable_hash(self.hash_payload())
    }

    pub fn finalize_learned(
        op: &Operation,
        executor_id: &str,
        version: &str,
        cost: CostEstimate,
        output: Value,
        fitness: f64,
    ) -> Self {
        let mut receipt = Self::finalize(
            op,
            ExecutorKind::Learned {
                executor_id: executor_id.into(),
                version: version.into(),
            },
            cost,
            output,
        );
        receipt.executor_id = Some(executor_id.into());
        receipt.executor_version = Some(version.into());
        receipt.fitness = Some(fitness);
        receipt.receipt_hash = receipt.computed_hash();
        receipt
    }

    fn error(op: &Operation, executor: ExecutorKind, reason: &str) -> Self {
        Self::finalize(
            op,
            executor,
            CostEstimate {
                quality: 0.0,
                ..CostEstimate::default()
            },
            json!({ "error": reason }),
        )
        .with_unobserved_cpu()
    }

    pub(crate) fn binding_error(
        op: &Operation,
        executor: ExecutorKind,
        error: BindingError,
    ) -> Self {
        let mut receipt = Self::finalize(
            op,
            executor,
            CostEstimate {
                quality: 0.0,
                ..CostEstimate::default()
            },
            json!({ "error": error }),
        );
        receipt.error = Some(error);
        receipt.receipt_hash = receipt.computed_hash();
        receipt
    }

    fn hash_payload(&self) -> Value {
        let mut payload = json!({
            "operation_id": self.operation_id, "kind": self.kind,
            "executor": self.executor, "model_id": self.model_id,
            "cost": self.cost, "output": self.output, "error": self.error,
        });
        if let Some(value) = &self.executor_id {
            payload["executor_id"] = json!(value);
        }
        if let Some(value) = &self.executor_version {
            payload["executor_version"] = json!(value);
        }
        if let Some(value) = self.fitness {
            payload["fitness"] = json!(value);
        }
        if !self.cpu_time_observation.is_observed() {
            payload["cpu_time_observation"] = json!(self.cpu_time_observation);
        }
        if !self.evidence.is_empty() {
            payload["evidence"] = json!(self.evidence);
        }
        if !self.quality_reports.is_empty() {
            payload["quality_reports"] = json!(self.quality_reports);
        }
        if let Some(coverage) = &self.coverage {
            payload["coverage"] = json!(coverage);
        }
        if let Some(degraded) = &self.degraded {
            payload["degraded"] = json!(degraded);
        }
        payload
    }
}

/// The seam a host implements to run an operation on an exact engine. Shipped
/// implementations cover the CPU arms; a host adds its own (for example a
/// [`OperationKind::CodeExec`] sandbox) by implementing this trait and
/// registering it.
pub trait OperationExecutor {
    fn supports(&self, kind: &OperationKind) -> bool;
    fn execute(&self, op: &Operation, ctx: &ExecutionContext) -> ExecutionReceipt;
}

const DEFAULT_SMT_TIME_LIMIT_MS: u64 = 5_000;
const DEFAULT_SMT_SEED: u64 = 0;

/// Whether this host can currently execute the shipped SMT affordance.
/// Discovery performs the required version probe, so a broken executable is
/// not advertised to the planner merely because its filename is on `PATH`.
pub fn smt_backend_available() -> bool {
    default_smt_backend().is_some()
}

pub(crate) fn smt_backend_available_for(op: &Operation) -> bool {
    matches!(
        operation_backend_override(op, default_smt_backend().as_ref()),
        Ok(Some(_))
    )
}

fn default_smt_backend() -> Option<smt::SmtBackendConfig> {
    static BACKEND: OnceLock<Option<smt::SmtBackendConfig>> = OnceLock::new();
    BACKEND
        .get_or_init(|| smt::discover_backend(DEFAULT_SMT_TIME_LIMIT_MS, DEFAULT_SMT_SEED))
        .clone()
}

/// Exact `ConstraintCheck` executor backed by an SMT-LIB2 subprocess.
pub struct SmtExecutor {
    backend: smt::SmtBackendConfig,
}

impl SmtExecutor {
    pub fn new(backend: smt::SmtBackendConfig) -> Self {
        Self { backend }
    }

    pub fn discover() -> Option<Self> {
        default_smt_backend().map(Self::new)
    }

    pub fn for_operation_override(op: &Operation) -> Option<Self> {
        op.input_key.get("solver")?;
        let config = operation_backend_override(op, None).ok()??;
        Some(Self::new(config))
    }

    fn config_for(&self, op: &Operation) -> Result<smt::SmtBackendConfig, String> {
        operation_backend_override(op, Some(&self.backend))?
            .ok_or_else(|| "requested SMT backend is not installed on this host".to_string())
    }

    /// Execute with a host-owned cancellation boundary. The callback returns
    /// the stable cancellation reason when execution must stop. Native solver
    /// processes are terminated and reaped by the SMT dialogue before this
    /// method publishes its terminal receipt.
    pub fn execute_controlled(
        &self,
        op: &Operation,
        ctx: &ExecutionContext,
        cancellation: &dyn Fn() -> Option<String>,
    ) -> ExecutionReceipt {
        self.execute_inner(op, ctx, cancellation)
    }

    fn execute_inner(
        &self,
        op: &Operation,
        _ctx: &ExecutionContext,
        cancellation: &dyn Fn() -> Option<String>,
    ) -> ExecutionReceipt {
        if let Some(reason) = cancellation() {
            return cancelled_smt_receipt(op, reason);
        }
        self.execute_prepared(op, cancellation)
    }

    fn execute_prepared(
        &self,
        op: &Operation,
        cancellation: &dyn Fn() -> Option<String>,
    ) -> ExecutionReceipt {
        let config = match self.config_for(op) {
            Ok(config) => config,
            Err(error) => {
                let output = invalid_smt_output(
                    stable_hash(&op.input_key),
                    json!(self.refused_backend(op)),
                    error,
                    &self.backend,
                );
                return invalid_smt_receipt(op, output);
            }
        };
        let prepared = match smt::prepare_input(&op.input_key) {
            Ok(prepared) => prepared,
            Err(error) => {
                let output = invalid_smt_output(
                    stable_hash(&op.input_key),
                    json!(config.backend_id()),
                    error.receipt_message(),
                    &config,
                );
                return invalid_smt_receipt(op, output);
            }
        };
        let output = match smt::run_dialogue_controlled(&config, &prepared, cancellation) {
            Ok(outcome) if outcome.status == smt::SmtStatus::Cancelled => {
                return cancelled_smt_receipt(
                    op,
                    outcome
                        .cancellation_reason
                        .unwrap_or_else(|| "caller cancelled solver execution".to_string()),
                );
            }
            Ok(outcome) => json!({
                "status": outcome.status,
                "formula_hash": prepared.formula_hash(),
                "backend": outcome.backend,
                "backend_version": outcome.backend_version,
                "model": outcome.model,
                "core": outcome.core,
                "limits": smt_limits(&config),
            }),
            Err(error) => invalid_smt_output(
                prepared.formula_hash().to_string(),
                json!(config.backend_id()),
                error.receipt_message(),
                &config,
            ),
        };
        settle_smt_receipt(op, output, prepared.assertion_ids().len(), cancellation)
    }

    /// The backend a refused override is attributed to: the one it asked for,
    /// else the one this executor holds.
    fn refused_backend<'a>(&'a self, op: &'a Operation) -> &'a str {
        op.input_key
            .get("solver")
            .and_then(|solver| solver.get("backend"))
            .and_then(Value::as_str)
            .or_else(|| self.backend.backend_id())
            .unwrap_or("unavailable")
    }
}

/// The limits an SMT receipt reports for the configuration it ran under.
fn smt_limits(config: &smt::SmtBackendConfig) -> Value {
    json!({
        "time_limit_ms": config.time_limit_ms,
        "seed": config.seed,
        "threads": 1
    })
}

/// An `invalid` SMT receipt body: no version, model or core, and the error.
fn invalid_smt_output(
    formula_hash: String,
    backend: Value,
    error: String,
    config: &smt::SmtBackendConfig,
) -> Value {
    json!({
        "status": "invalid",
        "formula_hash": formula_hash,
        "backend": backend,
        "backend_version": Value::Null,
        "model": Value::Null,
        "core": [],
        "error": error,
        "limits": smt_limits(config),
    })
}

/// A refusal published before any solver ran.
fn invalid_smt_receipt(op: &Operation, output: Value) -> ExecutionReceipt {
    ExecutionReceipt::finalize(
        op,
        ExecutorKind::CpuAffordance,
        CostEstimate::default(),
        output,
    )
}

/// Publishes a dialogue's receipt unless the host cancelled meanwhile; only a
/// decided `sat` or `unsat` carries quality.
fn settle_smt_receipt(
    op: &Operation,
    output: Value,
    assertion_count: usize,
    cancellation: &dyn Fn() -> Option<String>,
) -> ExecutionReceipt {
    if let Some(reason) = cancellation() {
        return cancelled_smt_receipt(op, reason);
    }
    let quality = matches!(
        output.get("status").and_then(Value::as_str),
        Some("sat" | "unsat")
    ) as u8 as f64;
    ExecutionReceipt::finalize(
        op,
        ExecutorKind::CpuAffordance,
        CostEstimate {
            cpu_ms: assertion_count.max(1) as f64,
            quality,
            ..CostEstimate::default()
        },
        output,
    )
    .with_unobserved_cpu()
}

fn cancelled_smt_receipt(op: &Operation, reason: String) -> ExecutionReceipt {
    ExecutionReceipt::finalize(
        op,
        ExecutorKind::CpuAffordance,
        CostEstimate::default(),
        json!({
            "status": "cancelled",
            "code": "cancelled",
            "reason": reason,
        }),
    )
}

fn operation_backend_override(
    op: &Operation,
    fallback: Option<&smt::SmtBackendConfig>,
) -> Result<Option<smt::SmtBackendConfig>, String> {
    let Some(value) = op.input_key.get("solver") else {
        return Ok(fallback.cloned());
    };
    let overrides = admitted_overrides(value)?;
    let mut config = match requested_backend(overrides)? {
        Some(backend) => {
            smt::discover_backend_named(backend, DEFAULT_SMT_TIME_LIMIT_MS, DEFAULT_SMT_SEED)
        }
        None => fallback.cloned(),
    };
    let Some(config) = config.as_mut() else {
        return Ok(None);
    };
    narrow_limits(config, overrides)?;
    Ok(Some(config.clone()))
}

/// A solver override is an object naming only the backend and its limits; it
/// never supplies an executable or process arguments.
fn admitted_overrides(value: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    let overrides = value
        .as_object()
        .ok_or_else(|| "solver override must be an object".to_string())?;
    if overrides.contains_key("binary") || overrides.contains_key("args") {
        return Err(
            "solver override cannot provide an executable path or process arguments".to_string(),
        );
    }
    if let Some(field) = overrides
        .keys()
        .find(|field| !matches!(field.as_str(), "backend" | "time_limit_ms" | "seed"))
    {
        return Err(format!("unsupported solver override field `{field}`"));
    }
    Ok(overrides)
}

/// The allowlisted backend an override asks for, if it names one.
fn requested_backend(overrides: &serde_json::Map<String, Value>) -> Result<Option<&str>, String> {
    overrides
        .get("backend")
        .map(|value| {
            value
                .as_str()
                .filter(|backend| matches!(*backend, "z3" | "cvc5"))
                .ok_or_else(|| "solver backend must be `z3` or `cvc5`".to_string())
        })
        .transpose()
}

/// Applies an override's limits: a time limit may only shorten the
/// configured one, and a seed replaces it.
fn narrow_limits(
    config: &mut smt::SmtBackendConfig,
    overrides: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if let Some(time_limit_ms) = time_limit_override(overrides)? {
        config.time_limit_ms = time_limit_ms.min(config.time_limit_ms);
    }
    if let Some(seed) = seed_override(overrides)? {
        config.seed = seed;
    }
    Ok(())
}

fn time_limit_override(overrides: &serde_json::Map<String, Value>) -> Result<Option<u64>, String> {
    overrides
        .get("time_limit_ms")
        .map(|value| {
            value
                .as_u64()
                .filter(|value| *value > 0)
                .ok_or_else(|| "solver time_limit_ms must be a positive integer".into())
        })
        .transpose()
}

fn seed_override(overrides: &serde_json::Map<String, Value>) -> Result<Option<u64>, String> {
    overrides
        .get("seed")
        .map(|value| {
            value
                .as_u64()
                .ok_or_else(|| "solver seed must be an unsigned integer".into())
        })
        .transpose()
}

/// Validate a declared constraint check without discovering or launching a solver.
pub(crate) fn validate_constraint_check(input: &Value) -> Result<(), String> {
    if let Some(fields) = input.as_object() {
        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "script" | "claims" | "solver"))
            || fields.contains_key("script") == fields.contains_key("claims")
        {
            return Err("constraint check requires exactly one of script or claims, and accepts an optional solver".into());
        }
        if fields
            .get("claims")
            .is_some_and(|claims| !claims.is_array())
        {
            return Err("constraint claims must be an array".into());
        }
        if let Some(solver) = fields.get("solver") {
            let overrides = admitted_overrides(solver)?;
            requested_backend(overrides)?;
            time_limit_override(overrides)?;
            seed_override(overrides)?;
        }
    }
    smt::prepare_input(input)
        .map(|_| ())
        .map_err(|error| error.receipt_message())
}

impl OperationExecutor for SmtExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(kind, OperationKind::ConstraintCheck)
    }

    fn execute(&self, op: &Operation, ctx: &ExecutionContext) -> ExecutionReceipt {
        self.execute_inner(op, ctx, &never_cancelled)
    }
}

fn never_cancelled() -> Option<String> {
    None
}

/// Predicate filter: keep the rows whose (optionally field-extracted) numeric
/// value satisfies a comparison. Input shape:
/// `{ "rows": [..], "predicate": { "op": ">", "value": 2, "field": null } }`.
pub struct PredicateExecutor;

impl OperationExecutor for PredicateExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(kind, OperationKind::PredicateFilter)
    }

    fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
        let rows = op
            .input_key
            .get("rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let predicate = op.input_key.get("predicate");
        let comparator = predicate
            .and_then(|p| p.get("op"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let field = predicate
            .and_then(|p| p.get("field"))
            .and_then(Value::as_str);
        let threshold = predicate
            .and_then(|p| p.get("value"))
            .and_then(Value::as_f64);

        let kept: Vec<Value> = rows
            .iter()
            .filter(|row| {
                row_number(row, field)
                    .zip(threshold)
                    .is_some_and(|(x, t)| compares(comparator, x, t))
            })
            .cloned()
            .collect();

        let input_count = rows.len();
        let output_count = kept.len();
        let output = json!({
            "kept": kept,
            "input_count": input_count,
            "output_count": output_count,
        });
        let cost = CostEstimate {
            cpu_ms: input_count as f64,
            quality: 1.0,
            ..CostEstimate::default()
        };
        ExecutionReceipt::finalize(op, ExecutorKind::CpuAffordance, cost, output)
            .with_unobserved_cpu()
    }
}

/// The number a predicate reads from a row: a JSON pointer when the field
/// starts with `/`, a top-level key otherwise, or the row itself.
fn row_number(row: &Value, field: Option<&str>) -> Option<f64> {
    match field {
        Some(f) if f.starts_with('/') => row.pointer(f).and_then(Value::as_f64),
        Some(f) => row.get(f).and_then(Value::as_f64),
        None => row.as_f64(),
    }
}

/// Whether `x` stands in `comparator` to `t`; an unknown comparator keeps
/// nothing.
fn compares(comparator: &str, x: f64, t: f64) -> bool {
    match comparator {
        ">" => x > t,
        ">=" => x >= t,
        "<" => x < t,
        "<=" => x <= t,
        "==" => (x - t).abs() < f64::EPSILON,
        "!=" => (x - t).abs() >= f64::EPSILON,
        _ => false,
    }
}

/// Source-reliability estimate via a Beta-Bernoulli posterior. Input shape:
/// `{ "corroborations": u, "contradictions": u, "prior_alpha": 1, "prior_beta": 1 }`.
/// Emits the posterior mean, variance, and a 95% credible interval (normal
/// approximation on the Beta, clamped to [0, 1]).
pub struct ReliabilityExecutor;

impl OperationExecutor for ReliabilityExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(kind, OperationKind::ProbabilisticReliability)
    }

    fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
        let field = |name: &str, default: f64| {
            op.input_key
                .get(name)
                .and_then(Value::as_f64)
                .unwrap_or(default)
        };
        let alpha = field("prior_alpha", 1.0) + field("corroborations", 0.0);
        let beta = field("prior_beta", 1.0) + field("contradictions", 0.0);
        let total = alpha + beta;
        let mean = alpha / total;
        let variance = (alpha * beta) / (total * total * (total + 1.0));
        let sd = variance.sqrt();
        let lower = (mean - 1.96 * sd).clamp(0.0, 1.0);
        let upper = (mean + 1.96 * sd).clamp(0.0, 1.0);
        let output = json!({
            "posterior_alpha": alpha,
            "posterior_beta": beta,
            "mean": mean,
            "variance": variance,
            "credible_interval_95": [lower, upper],
            "interval_method": "normal_approximation",
        });
        let cost = CostEstimate {
            cpu_ms: 1.0,
            quality: 1.0,
            ..CostEstimate::default()
        };
        ExecutionReceipt::finalize(op, ExecutorKind::CpuAffordance, cost, output)
            .with_unobserved_cpu()
    }
}

/// Graph algorithms, delegating to the crate's [`GraphAffordanceEngine`].
/// Requires a snapshot in the [`ExecutionContext`]. ShortestPath reads
/// `source`, `target`, and optional `max_depth` from the operation input.
pub struct GraphExecutor;

impl OperationExecutor for GraphExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(
            kind,
            OperationKind::GraphPageRank
                | OperationKind::GraphCommunity
                | OperationKind::GraphShortestPath
        )
    }

    fn execute(&self, op: &Operation, ctx: &ExecutionContext) -> ExecutionReceipt {
        let Some(snapshot) = ctx.snapshot.as_ref() else {
            return ExecutionReceipt::error(
                op,
                ExecutorKind::CpuAffordance,
                "graph executor requires a snapshot in the ExecutionContext",
            );
        };
        let request = match op.kind {
            OperationKind::GraphPageRank => GraphAffordanceRequest::PageRank {
                damping: 0.85,
                max_iter: 100,
                tolerance: 1e-6,
            },
            OperationKind::GraphCommunity => GraphAffordanceRequest::Communities,
            OperationKind::GraphShortestPath => GraphAffordanceRequest::ShortestPath {
                source: op
                    .input_key
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                target: op
                    .input_key
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                max_depth: op
                    .input_key
                    .get("max_depth")
                    .and_then(Value::as_u64)
                    .unwrap_or(8) as usize,
            },
            _ => {
                return ExecutionReceipt::error(
                    op,
                    ExecutorKind::CpuAffordance,
                    "graph executor does not support this operation kind",
                );
            }
        };
        let receipt = GraphAffordanceEngine::run(snapshot, request);
        ExecutionReceipt::finalize(
            op,
            ExecutorKind::CpuAffordance,
            receipt.cost,
            receipt.payload,
        )
        .with_unobserved_cpu()
    }
}

/// Claim verification against the graph, delegating to
/// [`verify_claims_against_graph`]. Input shape: `{ "checks": [ClaimCheck, ..] }`.
pub struct VerificationExecutor;

impl OperationExecutor for VerificationExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        matches!(kind, OperationKind::VerificationCheck)
    }

    fn execute(&self, op: &Operation, ctx: &ExecutionContext) -> ExecutionReceipt {
        let Some(snapshot) = ctx.snapshot.as_ref() else {
            return ExecutionReceipt::error(
                op,
                ExecutorKind::Verification,
                "verification executor requires a snapshot in the ExecutionContext",
            )
            .with_evidence(vec![EvidenceClass::Unresolved])
            .with_unobserved_cpu();
        };
        let Some(checks) = op
            .input_key
            .get("checks")
            .cloned()
            .and_then(|v| serde_json::from_value::<Vec<ClaimCheck>>(v).ok())
        else {
            return ExecutionReceipt::error(
                op,
                ExecutorKind::Verification,
                "verification requires a well-formed 'checks' array",
            )
            .with_evidence(vec![EvidenceClass::Unresolved])
            .with_unobserved_cpu();
        };
        let receipt = verify_claims_against_graph(snapshot, &checks);
        let mut output = serde_json::to_value(&receipt).unwrap_or(Value::Null);
        let evidence = if receipt.checked_claims == 0 {
            output["error"] = json!("invalid structural obligations");
            EvidenceClass::Unresolved
        } else {
            EvidenceClass::StructuralValidation
        };
        let cost = CostEstimate {
            quality: u8::from(receipt.checked_claims != 0) as f64,
            ..CostEstimate::default()
        };
        ExecutionReceipt::finalize(op, ExecutorKind::Verification, cost, output)
            .with_evidence(vec![evidence])
            .with_unobserved_cpu()
    }
}

/// A set of executors, tried in registration order. `execute` returns `None`
/// when no registered executor supports the operation kind. The enclosing
/// runtime interprets absence and reports unavailable for required host routes.
pub struct ExecutorRegistry {
    executors: Vec<Box<dyn OperationExecutor>>,
}

impl ExecutorRegistry {
    pub fn new() -> Self {
        Self {
            executors: Vec::new(),
        }
    }

    /// The always-present CPU arms plus solver arms available in this build and
    /// on this host.
    pub fn with_default_cpu_arms() -> Self {
        let mut registry = Self::with_recomputation_arms();
        if let Some(executor) = SmtExecutor::discover() {
            registry.register(Box::new(executor));
        }
        #[cfg(feature = "cp")]
        registry.register(Box::new(cp::ConstraintOptimizeExecutor::default()));
        registry
    }

    /// The shipped arms whose result is recomputation over declared inputs and
    /// receipts already in the run: in-process, no solver subprocess, no host
    /// sandbox, no model route and no semantic worker. `with_default_cpu_arms`
    /// adds the solver arms on top of these, so this is exactly the subset an
    /// in-run overlap advance (CO-RUN-05) may dispatch without any caller
    /// service - a host contributes no code, process or route to what runs here.
    ///
    /// Every kind in [`is_recomputation_kind`] must have an arm in this
    /// registry; [`resumable`](crate::resumable) tests pin the two together so a
    /// kind cannot become overlap-eligible without a shipped arm behind it.
    #[must_use]
    pub(crate) fn with_recomputation_arms() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(PredicateExecutor));
        registry.register(Box::new(DatalogExecutor));
        registry.register(Box::new(EqualityExecutor));
        registry.register(Box::new(ReliabilityExecutor));
        registry.register(Box::new(GraphExecutor));
        registry.register(Box::new(SetExecutor));
        registry.register(Box::new(numeric::NumericExecutor));
        registry.register(Box::new(VerificationExecutor));
        registry
    }

    pub fn register(&mut self, executor: Box<dyn OperationExecutor>) {
        self.executors.push(executor);
    }

    pub fn executor_for(&self, kind: &OperationKind) -> Option<&dyn OperationExecutor> {
        self.executors
            .iter()
            .find(|executor| executor.supports(kind))
            .map(AsRef::as_ref)
    }

    pub fn execute(&self, op: &Operation, ctx: &ExecutionContext) -> Option<ExecutionReceipt> {
        self.executor_for(&op.kind)
            .map(|executor| executor.execute(op, ctx))
    }
}

impl Default for ExecutorRegistry {
    fn default() -> Self {
        Self::with_default_cpu_arms()
    }
}

/// A planned-and-executed run: the plan, the receipts from every operation an
/// executor ran, and the ledger with measured CPU costs overlaid.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionRun {
    pub plan: crate::OffloadPlan,
    pub receipts: Vec<ExecutionReceipt>,
    pub resolved_inputs: BTreeMap<String, Value>,
    pub ledger: OffloadLedger,
    #[serde(default)]
    pub calibration_samples: Vec<CalibrationSample>,
    #[serde(default)]
    pub learned_feedback: Vec<crate::feedback::LearnedFeedback>,
    /// Reservations and reconciled spend for this run, when a budget is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<crate::budget::BudgetSnapshot>,
}

/// Plan the operations, run each one that a shipped executor supports, and fold
/// the measured costs back into the ledger. The single entry point the MCP
/// server and Python binding share.
pub fn execute_operations(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: crate::PlannerConfig,
) -> ExecutionRun {
    let registry = ExecutorRegistry::with_default_cpu_arms();
    execute_operations_with_registry(operations, snapshot, config, &registry)
}

/// Execute with host-provided executors in addition to the crate's public
/// planning and binding semantics. Tests and hosts use this seam for synthesis
/// and sandbox executors while the default entry point remains CPU-only.
pub fn execute_operations_with_registry(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    config: crate::PlannerConfig,
    registry: &ExecutorRegistry,
) -> ExecutionRun {
    execute_operations_with_planner(
        operations,
        snapshot,
        &crate::OperationPlanner::new(config),
        registry,
    )
}

/// Run the actual selected learned or exact arm, with the host calibrator.
pub fn execute_operations_with_planner(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    planner: &crate::OperationPlanner,
    registry: &ExecutorRegistry,
) -> ExecutionRun {
    let budget = planner.config.budget.clone().map(BudgetLedger::new);
    execute_operations_with_services(operations, snapshot, planner, registry, budget.as_ref())
}

/// Run with the host's shared budget ledger. Reservations precede dispatch and
/// every terminal receipt reconciles its reservation exactly once.
pub fn execute_operations_with_services(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    planner: &crate::OperationPlanner,
    registry: &ExecutorRegistry,
    budget: Option<&BudgetLedger>,
) -> ExecutionRun {
    run_operations(operations, snapshot, planner, registry, budget).0
}

/// The chronological receipt list is an audit trail, not a map of results.
fn run_operations(
    operations: Vec<Operation>,
    snapshot: Option<GraphSnapshot>,
    planner: &crate::OperationPlanner,
    registry: &ExecutorRegistry,
    budget: Option<&BudgetLedger>,
) -> (ExecutionRun, BTreeMap<String, ExecutionReceipt>) {
    let mut plan = planner.plan(operations);
    let mut ledger = OffloadLedger::default();
    ledger.record_plan(&plan);
    let ctx = ExecutionContext { snapshot };
    let services = RunServices {
        planner,
        registry,
        ctx: &ctx,
        budget,
    };
    let mut run = RunAccumulator::default();
    for index in 0..plan.steps.len() {
        crate::replan::revise_ready_steps(
            &mut plan,
            &mut ledger,
            &[index],
            &run.receipts_by_id,
            planner,
        );
        run.run_step(&plan.steps[index], &services, &mut ledger);
    }
    let result = ExecutionRun {
        plan,
        receipts: run.receipts,
        resolved_inputs: run.resolved_inputs,
        ledger,
        calibration_samples: Vec::new(),
        learned_feedback: run.learned_feedback,
        budget: budget.map(BudgetLedger::snapshot),
    };
    (result, run.receipts_by_id)
}

pub(crate) fn with_binding_dependencies(mut operations: Vec<Operation>) -> Vec<Operation> {
    let ids: BTreeSet<String> = operations
        .iter()
        .map(|operation| operation.operation_id.clone())
        .collect();
    for operation in &mut operations {
        let mut dependencies: BTreeSet<String> = operation.dependencies.iter().cloned().collect();
        dependencies.extend(
            collect_binding_targets(&operation.input_key)
                .into_iter()
                .filter(|target| ids.contains(target)),
        );
        operation.dependencies = dependencies.into_iter().collect();
    }
    operations
}

/// The receipt that answers a resolved step without dispatch, checked in
/// order: a pre-dispatch refusal, a cached replay, then a refused synthesis
/// prompt.
fn settled_before_dispatch(
    op: &Operation,
    step: &crate::PlannedOperation,
    services: &RunServices<'_>,
) -> Option<ExecutionReceipt> {
    pre_dispatch_refusal(op, step, services.registry)
        .or_else(|| replay_selected_cache(op, step, services.planner))
        .or_else(|| {
            admit_synthesis_prompt(
                op,
                step,
                &services.planner.config.prompt_policy,
                &services.planner.runtime.counters,
            )
            .map(|refusal| {
                ExecutionReceipt::prompt_refused(op, step.selected.executor.clone(), &refusal)
            })
        })
}

/// Borrowed runtime services shared by every step of one run.
struct RunServices<'a> {
    planner: &'a crate::OperationPlanner,
    registry: &'a ExecutorRegistry,
    ctx: &'a ExecutionContext,
    budget: Option<&'a BudgetLedger>,
}

#[derive(Default)]
struct RunAccumulator {
    receipts: Vec<ExecutionReceipt>,
    learned_feedback: Vec<crate::feedback::LearnedFeedback>,
    receipts_by_id: BTreeMap<String, ExecutionReceipt>,
    resolved_inputs: BTreeMap<String, Value>,
}

impl RunAccumulator {
    fn record(&mut self, receipt: ExecutionReceipt, ledger: &mut OffloadLedger) {
        ledger.record_measured(&receipt);
        self.receipts_by_id
            .insert(receipt.operation_id.clone(), receipt.clone());
        self.receipts.push(receipt);
    }

    fn run_step(
        &mut self,
        step: &crate::PlannedOperation,
        services: &RunServices<'_>,
        ledger: &mut OffloadLedger,
    ) {
        let (op, reservation) = match self.admit(step, services, ledger) {
            ControlFlow::Continue(admitted) => admitted,
            ControlFlow::Break(receipt) => return self.record(receipt, ledger),
        };
        if !op.requires_local_execution()
            && matches!(step.selected.executor, ExecutorKind::Learned { .. })
        {
            return self.run_learned(&op, step, services, ledger, reservation);
        }
        if let Some(receipt) = dispatch_registered(&op, step, services.registry, services.ctx) {
            let receipt = account_dispatch(&op, receipt, services.budget, reservation.as_ref());
            self.record(receipt, ledger);
        } else if let Some((budget, reservation)) = services.budget.zip(reservation.as_ref()) {
            budget
                .cancel(reservation)
                .expect("reservation belongs to this ledger");
        }
    }

    /// Settles a step before dispatch when it is blocked, its input does not
    /// bind, a pre-dispatch check answers it, or the budget refuses it;
    /// otherwise yields the resolved operation and its budget hold.
    fn admit(
        &mut self,
        step: &crate::PlannedOperation,
        services: &RunServices<'_>,
        ledger: &mut OffloadLedger,
    ) -> ControlFlow<ExecutionReceipt, (Operation, Option<Reservation>)> {
        if let Some(block) = &step.blocked {
            return ControlFlow::Break(ExecutionReceipt::blocked(
                &step.operation,
                step.selected.executor.clone(),
                block,
            ));
        }
        let op = self.resolve_input(step, services, ledger)?;
        if let Some(receipt) = settled_before_dispatch(&op, step, services) {
            return ControlFlow::Break(receipt);
        }
        match reserve_for(services.budget, &op, step) {
            Ok(reservation) => ControlFlow::Continue((op, reservation)),
            Err(error) => ControlFlow::Break(ExecutionReceipt::budget_refused(
                &op,
                step.selected.executor.clone(),
                &error,
            )),
        }
    }

    /// Binds the step's input to earlier receipts, recording what it resolved
    /// to, or the unresolved input beside a binding error.
    fn resolve_input(
        &mut self,
        step: &crate::PlannedOperation,
        services: &RunServices<'_>,
        ledger: &mut OffloadLedger,
    ) -> ControlFlow<ExecutionReceipt, Operation> {
        match prepare_operation_input(step, &self.receipts_by_id, &services.planner.config, ledger)
        {
            Ok(op) => {
                self.resolved_inputs
                    .insert(op.operation_id.clone(), op.input_key.clone());
                ControlFlow::Continue(op)
            }
            Err(error) => {
                self.resolved_inputs.insert(
                    step.operation.operation_id.clone(),
                    step.operation.input_key.clone(),
                );
                ControlFlow::Break(ExecutionReceipt::binding_error(
                    &step.operation,
                    step.selected.executor.clone(),
                    error,
                ))
            }
        }
    }

    /// Close the learned attempt before replanning; the fallback owns its own hold.
    fn run_learned(
        &mut self,
        op: &Operation,
        step: &crate::PlannedOperation,
        services: &RunServices<'_>,
        ledger: &mut OffloadLedger,
        reservation: Option<Reservation>,
    ) {
        let RunServices {
            planner,
            registry,
            ctx,
            budget,
        } = *services;
        let mut residual = op.clone();
        let mut fallback_planner = std::borrow::Cow::Borrowed(planner);
        let first_attempt = self.receipts.len();
        let (dispatch, feedback) = dispatch_learned(
            &mut residual,
            step,
            &mut fallback_planner,
            budget,
            reservation.as_ref(),
        );
        self.learned_feedback.extend(feedback);
        match dispatch {
            LearnedDispatch::Terminal(receipt) => {
                self.record(receipt, ledger);
                return;
            }
            LearnedDispatch::Retry(handoff) => self.receipts.extend(handoff),
        }
        let (fallback, mut terminal_results) = run_operations(
            vec![residual],
            ctx.snapshot.clone(),
            &fallback_planner,
            registry,
            budget,
        );
        self.resolved_inputs.extend(fallback.resolved_inputs);
        self.learned_feedback.extend(fallback.learned_feedback);
        self.receipts.extend(fallback.receipts);
        if let Some(receipt) = terminal_results.remove(&op.operation_id) {
            // A single-operation fallback appends its terminal result last,
            // but only the binding map can tell us whether it exists at all.
            let last = self.receipts.len() - 1;
            ledger.record_measured_after(&receipt, &self.receipts[first_attempt..last]);
            self.receipts_by_id.insert(op.operation_id.clone(), receipt);
        } else {
            ledger.record_unfinished_attempts(&op.operation_id, &self.receipts[first_attempt..]);
        }
    }
}

pub(crate) enum LearnedDispatch {
    Terminal(ExecutionReceipt),
    /// A retry may have no receipt when the bound operation was not accepted.
    Retry(Option<ExecutionReceipt>),
}

/// Both runtimes settle a learned call before choosing or reserving another arm.
pub(crate) fn dispatch_learned(
    op: &mut Operation,
    step: &crate::PlannedOperation,
    planner: &mut std::borrow::Cow<'_, crate::OperationPlanner>,
    budget: Option<&BudgetLedger>,
    reservation: Option<&Reservation>,
) -> (LearnedDispatch, Option<crate::feedback::LearnedFeedback>) {
    let Some((receipt, feedback)) = planner.runtime.registry.execute(
        op,
        &step.selected.executor,
        planner.runtime.calibrator.as_ref(),
    ) else {
        if let Some((budget, reservation)) = budget.zip(reservation) {
            assert!(budget.release_undispatched(reservation));
        }
        // Binding can invalidate the arm's acceptance predicate. Exclude it
        // from this step's replanning without changing the caller's registry.
        if let ExecutorKind::Learned { executor_id, .. } = &step.selected.executor {
            planner.to_mut().runtime.registry.unregister(executor_id);
        }
        op.candidates
            .retain(|candidate| candidate.executor != step.selected.executor);
        return (LearnedDispatch::Retry(None), None);
    };
    let dispatch =
        if let Err(reason) = crate::resumable::validate_synthesis_output(op, &receipt.output) {
            // A schema violation invalidates the result, not the work already done.
            // Do not pass malformed output to another arm, including as handoff input.
            let receipt = receipt.resealed(|receipt| {
                receipt.output = json!({"error": reason});
                receipt.evidence = vec![EvidenceClass::Unresolved];
                receipt.cost.quality = 0.0;
            });
            LearnedDispatch::Terminal(
                settle_learned_attempt(op, &receipt, budget, reservation).unwrap_or(receipt),
            )
        } else if receipt
            .fitness
            .is_some_and(|fitness| fitness + f64::EPSILON < op.quality_floor)
        {
            if let Some(rejected) = settle_learned_attempt(op, &receipt, budget, reservation) {
                LearnedDispatch::Terminal(rejected)
            } else {
                learned::handoff_input(op, &receipt);
                LearnedDispatch::Retry(Some(receipt))
            }
        } else {
            LearnedDispatch::Terminal(account_dispatch(op, receipt, budget, reservation))
        };
    (dispatch, Some(feedback))
}

/// Settle an attempt as-is, returning an unresolved receipt if accounting fails.
fn settle_learned_attempt(
    op: &Operation,
    receipt: &ExecutionReceipt,
    budget: Option<&BudgetLedger>,
    reservation: Option<&Reservation>,
) -> Option<ExecutionReceipt> {
    let (budget, reservation) = budget.zip(reservation)?;
    budget
        .reconcile(reservation, receipt)
        .err()
        .map(|error| fail_accounting(op, receipt, budget, reservation, error))
}

pub(crate) fn pre_dispatch_refusal(
    op: &Operation,
    step: &crate::PlannedOperation,
    registry: &ExecutorRegistry,
) -> Option<ExecutionReceipt> {
    if op.kind == OperationKind::CodeExec
        && !matches!(
            step.selected.executor,
            ExecutorKind::Cache | ExecutorKind::Learned { .. }
        )
        && registry.executor_for(&op.kind).is_none()
    {
        return Some(code_exec_unavailable(op));
    }
    // A missing synthesis capability is refused before any allowance is held, so
    // a saturated budget cannot misreport it as a budget refusal.
    if op.kind == OperationKind::UnarySynthesis && registry.executor_for(&op.kind).is_none() {
        return Some(sygus::unavailable_receipt(op));
    }
    temporal_admission(op)
}

fn code_exec_unavailable(op: &Operation) -> ExecutionReceipt {
    ExecutionReceipt::refused(
        op,
        ExecutorKind::CpuAffordance,
        json!({"status": "unavailable", "error": "no host CodeExec executor is registered"}),
    )
    .with_unobserved_cpu()
}

/// A selected cache route must still have fresh evidence at dispatch, including
/// after a host restarts. It can neither return stale data nor authorize new work.
pub(crate) fn replay_selected_cache(
    op: &Operation,
    step: &crate::PlannedOperation,
    planner: &crate::OperationPlanner,
) -> Option<ExecutionReceipt> {
    if op.requires_local_execution() || step.selected.executor != ExecutorKind::Cache {
        return None;
    }
    let lookup = planner
        .cache
        .lookup_for_execution(op, planner.config.graph_version);
    if let Some(entry) = lookup
        .entry
        .filter(|_| lookup.status == crate::CacheLookupStatus::Fresh)
    {
        return Some(admit_quality(op, ExecutionReceipt::from_cache(op, &entry)));
    }
    Some(
        ExecutionReceipt::refused(
            op,
            ExecutorKind::Cache,
            json!({"status": "cache_unavailable", "error": "selected cache route has no fresh evidence for the execution input"}),
        )
        .with_unobserved_cpu(),
    )
}

/// Admission for the resolved temporal template, including a template selected
/// by a producer binding after the initial plan was created.
fn temporal_admission(op: &Operation) -> Option<ExecutionReceipt> {
    if !temporal::requested(op) {
        return None;
    }
    if !temporal::ARIES_AVAILABLE {
        return Some(temporal::unavailable_receipt(op));
    }
    let candidate = crate::temporal_candidate(op);
    crate::quality_block(op, &candidate)
        .map(|block| ExecutionReceipt::blocked(op, candidate.executor, &block))
}

/// Reserve the selected route's estimate before dispatch. Model-touching
/// routes reserve tokens; exact routes reserve their CPU estimate.
pub(crate) fn reserve_for(
    budget: Option<&BudgetLedger>,
    op: &Operation,
    step: &crate::PlannedOperation,
) -> Result<Option<Reservation>, BudgetError> {
    let Some(budget) = budget else {
        return Ok(None);
    };
    let resolved_candidate;
    let selected = if temporal::requested(op) {
        if !temporal::ARIES_AVAILABLE {
            return Ok(None);
        }
        resolved_candidate = crate::temporal_candidate(op);
        &resolved_candidate
    } else {
        &step.selected
    };
    let kind = if selected.executor.is_model() || op.kind == OperationKind::NeuralSynthesis {
        SpendKind::Synthesis
    } else {
        SpendKind::ExactWork
    };
    budget
        .reserve_invocation(
            &op.operation_id,
            &op.operation_id,
            kind,
            selected.cost,
            selected.model_id.as_deref(),
        )
        .map(Some)
}

pub(crate) fn reconcile(
    budget: Option<&BudgetLedger>,
    reservation: Option<&Reservation>,
    receipt: &ExecutionReceipt,
) -> Result<(), BudgetError> {
    if let (Some(budget), Some(reservation)) = (budget, reservation) {
        budget.reconcile(reservation, receipt)?;
    }
    Ok(())
}

/// A broken executor receipt cannot turn an admitted hold into measured zero.
/// Keep its exposure and prevent downstream steps from binding the bad output.
pub(crate) fn account_dispatch(
    op: &Operation,
    receipt: ExecutionReceipt,
    budget: Option<&BudgetLedger>,
    reservation: Option<&Reservation>,
) -> ExecutionReceipt {
    let (Some(budget), Some(reservation)) = (budget, reservation) else {
        return admit_quality(op, receipt);
    };
    if let Err(error) = crate::budget::validate_receipt(reservation, &receipt) {
        return fail_accounting(op, &receipt, budget, reservation, error);
    }
    let receipt = admit_quality(op, receipt);
    match budget.reconcile(reservation, &receipt) {
        Ok(()) => receipt,
        Err(error) => fail_accounting(op, &receipt, budget, reservation, error),
    }
}

fn fail_accounting(
    op: &Operation,
    rejected: &ExecutionReceipt,
    budget: &BudgetLedger,
    reservation: &Reservation,
    error: BudgetError,
) -> ExecutionReceipt {
    let _ = budget.cancel(reservation);
    // Preserve the provider's claim for recovery without treating it as a
    // settlement, exposing its output, or changing the reservation identity.
    let mut receipt = ExecutionReceipt::error(op, rejected.executor.clone(), &error.to_string());
    receipt.output["accounting_evidence"] = json!({
        "reservation_id": reservation.reservation_id,
        "reported_operation_id": rejected.operation_id,
        "reported_receipt_hash": rejected.receipt_hash,
        "reported_model_id": rejected.model_id,
        "reported_cost": rejected.cost,
        "reported_cpu_time_observation": rejected.cpu_time_observation,
    });
    receipt
        .with_evidence(vec![EvidenceClass::Unresolved])
        .with_unobserved_cpu()
}

/// Apply the explicit quality policy to a produced receipt. `require` with a
/// below-minimum result becomes an unresolved blocked receipt; a
/// `permit_degraded` result is labeled degraded. Absent policy keeps v0.
pub(crate) fn admit_quality(op: &Operation, receipt: ExecutionReceipt) -> ExecutionReceipt {
    use crate::contracts::QualityPolicy;
    let (metric, minimum, permit_degraded) = match &op.quality_policy {
        Some(QualityPolicy::Require { metric, minimum }) => (metric, f64::from(*minimum), false),
        Some(QualityPolicy::PermitDegraded { metric, minimum }) => {
            (metric, f64::from(*minimum), true)
        }
        _ => return receipt,
    };
    let achieved = receipt.cost.quality;
    if achieved.is_finite() && achieved + f64::EPSILON >= minimum {
        return receipt;
    }
    let block = QualityBlock {
        metric: metric.as_str().to_string(),
        minimum,
        best_available_quality: achieved,
        reason: format!(
            "result quality {achieved} is below the required {} minimum {minimum}",
            metric.as_str()
        ),
    };
    if permit_degraded {
        return receipt.with_degraded(DegradedOutcome {
            metric: block.metric,
            minimum: block.minimum,
            achieved,
            reason: block.reason,
        });
    }
    let mut blocked = ExecutionReceipt::blocked(op, receipt.executor.clone(), &block);
    blocked.cost = receipt.cost;
    blocked.model_id = receipt.model_id;
    blocked.cpu_time_observation = receipt.cpu_time_observation;
    blocked.quality_reports = receipt.quality_reports;
    blocked.coverage = receipt.coverage;
    blocked.receipt_hash = blocked.computed_hash();
    blocked
}

fn execute_registered_or_operation_override(
    registry: &ExecutorRegistry,
    op: &Operation,
    ctx: &ExecutionContext,
) -> Option<ExecutionReceipt> {
    registry.execute(op, ctx).or_else(|| {
        SmtExecutor::for_operation_override(op).map(|executor| executor.execute(op, ctx))
    })
}

/// Dispatch a non-learned, non-cache selected arm through the registry. A
/// local affordance may use an operation-level solver override; solver kinds
/// without a registered executor stay unexecuted.
pub(crate) fn dispatch_registered(
    op: &Operation,
    step: &crate::PlannedOperation,
    registry: &ExecutorRegistry,
    ctx: &ExecutionContext,
) -> Option<ExecutionReceipt> {
    if temporal::requested(op) {
        if !temporal::ARIES_AVAILABLE {
            return Some(temporal::unavailable_receipt(op));
        }
        return Some(
            registry
                .execute(op, ctx)
                .unwrap_or_else(|| temporal::unavailable_receipt(op)),
        );
    }
    if op.kind == OperationKind::EqualityRewrite {
        return Some(
            registry
                .execute(op, ctx)
                .unwrap_or_else(|| equality::unavailable_receipt(op)),
        );
    }
    if op.kind == OperationKind::CodeExec {
        return Some(
            registry
                .execute(op, ctx)
                .unwrap_or_else(|| code_exec_unavailable(op)),
        );
    }
    if op.kind == OperationKind::UnarySynthesis {
        return Some(
            registry
                .execute(op, ctx)
                .unwrap_or_else(|| sygus::unavailable_receipt(op)),
        );
    }
    let local_affordance = matches!(
        step.selected.executor,
        ExecutorKind::CpuAffordance | ExecutorKind::Verification
    ) && step.selected.affordance_id.as_deref()
        == crate::cpu_affordance_id(&step.operation);
    if local_affordance {
        execute_registered_or_operation_override(registry, op, ctx)
    } else if matches!(
        op.kind,
        OperationKind::ConstraintCheck | OperationKind::ConstraintOptimize
    ) {
        None
    } else {
        registry.execute(op, ctx)
    }
}

/// The one rendering of an output schema instruction, and the only place its
/// wording exists. A dispatcher that appends it hands the host more bytes than
/// the bare prompt carries, so it is either counted in the prompt (see
/// [`crate::context::PromptPolicy::with_schema_projection`]) or it is invisible
/// to admission. Both the counted projection and the native sampling message go
/// through here, so they cannot drift apart.
pub(crate) fn schema_message(prompt: &str, schema: &Value) -> String {
    format!(
        "{prompt}\n\nReturn one JSON value matching this schema in a single text block without Markdown fences.\n{schema}"
    )
}

/// The prompt bytes a synthesis step hands the host. Both runtime paths take
/// the prompt from here, so strict admission counts exactly what is dispatched:
/// a packet render is a string, and any other resolved input is the same
/// canonical JSON text the request builder would send.
pub(crate) fn synthesis_prompt(op: &Operation) -> String {
    match &op.input_key {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

/// The prompt a synthesis step hands the host once the transport has appended
/// its output schema instruction — the text a projecting policy counts. An
/// operation without a schema projects to the same bytes [`synthesis_prompt`]
/// returns, so projection never invents a charge.
pub(crate) fn projected_synthesis_prompt(op: &Operation) -> String {
    let prompt = synthesis_prompt(op);
    match crate::resumable::synthesis_schema(op) {
        Some(schema) => schema_message(&prompt, schema),
        None => prompt,
    }
}

/// CO-CTX-02: admit a synthesis prompt before any budget hold or external
/// dispatch, under the plan's [`crate::context::PromptPolicy`]. `None` means dispatch may
/// proceed; `Some(refusal)` names what the host must change, and leaves the
/// caller to record or surface it with [`ExecutionReceipt::prompt_refused`].
///
/// Legacy requests and replays are not admitted against a prompt limit.
pub(crate) fn admit_synthesis_prompt(
    op: &Operation,
    step: &crate::PlannedOperation,
    policy: &crate::context::PromptPolicy,
    counters: &crate::context::TokenCounters,
) -> Option<crate::context::AdmissionRefusal> {
    if policy.is_legacy()
        || op.kind != OperationKind::NeuralSynthesis
        || matches!(step.selected.executor, ExecutorKind::Cache)
    {
        return None;
    }
    let prompt = if policy.projects_schema() {
        projected_synthesis_prompt(op)
    } else {
        synthesis_prompt(op)
    };
    match policy.admit(counters, &prompt) {
        crate::context::Admission::Unchecked | crate::context::Admission::Fitted { .. } => None,
        crate::context::Admission::Refused(reason) => Some(reason),
    }
}

/// Whether this kind's result is pure recomputation over declared inputs and
/// receipts already in the run, with no model call, no host sandbox, no solver
/// process and no semantic worker. The match is exhaustive so a new operation
/// kind is classified deliberately rather than inheriting dispatch rights.
///
/// This is narrower than what a checkpoint append may *declare*
/// ([`crate::resumable::adaptive`]): an append only queues work that the reply
/// path later runs under the host's own registry and solver boundaries, while an
/// in-run overlap advance runs the operation now with no caller service at all.
/// The solver kinds are the difference: declaring a constraint check or optimize
/// is exact preparation, while running one needs a solver process or a search
/// the host bounds and may cancel - neither belongs to a call that overlaps an
/// outstanding inference request. [`ExecutorRegistry::with_recomputation_arms`]
/// ships an arm for every kind this accepts.
#[must_use]
pub(crate) fn is_recomputation_kind(kind: &OperationKind) -> bool {
    match kind {
        OperationKind::PredicateFilter
        | OperationKind::DatalogDerivation
        | OperationKind::ProbabilisticReliability
        | OperationKind::GraphPageRank
        | OperationKind::GraphCommunity
        | OperationKind::GraphShortestPath
        | OperationKind::SetIntersection
        | OperationKind::AdamicAdar
        | OperationKind::NumericCalculation
        | OperationKind::VerificationCheck
        | OperationKind::EqualityRewrite => true,
        // A model request: the frontier owns it, and it is never local CPU work.
        OperationKind::NeuralSynthesis => false,
        // Theorem owns access to live context; the portable kind only names it.
        OperationKind::ContextQuery | OperationKind::ContextRecall => false,
        // Planned onto a model or learned route; no shipped CPU arm exists.
        OperationKind::CodeSynthesisSurrogate => false,
        // The qualified synthesis route invokes a native solver.
        OperationKind::UnarySynthesis => false,
        // Host-sandboxed code: caller-provided, and it may observe or change
        // state outside the run. Bounding it is the open CO-RUN-07 gate.
        OperationKind::CodeExec => false,
        // Solver routes: z3 or cvc5 run as subprocesses, and the temporal
        // template needs an installed Aries the host owns. Their cost and
        // cancellation belong to a host boundary this call does not have.
        OperationKind::ConstraintCheck | OperationKind::ConstraintOptimize => false,
    }
}

/// Whether a planned step may be dispatched by an in-run overlap advance: a pure
/// recomputation kind *and* the route the run recorded for it is this crate's own
/// shipped local affordance. Both halves are required: the kind names what the
/// operation may do, and the recorded route says which arm answers it, so an
/// operation the planner sent to a cache, learned, model or host arm is never
/// rerouted here.
///
/// This is deliberately stricter than the local-affordance test the dispatch
/// path uses to decide whether a recorded route may take an operation-level
/// solver override. The overlap must know exactly which shipped arm will run
/// and must be able to promise that no caller code, process or route stands
/// behind it. An absent affordance id is not a shipped route here.
#[must_use]
pub(crate) fn is_shipped_recomputation_route(step: &crate::PlannedOperation) -> bool {
    is_recomputation_kind(&step.operation.kind)
        && matches!(
            step.selected.executor,
            ExecutorKind::CpuAffordance | ExecutorKind::Verification
        )
        && crate::cpu_affordance_id(&step.operation)
            .is_some_and(|affordance| step.selected.affordance_id.as_deref() == Some(affordance))
}

pub(crate) fn prepare_operation_input(
    step: &crate::PlannedOperation,
    receipts_by_id: &BTreeMap<String, ExecutionReceipt>,
    config: &crate::PlannerConfig,
    ledger: &mut OffloadLedger,
) -> Result<Operation, BindingError> {
    let mut operation = step.operation.clone();
    let declared = operation.input_key.clone();
    operation.input_key = resolve_bindings(&declared, receipts_by_id)?;

    if operation.kind != OperationKind::NeuralSynthesis {
        return Ok(operation);
    }
    let has_dependencies = operation
        .dependencies
        .iter()
        .any(|dependency| receipts_by_id.contains_key(dependency));
    if !has_dependencies {
        return Ok(operation);
    }

    let context =
        ResolvedContext::from_resolved_input(&declared, &operation.input_key, receipts_by_id);
    let packet = ContextPacket::pack(&context, DEFAULT_FACT_TOKEN_BUDGET);
    let cpu_cost = operation
        .dependencies
        .iter()
        .filter_map(|dependency| receipts_by_id.get(dependency))
        .fold(CostEstimate::default(), |mut total, receipt| {
            total.prompt_tokens += receipt.cost.prompt_tokens;
            total.completion_tokens += receipt.cost.completion_tokens;
            total.gpu_seconds += receipt.cost.gpu_seconds;
            total.cpu_ms += if receipt.cpu_time_observation.is_observed() {
                receipt.cost.cpu_ms
            } else {
                // Preserve the plan's estimate rather than using a work-unit
                // counter or a zero placeholder as if it were timing.
                ledger
                    .entries
                    .iter()
                    .find(|entry| entry.operation_id == receipt.operation_id)
                    .map_or(0.0, |entry| entry.selected.cpu_ms)
            };
            total.latency_ms += receipt.cost.latency_ms;
            total.quality = total.quality.max(receipt.cost.quality);
            total
        });
    let decision = config.cost_weights.decide_injection(
        cpu_cost,
        packet.injected_tokens,
        step.selected.cost,
        step.baseline.cost,
    );
    if let Some(entry) = ledger
        .entries
        .iter_mut()
        .find(|entry| entry.operation_id == operation.operation_id)
    {
        entry.injection_decision = Some(decision);
        if decision.offload {
            entry.selected.prompt_tokens += packet.injected_tokens as f64;
            entry.tokens_saved = (entry.baseline.tokens() - entry.selected.tokens()).max(0.0);
        }
    }
    if decision.offload {
        operation.input_key = Value::String(packet.render());
    }
    Ok(operation)
}

impl OffloadLedger {
    /// Overlay the measured cost from an execution receipt onto the matching
    /// ledger entry, so totals reflect measured CPU cost rather than the
    /// planner's estimate. No-op if the operation is not in the ledger.
    pub fn record_measured(&mut self, receipt: &ExecutionReceipt) {
        self.record_measured_after(receipt, &[]);
    }

    /// Sum resources and wall time for sequential attempts. Only the terminal
    /// receipt supplies route and quality; an unobserved terminal CPU time
    /// retains the plan estimate, and unobserved handoff CPU adds nothing.
    pub(crate) fn record_measured_after(
        &mut self,
        receipt: &ExecutionReceipt,
        handoffs: &[ExecutionReceipt],
    ) {
        self.record_attempts(&receipt.operation_id, Some(receipt), handoffs);
    }

    /// Record work already incurred without presenting an attempt as a result.
    /// Keep the planned route, but do not claim a result quality or CPU estimate.
    pub(crate) fn record_unfinished_attempts(
        &mut self,
        operation_id: &str,
        handoffs: &[ExecutionReceipt],
    ) {
        if !handoffs.is_empty() {
            self.record_attempts(operation_id, None, handoffs);
        }
    }

    fn record_attempts(
        &mut self,
        operation_id: &str,
        terminal: Option<&ExecutionReceipt>,
        handoffs: &[ExecutionReceipt],
    ) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.operation_id == operation_id)
        {
            entry.selected = match terminal {
                Some(receipt) => {
                    let mut cost = receipt.cost;
                    if !receipt.cpu_time_observation.is_observed() {
                        cost.cpu_ms = entry.selected.cpu_ms;
                    }
                    if let Some(decision) =
                        entry.injection_decision.filter(|decision| decision.offload)
                    {
                        cost.prompt_tokens += decision.injected_tokens as f64;
                    }
                    entry.selected_executor = receipt.executor.clone();
                    cost
                }
                None => CostEstimate::default(),
            };
            for attempt in handoffs {
                entry.selected.prompt_tokens += attempt.cost.prompt_tokens;
                entry.selected.completion_tokens += attempt.cost.completion_tokens;
                entry.selected.gpu_seconds += attempt.cost.gpu_seconds;
                entry.selected.latency_ms += attempt.cost.latency_ms;
                if attempt.cpu_time_observation.is_observed() {
                    entry.selected.cpu_ms += attempt.cost.cpu_ms;
                }
            }
            entry.tokens_saved = (entry.baseline.tokens() - entry.selected.tokens()).max(0.0);
            entry.gpu_seconds_saved =
                (entry.baseline.gpu_seconds - entry.selected.gpu_seconds).max(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeRecord, NodeRecord};
    use crate::{CostEstimate, OperationPlanner, PhysicalCandidate, PlannerConfig};

    #[test]
    fn browser_voice_receipt_verifies_across_json_feature_sets() {
        // Actual public-origin WebGPU playback, not a generated hash fixture.
        let wire: Value =
            serde_json::from_str(include_str!("../../fixtures/voice-webgpu-receipt.json")).unwrap();
        let mut receipt: ExecutionReceipt =
            serde_json::from_value(wire["execution"].clone()).unwrap();
        assert_eq!(receipt.computed_hash(), receipt.receipt_hash);
        assert!(receipt.verify_hash());
        receipt.output["latency_ms"] = json!(15418);
        assert!(!receipt.verify_hash());
    }

    #[test]
    fn legacy_receipt_hash_remains_verifiable_but_not_mutable() {
        let operation = Operation::new("legacy-order", OperationKind::NeuralSynthesis);
        let mut receipt = ExecutionReceipt::finalize_with_model(
            &operation,
            ExecutorKind::Learned {
                executor_id: "legacy".into(),
                version: "v1".into(),
            },
            None,
            CostEstimate::default(),
            json!({"z": {"b": 1, "a": 2}, "a": 3}),
        );
        receipt.executor_id = Some("legacy".into());
        receipt.executor_version = Some("v1".into());
        receipt.receipt_hash = stable_hash(receipt.hash_payload());
        assert!(receipt.verify_hash());
        receipt.output["a"] = json!(4);
        assert!(!receipt.verify_hash());
    }

    #[test]
    fn receipt_cpu_observation_is_bound_by_current_and_legacy_hashes() {
        let operation = Operation::new("cpu-observation", OperationKind::NeuralSynthesis);
        let mut receipt = ExecutionReceipt::finalize_learned(
            &operation,
            "speech",
            "v1",
            CostEstimate::default(),
            json!({}),
            0.5,
        );
        let observed = receipt.clone();
        receipt.cpu_time_observation = ObservationAvailability::Unobserved;
        assert!(!receipt.verify_hash());
        receipt.receipt_hash = stable_hash(receipt.hash_payload());
        assert!(receipt.verify_hash());
        receipt.cpu_time_observation = ObservationAvailability::Observed;
        assert!(!receipt.verify_hash());
        let mut current = observed.with_unobserved_cpu();
        assert!(current.verify_hash());
        current.cpu_time_observation = ObservationAvailability::Observed;
        assert!(!current.verify_hash());
    }

    fn op_with_input(id: &str, kind: OperationKind, input: Value) -> Operation {
        Operation {
            input_key: input,
            ..Operation::new(id, kind)
        }
    }

    #[test]
    fn predicate_executor_keeps_rows_above_threshold() {
        let op = op_with_input(
            "flt",
            OperationKind::PredicateFilter,
            json!({ "rows": [1, 2, 3, 4], "predicate": { "op": ">", "value": 2 } }),
        );
        let receipt = PredicateExecutor.execute(&op, &ExecutionContext::default());
        assert_eq!(receipt.output["kept"], json!([3, 4]));
        assert_eq!(receipt.output["output_count"], json!(2));
        assert_eq!(receipt.cost.cpu_ms, 4.0);
        assert_eq!(receipt.executor, ExecutorKind::CpuAffordance);
    }

    #[test]
    fn reliability_executor_computes_beta_bernoulli_mean() {
        let op = op_with_input(
            "rel",
            OperationKind::ProbabilisticReliability,
            json!({ "corroborations": 3, "contradictions": 1 }),
        );
        let receipt = ReliabilityExecutor.execute(&op, &ExecutionContext::default());
        // priors (1,1) + (3,1) -> Beta(4,2), mean 4/6.
        assert_eq!(receipt.output["posterior_alpha"], json!(4.0));
        assert_eq!(receipt.output["posterior_beta"], json!(2.0));
        let mean = receipt.output["mean"].as_f64().unwrap();
        assert!((mean - 4.0 / 6.0).abs() < 1e-12);
    }

    #[test]
    fn datalog_executor_derives_transitive_closure() {
        let op = op_with_input(
            "dl",
            OperationKind::DatalogDerivation,
            json!({ "edges": [["a", "b"], ["b", "c"]] }),
        );
        let receipt = DatalogExecutor.execute(&op, &ExecutionContext::default());
        let closure = receipt.output["closure"].as_array().unwrap();
        // Base a->b, b->c plus the derived a->c.
        assert!(closure.contains(&json!(["a", "c"])));
        assert_eq!(receipt.output["derived_count"], json!(3));
    }

    #[test]
    fn graph_executor_runs_pagerank_from_snapshot() {
        let snapshot = GraphSnapshot {
            version: 1,
            nodes: vec![
                NodeRecord::new("a", ["N"], json!({})),
                NodeRecord::new("b", ["N"], json!({})),
            ],
            edges: vec![EdgeRecord::new("ab", "a", "LINKS", "b", json!({}))],
        };
        let op = Operation::new("rank", OperationKind::GraphPageRank);
        let receipt = GraphExecutor.execute(&op, &ExecutionContext::with_snapshot(snapshot));
        assert!(receipt.output["scores"]
            .as_object()
            .unwrap()
            .contains_key("a"));
        assert_eq!(receipt.cost.cpu_ms, 1.0); // one edge
    }

    #[test]
    fn verification_executor_checks_claims() {
        let snapshot = GraphSnapshot {
            version: 3,
            nodes: vec![NodeRecord::new("n:a", ["Thing"], json!({}))],
            edges: vec![],
        };
        let op = op_with_input(
            "ver",
            OperationKind::VerificationCheck,
            json!({ "checks": [{ "claim_id": "c1", "required_node_ids": ["n:a"] }] }),
        );
        let receipt = VerificationExecutor.execute(&op, &ExecutionContext::with_snapshot(snapshot));
        assert_eq!(receipt.output["passed"], json!(true));
        assert_eq!(receipt.executor, ExecutorKind::Verification);
        assert_eq!(receipt.evidence, [EvidenceClass::StructuralValidation]);
    }

    #[test]
    fn verification_never_passes_without_an_admitted_obligation() {
        let ctx = ExecutionContext::with_snapshot(GraphSnapshot {
            version: 3,
            nodes: vec![NodeRecord::new("n:a", ["Thing"], json!({}))],
            edges: vec![],
        });
        for input in [
            json!({}),
            json!({"checks": []}),
            json!({"checks": [{"claim_id": "c1", "required_node_ids": "n:a"}]}),
            json!({"checks": [{"claim_id": "c1"}]}),
            json!({"checks": [
                {"claim_id": "c1", "required_node_ids": ["n:a"]},
                {"claim_id": "c1", "required_node_ids": ["n:a"]}
            ]}),
        ] {
            let op = op_with_input("verify", OperationKind::VerificationCheck, input);
            let receipt = VerificationExecutor.execute(&op, &ctx);
            assert_ne!(receipt.output["passed"], true, "{receipt:?}");
            assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
            assert_eq!(receipt.cost.quality, 0.0);
            assert!(!receipt.cpu_time_observation.is_observed());
        }
    }

    #[test]
    fn smt_executor_reports_minimal_named_conflict_when_backend_is_present() {
        let Some(executor) = SmtExecutor::discover() else {
            return;
        };
        let op = op_with_input(
            "consistency",
            OperationKind::ConstraintCheck,
            json!({ "script": "
                (set-logic QF_UF)
                (declare-const p Bool)
                (assert (! p :named claim-positive))
                (assert (! (not p) :named claim-negative))
                (assert (! true :named claim-compatible))
            " }),
        );

        let receipt = executor.execute(&op, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "unsat");
        assert_eq!(
            receipt.output["core"],
            json!(["claim-positive", "claim-negative"])
        );
        assert_eq!(receipt.cost.quality, 1.0);
        assert!(receipt.output["formula_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("sha256:")));
        assert_eq!(receipt.output["limits"]["threads"], 1);
    }

    #[test]
    fn smt_executor_proves_entailment_by_refuting_negation_when_backend_is_present() {
        let Some(executor) = SmtExecutor::discover() else {
            return;
        };
        let op = op_with_input(
            "entailment",
            OperationKind::ConstraintCheck,
            json!({ "script": "
                (set-logic QF_LIA)
                (declare-const x Int)
                (assert (! (> x 4) :named premise))
                (assert (! (not (> x 0)) :named negated-conclusion))
            " }),
        );

        let receipt = executor.execute(&op, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "unsat");
        assert_eq!(
            receipt.output["core"],
            json!(["premise", "negated-conclusion"])
        );
    }

    #[test]
    fn smt_executor_returns_counterexample_model_when_backend_is_present() {
        let Some(executor) = SmtExecutor::discover() else {
            return;
        };
        let op = op_with_input(
            "counterexample",
            OperationKind::ConstraintCheck,
            json!({ "script": "
                (set-logic QF_LIA)
                (declare-const x Int)
                (assert (! (not (> x 0)) :named negated-property))
            " }),
        );

        let receipt = executor.execute(&op, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "sat");
        assert!(receipt.output["model"]["bindings"]["x"]["value"].is_number());
    }

    #[test]
    fn smt_executor_names_disallowed_construct_in_invalid_receipt() {
        let backend = smt::SmtBackendConfig::for_binary(PathBuf::from("z3"), 50, 0);
        let op = op_with_input(
            "invalid",
            OperationKind::ConstraintCheck,
            json!({ "script": "(assert true) (check-sat)" }),
        );

        let receipt = SmtExecutor::new(backend).execute(&op, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "invalid");
        assert_eq!(receipt.output["backend"], "z3");
        assert!(receipt.output["backend_version"].is_null());
        assert!(receipt.output["model"].is_null());
        assert_eq!(receipt.output["core"], json!([]));
        assert!(receipt.output["error"]
            .as_str()
            .is_some_and(|message| message.contains("check-sat")));
        assert_eq!(receipt.cost.quality, 0.0);
    }

    #[test]
    fn invalid_solver_override_receipt_names_the_requested_backend() {
        let backend = smt::SmtBackendConfig::for_binary(PathBuf::from("z3"), 50, 0);
        let op = op_with_input(
            "invalid-backend",
            OperationKind::ConstraintCheck,
            json!({
                "claims": [{ "claim_id": "truth", "formula": "true" }],
                "solver": { "backend": "not-a-solver" }
            }),
        );

        let receipt = SmtExecutor::new(backend).execute(&op, &ExecutionContext::default());

        assert_eq!(receipt.output["status"], "invalid");
        assert_eq!(receipt.output["backend"], "not-a-solver");
    }

    #[test]
    fn operation_backend_override_is_scoped_to_its_operation() {
        let Some(backend_id) = ["z3", "cvc5"]
            .into_iter()
            .find_map(|backend| smt::discover_backend_named(backend, 500, 0).map(|_| backend))
        else {
            return;
        };
        let overridden = op_with_input(
            "overridden",
            OperationKind::ConstraintCheck,
            json!({
                "claims": [{ "claim_id": "truth", "formula": "true" }],
                "solver": {
                    "backend": backend_id,
                    "time_limit_ms": 500,
                    "seed": 0
                }
            }),
        );
        let sibling = op_with_input(
            "sibling",
            OperationKind::ConstraintCheck,
            json!({ "claims": [{ "claim_id": "truth", "formula": "true" }] }),
        );
        let registry = ExecutorRegistry::new();
        let context = ExecutionContext::default();

        assert!(
            execute_registered_or_operation_override(&registry, &overridden, &context).is_some()
        );
        assert!(execute_registered_or_operation_override(&registry, &sibling, &context).is_none());
    }

    fn override_of(
        solver: Value,
        fallback: Option<&smt::SmtBackendConfig>,
    ) -> Result<Option<smt::SmtBackendConfig>, String> {
        let op = op_with_input(
            "override",
            OperationKind::ConstraintCheck,
            json!({ "claims": [], "solver": solver }),
        );
        operation_backend_override(&op, fallback)
    }

    #[test]
    fn a_solver_override_is_refused_unless_it_names_only_known_limits() {
        let fallback = smt::SmtBackendConfig::for_binary(PathBuf::from("z3"), 500, 7);
        let cases = [
            (json!("z3"), "solver override must be an object"),
            (
                json!({ "binary": "/bin/sh" }),
                "solver override cannot provide an executable path or process arguments",
            ),
            (
                json!({ "args": ["-x"] }),
                "solver override cannot provide an executable path or process arguments",
            ),
            (
                json!({ "threads": 4 }),
                "unsupported solver override field `threads`",
            ),
            (
                json!({ "backend": "yices" }),
                "solver backend must be `z3` or `cvc5`",
            ),
            (
                json!({ "backend": 3 }),
                "solver backend must be `z3` or `cvc5`",
            ),
            (
                json!({ "time_limit_ms": 0 }),
                "solver time_limit_ms must be a positive integer",
            ),
            (
                json!({ "time_limit_ms": "10" }),
                "solver time_limit_ms must be a positive integer",
            ),
            (
                json!({ "seed": -1 }),
                "solver seed must be an unsigned integer",
            ),
        ];
        for (solver, reason) in cases {
            assert_eq!(
                override_of(solver.clone(), Some(&fallback)),
                Err(reason.to_string()),
                "{solver}"
            );
        }
    }

    #[test]
    fn a_solver_override_only_narrows_the_fallback_it_is_given() {
        let fallback = smt::SmtBackendConfig::for_binary(PathBuf::from("z3"), 500, 7);
        let sibling = op_with_input("sibling", OperationKind::ConstraintCheck, json!({}));
        assert_eq!(
            operation_backend_override(&sibling, Some(&fallback)),
            Ok(Some(fallback.clone()))
        );
        assert_eq!(operation_backend_override(&sibling, None), Ok(None));

        let narrowed = override_of(json!({ "time_limit_ms": 50, "seed": 3 }), Some(&fallback))
            .unwrap()
            .unwrap();
        assert_eq!((narrowed.time_limit_ms, narrowed.seed), (50, 3));
        assert_eq!(narrowed.binary, fallback.binary);
        let capped = override_of(json!({ "time_limit_ms": 5_000 }), Some(&fallback))
            .unwrap()
            .unwrap();
        assert_eq!((capped.time_limit_ms, capped.seed), (500, 7));
        assert_eq!(override_of(json!({ "seed": 1 }), None), Ok(None));
        assert_eq!(override_of(json!({}), Some(&fallback)), Ok(Some(fallback)));
    }

    #[test]
    fn an_operation_override_executor_needs_a_solver_object_it_can_resolve() {
        let input = |solver: Option<Value>| {
            let mut input = json!({ "claims": [{ "claim_id": "truth", "formula": "true" }] });
            if let Some(solver) = solver {
                input["solver"] = solver;
            }
            op_with_input("override", OperationKind::ConstraintCheck, input)
        };
        assert!(SmtExecutor::for_operation_override(&input(None)).is_none());
        assert!(SmtExecutor::for_operation_override(&input(Some(json!({ "seed": 1 })))).is_none());
        assert!(SmtExecutor::for_operation_override(&input(Some(json!("z3")))).is_none());
        assert!(
            SmtExecutor::for_operation_override(&input(Some(json!({ "backend": "yices" }))))
                .is_none()
        );
    }

    #[test]
    fn an_unresolvable_override_is_attributed_to_the_held_backend_or_none() {
        let claims = json!([{ "claim_id": "truth", "formula": "true" }]);
        let receipt = |binary: &str| {
            let backend = smt::SmtBackendConfig::for_binary(PathBuf::from(binary), 70, 9);
            let op = op_with_input(
                "unresolvable",
                OperationKind::ConstraintCheck,
                json!({ "claims": claims, "solver": "z3" }),
            );
            SmtExecutor::new(backend).execute(&op, &ExecutionContext::default())
        };
        let held = receipt("cvc5");
        assert_eq!(
            held.output,
            json!({
                "status": "invalid",
                "formula_hash": stable_hash(json!({ "claims": claims, "solver": "z3" })),
                "backend": "cvc5",
                "backend_version": null,
                "model": null,
                "core": [],
                "error": "solver override must be an object",
                "limits": { "time_limit_ms": 70, "seed": 9, "threads": 1 }
            })
        );
        assert_eq!(held.cost.quality, 0.0);
        assert_eq!(receipt("solver").output["backend"], "unavailable");
    }

    #[test]
    fn a_script_the_executor_cannot_prepare_reports_the_resolved_limits() {
        let backend = smt::SmtBackendConfig::for_binary(PathBuf::from("z3"), 500, 0);
        let op = op_with_input(
            "unprepared",
            OperationKind::ConstraintCheck,
            json!({ "script": "(assert true) (check-sat)", "solver": { "time_limit_ms": 40, "seed": 2 } }),
        );
        let receipt = SmtExecutor::new(backend).execute(&op, &ExecutionContext::default());
        assert_eq!(receipt.output["status"], "invalid");
        assert_eq!(receipt.output["formula_hash"], stable_hash(&op.input_key));
        assert_eq!(
            receipt.output["limits"],
            json!({ "time_limit_ms": 40, "seed": 2, "threads": 1 })
        );
    }

    #[test]
    fn a_dialogue_refusal_is_invalid_unless_the_host_cancelled_meanwhile() {
        let backend = smt::SmtBackendConfig::for_binary(PathBuf::from("z3"), 0, 4);
        let input = json!({ "claims": [{ "claim_id": "truth", "formula": "true" }] });
        let op = op_with_input("refused", OperationKind::ConstraintCheck, input.clone());
        let executor = SmtExecutor::new(backend);
        let prepared = smt::prepare_input(&input).unwrap();

        let refused = executor.execute(&op, &ExecutionContext::default());
        assert_eq!(refused.output["status"], "invalid");
        assert_eq!(refused.output["formula_hash"], prepared.formula_hash());
        assert_eq!(refused.output["backend"], "z3");
        assert!(refused.output["error"]
            .as_str()
            .is_some_and(|error| error.contains("time_limit_ms")));
        assert_eq!(
            refused.output["limits"],
            json!({ "time_limit_ms": 0, "seed": 4, "threads": 1 })
        );
        assert_eq!(refused.cost.cpu_ms, 1.0);

        let calls = std::cell::Cell::new(0);
        let late = || {
            calls.set(calls.get() + 1);
            (calls.get() > 1).then(|| "host stop".to_string())
        };
        let cancelled = executor.execute_controlled(&op, &ExecutionContext::default(), &late);
        assert_eq!(
            cancelled.output,
            json!({ "status": "cancelled", "code": "cancelled", "reason": "host stop" })
        );
        let early = executor.execute_controlled(&op, &ExecutionContext::default(), &|| {
            Some("before start".to_string())
        });
        assert_eq!(early.output["reason"], "before start");
    }

    #[cfg(unix)]
    #[test]
    fn a_scripted_solver_answer_becomes_the_receipt() {
        let solver = smt::tests::FakeSolver::new("Z3 version 4.13.3", "sat", "()", None);
        let input = json!({ "claims": [
            { "claim_id": "a", "formula": "true" },
            { "claim_id": "b", "formula": "true" }
        ] });
        let op = op_with_input("answered", OperationKind::ConstraintCheck, input.clone());
        let executor = SmtExecutor::new(solver.config(300, 5));
        let receipt = executor.execute(&op, &ExecutionContext::default());
        assert_eq!(receipt.output["status"], "sat", "{}", receipt.output);
        assert_eq!(
            receipt.output["formula_hash"],
            smt::prepare_input(&input).unwrap().formula_hash()
        );
        assert_eq!(receipt.output["backend"], "z3");
        assert_eq!(receipt.output["backend_version"], "Z3 version 4.13.3");
        assert_eq!(receipt.output["core"], json!([]));
        assert_eq!(
            receipt.output["limits"],
            json!({ "time_limit_ms": 300, "seed": 5, "threads": 1 })
        );
        assert!(receipt.output.get("error").is_none());
        assert_eq!(receipt.cost.quality, 1.0);
        assert_eq!(receipt.cost.cpu_ms, 2.0);

        let unknown = smt::tests::FakeSolver::new(
            "Z3 version 4.13.3",
            "unknown",
            "(:reason-unknown \"incomplete\")",
            None,
        );
        let receipt =
            SmtExecutor::new(unknown.config(300, 5)).execute(&op, &ExecutionContext::default());
        assert_eq!(receipt.output["status"], "unknown", "{}", receipt.output);
        assert_eq!(receipt.cost.quality, 0.0);

        let wedged = smt::tests::FakeSolver::new("Z3 version 4.13.3", "sat", "()", Some("wedge"));
        let stop = wedged.cancel_after("(check-sat)");
        let receipt = SmtExecutor::new(wedged.config(5_000, 5)).execute_controlled(
            &op,
            &ExecutionContext::default(),
            &stop,
        );
        assert_eq!(
            receipt.output,
            json!({ "status": "cancelled", "code": "cancelled", "reason": "host stop" })
        );
    }

    #[test]
    fn graph_executor_needs_a_snapshot_and_a_graph_kind() {
        let snapshot = GraphSnapshot {
            version: 1,
            nodes: vec![
                NodeRecord::new("a", ["N"], json!({})),
                NodeRecord::new("b", ["N"], json!({})),
                NodeRecord::new("c", ["N"], json!({})),
            ],
            edges: vec![
                EdgeRecord::new("ab", "a", "LINKS", "b", json!({})),
                EdgeRecord::new("bc", "b", "LINKS", "c", json!({})),
            ],
        };
        let ctx = ExecutionContext::with_snapshot(snapshot.clone());
        let rank = Operation::new("rank", OperationKind::GraphPageRank);
        let missing = GraphExecutor.execute(&rank, &ExecutionContext::default());
        assert_eq!(
            missing,
            ExecutionReceipt::error(
                &rank,
                ExecutorKind::CpuAffordance,
                "graph executor requires a snapshot in the ExecutionContext",
            )
        );
        let filter = Operation::new("filter", OperationKind::PredicateFilter);
        assert_eq!(
            GraphExecutor.execute(&filter, &ctx),
            ExecutionReceipt::error(
                &filter,
                ExecutorKind::CpuAffordance,
                "graph executor does not support this operation kind",
            )
        );

        let community = Operation::new("community", OperationKind::GraphCommunity);
        let expected = GraphAffordanceEngine::run(&snapshot, GraphAffordanceRequest::Communities);
        let receipt = GraphExecutor.execute(&community, &ctx);
        // Community labels are arbitrary between runs; the partition is not.
        let partition = |payload: &Value| {
            let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (node, label) in payload["communities"]
                .as_object()
                .expect("communities by node")
            {
                groups
                    .entry(label.to_string())
                    .or_default()
                    .insert(node.clone());
            }
            groups.into_values().collect::<BTreeSet<_>>()
        };
        assert_eq!(partition(&receipt.output), partition(&expected.payload));
        assert_eq!(receipt.output["modularity"], expected.payload["modularity"]);
        assert_eq!(receipt.cost, expected.cost);

        let path = op_with_input(
            "path",
            OperationKind::GraphShortestPath,
            json!({ "source": "a", "target": "c", "max_depth": 1 }),
        );
        let expected = GraphAffordanceEngine::run(
            &snapshot,
            GraphAffordanceRequest::ShortestPath {
                source: "a".to_string(),
                target: "c".to_string(),
                max_depth: 1,
            },
        );
        assert_eq!(GraphExecutor.execute(&path, &ctx).output, expected.payload);
        let defaults = Operation::new("path", OperationKind::GraphShortestPath);
        let expected = GraphAffordanceEngine::run(
            &snapshot,
            GraphAffordanceRequest::ShortestPath {
                source: String::new(),
                target: String::new(),
                max_depth: 8,
            },
        );
        assert_eq!(
            GraphExecutor.execute(&defaults, &ctx).output,
            expected.payload
        );
        let expected = GraphAffordanceEngine::run(
            &snapshot,
            GraphAffordanceRequest::PageRank {
                damping: 0.85,
                max_iter: 100,
                tolerance: 1e-6,
            },
        );
        assert_eq!(GraphExecutor.execute(&rank, &ctx).output, expected.payload);
    }

    #[test]
    fn predicate_executor_compares_the_selected_number_of_each_row() {
        let rows = json!([
            { "v": 1.0, "nested": { "v": 3 } },
            { "v": 2.0, "nested": { "v": 2 } },
            { "v": 3.0, "nested": { "v": 1 } },
            { "v": "3", "nested": {} },
            7
        ]);
        let kept = |predicate: Value| {
            let op = op_with_input(
                "flt",
                OperationKind::PredicateFilter,
                json!({ "rows": rows, "predicate": predicate }),
            );
            PredicateExecutor
                .execute(&op, &ExecutionContext::default())
                .output["kept"]
                .clone()
        };
        let row = |index: usize| rows[index].clone();
        assert_eq!(
            kept(json!({ "op": ">", "value": 2, "field": "v" })),
            json!([row(2)])
        );
        assert_eq!(
            kept(json!({ "op": ">=", "value": 2, "field": "v" })),
            json!([row(1), row(2)])
        );
        assert_eq!(
            kept(json!({ "op": "<", "value": 2, "field": "v" })),
            json!([row(0)])
        );
        assert_eq!(
            kept(json!({ "op": "<=", "value": 2, "field": "v" })),
            json!([row(0), row(1)])
        );
        assert_eq!(
            kept(json!({ "op": "==", "value": 2, "field": "v" })),
            json!([row(1)])
        );
        assert_eq!(
            kept(json!({ "op": "!=", "value": 2, "field": "v" })),
            json!([row(0), row(2)])
        );
        assert_eq!(
            kept(json!({ "op": "~", "value": 2, "field": "v" })),
            json!([])
        );
        assert_eq!(kept(json!({ "op": ">", "field": "v" })), json!([]));
        assert_eq!(
            kept(json!({ "op": ">", "value": 1, "field": "/nested/v" })),
            json!([row(0), row(1)])
        );
        assert_eq!(kept(json!({ "op": ">", "value": 5 })), json!([row(4)]));
        assert_eq!(kept(json!({ "value": 5 })), json!([]));

        let op = op_with_input("empty", OperationKind::PredicateFilter, json!({}));
        let receipt = PredicateExecutor.execute(&op, &ExecutionContext::default());
        assert_eq!(
            receipt.output,
            json!({ "kept": [], "input_count": 0, "output_count": 0 })
        );
        assert_eq!(receipt.cost.quality, 1.0);
    }

    #[test]
    fn untrusted_solver_process_fields_neither_plan_nor_execute() {
        let op = op_with_input(
            "untrusted",
            OperationKind::ConstraintCheck,
            json!({
                "claims": [{ "claim_id": "truth", "formula": "true" }],
                "solver": { "binary": "/tmp/not-allowed", "args": ["--arbitrary"] }
            }),
        );

        let run = execute_operations(vec![op], None, PlannerConfig::default());

        assert!(matches!(
            run.plan.steps[0].selected.executor,
            ExecutorKind::CheapModel | ExecutorKind::ExpensiveModel
        ));
        assert!(run.receipts.is_empty());
    }

    #[test]
    fn standing_constraint_fixtures_match_known_status_when_backend_is_present() {
        let Some(executor) = SmtExecutor::discover() else {
            return;
        };
        for fixture in [
            "constraint_check_capsule_budget.json",
            "constraint_check_graph_patch_safety.json",
            "constraint_check_tenant_isolation.json",
            "constraint_check_grant_export.json",
        ] {
            let document: Value = serde_json::from_str(
                &std::fs::read_to_string(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("spec/fixtures")
                        .join(fixture),
                )
                .unwrap(),
            )
            .unwrap();
            let op = op_with_input(
                fixture,
                OperationKind::ConstraintCheck,
                json!({ "claims": document["claims"] }),
            );
            let receipt = executor.execute(&op, &ExecutionContext::default());
            assert_eq!(
                receipt.output["status"], document["expected_status"],
                "fixture {fixture}"
            );
            if let Some(expected_core) = document.get("expected_core") {
                assert_eq!(&receipt.output["core"], expected_core, "fixture {fixture}");
            }
        }
    }

    #[test]
    fn ledger_uses_a_cpu_meter_not_the_number_of_predicate_rows() {
        let op = op_with_input(
            "flt",
            OperationKind::PredicateFilter,
            json!({ "rows": [1, 2, 3, 4], "predicate": { "op": ">", "value": 2 } }),
        );
        let op = Operation {
            estimated_rows: 4,
            ..op
        };
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(vec![op.clone()]);
        assert_eq!(plan.steps[0].selected.executor, ExecutorKind::CpuAffordance);

        let mut ledger = OffloadLedger::default();
        ledger.record_plan(&plan);
        let estimated_cpu = ledger.totals().selected_cpu_ms;

        let receipt = ExecutorRegistry::with_default_cpu_arms()
            .execute(&op, &ExecutionContext::default())
            .expect("predicate executor runs");
        assert!(!receipt.cpu_time_observation.is_observed());
        ledger.record_measured(&receipt);
        assert_eq!(
            ledger.totals().selected_cpu_ms,
            estimated_cpu,
            "work units are not timing observations"
        );
        let host_measured = ExecutionReceipt::finalize(
            &op,
            ExecutorKind::CpuAffordance,
            CostEstimate {
                cpu_ms: 0.125,
                ..receipt.cost
            },
            receipt.output,
        );
        ledger.record_measured(&host_measured);
        assert_eq!(ledger.totals().selected_cpu_ms, 0.125);
    }

    #[test]
    fn code_exec_without_a_host_executor_returns_typed_unavailable() {
        let op = Operation::new("code", OperationKind::CodeExec);
        let run = execute_operations(vec![op.clone()], None, PlannerConfig::default());
        let [receipt] = run.receipts.as_slice() else {
            panic!("the runtime must record why the operation did not execute");
        };
        assert_eq!(receipt.output["status"], "unavailable");
        assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
        assert!(receipt.verify_hash());
        let crate::resumable::ExecutionOutcome::Complete(run) =
            crate::resumable::execute_until_synthesis(vec![op], None, PlannerConfig::default())
        else {
            panic!("no model request can stand in for a missing code executor");
        };
        assert_eq!(run.receipts[0], *receipt);

        let config = PlannerConfig {
            budget: Some(crate::budget::BudgetLimits {
                max_calls: Some(0),
                ..crate::budget::BudgetLimits::default()
            }),
            ..PlannerConfig::default()
        };
        let run = execute_operations(
            vec![Operation::new("code", OperationKind::CodeExec)],
            None,
            config,
        );
        assert_eq!(run.receipts[0].output["status"], "unavailable");
        assert!(run.budget.unwrap().reservations.is_empty());
    }

    struct SynthesisEchoExecutor;

    impl OperationExecutor for SynthesisEchoExecutor {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::NeuralSynthesis
        }

        fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
            ExecutionReceipt::finalize_with_model(
                op,
                ExecutorKind::CheapModel,
                Some("fixture-synthesis".to_string()),
                CostEstimate {
                    quality: 1.0,
                    ..CostEstimate::default()
                },
                json!({"received": op.input_key}),
            )
        }
    }

    fn registry_with_synthesis() -> ExecutorRegistry {
        let mut registry = ExecutorRegistry::with_default_cpu_arms();
        registry.register(Box::new(SynthesisEchoExecutor));
        registry
    }

    #[test]
    fn three_operation_pipeline_threads_results_in_topological_order() {
        let filter = op_with_input(
            "filter",
            OperationKind::PredicateFilter,
            json!({
                "rows": [["a", "b", 2], ["b", "c", 3], ["x", "y", 0]],
                "predicate": {"op": ">", "value": 1, "field": "/2"}
            }),
        );
        let datalog = op_with_input(
            "reach",
            OperationKind::DatalogDerivation,
            json!({"edges": {"$from": "filter", "path": "/kept"}}),
        );
        let synthesis = op_with_input(
            "write",
            OperationKind::NeuralSynthesis,
            json!({"closure": {"$from": "reach", "path": "/closure"}}),
        );

        let run = execute_operations_with_registry(
            vec![synthesis, datalog, filter],
            None,
            PlannerConfig::default(),
            &registry_with_synthesis(),
        );
        let ids: Vec<&str> = run
            .receipts
            .iter()
            .map(|receipt| receipt.operation_id.as_str())
            .collect();
        assert_eq!(ids, ["filter", "reach", "write"]);
        assert_eq!(
            run.resolved_inputs["reach"]["edges"],
            json!([["a", "b", 2], ["b", "c", 3]])
        );
        assert!(run.resolved_inputs["write"]
            .as_str()
            .unwrap()
            .contains("a,c"));
    }

    #[test]
    fn execution_run_serialization_is_deterministic() {
        let filter = op_with_input(
            "filter",
            OperationKind::PredicateFilter,
            json!({
                "rows": [["a", "b", 2], ["b", "c", 3]],
                "predicate": {"op": ">", "value": 1, "field": "/2"}
            }),
        );
        let reach = op_with_input(
            "reach",
            OperationKind::DatalogDerivation,
            json!({"edges": {"$from": "filter", "path": "/kept"}}),
        );
        let write = op_with_input(
            "write",
            OperationKind::NeuralSynthesis,
            json!({"closure": {"$from": "reach", "path": "/closure"}}),
        );
        let operations = vec![write, reach, filter];
        let first = execute_operations_with_registry(
            operations.clone(),
            None,
            PlannerConfig::default(),
            &registry_with_synthesis(),
        );
        let second = execute_operations_with_registry(
            operations,
            None,
            PlannerConfig::default(),
            &registry_with_synthesis(),
        );
        for run in [&first, &second] {
            let wire = serde_json::to_vec(run).unwrap();
            let replay: ExecutionRun = serde_json::from_slice(&wire).unwrap();
            assert_eq!(serde_json::to_vec(&replay).unwrap(), wire);
            assert!(replay.receipts.iter().all(ExecutionReceipt::verify_hash));
        }
        assert_eq!(first.resolved_inputs, second.resolved_inputs);
        for (left, right) in first.receipts.iter().zip(&second.receipts) {
            assert_eq!(left.operation_id, right.operation_id);
            assert_eq!(left.executor, right.executor);
            let mut a = left.output.clone();
            let mut b = right.output.clone();
            if left.kind == OperationKind::DatalogDerivation {
                // Recorded elapsed time is evidence, not part of the pure result.
                a["derivation_receipt"]["stats"]["wall_time_ns"] = json!(0);
                b["derivation_receipt"]["stats"]["wall_time_ns"] = json!(0);
            }
            assert_eq!(a, b);
        }
    }

    #[test]
    fn missing_path_becomes_zero_quality_consumer_receipt() {
        let filter = op_with_input(
            "filter",
            OperationKind::PredicateFilter,
            json!({"rows": [1, 2], "predicate": {"op": ">", "value": 0}}),
        );
        let consumer = op_with_input(
            "consumer",
            OperationKind::DatalogDerivation,
            json!({"edges": {"$from": "filter", "path": "/absent"}}),
        );

        let run = execute_operations(vec![consumer, filter], None, PlannerConfig::default());
        let receipt = run
            .receipts
            .iter()
            .find(|receipt| receipt.operation_id == "consumer")
            .unwrap();
        assert_eq!(receipt.cost.quality, 0.0);
        assert_eq!(
            receipt.error,
            Some(BindingError::PathMissing {
                operation_id: "filter".to_string(),
                path: "/absent".to_string(),
            })
        );
    }

    #[test]
    fn injected_facts_keep_the_instruction_and_their_field_names() {
        let reach = op_with_input(
            "reach",
            OperationKind::DatalogDerivation,
            json!({"edges": [["a", "b"], ["b", "c"]]}),
        );
        let write = Operation {
            input_key: json!({
                "instruction": "Summarize the graph.",
                "pair_count": {"$from": "reach", "path": "/derived_count"},
            }),
            ..Operation::new("write", OperationKind::NeuralSynthesis)
        };
        let run = execute_operations_with_registry(
            vec![reach, write],
            None,
            PlannerConfig::default(),
            &registry_with_synthesis(),
        );
        let prompt = run.resolved_inputs["write"].as_str().unwrap().to_string();
        assert!(
            prompt.starts_with("Summarize the graph.\n\nFacts:\npair_count: 3 [exact_computation]"),
            "{prompt}"
        );
        assert!(prompt.contains("exact over their inputs"), "{prompt}");
    }

    #[test]
    fn a_truncated_packet_tells_the_model_it_is_partial_and_keeps_handles() {
        let receipts = BTreeMap::from([(
            "reach".to_string(),
            ExecutionReceipt::finalize(
                &op_with_input("reach", OperationKind::DatalogDerivation, json!({})),
                ExecutorKind::CpuAffordance,
                CostEstimate {
                    quality: 1.0,
                    ..CostEstimate::default()
                },
                json!({"derived_count": 3, "closure": [["a","b"],["c","d"]]}),
            ),
        )]);
        let declared = json!({"instruction": "Summarize.", "first": {"$from": "reach", "path": "/derived_count"}, "ab": {"$from": "reach", "path": "/closure/0"}});
        let resolved = json!({"instruction": "Summarize.", "first": 3, "ab": ["a","b"]});
        let context = ResolvedContext::from_resolved_input(&declared, &resolved, &receipts);
        let packet = ContextPacket::pack(&context, 3);
        assert!(packet.truncated);
        assert_eq!(packet.omissions.len(), 1);
        assert_eq!(packet.omissions[0].producer, "reach");
        assert_eq!(packet.omissions[0].path, "/closure/0");
        let rendered = packet.render();
        assert!(rendered.starts_with("Summarize.\n\nFacts:\nfirst: 3 [exact_computation]\n(1 of 2 facts shown; 1 omitted, reopenable by handle)"), "{rendered}");
        assert!(
            rendered.contains("a partial set is not exhaustive"),
            "{rendered}"
        );
    }

    #[test]
    fn small_fact_block_injects_and_is_priced_on_synthesis_ledger() {
        let reach = op_with_input(
            "reach",
            OperationKind::DatalogDerivation,
            json!({"edges": [["a", "b"], ["b", "c"]]}),
        );
        let write = Operation {
            input_key: json!({"prompt": "original", "pairs": {"$from": "reach", "path": "/closure"}}),
            ..Operation::new("write", OperationKind::NeuralSynthesis)
        };
        let run = execute_operations_with_registry(
            vec![reach, write],
            None,
            PlannerConfig::default(),
            &registry_with_synthesis(),
        );
        let entry = run
            .ledger
            .entries
            .iter()
            .find(|entry| entry.operation_id == "write")
            .unwrap();
        let decision = entry.injection_decision.unwrap();
        assert!(decision.offload);
        assert!(decision.injected_tokens > 0);
        assert_eq!(
            entry.selected.prompt_tokens,
            decision.injected_tokens as f64
        );
        assert_eq!(
            entry.tokens_saved,
            (entry.baseline.tokens() - entry.selected.tokens()).max(0.0)
        );
        assert!(run.resolved_inputs["write"]
            .as_str()
            .unwrap()
            .contains("a,c"));
        assert!(run.ledger.totals().selected_prompt_tokens >= decision.injected_tokens as f64);
    }

    #[test]
    fn oversized_fact_block_declines_and_preserves_original_synthesis_input() {
        let edges: Vec<Value> = (0..40)
            .map(|index| json!([format!("n{index}"), format!("n{}", index + 1)]))
            .collect();
        let reach = op_with_input(
            "reach",
            OperationKind::DatalogDerivation,
            json!({"edges": edges}),
        );
        let write = Operation {
            dependencies: vec!["reach".to_string()],
            input_key: json!({"prompt": "unchanged"}),
            candidates: vec![
                PhysicalCandidate::model(
                    ExecutorKind::CheapModel,
                    "cheap",
                    CostEstimate {
                        prompt_tokens: 10.0,
                        quality: 0.8,
                        ..CostEstimate::default()
                    },
                ),
                PhysicalCandidate::model(
                    ExecutorKind::ExpensiveModel,
                    "frontier",
                    CostEstimate {
                        prompt_tokens: 20.0,
                        quality: 0.95,
                        ..CostEstimate::default()
                    },
                ),
            ],
            ..Operation::new("write", OperationKind::NeuralSynthesis)
        };
        let run = execute_operations_with_registry(
            vec![reach, write],
            None,
            PlannerConfig::default(),
            &registry_with_synthesis(),
        );
        let decision = run
            .ledger
            .entries
            .iter()
            .find(|entry| entry.operation_id == "write")
            .unwrap()
            .injection_decision
            .unwrap();
        assert!(!decision.offload);
        assert_eq!(run.resolved_inputs["write"], json!({"prompt": "unchanged"}));
    }
}
