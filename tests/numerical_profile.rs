//! Public-entry tests for the first general numerical profile, from architecture
//! §12 (`CO-NUM-01`, acceptance case `T29`).
//!
//! Every assertion is reached through the module's public entries: `calculate`
//! for the host-facing wire form and `Request::evaluate` for a typed Rust host.
//! Results are compared as canonical exact text, so no assertion depends on a
//! floating-point value, a clock or a process.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use compute_offload::numeric::{
    calculate, BinaryOp, Calculation, Dimension, Evaluated, Operand, Profile, Refusal,
    Representation, Request, Rounding, UnitDecl, MAX_DECIMAL_SCALE, MAX_UNIT_EXPONENT,
    MAX_UNIT_FACTORS,
};
use serde_json::{json, Value};

const PROFILE: &str = "rational_si_units_v1";

fn exact() -> Value {
    json!({"kind": "exact"})
}

fn bounded(scale: u32, rounding: Rounding) -> Value {
    json!({"kind": "bounded_decimal", "scale": scale, "rounding": rounding})
}

fn units(factors: &[(&str, i8)]) -> Value {
    let mut unit = serde_json::Map::new();
    for (symbol, exponent) in factors {
        unit.insert((*symbol).to_string(), json!(*exponent));
    }
    Value::Object(unit)
}

fn unit_map(factors: &[(&str, i8)]) -> BTreeMap<String, i8> {
    factors
        .iter()
        .map(|(symbol, exponent)| ((*symbol).to_string(), *exponent))
        .collect()
}

fn value(text: &str, factors: &[(&str, i8)]) -> Value {
    json!({"state": "value", "value": text, "unit": units(factors)})
}

fn missing() -> Value {
    json!({"state": "missing"})
}

fn errored(detail: &str) -> Value {
    json!({"state": "error", "detail": detail})
}

fn request(operation: BinaryOp, lhs: Value, rhs: Value, representation: Value) -> Value {
    json!({
        "profile": PROFILE,
        "representation": representation,
        "operation": operation,
        "lhs": lhs,
        "rhs": rhs,
    })
}

fn with_output(mut request: Value, factors: &[(&str, i8)]) -> Value {
    request["output_unit"] = json!(units(factors));
    request
}

/// A scalar in the admitted template: `lhs op rhs` with dimensionless operands.
fn scalar(operation: BinaryOp, lhs: &str, rhs: &str, representation: Value) -> Value {
    request(operation, value(lhs, &[]), value(rhs, &[]), representation)
}

/// Runs the public wire entry and locks the invariants that hold for every result.
fn calculate_checked(request: Value) -> Calculation {
    let calculation = calculate(&request);
    let record = serde_json::to_value(&calculation).expect("a profile result is a portable record");
    match &calculation {
        Calculation::Evaluated(_) => {
            assert_eq!(record["status"], "evaluated", "{record}");
            let hash = record["identity"]["hash"]
                .as_str()
                .expect("an identity hash");
            assert!(hash.starts_with("sha256:"), "{hash}");
            assert_eq!(record["identity"]["profile"], PROFILE);
            assert_eq!(
                record["identity"]["implementation"],
                env!("CARGO_PKG_VERSION")
            );
        }
        Calculation::Refused { .. } => {
            assert_eq!(record["status"], "refused", "{record}");
            assert!(
                record.get("exact").is_none(),
                "a refusal carries no value: {record}"
            );
            assert!(record.get("reported").is_none(), "{record}");
            assert!(
                record["reason"].as_str().is_some_and(|r| !r.is_empty()),
                "{record}"
            );
            assert!(
                record["detail"].as_str().is_some_and(|d| !d.is_empty()),
                "{record}"
            );
        }
    }
    calculation
}

fn evaluated(request: Value) -> Evaluated {
    match calculate_checked(request) {
        Calculation::Evaluated(evaluated) => evaluated,
        Calculation::Refused { reason, detail, .. } => {
            panic!("expected an evaluated result, refused with {reason:?}: {detail}")
        }
    }
}

fn refused(request: Value) -> (Option<String>, Refusal, String) {
    match calculate_checked(request) {
        Calculation::Refused {
            identity,
            reason,
            detail,
        } => (identity.map(|identity| identity.hash), reason, detail),
        Calculation::Evaluated(_) => panic!("expected a refusal, evaluated instead"),
    }
}

fn refusal_of(request: Value) -> Refusal {
    refused(request).1
}

#[test]
fn exact_rational_division_carries_declared_units_into_a_declared_output_unit() {
    // 175 km in 3 h is 58 1/3 km/h, kept as an exact ratio rather than 58.333...
    let speed = evaluated(with_output(
        request(
            BinaryOp::Divide,
            value("175", &[("km", 1)]),
            value("3", &[("h", 1)]),
            exact(),
        ),
        &[("km", 1), ("h", -1)],
    ));
    assert_eq!(speed.exact, "175/3");
    assert_eq!(
        speed.dimension,
        Dimension {
            length: 1,
            mass: 0,
            time: -1
        }
    );
    assert_eq!(speed.unit.0, unit_map(&[("km", 1), ("h", -1)]));
    assert!(speed.reported.is_none());
    assert_eq!(
        speed.evidence,
        compute_offload::contracts::EvidenceClass::ExactComputation
    );
    assert_eq!(speed.identity.semantics_version, 1);
    assert_eq!(speed.identity.profile, PROFILE);

    // The same physical quantity in base units is the same problem expressed
    // differently, so both the value text and the problem identity change.
    let base = evaluated(with_output(
        request(
            BinaryOp::Divide,
            value("175", &[("km", 1)]),
            value("3", &[("h", 1)]),
            exact(),
        ),
        &[("m", 1), ("s", -1)],
    ));
    assert_eq!(base.exact, "875/54");
    assert_eq!(base.dimension, speed.dimension);
    assert_ne!(base.identity.hash, speed.identity.hash);
}

