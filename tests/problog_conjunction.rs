//! The source-labelled conjunction profile against the real pinned deployment
//! (CO-STAT-01, CO-STAT-02; a T30 slice).
//!
//! Install the locked environment, then point the host at its interpreter:
//!
//! ```sh
//! UV_PROJECT_ENVIRONMENT=/absolute/path/problog-env \
//!   uv sync --locked --project workers/problog
//! OFFLOAD_PROBLOG_PYTHON=/absolute/path/problog-env/bin/python \
//!   cargo test --locked --no-default-features --test problog_conjunction -- --ignored
//! ```
//! The fixture cases are the profile's acceptance evidence: one source stating
//! 0.9 for two propositions gives P(both) = 0.9 under a shared latent and 0.81
//! under explicit per-assertion independence, and saying one proposition three
//! times moves neither. Cases no honest request can make the backend produce on
//! demand (a late reply, an off-pin install) use this repository's own worker
//! protocol rather than a substituted local answer.

use std::path::PathBuf;
use std::time::Duration;

use compute_offload::conjunction::{Assertion, Backend, Dependency, Problem, MAX_ASSERTIONS};
use compute_offload::contracts::SourceId;
use serde_json::{json, Value};

const DATA_REVISION: [u8; 32] = [2u8; 32];
const DEPLOYMENT: [u8; 32] = [1u8; 32];
/// Well above the ~0.2 s this deployment spends importing ProbLog on a warm
/// cache, so a pass here is not a timing accident.
const ALLOWANCE: Duration = Duration::from_secs(10);

fn adapter() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("workers")
        .join("problog")
        .join("worker.py")
}

fn backend() -> Backend {
    Backend::pinned(
        PathBuf::from(
            std::env::var_os("OFFLOAD_PROBLOG_PYTHON")
                .expect("set OFFLOAD_PROBLOG_PYTHON to the locked environment's interpreter"),
        ),
        adapter(),
        DEPLOYMENT,
    )
    .expect("the pinned deployment binds")
}

fn id(value: &str) -> SourceId {
    SourceId::new(value).unwrap()
}

fn assertion(source: &str, proposition: &str, prior: f64) -> Assertion {
    Assertion {
        source: id(source),
        proposition: id(proposition),
        prior,
    }
}

/// One source stating 0.9 for two propositions, under `dependency`.
fn fixture(dependency: Dependency) -> Problem {
    Problem {
        sources: vec![(id("s0"), dependency)],
        assertions: vec![assertion("s0", "p0", 0.9), assertion("s0", "p1", 0.9)],
        independent_across_sources: true,
        data_revision: DATA_REVISION,
    }
}

#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn one_shared_latent_keeps_one_source_at_one_confidence() {
    let assessment = backend()
        .assess(&fixture(Dependency::SharedLatent), ALLOWANCE)
        .expect("the pinned backend assesses the fixture");
    assert_eq!(assessment.probability(), 0.9);
    let report = assessment.report();
    assert_eq!(
        report["probability_bits"],
        json!(format!("{:016x}", 0.9f64.to_bits()))
    );
    assert_eq!(report["model"]["latents"], json!(1));
    assert_eq!(
        report["model"]["emitted_program"],
        json!("9e-1::c0.\np0 :- c0.\np1 :- c0.\nq :- p0,p1.\nquery(q).\n")
    );
    // What the number stands on, rather than a second wording of it.
    assert_eq!(report["backend"]["versions"]["problog"], json!("2.3.0"));
    assert_eq!(report["backend"]["versions"]["pysdd"], json!("1.0.7"));
    assert_eq!(
        report["assumptions"]["cross_source"],
        json!("declared_independent")
    );
    assert_eq!(
        report["assumptions"]["prior_status"],
        json!("host_declared_not_calibrated")
    );
    assert_eq!(report["limits"]["exact_certificate"], json!(false));
    assert_eq!(report["limits"]["interval_or_error_bound"], json!(false));
    assert_eq!(
        report["limits"]["numerical_error"],
        json!("present and unbounded")
    );
    assert_eq!(
        report["limits"]["monte_carlo_error"],
        json!("not applicable; the inference does not sample")
    );
    assert_eq!(
        report["data_revision"],
        json!(format!("sha256:{}", "02".repeat(32)))
    );
    assert_eq!(assessment.model_identity().len(), 71);
}

