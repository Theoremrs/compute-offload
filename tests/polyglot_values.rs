//! CO-POLY-02 cross-language value conformance: one declaration, two implementation
//! languages, one neutral result contract. Needs Python, so it is ignored by default:
//!
//! ```sh
//! cargo test --locked --no-default-features --test polyglot_values -- --ignored
//! # another interpreter: OFFLOAD_POLYGLOT_PYTHON=/path/to/python3 cargo test ...
//! ```
//!
//! The non-Rust half is `tests/polyglot_value_host.py`, started as a real subprocess. It
//! shares no code, parser or arithmetic with this crate and is not a second model of the
//! profile: the declared bounds, the exact-text spelling and every expectation live here,
//! and the driver receives what it needs as data. It owns what this side cannot supply -
//! an independent check of the values, and the contract bytes.
//!
//! Demonstrated, narrowly: the selected exact values - an integer past the IEEE-754
//! exact-integer range, a fraction with no finite decimal spelling, and a fixed-scale
//! report of one - come out of the Rust core identical to the Python host's `Fraction`
//! arithmetic, and that report's properties hold whoever produced it, so they test the
//! value rather than one rounding rule. Such a value cannot travel as a generic JSON
//! number: the driver records every number literal on the core's wire text, this file
//! asserts only declared non-exact slots carry one, and the driver states the text a
//! double would rename the large value to. The neutral contract then preserves what the
//! host authors - computed exact text, an explicit null, an omitted field, `false`,
//! "0", an empty sequence, free text outside ASCII - and refuses a generic number in a
//! declared exact slot.
//!
//! Axes with no shared declared contract here stay out rather than being normalized or
//! given a wire model: temporal semantics, non-finite values, unit algebra, rounding ties,
//! declaration hashing, collection ordering and relational lowering. No case declares a
//! unit or lands on a tie, so none reaches them. This is a value-conformance slice of
//! acceptance case T21, not full cross-language conformance.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use compute_offload::contracts::{validate_json, ContractErrorCode};
use compute_offload::numeric::calculate;
use serde_json::{json, Value};
use wait_timeout::ChildExt;

const HOST_SCRIPT: &str = "tests/polyglot_value_host.py";
const PROTOCOL: &str = "co-poly-02-v1";
const HOST_TIMEOUT: Duration = Duration::from_secs(60);
/// The exact-text spelling, declared once here and used as the output schema's pattern,
/// so the contract enforces what the profile reports.
const EXACT_TEXT: &str = r"^(0|-?[1-9][0-9]*|-?[1-9][0-9]*/[1-9][0-9]*)$";
/// Free text in a declared field: accents, an em dash, CJK and an astral code point.
const UNICODE_NOTE: &str = "caf\u{e9} \u{2014} \u{65e5}\u{672c}\u{8a9e} \u{1f600}";
/// The only slots a profile result may carry as JSON numbers. A number elsewhere would
/// mean an exact value left its declared text form.
const NUMBER_SLOTS: [&str; 5] = ["scale", "semantics_version", "length", "mass", "time"];

/// The selected values. Each carries the empty unit map and declares no output unit, so
/// none reaches unit algebra, and none lands on a rounding tie.
fn cases() -> Vec<(&'static str, Value)> {
    let exact = json!({"kind": "exact"});
    let quarters = json!({"kind": "bounded_decimal", "scale": 4, "rounding": "half_even"});
    let scalar = |text: &str| json!({"state": "value", "value": text, "unit": {}});
    let declaration = |operation: &str, lhs: &str, rhs: &str, representation: &Value| {
        json!({"profile": "rational_si_units_v1", "representation": representation,
               "operation": operation, "lhs": scalar(lhs), "rhs": scalar(rhs)})
    };
    vec![
        (
            "large_integer",
            declaration("add", "9007199254740992", "1", &exact),
        ),
        ("fraction", declaration("divide", "1", "3", &exact)),
        ("fixed_scale", declaration("divide", "1", "3", &quarters)),
    ]
}

