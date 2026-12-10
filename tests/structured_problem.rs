use compute_offload::contracts::RevisionId;
use compute_offload::graph::stable_hash;
use compute_offload::workers::structured_problem::{
    discover_profile, prepare_problem, FieldIssue, FieldState, PreparationError, ScalarValue,
    StructuredProblem,
};
use compute_offload::workers::{TransportError, WorkerCommand};
use serde_json::{json, Value};

fn problem(fields: Value) -> StructuredProblem {
    serde_json::from_value(json!({
        "version": 1, "id": "allocation", "objective": "Review the allocation inputs.",
        "fields": fields,
    }))
    .unwrap()
}

fn observed(value: Value) -> Value {
    json!({
        "value": value, "basis": "observed",
        "sources": [{
            "id": "register", "revision": "r1", "extraction": "e1",
            "locator": {"kind": "bytes", "start": 4, "end": 14}
        }]
    })
}

#[test]
fn preparation_error_messages_and_wire_codes_are_pinned() {
    let cases = [
        (
            PreparationError::UnsupportedVersion(2),
            "unsupported problem version 2",
            "unsupported_version",
        ),
        (
            PreparationError::InvalidInput {
                path: "fields".into(),
                reason: "expected 1 to 128 fields".into(),
            },
            "invalid problem at fields: expected 1 to 128 fields",
            "invalid_input",
        ),
        (
            PreparationError::Unavailable,
            "structured problem worker is unavailable",
            "unavailable",
        ),
        (
            PreparationError::IncompatibleManifest,
            "incompatible structured problem worker manifest",
            "incompatible_manifest",
        ),
        (
            PreparationError::InvalidWorkerResult,
            "structured problem worker returned an invalid result",
            "invalid_worker_result",
        ),
        (
            PreparationError::Transport(TransportError::InvalidCommand),
            "invalid worker executable or timeout",
            "transport",
        ),
    ];
    for (error, message, code) in cases {
        assert_eq!(error.to_string(), message);
        let serialized = serde_json::to_value(&error).unwrap();
        assert_eq!(serialized["code"], code);
        let roundtrip: PreparationError = serde_json::from_value(serialized).unwrap();
        assert_eq!(roundtrip, error);
    }
}