#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn explicit_independence_multiplies_and_repetition_adds_nothing() {
    let once = fixture(Dependency::IndependentPerUniqueAssertion);
    let mut thrice = once.clone();
    thrice.assertions.push(assertion("s0", "p0", 0.9));
    thrice.assertions.push(assertion("s0", "p0", 0.9));

    let backend = backend();
    let single = backend.assess(&once, ALLOWANCE).expect("one pass");
    let repeated = backend.assess(&thrice, ALLOWANCE).expect("the other pass");

    assert_eq!(single.probability(), 0.9 * 0.9);
    assert_eq!(single.report()["model"]["latents"], json!(2));
    // Said three times is still one observation: same latents, same number,
    // same model identity. Only the statement count, which is reporting, moves.
    assert_eq!(
        repeated.report()["probability_bits"],
        single.report()["probability_bits"]
    );
    assert_eq!(repeated.report()["model"]["latents"], json!(2));
    assert_eq!(
        repeated.model_identity(),
        single.model_identity(),
        "repetition does not change the model"
    );
    assert_eq!(repeated.report()["assertions"][0]["statements"], json!(3));
    assert_eq!(single.report()["assertions"][0]["statements"], json!(1));
    assert_eq!(
        repeated.report()["assumptions"]["duplication"],
        json!("one_assertion_per_source_and_proposition")
    );
}

#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn independence_across_sources_is_declared_not_inferred() {
    let backend = backend();
    let two_sources = Problem {
        sources: vec![
            (id("s0"), Dependency::SharedLatent),
            (id("s1"), Dependency::SharedLatent),
        ],
        assertions: vec![assertion("s0", "p0", 0.9), assertion("s1", "p1", 0.8)],
        independent_across_sources: true,
        data_revision: DATA_REVISION,
    };
    assert_eq!(
        backend
            .assess(&two_sources, ALLOWANCE)
            .unwrap()
            .probability(),
        0.9 * 0.8
    );

    // Correlated sources are refused, not approximated by that independence.
    let mut correlated = two_sources.clone();
    correlated.independent_across_sources = false;
    assert_eq!(
        backend.assess(&correlated, ALLOWANCE).unwrap_err().code(),
        "unsupported_semantics"
    );

    // A source that declared nothing is refused for the same reason, and one
    // key with two priors is refused rather than combined. Neither dispatches.
    let mut undeclared = two_sources.clone();
    undeclared
        .sources
        .retain(|(source, _)| source.as_str() != "s1");
    let error = backend.assess(&undeclared, ALLOWANCE).unwrap_err();
    assert_eq!(error.code(), "invalid_declaration_set");
    assert!(
        error
            .to_string()
            .contains("independence is never a default"),
        "{error}"
    );

    let mut conflicting = two_sources;
    conflicting.assertions.push(assertion("s0", "p0", 0.7));
    assert!(
        backend
            .assess(&conflicting, ALLOWANCE)
            .unwrap_err()
            .to_string()
            .contains("different priors"),
        "{}",
        backend.assess(&conflicting, ALLOWANCE).unwrap_err()
    );
}

#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn a_prior_the_backend_cannot_read_is_indeterminate_never_zero() {
    let problem = Problem {
        assertions: vec![assertion("s0", "p0", 1e-300)],
        ..fixture(Dependency::SharedLatent)
    };
    let error = backend().assess(&problem, ALLOWANCE).unwrap_err();
    assert_eq!(error.code(), "indeterminate", "{error}");
    assert!(error.to_string().contains("admitted priors"), "{error}");
}

#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn a_positive_conjunction_that_underflows_is_not_a_negative_result() {
    // 24 priors of 1e-15 flush to zero; 21 land in the subnormal range, where
    // the value has already lost significand bits. Both are underflow.
    for count in [24, 21] {
        let problem = Problem {
            assertions: (0..count)
                .map(|index| assertion("s0", &format!("p{index}"), 1e-15))
                .collect(),
            ..fixture(Dependency::IndependentPerUniqueAssertion)
        };
        let error = backend().assess(&problem, ALLOWANCE).unwrap_err();
        assert_eq!(error.code(), "indeterminate", "{count}: {error}");
        assert!(error.to_string().contains("underflow"), "{count}: {error}");
    }
}

