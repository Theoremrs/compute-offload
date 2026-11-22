use compute_offload::contracts::{validate_json, ContractErrorCode, PlanRequest, ResultEnvelope};
use serde_json::{json, Value};

fn request() -> Value {
    serde_json::from_str(include_str!("fixtures/planner_contract.json")).unwrap()
}

fn result() -> ResultEnvelope {
    serde_json::from_str(include_str!("fixtures/result_contract.json")).unwrap()
}

fn reject(value: &Value, code: ContractErrorCode) {
    let error = validate_json(&serde_json::to_vec(value).unwrap()).unwrap_err();
    assert_eq!(error.code, code, "{error}");
}

#[test]
fn independent_host_registers_an_operator_and_reopens_a_neutral_plan() {
    let wire = serde_json::to_vec(&request()).unwrap();
    let plan = validate_json(&wire).unwrap();
    assert_eq!(plan.operation_order()[0].as_str(), "extract");
    let restored: PlanRequest = serde_json::from_slice(&wire).unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(), request());
    plan.validate_result(&result()).unwrap();
}

#[test]
fn rejects_unknown_versions_and_undeclared_semantics() {
    let mut wire = request();
    wire["plan"]["version"] = json!("2");
    reject(&wire, ContractErrorCode::UnsupportedVersion);
    let mut wire = request();
    wire["plan"]["operations"][0]["operator"]["version"] = json!(2);
    reject(&wire, ContractErrorCode::UnsupportedOperator);
    let mut wire = request();
    wire["plan"]["operations"][0]["parameters"]["join_kind"] = json!("outer");
    reject(&wire, ContractErrorCode::SchemaViolation);
}

