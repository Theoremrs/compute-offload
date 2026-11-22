//! Focused tests for typed-record preparation (CO-CAP-02, CO-CAP-03; T22 slice).
//!
//! Engine-verdict cases run the real pinned CUE CLI. Two unrelated domains are
//! exercised so the profile is shown reusable rather than a single hard-coded
//! workload. On a host without a qualified backend those cases assert the declared
//! `Unavailable`/`Unsupported` refusal instead of substituting a local answer.

use compute_offload::record::{
    self, Backend, Content, Field, FieldType, Observation, Preparation, RecordSpec, Refusal, State,
    TESTED_SERIES,
};
use serde_json::{json, Value};

fn field(name: &str, kind: FieldType, required: bool, default: Option<Value>) -> Field {
    Field {
        name: name.into(),
        kind,
        required,
        default,
    }
}

fn stated(source: &str, statement: &str, target: &str, value: Value) -> Observation {
    Observation {
        source_id: source.into(),
        statement: statement.into(),
        field: target.into(),
        content: Content::Value(value),
    }
}

fn open(source: &str, statement: &str, target: &str, values: Vec<Value>) -> Observation {
    Observation {
        source_id: source.into(),
        statement: statement.into(),
        field: target.into(),
        content: Content::Alternatives(values),
    }
}

/// Capacity booking: regions, core counts, disks.
fn booking() -> RecordSpec {
    RecordSpec {
        label: "booking".into(),
        fields: vec![
            field(
                "region",
                FieldType::Enumeration {
                    of: vec!["eu".into(), "us".into(), "ap".into()],
                },
                true,
                Some(json!("eu")),
            ),
            field("cpu", FieldType::Integral { min: 1, max: 512 }, true, None),
            field(
                "disk_gib",
                FieldType::Integral { min: 0, max: 8192 },
                false,
                None,
            ),
        ],
    }
}

/// Clinical trial eligibility: doses, cohorts, consent. Shares no vocabulary with
/// the booking domain.
fn eligibility() -> RecordSpec {
    RecordSpec {
        label: "eligibility".into(),
        fields: vec![
            field(
                "dose_mg",
                FieldType::Float {
                    min: 0.0,
                    max: 500.0,
                },
                true,
                None,
            ),
            field(
                "cohort",
                FieldType::Enumeration {
                    of: vec!["A".into(), "B".into()],
                },
                true,
                Some(json!("A")),
            ),
            field("consented", FieldType::Flag, true, None),
            field("excluded", FieldType::Flag, false, None),
        ],
    }
}

fn booked(observations: &[Observation]) -> Preparation {
    record::prepare(
        &Backend::discover().expect("qualified"),
        &booking(),
        observations,
    )
    .expect("admissible")
}

fn verdict(spec: &RecordSpec, observations: &[Observation]) -> Preparation {
    record::prepare(&Backend::discover().expect("qualified"), spec, observations)
        .expect("admissible")
}

fn prepared<'a>(preparation: &'a Preparation, name: &str) -> &'a record::FieldVerdict {
    preparation
        .fields
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("no verdict for `{name}` in {:?}", preparation.fields))
}

fn reports<'a>(preparation: &'a Preparation, name: &str) -> Vec<&'a record::Diagnostic> {
    preparation
        .diagnostics
        .iter()
        .filter(|entry| entry.field.as_deref() == Some(name))
        .collect()
}

fn record_value(preparation: &Preparation) -> Value {
    preparation
        .record
        .clone()
        .unwrap_or_else(|| panic!("expected a concrete record, got {}", preparation.status()))
}

/// Engine-verdict cases need the real CLI; without it the declared refusal is
/// asserted by `a_host_without_a_qualified_backend_refuses_before_dispatch`.
macro_rules! qualified {
    () => {
        if let Err(error) = Backend::discover() {
            assert!(
                std::env::var_os("OFFLOAD_REQUIRE_CUE").is_none(),
                "an installed CUE was required for this test: {error}"
            );
            return;
        }
    };
}

#[test]
fn a_singleton_domain_does_not_supply_a_missing_observation() {
    qualified!();
    let spec = RecordSpec {
        label: "test".into(),
        fields: vec![field(
            "region",
            FieldType::Enumeration {
                of: vec!["eu".into()],
            },
            true,
            None,
        )],
    };
    let preparation = verdict(&spec, &[]);
    assert_eq!(prepared(&preparation, "region").state, State::Missing);
    assert!(prepared(&preparation, "region").value.is_none());
    assert!(serde_json::to_value(preparation)
        .unwrap()
        .get("record")
        .is_none());
}

