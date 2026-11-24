//! Observed cost model.
//!
//! The planner's static default candidate costs are invented numbers. Any public
//! benchmark built on invented baselines is attackable. This module closes the
//! loop: every executed operation feeds an [`ObservedCostStore`] keyed by
//! (operation kind, executor, model id); once a key has enough samples, the
//! planner uses the observed estimate instead of the static default, and the
//! ledger records which source it used. A [`PricingTable`] turns the abstract
//! cost weights into real dollars from a checked-in provider price list.

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::executors::ExecutionReceipt;
use crate::{CostEstimate, ExecutorKind, OffloadPlan, OperationKind};

/// Explicit speech telemetry without a quality measurement. Identity and the
/// marker are covered by the canonical receipt hash; callers still verify it.
pub fn is_uncalibrated_speech(receipt: &ExecutionReceipt) -> bool {
    matches!(&receipt.executor, ExecutorKind::Learned { executor_id, version }
        if matches!(executor_id.as_str(), "tts.chatterbox" | "stt.parakeet-unified")
            && receipt.executor_id.as_ref() == Some(executor_id)
            && receipt.executor_version.as_ref() == Some(version))
        && receipt.fitness.is_none()
        && receipt.cost.quality == 0.0
        && receipt.output["learned_domain"] == "speech"
        && receipt.output["fitness_status"] == "unmeasured"
}

/// Content-verified observation shared by portable executors and a host's ledger.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CostObservation {
    pub tenant: String,
    pub graph_version: u64,
    pub lane: String,
    pub task_id: String,
    /// Caller-owned request identity for complete per-invocation cost attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    pub receipt: ExecutionReceipt,
    pub frontier_binding: Option<crate::FrontierBindingKey>,
    pub dollars: f64,
    pub observation_hash: String,
}

impl CostObservation {
    pub fn new(
        tenant: impl Into<String>,
        graph_version: u64,
        task_id: impl Into<String>,
        receipt: ExecutionReceipt,
        frontier_binding: Option<crate::FrontierBindingKey>,
        dollars: f64,
    ) -> Result<Self, LedgerError> {
        let lane = lane_for(&receipt.executor).into();
        let mut value = Self {
            tenant: tenant.into(),
            graph_version,
            lane,
            task_id: task_id.into(),
            invocation_id: None,
            receipt,
            frontier_binding,
            dollars,
            observation_hash: String::new(),
        };
        value.rehash();
        value.validate()?;
        Ok(value)
    }
    pub fn rehash(&mut self) {
        let mut value = serde_json::to_value(&*self).expect("cost observation serializes");
        value
            .as_object_mut()
            .expect("observation object")
            .remove("observation_hash");
        self.observation_hash = crate::graph::stable_hash(value);
    }
    pub fn validate(&self) -> Result<(), LedgerError> {
        self.check_identity()?;
        self.check_content()?;
        self.check_learned_receipt()?;
        self.check_frontier_binding()
    }

    fn check_identity(&self) -> Result<(), LedgerError> {
        if self.tenant.trim().is_empty() || self.task_id.trim().is_empty() {
            return Err(LedgerError::new(
                "missing_identity",
                "cost observations require tenant and task identity",
            ));
        }
        if self
            .invocation_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(LedgerError::new(
                "missing_identity",
                "invocation identity must be nonempty when supplied",
            ));
        }
        Ok(())
    }

    /// The lane matches the executor, the cost and dollars are measurable,
    /// and both the observation and its receipt hash to their content.
    fn check_content(&self) -> Result<(), LedgerError> {
        let mut expected = self.clone();
        expected.rehash();
        if self.lane != lane_for(&self.receipt.executor)
            || !valid_cost(self.receipt.cost)
            || !self.dollars.is_finite()
            || self.dollars < 0.0
            || expected.observation_hash != self.observation_hash
            || !self.receipt.verify_hash()
        {
            return Err(LedgerError::new(
                "invalid_observation",
                "observation lane, cost, or content hash is invalid",
            ));
        }
        Ok(())
    }

    fn check_learned_receipt(&self) -> Result<(), LedgerError> {
        let ExecutorKind::Learned {
            executor_id,
            version,
        } = &self.receipt.executor
        else {
            return Ok(());
        };
        if self.receipt.executor_id.as_ref() != Some(executor_id)
            || self.receipt.executor_version.as_ref() != Some(version)
            || (!is_uncalibrated_speech(&self.receipt) && lacks_calibrated_fitness(&self.receipt))
        {
            return Err(LedgerError::new(
                "invalid_learned_receipt",
                "learned receipt identity or calibrated fitness is inconsistent",
            ));
        }
        Ok(())
    }

    fn check_frontier_binding(&self) -> Result<(), LedgerError> {
        if self.lane == "frontier"
            && self
                .frontier_binding
                .as_ref()
                .is_none_or(|key| key.model.trim().is_empty() || key.provider.trim().is_empty())
        {
            return Err(LedgerError::new(
                "missing_binding",
                "frontier costs require model, provider, and precision",
            ));
        }
        Ok(())
    }
}