#[test]
fn rejects_duplicate_identity_unknown_schema_and_scope_mismatch() {
    let mut wire = request();
    let duplicate = wire["plan"]["operations"][0].clone();
    wire["plan"]["operations"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    reject(&wire, ContractErrorCode::DuplicateIdentity);
    let mut wire = request();
    wire["plan"]["operations"][0]["output_schema"] = json!("missing");
    reject(&wire, ContractErrorCode::UnknownReference);
    let mut wire = request();
    wire["plan"]["relations"][0]["scope"] = json!("another-tenant");
    reject(&wire, ContractErrorCode::ScopeMismatch);
}

#[test]
fn rejects_implicit_dependencies_cycles_and_undeclared_effects() {
    let mut wire = request();
    wire["plan"]["operations"][0]["input"] = json!({"$from":"extract","path":""});
    reject(&wire, ContractErrorCode::UndeclaredDependency);
    wire["plan"]["operations"][0]["dependencies"] = json!(["extract"]);
    reject(&wire, ContractErrorCode::Cycle);
    let mut wire = request();
    wire["plan"]["operations"][0]["effect"] = json!("external_action");
    reject(&wire, ContractErrorCode::UnsupportedEffect);
}

#[test]
fn schemas_cannot_read_network_or_files() {
    for reference in ["https://example.com/schema.json", "file:///etc/passwd"] {
        let mut wire = request();
        wire["plan"]["schemas"][0]["document"] = json!({"$ref":reference});
        reject(&wire, ContractErrorCode::InvalidSchema);
    }
}

#[test]
fn rejects_stale_results_schema_errors_and_fabricated_lineage() {
    let plan = validate_json(&serde_json::to_vec(&request()).unwrap()).unwrap();
    for (pointer, value, code) in [
        ("/plan/revision", json!(2), ContractErrorCode::StaleResult),
        (
            "/outcome/value/0/count",
            json!("zero"),
            ContractErrorCode::SchemaViolation,
        ),
        (
            "/lineage/0/parents/0/snapshot",
            json!("changed"),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/lineage/0/sources/0/revision",
            json!("changed"),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/lineage/0/pointer",
            json!("/2"),
            ContractErrorCode::InvalidLineage,
        ),
    ] {
        let mut wire = serde_json::to_value(result()).unwrap();
        *wire.pointer_mut(pointer).unwrap() = value;
        let output: ResultEnvelope = serde_json::from_value(wire).unwrap();
        assert_eq!(plan.validate_result(&output).unwrap_err().code, code);
    }
}

#[test]
fn split_rows_keep_parent_identity_and_require_unique_output_ids() {
    let plan = validate_json(&serde_json::to_vec(&request()).unwrap()).unwrap();
    let mut wire = serde_json::to_value(result()).unwrap();
    let value = wire["outcome"]["value"][0].clone();
    wire["outcome"]["value"].as_array_mut().unwrap().push(value);
    let mut link = wire["lineage"][0].clone();
    link["row"] = json!("row-b");
    link["pointer"] = json!("/1");
    wire["lineage"].as_array_mut().unwrap().push(link);
    let output: ResultEnvelope = serde_json::from_value(wire.clone()).unwrap();
    plan.validate_result(&output).unwrap();
    wire["lineage"][1]["row"] = json!("row-a");
    let output = serde_json::from_value(wire).unwrap();
    assert_eq!(
        plan.validate_result(&output).unwrap_err().code,
        ContractErrorCode::DuplicateIdentity
    );
}

#[test]
fn incomplete_evaluation_cannot_be_a_complete_negative() {
    let plan = validate_json(&serde_json::to_vec(&request()).unwrap()).unwrap();
    let mut wire = serde_json::to_value(result()).unwrap();
    wire["coverage"]["scope"] = json!("full");
    let output = serde_json::from_value(wire).unwrap();
    assert_eq!(
        plan.validate_result(&output).unwrap_err().code,
        ContractErrorCode::InvalidCoverage
    );
}

fn plan(wire: &Value) -> compute_offload::contracts::ValidatedPlan {
    validate_json(&serde_json::to_vec(wire).unwrap()).unwrap()
}

fn result_wire() -> Value {
    serde_json::to_value(result()).unwrap()
}

fn result_error(
    plan: &compute_offload::contracts::ValidatedPlan,
    wire: &Value,
    code: ContractErrorCode,
) {
    assert_eq!(
        plan.validate_result_json(&serde_json::to_vec(wire).unwrap())
            .unwrap_err()
            .code,
        code
    );
}

fn add_consumer(wire: &mut Value, id: &str, producer: &str) {
    let mut operation = wire["plan"]["operations"][0].clone();
    operation["id"] = json!(id);
    operation["output_relation"]["id"] = json!(format!("output-{id}"));
    operation["input"] = json!({"records":{"$from":producer,"path":""}});
    operation["dependencies"] = json!([producer]);
    wire["plan"]["operations"]
        .as_array_mut()
        .unwrap()
        .push(operation);
}

#[test]
fn operation_identity_survives_reordering_and_boundaries_are_explicit() {
    let mut wire = request();
    add_consumer(&mut wire, "consume", "extract");
    let order = plan(&wire).operation_order().to_vec();
    wire["plan"]["operations"].as_array_mut().unwrap().reverse();
    assert_eq!(plan(&wire).operation_order(), order);
    assert_eq!(
        order.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
        ["extract", "consume"]
    );
    wire["plan"]["fragments"][0]["materialized_outputs"] = json!([]);
    reject(&wire, ContractErrorCode::InvalidFragment);
}

#[test]
fn quality_requires_calibration_and_explicit_degradation() {
    let mut wire = request();
    wire["plan"]["operations"][0]["quality"] =
        json!({"mode":"require","metric":"precision","minimum":0.8});
    let required = plan(&wire);
    let mut output = result_wire();
    output["quality"] = json!([{"kind":"raw_confidence","value":1.0}]);
    result_error(&required, &output, ContractErrorCode::QualityPolicy);
    output["quality"] = json!([{"kind":"calibrated_estimate","metric":"precision","value":0.8,"calibration":"receipt-1"}]);
    required
        .validate_result_json(&serde_json::to_vec(&output).unwrap())
        .unwrap();
    output["quality"][0]["value"] = json!(0.79);
    result_error(&required, &output, ContractErrorCode::QualityPolicy);
    wire["plan"]["operations"][0]["quality"]["mode"] = json!("permit_degraded");
    let permitted = plan(&wire);
    result_error(&permitted, &output, ContractErrorCode::QualityPolicy);
    output["outcome"]["status"] = json!("degraded");
    output["outcome"]["reason"] = json!("Only a lower-quality route was available");
    permitted
        .validate_result_json(&serde_json::to_vec(&output).unwrap())
        .unwrap();
    result_error(&required, &output, ContractErrorCode::QualityPolicy);
    output["quality"][0]["value"] = json!(0.8);
    result_error(&required, &output, ContractErrorCode::QualityPolicy);
}

#[test]
fn quality_reports_retain_provenance_without_ambiguous_metrics() {
    let plan = plan(&request());
    let mut output = result_wire();
    output["quality"] = json!([{"kind":"observed_outcome","metric":"precision","passed":true,"observation":"missing"}]);
    result_error(&plan, &output, ContractErrorCode::UnknownReference);
    output["quality"][0]["observation"] = json!("receipt-1");
    plan.validate_result_json(&serde_json::to_vec(&output).unwrap())
        .unwrap();
    let estimate = json!({"kind":"calibrated_estimate","metric":"precision","value":0.9,"calibration":"receipt-1"});
    output["quality"] = json!([estimate, estimate]);
    result_error(&plan, &output, ContractErrorCode::DuplicateIdentity);
}

#[test]
fn failures_remain_failures_and_partial_results_name_omissions() {
    let plan = plan(&request());
    for status in ["failed", "unknown", "blocked"] {
        let mut output = result_wire();
        output["outcome"] = json!({"status":status,"reason":"provider unavailable"});
        output["lineage"] = json!([]);
        assert!(plan
            .validate_result_json(&serde_json::to_vec(&output).unwrap())
            .unwrap()
            .outcome
            .value()
            .is_none());
        output["outcome"]["value"] = json!([]);
        result_error(&plan, &output, ContractErrorCode::Malformed);
    }
    let mut output = result_wire();
    output["outcome"]["status"] = json!("partial");
    output["outcome"]["reason"] = json!("one batch failed");
    plan.validate_result_json(&serde_json::to_vec(&output).unwrap())
        .unwrap();
    output["coverage"]["omissions"] = json!([]);
    result_error(&plan, &output, ContractErrorCode::InvalidCoverage);
}

#[test]
fn full_scope_empty_results_require_complete_known_coverage() {
    let mut wire = request();
    wire["plan"]["operations"][0]["coverage"] = json!("full");
    let plan = plan(&wire);
    let mut output = result_wire();
    output["outcome"]["value"] = json!([]);
    output["lineage"] = json!([]);
    output["coverage"] = json!({"scope":"full","evaluated":0,"total":0,"omissions":[]});
    plan.validate_result_json(&serde_json::to_vec(&output).unwrap())
        .unwrap();
    output["coverage"]["total"] = Value::Null;
    result_error(&plan, &output, ContractErrorCode::InvalidCoverage);
    output["coverage"]["total"] = json!(0);
    output["coverage"]["omissions"] = json!(["unreadable source"]);
    result_error(&plan, &output, ContractErrorCode::InvalidCoverage);
    output["coverage"]["evaluated"] = json!(1);
    result_error(&plan, &output, ContractErrorCode::InvalidCoverage);
}

#[test]
fn resolved_inputs_preserve_false_zero_null_and_apply_declared_schema() {
    use compute_offload::contracts::OperationId;
    let mut wire = request();
    wire["plan"]["schemas"][0]["document"] = json!({"type":"object","required":["flag","count","optional"],
        "properties":{"flag":{"type":"boolean"},"count":{"type":"integer"},"optional":{"type":"null"}}});
    wire["plan"]["operations"][0]["input"] = json!({"flag":false,"count":0,"optional":null});
    let plan = plan(&wire);
    let operation = OperationId::new("extract").unwrap();
    plan.validate_resolved_input(&operation, &json!({"flag":false,"count":0,"optional":null}))
        .unwrap();
    assert_eq!(
        plan.validate_resolved_input(&operation, &json!({"flag":false,"count":0}))
            .unwrap_err()
            .code,
        ContractErrorCode::SchemaViolation
    );
    assert_eq!(
        plan.validate_resolved_input(&OperationId::new("missing").unwrap(), &json!({}))
            .unwrap_err()
            .code,
        ContractErrorCode::UnknownReference
    );
}

#[test]
fn identity_and_score_newtypes_reject_invalid_values_without_normalization() {
    use compute_offload::contracts::{OperationId, UnitInterval};
    for invalid in ["", " a", "a ", "a b", "é", "a\n"] {
        assert!(OperationId::new(invalid).is_err());
        assert!(serde_json::from_value::<OperationId>(json!(invalid)).is_err());
    }
    assert!(OperationId::new("a".repeat(128)).is_ok());
    assert!(OperationId::new("a".repeat(129)).is_err());
    assert_ne!(
        OperationId::new("A").unwrap(),
        OperationId::new("a").unwrap()
    );
    for score in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
        assert!(UnitInterval::try_from(score).is_err());
    }
    for score in [0.0, 0.5, 1.0] {
        assert_eq!(f64::from(UnitInterval::try_from(score).unwrap()), score);
    }
}

