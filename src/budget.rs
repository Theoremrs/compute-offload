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
    /// Known estimated monetary exposure of active reservations.
    pub reserved_dollars: f64,
    pub in_flight: u64,
    pub unresolved_in_flight: u64,
    pub cancelled_exposure_prompt_tokens: f64,
    pub cancelled_exposure_completion_tokens: f64,
    pub cancelled_exposure_gpu_seconds: f64,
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
        let estimated_dollars = if kind == SpendKind::ExactWork
            && model_id.is_none()
            && estimated.tokens() == 0.0
            && estimated.gpu_seconds == 0.0
        {
            Some(0.0)
        } else {
            model_id.and_then(|id| self.price_cost(Some(id), &estimated))
        };
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        self.check_allowances(&inner, estimated, estimated_dollars)?;
        // Restored or adopted accounts can have come from ledgers with gaps
        // in their sequence. Never replace one when minting a new hold.
        let reservation_id = loop {
            inner.sequence += 1;
            let id = stable_hash(json!({
                "operation_id": operation_id,
                "invocation_id": invocation_id,
                "sequence": inner.sequence,
            }));
            if !inner.entries.contains_key(&id) {
                break id;
            }
        };
        let reservation = Reservation {
            reservation_id,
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
        if let Some(limit) = self.limits.max_dollars {
            let dollars = estimated_dollars.ok_or_else(|| BudgetError::InvalidEstimate {
                reason: "dollar-limited invocation has no admitted price".into(),
            })?;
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
        let entry = reservation_entry(&mut inner, reservation)?;
        validate_receipt(reservation, receipt)?;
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
        let entry = reservation_entry(&mut inner, reservation)?;
        if entry.state == ReservationState::InFlight {
            entry.state = ReservationState::CancelledUnresolved;
        }
        Ok(())
    }

    /// Confirm a cancelled reservation produced no charge.
    pub fn write_off(&self, reservation: &Reservation) -> Result<(), BudgetError> {
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        let entry = reservation_entry(&mut inner, reservation)?;
        if entry.state == ReservationState::CancelledUnresolved {
            entry.reservation.estimated = CostEstimate::default();
            entry.reservation.estimated_dollars = entry.reservation.estimated_dollars.map(|_| 0.0);
        }
        Ok(())
    }

    /// A coordinator may release a hold only when it knows the request never
    /// left its admission boundary. A possibly sent request must use `cancel`.
    pub(crate) fn release_undispatched(&self, reservation: &Reservation) -> bool {
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        let id = &reservation.reservation_id;
        if inner.entries.get(id).is_some_and(|entry| {
            entry.state == ReservationState::InFlight && entry.reservation == *reservation
        }) {
            inner.entries.remove(id);
            true
        } else {
            false
        }
    }

    pub fn state(&self, reservation: &Reservation) -> Option<ReservationState> {
        let inner = self.inner.lock().expect("budget ledger lock poisoned");
        inner
            .entries
            .get(&reservation.reservation_id)
            .filter(|entry| same_invocation(entry, reservation))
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
                    totals.reserved_dollars += entry.reservation.estimated_dollars.unwrap_or(0.0);
                }
                ReservationState::CancelledUnresolved => {
                    totals.unresolved_in_flight += 1;
                    totals.cancelled_exposure_prompt_tokens += estimated.prompt_tokens;
                    totals.cancelled_exposure_completion_tokens += estimated.completion_tokens;
                    totals.cancelled_exposure_gpu_seconds += estimated.gpu_seconds;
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

fn reservation_entry<'a>(
    inner: &'a mut Inner,
    reservation: &Reservation,
) -> Result<&'a mut Entry, BudgetError> {
    inner
        .entries
        .get_mut(&reservation.reservation_id)
        .filter(|entry| same_invocation(entry, reservation))
        .ok_or_else(|| BudgetError::UnknownReservation {
            reservation_id: reservation.reservation_id.clone(),
        })
}

fn same_invocation(entry: &Entry, reservation: &Reservation) -> bool {
    // A write-off can clear the estimate without changing the invocation.
    entry.reservation.operation_id == reservation.operation_id
        && entry.reservation.invocation_id == reservation.invocation_id
        && entry.reservation.kind == reservation.kind
}