/// The ledger lane an executor's costs are recorded on.
fn lane_for(executor: &ExecutorKind) -> &'static str {
    match executor {
        ExecutorKind::Learned { .. } => "learned",
        ExecutorKind::CheapModel | ExecutorKind::ExpensiveModel => "frontier",
        ExecutorKind::Verification => "verification",
        _ => "exact",
    }
}

/// Every cost weight is finite and nonnegative, and quality is at most one.
fn valid_cost(cost: CostEstimate) -> bool {
    [
        cost.prompt_tokens,
        cost.completion_tokens,
        cost.gpu_seconds,
        cost.cpu_ms,
        cost.latency_ms,
        cost.quality,
    ]
    .iter()
    .all(|value| value.is_finite() && *value >= 0.0)
        && cost.quality <= 1.0
}

/// A learned receipt's fitness is absent, out of range, or disagrees with
/// the quality it reports.
fn lacks_calibrated_fitness(receipt: &ExecutionReceipt) -> bool {
    receipt.fitness.is_none_or(|fitness| {
        !fitness.is_finite() || !(0.0..=1.0).contains(&fitness) || fitness != receipt.cost.quality
    })
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LedgerError {
    pub code: String,
    pub message: String,
}
impl LedgerError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for LedgerError {}

/// The portable crate defines the contract; the host owns the authoritative ledger.
pub trait CostSink: Send + Sync {
    fn record(&self, observation: CostObservation) -> Result<(), LedgerError>;
}

#[derive(Clone)]
pub struct CostSinkHandle(pub Arc<dyn CostSink>);
impl std::fmt::Debug for CostSinkHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CostSinkHandle")
    }
}
impl PartialEq for CostSinkHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Embedded seed pricing list. Confirmed at benchmark run time for the RunPod
/// per-second rate; other entries are public list prices as of 2026-07.
const SEED_PRICING_2026_07: &str = include_str!("../pricing/2026-07.toml");

fn default_min_samples() -> usize {
    5
}

fn default_max_samples() -> usize {
    128
}

fn default_alpha() -> f64 {
    0.3
}

/// Accumulated observations for one (kind, executor, model) key: a running EWMA
/// plus a bounded window of recent samples for quantiles.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CostBucket {
    pub count: u64,
    pub ewma: CostEstimate,
    pub samples: Vec<CostEstimate>,
    /// None is a legacy bucket whose samples all declared CPU observations.
    /// Some(empty) explicitly has no CPU observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_samples: Option<Vec<f64>>,
}

/// Observed costs per (operation kind, executor, model id). Serializable so the
/// store persists across runs.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ObservedCostStore {
    #[serde(skip)]
    pub cost_sink: Option<CostSinkHandle>,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub graph_version: u64,
    #[serde(default)]
    pub frontier_binding: Option<crate::FrontierBindingKey>,
    #[serde(skip)]
    pub sink_errors: Vec<LedgerError>,
    #[serde(default = "default_min_samples")]
    pub min_samples: usize,
    #[serde(default = "default_max_samples")]
    pub max_samples: usize,
    #[serde(default = "default_alpha")]
    pub alpha: f64,
    #[serde(default, deserialize_with = "deserialize_cost_buckets")]
    pub buckets: BTreeMap<String, CostBucket>,
}

fn deserialize_cost_buckets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, CostBucket>, D::Error> {
    let mut buckets = BTreeMap::<String, CostBucket>::deserialize(deserializer)?;
    let legacy: Vec<_> = buckets
        .keys()
        .filter(|key| key.matches('|').count() == 2)
        .cloned()
        .collect();
    for key in legacy {
        if let Some(bucket) = buckets.remove(&key) {
            // A legacy bucket has no provider binding. Never ascribe it to a
            // provider-specific key, and prefer an already-migrated bucket.
            buckets.entry(format!("{key}|")).or_insert(bucket);
        }
    }
    Ok(buckets)
}