#[test]
fn checked_in_wire_schemas_are_generated_and_validate_fixtures() {
    use compute_offload::contracts::{inspect_json, wire_schemas};
    for (name, generated) in wire_schemas() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("spec/schemas/{name}.json"));
        let committed: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            committed,
            serde_json::to_value(generated).unwrap(),
            "regenerate {name}"
        );
        let validator = jsonschema::validator_for(&committed).unwrap();
        let instance = match name {
            "plan_request_v1" => request(),
            "result_envelope_v1" => result_wire(),
            _ => serde_json::to_value(inspect_json(&serde_json::to_vec(&request()).unwrap()))
                .unwrap(),
        };
        assert!(validator.is_valid(&instance), "{name}");
    }
}

#[test]
fn architecture_ledger_preserves_every_canonical_requirement() {
    let architecture = include_str!("../docs/architecture.md");
    let ledger: Value = serde_json::from_str(include_str!("../docs/requirements.json")).unwrap();
    let version = ledger["architecture_version"].as_str().unwrap();
    assert!(architecture
        .lines()
        .any(|line| line.starts_with(&format!("Version {version} "))));

    let requirements = ledger["requirements"].as_object().unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for line in architecture
        .lines()
        .filter(|line| line.starts_with("**CO-"))
    {
        let (heading, text) = line[2..].split_once(".** ").unwrap();
        let (id, title) = heading.split_once(' ').unwrap();
        let entry = &requirements[id];
        assert!(ids.insert(id), "{id} occurs twice in the architecture");
        assert_eq!(entry["title"], title, "{id}");
        assert_eq!(entry["text"], text, "{id}");
        check_ledger_requirement(id, entry, &ledger);
    }
    assert_eq!(ids.len(), requirements.len());

    check_ledger_acceptance_cases(architecture, &ledger);
    check_ledger_work_packages(architecture, &ledger);
    check_ledger_catalog(architecture, &ledger);
}

