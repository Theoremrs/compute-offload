use super::*;

fn problem(scale: i64, offset: i64) -> SynthesisProblem {
    SynthesisProblem {
        specification: Affine { scale, offset },
        lower: -10,
        upper: 10,
        grammar: [Term::Input, Term::Increment, Term::Zero].into(),
        source_revision: [3; 32],
    }
}

#[test]
fn grammar_and_universal_validation_are_separate() {
    let task = problem(1, 1);
    assert_eq!(
        accept_candidate(&task, Term::Decrement, 2),
        Err(SynthesisError::OutsideGrammar)
    );
    assert_eq!(
        accept_candidate(&task, Term::Zero, 2),
        Err(SynthesisError::Counterexample { input: -10 })
    );
    assert_eq!(
        accept_candidate(&task, Term::Increment, 1),
        Err(SynthesisError::ValidationBudget)
    );
    assert_eq!(accept_candidate(&task, Term::Increment, 2), Ok(()));
    // x + 1 agrees with the constant on the first input but not the second.
    let disagreement = SynthesisProblem {
        lower: 0,
        upper: 1,
        ..problem(0, 1)
    };
    assert_eq!(
        accept_candidate(&disagreement, Term::Increment, 2),
        Err(SynthesisError::Counterexample { input: 1 })
    );
    let singleton = SynthesisProblem {
        upper: 0,
        ..disagreement
    };
    assert_eq!(accept_candidate(&singleton, Term::Increment, 1), Ok(()));
}

#[test]
fn admitted_terms_and_signed_numerals_have_exact_semantics() {
    for (term, expected) in Term::ALL.into_iter().zip([2, -2, 3, 1, 0, 1]) {
        assert_eq!(term.affine().at(2), expected);
        let reply = format!("((define-fun f ((x Int)) Int {}))", term.syntax());
        assert_eq!(decode(&reply), Ok(SolverReply::Candidate(term)));
    }
    assert_eq!(numeral(0), "0");
    assert_eq!(numeral(1), "1");
    assert_eq!(numeral(i64::MIN), "(- 9223372036854775808)");
}

#[test]
fn response_requires_the_expected_function_and_complete_output() {
    let candidate = "((define-fun f ((x Int)) Int (+ x 1)))";
    assert_eq!(
        decode(candidate),
        Ok(SolverReply::Candidate(Term::Increment))
    );
    for invalid in [
        "((define-fun fx ((x Int)) Int (+ x 1)))",
        "((define-fun f ((x Int)) Int (+ x 1))) infeasible",
        "infeasible (error \"late failure\")",
        "((define-fun f ((x Int)) Int (+ x 1))",
        "((define-fun f ((x Int)) Int ))",
        "((define-fun f ((x Int)) Int )())",
        "((define-fun f ((x Int)) Int x y))",
        "((define-fun f ((x Int)) Int (+ x 1) (+ x 1)))",
        "((define-fun f ((x Int)) Int ()))",
    ] {
        assert_eq!(decode(invalid), Err(SynthesisError::Protocol));
    }
    assert_eq!(
        decode("((define-fun f ((x Int)) Int (+ x 2)))"),
        Err(SynthesisError::OutsideGrammar)
    );
    assert_eq!(decode("fail"), Ok(SolverReply::Unknown));
    assert_eq!(decode("infeasible"), Ok(SolverReply::NoSolution));
    let longest = format!("{:4096}", "infeasible");
    assert_eq!(decode(&longest), Ok(SolverReply::NoSolution));
    assert_eq!(decode(&(longest + " ")), Err(SynthesisError::Protocol));
}

#[test]
fn diagnostics_distinguish_admission_transport_and_reuse() {
    for (error, message) in [
        (SynthesisError::InvalidProblem, "interval and grammar"),
        (SynthesisError::InvalidSearchBudget, "search budget"),
        (SynthesisError::ValidationBudget, "validation checks"),
        (
            SynthesisError::OutsideGrammar,
            "outside the admitted grammar",
        ),
        (SynthesisError::Counterexample { input: -2 }, "x = -2"),
        (SynthesisError::Protocol, "unexpected cvc5 response"),
        (
            SynthesisError::Transport(TransportError::Exit(Some(8))),
            "status 8",
        ),
    ] {
        assert!(error.to_string().contains(message));
    }
    for (error, message) in [
        (
            ArtifactError::NoValidatedArtifact,
            "only a validated solution",
        ),
        (ArtifactError::Stale, "problem or deployment changed"),
        (
            ArtifactError::OutsideAssumptions,
            "outside the validated interval",
        ),
    ] {
        assert!(error.to_string().contains(message));
    }
}

