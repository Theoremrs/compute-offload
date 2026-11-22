use compute_offload::graph::stable_hash;
use compute_offload::workers::structured_problem::{
    discover_profile, prepare_problem, FieldIssue, FieldState, PreparationError, ScalarValue,
    StructuredProblem,
};
use compute_offload::workers::WorkerCommand;
use serde_json::{json, Value};

fn problem(fields: Value) -> StructuredProblem {
    serde_json::from_value(json!({
        "version": 1, "id":"allocation", "objective":"Review the allocation inputs.",
        "fields": fields,
    }))
    .unwrap()
}

fn observed(value: Value) -> Value {
    json!({
        "value": value, "basis": "observed",
        "sources": [{
            "id": "register", "revision": "r1", "extraction":"e1",
            "locator":{"kind":"bytes","start":4,"end":14}
        }]
    })
}

#[test]
fn rejects_invalid_interpretations_before_worker_launch() {
    let missing_binary = WorkerCommand::new("/missing-compute-offload-cue-worker");
    let mut request = problem(json!([{"id":"size","kind":"integer"}]));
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

    let malformed = [
        json!([{"id":"size","kind":"integer","minimum":"1 | string"}]),
        json!([{"id":"size","kind":"integer"}, {"id":"size","kind":"integer"}]),
        json!([{"id":"size","kind":"text","minimum":"0"}]),
        json!([{
            "id":"size","kind":"integer","observations":[
                {"basis":"observed","value":{"kind":"integer","value":"99"},"sources":[]}
            ]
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
    let request = problem(json!([{"id":"size","kind":"integer"}]));
    let hello = json!({
        "type": "hello", "protocol": 1, "capability": "structured_problem.prepare",
        "operation_version": 1, "engine": "cue", "engine_version": "v0.17.1",
        "adapter_version": 1, "max_fields":128, "max_observations_per_field":32
    });
    let mut old = hello.clone();
    old["operation_version"] = json!(2);
    let incompatible = shell(&[&old]);
    assert!(matches!(
        prepare_problem(&request, Some(&incompatible)),
        Err(PreparationError::IncompatibleManifest)
    ));

    let mut response = json!({"type":"result","request_id":"old","fields":[
        {"id":"size","domain_valid":true,"observations_valid":true,"default_valid":true}
    ]});
    let stale = shell(&[&hello, &response]);
    assert!(matches!(
        prepare_problem(&request, Some(&stale)),
        Err(PreparationError::InvalidWorkerResult)
    ));
    response["request_id"] = json!(stable_hash(&request));
    response["fields"] = json!([]);
    let missing_report = shell(&[&hello, &response]);
    assert!(matches!(
        prepare_problem(&request, Some(&missing_report)),
        Err(PreparationError::InvalidWorkerResult)
    ));

    let two_fields = problem(json!([
        {"id":"size","kind":"integer"},
        {"id":"height","kind":"integer"}
    ]));
    response["request_id"] = json!(stable_hash(&two_fields));
    response["fields"] = json!([
        {"id":"height","domain_valid":true,"observations_valid":true,"default_valid":true},
        {"id":"size","domain_valid":false,"observations_valid":true,"default_valid":true}
    ]);
    let swapped = shell(&[&hello, &response]);
    assert!(matches!(
        prepare_problem(&two_fields, Some(&swapped)),
        Err(PreparationError::InvalidWorkerResult)
    ));
}

#[cfg(unix)]
fn shell(frames: &[&Value]) -> WorkerCommand {
    let mut command = WorkerCommand::new("/bin/sh").arg("-c").arg(
        "printf '%s\\n' \"$1\"; shift; if [ \"$#\" -gt 0 ]; then IFS= read -r line || exit 1; printf '%s\\n' \"$@\"; fi",
    ).arg("fixture");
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
        {"id":"capacity","kind":"integer","minimum":"9007199254740993", "unit":"kg",
         "observations":[observed(json!({"kind":"integer","value":"9007199254740993"}))]},
        {"id":"grade","kind":"decimal","observations":[
            observed(json!({"kind":"decimal","value":"1.000"})),
            observed(json!({"kind":"decimal","value":"1.0"}))]},
        {"id":"switch","kind":"boolean","observations":[observed(json!({"kind":"boolean","value":false}))]},
        {"id":"name","kind":"text","observations":[observed(json!({"kind":"text","value":""}))]},
        {"id":"zero","kind":"integer","observations":[observed(json!({"kind":"integer","value":"0"}))]},
        {"id":"notes","kind":"text","nullable":true,"observations":[observed(json!({"kind":"null"}))]},
        {"id":"unicode","kind":"text","observations":[observed(json!({"kind":"text","value":"café 荷重"}))]},
        {"id":"distance","kind":"decimal"},
        {"id":"reserve","kind":"integer","default":{"value":{"kind":"integer","value":"7"}}},
        {"id":"demand","kind":"integer","default":{"value":{"kind":"integer","value":"7"}},
         "observations":[{"basis":"uncertain","value":{"kind":"integer","value":"42"}}]},
        {"id":"estimate","kind":"integer","observations":[
            observed(json!({"kind":"integer","value":"9007199254740993"})),
            observed(json!({"kind":"integer","value":"9007199254740992"}))]},
        {"id":"minimum","kind":"integer","minimum":"4",
         "observations":[observed(json!({"kind":"integer","value":"3"}))]},
        {"id":"range","kind":"integer","nullable":true,"minimum":"5","maximum":"4"},
        {"id":"bad_default","kind":"integer","maximum":"1","default":{"value":{"kind":"integer","value":"2"}}}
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
    assert_eq!(report.fields[13].issues, [FieldIssue::DefaultConflict]);

    request.fields[0].unit = Some("t".into());
    let new_unit = prepare_problem(&request, Some(&worker)).unwrap();
    assert_ne!(report.revision, new_unit.revision);
    request.fields[0].observations[0].sources[0].revision =
        compute_offload::contracts::RevisionId::new("r2").unwrap();
    let new_source = prepare_problem(&request, Some(&worker)).unwrap();
    assert_ne!(new_unit.revision, new_source.revision);
    assert_eq!(report.fields, new_source.fields);
}