#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn backend_failure_stays_typed() {
    let backend = backend();
    let problem = fixture(Dependency::SharedLatent);
    // A deadline says nothing about the model, and the same backend still
    // assesses once the allowance is real, so a late reply is a lifecycle
    // outcome rather than a poisoned connection.
    let late = backend
        .assess(&problem, Duration::from_millis(1))
        .unwrap_err();
    assert_eq!(late.code(), "indeterminate", "{late}");
    assert!(late.to_string().contains("allowance"), "{late}");
    assert_eq!(
        backend.assess(&problem, ALLOWANCE).unwrap().probability(),
        0.9
    );

    // An install outside the pin is a deployment diagnosis, never a probability
    // about the caller's claims. The stub stands in for a wrong-version
    // deployment, which no honest request produces inside the locked
    // environment.
    let stub = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        stub.path(),
        "import json, sys\n\
         frame = json.loads(sys.stdin.buffer.readline())\n\
         json.dump({'protocol': frame['protocol'], 'status': 'unavailable',\n\
                    'detail': 'problog 2.2.0 is installed, this adapter is qualified \
                               against 2.3.0'}, sys.stdout)\n\
         sys.stdout.write('\\n')\n",
    )
    .unwrap();
    let off_pin = Backend::pinned(
        PathBuf::from(std::env::var_os("OFFLOAD_PROBLOG_PYTHON").unwrap()),
        stub.path().to_path_buf(),
        DEPLOYMENT,
    )
    .unwrap()
    .assess(&problem, ALLOWANCE)
    .expect_err("an off-pin deployment must not produce a number");
    assert_eq!(off_pin.code(), "backend_unavailable", "{off_pin}");
    assert!(off_pin.to_string().contains("problog 2.2.0"), "{off_pin}");

    // A worker that wrote nothing reportable, and a declaration set past the
    // profile's ceiling, stay distinct from a result.
    std::fs::write(stub.path(), "import sys\nsys.stdin.buffer.read()\n").unwrap();
    assert_eq!(
        Backend::pinned(
            PathBuf::from(std::env::var_os("OFFLOAD_PROBLOG_PYTHON").unwrap()),
            stub.path().to_path_buf(),
            DEPLOYMENT,
        )
        .unwrap()
        .assess(&problem, ALLOWANCE)
        .unwrap_err()
        .code(),
        "indeterminate"
    );
    let wide = Problem {
        assertions: (0..=MAX_ASSERTIONS)
            .map(|index| assertion("s0", &format!("p{index}"), 0.9))
            .collect(),
        ..fixture(Dependency::IndependentPerUniqueAssertion)
    };
    assert_eq!(
        backend.assess(&wide, ALLOWANCE).unwrap_err().code(),
        "invalid_declaration_set"
    );
}

/// The report is one object a host can carry as a receipt: the number, the
/// declared assumptions, the limits, and the model that was compiled.
#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn the_report_is_one_scoped_record() {
    let problem = Problem {
        sources: vec![
            (id("weather.example"), Dependency::SharedLatent),
            (
                id("sensor.example"),
                Dependency::IndependentPerUniqueAssertion,
            ),
        ],
        assertions: vec![
            assertion("weather.example", "roof_is_wet", 0.9),
            assertion("weather.example", "street_is_flooded", 0.9),
            assertion("sensor.example", "pump_is_running", 0.75),
        ],
        independent_across_sources: true,
        data_revision: DATA_REVISION,
    };
    let assessment = backend().assess(&problem, ALLOWANCE).unwrap();
    let report: &Value = assessment.report();
    assert_eq!(
        report.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "adequacy",
            "assertions",
            "assumptions",
            "backend",
            "contract",
            "data_revision",
            "diagnostics",
            "limits",
            "model",
            "model_identity",
            "probability",
            "probability_bits",
            "profile",
        ]
    );
    // 0.75 for the independent source's one proposition, times 0.9 for the
    // shared source's two: the shared latent does not multiply itself twice.
    // Sources are laid out in canonical order, so `sensor.example` holds c0 and
    // `weather.example` the shared c1.
    assert_eq!(assessment.probability(), 0.75 * 0.9);
    assert_eq!(report["model"]["latents"], json!(2));
    // The compiled number is the product of the two latents, so each latent's
    // sensitivity is the other's prior. The sensitivity is stated; no
    // predictive check ran, and a finished compile does not pass the gate.
    assert_eq!(
        report["diagnostics"]["sensitivity"]["latents"],
        json!([
            {"latent": "c0", "prior": 0.75, "derivative": 0.9},
            {"latent": "c1", "prior": 0.9, "derivative": 0.75},
        ])
    );
    assert_eq!(
        report["diagnostics"]["predictive_check"]["state"],
        "unavailable"
    );
    assert_eq!(report["adequacy"]["state"], "not_established");
    assert_eq!(
        report["model"]["emitted_program"],
        json!(
            "7.5e-1::c0.\n9e-1::c1.\np0 :- c0.\np1 :- c1.\np2 :- c1.\nq :- p0,p1,p2.\nquery(q).\n"
        )
    );
    // No caller text reaches the model, which is what makes it internal syntax.
    let program = report["model"]["emitted_program"].as_str().unwrap();
    assert!(!program.contains("weather"), "{program}");
    assert!(!program.contains("roof"), "{program}");
    assert_eq!(
        report["assertions"][0]["proposition"],
        json!("pump_is_running")
    );
    assert_eq!(report["assertions"][0]["latent"], json!(0));
    assert_eq!(report["assertions"][1]["latent"], json!(1));
    assert_eq!(report["assertions"][2]["latent"], json!(1));
    assert_eq!(
        report["assertions"][2]["proposition"],
        json!("street_is_flooded")
    );
    // The same declarations on a second call reach the same identity, so it is
    // a property of the model and not of the run that produced it.
    assert_eq!(
        assessment.model_identity(),
        backend()
            .assess(&problem, ALLOWANCE)
            .unwrap()
            .model_identity()
    );
}