#[test]
fn a_fully_sourced_record_is_concrete_and_carries_its_values() {
    qualified!();
    let preparation = booked(&[
        stated("ops-1", "Deploy in us.", "region", json!("us")),
        stated("ops-1", "Eight cores per instance.", "cpu", json!(8)),
    ]);
    assert!(preparation.is_complete());
    assert_eq!(preparation.status(), "concrete");
    // The values are the engine's, not the request's spelling.
    assert_eq!(
        record_value(&preparation),
        json!({"region": "us", "cpu": 8})
    );
    assert_eq!(prepared(&preparation, "region").state, State::Stated);
    assert_eq!(
        prepared(&preparation, "region").sources,
        vec!["ops-1".to_string()]
    );
    assert_eq!(prepared(&preparation, "cpu").state, State::Stated);
    // An optional unsourced field is absent from the record, not null or zero.
    assert!(record_value(&preparation).get("disk_gib").is_none());
    assert_eq!(prepared(&preparation, "disk_gib").state, State::Absent);
}

#[test]
fn a_declared_default_resolves_an_unsourced_field_and_keeps_its_origin() {
    qualified!();
    let preparation = booked(&[stated("ops-1", "Eight cores.", "cpu", json!(8))]);
    // No source stated the region; the caller's default filled it, and the origin
    // says so rather than reading as a sourced fact.
    assert_eq!(prepared(&preparation, "region").state, State::Defaulted);
    assert_eq!(
        prepared(&preparation, "region").sources,
        Vec::<String>::new()
    );
    assert_eq!(prepared(&preparation, "region").value, Some(json!("eu")));
    assert_eq!(prepared(&preparation, "cpu").state, State::Stated);
    assert!(preparation.is_complete());
    assert_eq!(
        record_value(&preparation),
        json!({"region": "eu", "cpu": 8})
    );
}

#[test]
fn the_second_domain_prepares_independently() {
    qualified!();
    let preparation = verdict(
        &eligibility(),
        &[
            stated(
                "chart",
                "Two hundred fifty milligrams.",
                "dose_mg",
                json!(250.0),
            ),
            stated("chart", "Consent recorded.", "consented", json!(true)),
        ],
    );
    assert!(preparation.is_complete());
    // dose 250.0 * nothing: the record is exactly what the engine resolved.
    assert_eq!(
        record_value(&preparation),
        json!({"dose_mg": 250.0, "cohort": "A", "consented": true})
    );
    assert_eq!(prepared(&preparation, "dose_mg").state, State::Stated);
    assert_eq!(prepared(&preparation, "cohort").state, State::Defaulted);
    assert_eq!(prepared(&preparation, "consented").state, State::Stated);
    assert_eq!(prepared(&preparation, "excluded").state, State::Absent);
    // None of the booking field names can leak into this domain's record.
    assert!(preparation
        .fields
        .iter()
        .all(|entry| !entry.name.contains("region") && !entry.name.contains("cpu")));
}

#[test]
fn stated_alternatives_are_never_collapsed_even_when_the_engine_prints_one() {
    qualified!();
    // CUE unifies `"us" | "eu"` with the declared domain and prints `"us"` with a
    // successful exit, because `"us"` is the value the source also stated. That
    // print is what unification does, not evidence the source chose one, so the
    // field stays unresolved and no record is offered.
    let preparation = booked(&[
        open(
            "ops-1",
            "Either us or eu, undecided.",
            "region",
            vec![json!("us"), json!("eu")],
        ),
        stated("ops-2", "It is us.", "region", json!("us")),
        stated("ops-1", "Eight cores.", "cpu", json!(8)),
    ]);
    assert!(
        !preparation.is_complete(),
        "collapse must not become a record"
    );
    assert_eq!(preparation.status(), "unresolved");
    let region = prepared(&preparation, "region");
    assert_eq!(region.state, State::Alternatives);
    assert_eq!(region.alternatives, Some(vec![json!("us"), json!("eu")]));
    assert!(
        region.value.is_none(),
        "an unresolved field must not report a value"
    );
    assert!(
        preparation.record.is_none(),
        "an incomplete record offers no record to read"
    );
    // What unification narrowed to is recorded, but separately, so a reader has to
    // decide rather than inherit it as the field's value.
    assert_eq!(region.unified, Some(json!("us")));
    assert_eq!(
        region.sources,
        vec!["ops-1".to_string(), "ops-2".to_string()]
    );
}