fn check_ledger_requirement(id: &str, entry: &Value, ledger: &Value) {
    for field in ["requirement_version", "owner", "status", "next_gate"] {
        assert!(!entry[field].as_str().unwrap().is_empty(), "{id} {field}");
    }
    let package = entry["work_package"].as_str().unwrap();
    assert!(
        ledger["work_packages"][package].is_object(),
        "{id} {package}"
    );
    for dependency in ledger_strings(&entry["dependencies"]) {
        assert_ne!(dependency, id);
        assert!(
            ledger["requirements"][dependency].is_object(),
            "{id} {dependency}"
        );
    }
    assert!(entry["implementation"].is_array());
    assert!(entry["acceptance_tests"].is_array());
    assert!(entry["evidence"].is_array());
    if entry["status"] != "implemented" {
        assert!(!entry["remaining"].as_str().unwrap().is_empty(), "{id}");
    }
    check_ledger_case_links(id, entry, ledger);
}

fn check_ledger_acceptance_cases(architecture: &str, ledger: &Value) {
    let cases = ledger["acceptance_cases"].as_object().unwrap();
    let rows = architecture_table_rows(architecture, "### Acceptance suite");
    assert_eq!(
        cases.len(),
        rows.clone().count(),
        "every acceptance case must have a ledger entry"
    );
    let mut ids = std::collections::BTreeSet::new();
    for row in rows {
        let (heading, evidence) = row.split_once(" | ").unwrap();
        let (id, title) = heading.split_once(' ').unwrap();
        let (required_evidence, _) = evidence.split_once(" | ").unwrap();
        assert!(ids.insert(id), "{id} occurs twice in the architecture");
        let case = &cases[id];
        assert_eq!(case["title"], title, "{id}");
        assert_eq!(case["required_evidence"], required_evidence, "{id}");
        for requirement in ledger_strings(&case["principal_requirements"]) {
            assert!(
                ledger_strings(&ledger["requirements"][requirement]["acceptance_cases"])
                    .any(|linked| linked == id),
                "{id} is missing from {requirement}"
            );
        }
    }
}

