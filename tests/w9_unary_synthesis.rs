//! W9 unary integer synthesis through the ordinary operation route.
//!
//! These tests fix the public contract: one canonical kind, one forced exact
//! route with no model or cache arm, a typed `unavailable` receipt when the host
//! has not opted in, explicit solver outcomes, and receipts that conform to the
//! checked-in schemas. `unknown`, `timeout`, protocol and transport branches use
//! a native process fixture, because no honest request can make a real solver
//! produce them on demand. Solution and genuine infeasibility also run against a
//! real cvc5 when the host supplies one:
//!
//! ```sh
//! OFFLOAD_TEST_CVC5=/usr/bin/cvc5 cargo test --locked --no-default-features \
//!   --test w9_unary_synthesis -- --ignored
//! ```

use std::collections::BTreeSet;
use std::time::Duration;

use compute_offload::contracts::{EvidenceClass, OperatorName, QualityPolicy, UnitInterval};
use compute_offload::executors::sygus::{
    Affine, Cvc5Synthesis, SynthesisCapability, SynthesisExecutor, SynthesisLimits,
    SynthesisOutcome, SynthesisProblem, Term,
};
use compute_offload::executors::{
    execute_operations, execute_operations_with_planner, execute_operations_with_registry,
    ExecutionContext, ExecutionReceipt, ExecutorRegistry, OperationExecutor,
};
use compute_offload::resumable::{execute_until_synthesis, ExecutionOutcome};
use compute_offload::{
    budget::BudgetLimits, ExecutorKind, OffloadAxis, Operation, OperationKind, OperationPlanner,
    PlannerConfig,
};
use serde_json::{json, Value};

const AFFORDANCE: &str = "sygus.unary_integer";
const PROFILE: &str = "cvc5_unary_integer_v1";
const VALIDATOR: &str = "affine_interval_endpoints_i128_v1";
const DEADLINE_MS: u64 = 5_000;
/// The profile's published search ceiling, mirrored in the canonical schema.
const MAX_SEARCH_MS: u64 = 30_000;
/// Startup allowance the planner adds to the declared search deadline.
const STARTUP_ALLOWANCE_MS: f64 = 25.0;
const ASSURANCE_NONE: &str = "none";
const ASSURANCE_SOLUTION: &str = "cvc5_search_plus_affine_endpoint_validation";
const ASSURANCE_INFEASIBLE: &str = "cvc5_infeasible_for_admitted_grammar";
const REUSE_SCOPE: &str = "in_memory_report_only";

const DEPLOYMENT: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const SOURCE: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const FULL_GRAMMAR: [&str; 6] = ["input", "negate", "increment", "decrement", "zero", "one"];

fn request() -> Value {
    request_with_deadline(DEADLINE_MS)
}

fn request_with_deadline(milliseconds: u64) -> Value {
    json!({
        "profile": PROFILE,
        "specification": {"scale": "1", "offset": "1"},
        "lower": "-10",
        "upper": "10",
        "grammar": FULL_GRAMMAR,
        "search_timeout_ms": milliseconds
    })
}

fn typed_problem(lower: i64, upper: i64) -> SynthesisProblem {
    SynthesisProblem {
        specification: Affine {
            scale: 1,
            offset: 1,
        },
        lower,
        upper,
        grammar: FULL_GRAMMAR
            .into_iter()
            .map(|term| match term {
                "input" => Term::Input,
                "negate" => Term::Negate,
                "increment" => Term::Increment,
                "decrement" => Term::Decrement,
                "zero" => Term::Zero,
                _ => Term::One,
            })
            .collect::<BTreeSet<_>>(),
        source_revision: digest(SOURCE),
    }
}

/// Every operation is submitted with a model candidate attached, so a missing
/// host capability can never be mistaken for a planned model route.
fn operation(input: Value) -> Operation {
    serde_json::from_value(json!({
        "operation_id": "synth",
        "kind": "unary_synthesis",
        "input_key": input,
        "quality_floor": 0.9,
        "candidates": [{
            "executor": "expensive_model",
            "model_id": "frontier",
            "cost": {"prompt_tokens": 600.0, "completion_tokens": 200.0, "quality": 0.95}
        }]
    }))
    .expect("the public operation kind must be recognized")
}

fn plan_for(operations: Vec<Operation>) -> compute_offload::OffloadPlan {
    OperationPlanner::new(PlannerConfig::default()).plan(operations)
}

/// The default entry point has no cvc5 capability, so this exercises the typed
/// unavailable route in every non-gated assertion below.
fn route(input: Value) -> ExecutionReceipt {
    let run = execute_operations(vec![operation(input)], None, PlannerConfig::default());
    assert_eq!(
        run.plan.steps[0].selected.executor,
        ExecutorKind::CpuAffordance
    );
    single(run)
}

fn single(run: compute_offload::executors::ExecutionRun) -> ExecutionReceipt {
    let [receipt] = run.receipts.as_slice() else {
        panic!("exactly one operation receipt");
    };
    assert!(receipt.verify_hash());
    receipt.clone()
}

fn validate(schema_src: &str, name: &str, instance: &Value) {
    let schema: Value = serde_json::from_str(schema_src).expect("schema parses");
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| error.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "{name} did not conform:\ninstance = {instance}\nerrors = {errors:?}"
    );
}

macro_rules! schema {
    ($name:literal) => {
        include_str!(concat!("../spec/schemas/", $name, ".json"))
    };
}

/// Both halves of a synthesis receipt are canonical: the generic execution
/// receipt and this profile's own result document. A pre-dispatch quality block
/// is the runtime's generic refusal shape, not a synthesis result, so it is
/// checked only against the execution receipt.
fn receipt_conforms(receipt: &ExecutionReceipt) {
    validate(
        schema!("execution_receipt"),
        "synthesis execution receipt",
        &serde_json::to_value(receipt).unwrap(),
    );
    if receipt.output.get("status").is_some() {
        validate(
            schema!("unary_synthesis_run"),
            "synthesis run output",
            &receipt.output,
        );
    }
}

fn request_conforms(input: &Value) {
    validate(
        schema!("unary_synthesis_request"),
        "synthesis request",
        input,
    );
}