pub(crate) fn validate_receipt(
    reservation: &Reservation,
    receipt: &ExecutionReceipt,
) -> Result<(), BudgetError> {
    if receipt.operation_id != reservation.operation_id || !receipt.verify_hash() {
        return Err(BudgetError::InvalidEstimate {
            reason: "receipt must be sealed and name the reserved operation".into(),
        });
    }
    validate_estimate(receipt.cost)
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
        if !limit.is_finite() || limit < 0.0 {
            return Err(BudgetError::InvalidEstimate {
                reason: format!("{axis} limit must be finite and nonnegative; use no limit to leave it unbounded"),
            });
        }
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

/// What the ledger did with a presented batch of recovered accounts.
///
/// Adoption is the second way an account enters this ledger. The first is
/// [`reserve_invocation`](BudgetLedger::reserve_invocation), where the ledger
/// admits work before dispatch. Adoption takes accounts a durable record already
/// describes — a checkpoint this ledger restored, or a worker attempt whose
/// coordinator died between dispatch and settlement — and books them without
/// renegotiating anything a provider already measured.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AdoptionReport {
    /// Accounts newly booked: the ledger held no record under that identity.
    pub adopted: u64,
    /// Accounts moved forward. A hold this ledger admitted became unsettled
    /// exposure or a settlement; its estimate is preserved as admitted.
    pub advanced: u64,
    /// Accounts the ledger already carried exactly as presented. No money moved,
    /// which is what makes repeated recovery idempotent instead of doubled.
    pub identical: u64,
    /// Accounts refused, each naming the account and why. A refusal changes
    /// nothing, so a partially refused batch still converges: presenting it
    /// again books the sound accounts once and refuses the unsound ones again.
    pub refusals: Vec<AdoptionRefusal>,
}

impl AdoptionReport {
    /// True when every presented account was accepted.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.refusals.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AdoptionRefusal {
    pub reservation_id: String,
    pub reason: AdoptionReason,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum AdoptionReason {
    /// The ledger holds a different account under this identity, or the
    /// presentation would move it backwards. Adoption only advances: held, then
    /// unsettled, then settled.
    ConflictingAccount(String),
    /// The account contradicts itself, or meters a cost the ledger cannot hold.
    InvalidAccount(String),
    /// One provider receipt pays one dispatched call. This hash already settles
    /// the named account, so it cannot also settle this one.
    ReceiptAlreadySettled { reservation_id: String },
}

/// How far an account has progressed. A lower rank never undoes a higher one's
/// money, so accounts can be presented in any order and any number of times.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Rank {
    Held,
    Unsettled,
    Settled,
}

impl Rank {
    fn of(state: ReservationState) -> Self {
        match state {
            ReservationState::InFlight => Self::Held,
            ReservationState::CancelledUnresolved => Self::Unsettled,
            ReservationState::Reconciled => Self::Settled,
        }
    }
}

impl BudgetLedger {
    /// Book accounts recovered from durable storage outside this ledger.
    ///
    /// Limits are deliberately not enforced here. Recorded money is a fact about
    /// work a provider already saw; refusing to store it because it exceeds a
    /// ceiling would hide real exposure, the opposite of what this ledger is
    /// for. The ledger's held totals see adopted accounts on the next
    /// reservation, so recovery constrains future dispatch instead of erasing
    /// past spend.
    /// [`restore`](BudgetLedger::restore) likewise reopens records without
    /// renegotiating them.
    ///
    /// Money moves forward only, and is never repriced:
    ///
    /// - an account the ledger does not hold is booked exactly as presented;
    /// - an account the ledger holds must be presented under exactly the
    ///   reservation it was admitted with, so recovery can supply state and
    ///   evidence for a hold but can never rewrite the identity or estimate that
    ///   hold carries;
    /// - a presentation identical to the ledger's own is a no-op;
    /// - a receipt hash already settling another account is refused, so one
    ///   provider payment is never booked against two dispatched calls.
    ///
    /// Clearing an unsettled account stays with
    /// [`write_off`](BudgetLedger::write_off): adoption is a durable attestation,
    /// not a host confirmation that nothing was charged. A written-off account
    /// therefore keeps its cleared estimate, and a later record for it is refused
    /// and reported rather than resurrecting money the host attested was never
    /// charged. Adjudicating that conflict is the host's decision.
    pub fn adopt(&self, records: &[ReservationRecord]) -> AdoptionReport {
        let mut inner = self.inner.lock().expect("budget ledger lock poisoned");
        let mut settled: BTreeMap<String, String> = inner
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .receipt_hash
                    .as_ref()
                    .map(|hash| (hash.clone(), id.clone()))
            })
            .collect();
        let mut report = AdoptionReport::default();
        let mut newcomers = 0u64;
        for record in records {
            let entry = Entry::from(record.clone());
            let id = entry.reservation.reservation_id.clone();
            let outcome = validate_record(&entry)
                .and_then(|()| match inner.entries.get(&id) {
                    Some(existing) => advance(existing, &entry, &settled, &mut report),
                    None => match entry
                        .receipt_hash
                        .as_ref()
                        .and_then(|hash| settled.get(hash))
                    {
                        Some(holder) => Err(AdoptionReason::ReceiptAlreadySettled {
                            reservation_id: holder.clone(),
                        }),
                        None => {
                            report.adopted += 1;
                            newcomers += 1;
                            Ok(())
                        }
                    },
                })
                .map(|()| entry);
            match outcome {
                Ok(entry) => {
                    if let Some(hash) = &entry.receipt_hash {
                        settled.insert(hash.clone(), id.clone());
                    }
                    inner.entries.insert(id, entry);
                }
                Err(reason) => report.refusals.push(AdoptionRefusal {
                    reservation_id: id,
                    reason,
                }),
            }
        }
        // Keep the same sequence starting point as restore; admission still
        // checks for collisions because the original sequence may have gaps.
        inner.sequence += newcomers;
        report
    }

    /// Price an observed cost the way [`reconcile`](BudgetLedger::reconcile)
    /// prices a live one, so a recovered settlement and a dispatched one cannot
    /// diverge. Not public: dollars belong to the ledger that admitted the work,
    /// and a host recovering an account must not re-price money it only observed
    /// somewhere else.
    pub(crate) fn price_observed(
        &self,
        model_id: Option<&str>,
        observed: &CostEstimate,
    ) -> Option<f64> {
        self.price_cost(model_id, observed)
    }
}