fn check_ledger_catalog(architecture: &str, ledger: &Value) {
    let catalog = ledger["capability_catalog"].as_object().unwrap();
    let rows = architecture_table_rows(
        architecture,
        "### Capability catalog and delivery disposition",
    );
    let mut titles: std::collections::BTreeSet<_> =
        rows.map(|row| row.split_once(" | ").unwrap().0).collect();
    assert_eq!(titles.len(), catalog.len());
    for (id, profile) in catalog {
        assert!(titles.remove(profile["title"].as_str().unwrap()), "{id}");
        for field in ["disposition", "owner", "next_gate"] {
            assert!(!profile[field].as_str().unwrap().is_empty(), "{id} {field}");
        }
        let package = profile["work_package"].as_str().unwrap();
        assert!(
            ledger["work_packages"][package].is_object(),
            "{id} {package}"
        );
        check_ledger_case_links(id, profile, ledger);
    }
    let extensions = ledger["retained_extensions"].as_object().unwrap();
    let declared = architecture.lines().filter_map(|line| {
        line.strip_prefix("Retained extension **")
            .map(|rest| rest.split_once("** ").unwrap())
    });
    assert_eq!(declared.clone().count(), extensions.len());
    let mut ids = std::collections::BTreeSet::new();
    for (id, boundary) in declared {
        assert!(ids.insert(id), "{id} occurs twice in the architecture");
        let extension = &extensions[id];
        assert_eq!(extension["boundary"], boundary, "{id}");
        assert_eq!(extension["disposition"], "retained", "{id}");
        check_ledger_case_links(id, extension, ledger);
    }
}

fn check_ledger_work_packages(architecture: &str, ledger: &Value) {
    let packages = ledger["work_packages"].as_object().unwrap();
    let rows = architecture_table_rows(architecture, "### Work packages");
    assert_eq!(rows.clone().count(), packages.len());
    let mut ids = std::collections::BTreeSet::new();
    for row in rows {
        let (heading, rest) = row.split_once(" | ").unwrap();
        let (id, title) = heading.split_once(' ').unwrap();
        let (_, exit_gate) = rest.split_once(" | ").unwrap();
        assert!(ids.insert(id), "{id} occurs twice in the architecture");
        let package = &packages[id];
        assert_eq!(package["title"], title, "{id}");
        assert_eq!(package["exit_gate"], exit_gate, "{id}");
        for dependency in ledger_strings(&package["dependencies"]) {
            assert_ne!(dependency, id);
            assert!(packages.contains_key(dependency), "{id} {dependency}");
        }
    }
}

