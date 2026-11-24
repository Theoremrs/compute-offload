//! A narrow report of mathematical capability profiles. Built-in entries
//! describe linked code, not the contents of a custom registry. Host-backed
//! entries distinguish a registration from an observed working backend. This
//! is not a catalog of basic CPU arms, semantic workers, or custom capabilities.

#[cfg(feature = "cp")]
use crate::executors::cp;
use crate::executors::{temporal, ExecutorRegistry};
use crate::OperationKind;

/// Declared numeric bounds reused from the CP module, present only when that
/// feature built it in. An empty set elsewhere is not a restated zero bound — it
/// is the absence of a public number to carry.
#[cfg(feature = "cp")]
const CP_LIMITS: &[(&str, u64)] = &[
    ("integer_scale_factor", cp::INTEGER_SCALE_FACTOR),
    ("default_time_limit_ms", cp::DEFAULT_CP_TIME_LIMIT_MS),
];

/// The temporal adapter's own portable bounds, reused verbatim from
/// [`temporal::LIMITS`].
const TEMPORAL_LIMITS: &[(&str, u64)] = &[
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

/// What falls outside the SMT arm, stated so a caller refuses an out-of-scope
/// request before dispatch instead of treating an installed solver as a general
/// decision procedure.
const SMT_UNCOVERED: &str = "registry lookup does not verify an executable, solver theories, \
    or per-invocation limits. The shipped adapter only drives a bounded SMT-LIB2 dialogue.";

const SYNTHESIS_UNCOVERED: &str = "registry lookup does not verify the installed deployment \
    or that this is the shipped cvc5 profile. The shipped adapter only accepts \
    bounded unary integer obligations.";

const CP_UNCOVERED: &str = "constraints outside the typed pack/schedule/assign \
    templates; every shipped template bounds its own objective, so an unbounded \
    outcome is not producible here and is never reported; the linked solver's \
    version stays with the run receipt, so none is claimed here.";

const TEMPORAL_UNCOVERED: &str = "schedules outside the bounds in `limits`; the \
    required finite horizon bounds makespan, so an unbounded outcome is not \
    producible here and is never reported; a build without the `aries` feature \
    reports Unavailable rather than approximating them.";

const EQUALITY_UNCOVERED: &str = "rewrites outside the single installed rule pack — \
    the profile name and its node/iteration bounds stay with the adapter and are not \
    restated here; the adapter refuses anything outside and assures only same-engine \
    equality.";

/// The typed state of one capability in this build and on this host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Compiled into this build. Published limits and backend identity describe
    /// the built-in profile, not a custom registry or an individual dispatch.
    BuiltIn {
        limits: &'static [(&'static str, u64)],
        backend: Option<&'static str>,
    },
    /// An executor claims support for the kind; no backend probe was run.
    Registered,
    /// No matching registration was observed. The executable may still be
    /// present on the host.
    Unobserved,
    /// Built out of this binary by a Cargo feature the caller can name and act
    /// on.
    Unavailable { feature: &'static str },
}

/// One mathematical capability and how far this runtime qualifies it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capability {
    /// The public operation this speaks for. Requesting the capability is
    /// naming this kind, never a backend SDK object (CO-CAP-01).
    pub operation: OperationKind,
    pub status: Status,
    /// What this capability does not cover, so a caller sees the boundary rather
    /// than inferring whole-contract support from the presence of an entry.
    pub uncovered: &'static str,
}

/// The runtime-owned qualified subset, as one compact value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapabilityReport {
    /// `ConstraintCheck` through a host SMT-LIB2 binary.
    pub smt_check: Capability,
    /// `UnarySynthesis` through a host-admitted executor.
    pub unary_synthesis: Capability,
    /// `ConstraintOptimize` through the linked CP library.
    pub constraint_optimize: Capability,
    /// The temporal schedule profile, reached through `ConstraintOptimize`.
    pub temporal_schedule: Capability,
    /// `EqualityRewrite` through the linked equality engine.
    pub equality_rewrite: Capability,
}

/// Report the runtime-owned profiles without discovering or starting a backend.
/// Registry lookup invokes the registered executors' `supports` predicates.
pub fn report(registry: &ExecutorRegistry) -> CapabilityReport {
    CapabilityReport {
        smt_check: registration(registry, OperationKind::ConstraintCheck, SMT_UNCOVERED),
        unary_synthesis: registration(registry, OperationKind::UnarySynthesis, SYNTHESIS_UNCOVERED),
        constraint_optimize: Capability {
            operation: OperationKind::ConstraintOptimize,
            status: cp_status(),
            uncovered: CP_UNCOVERED,
        },
        temporal_schedule: Capability {
            operation: OperationKind::ConstraintOptimize,
            status: if temporal::ARIES_AVAILABLE {
                Status::BuiltIn {
                    limits: TEMPORAL_LIMITS,
                    backend: Some(temporal::ARIES_REVISION),
                }
            } else {
                Status::Unavailable { feature: "aries" }
            },
            uncovered: TEMPORAL_UNCOVERED,
        },
        equality_rewrite: Capability {
            operation: OperationKind::EqualityRewrite,
            // The equality engine is a mandatory dependency, always compiled in;
            // its private profile bounds are deliberately not carried.
            status: Status::BuiltIn {
                limits: &[],
                backend: None,
            },
            uncovered: EQUALITY_UNCOVERED,
        },
    }
}

fn registration(
    registry: &ExecutorRegistry,
    operation: OperationKind,
    uncovered: &'static str,
) -> Capability {
    let status = if registry.executor_for(&operation).is_some() {
        Status::Registered
    } else {
        Status::Unobserved
    };
    Capability {
        operation,
        status,
        uncovered,
    }
}

/// The CP arm is qualified when the `cp` feature linked its solver; the registry
/// cannot tell a disabled feature from a trimmed arm, so the feature decides.
#[cfg(feature = "cp")]
fn cp_status() -> Status {
    Status::BuiltIn {
        limits: CP_LIMITS,
        backend: None,
    }
}

#[cfg(not(feature = "cp"))]
fn cp_status() -> Status {
    Status::Unavailable { feature: "cp" }
}