#[test]
fn rejects_invalid_interpretations_before_worker_launch() {
    let missing_binary = WorkerCommand::new("/missing-compute-offload-cue-worker");
    let mut request = problem(json!([{"id": "size", "kind": "integer"}]));
    request.version = 2;
    assert!(matches!(
        prepare_problem(&request, Some(&missing_binary)),
        Err(PreparationError::UnsupportedVersion(2))
    ));
    request.version = 1;
    assert!(matches!(
        prepare_problem(&request, None),
        Err(PreparationError::Unavailable)
    ));
    assert!(matches!(
        discover_profile(None),
        Err(PreparationError::Unavailable)
    ));
    assert!(matches!(
        discover_profile(Some(&WorkerCommand::new("relative-cue-worker"))),
        Err(PreparationError::Transport(TransportError::InvalidCommand))
    ));

    let mut blank_objective = problem(json!([{"id": "size", "kind": "integer"}]));
    blank_objective.objective = "   ".into();
    assert!(matches!(
        prepare_problem(&blank_objective, Some(&missing_binary)),
        Err(PreparationError::InvalidInput { path, .. }) if path == "objective"
    ));

    let mut huge_objective = problem(json!([{"id": "size", "kind": "integer"}]));
    huge_objective.objective = "o".repeat(4_097);
    assert!(matches!(
        prepare_problem(&huge_objective, Some(&missing_binary)),
        Err(PreparationError::InvalidInput { path, .. }) if path == "objective"
    ));

    let mut too_many_assumptions = problem(json!([{"id": "size", "kind": "integer"}]));
    too_many_assumptions.assumptions = vec!["note".into(); 33];
    assert!(matches!(
        prepare_problem(&too_many_assumptions, Some(&missing_binary)),
        Err(PreparationError::InvalidInput { path, .. }) if path == "assumptions"
    ));

    let mut huge_assumption = problem(json!([{"id": "size", "kind": "integer"}]));
    huge_assumption.assumptions = vec!["a".repeat(4_097)];
    assert!(matches!(
        prepare_problem(&huge_assumption, Some(&missing_binary)),
        Err(PreparationError::InvalidInput { path, .. }) if path == "assumptions"
    ));

    let too_many_fields: Vec<Value> = (0..129)
        .map(|i| json!({"id": format!("f{i}"), "kind": "integer"}))
        .collect();
    let too_many_sources = vec![
        json!({"id": "register", "revision": "r1", "extraction": "e1", "locator": {"kind": "whole"}});
        17
    ];
    let bad_source = json!({
        "id": "register", "revision": "r1", "extraction": "e1",
        "locator": {"kind": "bytes", "start": 10, "end": 10}
    });

    let malformed = [
        json!([]),
        Value::Array(too_many_fields),
        json!([{"id": "size", "kind": "integer", "minimum": "1 | string"}]),
        json!([{"id": "size", "kind": "integer", "maximum": "01"}]),
        json!([{"id": "size", "kind": "integer", "maximum": "9".repeat(129)}]),
        json!([{"id": "size", "kind": "decimal", "minimum": "1e2"}]),
        json!([{"id": "size", "kind": "integer"}, {"id": "size", "kind": "integer"}]),
        json!([{"id": "size", "kind": "text", "minimum": "0"}]),
        json!([{"id": "size", "kind": "boolean", "maximum": "1"}]),
        json!([{"id": "size", "kind": "integer", "unit": "  "}]),
        json!([{"id": "size", "kind": "integer", "unit": "u".repeat(129)}]),
        json!([{"id": "size", "kind": "integer", "constraint_sources": [bad_source.clone()]}]),
        json!([{"id": "size", "kind": "integer", "constraint_sources": too_many_sources}]),
        json!([{
            "id": "size", "kind": "integer",
            "default": {"value": {"kind": "integer", "value": "1"}, "sources": [bad_source.clone()]}
        }]),
        json!([{
            "id": "size", "kind": "integer", "observations": [
                {"basis": "observed", "value": {"kind": "integer", "value": "99"}, "sources": []}
            ]
        }]),
        json!([{
            "id": "size", "kind": "integer", "observations": [{
                "basis": "observed",
                "value": {"kind": "integer", "value": "99"},
                "sources": [bad_source]
            }]
        }]),
        json!([{
            "id": "name", "kind": "text", "observations": [{
                "basis": "uncertain",
                "value": {"kind": "text", "value": "x".repeat(32_769)}
            }]
        }]),
        json!([{
            "id": "size", "kind": "integer",
            "default": {"value": {"kind": "integer", "value": "01"}}
        }]),
        json!([{
            "id": "size", "kind": "integer",
            "observations": vec![json!({"basis": "uncertain", "value": {"kind": "integer", "value": "1"}}); 33]
        }]),
    ];
    for fields in malformed {
        assert!(matches!(
            prepare_problem(&problem(fields), Some(&missing_binary)),
            Err(PreparationError::InvalidInput { .. })
        ));
    }
}

#[test]
fn oversized_interpretation_is_refused_without_launch() {
    let missing_binary = WorkerCommand::new("/missing-compute-offload-cue-worker");
    let observation = json!({
        "basis": "uncertain",
        "value": {"kind": "text", "value": "x".repeat(32768)},
    });
    let request = problem(json!([{
        "id": "name", "kind": "text", "observations": vec![observation; 32],
    }]));
    assert!(matches!(
        prepare_problem(&request, Some(&missing_binary)),
        Err(PreparationError::InvalidInput { path, .. }) if path == "problem"
    ));
}

