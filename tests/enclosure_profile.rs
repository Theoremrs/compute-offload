//! Public-entry tests for the rigorous enclosure profile: architecture §12,
//! `CO-NUM-03`, acceptance case `T29`.
//!
//! Every assertion is reached through the module's public entries —
//! [`compute_offload::enclosure::Enclosure`]`::new` for a declaration, `transform`
//! for a supported transformation, `position` for the relation to zero, and
//! serde for canonical transfer — so none of it depends on the module's
//! internals. Containment is checked against `Tiny`, an independent exact
//! rational used only to test the profile's own claims, never against the
//! arithmetic under test. The scalar template's own behavior is guarded here
//! only at the boundary this profile shares with it; the rest of it belongs to
//! `tests/numerical_profile.rs`.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use compute_offload::enclosure::{Enclosure, Position};
use compute_offload::numeric::{
    calculate, BinaryOp, Calculation, Refusal, UnitDecl, MAX_UNIT_EXPONENT, MAX_UNIT_FACTORS,
};
use proptest::prelude::*;
use serde_json::{json, Value};

fn units(factors: &[(&str, i8)]) -> Value {
    let mut unit = serde_json::Map::new();
    for (symbol, exponent) in factors {
        unit.insert((*symbol).to_string(), json!(*exponent));
    }
    Value::Object(unit)
}

fn unit(factors: &[(&str, i8)]) -> UnitDecl {
    UnitDecl(
        factors
            .iter()
            .map(|(symbol, exponent)| ((*symbol).to_string(), *exponent))
            .collect(),
    )
}

fn scalar_unit() -> UnitDecl {
    UnitDecl(BTreeMap::new())
}

/// A dimensionless declaration, admitted or failing the test outright.
fn enclosure(low: &str, high: &str) -> Enclosure {
    unit_enclosure(low, high, &[])
}

fn unit_enclosure(low: &str, high: &str, factors: &[(&str, i8)]) -> Enclosure {
    Enclosure::new(low, high, &unit(factors))
        .unwrap_or_else(|error| panic!("[{low}, {high}] in {factors:?} should admit: {error}"))
}

/// Reads an operation the way a test failure should name it, without depending on
/// the module's own vocabulary.
fn verb(operation: BinaryOp) -> &'static str {
    match operation {
        BinaryOp::Add => "+",
        BinaryOp::Subtract => "-",
        BinaryOp::Multiply => "*",
        BinaryOp::Divide => "/",
    }
}

fn describe(enclosure: &Enclosure) -> String {
    let (lower, upper) = enclosure.endpoints();
    format!("[{lower}, {upper}]")
}

fn transform(op: BinaryOp, lhs: &Enclosure, rhs: &Enclosure) -> Enclosure {
    lhs.transform(op, rhs).unwrap_or_else(|error| {
        panic!(
            "{} {} {} should admit: {error}",
            describe(lhs),
            verb(op),
            describe(rhs)
        )
    })
}

/// `CO-NUM-03` acceptance, first clause: the bounds survive canonical transfer.
#[test]
fn endpoints_survive_a_canonical_round_trip_without_a_float() {
    let original = enclosure("1/3", "3/4");
    let record = serde_json::to_value(&original).expect("an enclosure is portable");
    // The endpoints are exact text, so no transfer step becomes a float.
    assert_eq!(record["low"], json!("1/3"), "{record}");
    assert_eq!(record["high"], json!("3/4"), "{record}");
    assert!(
        record["low"].is_string(),
        "a JSON number loses a bound: {record}"
    );
    assert!(
        record["high"].is_string(),
        "a JSON number loses a bound: {record}"
    );
    let reread: Enclosure = serde_json::from_value(record).expect("a stored enclosure reads back");
    assert_eq!(reread, original);
    assert_eq!(reread.endpoints(), original.endpoints());
    assert_eq!(reread.unit(), original.unit());

    // Every spelling the profile admits keeps all its digits through transfer,
    // including the domain extremes and a fixed-scale decimal endpoint.
    for (low, high) in [
        ("-5/2", "-1/3"),
        ("0", "0"),
        ("0.5", "1.25"),
        ("0.333333333333", "0.333333333334"),
        (
            "-170141183460469231731687303715884105728",
            "170141183460469231731687303715884105727",
        ),
        ("1/170141183460469231731687303715884105727", "1"),
    ] {
        let declared = enclosure(low, high);
        let stored = serde_json::to_string(&declared).expect("an enclosure is portable");
        let reread: Enclosure =
            serde_json::from_str(&stored).expect("a stored enclosure reads back");
        assert_eq!(reread, declared, "{low}..{high}: {stored}");
    }

    // One canonical spelling per value, so a stored record is single-valued:
    // the same reduction the scalar template reports, from either direction.
    assert_eq!(
        enclosure("0.5", "1.25").endpoints(),
        ("1/2".to_string(), "5/4".to_string())
    );

    // A field the profile does not declare cannot silently become an error bound.
    let mut tampered = serde_json::to_value(&original).expect("an enclosure is portable");
    tampered["tolerance"] = json!("1/1000");
    assert!(
        serde_json::from_value::<Enclosure>(tampered.clone()).is_err(),
        "an undeclared field is refused, not ignored: {tampered}"
    );
    for (label, record) in [
        (
            "reversed endpoints",
            json!({"low": "1", "high": "0", "unit": {}}),
        ),
        ("signed zero", json!({"low": "-0", "high": "1", "unit": {}})),
        (
            "exponent notation",
            json!({"low": "1e3", "high": "2e3", "unit": {}}),
        ),
        (
            "JSON number endpoint",
            json!({"low": 1.5, "high": 2.5, "unit": {}}),
        ),
        (
            "endpoint past the domain",
            json!({"low": "1", "high": "340282366920938463463374607431768211456", "unit": {}}),
        ),
        (
            "unit outside the template",
            json!({"low": "1", "high": "2", "unit": {"furlong": 1}}),
        ),
        (
            "zero unit exponent",
            json!({"low": "1", "high": "2", "unit": {"m": 0}}),
        ),
        ("missing endpoint", json!({"low": "1", "unit": {}})),
    ] {
        assert!(
            serde_json::from_value::<Enclosure>(record.clone()).is_err(),
            "{label}: {record}"
        );
    }
}