/// Decide what the ledger does with an account it already holds. An identical
/// presentation is counted and accepted, which rewrites the same entry and so
/// moves no money.
fn advance(
    existing: &Entry,
    entry: &Entry,
    settled: &BTreeMap<String, String>,
    report: &mut AdoptionReport,
) -> Result<(), AdoptionReason> {
    if existing == entry {
        report.identical += 1;
        return Ok(());
    }
    if Rank::of(entry.state) <= Rank::of(existing.state) {
        return Err(AdoptionReason::ConflictingAccount(format!(
            "a {:?} account cannot replace the {:?} one on the books",
            entry.state, existing.state
        )));
    }
    if entry.reservation != existing.reservation {
        return Err(AdoptionReason::ConflictingAccount(
            "recovery supplies state and evidence for an account, never a different identity or estimate"
                .into(),
        ));
    }
    if let Some(holder) = entry
        .receipt_hash
        .as_ref()
        .and_then(|hash| settled.get(hash))
    {
        return Err(AdoptionReason::ReceiptAlreadySettled {
            reservation_id: holder.clone(),
        });
    }
    report.advanced += 1;
    Ok(())
}

/// A recovered account must describe one coherent point on the ledger's own
/// track: real identities, meters the ledger can hold, and money or evidence
/// only where the state says they exist. Shape is judged before rank, so an
/// account that contradicts itself is refused even when it would otherwise
/// advance.
fn validate_record(entry: &Entry) -> Result<(), AdoptionReason> {
    check_account_identity(&entry.reservation)?;
    check_account_amounts(entry)?;
    check_settlement_evidence(entry)?;
    check_unsettled_measurement(entry)
}

fn check_account_identity(reservation: &Reservation) -> Result<(), AdoptionReason> {
    if reservation.reservation_id.is_empty()
        || reservation.operation_id.is_empty()
        || reservation.invocation_id.is_empty()
    {
        return Err(AdoptionReason::InvalidAccount(
            "an account needs a reservation, operation and invocation identity".into(),
        ));
    }
    Ok(())
}

fn check_account_amounts(entry: &Entry) -> Result<(), AdoptionReason> {
    let reservation = &entry.reservation;
    validate_estimate(reservation.estimated)
        .and(validate_estimate(entry.observed))
        .map_err(|error| AdoptionReason::InvalidAccount(error.to_string()))?;
    if [reservation.estimated_dollars, entry.observed_dollars]
        .into_iter()
        .flatten()
        .any(|dollars| !dollars.is_finite() || dollars < 0.0)
    {
        return Err(AdoptionReason::InvalidAccount(
            "recorded dollars must be finite and nonnegative".into(),
        ));
    }
    Ok(())
}

/// A settled account names its receipt; an unsettled one carries none.
fn check_settlement_evidence(entry: &Entry) -> Result<(), AdoptionReason> {
    match (entry.state, &entry.receipt_hash) {
        (ReservationState::Reconciled, hash) if hash.as_ref().is_none_or(String::is_empty) => Err(
            AdoptionReason::InvalidAccount("a settled account names no receipt".into()),
        ),
        (ReservationState::InFlight | ReservationState::CancelledUnresolved, Some(_)) => {
            Err(AdoptionReason::InvalidAccount(
                "an unsettled account carries settlement evidence".into(),
            ))
        }
        _ => Ok(()),
    }
}