/// The canonical request schema is written with `additionalProperties: false`
/// and closed value sets, so any single deviation from an accepted request is
/// rejected. It is a description of the wire, not the admission gate: the
/// adapter still checks every field, including `lower <= upper`.
fn rejected(input: &Value) {
    let schema: Value = serde_json::from_str(schema!("unary_synthesis_request")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(input)
        .map(|error| error.to_string())
        .collect();
    assert!(
        !errors.is_empty(),
        "the canonical request accepted an invalid input: {input}"
    );
}

#[cfg(unix)]
mod fixture {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A native process fixture standing in for the branches a real solver cannot
    /// be asked to produce honestly. It touches `spawned` only when a search runs,
    /// so a test can prove admission happened before dispatch. Like cvc5 it reads
    /// its script to EOF before answering, so a refusal is attributed to the
    /// protocol or exit status rather than to a closed pipe.
    pub struct Fixture {
        directory: tempfile::TempDir,
        binary: std::path::PathBuf,
    }

    impl Fixture {
        pub fn new(body: &str) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let marker = directory.path().join("spawned");
            let binary = directory.path().join("cvc5-fixture");
            std::fs::write(
                &binary,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'This is cvc5 version fixture'; exit; fi\ntouch {}\nwhile read -r unused; do :; done\n{body}\n",
                    marker.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self { directory, binary }
        }

        pub fn binary(&self) -> &Path {
            &self.binary
        }

        pub fn spawned(&self) -> bool {
            self.directory.path().join("spawned").exists()
        }

        /// Forget that a search ran, so `spawned` always describes the most
        /// recent routed call rather than any call this fixture ever served.
        pub fn clear_spawned(&self) {
            let _ = std::fs::remove_file(self.directory.path().join("spawned"));
        }
    }
}

#[cfg(unix)]
use fixture::Fixture;

#[cfg(unix)]
impl Fixture {
    fn capability(&self) -> SynthesisCapability {
        SynthesisCapability {
            binary: self.binary().to_path_buf(),
            deployment_revision: digest(DEPLOYMENT),
            source_revision: digest(SOURCE),
        }
    }

    fn capability_with(&self, source: &str, deployment: &str) -> SynthesisCapability {
        SynthesisCapability {
            binary: self.binary().to_path_buf(),
            deployment_revision: digest(deployment),
            source_revision: digest(source),
        }
    }

    fn executor(&self) -> SynthesisExecutor {
        Self::connect_fixture(&self.capability())
    }

    fn connect_fixture(capability: &SynthesisCapability) -> SynthesisExecutor {
        use compute_offload::executors::sygus::{CapabilityError, SynthesisError};
        use compute_offload::workers::TransportError;

        // Like the SyGuS unit fixture, retry only the Linux fork/exec race
        // with another test briefly retaining a writable script descriptor.
        // This is the version probe, not a retry of a solver outcome.
        for _ in 0..10 {
            match SynthesisExecutor::connect(capability) {
                Err(CapabilityError::Connect(SynthesisError::Transport(
                    TransportError::Spawn(message),
                ))) if cfg!(target_os = "linux") && message.contains("os error 26") => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => return result.expect("fixture capability"),
            }
        }
        SynthesisExecutor::connect(capability).expect("fixture capability")
    }

    fn registry(&self) -> ExecutorRegistry {
        let mut registry = ExecutorRegistry::with_default_cpu_arms();
        registry.register(Box::new(self.executor()));
        registry
    }
}

#[cfg(unix)]
fn fixture_route(fixture: &Fixture, input: Value) -> ExecutionReceipt {
    fixture.clear_spawned();
    let run = execute_operations_with_registry(
        vec![operation(input)],
        None,
        PlannerConfig::default(),
        &fixture.registry(),
    );
    assert_eq!(
        run.plan.steps[0].selected.affordance_id.as_deref(),
        Some(AFFORDANCE)
    );
    single(run)
}

fn digest(hex: &str) -> [u8; 32] {
    hex.strip_prefix("sha256:")
        .unwrap()
        .as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

// ------------------------------------------------------------------- planning

#[test]
fn the_kind_plans_one_exact_route_whose_cost_tracks_the_search_deadline() {
    request_conforms(&request());
    let plan = plan_for(vec![operation(request())]);
    let step = &plan.steps[0];
    assert_eq!(step.operation.kind, OperationKind::UnarySynthesis);
    assert_eq!(step.selected.executor, ExecutorKind::CpuAffordance);
    assert_eq!(step.selected.affordance_id.as_deref(), Some(AFFORDANCE));
    assert_eq!(step.selected.cost.cpu_ms, DEADLINE_MS as f64);
    assert_eq!(
        step.selected.cost.latency_ms,
        DEADLINE_MS as f64 + STARTUP_ALLOWANCE_MS
    );
    assert_eq!(step.selected.cost.tokens(), 0.0, "no model arm is offered");
    assert_eq!(step.selected.cost.gpu_seconds, 0.0);
    assert_eq!(step.ledger_entry.axis, OffloadAxis::SymbolicOffload);
    assert_eq!(
        step.baseline.executor,
        ExecutorKind::ExpensiveModel,
        "the model arm is only the comparison cost the ledger records"
    );
    assert_eq!(
        step.ledger_entry.baseline.prompt_tokens, 612.0,
        "the frontier comparison is what an unoffloaded synthesis would have cost"
    );
    assert_eq!(
        step.selected.cost.tokens(),
        0.0,
        "no tokens are spent on synthesis"
    );
    assert!(
        !step.quality_floor_met,
        "the route publishes no quality claim, so the advisory floor is honestly unmet"
    );
    assert_eq!(step.cache_status, compute_offload::CacheLookupStatus::Miss);
    assert_eq!(step.selected.notes, Vec::<String>::new());
    assert_eq!(plan.steps.len(), 1);

    // Absent deadline plans the worst case the profile admits, never zero.
    let undated = plan_for(vec![operation(
        request()
            .as_object()
            .cloned()
            .unwrap()
            .into_iter()
            .filter(|(field, _)| field != "search_timeout_ms")
            .collect::<serde_json::Map<_, _>>()
            .into(),
    )]);
    assert_eq!(
        undated.steps[0].selected.cost.latency_ms,
        MAX_SEARCH_MS as f64 + STARTUP_ALLOWANCE_MS
    );
    assert_eq!(undated.steps[0].selected.cost.cpu_ms, MAX_SEARCH_MS as f64);

    // An unparseable request still plans the admitted ceiling, not a model.
    let broken = plan_for(vec![operation(json!({"profile": "not-a-profile"}))]);
    assert_eq!(
        broken.steps[0].selected.affordance_id.as_deref(),
        Some(AFFORDANCE)
    );
    assert_eq!(
        broken.steps[0].selected.cost.latency_ms,
        MAX_SEARCH_MS as f64 + STARTUP_ALLOWANCE_MS
    );
}

#[test]
fn the_default_registry_does_not_discover_a_cvc5_deployment() {
    // Unlike `constraint_check`, this route never selects a binary from `PATH`:
    // the host must attest the executable and both identities explicitly.
    assert!(ExecutorRegistry::with_default_cpu_arms()
        .executor_for(&OperationKind::UnarySynthesis)
        .is_none());
}

#[test]
fn no_host_capability_returns_a_typed_unavailable_receipt_in_both_runtimes() {
    let receipt = route(request());
    assert_eq!(receipt.executor, ExecutorKind::CpuAffordance);
    assert_eq!(receipt.kind, OperationKind::UnarySynthesis);
    assert_eq!(receipt.output["status"], "unavailable");
    assert_eq!(
        receipt.output["error"],
        "no host cvc5 synthesis capability is registered"
    );
    assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
    assert!(!receipt.cpu_time_observation.is_observed());
    assert_eq!(receipt.executor_id, None, "no backend is attested");
    assert_eq!(receipt.executor_version, None);
    assert_eq!(receipt.error, None);
    receipt_conforms(&receipt);

    // A planned model is not a synthesis executor: the resumable runtime must
    // complete with the same unavailable receipt rather than pause for a prompt.
    let op = operation(request());
    let compute_offload::resumable::ExecutionOutcome::Complete(run) =
        execute_until_synthesis(vec![op], None, PlannerConfig::default())
    else {
        panic!("no model request can stand in for a missing synthesis capability");
    };
    assert_eq!(run.receipts[0], receipt);

    // Absence is refused before a reservation is held, so a saturated budget
    // reports the missing capability rather than a budget refusal.
    let config = PlannerConfig {
        budget: Some(BudgetLimits {
            max_calls: Some(0),
            ..BudgetLimits::default()
        }),
        ..PlannerConfig::default()
    };
    let run = execute_operations(vec![operation(request())], None, config);
    assert_eq!(run.receipts[0].output["status"], "unavailable");
    assert!(
        run.budget.unwrap().reservations.is_empty(),
        "absence is refused before any allowance is held"
    );

    // The ledger keeps the deadline allowance: a refusal is not free CPU.
    let estimate = run.plan.steps[0].selected.cost.cpu_ms;
    assert_eq!(estimate, DEADLINE_MS as f64);
    assert_eq!(run.ledger.totals().selected_cpu_ms, estimate);
}

#[test]
fn historical_timing_refines_the_search_allowance_but_grants_no_assurance() {
    use compute_offload::costs::ObservedCostStore;
    use compute_offload::CostEstimate;

    let op = operation(request());
    let mut observed_costs = ObservedCostStore {
        min_samples: 1,
        ..ObservedCostStore::default()
    };
    observed_costs.record(&ExecutionReceipt::finalize_with_model(
        &op,
        ExecutorKind::CpuAffordance,
        None,
        CostEstimate {
            prompt_tokens: 10.0,
            cpu_ms: 17.0,
            latency_ms: 40.0,
            quality: 0.9,
            ..CostEstimate::default()
        },
        json!({}),
    ));
    let config = PlannerConfig {
        observed_costs: Some(observed_costs),
        ..PlannerConfig::default()
    };
    let plan = OperationPlanner::new(config.clone()).plan(vec![op.clone()]);
    assert_eq!(
        plan.steps[0].selected.cost,
        CostEstimate {
            cpu_ms: 17.0,
            latency_ms: 40.0,
            ..CostEstimate::default()
        },
        "timing history may refine the allowance, and nothing else"
    );
    assert_eq!(
        plan.steps[0].selected.cost.quality, 0.0,
        "an observed fast search cannot make synthesis look trustworthy"
    );

    // The refinement does not manufacture a route: the kind still runs only its
    // own exact arm.
    let run = execute_operations(vec![op], None, config);
    let receipt = &run.receipts[0];
    assert_eq!(receipt.output["status"], "unavailable");
    assert_eq!(receipt.executor, ExecutorKind::CpuAffordance);
    assert!(!receipt.cpu_time_observation.is_observed());
    assert_eq!(run.plan.steps[0].selected.cost.cpu_ms, 17.0);
    receipt_conforms(receipt);
}

#[test]
fn an_explicit_require_policy_refuses_the_route_before_any_search() {
    let fixture = Fixture::new("echo infeasible");
    let mut op = operation(request());
    op.quality_policy = Some(QualityPolicy::Require {
        metric: OperatorName::new("observed_accuracy").unwrap(),
        minimum: UnitInterval::try_from(0.5).unwrap(),
    });
    let run = execute_operations_with_registry(
        vec![op],
        None,
        PlannerConfig::default(),
        &fixture.registry(),
    );
    let receipt = single(run);
    assert!(
        receipt.output["blocked"].is_object(),
        "{:?}",
        receipt.output
    );
    assert_eq!(receipt.output.get("status"), None);
    assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
    assert!(!fixture.spawned(), "a blocked step must not spawn a search");
    receipt_conforms(&receipt);

    let config = PlannerConfig::default();
    let outcome = execute_until_synthesis(vec![operation(request())], None, config);
    assert!(matches!(outcome, ExecutionOutcome::Complete(_)));
}

#[cfg(unix)]
#[test]
fn a_cached_value_is_never_substituted_for_a_synthesis_search() {
    let fixture = Fixture::new("echo infeasible");
    let op = operation(request());
    let mut cache = compute_offload::InMemoryComputationCache::default();
    cache.put(
        &op,
        7,
        json!({"status": "solution", "term": "zero", "artifact_ref": "opaque"}),
        json!({"source": "test"}),
    );
    let planner = OperationPlanner::new(PlannerConfig {
        graph_version: 7,
        ..PlannerConfig::default()
    })
    .with_cache(cache);
    let run = execute_operations_with_planner(vec![op], None, &planner, &fixture.registry());
    assert_eq!(
        run.plan.steps[0].selected.executor,
        ExecutorKind::CpuAffordance,
        "a fresh cache entry cannot become a synthesis route"
    );
    let receipt = single(run);
    assert_eq!(receipt.executor, ExecutorKind::CpuAffordance);
    assert_eq!(
        receipt.output["status"], "no_solution",
        "{:?}",
        receipt.output
    );
    assert_eq!(receipt.output.get("artifact_ref"), None);
    assert!(fixture.spawned(), "the search must actually run");
    receipt_conforms(&receipt);
}

// ------------------------------------------------------- operation ownership

#[cfg(unix)]
#[test]
fn operation_data_can_never_select_an_executable_or_an_identity() {
    let fixture = Fixture::new("echo infeasible");
    for (field, value) in [
        ("binary", json!("/usr/bin/cvc5")),
        ("args", json!(["--lang=sygus2"])),
        ("program", json!("cvc5")),
        ("source_revision", json!(DEPLOYMENT)),
        ("deployment_revision", json!(DEPLOYMENT)),
        ("solver", json!({"backend": "cvc5"})),
        ("template", json!("temporal")),
        ("effect", json!("external_action")),
    ] {
        let mut input = request();
        input[field] = value.clone();
        let receipt = fixture_route(&fixture, input.clone());
        assert_eq!(
            receipt.output["status"], "invalid_input",
            "{field}: {:?}",
            receipt.output
        );
        assert!(receipt.output["error"].is_string(), "{field}");
        assert_eq!(receipt.evidence, [EvidenceClass::Unresolved], "{field}");
        assert!(
            !fixture.spawned(),
            "{field} must be refused before dispatch"
        );
        // The attested backend identity is the host's, whatever the operation said.
        assert_eq!(receipt.executor_id.as_deref(), Some("cvc5"), "{field}");
        assert_eq!(
            receipt.executor_version.as_deref(),
            Some(fixture.executor().backend_identity()),
            "{field}"
        );
        rejected(&input);
    }
}

#[cfg(unix)]
#[test]
fn a_pinned_backend_identity_is_checked_before_the_search_and_names_the_installed_one() {
    let fixture = Fixture::new("echo infeasible");
    let installed = fixture.executor().backend_identity().to_string();

    let mut pinned = request();
    pinned["expected_backend_identity"] = json!(installed);
    assert_eq!(
        fixture_route(&fixture, pinned.clone()).output["status"],
        "no_solution"
    );
    assert!(fixture.spawned());

    let replacement = Fixture::connect_fixture(&fixture.capability_with(
        SOURCE,
        "sha256:3333333333333333333333333333333333333333333333333333333333333333",
    ));
    assert_ne!(installed, replacement.backend_identity());
    let mut stale = request();
    stale["expected_backend_identity"] = json!(replacement.backend_identity());
    let receipt = fixture_route(&fixture, stale.clone());
    assert_eq!(receipt.output["status"], "stale_backend");
    assert_eq!(receipt.output["installed_backend_identity"], installed);
    assert_eq!(
        receipt.output["expected_backend_identity"],
        replacement.backend_identity()
    );
    assert_eq!(receipt.output.get("term"), None);
    assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
    assert!(!fixture.spawned(), "a stale pin must not dispatch");
    assert!(!receipt.cpu_time_observation.is_observed());
    receipt_conforms(&receipt);
    // A stale pin is well-formed wire data: only the adapter knows which
    // deployment is installed, so the canonical schema cannot describe it.

    // The fixture's own deployment differs from the replacement, so a pin from
    // the first connection is not honored by the second.
    let mut crossed = request();
    crossed["expected_backend_identity"] = json!(installed);
    let run = execute_operations_with_registry(
        vec![operation(crossed)],
        None,
        PlannerConfig::default(),
        &{
            let mut registry = ExecutorRegistry::new();
            registry.register(Box::new(replacement));
            registry
        },
    );
    assert_eq!(run.receipts[0].output["status"], "stale_backend");
}

#[cfg(unix)]
#[test]
fn the_synthesis_executor_claims_only_its_own_kind() {
    let fixture = Fixture::new("echo infeasible");
    let executor = fixture.executor();
    assert!(executor.supports(&OperationKind::UnarySynthesis));
    for kind in [
        OperationKind::ConstraintCheck,
        OperationKind::ConstraintOptimize,
        OperationKind::EqualityRewrite,
        OperationKind::CodeSynthesisSurrogate,
        OperationKind::NeuralSynthesis,
    ] {
        assert!(!executor.supports(&kind), "{kind:?}");
    }
    // A solver-shaped operation is not answered by the synthesis connection.
    let check = Operation::new("check", OperationKind::ConstraintCheck);
    let registry = fixture.registry();
    let receipt = registry
        .execute(&check, &ExecutionContext::default())
        .map(|receipt| receipt.output["status"].clone());
    assert_ne!(receipt.unwrap_or(Value::Null), "no_solution");
}

// --------------------------------------------------------------- wire status

#[cfg(unix)]
#[test]
fn solver_outcomes_that_bear_no_claim_keep_the_header_and_assure_nothing() {
    for (body, status, deadline) in [
        ("echo fail", "unknown", DEADLINE_MS),
        ("echo unknown", "unknown", DEADLINE_MS),
        ("while read -r unused; do :; done; sleep 30", "timeout", 250),
        ("echo 'garbage reply'", "protocol_failure", DEADLINE_MS),
        ("echo infeasible; exit 8", "transport_failure", DEADLINE_MS),
        (
            "echo '((define-fun f ((x Int)) Int (- x 1)))'",
            "invalid_candidate",
            DEADLINE_MS,
        ),
    ] {
        let fixture = Fixture::new(body);
        let receipt = fixture_route(&fixture, request_with_deadline(deadline));
        assert_eq!(receipt.output["status"], status, "{body}");
        assert_eq!(receipt.output["assurance"], ASSURANCE_NONE, "{body}");
        assert_eq!(receipt.output["profile"], PROFILE, "{body}");
        assert_eq!(receipt.output["search_deadline_ms"], deadline, "{body}");
        assert_eq!(
            receipt.output["backend_version"], "This is cvc5 version fixture",
            "{body}"
        );
        assert_eq!(
            receipt.output["problem"]["source_revision"], SOURCE,
            "{body}"
        );
        assert_eq!(
            receipt.output["problem"]["specification"],
            json!({"scale": "1", "offset": "1"}),
            "{body}"
        );
        assert_eq!(receipt.output["problem"]["lower"], "-10", "{body}");
        assert!(
            receipt.output["problem_id"]
                .as_str()
                .unwrap()
                .starts_with("sha256:"),
            "{body}"
        );
        for field in ["term", "validator", "artifact_reuse"] {
            assert_eq!(receipt.output.get(field), None, "{body} claimed {field}");
        }
        assert_eq!(receipt.evidence, [EvidenceClass::Unresolved], "{body}");
        assert_eq!(receipt.executor, ExecutorKind::CpuAffordance, "{body}");
        assert_eq!(receipt.executor_id.as_deref(), Some("cvc5"), "{body}");
        assert!(!receipt.cpu_time_observation.is_observed(), "{body}");
        assert!(receipt.cost.latency_ms >= 0.0, "{body}");
        assert_eq!(receipt.cost.cpu_ms, 0.0, "{body} observed no CPU");
        assert_eq!(receipt.cost.quality, 0.0, "{body} claims no quality");
        assert_eq!(receipt.cost.prompt_tokens, 0.0, "{body}");
        receipt_conforms(&receipt);
        assert!(fixture.spawned(), "{body} should have run a search");
    }

    // A rejected candidate names why, and a counterexample names one input.
    // Both use a grammar that excludes the term the fixture emits, so the
    // refusal is about admission rather than about the search.
    let outside = Fixture::new("echo '((define-fun f ((x Int)) Int (- x 1)))'");
    let mut narrow = request();
    narrow["grammar"] = json!(["input", "increment"]);
    let receipt = fixture_route(&outside, narrow.clone());
    assert_eq!(
        receipt.output["status"], "invalid_candidate",
        "{:?}",
        receipt.output
    );
    assert_eq!(
        receipt.output["rejection"],
        json!({"code": "outside_grammar"})
    );
    assert_eq!(receipt.output["assurance"], ASSURANCE_NONE);
    receipt_conforms(&receipt);

    // `x + 1` agrees with the constant reference at the interval's first input
    // and violates it at the second; the validator must not stop early.
    let disagreeing = Fixture::new("echo '((define-fun f ((x Int)) Int (+ x 1)))'");
    let mut constant = narrow;
    constant["lower"] = json!("0");
    constant["upper"] = json!("1");
    constant["specification"] = json!({"scale": "0", "offset": "1"});
    let receipt = fixture_route(&disagreeing, constant);
    assert_eq!(receipt.output["status"], "invalid_candidate");
    assert_eq!(
        receipt.output["rejection"],
        json!({"code": "counterexample", "input": "1"})
    );
    assert_eq!(receipt.output["assurance"], ASSURANCE_NONE);
    receipt_conforms(&receipt);
}

#[cfg(unix)]
#[test]
fn admitted_requests_are_canonicalised_and_request_errors_never_spawn_a_search() {
    let fixture = Fixture::new("echo infeasible");

    // Repeated and unordered grammar terms are a set, echoed in canonical order.
    let mut reordering = request();
    reordering["grammar"] = json!(["increment", "input", "increment"]);
    let receipt = fixture_route(&fixture, reordering);
    assert_eq!(receipt.output["status"], "no_solution");
    assert_eq!(
        receipt.output["problem"]["grammar"],
        json!(["input", "increment"])
    );
    receipt_conforms(&receipt);

    let typed = typed_problem(-10, 10);
    let complete = fixture_route(&fixture, request());
    assert_eq!(complete.output["problem_id"], typed.identity());
    assert_eq!(
        complete.output["problem"]["grammar"],
        json!(["input", "negate", "increment", "decrement", "zero", "one"])
    );

    // A different interpretation revision is a different problem, even on the
    // same deployment. The source revision joins the problem identity, not the
    // backend identity, so one host that re-attests its interpretation keeps
    // the same cvc5 deployment.
    const OTHER_SOURCE: &str =
        "sha256:4444444444444444444444444444444444444444444444444444444444444444";
    let other = Fixture::connect_fixture(&fixture.capability_with(OTHER_SOURCE, DEPLOYMENT));
    let run = execute_operations_with_registry(
        vec![operation(request())],
        None,
        PlannerConfig::default(),
        &{
            let mut registry = ExecutorRegistry::new();
            registry.register(Box::new(other));
            registry
        },
    );
    let shifted = single(run);
    assert_eq!(shifted.output["problem"]["source_revision"], OTHER_SOURCE);
    assert_ne!(
        shifted.output["problem_id"], complete.output["problem_id"],
        "the same wire request under another interpretation is another problem"
    );
    assert_eq!(
        shifted.output["problem_id"],
        SynthesisProblem {
            source_revision: digest(OTHER_SOURCE),
            ..typed_problem(-10, 10)
        }
        .identity()
    );
    assert_eq!(
        shifted.output["backend_identity"], complete.output["backend_identity"],
        "the deployment is unchanged, so the backend identity is too"
    );

    for (field, value) in [
        ("profile", json!("future_profile")),
        ("specification", json!({"scale": "1"})),
        ("specification", json!({"scale": "1", "offset": 1})),
        (
            "specification",
            json!({"scale": "1", "offset": "1", "unit": "px"}),
        ),
        ("lower", json!("01")),
        ("lower", json!("-0")),
        ("lower", json!("")),
        ("lower", json!(7)),
        // Canonical decimal syntax that no i64 can hold: the schema describes
        // the wire, and the adapter owns representable range.
        ("lower", json!("9223372036854775808")),
        ("upper", json!("-9223372036854775809")),
        ("grammar", json!([])),
        ("grammar", json!(["multiply"])),
        ("grammar", json!("input")),
        ("search_timeout_ms", json!(0)),
        ("search_timeout_ms", json!(MAX_SEARCH_MS + 1)),
        ("search_timeout_ms", json!("5000")),
        ("search_timeout_ms", json!(-1)),
    ] {
        let mut input = request();
        input[field] = value.clone();
        let receipt = fixture_route(&fixture, input.clone());
        assert_eq!(
            receipt.output["status"], "invalid_input",
            "{field} = {value}: {:?}",
            receipt.output
        );
        assert!(receipt.output["error"].is_string(), "{field} = {value}");
        assert_eq!(receipt.output.get("problem"), None, "{field} = {value}");
        assert_eq!(receipt.output.get("term"), None, "{field} = {value}");
        assert_eq!(receipt.evidence, [EvidenceClass::Unresolved], "{field}");
        assert!(!fixture.spawned(), "{field} = {value} must not dispatch");
        receipt_conforms(&receipt);
        if !matches!(
            (field, value.as_str().unwrap_or_default()),
            ("lower", "9223372036854775808") | ("upper", "-9223372036854775809")
        ) {
            rejected(&input);
        }
    }

    // An inverted interval is expressible on the wire and refused by the
    // adapter, which is the admission gate; the schema does not pretend to be.
    let mut inverted = request();
    inverted["lower"] = json!("5");
    inverted["upper"] = json!("4");
    request_conforms(&inverted);
    let receipt = fixture_route(&fixture, inverted);
    assert_eq!(receipt.output["status"], "invalid_input");
    assert!(!fixture.spawned());
    receipt_conforms(&receipt);

    // The shared control-envelope bounds apply before any process is spawned.
    let mut deep = request();
    let mut nested = json!("padding");
    for _ in 0..80 {
        nested = json!([nested]);
    }
    deep["padding"] = nested;
    assert_eq!(
        fixture_route(&fixture, deep).output["status"],
        "invalid_input"
    );
    assert!(!fixture.spawned());
}

#[cfg(unix)]
#[test]
fn a_bound_interval_reaches_the_solver_and_is_echoed_resolved() {
    struct Producer;
    impl OperationExecutor for Producer {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::PredicateFilter
        }
        fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
            ExecutionReceipt::finalize_with_model(
                op,
                ExecutorKind::CpuAffordance,
                None,
                compute_offload::CostEstimate::default(),
                json!({"lower": "-3", "upper": "3"}),
            )
        }
    }

    let fixture = Fixture::new("echo infeasible");
    let mut registry = ExecutorRegistry::new();
    registry.register(Box::new(Producer));
    registry.register(Box::new(fixture.executor()));
    let mut bound = request();
    bound["lower"] = json!({"$from": "bounds", "path": "/lower"});
    bound["upper"] = json!({"$from": "bounds", "path": "/upper"});
    let run = execute_operations_with_registry(
        vec![
            Operation::new("bounds", OperationKind::PredicateFilter),
            operation(bound),
        ],
        None,
        PlannerConfig::default(),
        &registry,
    );
    let receipt = &run.receipts[1];
    assert_eq!(
        receipt.output["status"], "no_solution",
        "{:?}",
        receipt.output
    );
    assert_eq!(receipt.output["problem"]["lower"], "-3");
    assert_eq!(receipt.output["problem"]["upper"], "3");
    assert_eq!(
        receipt.output["problem_id"],
        typed_problem(-3, 3).identity()
    );
    receipt_conforms(receipt);
}