#[cfg(unix)]
#[test]
fn transport_timeout_unknown_and_exit_are_distinct() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("solver");
    let task = problem(1, 1);
    let mut allowance = limits();
    allowance.search_timeout = Duration::from_millis(100);
    let connect = |body: &str| {
        fs::write(
            &binary,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'This is cvc5 version test'; exit; fi\n\
                 while read -r unused; do :; done\n{body}\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        Cvc5Synthesis::connect(binary.clone(), [7; 32]).unwrap()
    };
    let unknown = connect("echo fail");
    assert_eq!(
        unknown.synthesize(&task, limits()).map(|run| run.outcome),
        Ok(SynthesisOutcome::Unknown)
    );
    assert_eq!(
        unknown
            .synthesize(
                &task,
                SynthesisLimits {
                    search_timeout: MAX_SEARCH,
                    ..limits()
                }
            )
            .map(|run| run.outcome),
        Ok(SynthesisOutcome::Unknown)
    );
    for budget in [Duration::ZERO, MAX_SEARCH + Duration::from_millis(1)] {
        assert_eq!(
            unknown.synthesize(
                &task,
                SynthesisLimits {
                    search_timeout: budget,
                    ..limits()
                }
            ),
            Err(SynthesisError::InvalidSearchBudget)
        );
    }
    for invalid in [
        SynthesisProblem {
            lower: task.upper + 1,
            ..task.clone()
        },
        SynthesisProblem {
            grammar: BTreeSet::new(),
            ..task.clone()
        },
    ] {
        assert_eq!(
            unknown.synthesize(&invalid, limits()),
            Err(SynthesisError::InvalidProblem)
        );
    }
    assert_eq!(
        connect("echo infeasible; exit 8").synthesize(&task, limits()),
        Err(SynthesisError::Transport(TransportError::Exit(Some(8))))
    );
    assert_eq!(
        connect("echo infeasible; while :; do :; done")
            .synthesize(&task, allowance)
            .map(|run| run.outcome),
        Ok(SynthesisOutcome::Timeout)
    );
    assert_eq!(
        connect("echo '((define-fun f ((x Int)) Int ( - x 1 )))'").synthesize(&task, limits()),
        Err(SynthesisError::OutsideGrammar)
    );

    fs::write(&binary, "#!/bin/sh\nexec 0<&-\nexit 9\n").unwrap();
    assert_eq!(
        WorkerCommand::new(binary).run_text(&"x".repeat(128 * 1024), limits().search_timeout),
        Err(TransportError::Exit(Some(9)))
    );
}

#[test]
#[ignore = "requires a host-installed cvc5 CLI; set OFFLOAD_TEST_CVC5 to its absolute path"]
fn real_cvc5_search_is_scoped_and_reuse_requires_current_identity() {
    let binary = std::env::var_os("OFFLOAD_TEST_CVC5").expect("absolute cvc5 path");
    let solver = Cvc5Synthesis::connect(binary.clone().into(), [7; 32]).unwrap();
    let task = problem(1, 1);
    let artifact = solver.synthesize(&task, limits()).unwrap();
    assert_eq!(
        artifact.outcome(),
        &SynthesisOutcome::Solution(Term::Increment)
    );
    assert_eq!(artifact.validator(), Some(VALIDATOR));
    assert_eq!(artifact.backend_version, solver.version());
    assert_eq!(solver.reuse(&task, &artifact, 10), Ok(11));
    assert_eq!(
        solver.reuse(&task, &artifact, 11),
        Err(ArtifactError::OutsideAssumptions)
    );

    let no_solution = problem(2, 0);
    let infeasible = solver.synthesize(&no_solution, limits()).unwrap();
    assert_eq!(infeasible.outcome(), &SynthesisOutcome::NoSolution);
    assert_eq!(infeasible.problem_id(), no_solution.identity());
    assert_eq!(infeasible.validator(), None);
    assert_eq!(infeasible.backend_identity(), artifact.backend_identity());
    assert_eq!(
        solver.reuse(&no_solution, &infeasible, 3),
        Err(ArtifactError::NoValidatedArtifact)
    );
    for changed in [
        no_solution,
        SynthesisProblem {
            upper: 9,
            ..task.clone()
        },
        SynthesisProblem {
            source_revision: [4; 32],
            ..task.clone()
        },
        SynthesisProblem {
            grammar: [Term::Increment].into(),
            ..task.clone()
        },
    ] {
        assert_eq!(
            solver.reuse(&changed, &artifact, 3),
            Err(ArtifactError::Stale)
        );
    }
    let replacement = Cvc5Synthesis::connect(binary.into(), [8; 32]).unwrap();
    assert_eq!(
        replacement.reuse(&task, &artifact, 3),
        Err(ArtifactError::Stale)
    );

    let wide = SynthesisProblem {
        lower: i64::MIN,
        upper: i64::MAX,
        ..task
    };
    let artifact = solver.synthesize(&wide, limits()).unwrap();
    assert_eq!(
        solver.reuse(&wide, &artifact, i64::MAX),
        Ok(i128::from(i64::MAX) + 1)
    );
    let singleton = SynthesisProblem {
        lower: 0,
        upper: 0,
        ..wide
    };
    let run = solver.synthesize(&singleton, limits()).unwrap();
    assert_eq!(solver.reuse(&singleton, &run, 0), Ok(1));
}

