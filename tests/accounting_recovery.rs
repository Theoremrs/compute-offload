//! Durable worker budget accounting recovery (CO-POLY-04 / CO-RUN-06).
//!
//! A coordinator can die between a brokered provider call and the checkpoint that
//! would have carried its account, leaving charges in the attempt store that a
//! restored or shared [`BudgetLedger`] has never seen. These tests fix what
//! recovery may then do: adopt recorded accounts idempotently without repricing
//! observed money, keep an unresolved call visible as exposure instead of
//! pretending it never happened, settle a late receipt only when it binds to the
//! call it claims to settle, and let adopted money gate new dispatch rather than
//! be dropped at a ceiling.
//!
//! [`BudgetLedger`]: compute_offload::budget::BudgetLedger

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};

use compute_offload::budget::{
    AdoptionReason, BudgetError, BudgetLedger, BudgetLimits, BudgetSnapshot, Reservation,
    ReservationRecord, ReservationState, SpendKind,
};
use compute_offload::contracts::{validate_request, ResultOutcome, ValidatedPlan};
use compute_offload::costs::PricingTable;
use compute_offload::executors::ExecutionReceipt;
use compute_offload::graph::stable_hash;
use compute_offload::recovery::{
    attempt_accounting, reconcile_durable_attempt, CallAccounting, ExposureReason,
};
use compute_offload::workers::{
    execute_semantic_filter_durable, CompletionRequest, FileWorkerAttemptStore, FilterRequest,
    WorkerAttemptStatus, WorkerCall, WorkerCommand, WorkerError, WorkerInference, WorkerModel,
    WorkerProfile,
};
use compute_offload::{CostEstimate, ExecutorKind, Operation, OperationKind};
use serde_json::{json, Value};
use wait_timeout::ChildExt;

const SCOPE: &str = "recovery";
const ADMITTED_MODEL: &str = "cheap-model";
const ESTIMATED_PROMPT: f64 = 3_000.0;
const OBSERVED_PROMPT: f64 = 20.0;
const OBSERVED_COMPLETION: f64 = 5.0;

fn priced_limits() -> BudgetLimits {
    BudgetLimits {
        pricing_version: Some("2026-07".into()),
        ..BudgetLimits::default()
    }
}

fn estimate() -> CostEstimate {
    CostEstimate {
        prompt_tokens: ESTIMATED_PROMPT,
        completion_tokens: 64.0,
        ..CostEstimate::default()
    }
}

fn observed() -> CostEstimate {
    CostEstimate {
        prompt_tokens: OBSERVED_PROMPT,
        completion_tokens: OBSERVED_COMPLETION,
        ..CostEstimate::default()
    }
}

fn plan_and_request() -> (ValidatedPlan, FilterRequest) {
    let source = json!({"id":"collection","revision":"immutable","extraction":"text-v1","locator":{"kind":"whole"}});
    let input = json!({"id":"in","scope":"fixture","snapshot":"snapshot-a","adapter":"fixture","schema":"rows"});
    let output = json!({"id":"out","scope":"fixture","snapshot":"snapshot-b","adapter":"fixture","schema":"rows"});
    let operator = json!({"namespace":"compute_offload","name":"semantic_filter","version":1});
    let plan = json!({
        "plan": {
            "version": "1", "identity": {"run":"run","plan":"plan","revision":1}, "scope":"fixture",
            "schemas": [
                {"id":"handle","document":{"type":"object"}},
                {"id":"rows","document":{"type":"array","items":{
                    "type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"}},
                    "required":["id","text"],"additionalProperties":false
                }}}
            ],
            "sources":[source],"relations":[input],
            "operations":[{
                "id":"filter","operator":operator,"input":input,"input_schema":"handle","output_schema":"rows",
                "output_relation":output,"output_shape":"rows",
                "parameters":{"predicate":"Filter for records ending in -keep."},
                "dependencies":[],"effect":"scoped_read","capabilities":["inference.chat"],
                "quality":{"mode":"exploratory"},"coverage":"full"
            }],
            "fragments":[{
                "id":"semantic","backend":{"id":"fixture","version":"local"},
                "operations":["filter"],"materialized_outputs":["filter"]
            }]
        },
        "operators":[{
            "operator":operator,"parameter_schema":{"type":"object"},"effects":["scoped_read"],
            "required_capabilities":["inference.chat"]
        }]
    });
    let request = json!({
        "invocation":"attempt","fragment":"semantic","relation":input,
        "rows":[
            {"id":"row-0","text":"alpha-keep","sources":[source]},
            {"id":"row-1","text":"beta-drop","sources":[source]}
        ]
    });
    (
        validate_request(serde_json::from_value(plan).unwrap()).unwrap(),
        serde_json::from_value(request).unwrap(),
    )
}