// ----------------------------------------------------------------- real cvc5

fn cvc5_path() -> Option<std::path::PathBuf> {
    let binary = std::env::var_os("OFFLOAD_TEST_CVC5")?;
    (!binary.is_empty()).then_some(binary.into())
}

fn real_capability() -> Option<SynthesisCapability> {
    Some(SynthesisCapability {
        binary: cvc5_path()?,
        deployment_revision: digest(DEPLOYMENT),
        source_revision: digest(SOURCE),
    })
}

macro_rules! requires_cvc5 {
    () => {
        match real_capability() {
            Some(capability) => capability,
            None => {
                eprintln!("skipping: set OFFLOAD_TEST_CVC5 to an absolute cvc5 path");
                return;
            }
        }
    };
}

#[test]
#[ignore = "requires a host-installed cvc5 CLI; set OFFLOAD_TEST_CVC5 to its absolute path"]
fn real_cvc5_solution_is_proved_validated_and_scoped_on_the_public_route() {
    let capability = requires_cvc5!();
    let executor = SynthesisExecutor::connect(&capability).unwrap();
    assert!(executor.version().starts_with("This is cvc5 version "));
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(executor.clone()));
    let run = execute_operations_with_registry(
        vec![operation(request())],
        None,
        PlannerConfig::default(),
        &registry,
    );
    let receipt = single(run);
    assert_eq!(receipt.output["status"], "solution");
    assert_eq!(receipt.output["term"], "increment");
    assert_eq!(receipt.output["validator"], VALIDATOR);
    assert_eq!(receipt.output["assurance"], ASSURANCE_SOLUTION);
    assert_eq!(receipt.output["artifact_reuse"], REUSE_SCOPE);
    assert_eq!(
        receipt.output["backend_identity"],
        executor.backend_identity()
    );
    assert_eq!(receipt.output["backend_version"], executor.version());
    assert_eq!(receipt.evidence, [EvidenceClass::SolverResult]);
    assert_eq!(receipt.executor_id.as_deref(), Some("cvc5"));
    assert_eq!(
        receipt.executor_version.as_deref(),
        Some(executor.backend_identity())
    );
    assert!(!receipt.cpu_time_observation.is_observed());
    assert!(receipt.cost.latency_ms > 0.0);
    assert_eq!(receipt.cost.cpu_ms, 0.0);
    assert_eq!(
        receipt.cost.quality, 1.0,
        "a proved solution is exact for its scope"
    );
    assert_eq!(
        receipt.coverage,
        Some(compute_offload::contracts::Coverage {
            scope: compute_offload::contracts::CoverageScope::Full,
            evaluated: 2,
            total: None,
            omissions: Vec::new(),
        })
    );
    receipt_conforms(&receipt);

    // The public route reuses the typed request semantics rather than
    // reimplementing them: same problem identity, same outcome, same validator.
    let connection =
        Cvc5Synthesis::connect(capability.binary.clone(), capability.deployment_revision).unwrap();
    let typed = typed_problem(-10, 10);
    let run = connection
        .synthesize(
            &typed,
            SynthesisLimits {
                search_timeout: Duration::from_millis(DEADLINE_MS),
                validation_checks: 2,
            },
        )
        .unwrap();
    assert_eq!(run.outcome(), &SynthesisOutcome::Solution(Term::Increment));
    assert_eq!(run.problem_id(), receipt.output["problem_id"]);
    assert_eq!(run.backend_identity(), receipt.output["backend_identity"]);
    assert_eq!(run.validator(), Some(VALIDATOR));
    assert_eq!(connection.reuse(&typed, &run, 10), Ok(11));

    // Machine extrema travel through the canonical decimal strings unchanged.
    let mut extremes = request();
    extremes["lower"] = json!(i64::MIN.to_string());
    extremes["upper"] = json!(i64::MAX.to_string());
    let receipt = real_route(&capability, extremes.clone());
    assert_eq!(receipt.output["status"], "solution", "{:?}", receipt.output);
    assert_eq!(receipt.output["problem"]["lower"], i64::MIN.to_string());
    assert_eq!(receipt.output["problem"]["upper"], i64::MAX.to_string());
    assert_eq!(receipt.output["term"], "increment");
    assert_eq!(
        receipt.output["problem_id"],
        typed_problem(i64::MIN, i64::MAX).identity()
    );
    receipt_conforms(&receipt);
}