fn limits() -> SynthesisLimits {
    SynthesisLimits {
        search_timeout: Duration::from_secs(5),
        validation_checks: 2,
    }
}

/// A native process fixture that answers `--version` and emits `reply` for a
/// search, touching `searched` only when a search actually runs. Like cvc5 it
/// reads its script to EOF first, so a refusal is attributed to the reply and
/// exit status rather than to a closed pipe. Re-admission must never invoke it:
/// the marker is the evidence.
#[cfg(unix)]
struct Deployment {
    directory: tempfile::TempDir,
}

#[cfg(unix)]
impl Deployment {
    fn new(reply: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("searched");
        let binary = directory.path().join("cvc5");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'This is cvc5 version test'; exit; fi\n\nwhile read -r unused; do :; done\ntouch {}\n{reply}\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { directory }
    }

    fn connect(&self, deployment: [u8; 32]) -> Cvc5Synthesis {
        let path = self.directory.path().join("cvc5");
        // A concurrent fork can briefly retain a writable descriptor to a
        // just-created fixture script. Retry only that fixture-specific spawn
        // race, not another transport error or a solver response.
        for _ in 0..10 {
            match Cvc5Synthesis::connect(path.clone(), deployment) {
                Err(SynthesisError::Transport(TransportError::Spawn(message)))
                    if cfg!(target_os = "linux") && message.contains("os error 26") =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => return result.unwrap(),
            }
        }
        Cvc5Synthesis::connect(path, deployment).unwrap()
    }

    fn searched(&self) -> bool {
        self.directory.path().join("searched").exists()
    }

    fn forget_search(&self) {
        let _ = std::fs::remove_file(self.directory.path().join("searched"));
    }
}

/// One real report from a fixture deployment, plus its saved bytes.
#[cfg(unix)]
fn saved(task: &SynthesisProblem) -> (Deployment, Cvc5Synthesis, Vec<u8>) {
    let deployment = Deployment::new("echo '((define-fun f ((x Int)) Int (+ x 1)))'");
    let solver = deployment.connect([7; 32]);
    let run = solver.synthesize(task, limits()).unwrap();
    assert_eq!(run.outcome(), &SynthesisOutcome::Solution(Term::Increment));
    let bytes = serde_json::to_vec(&run).unwrap();
    (deployment, solver, bytes)
}

