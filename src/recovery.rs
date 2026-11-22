//! Recovery of worker-attempt accounting into a [`BudgetLedger`].
//!
//! A semantic filter holds an allowance, dispatches a brokered provider call,
//! then reconciles the measured receipt. A coordinator that dies inside that
//! window leaves the money described in two places that disagree: the attempt
//! store recorded the call, and possibly its receipt, while the run's last
//! checkpoint froze the reservation as held. Neither side can be discarded — the
//! provider may already have been paid — and neither may be charged twice.
//!
//! [`attempt_accounting`] resolves the disagreement without touching anything.
//! It reads a [`WorkerAttemptStatus`] and the plan it belongs to, and projects
//! each nested call onto the account the ledger should carry.
//! [`BudgetLedger::adopt`] then books that projection idempotently.
//! [`reconcile_durable_attempt`] is the host-facing pair: read the store,
//! project, adopt.
//!
//! This module performs no dispatch and starts no worker. A recovered account
//! never re-enters a provider; whether an unanswered call may be retried stays
//! the host's decision, and the durable attempt refuses to replay an
//! interrupted binding on its own terms.
//!
//! [`BudgetLedger::adopt`]: crate::budget::BudgetLedger::adopt

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use crate::budget::{
    AdoptionReport, BudgetLedger, Reservation, ReservationRecord, ReservationState,
};
use crate::contracts::ValidatedPlan;
use crate::executors::{ExecutionReceipt, ObservationAvailability};
use crate::workers::{
    FileWorkerAttemptStore, FilterRequest, WorkerAttemptStatus, WorkerCall, WorkerError,
};
use crate::CostEstimate;

/// Every projected account of one attempt, in dispatch order.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AttemptAccounting {
    calls: Vec<CallAccounting>,
    records: Vec<ReservationRecord>,
    counts: AccountingCounts,
}

impl AttemptAccounting {
    /// One entry per recorded nested call, in the order the attempt made them.
    #[must_use]
    pub fn calls(&self) -> &[CallAccounting] {
        &self.calls
    }

    /// The accounts to adopt: settlements and exposures together, in call order.
    /// A disputed account is deliberately absent, because adopting it would move
    /// settled money backwards.
    #[must_use]
    pub fn records(&self) -> &[ReservationRecord] {
        &self.records
    }

    #[must_use]
    pub fn counts(&self) -> AccountingCounts {
        self.counts
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct AccountingCounts {
    /// Calls whose recorded receipt verifies and provably pays for that call.
    pub settled: u64,
    /// Calls whose outcome or charge remains unresolved.
    pub exposure: u64,
    /// Calls the store describes one way and the ledger has already settled
    /// another. Reported, never overwritten.
    pub disputed: u64,
    /// Projected accounts the ledger already carries exactly. They adopt as
    /// no-ops, which is what makes a repeated recovery provably idempotent.
    pub known: u64,
}

/// What one nested provider call accounts for.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CallAccounting {
    /// The recorded receipt pays for this call. Booked at what the provider
    /// measured, priced as the destination ledger prices a live reconciliation.
    Settled(ReservationRecord),
    /// Nothing verifiable settles this call, so the allowance admitted for it
    /// stays on the books as unresolved exposure — the one figure both sides of
    /// the disagreement agree on.
    Exposure {
        reason: ExposureReason,
        record: ReservationRecord,
    },
    /// The ledger already settled this account against a different receipt than
    /// the store holds, or the store holds no receipt for settled money. Both
    /// hashes are reported so a host can adjudicate the disagreement; recovery
    /// adopts nothing, since the newer record does not unpay a settlement.
    Disputed {
        reservation_id: String,
        recorded: Option<String>,
        settled: String,
    },
}

/// Why a call's charge cannot be settled from the durable record.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExposureReason {
    /// The call reached the provider and no receipt was ever recorded.
    DispatchedWithoutReceipt,
    /// The recorded receipt no longer matches the payload it seals.
    UnverifiedReceipt,
    /// The recorded receipt cannot substantiate a valid charge.
    InvalidTelemetry,
    /// The receipt seals a different invocation than the reservation it is
    /// offered against, so it cannot be shown to pay for this call.
    UnboundReceipt,
    /// The call is not attributable to the plan fragment being recovered: an
    /// undeclared operation, or a receipt naming another operation or model.
    ForeignCall,
    /// The receipt already settles a different reservation.
    ForeignReceipt,
}