/// A `/bin/sh` worker that brokers one call per id then emits `final_frame`.
fn scripted_worker(ids: &[&str], final_frame: &str) -> WorkerProfile {
    let mut script = String::from(
        r#"printf '%s\n' '{"type":"hello","protocol":1,"backend":"fixture","backend_version":"local","adapter_version":"1","library_version":"1.0","min_models":1,"max_models":1,"operators":["semantic_filter"]}'"#,
    );
    for id in ids {
        script.push_str(&format!(
            r#"; IFS= read -r command || exit 1; printf '%s\n' '{{"type":"infer","id":"{id}","purpose":"semantic_work","request":{{"model":"accurate","messages":[{{"role":"user","content":"alpha-keep"}}],"max_tokens":64}}}}'"#
        ));
    }
    if final_frame.is_empty() {
        script.push_str("; exit 0");
    } else {
        script.push_str(&format!(
            "; IFS= read -r reply || exit 1; printf '%s\n' '{final_frame}'"
        ));
    }
    WorkerProfile {
        backend: serde_json::from_value(json!({"id":"fixture","version":"local"})).unwrap(),
        command: WorkerCommand::new("/bin/sh").arg("-c").arg(script),
        models: vec![WorkerModel {
            alias: "accurate".into(),
            model_id: ADMITTED_MODEL.into(),
        }],
        timeout: Duration::from_secs(90),
    }
}

const RESULT: &str =
    r#"{"type":"result","invocation":"attempt","kept_ids":["row-0"],"details":{}}"#;

/// A provider that meters a bounded completion, optionally failing.
struct FixtureInference {
    outage: bool,
    dispatches: AtomicUsize,
}

impl FixtureInference {
    fn new() -> Self {
        Self {
            outage: false,
            dispatches: AtomicUsize::new(0),
        }
    }

    fn failing() -> Self {
        Self {
            outage: true,
            ..Self::new()
        }
    }

    fn dispatches(&self) -> usize {
        self.dispatches.load(Ordering::SeqCst)
    }
}

impl WorkerInference for FixtureInference {
    fn estimate(
        &self,
        _: &WorkerModel,
        request: &CompletionRequest,
    ) -> Result<CostEstimate, String> {
        Ok(CostEstimate {
            prompt_tokens: ESTIMATED_PROMPT,
            completion_tokens: request.max_tokens as f64,
            ..CostEstimate::default()
        })
    }

    fn complete(
        &self,
        _: &WorkerModel,
        _: &CompletionRequest,
        remaining: Duration,
    ) -> Result<Value, String> {
        assert!(!remaining.is_zero());
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        if self.outage {
            return Err("fixture provider unavailable".into());
        }
        Ok(json!({
            "choices": [{"message": {"role": "assistant", "content": "ANSWER: TRUE\n---"}}],
            "usage": {"prompt_tokens": OBSERVED_PROMPT as u64, "completion_tokens": OBSERVED_COMPLETION as u64}
        }))
    }
}

fn reservation(ledger: &BudgetLedger, invocation: &str) -> Reservation {
    ledger
        .reserve_invocation(
            "filter",
            invocation,
            SpendKind::SemanticWork,
            estimate(),
            Some(ADMITTED_MODEL),
        )
        .unwrap()
}

/// A receipt sealed the way the worker path seals one: the brokered invocation is
/// inside the hashed payload, so a rebound receipt fails verification instead of
/// settling a different call.
fn receipt(reservation: &Reservation, cost: CostEstimate) -> ExecutionReceipt {
    let operation = Operation::new(
        reservation.operation_id.clone(),
        OperationKind::NeuralSynthesis,
    );
    ExecutionReceipt::finalize_with_model(
        &operation,
        ExecutorKind::CheapModel,
        Some(ADMITTED_MODEL.into()),
        cost,
        json!({
            "invocation": reservation.invocation_id,
            "request_digest": stable_hash("provider request"),
            "response_digest": stable_hash("provider response"),
        }),
    )
    .with_unobserved_cpu()
}

/// An account as the attempt store would record it after the provider replied.
/// Dollars stay unpriced here: recovery books what it was handed, and the dollar
/// assertions below supply their own recorded amounts.
fn settled_record(reservation: &Reservation) -> ReservationRecord {
    let receipt = receipt(reservation, observed());
    ReservationRecord {
        reservation: reservation.clone(),
        state: ReservationState::Reconciled,
        receipt_hash: Some(receipt.receipt_hash.clone()),
        observed: receipt.cost,
        observed_dollars: None,
        cpu_observed: false,
    }
}

mod recovery_projection {
    use super::*;

    fn call(reservation: &Reservation, receipt: Option<ExecutionReceipt>) -> WorkerCall {
        WorkerCall {
            alias: "accurate".into(),
            model_id: ADMITTED_MODEL.into(),
            reservation: reservation.clone(),
            receipt,
        }
    }

