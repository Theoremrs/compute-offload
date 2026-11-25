//! A bounded rigorous enclosure over the exact rational domain (architecture
//! §12, `CO-NUM-03`, acceptance case `T29`).
//!
//! # What is declared
//!
//! An [`Enclosure`] states one quantity as a closed interval `[low, high]` whose
//! endpoints are canonical exact rationals in the same `i128` domain the
//! [exact scalar template](crate::numeric) admits, expressed in a unit of the
//! same closed template. The claim is containment: every value the enclosed
//! quantity can take lies between the endpoints, inclusive. Because the
//! endpoints are exact, no outward-rounding rule is needed and none is claimed —
//! containment is a property of the arithmetic here, not of a precision setting.
//!
//! - [`Position`] relates the enclosure to zero. An enclosure that
//!   *touches* zero encloses it, so `0 <= x` never becomes `0 < x`, and no
//!   supportable claim about strict positivity can be made from it. That is
//!   `CO-NUM-03`'s second acceptance clause, and it is decided from the
//!   endpoints alone: every scale in the closed unit template is a positive
//!   exact ratio, so no conversion can move an enclosure across zero or buy a
//!   stricter relation.
//! - [Transformation](Enclosure::transform) supports the four arithmetic
//!   operations, with division available only where the divisor excludes zero.
//!   Each endpoint of a result is a corner value of the operands, so a
//!   transformation never widens the bound its own operands cannot produce, and
//!   the unit algebra is the scalar template's: additive operands convert by
//!   exact scales and report in the left operand's unit, multiplicative ones
//!   compose units inside the declared exponent bound.
//! - [Transfer](Serialize) is canonical and lossless. An enclosure serializes as
//!   exact endpoint text beside its unit, and deserializing re-admits that
//!   record through the same rules a declaration does, so a stored enclosure
//!   round-trips with its bounds intact and a record carrying a float, a
//!   reversed pair, or an undeclared field cannot be read as one.
//!
//! # Deliberate shape
//!
//! This module reuses the exact rational domain, the closed unit registry, the
//! admission bounds and the refusal vocabulary of `crate::numeric` rather than
//! installing a second arithmetic domain that neither module could state bounds
//! for. There is no new dependency and no arbitrary-precision kernel: a value or
//! intermediate that leaves the declared `i128` domain is refused as
//! [`Refusal::Overflow`], never wrapped or
//! approximated. Ordering two admitted values needs no product — it walks
//! Euclidean quotients, whose denominators strictly shrink — so an enclosure is
//! never refused for the sake of a comparison its endpoints already decide.
//!
//! A hull cannot see that the same quantity appears twice in an expression, so
//! reusing an operand can only widen it: `(x - 3) + 3` encloses `x` without
//! returning to it. That dependency effect is reported rather than hidden, and
//! tightening it (affine or Moor arithmetic) is out of scope here.
//!
//! # What stays outside the profile
//!
//! Floating or decimal-approximated endpoints, a midpoint-and-radius form, the
//! transcendental and nonlinear functions a validated enclosure library offers,
//! arbitrary-precision intermediates, a reporting-unit choice on a
//! transformation, and any JSON Schema, planner, or MCP route. The exact scalar
//! template's own representation vocabulary is untouched: an interval request to
//! it is still refused as unsupported, so this profile is reachable by a typed
//! Rust host through [`Enclosure`] and nothing else.
//!
//! An enclosure bounds a value under the declarations supplied. It is not a
//! measurement uncertainty, a statistical or credible interval, or a statement
//! that the input values themselves are accurate.

use std::fmt;

use serde::{de, ser, Deserialize, Serialize};

use crate::numeric::{
    axes_note, compose_units, domain, invalid, overflow, unit_scale, BinaryOp, Dimension, Rational,
    Refusal, UnitDecl,
};

/// A rigorous enclosure of one quantity in a declared unit: the quantity lies
/// between the endpoints, inclusive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Enclosure {
    low: Rational,
    high: Rational,
    unit: UnitDecl,
}