impl Default for ObservedCostStore {
    fn default() -> Self {
        Self {
            cost_sink: None,
            tenant: String::new(),
            graph_version: 0,
            frontier_binding: None,
            sink_errors: Vec::new(),
            min_samples: default_min_samples(),
            max_samples: default_max_samples(),
            alpha: default_alpha(),
            buckets: BTreeMap::new(),
        }
    }
}

fn enum_key<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string())
        })
        .unwrap_or_default()
}

fn cost_key(
    kind: &OperationKind,
    executor: &ExecutorKind,
    model_id: Option<&str>,
    binding: Option<&crate::FrontierBindingKey>,
) -> String {
    format!(
        "{}|{}|{}|{}",
        enum_key(kind),
        enum_key(executor),
        model_id.unwrap_or(""),
        binding.map(enum_key).unwrap_or_default()
    )
}

fn ewma_step(previous: f64, sample: f64, alpha: f64) -> f64 {
    alpha * sample + (1.0 - alpha) * previous
}

impl ObservedCostStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sink(&mut self, sink: Arc<dyn CostSink>) {
        self.cost_sink = Some(CostSinkHandle(sink));
    }

    pub fn bind_ledger(
        &mut self,
        tenant: impl Into<String>,
        graph_version: u64,
        frontier_binding: Option<crate::FrontierBindingKey>,
    ) {
        self.tenant = tenant.into();
        self.graph_version = graph_version;
        self.frontier_binding = frontier_binding;
    }

    /// Record one execution receipt into its key's bucket. Sink failures remain
    /// observable to compatibility callers; `record_checked` propagates them.
    pub fn record_checked(&mut self, receipt: &ExecutionReceipt) -> Result<(), LedgerError> {
        if !receipt.verify_hash() {
            return Err(LedgerError::new(
                "invalid_receipt",
                "receipt content hash does not verify",
            ));
        }
        if let Some(sink) = &self.cost_sink {
            let dollars = PricingTable::seed_2026_07()
                .cost_dollars(receipt.model_id.as_deref(), &receipt.cost);
            sink.0.record(CostObservation::new(
                self.tenant.clone(),
                self.graph_version,
                receipt.operation_id.clone(),
                receipt.clone(),
                self.frontier_binding.clone(),
                dollars,
            )?)?;
        }
        // Record timing/cost in the authoritative ledger without treating the
        // required numeric quality placeholder as training or routing evidence.
        if !is_uncalibrated_speech(receipt) {
            self.record_bucket(receipt);
        }
        Ok(())
    }

    /// Record one execution receipt into its key's bucket.
    pub fn record(&mut self, receipt: &ExecutionReceipt) {
        if let Err(error) = self.record_checked(receipt) {
            self.sink_errors.push(error);
        }
    }

    fn record_bucket(&mut self, receipt: &ExecutionReceipt) {
        let key = cost_key(
            &receipt.kind,
            &receipt.executor,
            receipt.model_id.as_deref(),
            self.frontier_binding.as_ref(),
        );
        let alpha = self.alpha;
        let max_samples = self.max_samples.max(1);
        let bucket = self.buckets.entry(key).or_default();
        let cost = receipt.cost;
        let cpu_samples = bucket
            .cpu_samples
            .get_or_insert_with(|| bucket.samples.iter().map(|sample| sample.cpu_ms).collect());
        let cpu_ms = if receipt.cpu_time_observation.is_observed() {
            let value = if cpu_samples.is_empty() {
                cost.cpu_ms
            } else {
                ewma_step(bucket.ewma.cpu_ms, cost.cpu_ms, alpha)
            };
            cpu_samples.push(cost.cpu_ms);
            if cpu_samples.len() > max_samples {
                cpu_samples.remove(0);
            }
            value
        } else {
            bucket.ewma.cpu_ms
        };
        if bucket.count == 0 {
            bucket.ewma = cost;
        } else {
            bucket.ewma = CostEstimate {
                prompt_tokens: ewma_step(bucket.ewma.prompt_tokens, cost.prompt_tokens, alpha),
                completion_tokens: ewma_step(
                    bucket.ewma.completion_tokens,
                    cost.completion_tokens,
                    alpha,
                ),
                gpu_seconds: ewma_step(bucket.ewma.gpu_seconds, cost.gpu_seconds, alpha),
                cpu_ms,
                latency_ms: ewma_step(bucket.ewma.latency_ms, cost.latency_ms, alpha),
                quality: ewma_step(bucket.ewma.quality, cost.quality, alpha),
            };
        }
        bucket.ewma.cpu_ms = cpu_ms;
        bucket.count += 1;
        bucket.samples.push(cost);
        if bucket.samples.len() > max_samples {
            bucket.samples.remove(0);
        }
    }

    pub fn sample_count(
        &self,
        kind: &OperationKind,
        executor: &ExecutorKind,
        model_id: Option<&str>,
    ) -> usize {
        self.buckets
            .get(&cost_key(
                kind,
                executor,
                model_id,
                self.frontier_binding.as_ref(),
            ))
            .map(|bucket| bucket.count as usize)
            .unwrap_or(0)
    }

    /// The EWMA estimate for a key, but only once it has at least `min_samples`
    /// observations. Below that the caller keeps the static default.
    pub fn estimate(
        &self,
        kind: &OperationKind,
        executor: &ExecutorKind,
        model_id: Option<&str>,
    ) -> Option<CostEstimate> {
        let bucket = self.buckets.get(&cost_key(
            kind,
            executor,
            model_id,
            self.frontier_binding.as_ref(),
        ))?;
        if (bucket.count as usize) < self.min_samples {
            return None;
        }
        if bucket
            .cpu_samples
            .as_ref()
            .is_some_and(|samples| samples.len() < self.min_samples)
        {
            return None;
        }
        Some(bucket.ewma)
    }

    /// Merge available observations into a candidate while retaining its CPU
    /// estimate until actual CPU samples meet the observation threshold.
    pub fn estimate_with_fallback(
        &self,
        kind: &OperationKind,
        executor: &ExecutorKind,
        model_id: Option<&str>,
        fallback: CostEstimate,
    ) -> Option<CostEstimate> {
        let bucket = self.buckets.get(&cost_key(
            kind,
            executor,
            model_id,
            self.frontier_binding.as_ref(),
        ))?;
        if (bucket.count as usize) < self.min_samples {
            return None;
        }
        let mut result = bucket.ewma;
        if bucket
            .cpu_samples
            .as_ref()
            .is_some_and(|samples| samples.len() < self.min_samples)
        {
            result.cpu_ms = fallback.cpu_ms;
        }
        Some(result)
    }

    /// The q-quantile (q in `[0,1]`) of each cost component over the recent sample
    /// window. p50 is `quantiles(.., 0.5)`, p95 is `quantiles(.., 0.95)`.
    pub fn quantile(
        &self,
        kind: &OperationKind,
        executor: &ExecutorKind,
        model_id: Option<&str>,
        q: f64,
    ) -> Option<CostEstimate> {
        let bucket = self.buckets.get(&cost_key(
            kind,
            executor,
            model_id,
            self.frontier_binding.as_ref(),
        ))?;
        if bucket.samples.is_empty() {
            return None;
        }
        let pick = |extract: fn(&CostEstimate) -> f64| {
            let mut values: Vec<f64> = bucket.samples.iter().map(extract).collect();
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let rank = (q.clamp(0.0, 1.0) * (values.len() - 1) as f64).round() as usize;
            values[rank]
        };
        let cpu_ms = match &bucket.cpu_samples {
            None => pick(|c| c.cpu_ms),
            Some(samples) if samples.is_empty() => return None,
            Some(samples) => {
                let mut values = samples.clone();
                values.sort_by(f64::total_cmp);
                values[(q.clamp(0.0, 1.0) * (values.len() - 1) as f64).round() as usize]
            }
        };
        Some(CostEstimate {
            prompt_tokens: pick(|c| c.prompt_tokens),
            completion_tokens: pick(|c| c.completion_tokens),
            gpu_seconds: pick(|c| c.gpu_seconds),
            cpu_ms,
            latency_ms: pick(|c| c.latency_ms),
            quality: pick(|c| c.quality),
        })
    }
}