    #[test]
    fn a_validated_receipt_settles_late_without_repricing_the_estimate() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        // The coordinator died before it could reconcile the call it dispatched.
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![call(&held, Some(receipt(&held, observed())))],
        };
        let books = ledger.snapshot().reservations;
        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(accounting.counts().settled, 1);
        assert_eq!(accounting.counts().exposure, 0);

        let report = ledger.adopt(accounting.records());
        assert!(report.is_clean());
        assert_eq!(ledger.totals().in_flight, 0);
        assert_eq!(ledger.totals().observed_prompt_tokens, OBSERVED_PROMPT);
        assert_eq!(books.len(), 1);
        let priced = PricingTable::seed_2026_07().cost_dollars(Some(ADMITTED_MODEL), &observed());
        assert!(priced > 0.0);
        assert_eq!(ledger.totals().priced_dollars, priced);
        assert_eq!(
            ledger.totals().estimated_prompt_tokens,
            ESTIMATED_PROMPT,
            "settling late leaves the admitted estimate visible"
        );
        assert!(ledger.adopt(accounting.records()).is_clean());
        assert_eq!(ledger.totals().priced_dollars, priced);
    }

    #[test]
    fn an_unverified_receipt_is_booked_as_exposure_not_observed_money() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let mut tampered = receipt(&held, observed());
        // A payload changed after sealing: the provider's words, not its meter.
        tampered.cost = CostEstimate {
            prompt_tokens: 0.0,
            completion_tokens: 0.0,
            ..CostEstimate::default()
        };
        assert!(!tampered.verify_hash());
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![call(&held, Some(tampered))],
        };

        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(accounting.counts().settled, 0);
        assert_eq!(accounting.counts().exposure, 1);
        assert!(matches!(
            &accounting.calls()[0],
            CallAccounting::Exposure {
                reason: ExposureReason::UnverifiedReceipt,
                ..
            }
        ));
        assert!(ledger.adopt(accounting.records()).is_clean());
        let totals = ledger.totals();
        assert_eq!(totals.unresolved_in_flight, 1);
        assert_eq!(totals.observed_prompt_tokens, 0.0);
        assert_eq!(
            totals.cancelled_exposure_prompt_tokens, ESTIMATED_PROMPT,
            "an unverifiable receipt never erases the exposure it was admitted against"
        );
    }

    #[test]
    fn a_sealed_negative_charge_preserves_the_admitted_exposure() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let invalid = receipt(
            &held,
            CostEstimate {
                prompt_tokens: -10.0,
                ..observed()
            },
        );
        assert!(invalid.verify_hash());
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![call(&held, Some(invalid))],
        };
        let account = attempt_accounting(&status, &plan, &request, &ledger);
        assert!(matches!(
            &account.calls()[0],
            CallAccounting::Exposure {
                reason: ExposureReason::InvalidTelemetry,
                ..
            }
        ));
        assert!(ledger.adopt(account.records()).is_clean());
        assert_eq!(
            ledger.totals().cancelled_exposure_prompt_tokens,
            ESTIMATED_PROMPT
        );
    }

    #[test]
    fn a_receipt_bound_to_another_call_or_fragment_is_not_settled() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let other = reservation(&ledger, "call-2");
        // A call this plan fragment never declared, dispatched under an
        // operation the recovered plan does not contain.
        let stray = ledger
            .reserve_invocation(
                "undeclared-operation",
                "call-3",
                SpendKind::SemanticWork,
                estimate(),
                Some(ADMITTED_MODEL),
            )
            .unwrap();
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![
                // Seals correctly, but belongs to the other brokered call.
                call(&held, Some(receipt(&other, observed()))),
                call(&stray, Some(receipt(&stray, observed()))),
            ],
        };

        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(accounting.counts().settled, 0);
        assert_eq!(accounting.counts().exposure, 2);
        assert!(matches!(
            &accounting.calls()[0],
            CallAccounting::Exposure {
                reason: ExposureReason::UnboundReceipt,
                ..
            }
        ));
        assert!(matches!(
            &accounting.calls()[1],
            CallAccounting::Exposure {
                reason: ExposureReason::ForeignCall,
                ..
            }
        ));
        assert!(ledger.adopt(accounting.records()).is_clean());
        assert_eq!(ledger.totals().unresolved_in_flight, 2);
        assert_eq!(ledger.totals().observed_prompt_tokens, 0.0);
    }

    #[test]
    fn one_receipt_cannot_settle_two_calls_through_the_projection() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let first = reservation(&ledger, "call-1");
        let second = reservation(&ledger, "call-2");
        let shared = receipt(&first, observed());
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![
                call(&first, Some(shared.clone())),
                // The same provider receipt re-labelled for a second call.
                call(&second, Some(shared)),
            ],
        };

        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(accounting.counts().settled, 1);
        assert_eq!(accounting.counts().exposure, 1);
        assert!(matches!(
            &accounting.calls()[1],
            CallAccounting::Exposure {
                reason: ExposureReason::ForeignReceipt,
                ..
            }
        ));
        assert!(ledger.adopt(accounting.records()).is_clean());
        let totals = ledger.totals();
        assert_eq!(totals.reconciled_events, 1);
        assert_eq!(totals.unresolved_in_flight, 1);
        assert_eq!(totals.observed_prompt_tokens, OBSERVED_PROMPT);
        assert_eq!(totals.calls, 2);
    }

    #[test]
    fn a_store_receipt_that_contradicts_a_settled_account_is_disputed_not_overwritten() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let settled = settled_record(&held);
        let settled_hash = settled.receipt_hash.clone().unwrap();
        assert!(ledger.adopt(std::slice::from_ref(&settled)).is_clean());
        let before = ledger.totals();

        // The store later produces a differently metered receipt for the same call.
        let divergent = receipt(&held, estimate());
        assert!(divergent.verify_hash());
        let divergent_hash = divergent.receipt_hash.clone();

        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![call(&held, Some(divergent))],
        };
        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(accounting.counts().disputed, 1);
        assert_eq!(accounting.counts().settled, 0);
        assert_eq!(
            accounting.records().len(),
            0,
            "a disputed account adopts nothing"
        );
        match &accounting.calls()[0] {
            CallAccounting::Disputed {
                reservation_id,
                recorded,
                settled,
            } => {
                assert_eq!(reservation_id, &held.reservation_id);
                assert_eq!(recorded.as_deref().unwrap(), divergent_hash.as_str());
                assert_eq!(settled.as_str(), settled_hash.as_str());
            }
            other => panic!("expected a disputed account, got {other:?}"),
        }
        let report = ledger.adopt(accounting.records());
        assert!(report.is_clean());
        assert_eq!(ledger.totals(), before);
    }

    #[test]
    fn a_dispatch_with_no_receipt_stays_uncertain_exposure_at_its_estimate() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![call(&held, None)],
        };

        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(accounting.counts().exposure, 1);
        assert!(matches!(
            &accounting.calls()[0],
            CallAccounting::Exposure {
                reason: ExposureReason::DispatchedWithoutReceipt,
                ..
            }
        ));
        assert!(ledger.adopt(accounting.records()).is_clean());
        assert_eq!(ledger.totals().unresolved_in_flight, 1);
        assert_eq!(
            ledger.totals().cancelled_exposure_prompt_tokens,
            ESTIMATED_PROMPT
        );
        // Adoption of a dispatch the ledger never admitted still records it, so a
        // restored host cannot lose spend it never saw.
        let fresh = BudgetLedger::new(priced_limits());
        let accounting = attempt_accounting(&status, &plan, &request, &fresh);
        assert!(fresh.adopt(accounting.records()).is_clean());
        assert_eq!(fresh.totals().unresolved_in_flight, 1);
        assert_eq!(
            fresh.totals().cancelled_exposure_prompt_tokens,
            ESTIMATED_PROMPT
        );
    }

    #[test]
    fn a_validated_receipt_for_an_unadmitted_call_is_still_booked_as_paid() {
        let (plan, request) = plan_and_request();
        let fresh = BudgetLedger::new(priced_limits());
        let held = reservation(&BudgetLedger::new(priced_limits()), "call-1");
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![call(&held, Some(receipt(&held, observed())))],
        };

        let accounting = attempt_accounting(&status, &plan, &request, &fresh);
        assert_eq!(accounting.counts().settled, 1);
        assert!(fresh.adopt(accounting.records()).is_clean());
        let totals = fresh.totals();
        assert_eq!(totals.reconciled_events, 1);
        assert_eq!(totals.observed_prompt_tokens, OBSERVED_PROMPT);
        assert_eq!(totals.calls, 1);
        assert!(fresh.adopt(accounting.records()).is_clean());
        assert_eq!(
            fresh.totals(),
            totals,
            "a repeated recovery books one payment"
        );
    }
}