#[test]
#[ignore = "requires a host-installed cvc5 CLI; set OFFLOAD_TEST_CVC5 to its absolute path"]
fn real_cvc5_infeasibility_is_reported_as_a_grammar_scoped_no_solution() {
    let capability = requires_cvc5!();
    let mut input = request();
    input["specification"] = json!({"scale": "2", "offset": "0"});
    input["grammar"] = json!(["input", "zero"]);
    let receipt = real_route(&capability, input);
    assert_eq!(
        receipt.output["status"], "no_solution",
        "{:?}",
        receipt.output
    );
    assert_eq!(receipt.output["assurance"], ASSURANCE_INFEASIBLE);
    assert_eq!(
        receipt.output["problem"]["grammar"],
        json!(["input", "zero"])
    );
    assert_eq!(
        receipt.output["problem"]["specification"],
        json!({"scale": "2", "offset": "0"})
    );
    for field in ["term", "validator", "artifact_reuse", "rejection"] {
        assert_eq!(receipt.output.get(field), None, "{field}");
    }
    assert_eq!(receipt.evidence, [EvidenceClass::SolverResult]);
    assert!(!receipt.cpu_time_observation.is_observed());
    receipt_conforms(&receipt);
}

#[test]
#[ignore = "requires a host-installed cvc5 CLI; set OFFLOAD_TEST_CVC5 to its absolute path"]
fn a_replaced_deployment_refuses_a_pin_and_changes_the_backend_identity() {
    let capability = requires_cvc5!();
    let first = SynthesisExecutor::connect(&capability).unwrap();
    let second = SynthesisExecutor::connect(&SynthesisCapability {
        deployment_revision: digest(
            "sha256:5555555555555555555555555555555555555555555555555555555555555555",
        ),
        ..capability
    })
    .unwrap();
    assert_ne!(first.backend_identity(), second.backend_identity());

    let mut input = request();
    input["expected_backend_identity"] = json!(first.backend_identity());
    let mut registry = ExecutorRegistry::new();
    let installed = second.backend_identity().to_string();
    registry.register(Box::new(second));
    let run = execute_operations_with_registry(
        vec![operation(input)],
        None,
        PlannerConfig::default(),
        &registry,
    );
    let receipt = single(run);
    assert_eq!(
        receipt.output["status"], "stale_backend",
        "{:?}",
        receipt.output
    );
    assert_eq!(receipt.output["installed_backend_identity"], installed);
    assert_eq!(
        receipt.output["expected_backend_identity"],
        first.backend_identity()
    );
    assert_eq!(receipt.output.get("term"), None);
    assert_eq!(receipt.evidence, [EvidenceClass::Unresolved]);
    receipt_conforms(&receipt);
}