#[test]
fn addition_across_metric_prefixes_uses_exact_scale_factors() {
    let in_lhs_unit = evaluated(request(
        BinaryOp::Add,
        value("1", &[("km", 1)]),
        value("500", &[("m", 1)]),
        exact(),
    ));
    assert_eq!(in_lhs_unit.exact, "3/2");
    assert_eq!(in_lhs_unit.unit.0, unit_map(&[("km", 1)]));
    assert_eq!(
        in_lhs_unit.dimension,
        Dimension {
            length: 1,
            mass: 0,
            time: 0
        }
    );

    let in_base = evaluated(with_output(
        request(
            BinaryOp::Add,
            value("1", &[("km", 1)]),
            value("500", &[("m", 1)]),
            exact(),
        ),
        &[("m", 1)],
    ));
    assert_eq!(in_base.exact, "1500");

    // Subtraction is its own operation, not a second addition: order matters and
    // the result keeps the left operand's unit.
    let shortfall = evaluated(request(
        BinaryOp::Subtract,
        value("1", &[("km", 1)]),
        value("500", &[("m", 1)]),
        exact(),
    ));
    assert_eq!(shortfall.exact, "1/2");
    assert_eq!(shortfall.unit.0, unit_map(&[("km", 1)]));
    let negative = evaluated(request(
        BinaryOp::Subtract,
        value("500", &[("m", 1)]),
        value("1", &[("km", 1)]),
        exact(),
    ));
    // The reporting unit follows the left operand, so this is -500 m, not -1/2 km.
    assert_eq!(negative.exact, "-500");
    assert_eq!(negative.unit.0, unit_map(&[("m", 1)]));
    // Subtraction needs one dimension too.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Subtract,
            value("1", &[("m", 1)]),
            value("1", &[("s", 1)]),
            exact(),
        )),
        Refusal::IncompatibleUnits
    );
}

#[test]
fn bounded_decimal_reports_the_rounded_value_and_its_exact_residual() {
    let cases: [(&str, u32, Rounding, &str, &str); 14] = [
        ("175/3", 2, Rounding::HalfEven, "58.33", "1/300"),
        ("1/3", 4, Rounding::HalfEven, "0.3333", "1/30000"),
        ("-1/3", 4, Rounding::HalfEven, "-0.3333", "-1/30000"),
        ("1/3", 1, Rounding::HalfEven, "0.3", "1/30"),
        ("1/2", 0, Rounding::HalfUp, "1", "-1/2"),
        ("1/2", 0, Rounding::HalfEven, "0", "1/2"),
        ("-1/2", 0, Rounding::HalfUp, "-1", "1/2"),
        ("-1/2", 0, Rounding::HalfEven, "0", "-1/2"),
        ("5/2", 0, Rounding::HalfUp, "3", "-1/2"),
        ("5/2", 0, Rounding::HalfEven, "2", "1/2"),
        ("-5/2", 0, Rounding::HalfEven, "-2", "-1/2"),
        ("3/2", 1, Rounding::HalfEven, "1.5", "0"),
        // A rounded-away-from-zero tie must not print a signed zero.
        ("-1/3", 0, Rounding::TowardZero, "0", "-1/3"),
        ("-1/3", 0, Rounding::Down, "-1", "2/3"),
    ];
    for (text, scale, rounding, decimal, residual) in cases {
        let evaluated = evaluated(scalar(BinaryOp::Add, text, "0", bounded(scale, rounding)));
        let reported = evaluated
            .reported
            .expect("a bounded representation reports");
        assert_eq!(reported.decimal, decimal, "{text} @{scale} {rounding:?}");
        assert_eq!(reported.residual, residual, "{text} @{scale} {rounding:?}");
        assert_eq!(reported.scale, scale);
        assert_eq!(reported.rounding, rounding);
    }

    // Directional rules keep their own one-sided bound.
    for (text, rounding, decimal) in [
        ("1/3", Rounding::Up, "0.34"),
        ("1/3", Rounding::Down, "0.33"),
        ("-1/3", Rounding::Up, "-0.33"),
        ("-1/3", Rounding::Down, "-0.34"),
        ("-1/3", Rounding::TowardZero, "-0.33"),
    ] {
        let evaluated = evaluated(scalar(BinaryOp::Add, text, "0", bounded(2, rounding)));
        assert_eq!(
            evaluated.reported.unwrap().decimal,
            decimal,
            "{text} {rounding:?}"
        );
    }
}