mod durable_recovery {
    use super::*;

    const CHILD_ROOT: &str = "ACCOUNTING_RECOVERY_CRASH_ROOT";
    const CRASH_EXIT: i32 = 61;

    /// Recovers a real coordinator crash: one call whose receipt reached durable
    /// storage, one call dispatched but never answered, and a checkpoint that
    /// froze both as holds.
    #[test]
    fn crash_after_dispatch_recovers_settled_and_uncertain_accounts_once() {
        if let Some(root) = env::var_os(CHILD_ROOT) {
            crash_during_second_dispatch(Path::new(&root));
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "durable_recovery::crash_after_dispatch_recovers_settled_and_uncertain_accounts_once",
            ])
            .env(CHILD_ROOT, root)
            .spawn()
            .unwrap();
        let status = child.wait_timeout(Duration::from_secs(30)).unwrap();
        if status.is_none() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(
            status.and_then(|status| status.code()),
            Some(CRASH_EXIT),
            "the child must die between provider dispatch and commitment"
        );
        assert_eq!(fs::read_to_string(root.join("dispatched")).unwrap(), "sent");

        let (plan, request) = plan_and_request();
        let store = FileWorkerAttemptStore::open(root.join("attempts")).unwrap();
        let WorkerAttemptStatus::Interrupted { calls } =
            store.status(SCOPE, &plan, &request).unwrap().unwrap()
        else {
            panic!("a vanished coordinator must leave an interrupted attempt");
        };
        assert_eq!(calls.len(), 2);
        assert!(calls[0].receipt.is_some());
        assert!(calls[1].receipt.is_none());

        // The restored ledger is the last checkpoint, which froze the first call
        // as a hold and never saw the second at all.
        let checkpoint: BudgetSnapshot =
            serde_json::from_str(&fs::read_to_string(root.join("checkpoint.json")).unwrap())
                .unwrap();
        assert_eq!(checkpoint.reservations.len(), 1);
        assert_eq!(
            checkpoint.reservations[0].state,
            ReservationState::InFlight,
            "the checkpoint predates every settlement"
        );
        let ledger = BudgetLedger::restore(checkpoint).unwrap();
        let observed_prompt = calls[0].receipt.as_ref().unwrap().cost.prompt_tokens;
        assert_eq!(observed_prompt, OBSERVED_PROMPT);

        let accounting = attempt_accounting(
            &store.status(SCOPE, &plan, &request).unwrap().unwrap(),
            &plan,
            &request,
            &ledger,
        );
        assert_eq!(accounting.counts().settled, 1);
        assert_eq!(accounting.counts().exposure, 1);
        assert!(ledger.adopt(accounting.records()).is_clean());