/// Per-model unit prices.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct ModelPricing {
    pub prompt_per_million: f64,
    pub completion_per_million: f64,
    pub gpu_per_second: f64,
}

/// A provider price list, keyed by model id.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PricingTable {
    #[serde(default)]
    pub models: BTreeMap<String, ModelPricing>,
}

/// Baseline vs selected dollar totals for a plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct DollarSummary {
    pub baseline_dollars: f64,
    pub selected_dollars: f64,
    pub dollars_saved: f64,
}

impl PricingTable {
    pub fn from_toml_str(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// The checked-in 2026-07 seed price list.
    pub fn seed_2026_07() -> Self {
        Self::from_toml_str(SEED_PRICING_2026_07).expect("seed pricing table parses")
    }

    /// Dollars for one cost. Zero when there is no model id (CPU work) or the
    /// model is absent from the table.
    pub fn cost_dollars(&self, model_id: Option<&str>, cost: &CostEstimate) -> f64 {
        let Some(pricing) = model_id.and_then(|id| self.models.get(id)) else {
            return 0.0;
        };
        cost.prompt_tokens / 1_000_000.0 * pricing.prompt_per_million
            + cost.completion_tokens / 1_000_000.0 * pricing.completion_per_million
            + cost.gpu_seconds * pricing.gpu_per_second
    }

    /// Baseline vs selected dollars across a plan.
    pub fn plan_dollars(&self, plan: &OffloadPlan) -> DollarSummary {
        let mut baseline_dollars = 0.0;
        let mut selected_dollars = 0.0;
        for step in &plan.steps {
            baseline_dollars +=
                self.cost_dollars(step.baseline.model_id.as_deref(), &step.baseline.cost);
            selected_dollars +=
                self.cost_dollars(step.selected.model_id.as_deref(), &step.selected.cost);
        }
        DollarSummary {
            baseline_dollars,
            selected_dollars,
            dollars_saved: (baseline_dollars - selected_dollars).max(0.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CostSource, Operation, OperationPlanner, PhysicalCandidate, PlannerConfig};
    use serde_json::json;

    fn model_receipt(cost: CostEstimate) -> ExecutionReceipt {
        let op = Operation::new("synth", OperationKind::NeuralSynthesis);
        ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::CheapModel,
            Some("cheap-model".to_string()),
            cost,
            json!({}),
        )
    }

    fn store_with(samples: usize) -> ObservedCostStore {
        let mut store = ObservedCostStore::default();
        for _ in 0..samples {
            store.record(&model_receipt(CostEstimate {
                prompt_tokens: 42.0,
                completion_tokens: 10.0,
                quality: 0.9,
                ..CostEstimate::default()
            }));
        }
        store
    }

    fn plan_synth(store: Option<ObservedCostStore>) -> crate::OffloadPlan {
        let op = Operation {
            quality_floor: 0.0,
            estimated_rows: 1,
            ..Operation::new("synth", OperationKind::NeuralSynthesis)
        };
        OperationPlanner::new(PlannerConfig {
            observed_costs: store,
            ..PlannerConfig::default()
        })
        .plan(vec![op])
    }

    #[test]
    fn below_min_samples_uses_static_default_then_switches_to_observed() {
        // Four samples: below the threshold of five, so the static default holds.
        let plan = plan_synth(Some(store_with(4)));
        assert_eq!(plan.steps[0].selected.cost.prompt_tokens, 204.0);
        assert_eq!(
            plan.steps[0].ledger_entry.cost_source,
            CostSource::StaticDefault
        );

        // Five samples: observed estimate replaces the static default.
        let plan = plan_synth(Some(store_with(5)));
        assert_eq!(plan.steps[0].selected.cost.prompt_tokens, 42.0);
        assert_eq!(plan.steps[0].ledger_entry.cost_source, CostSource::Observed);
    }

    #[test]
    fn no_store_is_always_static_default() {
        let plan = plan_synth(None);
        assert_eq!(
            plan.steps[0].ledger_entry.cost_source,
            CostSource::StaticDefault
        );
    }

    #[test]
    fn dollar_totals_match_hand_computed_values() {
        let pricing = PricingTable::seed_2026_07();
        // Two operations, each forced onto the frontier model with a known cost.
        let expensive = || {
            PhysicalCandidate::model(
                ExecutorKind::ExpensiveModel,
                "frontier-model",
                CostEstimate {
                    prompt_tokens: 1000.0,
                    completion_tokens: 400.0,
                    quality: 0.95,
                    ..CostEstimate::default()
                },
            )
        };
        let ops = vec![
            Operation {
                quality_floor: 0.9,
                ..Operation::new("a", OperationKind::NeuralSynthesis)
            }
            .with_candidate(expensive()),
            Operation {
                quality_floor: 0.9,
                ..Operation::new("b", OperationKind::NeuralSynthesis)
            }
            .with_candidate(expensive()),
        ];
        let plan = OperationPlanner::new(PlannerConfig::default()).plan(ops);
        let dollars = pricing.plan_dollars(&plan);

        // frontier-model: $3.00/1M prompt, $15.00/1M completion.
        // per op: 1000/1e6*3 + 400/1e6*15 = 0.003 + 0.006 = 0.009; two ops = 0.018.
        assert!((dollars.selected_dollars - 0.018).abs() < 1e-9);
    }

    #[test]
    fn observed_cost_store_serde_round_trips() {
        let store = store_with(7);
        let encoded = serde_json::to_string(&store).unwrap();
        let decoded: ObservedCostStore = serde_json::from_str(&encoded).unwrap();
        assert_eq!(store, decoded);
        // p50 of the constant-42 samples is 42.
        let p50 = decoded
            .quantile(
                &OperationKind::NeuralSynthesis,
                &ExecutorKind::CheapModel,
                Some("cheap-model"),
                0.5,
            )
            .unwrap();
        assert_eq!(p50.prompt_tokens, 42.0);
    }

    #[test]
    fn legacy_cost_bucket_keys_migrate_without_claiming_provider_identity() {
        let store = store_with(7);
        let mut wire = serde_json::to_value(&store).unwrap();
        let buckets = wire["buckets"].as_object_mut().unwrap();
        let key = buckets.keys().next().unwrap().clone();
        let value = buckets.remove(&key).unwrap();
        buckets.insert(key.strip_suffix('|').unwrap().into(), value);
        let mut restored: ObservedCostStore = serde_json::from_value(wire).unwrap();
        assert_eq!(
            restored
                .estimate(
                    &OperationKind::NeuralSynthesis,
                    &ExecutorKind::CheapModel,
                    Some("cheap-model")
                )
                .unwrap()
                .prompt_tokens,
            42.0
        );
        assert_eq!(
            restored.sample_count(
                &OperationKind::NeuralSynthesis,
                &ExecutorKind::CheapModel,
                Some("cheap-model")
            ),
            7
        );
        restored.frontier_binding = Some(crate::FrontierBindingKey {
            model: "cheap-model".into(),
            provider: "new-provider".into(),
            precision: Default::default(),
        });
        assert!(restored
            .estimate(
                &OperationKind::NeuralSynthesis,
                &ExecutorKind::CheapModel,
                Some("cheap-model")
            )
            .is_none());
    }

    #[test]
    fn invalid_receipts_and_failed_sinks_never_advance_local_cost_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct FailingSink(AtomicUsize);
        impl CostSink for FailingSink {
            fn record(&self, _: CostObservation) -> Result<(), LedgerError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(LedgerError::new(
                    "fixture_failure",
                    "fixture ledger unavailable",
                ))
            }
        }
        let sink = Arc::new(FailingSink(AtomicUsize::new(0)));
        let mut store = ObservedCostStore::default();
        store.bind_ledger(
            "tenant",
            0,
            Some(crate::FrontierBindingKey {
                model: "cheap-model".into(),
                provider: "fixture".into(),
                precision: Default::default(),
            }),
        );
        store.sink(sink.clone());
        let receipt = model_receipt(CostEstimate {
            quality: 1.0,
            ..Default::default()
        });
        let mut forged = receipt.clone();
        forged.cost.cpu_ms += 1.0;
        assert!(store.record_checked(&forged).is_err());
        assert_eq!(sink.0.load(Ordering::SeqCst), 0);
        assert!(store.record_checked(&receipt).is_err());
        assert_eq!(sink.0.load(Ordering::SeqCst), 1);
        assert!(store.buckets.is_empty());
    }
    #[test]
    fn unmeasured_speech_enters_ledger_without_quality_training() {
        let op = crate::Operation::new("speech-fixture", OperationKind::NeuralSynthesis);
        let mut receipt = ExecutionReceipt::finalize_learned(
            &op,
            "tts.chatterbox",
            "fixture",
            CostEstimate::default(),
            serde_json::json!({"learned_domain":"speech", "fitness_status":"unmeasured"}),
            0.0,
        );
        receipt.fitness = None;
        receipt.receipt_hash = receipt.computed_hash();
        assert!(is_uncalibrated_speech(&receipt));
        let observation = CostObservation::new(
            "fixture-tenant",
            0,
            "speech-fixture",
            receipt.clone(),
            None,
            0.0,
        )
        .unwrap();
        observation.validate().unwrap();
        let mut store = ObservedCostStore::default();
        store.record_checked(&receipt).unwrap();
        assert!(store.buckets.is_empty());
        let feedback = crate::feedback::samples_from_receipts(
            &[receipt.clone()],
            &[crate::feedback::ObservedOutcome {
                operation_id: op.operation_id.clone(),
                raw_confidence: 1.0,
                success: true,
                weight: 1.0,
            }],
        );
        assert!(feedback.is_empty());
        let mut forged = receipt.clone();
        forged.output["fitness_status"] = serde_json::json!("measured");
        forged.receipt_hash = forged.computed_hash();
        assert!(
            CostObservation::new("fixture-tenant", 0, "speech-fixture", forged, None, 0.0).is_err()
        );
        let mut forged = receipt;
        forged.executor = ExecutorKind::Learned {
            executor_id: "general-model".into(),
            version: "fixture".into(),
        };
        forged.executor_id = Some("general-model".into());
        forged.receipt_hash = forged.computed_hash();
        assert!(
            CostObservation::new("fixture-tenant", 0, "speech-fixture", forged, None, 0.0).is_err()
        );
    }