#[test]
fn rounding_rules_hold_as_properties_over_the_admitted_domain() {
    let values = [
        "0", "1", "-1", "1/3", "-1/3", "1/2", "-1/2", "5/2", "-5/2", "7/8", "-7/8", "13/4", "-13/4",
    ];
    let rules = [
        Rounding::HalfUp,
        Rounding::HalfEven,
        Rounding::Up,
        Rounding::Down,
        Rounding::TowardZero,
    ];
    for text in values {
        for scale in 0..=3u32 {
            let ulp = Tiny::pow_ten(scale);
            for rounding in rules {
                let evaluated =
                    evaluated(scalar(BinaryOp::Add, text, "0", bounded(scale, rounding)));
                // The exact value is always retained beside the bounded report.
                let exact = Tiny::parse(text)
                    .assert_matches(&evaluated.exact, &format!("{text} {rounding:?}"));
                let reported = evaluated
                    .reported
                    .expect("a bounded representation reports");
                let decimal = Tiny::parse(&reported.decimal);
                let residual = Tiny::parse(&reported.residual);
                // The reported decimal plus the residual is the exact value, so the
                // bound is stated rather than asserted.
                assert_eq!(
                    decimal.add(residual).cmp(&exact),
                    Ordering::Equal,
                    "{text} {rounding:?}"
                );
                let doubled = residual.abs().scale(2);
                match rounding {
                    Rounding::HalfUp | Rounding::HalfEven => {
                        assert!(
                            doubled.cmp(&ulp) != Ordering::Greater,
                            "{text} {rounding:?}"
                        );
                        if doubled.cmp(&ulp) == Ordering::Equal {
                            match rounding {
                                // A tie moves away from zero.
                                Rounding::HalfUp => assert_eq!(
                                    decimal.sign(),
                                    exact.sign(),
                                    "{text} tie {rounding:?}"
                                ),
                                // A tie lands on an even multiple of the ulp.
                                Rounding::HalfEven => assert!(
                                    decimal.scale(10i128.pow(scale)).even_integer(),
                                    "{text} tie {rounding:?}"
                                ),
                                _ => unreachable!(),
                            }
                        }
                    }
                    // Directional rules move at most one step, never a full ulp:
                    // an exact value already on a representable point leaves the
                    // residual at zero, and any move covers strictly less than ulp.
                    Rounding::Up => {
                        assert!(
                            decimal.sub(exact).cmp(&Tiny::ZERO) != Ordering::Less,
                            "{text}"
                        );
                        assert!(decimal.sub(exact).cmp(&ulp) == Ordering::Less, "{text}");
                    }
                    Rounding::Down => {
                        assert!(
                            exact.sub(decimal).cmp(&Tiny::ZERO) != Ordering::Less,
                            "{text}"
                        );
                        assert!(exact.sub(decimal).cmp(&ulp) == Ordering::Less, "{text}");
                    }
                    Rounding::TowardZero => {
                        assert!(residual.abs().cmp(&ulp) == Ordering::Less, "{text}");
                        assert!(
                            decimal.abs().cmp(&exact.abs()) != Ordering::Greater,
                            "{text}"
                        );
                        if decimal.sign() != 0 {
                            assert_eq!(decimal.sign(), exact.sign(), "{text}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn incompatible_units_are_refused_before_any_value_is_reported() {
    let (identity, reason, detail) = refused(request(
        BinaryOp::Add,
        value("1", &[("m", 1)]),
        value("1", &[("s", 1)]),
        exact(),
    ));
    assert_eq!(reason, Refusal::IncompatibleUnits);
    assert!(identity.is_some(), "a declared problem keeps its identity");
    assert!(detail.contains("length"), "{detail}");
    assert!(detail.contains("time"), "{detail}");

    // A declared output unit outside the composed dimension is a conversion
    // request the profile cannot honor.
    assert_eq!(
        refusal_of(with_output(
            request(
                BinaryOp::Divide,
                value("175", &[("km", 1)]),
                value("3", &[("h", 1)]),
                exact(),
            ),
            &[("m", 1)],
        )),
        Refusal::IncompatibleUnits
    );

    // Multiplication composes dimensions instead of refusing them.
    let area = evaluated(with_output(
        request(
            BinaryOp::Multiply,
            value("3", &[("m", 1)]),
            value("4", &[("m", 1)]),
            exact(),
        ),
        &[("m", 2)],
    ));
    assert_eq!(area.exact, "12");
    assert_eq!(
        area.dimension,
        Dimension {
            length: 2,
            mass: 0,
            time: 0
        }
    );
}

#[test]
fn missing_input_and_upstream_failure_stay_distinct_states() {
    let (identity, reason, detail) = refused(request(
        BinaryOp::Add,
        missing(),
        value("500", &[("m", 1)]),
        exact(),
    ));
    assert_eq!(reason, Refusal::MissingOperand);
    assert!(identity.is_some());
    assert!(detail.contains("missing"), "{detail}");

    let (_, reason, detail) = refused(request(
        BinaryOp::Multiply,
        value("2", &[("m", 1)]),
        errored("sensor offline"),
        exact(),
    ));
    assert_eq!(reason, Refusal::InputError);
    assert_eq!(detail, "sensor offline");
}

#[test]
fn unsupported_representations_and_units_are_refused_as_outside_the_profile() {
    for kind in ["floating", "interval"] {
        let (identity, reason, detail) =
            refused(scalar(BinaryOp::Add, "1", "0", json!({"kind": kind})));
        assert_eq!(reason, Refusal::UnsupportedRepresentation, "{kind}");
        assert!(identity.is_some());
        assert!(detail.contains("installed"), "{detail}");
    }
    // A unit outside the closed template is named, not coerced to dimensionless.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            value("1", &[("furlong", 1)]),
            value("1", &[("m", 1)]),
            exact()
        )),
        Refusal::UnsupportedUnit
    );
    // An undeclared representation is a malformed request, not an unsupported one.
    assert_eq!(
        refusal_of(scalar(BinaryOp::Add, "1", "0", json!({"kind": "symbolic"}))),
        Refusal::InvalidRequest
    );
}

#[test]
fn malformed_types_and_undeclared_declarations_are_refused() {
    let good = scalar(BinaryOp::Add, "1", "0", exact());
    let bad: Vec<(&str, Value)> = vec![
        (
            "non-canonical integer",
            json!({"state": "value", "value": "007", "unit": {}}),
        ),
        (
            "signed zero",
            json!({"state": "value", "value": "-0", "unit": {}}),
        ),
        (
            "plus sign",
            json!({"state": "value", "value": "+7", "unit": {}}),
        ),
        (
            "exponent notation",
            json!({"state": "value", "value": "1e3", "unit": {}}),
        ),
        (
            "zero denominator",
            json!({"state": "value", "value": "1/0", "unit": {}}),
        ),
        (
            "negative denominator",
            json!({"state": "value", "value": "1/-2", "unit": {}}),
        ),
        (
            "decimal denominator",
            json!({"state": "value", "value": "1/2.5", "unit": {}}),
        ),
        (
            "empty value",
            json!({"state": "value", "value": "", "unit": {}}),
        ),
        (
            "JSON number instead of canonical text",
            json!({"state": "value", "value": 1.5, "unit": {}}),
        ),
        (
            "unknown operand state",
            json!({"state": "uncertain", "value": "1"}),
        ),
        (
            "zero exponent",
            json!({"state": "value", "value": "1", "unit": {"km": 0}}),
        ),
        (
            "non-ASCII symbol",
            json!({"state": "value", "value": "1", "unit": {"\u{00b5}s": 1}}),
        ),
        (
            "unicode digits",
            json!({"state": "value", "value": "\u{0667}", "unit": {}}),
        ),
    ];
    for (label, operand) in bad {
        let mut request = good.clone();
        request["lhs"] = operand;
        let (identity, reason, detail) = refused(request);
        assert_eq!(reason, Refusal::InvalidRequest, "{label}: {detail}");
        assert!(
            identity.is_none(),
            "{label} never reaches a problem identity"
        );
    }

    // Fields the installed template does not declare are refused rather than ignored,
    // so a tolerance cannot silently become an error bound.
    let mut request = good.clone();
    request["tolerance"] = json!("1/1000");
    assert_eq!(refusal_of(request), Refusal::InvalidRequest);
    for (label, field, value) in [
        ("unknown operation", "operation", json!("power")),
        ("unknown profile", "profile", json!("si_unit_interval_v1")),
        ("missing rhs", "rhs", Value::Null),
        ("missing representation", "representation", Value::Null),
    ] {
        let mut request = good.clone();
        if value.is_null() {
            request.as_object_mut().unwrap().remove(field);
        } else {
            request[field] = value;
        }
        assert_eq!(refusal_of(request), Refusal::InvalidRequest, "{label}");
    }
}

#[test]
fn decimal_input_text_reduces_to_the_canonical_exact_value() {
    for (text, canonical) in [
        ("0.5", "1/2"),
        ("3.25", "13/4"),
        ("-0.5", "-1/2"),
        ("1.0", "1"),
        ("10/4", "5/2"),
        ("-10/4", "-5/2"),
        ("0", "0"),
        ("1/3", "1/3"),
        // A fixed-scale zero is what a bounded report emits, so it reads back as
        // the value it states rather than as a redundant spelling.
        ("0.0", "0"),
        (
            "-170141183460469231731687303715884105728",
            "-170141183460469231731687303715884105728",
        ),
    ] {
        let evaluated = evaluated(scalar(BinaryOp::Add, text, "0", exact()));
        assert_eq!(evaluated.exact, canonical, "{text}");
    }

    // One canonical spelling per value, so identity and reporting stay
    // single-valued. An unsigned zero with trailing fractional zeros is admitted
    // by the rule above; a *signed* zero states no value and is always refused.
    for text in [
        "-0", "0/1", "0/5", "00", "007", ".5", "5.", "1/2/3", "1/02", "1//2", "--1", "1e3", "٧",
    ] {
        assert_eq!(
            refusal_of(scalar(BinaryOp::Add, text, "0", exact())),
            Refusal::InvalidRequest,
            "{text:?}"
        );
    }
}

#[test]
fn a_stored_result_round_trips_without_losing_its_bound() {
    // The declared precision has to survive transfer: a host that records a
    // result and reads it back sees the same exact value, the same residual and
    // the same problem identity, rather than a re-rounded approximation.
    let evaluated = evaluated(scalar(
        BinaryOp::Divide,
        "175",
        "3",
        bounded(4, Rounding::HalfEven),
    ));
    let record = serde_json::to_value(&evaluated).expect("a profile result is portable");
    let reread: Evaluated =
        serde_json::from_value(record.clone()).expect("a stored result reads back");
    assert_eq!(reread, evaluated);
    assert_eq!(reread.identity.hash, evaluated.identity.hash);

    // The report is the exact value plus a stated residual, not a lossy float:
    // decimal and residual reconstitute the kept value from the record alone.
    let reported = reread.reported.expect("a bounded representation reports");
    let decimal = Tiny::parse(&reported.decimal);
    let residual = Tiny::parse(&reported.residual);
    let kept = Tiny::parse(&reread.exact);
    assert_eq!(
        decimal.add(residual).cmp(&kept),
        Ordering::Equal,
        "{record}"
    );
    // A JSON number would have lost the bound, so the record keeps exact text.
    assert!(record["exact"].is_string(), "{record}");
    assert!(record["reported"]["decimal"].is_string(), "{record}");
    assert!(record["reported"]["residual"].is_string(), "{record}");

    let Calculation::Refused {
        identity,
        reason,
        detail,
    } = calculate(&scalar(
        BinaryOp::Divide,
        "1",
        "0",
        bounded(4, Rounding::HalfEven),
    ))
    else {
        panic!("a zero divisor must not evaluate");
    };
    let stored = serde_json::to_value(Calculation::Refused {
        identity: identity.clone(),
        reason,
        detail: detail.clone(),
    })
    .expect("a refusal is portable");
    let reread: Calculation = serde_json::from_value(stored).expect("a stored refusal reads back");
    assert_eq!(
        reread,
        Calculation::Refused {
            identity,
            reason,
            detail
        }
    );
}

#[test]
fn a_declared_reporting_unit_is_not_judged_by_the_implicit_unit_it_replaces() {
    // Composing `m^6 * m^6` would need `m^12`, past the declared exponent bound,
    // so the same request without an output unit is refused as Overflow. Once the
    // host declares the reporting unit, that implicit composition is discarded
    // and must not decide the outcome.
    let rescued = evaluated(with_output(
        request(
            BinaryOp::Multiply,
            value("1", &[("m", MAX_UNIT_EXPONENT)]),
            value("1", &[("m", MAX_UNIT_EXPONENT)]),
            exact(),
        ),
        &[("m", MAX_UNIT_EXPONENT), ("km", MAX_UNIT_EXPONENT)],
    ));
    assert_eq!(rescued.exact, "1/1000000000000000000");
    assert_eq!(
        rescued.dimension,
        Dimension {
            length: 12,
            mass: 0,
            time: 0
        }
    );
    assert_eq!(
        rescued.unit.0,
        unit_map(&[("m", MAX_UNIT_EXPONENT), ("km", MAX_UNIT_EXPONENT)])
    );

    // The factor-count bound behaves the same way: eight operand factors plus a
    // disjoint ninth cannot compose, but a declared output inside the bound
    // reports the result.
    let crowded = [
        ("m", 1),
        ("kg", 1),
        ("s", 1),
        ("L", 1),
        ("cm", 1),
        ("mm", 1),
        ("g", 1),
        ("mg", 1),
    ];
    let divided = evaluated(with_output(
        request(
            BinaryOp::Divide,
            value("1", &crowded),
            value("1", &[("h", 1)]),
            exact(),
        ),
        &[("m", 6), ("kg", 3)],
    ));
    assert_eq!(divided.exact, "1/360000000000000000000");
    assert_eq!(
        divided.dimension,
        Dimension {
            length: 6,
            mass: 3,
            time: 0
        }
    );

    // A declared output unit is still held to its own bounds and its own dimension.
    assert_eq!(
        refusal_of(with_output(
            request(
                BinaryOp::Multiply,
                value("1", &[("m", MAX_UNIT_EXPONENT)]),
                value("1", &[("m", MAX_UNIT_EXPONENT)]),
                exact(),
            ),
            &[
                ("m", MAX_UNIT_EXPONENT),
                ("km", MAX_UNIT_EXPONENT),
                ("cm", MAX_UNIT_EXPONENT),
                ("mm", MAX_UNIT_EXPONENT),
                ("s", 1),
                ("kg", 1),
                ("g", 1),
                ("h", 1),
                ("t", 1)
            ],
        )),
        Refusal::InvalidRequest
    );
    assert_eq!(
        refusal_of(with_output(
            request(
                BinaryOp::Multiply,
                value("1", &[("m", MAX_UNIT_EXPONENT)]),
                value("1", &[("m", MAX_UNIT_EXPONENT)]),
                exact(),
            ),
            &[("m", 11), ("km", 1)],
        )),
        Refusal::InvalidRequest
    );
    assert_eq!(
        refusal_of(with_output(
            request(
                BinaryOp::Multiply,
                value("1", &[("m", MAX_UNIT_EXPONENT)]),
                value("1", &[("m", MAX_UNIT_EXPONENT)]),
                exact(),
            ),
            &[("m", 6), ("km", 5)],
        )),
        Refusal::IncompatibleUnits
    );
}

#[test]
fn trailing_fractional_zeros_state_no_value_and_never_fake_a_domain_breach() {
    // A long zero fraction is not a scale claim: its canonical form is a plain
    // integer well inside the domain, so assembling the whole digit run would
    // report an overflow the declared value never had.
    let zeros = "0".repeat(40);
    for (text, canonical) in [
        (format!("1.{zeros}"), "1"),
        (format!("-7.{zeros}"), "-7"),
        ("1.500".to_string(), "3/2"),
        ("0.000".to_string(), "0"),
        ("12.3400".to_string(), "617/50"),
    ] {
        let evaluated = evaluated(scalar(BinaryOp::Add, &text, "0", exact()));
        assert_eq!(evaluated.exact, canonical, "{text}");
    }

    // One value, one identity, whatever trailing zeros a host spells.
    let plain = evaluated(scalar(BinaryOp::Add, "12.34", "0", exact()));
    let padded = evaluated(scalar(BinaryOp::Add, "12.3400000", "0", exact()));
    assert_eq!(plain.identity.hash, padded.identity.hash);

    // Trimming cannot turn a breach into a value: an oversized integer part or a
    // significant fraction beyond the domain still refuses.
    let huge = "9".repeat(40);
    for text in [huge.clone(), format!("{huge}.5"), format!("1.{huge}5")] {
        let (_, reason, detail) = refused(scalar(BinaryOp::Add, &text, "0", exact()));
        assert_eq!(reason, Refusal::DomainViolation, "{text}");
        assert!(detail.contains("i128"), "{detail}");
    }
}

#[test]
fn an_emitted_fixed_scale_zero_reads_back_as_input() {
    // `bounded_decimal` prints a zero as `0.00` at a nonzero scale, so the
    // profile's own output has to be admissible again or a host could not feed a
    // report back as input to a later calculation.
    let emitted = evaluated(scalar(
        BinaryOp::Add,
        "-1/300",
        "0",
        bounded(2, Rounding::HalfEven),
    ));
    let reported = emitted.reported.expect("a bounded report");
    assert_eq!(reported.decimal, "0.00");
    assert_eq!(reported.residual, "-1/300");

    let readback = evaluated(scalar(BinaryOp::Add, &reported.decimal, "1", exact()));
    assert_eq!(readback.exact, "1");
    for scale in 0..=4u32 {
        let zeros = "0".repeat(scale as usize);
        let zero = match zeros.is_empty() {
            true => "0".to_string(),
            false => format!("0.{zeros}"),
        };
        let evaluated = evaluated(scalar(BinaryOp::Add, &zero, "0", exact()));
        assert_eq!(evaluated.exact, "0", "{zero}");
    }

    // A signed zero states no value either and stays refused, so `0.00` reads
    // back without the profile ever accepting `-0.00`.
    for text in ["-0", "-0.0", "-0.00", "-0.000"] {
        assert_eq!(
            refusal_of(scalar(BinaryOp::Add, text, "0", exact())),
            Refusal::InvalidRequest,
            "{text}"
        );
    }
}

#[test]
fn declared_limits_are_refused_at_the_boundary() {
    let too_many_factors: Vec<(&str, i8)> = [
        ("m", 1),
        ("km", 1),
        ("cm", 1),
        ("mm", 1),
        ("kg", 1),
        ("g", 1),
        ("mg", 1),
        ("s", 1),
        ("min", 1),
    ]
    .into_iter()
    .take(MAX_UNIT_FACTORS + 1)
    .collect();
    assert_eq!(too_many_factors.len(), MAX_UNIT_FACTORS + 1);
    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            value("1", &too_many_factors),
            value("1", &[]),
            exact()
        )),
        Refusal::InvalidRequest
    );

    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            value("1", &[("m", MAX_UNIT_EXPONENT + 1)]),
            value("1", &[]),
            exact()
        )),
        Refusal::InvalidRequest
    );

    // `i8::MIN` has no positive counterpart, so a range test that negates in
    // `i8` would panic here in a checking build and wrap in an optimized one.
    // The signed comparison refuses it as the out-of-range declaration it is.
    for exponent in [i8::MIN, i8::MIN + 1, -(MAX_UNIT_EXPONENT + 1)] {
        assert_eq!(
            refusal_of(request(
                BinaryOp::Add,
                value("1", &[("m", exponent)]),
                value("1", &[]),
                exact()
            )),
            Refusal::InvalidRequest,
            "exponent {exponent}"
        );
    }

    assert_eq!(
        refusal_of(scalar(
            BinaryOp::Add,
            "1",
            "0",
            bounded(MAX_DECIMAL_SCALE + 1, Rounding::HalfEven)
        )),
        Refusal::InvalidRequest
    );

    // An unbounded upstream report is refused instead of entering the record.
    let long_detail = "x".repeat(compute_offload::numeric::MAX_ERROR_DETAIL_BYTES + 1);
    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            errored(&long_detail),
            value("1", &[]),
            exact()
        )),
        Refusal::InvalidRequest
    );

    // The shared control-message bounds still apply to a wire request.
    let mut deep = json!({"state": "value", "value": "1", "unit": {}});
    for _ in 0..compute_offload::contracts::MAX_JSON_DEPTH {
        deep = json!([deep]);
    }
    let mut request = scalar(BinaryOp::Add, "1", "0", exact());
    request["lhs"] = deep;
    assert_eq!(refusal_of(request), Refusal::InvalidRequest);

    let mut request = scalar(BinaryOp::Add, "1", "0", exact());
    request["rhs"] = json!({"state": "value", "value": "1".repeat(compute_offload::contracts::MAX_CONTROL_BYTES + 1), "unit": {}});
    assert_eq!(refusal_of(request), Refusal::InvalidRequest);
}