fn check_ledger_case_links(id: &str, entry: &Value, ledger: &Value) {
    let cases = entry["acceptance_cases"].as_array().unwrap();
    assert!(!cases.is_empty(), "{id}");
    for case in cases {
        let case = case.as_str().unwrap();
        assert!(ledger["acceptance_cases"][case].is_object(), "{id} {case}");
    }
}

fn ledger_strings(value: &Value) -> impl Iterator<Item = &str> + '_ {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap())
}

fn architecture_table_rows<'a>(
    architecture: &'a str,
    title: &str,
) -> impl Iterator<Item = &'a str> + Clone {
    architecture
        .split_once(title)
        .unwrap()
        .1
        .lines()
        .skip_while(|line| !line.starts_with("| "))
        .take_while(|line| line.starts_with("| "))
        .skip(2)
        .map(|line| line.strip_prefix("| ").unwrap().strip_suffix(" |").unwrap())
}

#[test]
fn fragments_cannot_wrap_a_dependency_that_leaves_and_reenters_them() {
    let mut wire = request();
    add_consumer(&mut wire, "outside", "extract");
    add_consumer(&mut wire, "inside-again", "outside");
    wire["plan"]["fragments"][0]["operations"] = json!(["extract", "inside-again"]);
    wire["plan"]["fragments"][0]["materialized_outputs"] = json!(["extract", "inside-again"]);
    reject(&wire, ContractErrorCode::InvalidFragment);
}

#[test]
fn source_assertions_cannot_lose_their_source_lineage() {
    let plan = plan(&request());
    let mut output = result_wire();
    output["lineage"][0]["sources"] = json!([]);
    result_error(&plan, &output, ContractErrorCode::InvalidLineage);
}

#[test]
fn result_correlation_and_reference_checks_are_independent() {
    let plan = plan(&request());
    for (pointer, value, code) in [
        (
            "/version",
            json!("2"),
            ContractErrorCode::UnsupportedVersion,
        ),
        (
            "/operation",
            json!("missing"),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/relation/snapshot",
            json!("stale"),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/output_schema",
            json!("input"),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/backend/version",
            json!("changed"),
            ContractErrorCode::UnknownReference,
        ),
        ("/evidence", json!([]), ContractErrorCode::Malformed),
        ("/receipts", json!([]), ContractErrorCode::Malformed),
        (
            "/lineage/0/parents/0/relation",
            json!("unknown"),
            ContractErrorCode::UnknownReference,
        ),
    ] {
        let mut output = result_wire();
        *output.pointer_mut(pointer).unwrap() = value;
        result_error(&plan, &output, code);
    }
}

#[test]
fn invalid_schema_source_and_fragment_declarations_fail_before_dispatch() {
    for (pointer, value, code) in [
        (
            "/plan/operations/0/capabilities",
            json!([]),
            ContractErrorCode::MissingCapability,
        ),
        (
            "/plan/operations/0/output_relation/schema",
            json!("input"),
            ContractErrorCode::SchemaViolation,
        ),
        (
            "/plan/operations/0/dependencies",
            json!(["missing"]),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/plan/operations/0/input",
            json!({"$from":"extract","path":"bad"}),
            ContractErrorCode::Malformed,
        ),
        (
            "/plan/sources/0/locator/end",
            json!(0),
            ContractErrorCode::InvalidLineage,
        ),
        (
            "/plan/fragments/0/operations",
            json!([]),
            ContractErrorCode::InvalidFragment,
        ),
        (
            "/plan/fragments/0/materialized_outputs",
            json!(["missing"]),
            ContractErrorCode::InvalidFragment,
        ),
        (
            "/plan/fragments/0/operations",
            json!(["extract", "missing"]),
            ContractErrorCode::UnknownReference,
        ),
        (
            "/plan/schemas/0/document",
            json!({"type":"nonsense"}),
            ContractErrorCode::InvalidSchema,
        ),
        (
            "/plan/schemas/0/document",
            json!({"$schema":"http://json-schema.org/draft-07/schema#"}),
            ContractErrorCode::InvalidSchema,
        ),
    ] {
        let mut wire = request();
        *wire.pointer_mut(pointer).unwrap() = value;
        reject(&wire, code);
    }
    for collection in ["schemas", "relations", "fragments"] {
        let mut wire = request();
        let item = wire["plan"][collection][0].clone();
        wire["plan"][collection].as_array_mut().unwrap().push(item);
        reject(&wire, ContractErrorCode::DuplicateIdentity);
    }
    let mut wire = request();
    wire["operators"][0]["effects"] = json!(["external_action"]);
    wire["plan"]["operations"][0]["effect"] = json!("external_action");
    reject(&wire, ContractErrorCode::UnsupportedEffect);
}