/// Transfer must contain the enclosure it was handed, and may not silently widen
/// or narrow it either: the record states the same bounds.
#[test]
fn a_round_trip_contains_the_original_enclosure() {
    for (low, high, factors) in [
        ("1/3", "3/4", &[][..]),
        ("-2", "-1/3", &[("m", 1)][..]),
        ("0", "1", &[("km", 1), ("h", -1)][..]),
        ("-5/2", "5/2", &[("s", -2)][..]),
    ] {
        let original = unit_enclosure(low, high, factors);
        let stored = serde_json::to_string(&original).expect("an enclosure is portable");
        let reread: Enclosure =
            serde_json::from_str(&stored).expect("a stored enclosure reads back");
        let (lower, upper) = tiny_endpoints(&reread);
        let (was_lower, was_upper) = (Tiny::parse(low), Tiny::parse(high));
        assert!(
            lower.cmp(was_lower) != Ordering::Greater,
            "[{low}, {high}] lost its lower bound: {stored}"
        );
        assert!(
            upper.cmp(was_upper) != Ordering::Less,
            "[{low}, {high}] lost its upper bound: {stored}"
        );
        // Containment holds in both directions, so transfer adds no width either.
        assert_eq!(reread, original, "{stored}");
        for point in sampled(&original) {
            assert_encloses(&reread, point, &format!("{low}..{high} round trip"));
        }
    }

    // A transformed enclosure transfers too: bounds first, then the record.
    let product = transform(
        BinaryOp::Multiply,
        &enclosure("1/3", "1/2"),
        &enclosure("2/5", "3/4"),
    );
    assert_eq!(
        product.endpoints(),
        ("2/15".to_string(), "3/8".to_string()),
        "the hull of the four corner products"
    );
    let reread: Enclosure =
        serde_json::from_str(&serde_json::to_string(&product).expect("an enclosure is portable"))
            .expect("a stored enclosure reads back");
    assert_eq!(reread, product);
    for corner in corners(
        &enclosure("1/3", "1/2"),
        &enclosure("2/5", "3/4"),
        BinaryOp::Multiply,
    ) {
        assert_encloses(&reread, corner, "product corner");
    }
}