#[test]
#[cfg(unix)]
fn manifest_negotiation_and_reply_identity_are_mandatory() {
    let request = problem(json!([{"id": "size", "kind": "integer"}]));
    let hello = json!({
        "type": "hello", "protocol": 1, "capability": "structured_problem.prepare",
        "operation_version": 1, "engine": "cue", "engine_version": "v0.17.1",
        "adapter_version": 1, "max_fields": 128, "max_observations_per_field": 32
    });
    let mut old = hello.clone();
    old["operation_version"] = json!(2);
    let incompatible = shell(&[&old]);
    assert!(matches!(
        prepare_problem(&request, Some(&incompatible)),
        Err(PreparationError::IncompatibleManifest)
    ));
    assert!(matches!(
        discover_profile(Some(&incompatible)),
        Err(PreparationError::IncompatibleManifest)
    ));

    let mut wrong_engine = hello.clone();
    wrong_engine["engine_version"] = json!("v0.16.0");
    assert!(matches!(
        discover_profile(Some(&shell(&[&wrong_engine]))),
        Err(PreparationError::IncompatibleManifest)
    ));

    let mut wrong_hello_type = hello.clone();
    wrong_hello_type["type"] = json!("greeting");
    assert!(matches!(
        discover_profile(Some(&shell(&[&wrong_hello_type]))),
        Err(PreparationError::IncompatibleManifest)
    ));

    let mut response = json!({"type": "result", "request_id": "old", "fields": [
        {"id": "size", "domain_valid": true, "observations_valid": true, "default_valid": true}
    ]});
    let stale = shell(&[&hello, &response]);
    assert!(matches!(
        prepare_problem(&request, Some(&stale)),
        Err(PreparationError::InvalidWorkerResult)
    ));
    response["request_id"] = json!(stable_hash(&request));
    let mut wrong_result_type = response.clone();
    wrong_result_type["type"] = json!("ok");
    assert!(matches!(
        prepare_problem(&request, Some(&shell(&[&hello, &wrong_result_type]))),
        Err(PreparationError::InvalidWorkerResult)
    ));
    response["fields"] = json!([]);
    let missing_report = shell(&[&hello, &response]);
    assert!(matches!(
        prepare_problem(&request, Some(&missing_report)),
        Err(PreparationError::InvalidWorkerResult)
    ));

    // Spurious observation or default conflicts on a field with none are refused.
    response["fields"] = json!([
        {"id": "size", "domain_valid": true, "observations_valid": false, "default_valid": true}
    ]);
    assert!(matches!(
        prepare_problem(&request, Some(&shell(&[&hello, &response]))),
        Err(PreparationError::InvalidWorkerResult)
    ));
    response["fields"] = json!([
        {"id": "size", "domain_valid": true, "observations_valid": true, "default_valid": false}
    ]);
    assert!(matches!(
        prepare_problem(&request, Some(&shell(&[&hello, &response]))),
        Err(PreparationError::InvalidWorkerResult)
    ));

    // Claiming an observation or default satisfied an unsatisfiable domain is refused,
    // including non-null values on a nullable field.
    let with_observed = problem(json!([{
        "id": "size", "kind": "integer", "minimum": "5", "maximum": "2",
        "observations": [observed(json!({"kind": "integer", "value": "3"}))]
    }]));
    let impossible = json!({"type": "result", "request_id": stable_hash(&with_observed), "fields": [
        {"id": "size", "domain_valid": false, "observations_valid": true, "default_valid": true}
    ]});
    assert!(matches!(
        prepare_problem(&with_observed, Some(&shell(&[&hello, &impossible]))),
        Err(PreparationError::InvalidWorkerResult)
    ));

    let with_nullable_nonnull = problem(json!([{
        "id": "size", "kind": "integer", "nullable": true, "minimum": "5", "maximum": "2",
        "observations": [observed(json!({"kind": "integer", "value": "3"}))]
    }]));
    let impossible_nullable = json!({
        "type": "result",
        "request_id": stable_hash(&with_nullable_nonnull),
        "fields": [
            {"id": "size", "domain_valid": false, "observations_valid": true, "default_valid": true}
        ]
    });
    assert!(matches!(
        prepare_problem(
            &with_nullable_nonnull,
            Some(&shell(&[&hello, &impossible_nullable]))
        ),
        Err(PreparationError::InvalidWorkerResult)
    ));

    let with_default = problem(json!([{
        "id": "size", "kind": "integer", "minimum": "5", "maximum": "2",
        "default": {"value": {"kind": "integer", "value": "3"}}
    }]));
    let impossible_default = json!({"type": "result", "request_id": stable_hash(&with_default), "fields": [
        {"id": "size", "domain_valid": false, "observations_valid": true, "default_valid": true}
    ]});
    assert!(matches!(
        prepare_problem(&with_default, Some(&shell(&[&hello, &impossible_default]))),
        Err(PreparationError::InvalidWorkerResult)
    ));

    let two_fields = problem(json!([
        {"id": "size", "kind": "integer"},
        {"id": "height", "kind": "integer"}
    ]));
    response["request_id"] = json!(stable_hash(&two_fields));
    response["fields"] = json!([
        {"id": "height", "domain_valid": true, "observations_valid": true, "default_valid": true},
        {"id": "size", "domain_valid": false, "observations_valid": true, "default_valid": true}
    ]);
    let swapped = shell(&[&hello, &response]);
    assert!(matches!(
        prepare_problem(&two_fields, Some(&swapped)),
        Err(PreparationError::InvalidWorkerResult)
    ));

    // Extra trailing output frame after result is refused by process finish().
    let valid_two = json!({"type": "result", "request_id": stable_hash(&two_fields), "fields": [
        {"id": "size", "domain_valid": true, "observations_valid": true, "default_valid": true},
        {"id": "height", "domain_valid": true, "observations_valid": true, "default_valid": true}
    ]});
    let trailing = shell(&[&hello, &valid_two, &valid_two]);
    assert!(matches!(
        prepare_problem(&two_fields, Some(&trailing)),
        Err(PreparationError::Transport(
            TransportError::UnexpectedOutput
        ))
    ));

    // Worker exiting non-zero immediately after hello surfaces Exit status.
    let failing = WorkerCommand::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s\\n' \"$1\"; exit 7")
        .arg("fixture")
        .arg(hello.to_string());
    assert!(matches!(
        prepare_problem(&request, Some(&failing)),
        Err(PreparationError::Transport(TransportError::Exit(Some(7))))
    ));
}