/// A durable attempt's accounts, and what the ledger did with them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AttemptRecovery {
    pub accounting: AttemptAccounting,
    pub adoption: AdoptionReport,
}

/// Project what each nested call of an attempt accounts for.
///
/// Attribution is proven, never assumed. A receipt settles a call only if it
/// verifies against its own sealed payload, seals the invocation its reservation
/// carries, names that reservation's operation and the call's model, belongs to
/// an operation the fragment declares, and does not already settle another call
/// in this attempt or in `ledger`. Anything less is exposure at the admitted
/// allowance, so a mistargeted receipt can overstate exposure but can never
/// invent a payment or erase one.
///
/// `ledger` is read only: its snapshot supplies the accounts already carried,
/// and its price list prices the observed costs it is asked to settle.
#[must_use]
pub fn attempt_accounting(
    status: &WorkerAttemptStatus,
    plan: &ValidatedPlan,
    request: &FilterRequest,
    ledger: &BudgetLedger,
) -> AttemptAccounting {
    let known: BTreeMap<String, ReservationRecord> = ledger
        .snapshot()
        .reservations
        .into_iter()
        .map(|record| (record.reservation.reservation_id.clone(), record))
        .collect();
    let calls = match status {
        WorkerAttemptStatus::Completed(execution) => &execution.calls,
        WorkerAttemptStatus::Interrupted { calls } => calls,
    };
    let mut settled: BTreeMap<String, String> = known
        .values()
        .filter_map(|record| {
            record
                .receipt_hash
                .clone()
                .map(|hash| (hash, record.reservation.reservation_id.clone()))
        })
        .collect();

    let mut accounting = AttemptAccounting::default();
    for call in calls {
        let account = classify(call, plan, request, &known, &mut settled, ledger);
        match &account {
            CallAccounting::Settled(record) => {
                accounting.counts.settled += 1;
                accounting.book(record, &known);
            }
            CallAccounting::Exposure { record, .. } => {
                accounting.counts.exposure += 1;
                accounting.book(record, &known);
            }
            CallAccounting::Disputed { .. } => accounting.counts.disputed += 1,
        }
        accounting.calls.push(account);
    }
    accounting
}

impl AttemptAccounting {
    fn book(&mut self, record: &ReservationRecord, known: &BTreeMap<String, ReservationRecord>) {
        if known
            .get(&record.reservation.reservation_id)
            .is_some_and(|held| held == record)
        {
            self.counts.known += 1;
        }
        self.records.push(record.clone());
    }
}

fn classify(
    call: &WorkerCall,
    plan: &ValidatedPlan,
    request: &FilterRequest,
    known: &BTreeMap<String, ReservationRecord>,
    settled: &mut BTreeMap<String, String>,
    ledger: &BudgetLedger,
) -> CallAccounting {
    let reservation = &call.reservation;
    let held = known.get(&reservation.reservation_id);
    let settlement = match call.receipt.as_ref() {
        None => Err(ExposureReason::DispatchedWithoutReceipt),
        Some(receipt) => settleable(receipt, call, plan, request, settled).map(|()| receipt),
    };
    let ledger_hash = settled_account(held);

    // Settled money outranks a later record: a store receipt that disagrees with
    // the ledger's settlement is a dispute to report, never a demotion to book.
    if let Some(hash) = ledger_hash {
        if settlement.map_or(true, |receipt| receipt.receipt_hash != hash) {
            return disputed(
                reservation,
                call.receipt
                    .as_ref()
                    .map(|receipt| receipt.receipt_hash.clone()),
                hash,
            );
        }
    }
    let receipt = match settlement {
        Ok(receipt) => receipt,
        Err(reason) => return exposure(call, held, reason),
    };
    settled.insert(
        receipt.receipt_hash.clone(),
        reservation.reservation_id.clone(),
    );
    CallAccounting::Settled(ReservationRecord {
        reservation: reservation.clone(),
        state: ReservationState::Reconciled,
        receipt_hash: Some(receipt.receipt_hash.clone()),
        observed: receipt.cost,
        observed_dollars: ledger.price_observed(receipt.model_id.as_deref(), &receipt.cost),
        cpu_observed: receipt.cpu_time_observation == ObservationAvailability::Observed,
    })
}