fn real_route(capability: &SynthesisCapability, input: Value) -> ExecutionReceipt {
    let executor = SynthesisExecutor::connect(capability).unwrap();
    let mut registry = ExecutorRegistry::new();
    registry.register(Box::new(executor));
    let run = execute_operations_with_registry(
        vec![operation(input)],
        None,
        PlannerConfig::default(),
        &registry,
    );
    single(run)
}

// ---------------------------------------------------------------------- MCP

fn mcp_call(parameters: Value, environment: &[(&str, String)]) -> Value {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut command = Command::new(env!("CARGO_BIN_EXE_offload-mcp"));
    command
        .env_remove("OFFLOAD_CHECKPOINT_DIR")
        .env_remove("OFFLOAD_CVC5_BINARY")
        .env_remove("OFFLOAD_CVC5_DEPLOYMENT_REVISION")
        .env_remove("OFFLOAD_CVC5_SOURCE_REVISION");
    for (key, value) in environment {
        command.env(key, value);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn fresh offload-mcp process");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": parameters})
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(response["result"].is_object(), "{response}");
    response["result"].clone()
}

fn cvc5_environment(capability: &SynthesisCapability) -> Vec<(&'static str, String)> {
    vec![
        (
            "OFFLOAD_CVC5_BINARY",
            capability.binary.display().to_string(),
        ),
        ("OFFLOAD_CVC5_DEPLOYMENT_REVISION", DEPLOYMENT.to_string()),
        ("OFFLOAD_CVC5_SOURCE_REVISION", SOURCE.to_string()),
    ]
}