#[test]
fn overflow_and_domain_breaches_are_refused_without_a_value() {
    let max = "170141183460469231731687303715884105727";
    let min = "-170141183460469231731687303715884105728";

    // The domain edge itself is admitted, so a refusal means a real breach.
    let edge = evaluated(scalar(BinaryOp::Add, max, "0", exact()));
    assert_eq!(edge.exact, max);
    let edge = evaluated(scalar(BinaryOp::Add, min, "0", exact()));
    assert_eq!(edge.exact, min);

    for (label, request) in [
        ("positive add", scalar(BinaryOp::Add, max, "1", exact())),
        ("negative add", scalar(BinaryOp::Add, min, "-1", exact())),
        ("multiply", scalar(BinaryOp::Multiply, max, max, exact())),
        (
            "divide by a tiny ratio",
            scalar(BinaryOp::Divide, max, &format!("1/{max}"), exact()),
        ),
    ] {
        let (identity, reason, detail) = refused(request);
        assert_eq!(reason, Refusal::Overflow, "{label}");
        assert!(identity.is_some(), "{label} keeps its identity");
        assert!(detail.contains("i128"), "{label}: {detail}");
    }

    // A declared unit whose exact scale leaves the bounded domain is refused too.
    let (identity, reason, detail) = refused(request(
        BinaryOp::Multiply,
        value("1", &[("km", MAX_UNIT_EXPONENT), ("h", MAX_UNIT_EXPONENT)]),
        value("1", &[]),
        exact(),
    ));
    assert_eq!(reason, Refusal::Overflow, "{detail}");
    assert!(identity.is_some());

    // A composed exponent past the declared bound is refused, not widened.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Multiply,
            value("1", &[("m", MAX_UNIT_EXPONENT)]),
            value("1", &[("m", MAX_UNIT_EXPONENT)]),
            exact(),
        )),
        Refusal::Overflow
    );

    // The profile never reports a unit its own admission rule would reject, so
    // composing past the factor bound is refused instead of printed oversized.
    let nine_dimensions = [
        ("m", 1),
        ("kg", 1),
        ("s", 1),
        ("L", 1),
        ("cm", 1),
        ("mm", 1),
        ("g", 1),
        ("mg", 1),
        ("min", 1),
    ];
    let (identity, reason, detail) = refused(request(
        BinaryOp::Multiply,
        value("1", &nine_dimensions[..MAX_UNIT_FACTORS]),
        value("1", &nine_dimensions[MAX_UNIT_FACTORS..]),
        exact(),
    ));
    assert_eq!(reason, Refusal::DomainViolation, "{detail}");
    assert!(identity.is_some());
    assert!(detail.contains("unadmissible"), "{detail}");

    // Zero divisors and out-of-domain input text are domain breaches.
    assert_eq!(
        refusal_of(scalar(BinaryOp::Divide, "1", "0", exact())),
        Refusal::DomainViolation
    );
    let (identity, reason, detail) =
        refused(scalar(BinaryOp::Add, &format!("{max}1"), "0", exact()));
    assert_eq!(reason, Refusal::DomainViolation);
    assert!(
        identity.is_none(),
        "an unparseable value never becomes a problem"
    );
    assert!(detail.contains("i128"), "{detail}");
}