/// `CO-NUM-03` acceptance, second clause: an enclosure that crosses or touches
/// zero cannot establish strict positivity.
#[test]
fn an_enclosure_touching_or_crossing_zero_cannot_establish_strict_positivity() {
    for (low, high, expected) in [
        ("-1", "1", Position::EnclosesZero),
        // The touching cases are the point of the rule: containing zero is not
        // excluding it, and non-negativity is not positivity.
        ("0", "1", Position::EnclosesZero),
        ("-1", "0", Position::EnclosesZero),
        ("0", "0", Position::EnclosesZero),
        ("0", "0.000000000001", Position::EnclosesZero),
        ("-1/1000", "0", Position::EnclosesZero),
        ("1/1000", "1/1000", Position::StrictlyPositive),
        ("0.000000000001", "2", Position::StrictlyPositive),
        ("-2", "-1/3", Position::StrictlyNegative),
        ("-2", "-2", Position::StrictlyNegative),
    ] {
        let declared = enclosure(low, high);
        assert_eq!(declared.position(), expected, "[{low}, {high}]");
        // Nothing but a strict state licenses an inequality, in either direction.
        assert_eq!(
            declared.position() == Position::StrictlyPositive,
            Tiny::parse(low).cmp(Tiny::ZERO) == Ordering::Greater,
            "[{low}, {high}] positivity"
        );
        assert_eq!(
            declared.position() == Position::StrictlyNegative,
            Tiny::parse(high).cmp(Tiny::ZERO) == Ordering::Less,
            "[{low}, {high}] negativity"
        );
    }

    // The relation says where the value sits, not which unit spells it, so a
    // positive exact scale cannot buy a stricter claim.
    for factors in [
        &[][..],
        &[("mm", 1)][..],
        &[("km", 1), ("h", -1)][..],
        &[("kg", 1), ("s", -2)][..],
    ] {
        assert_eq!(
            unit_enclosure("0", "1", factors).position(),
            Position::EnclosesZero,
            "{factors:?}"
        );
        assert_eq!(
            unit_enclosure("1/2", "3", factors).position(),
            Position::StrictlyPositive,
            "{factors:?}"
        );
        assert_eq!(
            unit_enclosure("-3", "-1/2", factors).position(),
            Position::StrictlyNegative,
            "{factors:?}"
        );
    }

    // A transformation cannot manufacture a strict state its operands lack.
    assert_eq!(
        transform(
            BinaryOp::Multiply,
            &enclosure("1", "2"),
            &enclosure("0", "1")
        )
        .position(),
        Position::EnclosesZero
    );
    assert_eq!(
        transform(
            BinaryOp::Subtract,
            &enclosure("3", "4"),
            &enclosure("3", "5")
        )
        .position(),
        Position::EnclosesZero
    );
    assert_eq!(
        transform(BinaryOp::Add, &enclosure("-1", "0"), &enclosure("0", "1")).position(),
        Position::EnclosesZero
    );
}

/// Division is supported only where a bounded reciprocal exists: a divisor that
/// encloses zero is refused, never truncated to one.
#[test]
fn division_refuses_a_divisor_that_contains_zero() {
    for (low, high) in [("-1", "1"), ("0", "2"), ("-2", "0"), ("0", "0")] {
        let divisor = enclosure(low, high);
        let error = enclosure("1", "2")
            .transform(BinaryOp::Divide, &divisor)
            .expect_err("[{low}, {high}] has no bounded reciprocal");
        assert_eq!(error.reason, Refusal::DomainViolation, "[{low}, {high}]");
        assert!(error.detail.contains("zero"), "[{low}, {high}]: {error}");
        assert_eq!(
            divisor.position(),
            Position::EnclosesZero,
            "[{low}, {high}]"
        );
    }

    // Both strict sides have one, and the quotient is the hull of the corners.
    let positive = transform(
        BinaryOp::Divide,
        &enclosure("10", "20"),
        &enclosure("2", "5"),
    );
    assert_eq!(
        positive.endpoints(),
        ("2".to_string(), "10".to_string()),
        "10/5 .. 20/2"
    );
    let negative = transform(
        BinaryOp::Divide,
        &enclosure("10", "20"),
        &enclosure("-5", "-2"),
    );
    assert_eq!(negative.endpoints(), ("-10".to_string(), "-2".to_string()));
    for corner in corners(
        &enclosure("10", "20"),
        &enclosure("2", "5"),
        BinaryOp::Divide,
    ) {
        assert_encloses(&positive, corner, "quotient corner");
    }

    // Division composes units the way the scalar template does rather than
    // flattening them: km over h is reported in km*h^-1.
    let speed = transform(
        BinaryOp::Divide,
        &unit_enclosure("175", "175", &[("km", 1)]),
        &unit_enclosure("3", "3", &[("h", 1)]),
    );
    assert_eq!(
        speed.endpoints(),
        ("175/3".to_string(), "175/3".to_string())
    );
    assert_eq!(
        speed.unit(),
        &unit(&[("km", 1), ("h", -1)]),
        "a reported unit stays a declaration a host can send back"
    );
}