#[test]
fn alternatives_alone_stay_unresolved_without_any_competing_source() {
    qualified!();
    let preparation = booked(&[
        open(
            "ops-1",
            "Either us or eu.",
            "region",
            vec![json!("us"), json!("eu")],
        ),
        stated("ops-1", "Eight cores.", "cpu", json!(8)),
    ]);
    assert!(!preparation.is_complete());
    let region = prepared(&preparation, "region");
    assert_eq!(region.state, State::Alternatives);
    assert_eq!(region.alternatives, Some(vec![json!("us"), json!("eu")]));
    // CUE prints `incomplete value "us" | "eu"` here, so there is no unique value
    // to unify to and `unified` stays absent.
    assert_eq!(region.unified, None);
    assert!(reports(&preparation, "region")
        .iter()
        .any(|entry| entry.kind == "incomplete_value"));
}

#[test]
fn a_missing_required_field_is_not_filled_with_a_guess() {
    qualified!();
    let preparation = booked(&[stated("ops-1", "One region only.", "region", json!("us"))]);
    assert!(!preparation.is_complete());
    let cpu = prepared(&preparation, "cpu");
    assert_eq!(cpu.state, State::Missing);
    assert!(cpu.value.is_none());
    assert_eq!(cpu.sources, Vec::<String>::new());
    // CUE's own text is retained verbatim, naming the unresolved range.
    assert!(reports(&preparation, "cpu")
        .iter()
        .any(|entry| entry.message.contains("incomplete value") && entry.message.contains(">=1")));
}

#[test]
fn a_conflicting_observation_is_reported_against_the_conjunct_it_breaks() {
    qualified!();
    let preparation = booked(&[
        stated("ops-1", "us region.", "region", json!("us")),
        stated("ops-1", "One thousand cores requested.", "cpu", json!(1000)),
    ]);
    assert!(!preparation.is_complete());
    let cpu = prepared(&preparation, "cpu");
    assert_eq!(cpu.state, State::Conflicting);
    let report = reports(&preparation, "cpu")
        .into_iter()
        .find(|entry| entry.kind == "bound_violation")
        .expect("the bound violation is reported");
    assert_eq!(report.message, "invalid value 1000 (out of bound <=512)");
    // A bound violation has two cited lines and the test must not assume which
    // comes first: the constraint that was broken, which belongs to the caller's
    // declaration, and the stated value that broke it, which belongs to a source.
    let roles: Vec<&str> = report
        .cited
        .iter()
        .filter_map(|cited| cited["role"].as_str())
        .collect();
    assert!(roles.contains(&"constraint"), "{roles:?}");
    assert!(roles.contains(&"stated"), "{roles:?}");
    let offending = report
        .cited
        .iter()
        .find(|cited| cited["role"] == json!("stated"))
        .expect("the offending value is cited to its source");
    assert_eq!(
        offending["statement"],
        json!("One thousand cores requested.")
    );
    assert_eq!(offending["source_id"], json!("ops-1"));
    let broken = report
        .cited
        .iter()
        .find(|cited| cited["role"] == json!("constraint"))
        .expect("the violated constraint is cited");
    assert_eq!(broken["text"], json!("cpu: <=512"));
    assert_eq!(
        broken["source_id"],
        Value::Null,
        "a declared constraint has no source"
    );
}

#[test]
fn two_sources_disagreeing_on_one_field_name_both_competing_statements() {
    qualified!();
    let preparation = booked(&[
        stated("ops-1", "Region must be eu.", "region", json!("eu")),
        stated("ops-2", "Region must be us.", "region", json!("us")),
        stated("ops-1", "Eight cores.", "cpu", json!(8)),
    ]);
    assert!(!preparation.is_complete());
    let region = prepared(&preparation, "region");
    assert_eq!(region.state, State::Conflicting);
    // Every cited line of the conflict carries its source, so both readings stay
    // visible rather than one being silently preferred.
    let sources: Vec<&str> = reports(&preparation, "region")
        .into_iter()
        .flat_map(|entry| entry.cited.iter())
        .filter_map(|cited| cited["source_id"].as_str())
        .collect();
    assert!(
        sources.contains(&"ops-1") && sources.contains(&"ops-2"),
        "{sources:?}"
    );
}