/// The neutral plan. Its output schema is what gives null, an omission, `false`, zero and
/// an empty sequence a declared meaning, and what makes exact text a pattern the contract
/// itself enforces.
fn plan() -> Value {
    let handle = json!({"id": "amounts_in", "scope": "polyglot", "snapshot": "snap-0",
                        "adapter": "python-host", "schema": "handle"});
    let relation = json!({"id": "out", "scope": "polyglot", "snapshot": "snap-1",
                          "adapter": "python-host", "schema": "amounts"});
    json!({"plan": {
        "version": "1",
        "identity": {"run": "run-polyglot", "plan": "plan-polyglot", "revision": 1},
        "scope": "polyglot",
        "schemas": [{"id": "handle", "document": {"type": "object"}},
                    {"id": "amounts", "document": {
                        "type": "array",
                        "items": {"type": "object",
                                  "properties": {"amount": {"type": "string", "pattern": EXACT_TEXT},
                                                 "note": {"type": ["string", "null"]},
                                                 "flag": {"type": "boolean"}},
                                  "required": ["amount"], "additionalProperties": false}}}],
        "sources": [], "relations": [handle],
        "operations": [{"id": "amounts_check",
            "operator": {"namespace": "compute_offload", "name": "cross_language_values", "version": 1},
            "input": handle, "input_schema": "handle", "output_schema": "amounts",
            "output_relation": relation, "output_shape": "rows", "parameters": {},
            "dependencies": [], "effect": "scoped_read", "capabilities": [],
            "quality": {"mode": "exploratory"}, "coverage": "full"}],
        "fragments": []
    },
    "operators": [{
        "operator": {"namespace": "compute_offload", "name": "cross_language_values", "version": 1},
        "parameter_schema": {"type": "object", "additionalProperties": false},
        "effects": ["scoped_read"], "required_capabilities": []}]})
}

/// The contract fields the driver carries into every envelope, read back out of the plan
/// above rather than restated, plus the report identity a plan alone does not carry.
fn contract(plan: &Value) -> Value {
    let operation = &plan["plan"]["operations"][0];
    json!({"version": plan["plan"]["version"], "plan": plan["plan"]["identity"],
           "operation": operation["id"],
           "backend": {"id": "python-stdlib-host", "version": "rev-1"},
           "output_schema": operation["output_schema"],
           "relation": operation["output_relation"],
           "evidence": ["exact_computation"],
           "coverage_scope": operation["coverage"],
           "receipts": ["receipt-polyglot-1"]})
}

/// The rows the non-Rust host is asked to author. `note: null` is an explicit null, an
/// absent key an omission, `{"number": ..}` a generic JSON number, and `{"case": ..}` an
/// amount the host must reach by its own arithmetic. This one table is both request and
/// expectation, resolved here against the core's own results.
fn authored_rows() -> Value {
    json!([{"id": "typed_values", "invocation": "inv-typed", "rows": [
                {"amount": {"case": "large_integer", "slot": "exact"}, "note": null, "flag": false},
                {"amount": {"case": "fraction", "slot": "exact"}, "note": UNICODE_NOTE},
                {"amount": {"text": "0"}}]},
            {"id": "empty_sequence", "invocation": "inv-empty", "rows": []},
            {"id": "generic_number", "invocation": "inv-generic",
             "rows": [{"amount": {"number": "9007199254740993"}}]}])
}

fn by_id(list: &Value, id: &str) -> Value {
    list.as_array()
        .expect("the driver returns a list")
        .iter()
        .find(|entry| entry["id"] == json!(id))
        .unwrap_or_else(|| panic!("the driver reported no entry for {id}"))
        .clone()
}

/// Start the committed driver, hand it one request, read one response.
fn run_host(payload: &Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join(HOST_SCRIPT);
    let interpreter = std::env::var("OFFLOAD_POLYGLOT_PYTHON").unwrap_or_else(|_| "python3".into());
    let mut child = Command::new(&interpreter)
        .arg("-B")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| {
            panic!(
                "could not start {} with {interpreter}: {error}",
                script.display()
            )
        });
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(&serde_json::to_vec(payload).expect("a fixture request is portable"))
        .expect("write the fixture request");
    drop(child.stdin.take());
    if child
        .wait_timeout(HOST_TIMEOUT)
        .expect("wait for the driver")
        .is_none()
    {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the driver did not finish within {HOST_TIMEOUT:?}");
    }
    let output = child.wait_with_output().expect("collect the driver output");
    let stdout = String::from_utf8(output.stdout).expect("the driver writes UTF-8");
    assert!(
        output.status.success(),
        "the non-Rust host failed: {stdout} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let host: Value = serde_json::from_str(&stdout).expect("the driver response is JSON");
    assert_eq!(
        host["protocol"],
        json!(PROTOCOL),
        "the driver answers its protocol"
    );
    host
}