#[test]
fn mcp_execute_plan_reports_typed_unavailable_without_the_host_opt_in() {
    let result = mcp_call(
        json!({"name": "execute_plan", "arguments": {"operations": [operation(request())]}}),
        &[],
    );
    assert_eq!(result["isError"], false, "{result}");
    let receipt = &result["structuredContent"]["receipts"][0];
    assert_eq!(receipt["output"]["status"], "unavailable");
    assert_eq!(receipt["kind"], "unary_synthesis");
    assert_eq!(receipt["executor"], "cpu_affordance");
    assert_eq!(receipt["cpu_time_observation"], "unobserved");
    assert_eq!(receipt["evidence"], json!(["unresolved"]));
    validate(
        schema!("execution_receipt"),
        "stdio synthesis receipt",
        receipt,
    );
    let plan = mcp_call(
        json!({"name": "plan", "arguments": {"operations": [operation(request())]}}),
        &[],
    );
    assert_eq!(
        plan["structuredContent"]["steps"][0]["selected"]["affordance_id"],
        AFFORDANCE
    );
    assert_eq!(
        plan["structuredContent"]["steps"][0]["selected"]["executor"],
        "cpu_affordance"
    );
    assert_eq!(
        plan["structuredContent"]["steps"][0]["selected"]["cost"]["latency_ms"],
        DEADLINE_MS as f64 + STARTUP_ALLOWANCE_MS
    );

    // The stdio refusal is the library refusal, not a model or cache answer.
    let library = route(request());
    assert_eq!(
        result["structuredContent"]["receipts"][0]["output"],
        library.output
    );
    assert_eq!(
        result["structuredContent"]["receipts"][0]["output"]["error"],
        "no host cvc5 synthesis capability is registered"
    );
}