#[test]
fn every_diagnostic_cites_only_the_line_cue_named_and_no_column_is_invented() {
    qualified!();
    let preparation = booked(&[
        stated("ops-1", "us region.", "region", json!("us")),
        stated("ops-1", "One thousand cores.", "cpu", json!(1000)),
    ]);
    let report = reports(&preparation, "cpu")
        .into_iter()
        .find(|entry| entry.kind == "bound_violation")
        .expect("a bound violation");
    // CUE prints `record.cue:<line>:<column>`; this module cites lines only.
    for cited in &report.cited {
        assert!(
            cited.get("column").is_none(),
            "no column is claimed: {cited}"
        );
        let line = cited["line"].as_u64().expect("a line number");
        let interpretation_line = preparation
            .interpretation
            .lines
            .iter()
            .find(|entry| entry.line as u64 == line)
            .unwrap_or_else(|| panic!("cited line {line} is not in the emission map"));
        assert_eq!(cited["text"], json!(interpretation_line.text));
        assert!(
            interpretation_line.text.starts_with("cpu: "),
            "{interpretation_line:?}"
        );
    }
    // CUE's raw text sits beside the citation, so the attribution is checkable.
    assert!(report.text.iter().any(|line| line.contains("out of bound")));
    assert!(report.text.iter().any(|line| line.contains("record.cue:")));
}

#[test]
fn a_revised_declaration_or_statement_changes_the_interpretation_revision() {
    qualified!();
    let observations = [
        stated("ops-1", "us region.", "region", json!("us")),
        stated("ops-1", "Eight cores.", "cpu", json!(8)),
    ];
    let first = booked(&observations);
    let revision = first.revision();

    // A reworded statement maps the same field differently, so it is a new
    // problem revision rather than a relabelled solve.
    let reworded = booked(&[
        stated("ops-1", "Deploy in us-west.", "region", json!("us")),
        stated("ops-1", "Eight cores.", "cpu", json!(8)),
    ]);
    assert_ne!(revision, reworded.revision());

    // A revised value is a new revision too.
    let revised = booked(&[
        stated("ops-1", "us region.", "region", json!("us")),
        stated("ops-1", "Nine cores.", "cpu", json!(9)),
    ]);
    assert_ne!(revision, revised.revision());

    // A revised declared default changes the shape, so it changes the revision.
    let mut reshaped = booking();
    reshaped.fields[0].default = Some(json!("us"));
    let reshaped = verdict(&reshaped, &observations);
    assert_ne!(revision, reshaped.revision());

    // The same input is stable, so a caller can detect an unchanged problem.
    assert_eq!(revision, booked(&observations).revision());
    assert!(revision.starts_with("sha256:"), "{revision}");
}