impl Enclosure {
    /// Admits a declaration. Endpoint text is canonical exact text and the
    /// lower bound must not exceed the upper one; the unit must be a valid
    /// declaration of the closed template.
    ///
    /// Endpoints are checked before the unit, so a malformed interval is never
    /// reported as a unit defect. Resolving the endpoints into base units is a
    /// transformation, not an admission: a declaration whose endpoints fit the
    /// domain can still be refused later, and that refusal names the step that
    /// breached rather than quietly narrowing the bound.
    pub fn new(low: &str, high: &str, unit: &UnitDecl) -> Result<Self, Rejection> {
        let lower = Rational::admit(low)?;
        let upper = Rational::admit(high)?;
        if lower > upper {
            return Err(invalid(format!(
                "an enclosure's lower bound must not exceed its upper bound: {} > {}; a \
                 declaration is refused rather than sorted",
                lower.text(),
                upper.text()
            ))
            .into());
        }
        unit.admit()?;
        unit_scale(&unit.0)?;
        Ok(Self {
            low: lower,
            high: upper,
            unit: UnitDecl(unit.0.clone()),
        })
    }

    /// The bounds as canonical exact text — reduced, positive denominator, the
    /// one spelling the exact template reports — so a host can compare or store
    /// them without touching a float.
    pub fn endpoints(&self) -> (String, String) {
        (self.low.text(), self.high.text())
    }

    /// The declared unit the endpoints are expressed in.
    pub fn unit(&self) -> &UnitDecl {
        &self.unit
    }

    /// Where the enclosed quantity sits with respect to zero. Touching zero is
    /// the enclosing case, which licenses no strict inequality in either
    /// direction.
    pub fn position(&self) -> Position {
        if self.low > Rational::ZERO {
            Position::StrictlyPositive
        } else if self.high < Rational::ZERO {
            Position::StrictlyNegative
        } else {
            Position::EnclosesZero
        }
    }

    /// Applies a supported transformation, returning the hull of every value the
    /// two operands can combine.
    ///
    /// Division is refused when the divisor encloses zero: no bounded reciprocal
    /// exists, and the profile refuses instead of reporting a bound it cannot
    /// derive. A pair that cannot name its result unit — different dimensions
    /// under an additive operation, a symbol outside the closed template, a
    /// composed exponent past the declared bound — is refused before any value
    /// is computed.
    pub fn transform(&self, operation: BinaryOp, other: &Self) -> Result<Self, Rejection> {
        let lhs = unit_scale(&self.unit.0)?;
        let (rhs_scale, rhs_dimension) = unit_scale(&other.unit.0)?;
        let (report_unit, report_scale) = self.report_unit(operation, other, lhs, rhs_dimension)?;
        let (low, high) = self.hull(operation, lhs.0, rhs_scale, other)?;
        let breach = || overflow("the unit conversion");
        Ok(Self {
            // `report_scale` is a positive exact ratio, so dividing by it keeps
            // the endpoints in order and the containment intact.
            low: low.div(report_scale).ok_or_else(breach)?,
            high: high.div(report_scale).ok_or_else(breach)?,
            unit: report_unit,
        })
    }

    /// The unit a result reports in, with its scale: the left operand's own for
    /// an additive pair of one dimension, the composed unit otherwise. Refuses a
    /// pair that cannot name one, and a divisor enclosing zero, before any value
    /// is computed.
    fn report_unit(
        &self,
        operation: BinaryOp,
        other: &Self,
        (lhs_scale, lhs_dimension): (Rational, Dimension),
        rhs_dimension: Dimension,
    ) -> Result<(UnitDecl, Rational), Rejection> {
        if operation.additive() {
            let differing = axes_note(lhs_dimension, rhs_dimension);
            if !differing.is_empty() {
                return Err((
                    Refusal::IncompatibleUnits,
                    format!(
                        "cannot {} operands declaring different dimensions ({})",
                        operation.verb(),
                        differing
                    ),
                )
                    .into());
            }
            return Ok((self.unit.clone(), lhs_scale));
        }
        let divide = operation == BinaryOp::Divide;
        if divide && other.position() == Position::EnclosesZero {
            return Err(domain(
                "division by an enclosure that contains zero has no bounded reciprocal; the \
                 profile refuses rather than stating a bound it cannot derive",
            )
            .into());
        }
        let composed = UnitDecl(compose_units(&self.unit.0, &other.unit.0, divide)?);
        let scale = unit_scale(&composed.0)?.0;
        Ok((composed, scale))
    }