#[test]
fn problem_identity_tracks_the_declared_semantics() {
    let speed = request(
        BinaryOp::Divide,
        value("175", &[("km", 1)]),
        value("3", &[("h", 1)]),
        exact(),
    );
    let plain = evaluated(with_output(speed.clone(), &[("km", 1), ("h", -1)]));
    let rounded = evaluated(with_output(
        {
            let mut speed = speed.clone();
            speed["representation"] = bounded(4, Rounding::HalfEven);
            speed
        },
        &[("km", 1), ("h", -1)],
    ));
    assert_ne!(
        plain.identity.hash, rounded.identity.hash,
        "changing the representation changes the problem identity"
    );

    // Equal values spelled differently are one problem; different declarations are not.
    let decimal = evaluated(scalar(BinaryOp::Add, "3.25", "0", exact()));
    let ratio = evaluated(scalar(BinaryOp::Add, "13/4", "0", exact()));
    assert_eq!(decimal.exact, "13/4");
    assert_eq!(decimal.identity.hash, ratio.identity.hash);
    assert_ne!(decimal.identity.hash, plain.identity.hash);

    let multiplied = evaluated(scalar(BinaryOp::Multiply, "13/4", "0", exact()));
    assert_ne!(decimal.identity.hash, multiplied.identity.hash);

    // The identity is stable across calls and survives a refusal.
    let incompatible = request(
        BinaryOp::Add,
        value("1", &[("m", 1)]),
        value("1", &[("s", 1)]),
        exact(),
    );
    let (_, _, first) = refused(incompatible.clone());
    let (_, _, second) = refused(incompatible);
    assert_eq!(first, second);
    assert_eq!(
        plain.identity.hash,
        evaluated(with_output(speed, &[("km", 1), ("h", -1)]))
            .identity
            .hash
    );
}