#[test]
#[cfg(unix)]
fn discover_and_prepare_cover_every_field_state_and_scalar_kind() {
    let hello = json!({
        "type": "hello", "protocol": 1, "capability": "structured_problem.prepare",
        "operation_version": 1, "engine": "cue", "engine_version": "v0.17.1",
        "adapter_version": 1, "max_fields": 128, "max_observations_per_field": 32
    });
    let manifest = discover_profile(Some(&shell(&[&hello]))).unwrap();
    assert_eq!(manifest.engine, "cue");
    assert_eq!(manifest.engine_version, "v0.17.1");
    assert_eq!(manifest.max_fields, 128);
    assert_eq!(manifest.max_observations_per_field, 32);

    let request = problem(json!([
        {"id": "count", "kind": "integer", "observations": [observed(json!({"kind": "integer", "value": "42"}))]},
        {"id": "ratio", "kind": "decimal", "observations": [observed(json!({"kind": "decimal", "value": "1.250"}))]},
        {"id": "active", "kind": "boolean", "observations": [observed(json!({"kind": "boolean", "value": false}))]},
        {"id": "note", "kind": "text", "nullable": true, "observations": [observed(json!({"kind": "null"}))]},
        {"id": "label", "kind": "text", "default": {"value": {"kind": "text", "value": "fallback"}}},
        {"id": "absent", "kind": "text"},
        {"id": "provisional", "kind": "integer",
         "default": {"value": {"kind": "integer", "value": "1"}},
         "observations": [{"basis": "uncertain", "value": {"kind": "integer", "value": "9"}}]},
        {"id": "broken", "kind": "integer", "minimum": "5", "maximum": "2",
         "default": {"value": {"kind": "integer", "value": "3"}},
         "observations": [observed(json!({"kind": "integer", "value": "3"}))]}
    ]));
    let reply = json!({
        "type": "result",
        "request_id": stable_hash(&request),
        "fields": [
            {"id": "count", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "ratio", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "active", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "note", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "label", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "absent", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "provisional", "domain_valid": true, "observations_valid": true, "default_valid": true},
            {"id": "broken", "domain_valid": false, "observations_valid": false, "default_valid": false}
        ]
    });
    let report = prepare_problem(&request, Some(&shell(&[&hello, &reply]))).unwrap();
    assert_eq!(report.manifest, manifest);
    assert_eq!(report.revision, stable_hash(&request));
    assert_eq!(report.interpretation, request);

    use FieldState::{Conflicting, Defaulted, Missing, Observed, Uncertain};
    assert_eq!(
        report.fields.iter().map(|f| f.state).collect::<Vec<_>>(),
        [
            Observed,
            Observed,
            Observed,
            Observed,
            Defaulted,
            Missing,
            Uncertain,
            Conflicting
        ]
    );
    assert_eq!(
        report.fields[0].value,
        Some(ScalarValue::Integer("42".into()))
    );
    assert_eq!(
        report.fields[1].value,
        Some(ScalarValue::Decimal("1.250".into()))
    );
    assert_eq!(report.fields[2].value, Some(ScalarValue::Boolean(false)));
    assert_eq!(report.fields[3].value, Some(ScalarValue::Null));
    assert_eq!(
        report.fields[4].value,
        Some(ScalarValue::Text("fallback".into()))
    );
    assert_eq!(report.fields[5].value, None);
    assert_eq!(report.fields[6].value, None);
    assert_eq!(report.fields[7].value, None);
    assert_eq!(
        report.fields[7].issues,
        [
            FieldIssue::DomainConflict,
            FieldIssue::ObservationConflict,
            FieldIssue::DefaultConflict,
        ]
    );
}