        let totals = ledger.totals();
        assert_eq!(
            totals.reconciled_events, 1,
            "the answered call is paid work"
        );
        assert_eq!(
            totals.unresolved_in_flight, 1,
            "the vanishing call is exposure"
        );
        assert_eq!(totals.in_flight, 0);
        assert_eq!(totals.observed_prompt_tokens, OBSERVED_PROMPT);
        assert_eq!(totals.cancelled_exposure_prompt_tokens, ESTIMATED_PROMPT);
        assert_eq!(totals.calls, 2);
        let observation = calls[0].receipt.as_ref().unwrap().cost;
        assert_eq!(
            totals.priced_dollars,
            PricingTable::seed_2026_07().cost_dollars(Some(ADMITTED_MODEL), &observation),
            "the crash is settled at the provider's meter, not the estimate"
        );
        assert_eq!(
            totals.cancelled_exposure_dollars,
            PricingTable::seed_2026_07().cost_dollars(Some(ADMITTED_MODEL), &estimate()),
            "the unanswered call keeps its admitted allowance visible as exposure"
        );

        // Recovery is idempotent however often the host retries it.
        let accounting = attempt_accounting(
            &store.status(SCOPE, &plan, &request).unwrap().unwrap(),
            &plan,
            &request,
            &ledger,
        );
        assert_eq!(accounting.counts().settled, 1);
        assert_eq!(accounting.counts().exposure, 1);
        assert_eq!(
            accounting.counts().known,
            2,
            "both accounts are on the books after the first recovery"
        );
        assert!(ledger.adopt(accounting.records()).is_clean());
        assert_eq!(ledger.totals(), totals);

        // Nothing recovered here re-dispatches an unknown outcome.
        let provider = FixtureInference::new();
        assert!(matches!(
            execute_semantic_filter_durable(
                &store,
                SCOPE,
                &plan,
                &request,
                &two_call_worker(),
                &ledger,
                &provider,
            ),
            Err(WorkerError::AttemptInterrupted)
        ));
        assert_eq!(provider.dispatches(), 0);
        assert_eq!(
            ledger.totals(),
            totals,
            "refusing a replay changes no money"
        );
    }

    #[test]
    fn a_committed_attempt_contributes_no_new_accounts_to_its_own_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let store = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let (plan, request) = plan_and_request();
        let provider = FixtureInference::new();
        let ledger = BudgetLedger::new(priced_limits());
        let execution = execute_semantic_filter_durable(
            &store,
            SCOPE,
            &plan,
            &request,
            &one_call_worker(),
            &ledger,
            &provider,
        )
        .unwrap();
        assert!(execution.error.is_none());
        let before = ledger.totals();
        assert_eq!(before.reconciled_events, 1);

        let recovery = reconcile_durable_attempt(&store, SCOPE, &plan, &request, &ledger)
            .unwrap()
            .expect("the committed attempt is durable");
        assert_eq!(recovery.accounting.counts().settled, 1);
        assert_eq!(
            recovery.accounting.counts().known,
            1,
            "the ledger already carries what the store records"
        );
        assert_eq!(recovery.adoption.identical, 1);
        assert_eq!(recovery.adoption.adopted + recovery.adoption.advanced, 0);
        assert!(recovery.adoption.is_clean());
        assert_eq!(
            ledger.totals(),
            before,
            "already observed money is neither repriced nor recounted"
        );

        // A ledger from another host adopts the same accounts from the store.
        let restored = BudgetLedger::new(priced_limits());
        let recovery = reconcile_durable_attempt(&store, SCOPE, &plan, &request, &restored)
            .unwrap()
            .unwrap();
        assert!(recovery.adoption.is_clean());
        assert_eq!(recovery.adoption.adopted, 1);
        assert_eq!(restored.totals().reconciled_events, 1);
        assert_eq!(restored.totals().observed_prompt_tokens, OBSERVED_PROMPT);
        assert_eq!(
            restored.totals().priced_dollars,
            ledger.totals().priced_dollars
        );
        assert!(
            reconcile_durable_attempt(&store, "unrelated", &plan, &request, &restored)
                .unwrap()
                .is_none(),
            "a caller outside the authenticated scope recovers no accounts"
        );
    }

    #[test]
    fn a_provider_outage_commits_uncertainty_that_recovery_does_not_charge_twice() {
        let directory = tempfile::tempdir().unwrap();
        let store = FileWorkerAttemptStore::open(directory.path()).unwrap();
        let (plan, request) = plan_and_request();
        let provider = FixtureInference::failing();
        let ledger = BudgetLedger::new(priced_limits());
        let execution = execute_semantic_filter_durable(
            &store,
            SCOPE,
            &plan,
            &request,
            &one_call_worker(),
            &ledger,
            &provider,
        )
        .unwrap();
        assert!(matches!(
            execution.result.outcome,
            ResultOutcome::Unknown { .. }
        ));
        assert_eq!(provider.dispatches(), 1);
        let exposed = ledger.totals();
        assert_eq!(exposed.unresolved_in_flight, 1);
        assert_eq!(exposed.observed_prompt_tokens, 0.0);

        let recovery = reconcile_durable_attempt(&store, SCOPE, &plan, &request, &ledger)
            .unwrap()
            .unwrap();
        assert_eq!(recovery.accounting.counts().exposure, 1);
        assert!(recovery.adoption.is_clean());
        assert_eq!(ledger.totals(), exposed);

        // Replaying the attempt returns the committed uncertain result; it does
        // not send the provider a second request.
        let replayed = execute_semantic_filter_durable(
            &store,
            SCOPE,
            &plan,
            &request,
            &one_call_worker(),
            &ledger,
            &provider,
        )
        .unwrap();
        assert_eq!(replayed.result.outcome, execution.result.outcome);
        assert_eq!(provider.dispatches(), 1);
        assert_eq!(ledger.totals(), exposed);
    }

    fn one_call_worker() -> WorkerProfile {
        scripted_worker(&["call-1"], RESULT)
    }

    fn two_call_worker() -> WorkerProfile {
        scripted_worker(&["call-1", "call-2"], "")
    }

    /// Runs inside the child: checkpoints between the first dispatch and its
    /// reconciliation, then dies inside the second provider call.
    fn crash_during_second_dispatch(root: &Path) -> ! {
        let (plan, request) = plan_and_request();
        let store = FileWorkerAttemptStore::open(root.join("attempts")).unwrap();
        let ledger = Arc::new(BudgetLedger::new(priced_limits()));
        let provider = CrashProvider {
            ledger: Arc::clone(&ledger),
            root: root.to_path_buf(),
            inner: FixtureInference::new(),
        };
        let outcome = execute_semantic_filter_durable(
            &store,
            SCOPE,
            &plan,
            &request,
            &two_call_worker(),
            &ledger,
            &provider,
        );
        panic!("the coordinator must die inside the provider: {outcome:?}");
    }

    struct CrashProvider {
        ledger: Arc<BudgetLedger>,
        root: PathBuf,
        inner: FixtureInference,
    }

    impl WorkerInference for CrashProvider {
        fn estimate(
            &self,
            model: &WorkerModel,
            request: &CompletionRequest,
        ) -> Result<CostEstimate, String> {
            self.inner.estimate(model, request)
        }

        fn complete(
            &self,
            model: &WorkerModel,
            request: &CompletionRequest,
            remaining: Duration,
        ) -> Result<Value, String> {
            if self.inner.dispatches() >= 1 {
                // Second call: dispatched, never answered. Die before the host
                // can record the outcome or reconcile the hold.
                fs::write(self.root.join("dispatched"), "sent").unwrap();
                std::process::exit(CRASH_EXIT);
            }
            // First call, mid-flight: the ledger holds it and nothing has settled.
            // This is the oldest state a restored host can plausibly reopen.
            write_json(&self.root.join("checkpoint.json"), &self.ledger.snapshot());
            self.inner.complete(model, request, remaining)
        }
    }

    fn write_json(path: &Path, value: &impl serde::Serialize) {
        fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    }
}