    fn binding(model: &str, provider: &str) -> crate::FrontierBindingKey {
        crate::FrontierBindingKey {
            model: model.into(),
            provider: provider.into(),
            precision: Default::default(),
        }
    }

    fn learned_receipt(fitness: f64, quality: f64) -> ExecutionReceipt {
        let op = Operation::new("learned", OperationKind::NeuralSynthesis);
        ExecutionReceipt::finalize_learned(
            &op,
            "classifier",
            "v1",
            CostEstimate {
                quality,
                ..CostEstimate::default()
            },
            json!({}),
            fitness,
        )
    }

    fn reseal(mut receipt: ExecutionReceipt) -> ExecutionReceipt {
        receipt.receipt_hash = receipt.computed_hash();
        receipt
    }

    /// Builds an observation without validating it, so each refusal is reachable.
    fn observation(
        receipt: ExecutionReceipt,
        frontier_binding: Option<crate::FrontierBindingKey>,
    ) -> CostObservation {
        let lane = lane_for(&receipt.executor);
        let mut value = CostObservation {
            tenant: "tenant".into(),
            graph_version: 0,
            lane: lane.into(),
            task_id: "task".into(),
            invocation_id: None,
            receipt,
            frontier_binding,
            dollars: 0.0,
            observation_hash: String::new(),
        };
        value.rehash();
        value
    }

