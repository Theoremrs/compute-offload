//! One reservation ledger for the enclosing run.
//!
//! Dispatch reserves an estimated allowance before any work is sent; the
//! measured receipt reconciles that reservation exactly once. Estimated,
//! observed, priced and unobserved amounts stay separate, and cancelled
//! reservations keep their unresolved exposure visible instead of pretending
//! the charge never happened. Hosts own the live resource lease; this ledger
//! owns the arithmetic and the identities.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::costs::PricingTable;
use crate::executors::{ExecutionReceipt, ObservationAvailability};
use crate::graph::stable_hash;
use crate::CostEstimate;

/// What a reservation is for. Every model-touching activity is accounted for,
/// not only the final synthesis.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendKind {
    Interpretation,
    OptimizerSampling,
    Calibration,
    Judge,
    Embedding,
    SemanticWork,
    RecursiveCall,
    Retry,
    Synthesis,
    ExactWork,
}

/// Allowances the host can actually enforce. `None` means unbounded on that
/// axis; the deployment profile must say which bounds it enforces.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct BudgetLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_prompt_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gpu_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dollars: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u64>,
    /// Versioned price list used for the dollar axis; absent leaves dollars
    /// unpriced rather than silently zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_version: Option<String>,
}

/// Why a reservation was refused before dispatch.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "error", content = "detail")]
pub enum BudgetError {
    AllowanceExceeded {
        axis: String,
        remaining: f64,
        requested: f64,
    },
    ConcurrencyExceeded {
        in_flight: u64,
        limit: u64,
    },
    UnknownReservation {
        reservation_id: String,
    },
    InvalidEstimate {
        reason: String,
    },
}

impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllowanceExceeded {
                axis,
                remaining,
                requested,
            } => write!(
                f,
                "{axis} allowance exceeded: {requested} requested, {remaining} remaining"
            ),
            Self::ConcurrencyExceeded { in_flight, limit } => {
                write!(
                    f,
                    "concurrency limit {limit} reached with {in_flight} in flight"
                )
            }
            Self::UnknownReservation { reservation_id } => {
                write!(f, "unknown reservation '{reservation_id}'")
            }
            Self::InvalidEstimate { reason } => write!(f, "invalid budget estimate: {reason}"),
        }
    }
}

impl std::error::Error for BudgetError {}

/// A held allowance. Its identity binds the operation, invocation and estimate
/// so a replay can tell which reservation a receipt reconciled.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Reservation {
    pub reservation_id: String,
    pub operation_id: String,
    pub invocation_id: String,
    pub kind: SpendKind,
    pub estimated: CostEstimate,
    pub estimated_dollars: Option<f64>,
}

/// Whether a reservation is still held, reconciled, or cancelled with exposure.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationState {
    InFlight,
    Reconciled,
    CancelledUnresolved,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Entry {
    reservation: Reservation,
    state: ReservationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt_hash: Option<String>,
    observed: CostEstimate,
    observed_dollars: Option<f64>,
    cpu_observed: bool,
}

/// Reconciled totals. Estimated and observed never overwrite each other; an
/// unobserved component is counted as unobserved, not as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct BudgetTotals {
    pub estimated_prompt_tokens: f64,
    pub estimated_completion_tokens: f64,
    pub estimated_gpu_seconds: f64,
    pub observed_prompt_tokens: f64,
    pub observed_completion_tokens: f64,
    pub observed_gpu_seconds: f64,
    pub observed_cpu_ms: f64,
    pub unobserved_cpu_ms_estimated: f64,
    pub priced_dollars: f64,
    pub unpriced_events: u64,
    pub reserved_prompt_tokens: f64,
    pub reserved_completion_tokens: f64,
    pub reserved_gpu_seconds: f64,
    pub in_flight: u64,
    pub unresolved_in_flight: u64,
    pub cancelled_exposure_prompt_tokens: f64,
    pub cancelled_exposure_dollars: f64,
    pub reconciled_events: u64,
    pub calls: u64,
}

#[derive(Debug)]
struct Inner {
    entries: BTreeMap<String, Entry>,
    sequence: u64,
}

/// Shared ledger. Clone handles point at the same reservations so concurrent
/// workers cannot spend one allowance twice.
#[derive(Debug)]
pub struct BudgetLedger {
    limits: BudgetLimits,
    pricing: Option<PricingTable>,
    inner: Mutex<Inner>,
}