#[cfg(unix)]
#[test]
fn a_saved_solution_reloads_by_revalidation_alone_and_never_searches() {
    let task = problem(1, 1);
    let (deployment, solver, bytes) = saved(&task);
    assert!(deployment.searched(), "the live path did run a search");

    deployment.forget_search();
    assert_eq!(solver.readmit(&task, &bytes, 10), Ok(11));
    assert_eq!(solver.readmit(&task, &bytes, -10), Ok(-9));
    assert!(
        !deployment.searched(),
        "re-admission reuses the data-only term semantics, not a solver"
    );

    // The proved interval is the artifact's whole scope.
    assert_eq!(
        solver.readmit(&task, &bytes, 11),
        Err(ReadmitError::OutsideAssumptions)
    );
    assert_eq!(
        solver.readmit(&task, &bytes, -11),
        Err(ReadmitError::OutsideAssumptions)
    );
    assert!(!deployment.searched());

    // Machine extrema stay exact: evaluation is over mathematical integers.
    let wide = SynthesisProblem {
        lower: i64::MIN,
        upper: i64::MAX,
        ..task.clone()
    };
    let (_, solver, wide_bytes) = saved(&wide);
    assert_eq!(
        solver.readmit(&wide, &wide_bytes, i64::MIN),
        Ok(i128::from(i64::MIN) + 1)
    );
    assert_eq!(
        solver.readmit(&wide, &wide_bytes, i64::MAX),
        Ok(i128::from(i64::MAX) + 1)
    );
    assert_eq!(
        solver.readmit(&task, &wide_bytes, 0),
        Err(ReadmitError::Stale),
        "a wider proof is not an artifact for a narrower obligation"
    );

    // A singleton interval reloads on its one proved comparison.
    let point = SynthesisProblem {
        lower: 0,
        upper: 0,
        ..task.clone()
    };
    let (_, solver, bytes) = saved(&point);
    assert_eq!(solver.readmit(&point, &bytes, 0), Ok(1));
}

#[cfg(unix)]
#[test]
fn every_changed_pin_refuses_a_saved_solution_without_searching() {
    let task = problem(1, 1);
    let (deployment, solver, bytes) = saved(&task);
    deployment.forget_search();

    // A replaced cvc5 build: the problem is untouched, the deployment is not.
    let replaced = deployment.connect([8; 32]);
    assert_eq!(
        replaced.readmit(&task, &bytes, 3),
        Err(ReadmitError::Stale),
        "a report is bound to the deployment that produced it"
    );

    for changed in [
        // A different interpretation of the same wire problem.
        SynthesisProblem {
            source_revision: [4; 32],
            ..task.clone()
        },
        // A narrower grammar the stored term still belongs to.
        SynthesisProblem {
            grammar: [Term::Input, Term::Increment].into(),
            ..task.clone()
        },
        // A different specification.
        problem(2, 0),
        // A shifted obligation, one endpoint at a time.
        SynthesisProblem {
            lower: -9,
            ..task.clone()
        },
        SynthesisProblem {
            upper: 9,
            ..task.clone()
        },
    ] {
        assert_eq!(
            solver.readmit(&changed, &bytes, 3),
            Err(ReadmitError::Stale),
            "refusing to answer a different obligation: {changed:?}"
        );
    }
    assert!(
        !deployment.searched(),
        "refusal is identity, not a re-search"
    );
}

#[cfg(unix)]
#[test]
fn a_hash_that_proves_itself_does_not_prove_the_obligation() {
    let task = problem(1, 1);
    let (deployment, solver, bytes) = saved(&task);
    deployment.forget_search();

    // A wider interval the stored term genuinely solves, so this report is
    // self-consistent: its problem, its identity and its term all agree.
    let wider = SynthesisProblem {
        lower: 0,
        upper: 20,
        ..task.clone()
    };
    assert_ne!(wider.identity(), task.identity());
    let mut forged: Value = serde_json::from_slice(&bytes).unwrap();
    forged["problem"] = serde_json::to_value(&wider).unwrap();
    forged["problem_id"] = json!(wider.identity());
    let forged = serde_json::to_vec(&forged).unwrap();

    assert_eq!(
        solver.readmit(&task, &forged, 3),
        Err(ReadmitError::Stale),
        "self-consistent bytes are still not this obligation"
    );
    // The same bytes are a real artifact for the obligation they describe: the
    // proof is the re-run validation, and identity only scopes it.
    assert_eq!(solver.readmit(&wider, &forged, 5), Ok(6));

    // A matching header and true endpoints cannot admit an invalid problem.
    let mut inverted = wider.clone();
    std::mem::swap(&mut inverted.lower, &mut inverted.upper);
    let mut invalid: Value = serde_json::from_slice(&bytes).unwrap();
    invalid["problem"] = serde_json::to_value(&inverted).unwrap();
    invalid["problem_id"] = json!(inverted.identity());
    assert_eq!(
        solver.readmit(&inverted, &serde_json::to_vec(&invalid).unwrap(), 3),
        Err(ReadmitError::FalseSolution(SynthesisError::InvalidProblem))
    );

    // A correct problem with a rewritten identity is refused too.
    let mut mismatched: Value = serde_json::from_slice(&bytes).unwrap();
    mismatched["problem_id"] = json!(wider.identity());
    assert_eq!(
        solver.readmit(&task, &serde_json::to_vec(&mismatched).unwrap(), 3),
        Err(ReadmitError::Stale)
    );
    assert!(!deployment.searched());
}