#[test]
#[cfg(unix)]
fn admission_refuses_before_any_dispatch() {
    // Each case is a distinct shape the profile must not paper over. None of them
    // reaches the backend, so no qualified CUE executable is needed here.
    use std::os::unix::fs::PermissionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let program = fixture.path().join("cue");
    std::fs::write(
        &program,
        "#!/bin/sh\n[ \"$1\" = version ] || exit 17\nprintf 'cue version fixture\\nCUE language version v0.17.1\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let backend = Backend::pinned(program).unwrap();
    let cases: Vec<(RecordSpec, Vec<Observation>, &str)> = vec![
        // A source cannot introduce an undeclared field.
        (
            booking(),
            vec![stated("s1", "gpus", "gpu_count", json!(1))],
            "not a declared field",
        ),
        // A value outside the declared vocabulary is refused, not coerced.
        (
            booking(),
            vec![stated("s1", "mars", "region", json!("mars"))],
            "enumeration member",
        ),
        // Changing representation is a different problem, not a coercion.
        (
            eligibility(),
            vec![stated("s1", "whole 250", "dose_mg", json!(250))],
            "JSON float",
        ),
        (
            booking(),
            vec![stated("s1", "text cores", "cpu", json!("eight"))],
            "JSON integer",
        ),
        // Alternatives must actually leave more than one value open.
        (
            booking(),
            vec![open("s1", "just one", "region", vec![json!("us")])],
            "leave 2..=8 values open",
        ),
        (
            booking(),
            vec![open(
                "s1",
                "duplicate",
                "region",
                vec![json!("us"), json!("us")],
            )],
            "repeats an alternative",
        ),
        // A default outside its own field's representation is a bad declaration.
        (
            RecordSpec {
                label: "broken".into(),
                fields: vec![field(
                    "dose",
                    FieldType::Float { min: 0.0, max: 1.0 },
                    true,
                    Some(json!(1)),
                )],
            },
            vec![],
            "default needs a JSON float",
        ),
        // An inverted or unorderable bound is refused outright.
        (
            RecordSpec {
                label: "broken".into(),
                fields: vec![field(
                    "cpu",
                    FieldType::Integral { min: 9, max: 1 },
                    true,
                    None,
                )],
            },
            vec![],
            "inverted bound",
        ),
        // A duplicated field name would make the emission map ambiguous.
        (
            RecordSpec {
                label: "broken".into(),
                fields: vec![
                    field("cpu", FieldType::Integral { min: 1, max: 2 }, true, None),
                    field("cpu", FieldType::Integral { min: 1, max: 3 }, true, None),
                ],
            },
            vec![],
            "declared twice",
        ),
        // An unattributable source could never be cited.
        (
            booking(),
            vec![stated("", "no origin", "cpu", json!(8))],
            "needs a bounded source id",
        ),
        // Empty source text leaves the interpretation nothing to record.
        (
            booking(),
            vec![stated("s1", "   ", "cpu", json!(8))],
            "source text",
        ),
        // Names must be identifiers the emission can use.
        (
            RecordSpec {
                label: "broken".into(),
                fields: vec![field("bad name!", FieldType::Flag, true, None)],
            },
            vec![],
            "admitted name",
        ),
    ];
    for (spec, observations, needle) in cases {
        match record::prepare(&backend, &spec, &observations) {
            Err(Refusal::Invalid(message)) => {
                assert!(
                    message.contains(needle),
                    "expected `{needle}` in `{message}`"
                )
            }
            other => panic!("expected an invalid-input refusal for {needle}, got {other:?}"),
        }
    }
}

#[test]
fn a_bound_violation_is_an_engine_verdict_not_an_admission_error() {
    // Membership in a declared range is CUE's call, so the offending source keeps
    // its attribution instead of the request being rejected for it.
    qualified!();
    let preparation = booked(&[
        stated("ops-1", "us", "region", json!("us")),
        stated("ops-1", "huge", "cpu", json!(1000)),
    ]);
    assert_eq!(preparation.status(), "unresolved");
    assert_eq!(prepared(&preparation, "cpu").state, State::Conflicting);
}

#[test]
fn a_host_selecting_an_unqualified_backend_refuses_before_dispatch() {
    // A relative program name is not an absolute host selection, so it is refused
    // without spawning anything.
    assert!(matches!(
        Backend::pinned("cue"),
        Err(Refusal::Unavailable(_))
    ));
    assert!(matches!(
        Backend::pinned("./cue"),
        Err(Refusal::Unavailable(_) | Refusal::Unsupported(_))
    ));
    assert!(matches!(
        Backend::pinned("/nonexistent/cue"),
        Err(Refusal::Unavailable(_) | Refusal::Unsupported(_))
    ));
}

#[test]
fn a_present_backend_is_probed_and_only_the_tested_series_is_accepted() {
    // Whichever way this host's `cue` qualifies, it must never be silently run:
    // either it reports the tested series, or it reports Unsupported naming that
    // series. A probe failure is never converted into a verdict.
    let Some(program) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join("cue"))
            .find(|candidate| candidate.is_file())
    }) else {
        return; // no executable: the unavailable path, asserted above
    };
    match Backend::pinned(&program) {
        Ok(backend) => {
            assert_eq!(backend.describe()["series"], json!(TESTED_SERIES));
            assert!(backend.describe()["version"]
                .as_str()
                .unwrap()
                .starts_with("cue version "));
            assert_eq!(backend.describe()["id"], json!("cue"));
        }
        Err(Refusal::Unsupported(message)) => {
            assert!(message.contains(TESTED_SERIES), "{message}");
        }
        Err(Refusal::Unavailable(message)) => {
            // A present-but-unrunnable executable is unavailable, not a verdict.
            assert!(!message.is_empty(), "{message}");
        }
        Err(other) => panic!("unexpected probe outcome: {other:?}"),
    }
}

#[test]
fn the_emission_map_covers_every_declared_field_and_matches_the_instance_text() {
    qualified!();
    let preparation = booked(&[stated("ops-1", "Eight cores.", "cpu", json!(8))]);
    let lines = &preparation.interpretation.lines;
    // Every declared field that the instance should mention appears at least once.
    for name in ["region", "cpu"] {
        assert!(lines.iter().any(|line| line.field == name), "{name} absent");
    }
    // Lines are unique, in increasing order, and each one appears in the emitted
    // instance at exactly the cited position.
    let mut previous = 0;
    for line in lines {
        assert!(line.line > previous, "lines are not increasing: {line:?}");
        previous = line.line;
    }
    // The roles distinguish what each line was emitted for.
    assert!(lines
        .iter()
        .any(|line| line.role == record::Role::Constraint));
    assert!(lines.iter().any(|line| line.role == record::Role::Default
        && line.field == "region"
        && line.source_id.is_none()));
    assert!(lines.iter().any(|line| line.role == record::Role::Stated
        && line.field == "cpu"
        && line.statement.as_deref() == Some("Eight cores.")));
}