/// Prove that one receipt pays exactly one dispatched call.
fn settleable(
    receipt: &ExecutionReceipt,
    call: &WorkerCall,
    plan: &ValidatedPlan,
    request: &FilterRequest,
    settled: &BTreeMap<String, String>,
) -> Result<(), ExposureReason> {
    let reservation = &call.reservation;
    if !receipt.verify_hash() {
        return Err(ExposureReason::UnverifiedReceipt);
    }
    if crate::budget::validate_estimate(receipt.cost).is_err() {
        return Err(ExposureReason::InvalidTelemetry);
    }
    // One provider receipt pays one dispatched call, so a collision is checked
    // before anything that could mislabel it as merely mistargeted.
    if settled
        .get(&receipt.receipt_hash)
        .is_some_and(|holder| holder != &reservation.reservation_id)
    {
        return Err(ExposureReason::ForeignReceipt);
    }
    if !binds(receipt, reservation) {
        return Err(ExposureReason::UnboundReceipt);
    }
    if !attributes(receipt, call, plan, request) {
        return Err(ExposureReason::ForeignCall);
    }
    Ok(())
}

/// The receipt hash the ledger already settled this account with, if any.
fn settled_account(held: Option<&ReservationRecord>) -> Option<&str> {
    held.filter(|record| record.state == ReservationState::Reconciled)
        .and_then(|record| record.receipt_hash.as_deref())
}

fn disputed(reservation: &Reservation, recorded: Option<String>, settled: &str) -> CallAccounting {
    CallAccounting::Disputed {
        reservation_id: reservation.reservation_id.clone(),
        recorded,
        settled: settled.to_string(),
    }
}

fn exposure(
    call: &WorkerCall,
    held: Option<&ReservationRecord>,
    reason: ExposureReason,
) -> CallAccounting {
    // An account the ledger admitted keeps that ledger's identity and estimate;
    // otherwise the durable reservation describes the call.
    let reservation = held.map_or_else(
        || call.reservation.clone(),
        |record| record.reservation.clone(),
    );
    CallAccounting::Exposure {
        reason,
        record: ReservationRecord {
            reservation,
            state: ReservationState::CancelledUnresolved,
            receipt_hash: None,
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        },
    }
}

/// A receipt pays the invocation its reservation holds, and no other.
fn binds(receipt: &ExecutionReceipt, reservation: &Reservation) -> bool {
    receipt
        .output
        .pointer("/invocation")
        .and_then(Value::as_str)
        == Some(reservation.invocation_id.as_str())
}

/// The call must belong to the fragment under recovery, and the receipt must
/// describe the same operation and model the host brokered.
fn attributes(
    receipt: &ExecutionReceipt,
    call: &WorkerCall,
    plan: &ValidatedPlan,
    request: &FilterRequest,
) -> bool {
    receipt.operation_id == call.reservation.operation_id
        && receipt.model_id.as_deref() == Some(call.model_id.as_str())
        && plan.plan().fragments.iter().any(|fragment| {
            fragment.id == request.fragment
                && fragment
                    .operations
                    .iter()
                    .any(|operation| operation.as_str() == receipt.operation_id)
        })
}

/// Read one durable attempt and book its accounts into `ledger`.
///
/// Returns `None` when the authenticated scope holds no record, which is what a
/// caller outside the original scope sees. Adoption is idempotent, so a host can
/// call this on every restart and after every checkpoint without double-charging.
pub fn reconcile_durable_attempt(
    store: &FileWorkerAttemptStore,
    scope: &str,
    plan: &ValidatedPlan,
    request: &FilterRequest,
    ledger: &BudgetLedger,
) -> Result<Option<AttemptRecovery>, WorkerError> {
    let Some(status) = store.status(scope, plan, request)? else {
        return Ok(None);
    };
    let accounting = attempt_accounting(&status, plan, request, ledger);
    let adoption = ledger.adopt(accounting.records());
    Ok(Some(AttemptRecovery {
        accounting,
        adoption,
    }))
}