#[cfg(unix)]
#[test]
fn a_stored_claim_the_validator_refutes_is_a_false_solution_not_an_artifact() {
    let task = problem(1, 1);
    let (deployment, solver, bytes) = saved(&task);
    deployment.forget_search();

    // `zero` is inside the admitted grammar and satisfies nothing here, so only
    // the independent end-point validation can catch the tampering.
    let mut in_grammar: Value = serde_json::from_slice(&bytes).unwrap();
    in_grammar["outcome"]["term"] = json!("zero");
    assert!(task.grammar.contains(&Term::Zero));
    assert_eq!(
        solver.readmit(&task, &serde_json::to_vec(&in_grammar).unwrap(), 3),
        Err(ReadmitError::FalseSolution(
            SynthesisError::Counterexample { input: -10 }
        )),
        "a believed term is a claim, not a proof"
    );

    // `negate` is an admitted variant of the enum but outside this obligation.
    let mut excluded: Value = serde_json::from_slice(&bytes).unwrap();
    excluded["outcome"]["term"] = json!("negate");
    assert_eq!(
        solver.readmit(&task, &serde_json::to_vec(&excluded).unwrap(), 3),
        Err(ReadmitError::FalseSolution(SynthesisError::OutsideGrammar))
    );

    // Identity and validator are intact in both, so the refusal names the gate.
    assert!(!deployment.searched());
}

#[cfg(unix)]
#[test]
fn a_report_that_bears_no_validated_solution_is_never_an_artifact() {
    let task = problem(1, 1);
    let (deployment, solver, bytes) = saved(&task);
    deployment.forget_search();

    for outcome in [
        json!({"status": "no_solution"}),
        json!({"status": "unknown"}),
        json!({"status": "timeout"}),
    ] {
        let mut report: Value = serde_json::from_slice(&bytes).unwrap();
        report["outcome"] = outcome.clone();
        assert_eq!(
            solver.readmit(&task, &serde_json::to_vec(&report).unwrap(), 3),
            Err(ReadmitError::NoValidatedArtifact),
            "{outcome} cannot become a reusable artifact"
        );
    }

    // A solution that does not name the validator that proved it is unsigned.
    let mut unsigned: Value = serde_json::from_slice(&bytes).unwrap();
    unsigned["validator"] = json!(null);
    assert_eq!(
        solver.readmit(&task, &serde_json::to_vec(&unsigned).unwrap(), 3),
        Err(ReadmitError::NoValidatedArtifact)
    );
    let mut foreign: Value = serde_json::from_slice(&bytes).unwrap();
    foreign["validator"] = json!("examples_only_v0");
    assert_eq!(
        solver.readmit(&task, &serde_json::to_vec(&foreign).unwrap(), 3),
        Err(ReadmitError::NoValidatedArtifact)
    );
    assert!(!deployment.searched());
}