#[test]
fn scoped_source_locations_support_pages_and_half_open_cells() {
    for locator in [
        json!({"kind":"whole"}),
        json!({"kind":"page","page":1}),
        json!({"kind":"cells","table":"sheet-1","row_start":0,"row_end":1,"column_start":0,"column_end":1}),
    ] {
        let mut wire = request();
        wire["plan"]["sources"][0]["locator"] = locator;
        plan(&wire);
    }
    for (row_end, column_end) in [(0, 1), (1, 0)] {
        let mut wire = request();
        wire["plan"]["sources"][0]["locator"] = json!({"kind":"cells","table":"sheet-1","row_start":0,"row_end":row_end,"column_start":0,"column_end":column_end});
        reject(&wire, ContractErrorCode::InvalidLineage);
    }
}

#[test]
fn control_messages_and_nested_values_have_explicit_bounds() {
    use compute_offload::contracts::{MAX_CONTROL_BYTES, MAX_JSON_DEPTH};
    let mut bytes = serde_json::to_vec(&request()).unwrap();
    bytes.resize(MAX_CONTROL_BYTES, b' ');
    validate_json(&bytes).unwrap();
    bytes.push(b' ');
    assert_eq!(
        validate_json(&bytes).unwrap_err().code,
        ContractErrorCode::LimitExceeded
    );
    let valid = plan(&request());
    let mut bytes = serde_json::to_vec(&result_wire()).unwrap();
    bytes.resize(MAX_CONTROL_BYTES, b' ');
    valid.validate_result_json(&bytes).unwrap();
    bytes.push(b' ');
    assert_eq!(
        valid.validate_result_json(&bytes).unwrap_err().code,
        ContractErrorCode::LimitExceeded
    );
    let id = compute_offload::contracts::OperationId::new("extract").unwrap();
    let mut nested = Value::Null;
    for _ in 0..MAX_JSON_DEPTH - 1 {
        nested = json!([nested]);
    }
    let mut value = json!({"nested":nested});
    valid.validate_resolved_input(&id, &value).unwrap();
    value = json!({"nested":value});
    assert_eq!(
        valid.validate_resolved_input(&id, &value).unwrap_err().code,
        ContractErrorCode::LimitExceeded
    );
}

#[test]
fn wire_sets_reject_duplicates_instead_of_silently_normalizing() {
    for pointer in [
        "/plan/operations/0/capabilities",
        "/operators/0/effects",
        "/operators/0/required_capabilities",
        "/plan/fragments/0/operations",
        "/plan/fragments/0/materialized_outputs",
    ] {
        let mut wire = request();
        let values = wire.pointer_mut(pointer).unwrap().as_array_mut().unwrap();
        values.push(values[0].clone());
        reject(&wire, ContractErrorCode::Malformed);
    }
}