#[test]
#[ignore = "starts a Python subprocess; run the command in this file's header"]
fn a_python_host_checks_exact_values_and_authors_a_neutral_result() {
    let plan_wire = plan();
    let records: Value = cases()
        .iter()
        .map(|(id, declaration)| {
            (
                (*id).to_string(),
                serde_json::to_value(calculate(declaration)).expect("a calculation is portable"),
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    let host = run_host(&json!({
        "protocol": PROTOCOL,
        "cases": cases().iter().map(|(id, declaration)| json!({
            "id": id, "declaration": declaration,
            // The core's own wire text, so the driver audits bytes, not a Rust value.
            "core_result": serde_json::to_string(&records[id]).expect("portable")}))
            .collect::<Vec<_>>(),
        "contract": contract(&plan_wire),
        "envelopes": authored_rows()}));

    // One declaration, two languages: the same exact text, reached by the host's own
    // `Fraction` arithmetic, with no number where the profile declares a value as text.
    for (id, record) in records.as_object().expect("one record per case") {
        let oracle = by_id(&host["oracle"], id);
        assert_eq!(record["status"], json!("evaluated"), "{id}: {record}");
        assert!(
            record["exact"].is_string(),
            "{id}: an exact value is not text: {record}"
        );
        assert_eq!(
            oracle["exact"], record["exact"],
            "{id}: the two languages read one declaration differently"
        );
        assert_eq!(
            oracle["core_exact"], record["exact"],
            "{id}: the driver misread the wire"
        );
        for number in oracle["numbers"].as_array().expect("a number list") {
            let leaf = number["path"]
                .as_str()
                .expect("a path")
                .rsplit('/')
                .next()
                .expect("a leaf");
            assert!(
                NUMBER_SLOTS.contains(&leaf),
                "{id}: {} is a JSON number at {}, which the profile declares as text",
                number["literal"],
                number["path"]
            );
        }
    }

    // The fixed-scale report, checked by properties rather than by a second rounding rule.
    let report = by_id(&host["oracle"], "fixed_scale")["report"].clone();
    assert_eq!(report["scale"], json!(4), "{report}");
    assert_eq!(report["decimal"], json!("0.3333"), "{report}");
    for check in ["recovers_exact", "digits_declared", "within_half_unit"] {
        assert_eq!(
            report[check],
            json!(true),
            "a bounded report's {check} does not hold: {report}"
        );
    }
    // What a generic number would have cost, stated by the non-Rust host.
    let large = by_id(&host["oracle"], "large_integer");
    assert_eq!(large["exact"], json!("9007199254740993"));
    // 2^53 + 1 is the first integer a binary64 cannot hold; Python's own
    // float() rounds it down to 2^53, and that rename is what is reported.
    assert_eq!(
        large["double"],
        json!("9007199254740992.0"),
        "no double rename reported for a value past the exact-integer range: {large}"
    );
    assert_eq!(
        by_id(&host["oracle"], "fraction")["double"],
        Value::Null,
        "a fraction is not an integer a double would rename"
    );

    // The neutral contract, fed by bytes this non-Rust host wrote.
    let validated = validate_json(&serde_json::to_vec(&plan_wire).expect("portable"))
        .expect("the fixture declares a valid neutral plan");
    for authored in authored_rows().as_array().expect("a list") {
        let id = authored["id"].as_str().expect("an envelope id");
        let bytes = by_id(&host["envelopes"], id)["bytes"]
            .as_str()
            .expect("bytes")
            .to_owned();
        let specs = authored["rows"].as_array().expect("rows");
        if id == "generic_number" {
            let rejection = validated
                .validate_result_json(bytes.as_bytes())
                .expect_err("the contract admitted a generic number where text is declared");
            assert_eq!(
                rejection.code,
                ContractErrorCode::SchemaViolation,
                "{id}: refused as {:?} at {}",
                rejection.code,
                rejection.path
            );
            continue;
        }
        let accepted = match validated.validate_result_json(bytes.as_bytes()) {
            Ok(accepted) => accepted,
            Err(error) => panic!("{id}: the contract refused a value it declares: {error}"),
        };
        let value = accepted.outcome.value().expect("a value");
        let rows = value.as_array().expect("rows");
        assert_eq!(rows.len(), specs.len(), "{id}: a row was lost or invented");
        for (spec, row) in specs.iter().zip(rows) {
            let expected = match spec["amount"]["text"].as_str() {
                Some(declared) => json!(declared),
                None => {
                    json!(records[spec["amount"]["case"].as_str().expect("a named case")]["exact"])
                }
            };
            assert_eq!(
                row["amount"], expected,
                "{id}: exact text did not survive the contract"
            );
            assert!(
                row["amount"].is_string(),
                "{id}: an amount became a number: {row}"
            );
            for field in ["note", "flag"] {
                // Compare presence, not just value: indexing a missing key yields Null,
                // which would make an omission look like an explicit null.
                let kept = row.as_object().expect("a row").get(field);
                match spec.get(field) {
                    None => assert!(
                        kept.is_none(),
                        "{id}: an omitted {field} gained a value: {row}"
                    ),
                    Some(value) => assert_eq!(
                        kept,
                        Some(value),
                        "{id}: an explicit {field} was lost or normalized: {row}"
                    ),
                }
            }
        }
        if specs.is_empty() {
            assert_eq!(
                accepted.coverage.evaluated, 0,
                "{id}: an empty result is not complete"
            );
            assert_eq!(accepted.coverage.total, Some(0), "{id}");
        }
    }
}