#[test]
fn refusal_order_follows_the_declared_admission_chain() {
    // A value outside the exact domain is a request defect, reported before the
    // unit template or the representation is consulted.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            value("007", &[("furlong", 1)]),
            value("1", &[]),
            exact()
        )),
        Refusal::InvalidRequest
    );
    // A missing input is reported before unit incompatibility.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            missing(),
            value("1", &[("s", 1)]),
            exact()
        )),
        Refusal::MissingOperand
    );
    // An uninstalled representation is reported before unit incompatibility.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Add,
            value("1", &[("m", 1)]),
            value("1", &[("s", 1)]),
            json!({"kind": "interval"})
        )),
        Refusal::UnsupportedRepresentation
    );
    // An unknown unit symbol is reported before a zero divisor.
    assert_eq!(
        refusal_of(request(
            BinaryOp::Divide,
            value("1", &[("m", 1)]),
            value("0", &[("furlong", 1)]),
            exact()
        )),
        Refusal::UnsupportedUnit
    );
}

#[test]
fn a_typed_host_and_the_wire_entry_produce_one_result() {
    let typed = Request {
        profile: Profile::RationalSiUnitsV1,
        representation: Representation::BoundedDecimal {
            scale: 2,
            rounding: Rounding::HalfEven,
        },
        operation: BinaryOp::Divide,
        lhs: Operand::Value {
            value: "175".into(),
            unit: UnitDecl(BTreeMap::from([("km".into(), 1i8)])),
        },
        rhs: Operand::Value {
            value: "3".into(),
            unit: UnitDecl(BTreeMap::from([("h".into(), 1i8)])),
        },
        output_unit: Some(UnitDecl(BTreeMap::from([
            ("km".into(), 1i8),
            ("h".into(), -1i8),
        ]))),
    };
    let wire = with_output(
        request(
            BinaryOp::Divide,
            value("175", &[("km", 1)]),
            value("3", &[("h", 1)]),
            bounded(2, Rounding::HalfEven),
        ),
        &[("km", 1), ("h", -1)],
    );
    let calculation = typed.evaluate();
    let Calculation::Evaluated(result) = &calculation else {
        panic!("the typed host was refused: {calculation:?}");
    };
    assert_eq!(*result, evaluated(wire));
}