#[test]
fn scalar_values_and_absent_results_have_distinct_lineage_rules() {
    let mut wire = request();
    wire["plan"]["schemas"][1]["document"] = json!(true);
    wire["plan"]["operations"][0]["output_shape"] = json!("scalar");
    let scalar_plan = plan(&wire);
    let mut output = result_wire();
    output["lineage"][0]["pointer"] = json!("");
    for value in [Value::Null, json!(false), json!(0)] {
        output["outcome"]["value"] = value.clone();
        let accepted = scalar_plan
            .validate_result_json(&serde_json::to_vec(&output).unwrap())
            .unwrap();
        assert_eq!(accepted.outcome.value(), Some(&value));
    }
    wire["plan"]["operations"][0]["output_shape"] = json!("rows");
    result_error(&plan(&wire), &output, ContractErrorCode::SchemaViolation);
    output["outcome"] = json!({"status":"failed","reason":"worker failed"});
    result_error(&scalar_plan, &output, ContractErrorCode::InvalidLineage);
}

#[test]
fn typed_values_enforce_the_same_byte_bound_as_wire_values() {
    use compute_offload::contracts::{OperationId, MAX_CONTROL_BYTES};
    let valid = plan(&request());
    let id = OperationId::new("extract").unwrap();
    let overhead = serde_json::to_vec(&json!({"blob":""})).unwrap().len();
    let mut value = json!({"blob":"x".repeat(MAX_CONTROL_BYTES-overhead)});
    valid.validate_resolved_input(&id, &value).unwrap();
    value["blob"] = json!("x".repeat(MAX_CONTROL_BYTES - overhead + 1));
    assert_eq!(
        valid.validate_resolved_input(&id, &value).unwrap_err().code,
        ContractErrorCode::LimitExceeded
    );
}

#[test]
fn operation_limits_are_inclusive_and_empty_plans_are_refused() {
    use compute_offload::contracts::MAX_OPERATIONS;
    let mut wire = request();
    wire["plan"]["fragments"] = json!([]);
    let template = wire["plan"]["operations"][0].clone();
    wire["plan"]["operations"] = json!([]);
    reject(&wire, ContractErrorCode::LimitExceeded);
    for index in 0..MAX_OPERATIONS {
        let mut operation = template.clone();
        operation["id"] = json!(format!("op-{index}"));
        operation["output_relation"]["id"] = json!(format!("result-{index}"));
        wire["plan"]["operations"]
            .as_array_mut()
            .unwrap()
            .push(operation);
    }
    assert_eq!(plan(&wire).operation_order().len(), MAX_OPERATIONS);
    wire["plan"]["operations"]
        .as_array_mut()
        .unwrap()
        .push(template);
    reject(&wire, ContractErrorCode::LimitExceeded);
}

#[test]
fn local_schema_references_and_declared_draft_work_without_retrieval() {
    let mut wire = request();
    wire["plan"]["schemas"][0]["document"] = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "$defs":{"input":{"type":"object"}},"$ref":"#/$defs/input"});
    plan(&wire);
    let descriptor = wire["operators"][0].clone();
    wire["operators"].as_array_mut().unwrap().push(descriptor);
    reject(&wire, ContractErrorCode::DuplicateIdentity);
}

#[test]
fn internal_fragment_dependencies_need_only_the_boundary_output_materialized() {
    let mut wire = request();
    add_consumer(&mut wire, "consume", "extract");
    wire["plan"]["fragments"][0]["operations"] = json!(["extract", "consume"]);
    wire["plan"]["fragments"][0]["materialized_outputs"] = json!(["consume"]);
    assert_eq!(plan(&wire).operation_order().len(), 2);
    let mut duplicate = wire["plan"]["fragments"][0].clone();
    duplicate["id"] = json!("other-fragment");
    wire["plan"]["fragments"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    reject(&wire, ContractErrorCode::DuplicateIdentity);
}

#[test]
fn candidate_coverage_counts_cannot_exceed_the_known_total() {
    let valid = plan(&request());
    let mut output = result_wire();
    output["coverage"]["evaluated"] = json!(10);
    valid
        .validate_result_json(&serde_json::to_vec(&output).unwrap())
        .unwrap();
    output["coverage"]["evaluated"] = json!(11);
    result_error(&valid, &output, ContractErrorCode::InvalidCoverage);
}