    fn refusal(mut value: CostObservation) -> (String, String) {
        value.rehash();
        let error = value.validate().expect_err("observation is refused");
        (error.code, error.message)
    }

    fn frontier() -> CostObservation {
        observation(
            model_receipt(CostEstimate::default()),
            Some(binding("cheap-model", "fixture")),
        )
    }

    const INVALID: &str = "observation lane, cost, or content hash is invalid";

    #[test]
    fn every_executor_is_recorded_on_its_lane() {
        let op = Operation::new("exact", OperationKind::NeuralSynthesis);
        let lanes = [
            (ExecutorKind::Cache, "exact", None),
            (ExecutorKind::CpuAffordance, "exact", None),
            (ExecutorKind::Verification, "verification", None),
            (
                ExecutorKind::CheapModel,
                "frontier",
                Some(binding("m", "p")),
            ),
            (
                ExecutorKind::ExpensiveModel,
                "frontier",
                Some(binding("m", "p")),
            ),
        ];
        for (executor, lane, key) in lanes {
            let receipt = ExecutionReceipt::finalize_with_model(
                &op,
                executor,
                None,
                CostEstimate::default(),
                json!({}),
            );
            let value = CostObservation::new("tenant", 0, "task", receipt, key, 0.0)
                .expect("observation is admitted");
            assert_eq!(value.lane, lane);
        }
        let value = CostObservation::new("tenant", 0, "task", learned_receipt(0.5, 0.5), None, 0.0)
            .expect("calibrated learned receipt is admitted");
        assert_eq!(value.lane, "learned");
    }