#[test]
fn an_opt_in_missing_either_identity_is_a_tool_error_not_a_solver_limitation() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("cvc5");
    std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
    let binary = binary.display().to_string();
    for present in [
        ("OFFLOAD_CVC5_DEPLOYMENT_REVISION", DEPLOYMENT),
        ("OFFLOAD_CVC5_SOURCE_REVISION", SOURCE),
    ] {
        let environment = vec![
            ("OFFLOAD_CVC5_BINARY", binary.clone()),
            (present.0, present.1.to_string()),
        ];
        let result = mcp_call(
            json!({"name": "execute_plan", "arguments": {"operations": [operation(request())]}}),
            &environment,
        );
        assert_eq!(result["isError"], true, "{environment:?} -> {result}");
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        let absent = if present.0 == "OFFLOAD_CVC5_DEPLOYMENT_REVISION" {
            "OFFLOAD_CVC5_SOURCE_REVISION"
        } else {
            "OFFLOAD_CVC5_DEPLOYMENT_REVISION"
        };
        assert!(
            text.contains(absent),
            "{text} should name the missing {absent}"
        );
        assert_eq!(result.get("structuredContent"), None, "{result}");
    }
}

#[cfg(unix)]
#[test]
fn an_unattested_or_relative_cvc5_opt_in_is_a_tool_error() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("cvc5");
    std::fs::write(&binary, "#!/bin/sh\necho 'not cvc5'\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let not_cvc5 = vec![
        ("OFFLOAD_CVC5_BINARY", binary.display().to_string()),
        ("OFFLOAD_CVC5_DEPLOYMENT_REVISION", DEPLOYMENT.to_string()),
        ("OFFLOAD_CVC5_SOURCE_REVISION", SOURCE.to_string()),
    ];
    // A relative executable name is never accepted, whatever `PATH` holds.
    let relative = cvc5_environment(&SynthesisCapability {
        binary: "cvc5".into(),
        deployment_revision: digest(DEPLOYMENT),
        source_revision: digest(SOURCE),
    });
    for environment in [not_cvc5, relative] {
        let result = mcp_call(
            json!({"name": "execute_plan", "arguments": {"operations": [operation(request())]}}),
            &environment,
        );
        assert_eq!(result["isError"], true, "{environment:?} -> {result}");
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("cvc5"), "{text}");
        // A broken deployment is not reported as a solver limitation.
        assert!(!text.contains("unavailable"), "{text}");
    }
}

