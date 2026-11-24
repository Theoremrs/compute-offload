//! CO-CAP-04 narrow-report tests.
//!
//! No assertion depends on what the machine has installed. The SMT arm is driven
//! only by the registry the test hands in — empty, or holding an `SmtExecutor`
//! built from a config that launches nothing — and every bound the report reuses
//! is compared against the *public* owner constant, which pins reuse rather than
//! restating a private number. The report's private restatements are asserted to
//! be absent, not copied.

use compute_offload::capabilities::{report, CapabilityReport, Status};
#[cfg(feature = "cp")]
use compute_offload::executors::cp;
use compute_offload::executors::{
    smt::SmtBackendConfig, temporal, ExecutionContext, ExecutionReceipt, ExecutorRegistry,
    OperationExecutor, SmtExecutor,
};
use compute_offload::{Operation, OperationKind};

/// A report over a registry with no arms wired: the baseline that proves the
/// report never infers an executable from the ambient environment.
fn quiet() -> CapabilityReport {
    report(&ExecutorRegistry::new())
}

/// A registry holding only an SMT arm, constructed from a host-owned config.
/// `for_binary` classifies a name into a config; it starts no process.
fn with_smt() -> ExecutorRegistry {
    let mut registry = ExecutorRegistry::new();
    let temporary = tempfile::tempdir().unwrap();
    registry.register(Box::new(SmtExecutor::new(SmtBackendConfig::for_binary(
        temporary.path().join("z3"),
        5_000,
        0,
    ))));
    registry
}

fn built_in(status: &Status) -> (&'static [(&'static str, u64)], Option<&'static str>) {
    match status {
        Status::BuiltIn { limits, backend } => (limits, *backend),
        other => panic!("{other:?} is not a built-in profile"),
    }
}

#[test]
fn the_report_exposes_its_bounded_profiles() {
    let report = quiet();
    assert_eq!(report.smt_check.operation, OperationKind::ConstraintCheck);
    assert_eq!(
        report.unary_synthesis.operation,
        OperationKind::UnarySynthesis
    );
    assert_eq!(
        report.constraint_optimize.operation,
        OperationKind::ConstraintOptimize
    );
    assert_eq!(
        report.temporal_schedule.operation,
        OperationKind::ConstraintOptimize,
        "temporal is a profile reached through the same operation kind"
    );
    assert_eq!(
        report.equality_rewrite.operation,
        OperationKind::EqualityRewrite
    );
    // A pure function of its inputs: the same registry yields the same report.
    assert_eq!(report, quiet());
}

#[test]
fn a_registration_is_not_evidence_that_the_host_binary_works() {
    // Empty registry: the ambient presence or absence of a solver cannot change
    // this, because the report reads the registry rather than discovering one.
    assert_eq!(quiet().smt_check.status, Status::Unobserved);
    assert_eq!(quiet().unary_synthesis.status, Status::Unobserved);

    // A registration with an unprobed path is not a qualified backend.
    let mut registry = with_smt();
    let wired = report(&registry);
    assert_eq!(wired.smt_check.status, Status::Registered);
    assert_eq!(wired.unary_synthesis.status, Status::Unobserved);
    assert!(wired.smt_check.uncovered.contains("theories"));

    struct HostArm;
    impl OperationExecutor for HostArm {
        fn supports(&self, kind: &OperationKind) -> bool {
            *kind == OperationKind::UnarySynthesis
        }

        fn execute(&self, _: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
            panic!("capability reporting does not execute the registered arm");
        }
    }
    registry.register(Box::new(HostArm));
    assert_eq!(report(&registry).unary_synthesis.status, Status::Registered);
}

/// With `cp` built in, the arm is qualified and its bounds are the owner's
/// public consts, reused verbatim rather than copied.
#[cfg(feature = "cp")]
#[test]
fn the_cp_arm_reuses_its_owners_public_bounds() {
    let arm = quiet().constraint_optimize;
    let (limits, backend) = built_in(&arm.status);
    assert_eq!(
        limits,
        &[
            ("integer_scale_factor", cp::INTEGER_SCALE_FACTOR),
            ("default_time_limit_ms", cp::DEFAULT_CP_TIME_LIMIT_MS),
        ]
    );
    assert_eq!(backend, None, "the solver version stays with the receipt");
    assert!(arm.uncovered.contains("templates"));
}