#[cfg(unix)]
#[test]
fn bytes_that_are_not_one_bounded_report_are_refused_before_any_claim() {
    let task = problem(1, 1);
    let (deployment, solver, bytes) = saved(&task);
    deployment.forget_search();

    let mut oversized = bytes.clone();
    oversized.resize(super::MAX_REPORT_BYTES + 1, b' ');
    let mut unknown_field: Value = serde_json::from_slice(&bytes).unwrap();
    unknown_field["imports"] = json!(["os"]);
    let mut extra_text = bytes.clone();
    extra_text.extend_from_slice(b"garbage");

    for candidate in [
        Vec::new(),
        oversized,
        bytes[..bytes.len() / 2].to_vec(),
        vec![0xff, 0xfe, 0xfd],
        json!(["not", "a", "report"]).to_string().into_bytes(),
        b"{}".to_vec(),
        serde_json::to_vec(&unknown_field).unwrap(),
        extra_text,
    ] {
        assert_eq!(
            solver.readmit(&task, &candidate, 3),
            Err(ReadmitError::Malformed),
            "a {}-byte payload must not read as a report",
            candidate.len()
        );
    }

    // A constructor outside the admitted grammar cannot even be named.
    let mut foreign: Value = serde_json::from_slice(&bytes).unwrap();
    foreign["outcome"]["term"] = json!("multiply");
    assert_eq!(
        solver.readmit(&task, &serde_json::to_vec(&foreign).unwrap(), 3),
        Err(ReadmitError::Malformed)
    );
    // Effect-bearing or code-shaped fields are not part of the saved shape.
    for field in ["effect", "code", "script", "binary"] {
        let mut polluted: Value = serde_json::from_slice(&bytes).unwrap();
        polluted[field] = json!("x");
        assert_eq!(
            solver.readmit(&task, &serde_json::to_vec(&polluted).unwrap(), 3),
            Err(ReadmitError::Malformed),
            "{field} is outside the saved report shape"
        );
    }
    assert!(!deployment.searched());
}

#[test]
fn readmit_diagnosis_keeps_staleness_falsity_and_scope_apart() {
    for (error, message) in [
        (
            ReadmitError::Malformed,
            "not one bounded report in the admitted shape",
        ),
        (ReadmitError::NoValidatedArtifact, "no validated solution"),
        (ReadmitError::Stale, "obligation or deployment"),
        (
            ReadmitError::FalseSolution(SynthesisError::Counterexample { input: 4 }),
            "proved false",
        ),
        (ReadmitError::OutsideAssumptions, "outside"),
    ] {
        assert!(
            error.to_string().contains(message),
            "{error:?} should say {message}: {error}"
        );
    }
    let nested = ReadmitError::FalseSolution(SynthesisError::OutsideGrammar);
    assert_eq!(
        serde_json::to_value(&nested).unwrap(),
        json!({"code": "false_solution", "detail": {"code": "outside_grammar"}})
    );
}

#[test]
fn the_saved_wire_shape_round_trips_the_existing_types() {
    // The report's own enums stay the single wire rule: every outcome shape the
    // serializer emits must read back into the same typed value.
    for outcome in [
        SynthesisOutcome::Solution(Term::Decrement),
        SynthesisOutcome::NoSolution,
        SynthesisOutcome::Unknown,
        SynthesisOutcome::Timeout,
    ] {
        let text = serde_json::to_string(&outcome).unwrap();
        let restored: SynthesisOutcome = serde_json::from_str(&text).unwrap();
        assert_eq!(restored, outcome, "{text}");
    }
    let task = problem(1, 1);
    let text = serde_json::to_string(&task).unwrap();
    let restored: SynthesisProblem = serde_json::from_str(&text).unwrap();
    assert_eq!(restored, task);
    assert_eq!(restored.identity(), task.identity());
    assert!(
        serde_json::from_str::<SynthesisProblem>(&format!("{text}{{}}")).is_err(),
        "trailing bytes are not a report"
    );
    assert!(serde_json::from_str::<SynthesisProblem>(
        &text.replace("\"lower\"", "\"lower_bound\"")
    )
    .is_err());
}

#[test]
fn capability_errors_name_the_unattested_part_of_the_deployment() {
    assert_eq!(
        CapabilityError::RelativeBinary.to_string(),
        "the cvc5 executable must be an absolute path the host trusts"
    );
    assert_eq!(
        CapabilityError::UnsetDeploymentRevision.to_string(),
        "the cvc5 deployment revision must be a real digest of the installed build"
    );
    assert_eq!(
        CapabilityError::UnsetSourceRevision.to_string(),
        "the source revision must be a real digest of the interpretation problems name"
    );
    let connect = CapabilityError::Connect(SynthesisError::Protocol);
    assert_eq!(
        connect.to_string(),
        format!("cvc5 deployment: {}", SynthesisError::Protocol)
    );
    assert!(std::error::Error::source(&connect).is_none());
}

/// The executor over a fixture deployment that must never be searched.
#[cfg(unix)]
fn admitting_executor() -> (Deployment, SynthesisExecutor) {
    let deployment = Deployment::new("echo infeasible");
    let executor = SynthesisExecutor {
        connection: deployment.connect([7; 32]),
        source_revision: [3; 32],
    };
    (deployment, executor)
}