#[test]
#[ignore = "requires a host-installed cvc5 CLI; set OFFLOAD_TEST_CVC5 to its absolute path"]
fn mcp_execute_plan_runs_the_same_profiles_as_the_library_route() {
    let capability = requires_cvc5!();
    let mut infeasible = request();
    infeasible["grammar"] = json!(["input", "zero"]);
    infeasible["specification"] = json!({"scale": "2", "offset": "0"});
    for input in [request(), infeasible] {
        let library = real_route(&capability, input.clone());
        let result = mcp_call(
            json!({"name": "execute_plan", "arguments": {"operations": [operation(input)]}}),
            &cvc5_environment(&capability),
        );
        assert_eq!(result["isError"], false, "{result}");
        let receipt = &result["structuredContent"]["receipts"][0];
        assert_eq!(receipt["output"], library.output);
        assert_eq!(receipt["evidence"], json!(["solver_result"]));
        assert_eq!(receipt["executor_id"], "cvc5");
        assert_eq!(
            receipt["executor_version"],
            json!(library.executor_version.as_deref().unwrap())
        );
        assert_eq!(receipt["cpu_time_observation"], "unobserved");
        let wire: ExecutionReceipt = serde_json::from_value(receipt.clone()).unwrap();
        assert!(wire.verify_hash());
        // Everything the search determined travels identically over stdio and in
        // process; measured wall latency does not, so it is compared loosely.
        assert_eq!(wire.kind, library.kind);
        assert_eq!(wire.executor, library.executor);
        assert_eq!(wire.output, library.output);
        assert_eq!(wire.evidence, library.evidence);
        assert_eq!(wire.coverage, library.coverage);
        assert_eq!(wire.executor_id, library.executor_id);
        assert_eq!(wire.executor_version, library.executor_version);
        assert_eq!(wire.cost.cpu_ms, library.cost.cpu_ms);
        assert_eq!(wire.cost.quality, library.cost.quality);
        assert!(wire.cost.latency_ms > 0.0 && library.cost.latency_ms > 0.0);
        validate(
            schema!("execution_receipt"),
            "stdio synthesis receipt",
            receipt,
        );
    }
}