/// Without `cp`, the arm names the missing feature instead of approximating a
/// bound or quietly disappearing from the report.
#[cfg(not(feature = "cp"))]
#[test]
fn the_cp_arm_reports_the_missing_feature_not_an_approximation() {
    let arm = quiet().constraint_optimize;
    assert_eq!(arm.status, Status::Unavailable { feature: "cp" });
    assert!(arm.uncovered.contains("templates"));
}

#[test]
fn the_temporal_profile_reuses_the_adapters_public_bounds_and_revision() {
    let temporal_report = quiet().temporal_schedule;
    if temporal::ARIES_AVAILABLE {
        let (limits, backend) = built_in(&temporal_report.status);
        assert_eq!(backend, Some(temporal::ARIES_REVISION));
        let expected = [
            ("time_limit_ms", temporal::LIMITS.time_limit_ms),
            ("max_integer", temporal::LIMITS.max_integer),
            ("max_tasks", temporal::LIMITS.max_tasks as u64),
            ("max_agents", temporal::LIMITS.max_agents as u64),
            ("max_resources", temporal::LIMITS.max_resources as u64),
            (
                "max_windows_per_agent",
                temporal::LIMITS.max_windows_per_agent as u64,
            ),
            ("max_model_terms", temporal::LIMITS.max_model_terms as u64),
        ];
        assert_eq!(
            limits,
            &expected[..],
            "the bounds are the adapter's, not restated"
        );
    } else {
        assert_eq!(
            temporal_report.status,
            Status::Unavailable { feature: "aries" },
            "a build without Aries reports the missing feature, not an approximation"
        );
    }
    assert_eq!(temporal::ARIES_AVAILABLE, cfg!(feature = "aries"));
    assert!(temporal_report.uncovered.contains("bounds"));
}

#[test]
fn equality_is_built_in_but_its_private_profile_bounds_are_not_claimed() {
    let equality = quiet().equality_rewrite;
    let (limits, backend) = built_in(&equality.status);
    assert!(
        limits.is_empty(),
        "the rule-pack name and node/iteration bounds are private to the adapter; \
         the report says so in `uncovered` rather than copying them"
    );
    assert_eq!(
        backend, None,
        "the engine revision is private to the adapter"
    );
    assert!(equality.uncovered.contains("rule pack"));
}

#[test]
fn no_capability_claims_whole_contract_coverage() {
    let report = quiet();
    for (name, uncovered) in [
        ("smt.check", report.smt_check.uncovered),
        ("sygus.unary_integer", report.unary_synthesis.uncovered),
        ("constraint.optimize", report.constraint_optimize.uncovered),
        ("constraint.temporal", report.temporal_schedule.uncovered),
        ("equality.rewrite", report.equality_rewrite.uncovered),
    ] {
        assert!(
            !uncovered.is_empty(),
            "{name} must state what it does not cover, so its presence is not read \
             as arbitrary-theory support"
        );
    }
}

/// Every shipped optimization template bounds its own objective, so neither
/// pinned backend can produce an unbounded outcome. The profile says so at the
/// discovery surface rather than leaving a caller to infer it from the absence
/// of a status word, and the receipt vocabulary carries no variant that could
/// be fabricated (CO-NUM-02).
#[test]
fn both_solver_profiles_state_that_no_unbounded_outcome_is_producible() {
    let report = quiet();
    for (name, uncovered) in [
        ("constraint.optimize", report.constraint_optimize.uncovered),
        ("constraint.temporal", report.temporal_schedule.uncovered),
    ] {
        assert!(
            uncovered.contains("unbounded"),
            "{name} must bound the unbounded outcome its templates cannot produce"
        );
    }
}