impl BudgetLedger {
    /// Create a ledger with the host's enforceable limits. The seed price list
    /// is used only when the limits name its version.
    #[must_use]
    pub fn new(limits: BudgetLimits) -> Self {
        let pricing = match limits.pricing_version.as_deref() {
            Some("2026-07") => Some(PricingTable::seed_2026_07()),
            _ => None,
        };
        Self {
            limits,
            pricing,
            inner: Mutex::new(Inner {
                entries: BTreeMap::new(),
                sequence: 0,
            }),
        }
    }

    pub fn limits(&self) -> &BudgetLimits {
        &self.limits
    }

    /// Hold an allowance before dispatch. Fails without changing state when
    /// any axis or the concurrency limit would be exceeded.
    pub fn reserve(
        &self,
        operation_id: &str,
        kind: SpendKind,
        estimated: CostEstimate,
    ) -> Result<Reservation, BudgetError> {
        self.reserve_invocation(operation_id, operation_id, kind, estimated, None)
    }

    /// Hold an allowance for a named invocation (retry, judge, child call).
    pub fn reserve_invocation(
        &self,
        operation_id: &str,
        invocation_id: &str,
        kind: SpendKind,
        estimated: CostEstimate,
        model_id: Option<&str>,
    ) -> Result<Reservation, BudgetError> {
        validate_estimate(estimated)?;
        let estimated_dollars = self.price_cost(model_id, &estimated);
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        self.check_allowances(&inner, estimated, estimated_dollars)?;
        inner.sequence += 1;
        let reservation = Reservation {
            reservation_id: stable_hash(json!({
                "operation_id": operation_id,
                "invocation_id": invocation_id,
                "sequence": inner.sequence,
            })),
            operation_id: operation_id.to_string(),
            invocation_id: invocation_id.to_string(),
            kind,
            estimated,
            estimated_dollars,
        };
        inner.entries.insert(
            reservation.reservation_id.clone(),
            Entry {
                reservation: reservation.clone(),
                state: ReservationState::InFlight,
                receipt_hash: None,
                observed: CostEstimate::default(),
                observed_dollars: None,
                cpu_observed: false,
            },
        );
        Ok(reservation)
    }

    fn check_allowances(
        &self,
        inner: &Inner,
        estimated: CostEstimate,
        estimated_dollars: Option<f64>,
    ) -> Result<(), BudgetError> {
        let held = held_totals(inner);
        check_axis(
            "prompt_tokens",
            self.limits.max_prompt_tokens,
            held.prompt,
            estimated.prompt_tokens,
        )?;
        check_axis(
            "completion_tokens",
            self.limits.max_completion_tokens,
            held.completion,
            estimated.completion_tokens,
        )?;
        check_axis(
            "gpu_seconds",
            self.limits.max_gpu_seconds,
            held.gpu,
            estimated.gpu_seconds,
        )?;
        if let (Some(limit), Some(dollars)) = (self.limits.max_dollars, estimated_dollars) {
            check_axis("dollars", Some(limit), held.dollars, dollars)?;
        }
        self.check_counts(inner.entries.len() as u64, held.in_flight)
    }

    fn check_counts(&self, calls: u64, in_flight: u64) -> Result<(), BudgetError> {
        if let Some(limit) = self.limits.max_calls {
            if calls >= limit {
                return Err(BudgetError::AllowanceExceeded {
                    axis: "calls".into(),
                    remaining: limit.saturating_sub(calls) as f64,
                    requested: 1.0,
                });
            }
        }
        if let Some(limit) = self.limits.max_concurrent {
            if in_flight >= limit {
                return Err(BudgetError::ConcurrencyExceeded { in_flight, limit });
            }
        }
        Ok(())
    }