mod ledger_adoption {
    use super::*;

    #[test]
    fn adoption_is_idempotent_for_identical_records() {
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let record = settled_record(&held);
        let first = ledger.adopt(std::slice::from_ref(&record));
        let after_first = ledger.totals();
        let second = ledger.adopt(&[record]);

        assert_eq!(first.adopted + first.advanced, 1);
        assert_eq!(ledger.state(&held), Some(ReservationState::Reconciled));
        assert_eq!(second.identical, 1);
        assert!(second.refusals.is_empty());
        assert_eq!(after_first, ledger.totals());
    }

    #[test]
    fn adoption_never_reprices_already_observed_money() {
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        // Recorded where the money was observed, under a price list this ledger
        // does not carry. Adoption is accounting, not a new admission.
        let record = ReservationRecord {
            reservation: held,
            state: ReservationState::Reconciled,
            receipt_hash: Some(stable_hash("foreign receipt")),
            observed: observed(),
            observed_dollars: Some(0.5),
            cpu_observed: false,
        };
        let report = ledger.adopt(std::slice::from_ref(&record));
        assert!(report.is_clean());
        assert_eq!(
            ledger.totals().priced_dollars,
            0.5,
            "adoption is accounting, not a new admission"
        );
        assert_eq!(
            ledger.totals().estimated_prompt_tokens,
            ESTIMATED_PROMPT,
            "the admitted estimate survives untouched"
        );
        assert!(ledger.adopt(&[record]).is_clean());
        assert_eq!(ledger.totals().priced_dollars, 0.5);
    }

    #[test]
    fn adopted_money_gates_later_dispatch_instead_of_being_dropped() {
        let limits = BudgetLimits {
            max_prompt_tokens: Some(10_000.0),
            max_dollars: Some(1.0),
            ..priced_limits()
        };
        let ledger = BudgetLedger::new(limits);
        let held = reservation(&ledger, "call-1");
        let record = ReservationRecord {
            reservation: held,
            state: ReservationState::Reconciled,
            receipt_hash: Some(stable_hash("foreign receipt")),
            observed: CostEstimate {
                prompt_tokens: 9_000.0,
                completion_tokens: 64.0,
                ..CostEstimate::default()
            },
            // Past the dollar ceiling this ledger enforces for new work.
            observed_dollars: Some(3.0),
            cpu_observed: false,
        };
        assert!(
            ledger.adopt(&[record]).is_clean(),
            "recorded money is a fact about work already dispatched"
        );
        assert_eq!(ledger.totals().observed_prompt_tokens, 9_000.0);
        assert_eq!(ledger.totals().priced_dollars, 3.0);
        let error = ledger
            .reserve_invocation(
                "filter",
                "call-2",
                SpendKind::SemanticWork,
                estimate(),
                Some(ADMITTED_MODEL),
            )
            .expect_err("adopted exposure must constrain new dispatch");
        assert!(
            matches!(error, BudgetError::AllowanceExceeded { .. }),
            "{error}"
        );
    }