/// `CO-NUM-03` for the supported transformations: every point two operands can
/// combine lies inside the result.
#[test]
fn transforms_enclose_every_point_two_enclosures_can_combine() {
    let points = ["-2", "-1", "-1/2", "0", "1/3", "1/2", "2", "3"];
    let mut operands = Vec::new();
    for (index, low) in points.iter().enumerate() {
        for high in &points[index..] {
            operands.push(enclosure(low, high));
        }
    }
    assert_eq!(operands.len(), 36, "every ordered pair of the sample");

    let mut evaluations = 0usize;
    let mut refusals = 0usize;
    for lhs in &operands {
        for rhs in &operands {
            for operation in [
                BinaryOp::Add,
                BinaryOp::Subtract,
                BinaryOp::Multiply,
                BinaryOp::Divide,
            ] {
                match lhs.transform(operation, rhs) {
                    Ok(result) => {
                        evaluations += 1;
                        for point in sampled(lhs) {
                            for other in sampled(rhs) {
                                assert_encloses(
                                    &result,
                                    combine(point, other, operation),
                                    &format!(
                                        "{} {} {}",
                                        point.text(),
                                        verb(operation),
                                        other.text()
                                    ),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        refusals += 1;
                        assert_eq!(
                            operation,
                            BinaryOp::Divide,
                            "only a reciprocal can be missing: {error}"
                        );
                        assert_eq!(error.reason, Refusal::DomainViolation, "{error}");
                        assert_eq!(
                            rhs.position(),
                            Position::EnclosesZero,
                            "a refusal needs no missing reciprocal: {error}"
                        );
                    }
                }
            }
        }
    }
    assert!(
        evaluations > 1_000,
        "the property ran {evaluations} evaluations"
    );
    assert!(refusals > 0, "the zero-divisor refusal is exercised too");
}

/// Containment is the guarantee, not an invented bound: an endpoint of a result
/// is a corner value, so a transform never widens what its own operands produce.
#[test]
fn a_transform_adds_no_width_the_corners_cannot_produce() {
    let operands = [
        enclosure("-2", "-1/2"),
        enclosure("0", "0"),
        enclosure("0", "1/3"),
        enclosure("1/2", "2"),
        enclosure("-1", "3"),
    ];
    for lhs in &operands {
        for rhs in &operands {
            for operation in [
                BinaryOp::Add,
                BinaryOp::Subtract,
                BinaryOp::Multiply,
                BinaryOp::Divide,
            ] {
                let Ok(result) = lhs.transform(operation, rhs) else {
                    continue; // the zero-divisor refusal, asserted where it belongs
                };
                let (lower, upper) = tiny_endpoints(&result);
                let corners = corners(lhs, rhs, operation);
                for bound in [lower, upper] {
                    assert!(
                        corners
                            .iter()
                            .any(|corner| corner.cmp(bound) == Ordering::Equal),
                        "{} {} {}: {:?} is not a corner value",
                        describe(lhs),
                        verb(operation),
                        describe(rhs),
                        bound.text()
                    );
                }
            }
        }
    }
}

/// The enclosure profile and the exact scalar template resolve the same
/// declarations to the same values, so one arithmetic domain and one unit algebra
/// serve both rather than two drifting ones.
#[test]
fn a_degenerate_enclosure_agrees_with_the_exact_scalar_profile() {
    for (operation, lhs, rhs) in [
        (BinaryOp::Add, ("1/3", &[][..]), ("1/6", &[][..])),
        (BinaryOp::Subtract, ("175/3", &[][..]), ("1/6", &[][..])),
        (BinaryOp::Multiply, ("2/5", &[][..]), ("5/2", &[][..])),
        (BinaryOp::Divide, ("175", &[][..]), ("3", &[][..])),
        (
            BinaryOp::Divide,
            ("175", &[("km", 1)][..]),
            ("3", &[("h", 1)][..]),
        ),
        (
            BinaryOp::Add,
            ("1", &[("km", 1)][..]),
            ("500", &[("m", 1)][..]),
        ),
        (
            BinaryOp::Multiply,
            ("3", &[("m", 1)][..]),
            ("4", &[("m", 1)][..]),
        ),
        (
            BinaryOp::Subtract,
            ("1", &[("km", 1)][..]),
            ("300", &[("m", 1)][..]),
        ),
    ] {
        let (exact, unit) = scalar_exact(operation, lhs, rhs);
        let result = transform(
            operation,
            &unit_enclosure(lhs.0, lhs.0, lhs.1),
            &unit_enclosure(rhs.0, rhs.0, rhs.1),
        );
        let (lower, upper) = result.endpoints();
        assert_eq!(lower, upper, "a degenerate pair stays degenerate");
        assert_eq!(lower, exact, "{} {} {}", lhs.0, verb(operation), rhs.0);
        assert_eq!(result.unit(), &UnitDecl(unit), "one unit algebra");
    }
}

/// Chaining keeps containment and states the dependency effect rather than
/// hiding it: an enclosure can only widen through a chain that reuses an operand.
#[test]
fn chained_transforms_preserve_containment_without_claiming_tightness() {
    let lhs = enclosure("1", "2");
    let rhs = enclosure("3", "4");
    let sum = transform(BinaryOp::Add, &lhs, &rhs);
    assert_eq!(sum.endpoints(), ("4".to_string(), "6".to_string()));

    // Going out and back does not return the original width: the same `rhs`
    // appears twice, and the profile reports the hull that implies.
    let back = transform(BinaryOp::Subtract, &sum, &rhs);
    assert_eq!(back.endpoints(), ("0".to_string(), "3".to_string()));
    assert_ne!(back, lhs, "a chained dependency is not tightened away");
    assert_contains(&back, &lhs, "a chained transform still encloses its start");
    let (lower, upper) = tiny_endpoints(&back);
    let (was_lower, was_upper) = tiny_endpoints(&lhs);
    assert!(
        upper.sub(lower).cmp(was_upper.sub(was_lower)) != Ordering::Less,
        "chaining may widen, never tighten below the original width"
    );

    // Enlarging an operand cannot shrink the result, which is the monotonicity
    // containment depends on in either direction.
    let wider = transform(BinaryOp::Add, &enclosure("0", "3"), &enclosure("2", "5"));
    assert_contains(&wider, &sum, "a wider pair encloses a narrower result");
}

/// Overflow is a typed refusal at the same declared `i128` boundary the scalar
/// template keeps, never a wrap or an approximation.
#[test]
fn intermediates_outside_the_declared_domain_are_refused_not_approximated() {
    let ceiling = "170141183460469231731687303715884105727";
    let error = enclosure(ceiling, ceiling)
        .transform(BinaryOp::Multiply, &enclosure("1", ceiling))
        .expect_err("a product of the ceiling leaves the domain");
    assert_eq!(error.reason, Refusal::Overflow);
    assert!(error.detail.contains("i128"), "{error}");

    let error = enclosure(ceiling, ceiling)
        .transform(BinaryOp::Add, &enclosure("0", ceiling))
        .expect_err("a sum of the ceiling leaves the domain");
    assert_eq!(error.reason, Refusal::Overflow);
    assert!(error.detail.contains("i128"), "{error}");

    // Endpoints may fit while their cross products do not, so the profile
    // orders them without multiplying them: this declaration admits, rather than
    // being refused as an overflow it does not have, and relates to zero from
    // its own endpoints.
    let wide = Enclosure::new(
        "1/170141183460469231731687303715884105727",
        ceiling,
        &scalar_unit(),
    )
    .unwrap_or_else(|error| panic!("ordering admitted endpoints needs no product: {error}"));
    assert_eq!(
        wide.endpoints(),
        (
            "1/170141183460469231731687303715884105727".to_string(),
            ceiling.to_string()
        )
    );
    assert_eq!(wide.position(), Position::StrictlyPositive);
    // Turning that pair around is still an ordering refusal, not a sort.
    let error = Enclosure::new(
        ceiling,
        "1/170141183460469231731687303715884105727",
        &scalar_unit(),
    )
    .expect_err("a reversed pair stays reversed at the domain edge");
    assert_eq!(error.reason, Refusal::InvalidRequest, "{error}");
}

/// Units are the shared closed template or a typed refusal: no symbol is
/// coerced, no dimension is dropped, and no unsupported unit is approximated.
#[test]
fn unsupported_and_incompatible_units_are_refused_not_coerced() {
    let error = Enclosure::new("1", "2", &unit(&[("furlong", 1)]))
        .expect_err("a unit outside the closed template");
    assert_eq!(error.reason, Refusal::UnsupportedUnit);
    assert!(error.detail.contains("closed unit template"), "{error}");

    let crowded: Vec<(String, i8)> = ["m", "km", "cm", "mm", "kg", "g", "mg", "s", "min"]
        .iter()
        .map(|symbol| (symbol.to_string(), 1i8))
        .collect();
    assert!(
        crowded.len() > MAX_UNIT_FACTORS,
        "the sample needs 9 factors"
    );
    for (label, factors) in [
        ("zero exponent", vec![("m".to_string(), 0i8)]),
        (
            "exponent past the bound",
            vec![("m".to_string(), MAX_UNIT_EXPONENT + 1)],
        ),
        ("smallest i8 exponent", vec![("m".to_string(), i8::MIN)]),
        ("non-ASCII symbol", vec![("\u{00b5}s".to_string(), 1i8)]),
        ("empty symbol", vec![("".to_string(), 1i8)]),
        ("too many factors", crowded.clone()),
    ] {
        let error =
            Enclosure::new("1", "2", &UnitDecl(BTreeMap::from_iter(factors))).expect_err(label);
        assert_eq!(error.reason, Refusal::InvalidRequest, "{label}: {error}");
    }

    // Adding across dimensions is refused with the axes named, not flattened.
    let error = unit_enclosure("1", "2", &[("m", 1)])
        .transform(BinaryOp::Add, &unit_enclosure("1", "2", &[("s", 1)]))
        .expect_err("a metre plus a second has no value");
    assert_eq!(error.reason, Refusal::IncompatibleUnits);
    assert!(error.detail.contains("length"), "{error}");
    assert!(error.detail.contains("time"), "{error}");
    let error = unit_enclosure("1", "2", &[("m", 1)])
        .transform(BinaryOp::Subtract, &unit_enclosure("1", "2", &[("kg", 1)]))
        .expect_err("a metre minus a kilogram has no value");
    assert_eq!(error.reason, Refusal::IncompatibleUnits);

    // Multiplication composes dimensions instead of refusing them, and additive
    // operands of one dimension convert by exact scales into the left unit.
    let area = transform(
        BinaryOp::Multiply,
        &unit_enclosure("3", "4", &[("m", 1)]),
        &unit_enclosure("5", "6", &[("m", 1)]),
    );
    assert_eq!(area.endpoints(), ("15".to_string(), "24".to_string()));
    assert_eq!(area.unit(), &unit(&[("m", 2)]));
    let span = transform(
        BinaryOp::Subtract,
        &unit_enclosure("1", "2", &[("km", 1)]),
        &unit_enclosure("300", "500", &[("m", 1)]),
    );
    assert_eq!(
        span.endpoints(),
        ("1/2".to_string(), "17/10".to_string()),
        "1 km..2 km less 300 m..500 m, reported in the left operand's unit"
    );
    assert_eq!(span.unit(), &unit(&[("km", 1)]));

    // A composed unit past the declared exponent bound is refused rather than
    // reported as a declaration the profile's own admission rule rejects.
    let deep = unit_enclosure("1", "2", &[("m", MAX_UNIT_EXPONENT)]);
    let error = deep
        .transform(BinaryOp::Multiply, &deep)
        .expect_err("m^6 times m^6 would need m^12");
    assert_eq!(error.reason, Refusal::Overflow);
    assert!(error.detail.contains("exponent"), "{error}");
}

/// A declaration the profile cannot state is refused as written; nothing is
/// sorted, coerced, or read as a zero.
#[test]
fn a_reversed_or_non_canonical_declaration_is_refused_not_coerced() {
    let error = Enclosure::new("1", "0", &scalar_unit()).expect_err("a reversed pair");
    assert_eq!(error.reason, Refusal::InvalidRequest);
    assert!(error.detail.contains("lower"), "{error}");
    // The enclosure's own invariant is checked before its decoration is read, so
    // a malformed unit does not mask a malformed interval.
    let error =
        Enclosure::new("1", "0", &unit(&[("furlong", 1)])).expect_err("reversed and unsupported");
    assert_eq!(error.reason, Refusal::InvalidRequest, "{error}");

    for low in [
        "-0", "007", "1e3", "1/0", "1/-2", "\u{0667}", "", "1/2/3", "+7", "5.", "0/4",
    ] {
        let error = Enclosure::new(low, "1", &scalar_unit()).expect_err(low);
        assert_eq!(error.reason, Refusal::InvalidRequest, "{low:?}: {error}");
        assert!(error.detail.contains("canonical exact text"), "{error}");
    }
    // A value that fits the shape but not the domain is a domain breach.
    let error = Enclosure::new(
        "340282366920938463463374607431768211456",
        "400",
        &scalar_unit(),
    )
    .expect_err("past the domain");
    assert_eq!(error.reason, Refusal::DomainViolation, "{error}");

    // Equal endpoints state a degenerate enclosure, which is a value; there is no
    // missing-operand state here to be mistaken for one.
    let point = enclosure("5/2", "5/2");
    assert_eq!(point.endpoints(), ("5/2".to_string(), "5/2".to_string()));
    assert_eq!(point.position(), Position::StrictlyPositive);
}

/// The profile is added beside the exact scalar template rather than inside its
/// wire, so what that template refused still refuses the same way.
#[test]
fn the_scalar_template_still_refuses_an_interval_representation() {
    let request = json!({
        "profile": "rational_si_units_v1",
        "representation": {"kind": "interval"},
        "operation": "add",
        "lhs": {"state": "value", "value": "1", "unit": {}},
        "rhs": {"state": "value", "value": "0", "unit": {}},
    });
    match calculate(&request) {
        Calculation::Refused {
            identity,
            reason,
            detail,
        } => {
            assert_eq!(reason, Refusal::UnsupportedRepresentation);
            assert!(detail.contains("installed"), "{detail}");
            assert!(identity.is_some(), "a declared problem keeps its identity");
        }
        other => panic!("the scalar template answered an interval request with {other:?}"),
    }

    // Exact and bounded-decimal behavior is untouched by the shared domain.
    assert_eq!(
        scalar_exact(BinaryOp::Divide, ("175", &[]), ("3", &[])).0,
        "175/3"
    );
    let report = match calculate(&json!({
        "profile": "rational_si_units_v1",
        "representation": {"kind": "bounded_decimal", "scale": 2, "rounding": "half_even"},
        "operation": "divide",
        "lhs": {"state": "value", "value": "175", "unit": {}},
        "rhs": {"state": "value", "value": "3", "unit": {}},
    })) {
        Calculation::Evaluated(evaluated) => evaluated,
        other => panic!("a declared bounded report should evaluate: {other:?}"),
    };
    assert_eq!(report.exact, "175/3");
    let reported = report.reported.expect("a bounded representation reports");
    assert_eq!(reported.decimal, "58.33");
    assert_eq!(reported.residual, "1/300");
}

// Small rational cases: an ordered pair of admitted endpoints always builds,
// transfers, and relates to zero exactly as the independent oracle does.
proptest! {
    #[test]
    fn small_ordered_rational_pairs_admit_transfer_and_keep_their_zero_relation(
        low_n in -25i64..25,
        low_d in 1i64..25,
        high_n in -25i64..25,
        high_d in 1i64..25,
    ) {
        let tiny = |numer: i64, denom: i64| Tiny {
            numer: i128::from(numer),
            denom: i128::from(denom),
        }
        .reduced();
        let (low, high) = (tiny(low_n, low_d), tiny(high_n, high_d));
        let (first, second) = if low.cmp(high) == Ordering::Greater { (high, low) } else { (low, high) };
        let declared = Enclosure::new(&first.text(), &second.text(), &scalar_unit())
            .unwrap_or_else(|error| panic!("[{}, {}] should admit: {error}", first.text(), second.text()));

        // Transfer states the same bounds, neither wider nor narrower.
        let stored = serde_json::to_string(&declared).expect("an enclosure is portable");
        let reread: Enclosure = serde_json::from_str(&stored).expect("a stored enclosure reads back");
        prop_assert_eq!(reread.unit(), declared.unit());
        let (lower, upper) = tiny_endpoints(&reread);
        prop_assert_eq!(lower.cmp(first), Ordering::Equal);
        prop_assert_eq!(upper.cmp(second), Ordering::Equal);
        prop_assert_eq!(&reread, &declared);

        // The zero relation follows the endpoints and never claims more.
        let expected = if first.cmp(Tiny::ZERO) == Ordering::Greater {
            Position::StrictlyPositive
        } else if second.cmp(Tiny::ZERO) == Ordering::Less {
            Position::StrictlyNegative
        } else {
            Position::EnclosesZero
        };
        prop_assert_eq!(reread.position(), expected);

        // Interior points survive every supported transformation.
        let middle = Tiny {
            numer: first.numer * second.denom + second.numer * first.denom,
            denom: first.denom * second.denom * 2,
        };
        for operation in [BinaryOp::Add, BinaryOp::Subtract, BinaryOp::Multiply, BinaryOp::Divide] {
            match declared.transform(operation, &reread) {
                Ok(result) => {
                    let (floor, cap) = tiny_endpoints(&result);
                    for point in [first, middle, second] {
                        for other in [first, middle, second] {
                            let combined = combine(point, other, operation);
                            prop_assert!(floor.cmp(combined) != Ordering::Greater,
                                "{} below {}", combined.text(), floor.text());
                            prop_assert!(cap.cmp(combined) != Ordering::Less,
                                "{} above {}", combined.text(), cap.text());
                        }
                    }
                }
                Err(error) => {
                    prop_assert_eq!(operation, BinaryOp::Divide);
                    prop_assert_eq!(error.reason, Refusal::DomainViolation);
                    prop_assert_eq!(declared.position(), Position::EnclosesZero);
                }
            }
        }
    }
}

// Orderings the profile decides from endpoints alone must match an independent
// comparison, including pairs whose cross products leave the declared domain:
// the enclosure's shape, its zero relation and its hull narrowing all rest on it.
proptest! {
    #[test]
    fn endpoint_order_matches_an_independent_comparison(
        low_n in -40i64..40,
        low_d in 1i64..40,
        high_n in -40i64..40,
        high_d in 1i64..40,
    ) {
        let tiny = |numer: i64, denom: i64| Tiny {
            numer: i128::from(numer),
            denom: i128::from(denom),
        };
        let (low, high) = (tiny(low_n, low_d), tiny(high_n, high_d));
        let ordered = low.cmp(high) != Ordering::Greater;
        match (ordered, Enclosure::new(&low.text(), &high.text(), &scalar_unit())) {
            (true, Ok(enclosure)) => {
                prop_assert_eq!(enclosure.endpoints(), (low.text(), high.text()));
            }
            // A reversed declaration is refused as written, never sorted.
            (false, Err(error)) => {
                prop_assert_eq!(error.reason, Refusal::InvalidRequest);
                prop_assert!(error.detail.contains("lower"), "{error}");
            }
            (claim, outcome) => panic!(
                "ordering {claim:?} for [{}, {}] disagreed with {outcome:?}",
                low.text(),
                high.text()
            ),
        }
    }
}

/// The scalar template's public wire entry, for the degenerate-agreement test.
fn scalar_exact(
    operation: BinaryOp,
    lhs: (&str, &[(&str, i8)]),
    rhs: (&str, &[(&str, i8)]),
) -> (String, BTreeMap<String, i8>) {
    let request = json!({
        "profile": "rational_si_units_v1",
        "representation": {"kind": "exact"},
        "operation": operation,
        "lhs": {"state": "value", "value": lhs.0, "unit": units(lhs.1)},
        "rhs": {"state": "value", "value": rhs.0, "unit": units(rhs.1)},
    });
    match calculate(&request) {
        Calculation::Evaluated(evaluated) => (evaluated.exact, evaluated.unit.0),
        Calculation::Refused { reason, detail, .. } => {
            panic!("the scalar template refused {reason:?}: {detail}")
        }
    }
}

fn tiny_endpoints(enclosure: &Enclosure) -> (Tiny, Tiny) {
    let (lower, upper) = enclosure.endpoints();
    (Tiny::parse(&lower), Tiny::parse(&upper))
}

/// The endpoints plus an interior point: a bound that only holds at its own
/// endpoints has not enclosed the interval.
fn sampled(enclosure: &Enclosure) -> Vec<Tiny> {
    let (lower, upper) = tiny_endpoints(enclosure);
    vec![lower, lower.midpoint(upper), upper]
}

fn corners(lhs: &Enclosure, rhs: &Enclosure, operation: BinaryOp) -> Vec<Tiny> {
    let (low_a, high_a) = tiny_endpoints(lhs);
    let (low_b, high_b) = tiny_endpoints(rhs);
    let mut corners = Vec::new();
    for a in [low_a, high_a] {
        for b in [low_b, high_b] {
            corners.push(combine(a, b, operation));
        }
    }
    corners
}

fn combine(lhs: Tiny, rhs: Tiny, operation: BinaryOp) -> Tiny {
    match operation {
        BinaryOp::Add => lhs.add(rhs),
        BinaryOp::Subtract => lhs.sub(rhs),
        BinaryOp::Multiply => lhs.mul(rhs),
        BinaryOp::Divide => lhs.div(rhs),
    }
}

fn assert_encloses(container: &Enclosure, point: Tiny, label: &str) {
    let (lower, upper) = tiny_endpoints(container);
    assert!(
        lower.cmp(point) != Ordering::Greater,
        "{label}: {} is below the lower bound {}",
        point.text(),
        lower.text()
    );
    assert!(
        upper.cmp(point) != Ordering::Less,
        "{label}: {} is above the upper bound {}",
        point.text(),
        upper.text()
    );
}

fn assert_contains(container: &Enclosure, other: &Enclosure, label: &str) {
    for point in sampled(other) {
        assert_encloses(container, point, label);
    }
}

/// Euclidean gcd over magnitudes, for the test oracle's own reduction.
fn gcd(mut left: u128, mut right: u128) -> u128 {
    while right != 0 {
        let rest = left % right;
        left = right;
        right = rest;
    }
    left
}

/// A small exact rational used only to check the profile's own claims. It is
/// deliberately unreduced-friendly and never shares code with the module.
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
        let tiny = if let Some((numerator, divisor)) = body.split_once('/') {
            Tiny {
                numer: numerator.parse().expect("test numerator"),
                denom: divisor.parse().expect("test divisor"),
            }
        } else if let Some((whole, fraction)) = body.split_once('.') {
            Tiny {
                numer: format!("{whole}{fraction}").parse().expect("test digits"),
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

    fn reduced(self) -> Tiny {
        let shared = gcd(self.numer.unsigned_abs(), self.denom.unsigned_abs());
        if shared == 0 {
            return Self::ZERO;
        }
        // Test oracle over small values; a magnitude the cast could not carry
        // never appears in these cases.
        let shared = shared as i128;
        Tiny {
            numer: self.numer / shared,
            denom: self.denom / shared,
        }
    }

    fn text(self) -> String {
        let reduced = self.reduced();
        if reduced.denom == 1 {
            return reduced.numer.to_string();
        }
        format!("{}/{}", reduced.numer, reduced.denom)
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

    fn mul(self, other: Tiny) -> Tiny {
        Tiny {
            numer: self.numer * other.numer,
            denom: self.denom * other.denom,
        }
    }

    fn div(self, other: Tiny) -> Tiny {
        assert_ne!(
            other.numer, 0,
            "the tests divide only by a bounded reciprocal"
        );
        if other.numer < 0 {
            Tiny {
                numer: -(self.numer * other.denom),
                denom: self.denom * -other.numer,
            }
        } else {
            Tiny {
                numer: self.numer * other.denom,
                denom: self.denom * other.numer,
            }
        }
    }

    fn midpoint(self, other: Tiny) -> Tiny {
        Tiny {
            numer: self.numer * other.denom + other.numer * self.denom,
            denom: self.denom * other.denom * 2,
        }
    }

    fn cmp(self, other: Tiny) -> Ordering {
        (self.numer * other.denom).cmp(&(other.numer * self.denom))
    }
}