/// A small exact rational used only to check the profile's own claims.
#[derive(Clone, Copy, Debug)]
struct Tiny {
    numer: i128,
    denom: i128,
}

impl Tiny {
    const ZERO: Tiny = Tiny { numer: 0, denom: 1 };

    fn parse(text: &str) -> Tiny {
        let (negative, body) = match text.strip_prefix('-') {
            Some(body) => (true, body),
            None => (false, text),
        };
        let tiny = if let Some((num, den)) = body.split_once('/') {
            Tiny {
                numer: num.parse().expect("test numerator"),
                denom: den.parse().expect("test denominator"),
            }
        } else if let Some((whole, fraction)) = body.split_once('.') {
            let digits = format!("{whole}{fraction}");
            Tiny {
                numer: digits.parse().expect("test digits"),
                denom: 10i128.pow(fraction.len() as u32),
            }
        } else {
            Tiny {
                numer: body.parse().expect("test integer"),
                denom: 1,
            }
        };
        if negative {
            Tiny {
                numer: -tiny.numer,
                denom: tiny.denom,
            }
        } else {
            tiny
        }
    }

    fn pow_ten(scale: u32) -> Tiny {
        Tiny {
            numer: 1,
            denom: 10i128.pow(scale),
        }
    }

    fn assert_matches(self, text: &str, label: &str) -> Tiny {
        let reported = Tiny::parse(text);
        assert_eq!(self.cmp(&reported), Ordering::Equal, "{label}: {text}");
        self
    }

    fn add(self, other: Tiny) -> Tiny {
        Tiny {
            numer: self.numer * other.denom + other.numer * self.denom,
            denom: self.denom * other.denom,
        }
    }

    fn sub(self, other: Tiny) -> Tiny {
        self.add(Tiny {
            numer: -other.numer,
            denom: other.denom,
        })
    }

    fn scale(self, factor: i128) -> Tiny {
        Tiny {
            numer: self.numer * factor,
            denom: self.denom,
        }
    }

    fn abs(self) -> Tiny {
        if self.numer < 0 {
            Tiny {
                numer: -self.numer,
                denom: self.denom,
            }
        } else {
            self
        }
    }

    fn sign(self) -> i8 {
        self.numer.cmp(&0) as i8
    }

    /// True when the value is an even integer, used to check tie-to-even.
    fn even_integer(self) -> bool {
        let quotient = self.numer / self.denom;
        self.numer % self.denom == 0 && quotient % 2 == 0
    }

    fn cmp(self, other: &Tiny) -> Ordering {
        (self.numer * other.denom).cmp(&(other.numer * self.denom))
    }
}