    #[test]
    fn adoption_closes_a_dead_hold_as_unresolved_exposure() {
        let ledger = BudgetLedger::new(BudgetLimits {
            max_prompt_tokens: Some(5_000.0),
            ..BudgetLimits::default()
        });
        let held = reservation(&ledger, "call-1");
        assert_eq!(ledger.state(&held), Some(ReservationState::InFlight));

        // The attempt store recorded the reservation but never saw an outcome.
        let exposure = ReservationRecord {
            reservation: held,
            state: ReservationState::CancelledUnresolved,
            receipt_hash: None,
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        };
        let report = ledger.adopt(std::slice::from_ref(&exposure));
        let totals = ledger.totals();
        assert!(report.is_clean());
        assert_eq!(report.adopted + report.advanced, 1);
        assert_eq!(totals.in_flight, 0);
        assert_eq!(totals.unresolved_in_flight, 1);
        assert_eq!(totals.cancelled_exposure_prompt_tokens, ESTIMATED_PROMPT);
        assert_eq!(totals.observed_prompt_tokens, 0.0);
        assert!(
            ledger
                .reserve_invocation(
                    "filter",
                    "call-2",
                    SpendKind::SemanticWork,
                    estimate(),
                    None,
                )
                .is_err(),
            "unresolved exposure still occupies the allowance"
        );
        assert!(ledger.adopt(&[exposure]).is_clean());
        assert_eq!(ledger.totals(), totals);
    }

    #[test]
    fn a_late_settlement_supersedes_uncertain_exposure_without_losing_it() {
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let exposure = ReservationRecord {
            reservation: held.clone(),
            state: ReservationState::CancelledUnresolved,
            receipt_hash: None,
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        };
        assert!(ledger.adopt(&[exposure]).is_clean());
        let record = settled_record(&held);
        assert!(ledger.adopt(&[record]).is_clean());

        let totals = ledger.totals();
        assert_eq!(totals.unresolved_in_flight, 0);
        assert_eq!(totals.cancelled_exposure_prompt_tokens, 0.0);
        assert_eq!(totals.reconciled_events, 1);
        assert_eq!(totals.observed_prompt_tokens, OBSERVED_PROMPT);
        assert_eq!(
            totals.unpriced_events, 1,
            "an unpriced settlement stays visible as unpriced"
        );
        assert_eq!(ledger.state(&held), Some(ReservationState::Reconciled));
    }

    #[test]
    fn adoption_refuses_an_account_that_would_move_backwards_or_change_identity() {
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let settled = settled_record(&held);
        assert!(ledger.adopt(std::slice::from_ref(&settled)).is_clean());
        let before = ledger.totals();

        // A settled account re-presented as unsettled exposure: well-formed on
        // its own, but it would erase paid money.
        let backwards = ReservationRecord {
            reservation: settled.reservation.clone(),
            state: ReservationState::CancelledUnresolved,
            receipt_hash: None,
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        };
        let mut foreign_operation = settled.clone();
        foreign_operation.reservation.operation_id = "other-filter".into();
        let mut foreign_invocation = settled.clone();
        foreign_invocation.reservation.invocation_id = stable_hash("other call");
        let mut reshaped_estimate = settled.clone();
        reshaped_estimate.reservation.estimated = CostEstimate {
            prompt_tokens: ESTIMATED_PROMPT * 2.0,
            completion_tokens: 64.0,
            ..CostEstimate::default()
        };

        let report = ledger.adopt(&[
            backwards.clone(),
            foreign_operation,
            foreign_invocation,
            reshaped_estimate,
        ]);
        assert_eq!(report.refusals.len(), 4, "{report:?}");
        assert!(report
            .refusals
            .iter()
            .all(|refusal| matches!(refusal.reason, AdoptionReason::ConflictingAccount(_))));
        assert_eq!(ledger.totals(), before, "a refusal changes nothing");
        assert!(ledger.adopt(std::slice::from_ref(&settled)).is_clean());
        assert_eq!(ledger.totals(), before);

        // Shape is checked before rank: an unsettled state carrying settlement
        // evidence describes no point on the ledger's track, whatever the books
        // already hold.
        let malformed = ReservationRecord {
            receipt_hash: settled.receipt_hash.clone(),
            ..backwards
        };
        let report = ledger.adopt(&[malformed]);
        assert!(matches!(
            &report.refusals[0].reason,
            AdoptionReason::InvalidAccount(_)
        ));
        assert_eq!(ledger.totals(), before);
    }

    #[test]
    fn a_written_off_account_is_not_resurrected_by_a_late_record() {
        let (plan, request) = plan_and_request();
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        // The host confirmed the provider never charged for this call.
        ledger.cancel(&held).unwrap();
        ledger.write_off(&held).unwrap();
        let cleared = ledger.totals();
        assert_eq!(cleared.cancelled_exposure_dollars, 0.0);
        assert_eq!(cleared.priced_dollars, 0.0);

        // The provider turns up afterwards with a receipt for the same call.
        let status = WorkerAttemptStatus::Interrupted {
            calls: vec![WorkerCall {
                alias: "accurate".into(),
                model_id: ADMITTED_MODEL.into(),
                reservation: held.clone(),
                receipt: Some(receipt(&held, observed())),
            }],
        };
        let accounting = attempt_accounting(&status, &plan, &request, &ledger);
        assert_eq!(
            accounting.counts().settled,
            1,
            "the store's own account of the call is still a settlement"
        );

        let report = ledger.adopt(accounting.records());
        assert_eq!(report.refusals.len(), 1, "{report:?}");
        assert!(matches!(
            &report.refusals[0].reason,
            AdoptionReason::ConflictingAccount(_)
        ));
        assert_eq!(ledger.totals(), cleared, "a cleared account stays cleared");
        assert_eq!(
            ledger.state(&held),
            Some(ReservationState::CancelledUnresolved),
            "a durable record does not undo the host's confirmation"
        );
    }