    /// Reconcile a held reservation with its measured receipt. Repeating the
    /// same receipt is a no-op; a different receipt for a reconciled
    /// reservation is refused.
    pub fn reconcile(
        &self,
        reservation: &Reservation,
        receipt: &ExecutionReceipt,
    ) -> Result<(), BudgetError> {
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        let entry = inner
            .entries
            .get_mut(&reservation.reservation_id)
            .ok_or_else(|| BudgetError::UnknownReservation {
                reservation_id: reservation.reservation_id.clone(),
            })?;
        match entry.state {
            ReservationState::Reconciled => {
                if entry.receipt_hash.as_deref() == Some(receipt.receipt_hash.as_str()) {
                    return Ok(());
                }
                return Err(BudgetError::UnknownReservation {
                    reservation_id: reservation.reservation_id.clone(),
                });
            }
            ReservationState::CancelledUnresolved => {
                entry.state = ReservationState::Reconciled;
            }
            ReservationState::InFlight => {}
        }
        entry.state = ReservationState::Reconciled;
        entry.receipt_hash = Some(receipt.receipt_hash.clone());
        entry.observed = receipt.cost;
        entry.cpu_observed = receipt.cpu_time_observation == ObservationAvailability::Observed;
        entry.observed_dollars = self.price_cost(receipt.model_id.as_deref(), &receipt.cost);
        Ok(())
    }

    pub(crate) fn model_price(&self, model_id: &str) -> Option<&crate::costs::ModelPricing> {
        self.pricing
            .as_ref()
            .and_then(|pricing| pricing.models.get(model_id))
    }

    fn price_cost(&self, model_id: Option<&str>, cost: &CostEstimate) -> Option<f64> {
        let pricing = self.pricing.as_ref()?;
        if model_id.is_some_and(|id| !pricing.models.contains_key(id)) {
            return None;
        }
        Some(pricing.cost_dollars(model_id, cost))
    }

    /// Release a reservation whose outcome is unknown. Its estimated exposure
    /// stays on the books until reconciled or explicitly written off.
    pub fn cancel(&self, reservation: &Reservation) -> Result<(), BudgetError> {
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        let entry = inner
            .entries
            .get_mut(&reservation.reservation_id)
            .ok_or_else(|| BudgetError::UnknownReservation {
                reservation_id: reservation.reservation_id.clone(),
            })?;
        if entry.state == ReservationState::InFlight {
            entry.state = ReservationState::CancelledUnresolved;
        }
        Ok(())
    }

    /// Confirm a cancelled reservation produced no charge.
    pub fn write_off(&self, reservation: &Reservation) -> Result<(), BudgetError> {
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        let entry = inner
            .entries
            .get_mut(&reservation.reservation_id)
            .ok_or_else(|| BudgetError::UnknownReservation {
                reservation_id: reservation.reservation_id.clone(),
            })?;
        if entry.state == ReservationState::CancelledUnresolved {
            entry.reservation.estimated = CostEstimate::default();
            entry.reservation.estimated_dollars = entry.reservation.estimated_dollars.map(|_| 0.0);
        }
        Ok(())
    }

    pub fn state(&self, reservation: &Reservation) -> Option<ReservationState> {
        let inner = self.inner.lock().expect("budget ledger lock poisoned");
        inner
            .entries
            .get(&reservation.reservation_id)
            .map(|entry| entry.state)
    }

    #[must_use]
    pub fn totals(&self) -> BudgetTotals {
        let inner = self.inner.lock().expect("budget ledger lock poisoned");
        let mut totals = BudgetTotals {
            calls: inner.entries.len() as u64,
            ..BudgetTotals::default()
        };
        for entry in inner.entries.values() {
            let estimated = entry.reservation.estimated;
            totals.estimated_prompt_tokens += estimated.prompt_tokens;
            totals.estimated_completion_tokens += estimated.completion_tokens;
            totals.estimated_gpu_seconds += estimated.gpu_seconds;
            match entry.state {
                ReservationState::InFlight => {
                    totals.in_flight += 1;
                    totals.reserved_prompt_tokens += estimated.prompt_tokens;
                    totals.reserved_completion_tokens += estimated.completion_tokens;
                    totals.reserved_gpu_seconds += estimated.gpu_seconds;
                }
                ReservationState::CancelledUnresolved => {
                    totals.unresolved_in_flight += 1;
                    totals.cancelled_exposure_prompt_tokens += estimated.prompt_tokens;
                    totals.cancelled_exposure_dollars +=
                        entry.reservation.estimated_dollars.unwrap_or(0.0);
                }
                ReservationState::Reconciled => {
                    totals.reconciled_events += 1;
                    totals.observed_prompt_tokens += entry.observed.prompt_tokens;
                    totals.observed_completion_tokens += entry.observed.completion_tokens;
                    totals.observed_gpu_seconds += entry.observed.gpu_seconds;
                    if entry.cpu_observed {
                        totals.observed_cpu_ms += entry.observed.cpu_ms;
                    } else {
                        totals.unobserved_cpu_ms_estimated += estimated.cpu_ms;
                    }
                    match entry.observed_dollars {
                        Some(dollars) => totals.priced_dollars += dollars,
                        None => totals.unpriced_events += 1,
                    }
                }
            }
        }
        totals
    }