    /// The hull of the operation in template base units. Both endpoints of the
    /// result are corner values, so this adds no width the operands cannot
    /// produce themselves.
    fn hull(
        &self,
        operation: BinaryOp,
        lhs_scale: Rational,
        rhs_scale: Rational,
        other: &Self,
    ) -> Result<(Rational, Rational), Rejection> {
        let a = self.to_base(lhs_scale)?;
        let (b_low, b_high) = other.to_base(rhs_scale)?;
        let endpoints = match operation {
            // Monotone in each argument, so the extremes pair up directly.
            BinaryOp::Add => a.0.add(b_low).zip(a.1.add(b_high)),
            BinaryOp::Subtract => a.0.sub(b_high).zip(a.1.sub(b_low)),
            BinaryOp::Multiply => product_hull(a, (b_low, b_high)),
            // The divisor excludes zero here, so its reciprocal is bounded and
            // the hull of the reciprocals reverses the endpoints.
            BinaryOp::Divide => b_high
                .flip()
                .zip(b_low.flip())
                .and_then(|inverted| product_hull(a, inverted)),
        };
        endpoints.ok_or_else(|| overflow(operation.verb()).into())
    }

    /// Both endpoints in template base units, under the same checked product the
    /// scalar template uses for an operand.
    fn to_base(&self, scale: Rational) -> Result<(Rational, Rational), Rejection> {
        let breach = || overflow("unit scaling");
        Ok((
            self.low.mul(scale).ok_or_else(breach)?,
            self.high.mul(scale).ok_or_else(breach)?,
        ))
    }
}

/// Where an enclosure sits with respect to zero. Derived from the endpoints, so
/// it is never stored beside them and cannot drift from them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Position {
    /// The whole enclosure lies above zero, so `0 < x` holds.
    StrictlyPositive,
    /// The enclosure contains zero, including the cases where an endpoint is
    /// zero. Nothing about a strict inequality follows, in either direction.
    EnclosesZero,
    /// The whole enclosure lies below zero, so `x < 0` holds.
    StrictlyNegative,
}

/// Why a declaration or transformation did not produce an enclosure.
///
/// The reason is the exact template's own typed vocabulary, so a host tells a
/// malformed declaration from a domain breach, an unsupported unit, and an
/// overflow without parsing prose. The detail is this profile's own sentence
/// about the step that stopped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rejection {
    pub reason: Refusal,
    pub detail: String,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for Rejection {}

impl From<(Refusal, String)> for Rejection {
    fn from((reason, detail): (Refusal, String)) -> Self {
        Self { reason, detail }
    }
}

/// The canonical record of an enclosure: exact endpoint text beside the unit
/// they are expressed in. Endpoint values are never carried as numbers, because
/// a JSON number would put a float between the declaration and the record.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    low: String,
    high: String,
    unit: UnitDecl,
}

impl ser::Serialize for Enclosure {
    fn serialize<S: ser::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Record {
            low: self.low.text(),
            high: self.high.text(),
            unit: self.unit.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> de::Deserialize<'de> for Enclosure {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let record = Record::deserialize(deserializer)?;
        // Re-admit rather than trust: a stored record obeys the same rules a
        // host's declaration does, including endpoint order and the closed unit
        // template.
        Self::new(&record.low, &record.high, &record.unit).map_err(de::Error::custom)
    }
}

/// The hull of a product: the envelope of its four corner products, or `None`
/// when one leaves the domain.
fn product_hull(
    (a_low, a_high): (Rational, Rational),
    (b_low, b_high): (Rational, Rational),
) -> Option<(Rational, Rational)> {
    Some(envelope([
        a_low.mul(b_low)?,
        a_low.mul(b_high)?,
        a_high.mul(b_low)?,
        a_high.mul(b_high)?,
    ]))
}

/// The tightest enclosure of four corner values.
fn envelope(corners: [Rational; 4]) -> (Rational, Rational) {
    let (mut low, mut high) = (corners[0], corners[0]);
    for corner in corners {
        if corner < low {
            low = corner;
        }
        if corner > high {
            high = corner;
        }
    }
    (low, high)
}
