//! On-demand activation for the ProbLog conjunction profile: what a refused
//! request costs, what the declared allowance bounds, and what a call leaves
//! behind (CO-STAT-04, CO-PERF-03).
//!
//! The profile ships with no runtime, no pool and no resident worker. Every
//! `Backend::assess` activates one supervised direct child and reaps it, so an
//! installed adapter costs nothing until a request is admitted, and a completed
//! or overdue request retains nothing afterwards. These tests hold the host API
//! to that description, in the two halves it can be checked in.
//!
//! The interpreter-free half pins the admission boundary. It binds the backend to
//! a deployment that cannot start - an existing, non-executable regular file,
//! which is legal because `Backend::pinned` attests absolute paths and lets the
//! worker own the version pin - so a request that reaches the spawn point is
//! diagnosed as `backend_unavailable` while every refusal raised before it
//! carries a different code. Reading those two apart is what shows a refused
//! declaration set never asks for a worker. The same discrimination shows the
//! ceiling declaration set, `MAX_SOURCES` shared-latent sources over
//! `MAX_ASSERTIONS` assertions, is jointly admissible and fits the model-byte and
//! control-frame ceilings the host applies before spawning: the profile's counts
//! and its transport bound are satisfiable together, so the ceiling is reachable
//! rather than nominal.
//!
//! The other half needs a real backend, so it is opt-in like the rest of this
//! deployment's process evidence:
//!
//! ```sh
//! UV_PROJECT_ENVIRONMENT=/absolute/path/problog-env \
//!   uv sync --locked --project workers/problog
//! OFFLOAD_PROBLOG_PYTHON=/absolute/path/problog-env/bin/python \
//!   cargo test --locked --no-default-features --test problog_activation \
//!   -- --ignored --test-threads=1
//! ```
//!
//! It shows the allowance is spent from before the process exists, so it bounds
//! the whole operation rather than the compile, and that neither an overdue nor a
//! completed activation leaves this process a live direct child. Reading live
//! children is a `procfs` observation, so that half is `#[cfg(unix)]`.

use std::path::PathBuf;
use std::time::Duration;

use compute_offload::conjunction::{
    Assertion, Backend, Dependency, Problem, MAX_ASSERTIONS, MAX_SOURCES,
};
use compute_offload::contracts::SourceId;

const DATA: [u8; 32] = [3u8; 32];
/// Well above the whole-operation cost measured for the ceiling model on the
/// deployment this profile is qualified against (~0.11 s, see
/// docs/plans/w12-statistics/RECORD.md), so a pass is not a timing accident.
const ALLOWANCE: Duration = Duration::from_secs(10);
/// One over the profile's 30 s whole-operation ceiling. The ceiling itself is
/// private to `src/conjunction.rs`; this is the shape of a request that asks for
/// more than the profile declares.
const OVER_CEILING: Duration = Duration::from_secs(31);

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

/// The widest declaration set the profile admits: `MAX_SOURCES` sources that each
/// declare one shared latent over two propositions, which is exactly
/// `MAX_ASSERTIONS` assertions.
fn ceiling() -> Problem {
    let sources: Vec<SourceId> = (0..MAX_SOURCES)
        .map(|index| id(&format!("s{index:02}")))
        .collect();
    Problem {
        sources: sources
            .iter()
            .map(|source| (source.clone(), Dependency::SharedLatent))
            .collect(),
        assertions: sources
            .iter()
            .flat_map(|source| {
                ["p0", "p1"].map(|proposition| assertion(source.as_str(), proposition, 0.9))
            })
            .collect(),
        independent_across_sources: true,
        data_revision: DATA,
    }
}

/// A binding whose executable cannot start, kept together with the file that
/// makes it so: `Backend::pinned` requires an existing absolute path, and every
/// dispatch against it fails at the spawn rather than at admission.
struct Unstartable {
    backend: Backend,
    _file: tempfile::NamedTempFile,
}

fn unstartable() -> Unstartable {
    let file = tempfile::NamedTempFile::new().expect("a path the host can name");
    let path = file.path().to_path_buf();
    let backend =
        Backend::pinned(path.clone(), path, DATA).expect("an existing absolute path binds");
    Unstartable {
        backend,
        _file: file,
    }
}