/// Only a settlement measures anything. A hold carries its estimate and no
/// observed money, which is what keeps `totals()` honest about unobserved
/// work instead of reading an absent measurement as zero spend.
fn check_unsettled_measurement(entry: &Entry) -> Result<(), AdoptionReason> {
    if entry.state != ReservationState::Reconciled
        && (entry.observed != CostEstimate::default()
            || entry.observed_dollars.is_some()
            || entry.cpu_observed)
    {
        return Err(AdoptionReason::InvalidAccount(
            "an unsettled account reports money it has not received".into(),
        ));
    }
    Ok(())
}

impl From<ReservationRecord> for Entry {
    fn from(record: ReservationRecord) -> Self {
        Self {
            reservation: record.reservation,
            state: record.state,
            receipt_hash: record.receipt_hash,
            observed: record.observed,
            observed_dollars: record.observed_dollars,
            cpu_observed: record.cpu_observed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held() -> Entry {
        Entry {
            reservation: Reservation {
                reservation_id: "r1".to_string(),
                operation_id: "op".to_string(),
                invocation_id: "call".to_string(),
                kind: SpendKind::SemanticWork,
                estimated: CostEstimate {
                    prompt_tokens: 10.0,
                    ..CostEstimate::default()
                },
                estimated_dollars: Some(0.5),
            },
            state: ReservationState::InFlight,
            receipt_hash: None,
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        }
    }

    fn settled() -> Entry {
        Entry {
            state: ReservationState::Reconciled,
            receipt_hash: Some("receipt".to_string()),
            observed: CostEstimate {
                prompt_tokens: 9.0,
                ..CostEstimate::default()
            },
            observed_dollars: Some(0.0),
            cpu_observed: true,
            ..held()
        }
    }

    fn refusal(entry: &Entry) -> String {
        match validate_record(entry) {
            Err(AdoptionReason::InvalidAccount(reason)) => reason,
            other => panic!("expected an invalid account, got {other:?}"),
        }
    }

    #[test]
    fn coherent_accounts_are_valid_records() {
        let unsettled = Entry {
            state: ReservationState::CancelledUnresolved,
            ..held()
        };
        for entry in [held(), settled(), unsettled] {
            assert_eq!(validate_record(&entry), Ok(()));
        }
    }

    #[test]
    fn a_record_needs_every_identity() {
        let edits: [fn(&mut Reservation); 3] = [
            |reservation| reservation.reservation_id.clear(),
            |reservation| reservation.operation_id.clear(),
            |reservation| reservation.invocation_id.clear(),
        ];
        for edit in edits {
            let mut entry = held();
            edit(&mut entry.reservation);
            assert_eq!(
                refusal(&entry),
                "an account needs a reservation, operation and invocation identity"
            );
        }
    }

    #[test]
    fn a_record_meters_only_costs_the_ledger_can_hold() {
        let mut estimated = held();
        estimated.reservation.estimated.gpu_seconds = f64::NAN;
        let mut observed = settled();
        observed.observed.cpu_ms = -1.0;
        for entry in [estimated, observed] {
            assert_eq!(
                refusal(&entry),
                "invalid budget estimate: cost components must be finite and non-negative"
            );
        }
    }

    #[test]
    fn recorded_dollars_must_be_finite_and_nonnegative() {
        let mut negative = held();
        negative.reservation.estimated_dollars = Some(-0.01);
        let mut nan = held();
        nan.reservation.estimated_dollars = Some(f64::NAN);
        let mut infinite = settled();
        infinite.observed_dollars = Some(f64::INFINITY);
        for entry in [negative, nan, infinite] {
            assert_eq!(
                refusal(&entry),
                "recorded dollars must be finite and nonnegative"
            );
        }
    }

    #[test]
    fn settlement_evidence_matches_the_state() {
        let unnamed = Entry {
            receipt_hash: None,
            ..settled()
        };
        let blank = Entry {
            receipt_hash: Some(String::new()),
            ..settled()
        };
        for entry in [unnamed, blank] {
            assert_eq!(refusal(&entry), "a settled account names no receipt");
        }
        for state in [
            ReservationState::InFlight,
            ReservationState::CancelledUnresolved,
        ] {
            let entry = Entry {
                state,
                receipt_hash: Some("receipt".to_string()),
                ..held()
            };
            assert_eq!(
                refusal(&entry),
                "an unsettled account carries settlement evidence"
            );
        }
    }

    #[test]
    fn only_a_settlement_reports_observed_money() {
        let mut metered = held();
        metered.observed.prompt_tokens = 1.0;
        let priced = Entry {
            observed_dollars: Some(0.0),
            ..held()
        };
        let cpu = Entry {
            state: ReservationState::CancelledUnresolved,
            cpu_observed: true,
            ..held()
        };
        for entry in [metered, priced, cpu] {
            assert_eq!(
                refusal(&entry),
                "an unsettled account reports money it has not received"
            );
        }
    }
}