    #[test]
    fn observations_require_tenant_task_and_nonempty_invocation_identity() {
        let missing = (
            "missing_identity".to_string(),
            "cost observations require tenant and task identity".to_string(),
        );
        let mut value = frontier();
        value.tenant = " ".into();
        // Identity is checked before the lane, cost and hash.
        value.lane = "exact".into();
        assert_eq!(refusal(value), missing);
        let mut value = frontier();
        value.task_id = "\t".into();
        assert_eq!(refusal(value), missing);
        let mut value = frontier();
        value.invocation_id = Some("  ".into());
        assert_eq!(
            refusal(value),
            (
                "missing_identity".to_string(),
                "invocation identity must be nonempty when supplied".to_string()
            )
        );
        let mut value = frontier();
        value.invocation_id = Some("call-1".into());
        value.rehash();
        value.validate().expect("a named invocation is admitted");
    }

    #[test]
    fn observations_refuse_a_wrong_lane_bad_cost_or_dollars_or_a_stale_hash() {
        let invalid = ("invalid_observation".to_string(), INVALID.to_string());
        let mut value = frontier();
        value.lane = "exact".into();
        assert_eq!(refusal(value), invalid);
        for field in 0..6 {
            for bad in [f64::NAN, f64::INFINITY, -1.0] {
                let mut receipt = model_receipt(CostEstimate::default());
                let cost = &mut receipt.cost;
                *[
                    &mut cost.prompt_tokens,
                    &mut cost.completion_tokens,
                    &mut cost.gpu_seconds,
                    &mut cost.cpu_ms,
                    &mut cost.latency_ms,
                    &mut cost.quality,
                ][field] = bad;
                let value = observation(reseal(receipt), Some(binding("m", "p")));
                assert_eq!(refusal(value), invalid, "cost field {field} = {bad}");
            }
        }
        let mut receipt = model_receipt(CostEstimate::default());
        receipt.cost.quality = 1.5;
        assert_eq!(
            refusal(observation(reseal(receipt), Some(binding("m", "p")))),
            invalid
        );
        let mut receipt = model_receipt(CostEstimate::default());
        receipt.cost.quality = 1.0;
        observation(reseal(receipt), Some(binding("m", "p")))
            .validate()
            .expect("full quality is admitted");
        for dollars in [f64::NAN, f64::INFINITY, -0.01] {
            let mut value = frontier();
            value.dollars = dollars;
            assert_eq!(refusal(value), invalid, "dollars = {dollars}");
        }
        let mut value = frontier();
        value.dollars = 2.5;
        value.rehash();
        value.validate().expect("positive dollars are admitted");
        let mut value = frontier();
        value.dollars = 2.5;
        assert_eq!(
            value.validate().expect_err("stale hash is refused"),
            LedgerError::new("invalid_observation", INVALID)
        );
        let mut value = frontier();
        value.receipt.cost.cpu_ms = 1.0;
        assert_eq!(refusal(value), invalid);
    }