    #[test]
    fn one_receipt_hash_settles_exactly_one_reservation() {
        let ledger = BudgetLedger::new(priced_limits());
        let first = reservation(&ledger, "call-1");
        let second = reservation(&ledger, "call-2");
        let shared = receipt(&first, observed());
        let bind = |reservation: &Reservation| ReservationRecord {
            reservation: reservation.clone(),
            state: ReservationState::Reconciled,
            receipt_hash: Some(shared.receipt_hash.clone()),
            observed: shared.cost,
            observed_dollars: None,
            cpu_observed: false,
        };

        let report = ledger.adopt(&[bind(&first), bind(&second)]);
        assert_eq!(report.adopted + report.advanced, 1);
        assert_eq!(report.refusals.len(), 1);
        assert!(matches!(
            &report.refusals[0].reason,
            AdoptionReason::ReceiptAlreadySettled { reservation_id }
                if *reservation_id == first.reservation_id
        ));
        assert_eq!(ledger.totals().reconciled_events, 1);
        assert_eq!(ledger.totals().observed_prompt_tokens, OBSERVED_PROMPT);
        // The refused call is still unaccounted, so it can be adopted as the
        // uncertain exposure it actually is.
        let exposure = ReservationRecord {
            reservation: second,
            state: ReservationState::CancelledUnresolved,
            receipt_hash: None,
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        };
        assert!(ledger.adopt(&[exposure]).is_clean());
        assert_eq!(ledger.totals().unresolved_in_flight, 1);
    }

    #[test]
    fn adoption_refuses_records_that_are_not_internally_consistent() {
        let ledger = BudgetLedger::new(priced_limits());
        let held = reservation(&ledger, "call-1");
        let unpriced = settled_record(&held);
        let mut no_hash = unpriced.clone();
        no_hash.receipt_hash = None;
        let mut hold_with_receipt = ReservationRecord {
            reservation: held,
            state: ReservationState::InFlight,
            receipt_hash: Some(stable_hash("receipt")),
            observed: CostEstimate::default(),
            observed_dollars: None,
            cpu_observed: false,
        };
        hold_with_receipt.observed = observed();

        let mut empty_hash = unpriced.clone();
        empty_hash.receipt_hash = Some(String::new());
        let mut credits_money = unpriced.clone();
        credits_money.observed_dollars = Some(-1.0);
        let mut infinite_estimate = unpriced;
        infinite_estimate.reservation.estimated_dollars = Some(f64::INFINITY);
        let report = ledger.adopt(&[
            no_hash,
            hold_with_receipt,
            empty_hash,
            credits_money,
            infinite_estimate,
        ]);
        assert_eq!(report.refusals.len(), 5, "{report:?}");
        assert!(report
            .refusals
            .iter()
            .all(|refusal| matches!(refusal.reason, AdoptionReason::InvalidAccount(_))));
        assert_eq!(ledger.totals().calls, 1, "only the live hold exists");
    }

    #[test]
    fn a_new_hold_cannot_replace_a_recovered_account_with_a_later_sequence() {
        let origin = BudgetLedger::new(priced_limits());
        reservation(&origin, "earlier");
        let recovered = reservation(&origin, "repeat");
        let durable = settled_record(&recovered);
        let ledger = BudgetLedger::new(priced_limits());
        assert!(ledger.adopt(&[durable]).is_clean());
        let next = reservation(&ledger, "repeat");
        assert_ne!(next.reservation_id, recovered.reservation_id);
        assert_eq!(ledger.state(&recovered), Some(ReservationState::Reconciled));
        assert_eq!(ledger.totals().calls, 2);
    }

    #[test]
    fn a_restored_ledger_accepts_the_accounts_its_checkpoint_missed() {
        let live = BudgetLedger::new(priced_limits());
        let held = reservation(&live, "call-1");
        // A checkpoint taken between dispatch and reconciliation freezes the
        // hold; the settlement only exists in the attempt store.
        let snapshot: BudgetSnapshot = live.snapshot();
        let record = settled_record(&held);
        let restored = BudgetLedger::restore(snapshot).unwrap();
        assert_eq!(
            restored.state(&held),
            Some(ReservationState::InFlight),
            "the checkpoint froze the hold"
        );

        let report = restored.adopt(std::slice::from_ref(&record));
        assert!(report.is_clean());
        assert_eq!(report.advanced, 1);
        assert_eq!(restored.state(&held), Some(ReservationState::Reconciled));
        assert_eq!(restored.totals().in_flight, 0);
        assert_eq!(restored.totals().observed_prompt_tokens, OBSERVED_PROMPT);
        assert!(restored.adopt(&[record]).is_clean());
        assert_eq!(restored.totals().reconciled_events, 1);
    }
}