/// Admission and framing are pre-dispatch, so a declaration set the profile will
/// not compile never becomes a process, and the declared ceilings are jointly
/// reachable.
#[test]
fn a_refused_declaration_set_never_asks_for_a_worker() {
    let deployment = unstartable();
    let problem = ceiling();
    assert_eq!(problem.sources.len(), MAX_SOURCES);
    assert_eq!(problem.assertions.len(), MAX_ASSERTIONS);

    // The ceiling model passes every check that runs before a process exists,
    // including the profile's model-byte ceiling and the transport's control-frame
    // bound, so the only thing left to fail is this deployment's missing ability to
    // start. That is a deployment diagnosis, not an admission refusal.
    assert_eq!(
        deployment
            .backend
            .assess(&problem, Duration::from_secs(1))
            .unwrap_err()
            .code(),
        "backend_unavailable"
    );

    // Each refusal below carries a different code, so each stopped before that
    // spawn point: no worker was asked for, and no allowance was spent on it.
    let mut over_assertions = problem.clone();
    over_assertions.assertions.push(assertion("s00", "p2", 0.9));
    let mut over_sources = problem.clone();
    over_sources
        .sources
        .push((id("s32"), Dependency::SharedLatent));
    let mut undeclared = problem.clone();
    undeclared
        .sources
        .retain(|(source, _)| source.as_str() != "s00");
    let mut unset = problem.clone();
    unset.data_revision = [0u8; 32];
    let mut correlated = problem.clone();
    correlated.independent_across_sources = false;

    for (subject, allowance, expected) in [
        (
            &over_assertions,
            Duration::from_secs(1),
            "invalid_declaration_set",
        ),
        (
            &over_sources,
            Duration::from_secs(1),
            "invalid_declaration_set",
        ),
        (
            &undeclared,
            Duration::from_secs(1),
            "invalid_declaration_set",
        ),
        (&unset, Duration::from_secs(1), "invalid_declaration_set"),
        (&correlated, Duration::from_secs(1), "unsupported_semantics"),
        (&problem, Duration::ZERO, "invalid_declaration_set"),
        (&problem, OVER_CEILING, "invalid_declaration_set"),
    ] {
        assert_eq!(
            deployment
                .backend
                .assess(subject, allowance)
                .unwrap_err()
                .code(),
            expected,
            "{subject:?} with a {} ms allowance",
            allowance.as_millis()
        );
    }
}

/// This process's live direct children, from Linux `procfs` or else `pgrep -P`.
/// `None` is not a failure: where neither answers, the retention claim rests on
/// the supervision rule in `src/child.rs` rather than on an observation, so the
/// test reports rather than invents a result.
#[cfg(unix)]
fn direct_children() -> Option<Vec<i32>> {
    procfs_children().or_else(pgrep_children)
}

/// Linux lists a process's live direct children per thread.
#[cfg(unix)]
fn procfs_children() -> Option<Vec<i32>> {
    let threads = std::fs::read_dir("/proc/self/task").ok()?;
    let mut children = Vec::new();
    let mut observed = false;
    for thread in threads {
        let listed = match std::fs::read_to_string(thread.ok()?.path().join("children")) {
            Ok(listed) => listed,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        observed = true;
        children.extend(
            listed
                .split_whitespace()
                .map(|pid| pid.parse::<i32>().expect("a pid")),
        );
    }
    children.sort_unstable();
    children.dedup();
    observed.then_some(children)
}

/// Hosts without `procfs` (macOS) answer through `pgrep -P`, which never lists
/// its own process. It exits 1 when nothing matched and above 1 on error.
#[cfg(unix)]
fn pgrep_children() -> Option<Vec<i32>> {
    let output = std::process::Command::new("pgrep")
        .arg("-P")
        .arg(std::process::id().to_string())
        .output()
        .ok()?;
    if !matches!(output.status.code(), Some(0 | 1)) {
        return None;
    }
    let mut children: Vec<i32> = String::from_utf8(output.stdout)
        .ok()?
        .split_whitespace()
        .map(|pid| pid.parse().expect("pgrep prints decimal pids"))
        .collect();
    children.sort_unstable();
    Some(children)
}

#[cfg(unix)]
fn no_worker_retained(what: &str) {
    if let Some(children) = direct_children() {
        assert!(
            children.is_empty(),
            "{what} left this process a live direct child: {children:?}"
        );
    } else {
        eprintln!("{what}: neither procfs nor pgrep answered, so retention is not observed");
    }
}

/// One call activates the pinned backend and finishes with nothing held: the
/// allowance covers the interpreter's own start, and neither an overdue nor a
/// completed activation keeps a worker.
#[cfg(unix)]
#[test]
#[ignore = "requires OFFLOAD_PROBLOG_PYTHON in the separately locked environment"]
fn activation_is_per_call_and_retains_nothing() {
    let interpreter = std::env::var_os("OFFLOAD_PROBLOG_PYTHON")
        .expect("set OFFLOAD_PROBLOG_PYTHON to the locked environment's interpreter");
    let adapter = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("workers")
        .join("problog")
        .join("worker.py");
    let backend = Backend::pinned(PathBuf::from(interpreter), adapter, DATA)
        .expect("the pinned deployment binds");
    let problem = ceiling();

    // This allowance cannot cover a full, cold worker invocation. The refusal
    // stays a lifecycle diagnosis and says nothing about the model.
    let late = backend
        .assess(&problem, Duration::from_millis(1))
        .unwrap_err();
    assert_eq!(late.code(), "indeterminate", "{late}");
    assert!(late.to_string().contains("allowance"), "{late}");
    no_worker_retained("an overdue activation");

    // The same deployment serves the ceiling model twice. Equal assessments
    // establish deterministic results; procfs checks for retained processes.
    let first = backend
        .assess(&problem, ALLOWANCE)
        .expect("the ceiling model compiles");
    no_worker_retained("a completed activation");
    let second = backend
        .assess(&problem, ALLOWANCE)
        .expect("the next call starts again");
    assert_eq!(first, second, "two activations of one model are one record");
    no_worker_retained("the second activation");
}