    /// Portable snapshot for checkpoints: limits and every reservation with
    /// its state. No live handles or credentials.
    #[must_use]
    pub fn snapshot(&self) -> BudgetSnapshot {
        let inner = self.inner.lock().expect("budget ledger lock poisoned");
        BudgetSnapshot {
            version: 1,
            limits: self.limits.clone(),
            reservations: inner
                .entries
                .values()
                .cloned()
                .map(|entry| ReservationRecord {
                    reservation: entry.reservation,
                    state: entry.state,
                    receipt_hash: entry.receipt_hash,
                    observed: entry.observed,
                    observed_dollars: entry.observed_dollars,
                    cpu_observed: entry.cpu_observed,
                })
                .collect(),
        }
    }

    /// Reopen a ledger from a checkpoint. Unknown versions are refused.
    pub fn restore(snapshot: BudgetSnapshot) -> Result<Self, BudgetError> {
        if snapshot.version != 1 {
            return Err(BudgetError::InvalidEstimate {
                reason: format!("unsupported budget snapshot version {}", snapshot.version),
            });
        }
        let ledger = Self::new(snapshot.limits);
        {
            let mut inner = ledger.inner.lock().expect("budget ledger lock poisoned");
            for record in snapshot.reservations {
                inner.sequence += 1;
                inner.entries.insert(
                    record.reservation.reservation_id.clone(),
                    Entry {
                        reservation: record.reservation,
                        state: record.state,
                        receipt_hash: record.receipt_hash,
                        observed: record.observed,
                        observed_dollars: record.observed_dollars,
                        cpu_observed: record.cpu_observed,
                    },
                );
            }
        }
        Ok(ledger)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReservationRecord {
    pub reservation: Reservation,
    pub state: ReservationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_hash: Option<String>,
    pub observed: CostEstimate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_dollars: Option<f64>,
    pub cpu_observed: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BudgetSnapshot {
    pub version: u8,
    pub limits: BudgetLimits,
    pub reservations: Vec<ReservationRecord>,
}

#[derive(Default)]
struct Held {
    prompt: f64,
    completion: f64,
    gpu: f64,
    dollars: f64,
    in_flight: u64,
}

fn held_totals(inner: &Inner) -> Held {
    let mut held = Held::default();
    for entry in inner.entries.values() {
        match entry.state {
            ReservationState::InFlight | ReservationState::CancelledUnresolved => {
                held.prompt += entry.reservation.estimated.prompt_tokens;
                held.completion += entry.reservation.estimated.completion_tokens;
                held.gpu += entry.reservation.estimated.gpu_seconds;
                held.dollars += entry.reservation.estimated_dollars.unwrap_or(0.0);
                if entry.state == ReservationState::InFlight {
                    held.in_flight += 1;
                }
            }
            ReservationState::Reconciled => {
                held.prompt += entry.observed.prompt_tokens;
                held.completion += entry.observed.completion_tokens;
                held.gpu += entry.observed.gpu_seconds;
                held.dollars += entry.observed_dollars.unwrap_or(0.0);
            }
        }
    }
    held
}

fn check_axis(
    axis: &str,
    limit: Option<f64>,
    held: f64,
    requested: f64,
) -> Result<(), BudgetError> {
    if let Some(limit) = limit {
        if held + requested > limit {
            return Err(BudgetError::AllowanceExceeded {
                axis: axis.to_string(),
                remaining: (limit - held).max(0.0),
                requested,
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_estimate(cost: CostEstimate) -> Result<(), BudgetError> {
    let values = [
        cost.prompt_tokens,
        cost.completion_tokens,
        cost.gpu_seconds,
        cost.cpu_ms,
        cost.latency_ms,
    ];
    if values
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        return Err(BudgetError::InvalidEstimate {
            reason: "cost components must be finite and non-negative".into(),
        });
    }
    Ok(())
}