#[cfg(unix)]
fn admission(
    executor: &SynthesisExecutor,
    change: impl FnOnce(&mut Value),
) -> Result<(Duration, i64, i64), String> {
    let mut request = json!({
        "profile": PROFILE,
        "specification": {"scale": "1", "offset": "1"},
        "lower": "-10",
        "upper": "10",
        "grammar": ["input", "increment"]
    });
    change(&mut request);
    executor.admit(&request).map(|admitted| {
        (
            admitted.search_timeout,
            admitted.problem.lower,
            admitted.problem.upper,
        )
    })
}

#[cfg(unix)]
#[test]
fn admission_names_the_field_or_value_it_refuses() {
    let (deployment, executor) = admitting_executor();
    let rejected = |text: &str| canonical_integer(text).unwrap_err();
    assert_eq!(admission(&executor, |_| {}), Ok((MAX_SEARCH, -10, 10)));
    for (field, text, message) in [
        (
            "scale",
            "01",
            format!("specification.scale: {}", rejected("01")),
        ),
        (
            "offset",
            "x",
            format!("specification.offset: {}", rejected("x")),
        ),
    ] {
        assert_eq!(
            admission(&executor, |request| request["specification"][field] =
                json!(text)),
            Err(message)
        );
    }
    assert_eq!(
        admission(&executor, |request| request["lower"] = json!("-0")),
        Err(format!("lower: {}", rejected("-0")))
    );
    assert_eq!(
        admission(&executor, |request| request["upper"] = json!("+1")),
        Err(format!("upper: {}", rejected("+1")))
    );
    assert_eq!(
        admission(&executor, |request| {
            request["lower"] = json!("5");
            request["upper"] = json!("4");
        }),
        Err("the interval 5..=4 is empty".to_string())
    );
    assert_eq!(
        admission(&executor, |request| {
            request["lower"] = json!("4");
            request["upper"] = json!("4");
        }),
        Ok((MAX_SEARCH, 4, 4))
    );
    assert_eq!(
        admission(&executor, |request| request["grammar"] = json!([])),
        Err("the grammar must admit at least one term".to_string())
    );
    for milliseconds in [0, MAX_SEARCH_MS + 1] {
        assert_eq!(
            admission(&executor, |request| request["search_timeout_ms"] =
                json!(milliseconds)),
            Err(format!(
                "search_timeout_ms must be in 1..={MAX_SEARCH_MS}, got {milliseconds}"
            ))
        );
    }
    for milliseconds in [1, MAX_SEARCH_MS] {
        assert_eq!(
            admission(&executor, |request| request["search_timeout_ms"] =
                json!(milliseconds)),
            Ok((Duration::from_millis(milliseconds), -10, 10))
        );
    }
    assert!(admission(&executor, |request| request["profile"] = json!("other")).is_err());
    assert!(!deployment.searched());
}

#[cfg(unix)]
#[test]
fn reuse_runs_only_a_validated_solution_for_the_same_problem_and_deployment() {
    let task = problem(1, 1);
    let (_deployment, solver, _bytes) = saved(&task);
    let run = solver.synthesize(&task, limits()).unwrap();
    assert_eq!(solver.reuse(&task, &run, 3), Ok(4));
    assert_eq!(solver.reuse(&task, &run, -10), Ok(-9));
    assert_eq!(
        solver.reuse(&task, &run, 11),
        Err(ArtifactError::OutsideAssumptions)
    );
    assert_eq!(
        solver.reuse(&problem(1, 2), &run, 3),
        Err(ArtifactError::Stale),
        "another problem"
    );
    let elsewhere = Deployment::new("echo infeasible");
    assert_eq!(
        elsewhere.connect([8; 32]).reuse(&task, &run, 3),
        Err(ArtifactError::Stale),
        "another deployment"
    );
    let infeasible = elsewhere.connect([7; 32]);
    let refuted = infeasible.synthesize(&task, limits()).unwrap();
    assert_eq!(refuted.outcome(), &SynthesisOutcome::NoSolution);
    assert_eq!(
        infeasible.reuse(&task, &refuted, 3),
        Err(ArtifactError::NoValidatedArtifact)
    );
}