    #[test]
    fn learned_observations_need_matching_identity_and_calibrated_fitness() {
        let inconsistent = (
            "invalid_learned_receipt".to_string(),
            "learned receipt identity or calibrated fitness is inconsistent".to_string(),
        );
        let mut receipt = learned_receipt(0.5, 0.5);
        receipt.executor_id = Some("other".into());
        assert_eq!(refusal(observation(reseal(receipt), None)), inconsistent);
        let mut receipt = learned_receipt(0.5, 0.5);
        receipt.executor_version = Some("v2".into());
        assert_eq!(refusal(observation(reseal(receipt), None)), inconsistent);
        let mut receipt = learned_receipt(0.5, 0.5);
        receipt.fitness = None;
        assert_eq!(refusal(observation(reseal(receipt), None)), inconsistent);
        for (fitness, quality) in [(f64::NAN, 0.5), (1.5, 1.0), (-0.1, 0.0), (0.4, 0.5)] {
            let value = observation(learned_receipt(fitness, quality), None);
            assert_eq!(refusal(value), inconsistent, "fitness {fitness}");
        }
        for fitness in [0.0, 1.0] {
            observation(learned_receipt(fitness, fitness), None)
                .validate()
                .expect("calibrated fitness at the bound is admitted");
        }
    }

    #[test]
    fn frontier_observations_need_a_model_and_provider_binding() {
        let missing = (
            "missing_binding".to_string(),
            "frontier costs require model, provider, and precision".to_string(),
        );
        for key in [None, Some(binding(" ", "p")), Some(binding("m", ""))] {
            let value = observation(model_receipt(CostEstimate::default()), key);
            assert_eq!(refusal(value), missing);
        }
        frontier()
            .validate()
            .expect("a bound frontier cost is admitted");
        let op = Operation::new("check", OperationKind::NeuralSynthesis);
        let receipt = ExecutionReceipt::finalize_with_model(
            &op,
            ExecutorKind::Verification,
            None,
            CostEstimate::default(),
            json!({}),
        );
        observation(receipt, None)
            .validate()
            .expect("other lanes need no binding");
    }
}