#[cfg(unix)]
fn shell(frames: &[&Value]) -> WorkerCommand {
    let mut command = WorkerCommand::new("/bin/sh")
        .arg("-c")
        .arg(
            "printf '%s\\n' \"$1\"; shift; if [ \"$#\" -gt 0 ]; then IFS= read -r line || exit 1; printf '%s\\n' \"$@\"; fi",
        )
        .arg("fixture");
    for frame in frames {
        command = command.arg(frame.to_string());
    }
    command
}

#[test]
#[ignore = "requires OFFLOAD_CUE_WORKER pointing to the built locked Go worker"]
fn real_cue_preserves_exact_values_and_evidence_in_partial_interpretations() {
    let worker = WorkerCommand::new(std::env::var_os("OFFLOAD_CUE_WORKER").unwrap());
    let mut request = problem(json!([
        {"id": "capacity", "kind": "integer", "minimum": "9007199254740993", "unit": "kg",
         "constraint_sources": [{
             "id": "policy", "revision": "p1", "extraction": "e1", "locator": {"kind": "whole"}
         }],
         "observations": [observed(json!({"kind": "integer", "value": "9007199254740993"}))]},
        {"id": "grade", "kind": "decimal", "observations": [
            observed(json!({"kind": "decimal", "value": "1.000"})),
            observed(json!({"kind": "decimal", "value": "1.0"}))]},
        {"id": "switch", "kind": "boolean", "observations": [observed(json!({"kind": "boolean", "value": false}))]},
        {"id": "name", "kind": "text", "observations": [observed(json!({"kind": "text", "value": ""}))]},
        {"id": "zero", "kind": "integer", "observations": [observed(json!({"kind": "integer", "value": "0"}))]},
        {"id": "notes", "kind": "text", "nullable": true, "observations": [observed(json!({"kind": "null"}))]},
        {"id": "unicode", "kind": "text", "observations": [observed(json!({"kind": "text", "value": "café 荷重"}))]},
        {"id": "distance", "kind": "decimal"},
        {"id": "reserve", "kind": "integer", "default": {"value": {"kind": "integer", "value": "7"}}},
        {"id": "demand", "kind": "integer", "default": {"value": {"kind": "integer", "value": "7"}},
         "observations": [{"basis": "uncertain", "value": {"kind": "integer", "value": "42"}}]},
        {"id": "estimate", "kind": "integer", "observations": [
            observed(json!({"kind": "integer", "value": "9007199254740993"})),
            observed(json!({"kind": "integer", "value": "9007199254740992"}))]},
        {"id": "minimum", "kind": "integer", "minimum": "4",
         "observations": [observed(json!({"kind": "integer", "value": "3"}))]},
        {"id": "range", "kind": "integer", "nullable": true, "minimum": "5", "maximum": "4"},
        {"id": "strict_range", "kind": "integer", "nullable": false, "minimum": "5", "maximum": "4",
         "observations": [observed(json!({"kind": "integer", "value": "3"}))]},
        {"id": "bad_default", "kind": "integer", "maximum": "1", "default": {"value": {"kind": "integer", "value": "2"}}}
    ]));
    let report = prepare_problem(&request, Some(&worker)).unwrap();
    assert_eq!(report.manifest, discover_profile(Some(&worker)).unwrap());
    assert_eq!(report.interpretation, request);
    assert_eq!(report.revision, stable_hash(&request));

    use FieldState::{Conflicting, Defaulted, Missing, Observed, Uncertain};
    let states: Vec<_> = report.fields.iter().map(|field| field.state).collect();
    assert_eq!(
        states,
        [
            Observed,
            Observed,
            Observed,
            Observed,
            Observed,
            Observed,
            Observed,
            Missing,
            Defaulted,
            Uncertain,
            Conflicting,
            Conflicting,
            Conflicting,
            Conflicting,
            Conflicting,
        ]
    );
    assert_eq!(
        report.fields[0].value,
        Some(ScalarValue::Integer("9007199254740993".into()))
    );
    assert_eq!(
        report.fields[1].value,
        Some(ScalarValue::Decimal("1.000".into()))
    );
    assert_eq!(report.fields[2].value, Some(ScalarValue::Boolean(false)));
    assert_eq!(report.fields[5].value, Some(ScalarValue::Null));
    assert_eq!(report.fields[7].value, None);
    assert_eq!(
        report.fields[8].value,
        Some(ScalarValue::Integer("7".into()))
    );
    assert_eq!(report.fields[9].value, None);
    assert_eq!(report.fields[10].issues, [FieldIssue::ObservationConflict]);
    assert_eq!(report.fields[11].issues, [FieldIssue::ObservationConflict]);
    assert_eq!(report.fields[12].issues, [FieldIssue::DomainConflict]);
    assert_eq!(
        report.fields[13].issues,
        [FieldIssue::DomainConflict, FieldIssue::ObservationConflict]
    );
    assert_eq!(report.fields[14].issues, [FieldIssue::DefaultConflict]);

    request.fields[0].unit = Some("t".into());
    let new_unit = prepare_problem(&request, Some(&worker)).unwrap();
    assert_ne!(report.revision, new_unit.revision);
    request.fields[0].observations[0].sources[0].revision = RevisionId::new("r2").unwrap();
    let new_source = prepare_problem(&request, Some(&worker)).unwrap();
    assert_ne!(new_unit.revision, new_source.revision);
    assert_eq!(report.fields, new_source.fields);
}
