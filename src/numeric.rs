//! The first general-purpose numerical profile: one closed, exact unit
//! calculation template (architecture §12, `CO-NUM-01`, acceptance case `T29`).
//!
//! # What is declared
//!
//! A host declares a binary calculation over two typed operands and states the
//! [representation](Representation) it wants the result in, optionally the
//! [unit](UnitDecl) the result must be reported in. Every declaration is
//! admitted against the template's own bounds before any arithmetic runs, and
//! every result carries the [identity](Identity) of the problem it answers:
//!
//! - **Representation.** [`Representation::Exact`] keeps the value as a
//!   rational ratio; [`Representation::BoundedDecimal`] additionally reports a
//!   fixed-scale decimal under a named rounding rule *and the exact residual*
//!   between that report and the kept value, so the bound is stated rather than
//!   asserted. [`Representation::Floating`] and [`Representation::Interval`] are
//!   declared vocabulary with no implementation here: they are refused as
//!   unsupported instead of being coerced into an exact ratio. A rigorous
//!   enclosure over this same rational domain lives beside this module in
//!   [`crate::enclosure`] (`CO-NUM-03`).
//! - **Domain.** Values are rationals whose numerator and denominator each stay
//!   inside the declared `i128` bounds ([`MAX_DECIMAL_SCALE`], [`i128`]); a
//!   breach is a typed refusal, never a wrap. Intermediates are checked eagerly
//!   too, as `bounded_decimal` scaling and unit composition below describe.
//! - **Units.** A closed registry of ASCII symbols mapped to an exact scale into
//!   three base dimensions (length, mass, time). Factor count, exponent size and
//!   symbol shape are bounded.
//! - **States.** [`Operand::Missing`] and [`Operand::Error`] stay distinct from
//!   a value; neither is ever treated as zero, and an upstream failure detail is
//!   carried verbatim rather than summarized into success.
//! - **Identity.** The canonical declaration plus a semantics version and the
//!   implementation version. Changing the representation, the operation, an
//!   operand's declared unit or the declared output unit changes the problem
//!   identity; two spellings of the same normalized value do not.
//!
//! # Deliberate shape
//!
//! The template is closed and self-contained: exact rational primitives from
//! `core`, no expression engine, no runtime coordinator and no new dependency.
//! Adding an engine here would import a second arithmetic domain that this
//! module could not state bounds for, which is the failure `CO-NUM-01` exists to
//! prevent. A `p/q` ratio is the same rational domain Arb and SymPy report from,
//! so a later interval or symbolic profile extends this contract instead of
//! replacing it.
//!
//! This module is reachable through [`calculate`] and [`Request::evaluate`] only.
//! It is not an [`OperationKind`](crate::OperationKind) arm, so the planner, MCP
//! dispatch and the receipt ledger do not yet route through it; wiring it in is
//! tracked as a follow-up rather than implied here.
//!
//! # What stays outside the profile
//!
//! Non-ASCII symbols (`µs`, `Ω`), temperatures and angles, currency, logarithmic
//! units, conversions between differently dimensioned quantities, any operation
//! beyond the four arithmetic ones, and every rounding-free float or interval
//! representation. A request for any of these is refused, never approximated.
//!
//! # Explicit limitation: eager checked intermediates
//!
//! The exact domain is `i128` for a value's numerator and denominator *and* for
//! every intermediate their computation touches: a sum's cross products, a
//! product's cancelled factors, a bounded report's `value * 10^scale`, a unit
//! scale raised to its exponent, and an exact residual. Several intermediates
//! exceed the operands' own magnitudes, so a declaration whose endpoints both
//! fit `i128` can still be refused as [`Refusal::Overflow`] when an intermediate
//! does not. This slice accepts that boundary rather than widening it: an
//! arbitrary-precision kernel would let any-sized intermediate through, which
//! would leave the declared domain describing only the endpoints while the cost
//! of a calculation became unbounded. Hosts needing wider exact values must
//! reduce the declaration, and the refusal names the operation that breached.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::contracts::{check_json_bounds, EvidenceClass};

/// Semantics version of the installed template. Bumped only when a declaration
/// that previously meant one calculation would come to mean another.
pub const PROFILE_SEMANTICS_VERSION: u32 = 1;
/// Largest fixed scale a bounded-decimal report may declare.
pub const MAX_DECIMAL_SCALE: u32 = 12;
/// Largest absolute exponent a declared or composed unit may carry.
pub const MAX_UNIT_EXPONENT: i8 = 6;
/// Largest number of distinct symbols in one unit declaration, which the
/// template also requires of a unit it reports, so a result unit is always a
/// declaration a host can send back.
pub const MAX_UNIT_FACTORS: usize = 8;
/// Longest upstream error detail a request may carry into a refusal.
pub const MAX_ERROR_DETAIL_BYTES: usize = 256;
/// Longest unit symbol the closed registry accepts.
const MAX_SYMBOL_BYTES: usize = 16;

/// The installed profile. Names outside this enum are malformed requests;
/// advertising what a deployment installed is `CO-CAP-04` work and remains open.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    /// Exact rationals over the closed SI-shaped unit template, with an
    /// optional fixed-scale decimal report.
    RationalSiUnitsV1,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Self::RationalSiUnitsV1 => "rational_si_units_v1",
        }
    }
}

/// Arithmetic the template implements.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
}

impl BinaryOp {
    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Add => "addition",
            Self::Subtract => "subtraction",
            Self::Multiply => "multiplication",
            Self::Divide => "division",
        }
    }

    pub(crate) fn additive(self) -> bool {
        matches!(self, Self::Add | Self::Subtract)
    }
}

/// Rounding rule of a bounded-decimal report, named as in the `dec`/Numbat
/// family so a host cannot confuse a tie rule with a direction rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Rounding {
    /// A tie moves away from zero.
    HalfUp,
    /// A tie moves to the even neighbour.
    HalfEven,
    /// Toward positive infinity.
    Up,
    /// Toward negative infinity.
    Down,
    /// Toward zero.
    TowardZero,
}

/// How the kept value may also be reported. Declaration vocabulary is wider than
/// the installed implementations on purpose: an unimplemented representation is
/// refused as unsupported, which is a different fact from a malformed request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Representation {
    /// Report the exact rational only.
    Exact,
    /// Report an exact rational plus a fixed-scale decimal under `rounding` and
    /// the exact residual between them.
    BoundedDecimal {
        /// Number of fractional digits, at most [`MAX_DECIMAL_SCALE`].
        scale: u32,
        rounding: Rounding,
    },
    /// No implementation in this profile.
    Floating,
    /// No implementation in this profile; a rigorous enclosure over the same
    /// rational domain is a separate profile in [`crate::enclosure`].
    Interval,
}

impl Representation {
    fn installed(self) -> bool {
        matches!(self, Self::Exact | Self::BoundedDecimal { .. })
    }
}

/// Declared units as symbol to exponent. Exponents are never zero, so one
/// spelling of a unit is one declaration; a map is canonical by construction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnitDecl(pub BTreeMap<String, i8>);

/// An input in one of the four states the profile distinguishes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operand {
    /// `value` is canonical exact text: `-?int`, `int.frac` or `int/int`, ASCII
    /// digits only, no leading zeros, no signed zero, no exponent, a positive
    /// denominator, and numerator and denominator inside the declared `i128`
    /// domain. Trailing fractional zeros state no value and are dropped, which
    /// keeps a fixed-scale report's own decimal — including a zero such as
    /// `0.00` — admissible as input without ever admitting `-0.00`.
    Value { value: String, unit: UnitDecl },
    /// No input was supplied. Not a zero and not a failure.
    Missing,
    /// An upstream step reported a failure; `detail` is its own words.
    Error {
        #[schemars(length(max = "256"))]
        detail: String,
    },
}

/// A declared calculation: the problem [`calculate`] and [`Request::evaluate`]
/// answer. Unknown fields are refused rather than ignored, so a `tolerance` a
/// host meant as an error bound cannot silently become one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub profile: Profile,
    pub representation: Representation,
    pub operation: BinaryOp,
    pub lhs: Operand,
    pub rhs: Operand,
    /// Unit the result must be reported in. Absent means the left operand's own
    /// unit for addition and subtraction, and the composed unit for
    /// multiplication and division; the choice is part of the profile semantics.
    pub output_unit: Option<UnitDecl>,
}

/// Portable entry point for a host or transport. Never panics on untrusted
/// input: every defect becomes a typed [`Calculation`].
pub fn calculate(request: &Value) -> Calculation {
    Request::from_json(request)
}

pub(crate) fn validate_request(value: &Value) -> Result<(), String> {
    Request::parse_json(value)?
        .admit()
        .map(|_| ())
        .map_err(|(_, detail)| detail)
}

impl Request {
    fn parse_json(value: &Value) -> Result<Self, String> {
        check_json_bounds(value).map_err(|error| error.message)?;
        Self::deserialize(value).map_err(|error| error.to_string())
    }

    /// Admits and evaluates a portable request, applying the shared control
    /// message bounds first so an oversized declaration never reaches the parser.
    pub fn from_json(value: &Value) -> Calculation {
        match Self::parse_json(value) {
            Ok(request) => request.evaluate(),
            Err(detail) => Calculation::Refused {
                identity: None,
                reason: Refusal::InvalidRequest,
                detail,
            },
        }
    }

    /// Evaluates a typed declaration. A host that can build a `Request` in Rust
    /// gets the same result as one that sends the JSON form.
    pub fn evaluate(self) -> Calculation {
        let admitted = match self.admit() {
            Ok(admitted) => admitted,
            Err((reason, detail)) => {
                return Calculation::Refused {
                    identity: None,
                    reason,
                    detail,
                }
            }
        };
        let identity = admitted.identity();
        if !admitted.representation.installed() {
            let declared = serde_json::to_value(admitted.representation)
                .expect("a declared representation is portable");
            return Calculation::Refused {
                identity: Some(identity),
                reason: Refusal::UnsupportedRepresentation,
                detail: format!(
                    "no implementation is installed for {declared}; this template installs \
                     exact and bounded_decimal"
                ),
            };
        }
        match admitted.compute(&identity) {
            Ok(evaluated) => Calculation::Evaluated(evaluated),
            Err((reason, detail)) => Calculation::Refused {
                identity: Some(identity),
                reason,
                detail,
            },
        }
    }

    /// Checks the declaration against the template's stated bounds and resolves
    /// its exact text into the rational domain. Nothing is computed here, so an
    /// admitted declaration always yields an identity even if it later refuses.
    fn admit(&self) -> Outcome<Admitted<'_>> {
        if let Representation::BoundedDecimal { scale, .. } = self.representation {
            if scale > MAX_DECIMAL_SCALE {
                return Err(invalid(format!(
                    "a bounded_decimal report uses at most {MAX_DECIMAL_SCALE} fractional digits, \
                     {scale} were declared"
                )));
            }
        }
        Ok(Admitted {
            profile: self.profile,
            representation: self.representation,
            operation: self.operation,
            lhs: self.lhs.admit()?,
            rhs: self.rhs.admit()?,
            output_unit: match &self.output_unit {
                Some(unit) => Some(unit.admit()?),
                None => None,
            },
        })
    }
}

impl UnitDecl {
    pub(crate) fn admit(&self) -> Outcome<&BTreeMap<String, i8>> {
        if self.0.len() > MAX_UNIT_FACTORS {
            return Err(invalid(format!(
                "a unit declaration names at most {MAX_UNIT_FACTORS} factors, found {}",
                self.0.len()
            )));
        }
        for (symbol, exponent) in &self.0 {
            if !valid_symbol(symbol) {
                return Err(invalid(format!(
                    "{symbol:?} is not a 1..{MAX_SYMBOL_BYTES} ASCII alphanumeric unit symbol"
                )));
            }
            if *exponent == 0 {
                return Err(invalid(format!(
                    "unit {symbol} declares exponent 0; omit the factor instead"
                )));
            }
            if out_of_range(*exponent) {
                return Err(invalid(format!(
                    "unit {symbol} declares exponent {exponent} outside \u{b1}{MAX_UNIT_EXPONENT}",
                )));
            }
        }
        Ok(&self.0)
    }
}

impl Operand {
    fn admit(&self) -> Outcome<AdmittedOperand<'_>> {
        match self {
            Self::Value { value, unit } => Ok(AdmittedOperand::Value {
                value: Rational::admit(value)?,
                unit: unit.admit()?,
            }),
            Self::Missing => Ok(AdmittedOperand::Missing),
            Self::Error { detail } => {
                if detail.len() > MAX_ERROR_DETAIL_BYTES {
                    return Err(invalid(format!(
                        "an upstream error detail carries at most {MAX_ERROR_DETAIL_BYTES} bytes"
                    )));
                }
                Ok(AdmittedOperand::Error(detail))
            }
        }
    }
}

/// An admitted declaration: valid in shape, with its exact text resolved.
struct Admitted<'a> {
    profile: Profile,
    representation: Representation,
    operation: BinaryOp,
    lhs: AdmittedOperand<'a>,
    rhs: AdmittedOperand<'a>,
    output_unit: Option<&'a BTreeMap<String, i8>>,
}

enum AdmittedOperand<'a> {
    Value {
        value: Rational,
        unit: &'a BTreeMap<String, i8>,
    },
    Missing,
    Error(&'a str),
}

impl<'a> AdmittedOperand<'a> {
    /// Resolves an operand to a value and its declared unit, keeping the two
    /// unavailable states distinct from each other and from a value.
    fn value(&self, side: &str) -> Outcome<(Rational, &'a BTreeMap<String, i8>)> {
        match self {
            Self::Value { value, unit } => Ok((*value, *unit)),
            Self::Missing => Err((
                Refusal::MissingOperand,
                format!("the {side} operand is missing; a missing value is neither a zero nor a failure"),
            )),
            // The upstream words are carried through unchanged: summarizing them
            // would put this profile's own wording in front of a real cause.
            Self::Error(detail) => Err((Refusal::InputError, (*detail).to_string())),
        }
    }

    fn canonical(&self) -> Value {
        match self {
            Self::Value { value, unit } => json!({
                "state": "value",
                "value": value.text(),
                "unit": canonical_unit(unit),
            }),
            Self::Missing => json!({ "state": "missing" }),
            Self::Error(detail) => json!({ "state": "error", "detail": detail }),
        }
    }
}

/// The declared result states.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Calculation {
    /// The calculation ran under the declared representation.
    Evaluated(Evaluated),
    /// The calculation did not run to a value. A refusal never carries a value,
    /// so an absence cannot be read as a zero or an empty result.
    Refused {
        identity: Option<Identity>,
        reason: Refusal,
        detail: String,
    },
}

/// Why a declaration did not produce a value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The declaration is outside the profile's shape: unknown field, bad
    /// syntax, or a bound the request itself violates.
    InvalidRequest,
    /// A recognized representation with no installed implementation.
    UnsupportedRepresentation,
    /// A well-formed symbol the closed registry does not name.
    UnsupportedUnit,
    /// An operand was not supplied; it is not a zero.
    MissingOperand,
    /// An operand reports an upstream failure; its detail is carried through.
    InputError,
    /// The declared units cannot be combined or converted under exact scales.
    IncompatibleUnits,
    /// A value or operation is outside the exact domain, such as a zero divisor.
    DomainViolation,
    /// An exact intermediate leaves the declared `i128` domain.
    Overflow,
}

/// The problem a result answers, so a host can tell two calculations apart
/// without comparing their values.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Installed profile name.
    pub profile: String,
    /// Version of the template's declared semantics.
    pub semantics_version: u32,
    /// Version of the code that produced this result. Recorded beside the
    /// identity rather than hashed into it: a bug fix must not silently rename
    /// the problem, and a host comparing implementations reads this field.
    pub implementation: String,
    /// Hash of the canonical declaration.
    pub hash: String,
}

/// A calculation that ran, with everything its declared representation states.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    pub identity: Identity,
    pub operation: BinaryOp,
    pub representation: Representation,
    /// Dimension of the reported unit, resolved in the closed base dimensions.
    pub dimension: Dimension,
    /// Unit the value is expressed in.
    pub unit: UnitDecl,
    /// Canonical exact value: `int` or `int/int`, reduced, positive denominator.
    pub exact: String,
    /// Present only under [`Representation::BoundedDecimal`]; an explicit null
    /// says a report does not apply under the declared representation.
    pub reported: Option<Reported>,
    /// An exact ratio and an exact residual, so a bounded report is still
    /// [`EvidenceClass::ExactComputation`] rather than a solver's estimate.
    pub evidence: EvidenceClass,
}

/// A fixed-scale statement of the exact value, plus how far it is from it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reported {
    pub scale: u32,
    pub rounding: Rounding,
    /// Decimal with exactly `scale` fractional digits, no signed zero.
    pub decimal: String,
    /// `exact - decimal`, canonical exact text. A rounding-free statement of
    /// the bound this report carries; not a statistical or numerical error bar.
    pub residual: String,
}

/// The three base dimensions of the closed template.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct Dimension {
    pub length: i32,
    pub mass: i32,
    pub time: i32,
}

impl Dimension {
    const SCALAR: Dimension = Dimension {
        length: 0,
        mass: 0,
        time: 0,
    };
    const LENGTH: Dimension = Dimension {
        length: 1,
        mass: 0,
        time: 0,
    };
    const CUBED_LENGTH: Dimension = Dimension {
        length: 3,
        mass: 0,
        time: 0,
    };
    const MASS: Dimension = Dimension {
        length: 0,
        mass: 1,
        time: 0,
    };
    const TIME: Dimension = Dimension {
        length: 0,
        mass: 0,
        time: 1,
    };

    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            length: self.length.checked_add(other.length)?,
            mass: self.mass.checked_add(other.mass)?,
            time: self.time.checked_add(other.time)?,
        })
    }

    fn checked_sub(self, other: Self) -> Option<Self> {
        Some(Self {
            length: self.length.checked_sub(other.length)?,
            mass: self.mass.checked_sub(other.mass)?,
            time: self.time.checked_sub(other.time)?,
        })
    }

    fn checked_scaled(self, exponent: i8) -> Option<Self> {
        let exponent = i32::from(exponent);
        Some(Self {
            length: self.length.checked_mul(exponent)?,
            mass: self.mass.checked_mul(exponent)?,
            time: self.time.checked_mul(exponent)?,
        })
    }
}

pub(crate) type Outcome<T> = Result<T, (Refusal, String)>;

pub(crate) fn invalid(message: impl Into<String>) -> (Refusal, String) {
    (Refusal::InvalidRequest, message.into())
}

pub(crate) fn domain(message: impl Into<String>) -> (Refusal, String) {
    (Refusal::DomainViolation, message.into())
}

pub(crate) fn overflow(what: &str) -> (Refusal, String) {
    (
        Refusal::Overflow,
        format!(
            "the {what} leaves the declared i128 exact domain; the profile refuses rather \
             than wrapping"
        ),
    )
}

fn valid_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.len() <= MAX_SYMBOL_BYTES
        && symbol.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Signed range test for a declared exponent. Widening to `i32` first is the
/// point: `i8::MIN` has no positive counterpart, so taking its absolute value
/// in `i8` would panic in a checking build and wrap to a negative in an
/// optimized one, letting an out-of-range exponent through unnoticed.
fn out_of_range(exponent: i8) -> bool {
    i32::from(exponent).abs() > i32::from(MAX_UNIT_EXPONENT)
}

/// The closed unit template: exact scales into the base dimensions. A prefix
/// that is not ASCII, a quantity this registry does not name, and a unit needing
/// an affine rather than a multiplicative shift are all absent by construction.
struct UnitDef {
    numer: i128,
    denom: i128,
    dimension: Dimension,
}

const UNITS: &[(&str, UnitDef)] = &[
    // Length.
    (
        "m",
        UnitDef {
            numer: 1,
            denom: 1,
            dimension: Dimension::LENGTH,
        },
    ),
    (
        "km",
        UnitDef {
            numer: 1_000,
            denom: 1,
            dimension: Dimension::LENGTH,
        },
    ),
    (
        "cm",
        UnitDef {
            numer: 1,
            denom: 100,
            dimension: Dimension::LENGTH,
        },
    ),
    (
        "mm",
        UnitDef {
            numer: 1,
            denom: 1_000,
            dimension: Dimension::LENGTH,
        },
    ),
    // Mass, in kilograms as the base.
    (
        "kg",
        UnitDef {
            numer: 1,
            denom: 1,
            dimension: Dimension::MASS,
        },
    ),
    (
        "g",
        UnitDef {
            numer: 1,
            denom: 1_000,
            dimension: Dimension::MASS,
        },
    ),
    (
        "mg",
        UnitDef {
            numer: 1,
            denom: 1_000_000,
            dimension: Dimension::MASS,
        },
    ),
    (
        "hg",
        UnitDef {
            numer: 1,
            denom: 100,
            dimension: Dimension::MASS,
        },
    ),
    (
        "t",
        UnitDef {
            numer: 1_000,
            denom: 1,
            dimension: Dimension::MASS,
        },
    ),
    // Time.
    (
        "s",
        UnitDef {
            numer: 1,
            denom: 1,
            dimension: Dimension::TIME,
        },
    ),
    (
        "ms",
        UnitDef {
            numer: 1,
            denom: 1_000,
            dimension: Dimension::TIME,
        },
    ),
    (
        "us",
        UnitDef {
            numer: 1,
            denom: 1_000_000,
            dimension: Dimension::TIME,
        },
    ),
    (
        "ns",
        UnitDef {
            numer: 1,
            denom: 1_000_000_000,
            dimension: Dimension::TIME,
        },
    ),
    (
        "min",
        UnitDef {
            numer: 60,
            denom: 1,
            dimension: Dimension::TIME,
        },
    ),
    (
        "h",
        UnitDef {
            numer: 3_600,
            denom: 1,
            dimension: Dimension::TIME,
        },
    ),
    (
        "day",
        UnitDef {
            numer: 86_400,
            denom: 1,
            dimension: Dimension::TIME,
        },
    ),
    // Volume, as cubed length so m^3 and L stay one dimension.
    (
        "L",
        UnitDef {
            numer: 1,
            denom: 1_000,
            dimension: Dimension::CUBED_LENGTH,
        },
    ),
    (
        "mL",
        UnitDef {
            numer: 1,
            denom: 1_000_000,
            dimension: Dimension::CUBED_LENGTH,
        },
    ),
];

fn unit_def(symbol: &str) -> Option<&'static UnitDef> {
    UNITS
        .iter()
        .find(|(name, _)| *name == symbol)
        .map(|(_, def)| def)
}

/// The exact rational domain: `numer / denom` with `denom > 0`, reduced, held
/// inside `i128`. Every operation returns [`Option`] so a breach is a value the
/// caller refuses explicitly, never a wrap.
///
/// Ordering multiplies nothing. The obvious cross product `a.numer * b.denom`
/// overflows for a pair of endpoints that both fit the domain, which would let a
/// comparison decide an enclosure's shape by accident; [`Ord`] therefore walks
/// Euclidean quotients, whose denominators strictly shrink. See [`Self::cmp`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Rational {
    numer: i128,
    denom: i128,
}

impl PartialOrd for Rational {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Rational {
    /// Compares by continued fractions, so any two admitted values are orderable
    /// even when their cross products would leave the domain and no intermediate
    /// is ever negated out of it.
    ///
    /// Each step splits a value into `quotient + remainder/denominator` with the
    /// remainder in `[0, denominator)`, which `div_euclid` and `rem_euclid` give
    /// for a negative numerator too. Equal quotients fall through to the
    /// fractional remainders; inverting a remainder reverses the order it is
    /// compared in, and the inverted denominator is the old remainder, strictly
    /// smaller than the value it came from, so the steps descend and terminate.
    fn cmp(&self, other: &Self) -> Ordering {
        let (mut left, mut right) = (*self, *other);
        let mut inverted = false;
        loop {
            let (left_quotient, left_rest) = left.quo_rem();
            let (right_quotient, right_rest) = right.quo_rem();
            let mut ordering = left_quotient.cmp(&right_quotient);
            if ordering == Ordering::Equal {
                match (left_rest, right_rest) {
                    (0, 0) => return Ordering::Equal,
                    // One value is exactly its quotient, so it is the smaller.
                    (0, _) => ordering = Ordering::Less,
                    (_, 0) => ordering = Ordering::Greater,
                    _ => {
                        (left, right) = (left.invert(left_rest), right.invert(right_rest));
                        inverted = !inverted;
                        continue;
                    }
                }
            }
            return if inverted {
                ordering.reverse()
            } else {
                ordering
            };
        }
    }
}

impl Rational {
    pub(crate) const ZERO: Rational = Rational { numer: 0, denom: 1 };

    /// Whole part and non-negative rest, valid for either sign because the
    /// denominator is positive.
    fn quo_rem(&self) -> (i128, i128) {
        (
            self.numer.div_euclid(self.denom),
            self.numer.rem_euclid(self.denom),
        )
    }

    /// `denominator / rest`, the reciprocal of the fractional part left by
    /// [`Self::quo_rem`]. Only called with `0 < rest < denominator`.
    fn invert(&self, rest: i128) -> Self {
        Self {
            numer: self.denom,
            denom: rest,
        }
    }

    /// Resolves canonical exact text. A shape defect is the request's fault; a
    /// value that fits the shape but not the domain is a domain breach.
    pub(crate) fn admit(text: &str) -> Outcome<Self> {
        let (negative, body) = text
            .strip_prefix('-')
            .map_or((false, text), |rest| (true, rest));
        let spelling = Spelling::parse(body)
            .filter(|spelling| spelling.canonical(negative))
            .ok_or_else(|| invalid(canonical_message(text)))?;
        let numer = negate(magnitude_of(&spelling.digits())?, negative)?;
        let denom = spelling.denominator(text)?;
        Ok(Self { numer, denom }.reduced())
    }

    pub(crate) fn is_zero(self) -> bool {
        self.numer == 0
    }

    /// Reduced canonical text, the one spelling the profile reports.
    pub(crate) fn text(self) -> String {
        if self.denom == 1 {
            return self.numer.to_string();
        }
        format!("{}/{}", self.numer, self.denom)
    }

    fn reduced(self) -> Self {
        if self.numer == 0 {
            return Self::ZERO;
        }
        let shared = gcd(self.numer, self.denom);
        Self {
            numer: self.numer / shared,
            denom: self.denom / shared,
        }
    }

    /// `self + other` over the least common denominator, so an exact sum needs
    /// no intermediate wider than the domain allows.
    pub(crate) fn add(self, other: Self) -> Option<Self> {
        self.combine(other, false)
    }

    pub(crate) fn sub(self, other: Self) -> Option<Self> {
        self.combine(other, true)
    }

    fn combine(self, other: Self, subtract: bool) -> Option<Self> {
        let shared = gcd(self.denom, other.denom);
        let mine = self.denom / shared;
        let theirs = other.denom / shared;
        // (a/b +/- c/d) = (a*(d/g) +/- c*(b/g)) / (b*(d/g))
        let left = self.numer.checked_mul(theirs)?;
        let right = other.numer.checked_mul(mine)?;
        let numer = if subtract {
            left.checked_sub(right)?
        } else {
            left.checked_add(right)?
        };
        let denom = self.denom.checked_mul(theirs)?;
        Some(Self { numer, denom }.reduced())
    }

    /// Cross-cancelled product, so `(p/q)*(r/s)` admits results that a naive
    /// `p*r` would overflow.
    pub(crate) fn mul(self, other: Self) -> Option<Self> {
        let (mut left, mut right) = (self.numer, other.numer);
        let (mut left_den, mut right_den) = (self.denom, other.denom);
        let shared = gcd(left, right_den);
        left /= shared;
        right_den /= shared;
        let shared = gcd(right, left_den);
        right /= shared;
        left_den /= shared;
        Some(
            Self {
                numer: left.checked_mul(right)?,
                denom: left_den.checked_mul(right_den)?,
            }
            .reduced(),
        )
    }

    /// Quotient, or [`None`] when the divisor is zero or the result leaves the
    /// domain. Callers distinguish those two facts before reaching here.
    pub(crate) fn div(self, other: Self) -> Option<Self> {
        if other.is_zero() {
            return None;
        }
        self.mul(other.flip()?)
    }

    /// Reciprocal with a positive denominator.
    pub(crate) fn flip(self) -> Option<Self> {
        if self.numer == 0 {
            return None;
        }
        let (numer, denom) = if self.numer > 0 {
            (self.denom, self.numer)
        } else {
            (self.denom.checked_neg()?, self.numer.checked_neg()?)
        };
        Some(Self { numer, denom }.reduced())
    }

    /// `self^exponent` under the declared exponent bound, as an exact ratio.
    fn pow(self, exponent: i8) -> Option<Self> {
        let mut product = Self { numer: 1, denom: 1 };
        for _ in 0..exponent.unsigned_abs() {
            product = product.mul(self)?;
        }
        if exponent < 0 {
            product.flip()
        } else {
            Some(product)
        }
    }
}

/// Absolute value as `u128`, so `i128::MIN` stays a domain member. Callers pass
/// only ASCII-digit runs they have already validated, which matters because
/// `str::parse` would also accept a `+` sign and a sign is never canonical here.
fn magnitude_of(digits: &str) -> Result<u128, (Refusal, String)> {
    digits
        .parse::<u128>()
        .map_err(|_| domain(format!("{digits:?} leaves the declared i128 domain")))
}

/// True when every character is a zero digit, used to reject redundant zero
/// spellings that would otherwise give one value several identities.
fn all_zero(part: &str) -> bool {
    part.bytes().all(|byte| byte == b'0')
}

fn negate(magnitude: u128, negative: bool) -> Result<i128, (Refusal, String)> {
    let ceiling = i128::MAX as u128;
    if negative {
        if magnitude == ceiling + 1 {
            return Ok(i128::MIN);
        }
        if magnitude > ceiling {
            return Err(domain("the value leaves the declared i128 domain"));
        }
        return Ok(-(magnitude as i128));
    }
    i128::try_from(magnitude).map_err(|_| domain("the value leaves the declared i128 domain"))
}

fn power_of_ten(exponent: u32) -> Option<u128> {
    10u128.checked_pow(exponent)
}

/// Greatest common divisor of `value` and a positive `bound`, without negating
/// anything, so `i128::MIN` reduces correctly.
fn gcd(value: i128, bound: i128) -> i128 {
    let mut remainder = value.rem_euclid(bound);
    let mut divisor = bound;
    while remainder != 0 {
        let next = divisor % remainder;
        divisor = remainder;
        remainder = next;
    }
    divisor
}

/// The unsigned shape of exact text, split before any digit run is read.
enum Spelling<'a> {
    /// `int`, including an `int.frac` whose fraction is all zeros.
    Integer(&'a str),
    /// `int.frac`, the fraction carrying no trailing zeros.
    Decimal(&'a str, &'a str),
    /// `int/int`.
    Ratio(&'a str, &'a str),
}

impl<'a> Spelling<'a> {
    /// The shape of unsigned text, or `None` when it has none: a fraction or a
    /// divisor must be a non-empty digit run, and a divisor has no leading zero.
    fn parse(body: &'a str) -> Option<Self> {
        match (body.split_once('.'), body.split_once('/')) {
            (Some((integer, fraction)), _) => Self::decimal(integer, fraction),
            (None, Some((numerator, divisor))) => (digit_run(divisor) && !divisor.starts_with('0'))
                .then_some(Self::Ratio(numerator, divisor)),
            (None, None) => Some(Self::Integer(body)),
        }
    }

    /// Trailing fractional zeros state no value, so they are dropped before any
    /// digit run is assembled. Keeping them would push a long all-zero fraction
    /// past the domain check even though its canonical form fits comfortably.
    fn decimal(integer: &'a str, fraction: &'a str) -> Option<Self> {
        if !digit_run(fraction) {
            return None;
        }
        Some(match fraction.trim_end_matches('0') {
            "" => Self::Integer(integer),
            significant => Self::Decimal(integer, significant),
        })
    }

    fn integer(&self) -> &'a str {
        match self {
            Self::Integer(integer) | Self::Decimal(integer, _) | Self::Ratio(integer, _) => integer,
        }
    }

    /// Canonical form carries one spelling per value: a digit run with no
    /// leading zeros and no signed zero. A fixed-scale zero such as `0.00` stays
    /// admissible because that is precisely what a bounded-decimal report emits;
    /// `-0.00` is not. A zero ratio merely repeats the plain zero.
    fn canonical(&self, negative: bool) -> bool {
        let integer = self.integer();
        let zero = all_zero(integer);
        let unpadded = !(integer.len() > 1 && integer.starts_with('0'));
        digit_run(integer)
            && unpadded
            && match self {
                Self::Integer(_) => !(zero && negative),
                Self::Decimal(..) => true,
                Self::Ratio(..) => !zero,
            }
    }

    /// The digits of the numerator's magnitude.
    fn digits(&self) -> String {
        match self {
            Self::Decimal(integer, fraction) => format!("{integer}{fraction}"),
            Self::Integer(integer) | Self::Ratio(integer, _) => integer.to_string(),
        }
    }

    /// The positive denominator the spelling states.
    fn denominator(&self, text: &str) -> Outcome<i128> {
        let denom = match self {
            Self::Integer(_) => 1,
            Self::Decimal(_, fraction) => power_of_ten(fraction.len() as u32).ok_or_else(|| {
                domain(format!(
                    "{text:?} needs a decimal scale the i128 domain cannot hold"
                ))
            })?,
            Self::Ratio(_, divisor) => magnitude_of(divisor)?,
        };
        // Every spelling states a denominator of at least one, so only the
        // signed domain can refuse it.
        i128::try_from(denom)
            .map_err(|_| domain(format!("{text:?} leaves the declared i128 domain")))
    }
}

/// True for a non-empty run of ASCII digits.
fn digit_run(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
}

/// The one spelling the profile uses for an admitted value.
fn canonical_message(text: &str) -> String {
    format!(
        "{text:?} is not canonical exact text: expected an ASCII `-?int`, `int.frac` or \
         `int/int` with a positive denominator, no leading zeros and no signed zero"
    )
}

/// A composed result, already carrying the unit its value will be reported in.
struct Combined {
    base: Rational,
    dimension: Dimension,
    report_unit: BTreeMap<String, i8>,
}

impl Admitted<'_> {
    /// Identity of the declared problem. It is computed before any arithmetic,
    /// so a declaration that later refuses still carries what it refused under.
    fn identity(&self) -> Identity {
        let declaration = json!({
            "profile": self.profile.name(),
            "semantics_version": PROFILE_SEMANTICS_VERSION,
            "representation": portable(self.representation),
            "operation": portable(self.operation),
            "lhs": self.lhs.canonical(),
            "rhs": self.rhs.canonical(),
            "output_unit": match self.output_unit {
                Some(unit) => canonical_unit(unit),
                None => Value::Null,
            },
        });
        Identity {
            profile: self.profile.name().to_string(),
            semantics_version: PROFILE_SEMANTICS_VERSION,
            implementation: env!("CARGO_PKG_VERSION").to_string(),
            hash: crate::graph::stable_hash(declaration),
        }
    }

    /// Runs the declared calculation under the declared representation.
    fn compute(&self, identity: &Identity) -> Outcome<Evaluated> {
        let lhs = Sized::resolve(&self.lhs, "left")?;
        let rhs = Sized::resolve(&self.rhs, "right")?;
        let combined = self.combine(&lhs, &rhs)?;
        let (scale, dimension) = unit_scale(&combined.report_unit)?;
        if dimension != combined.dimension {
            return Err((
                Refusal::IncompatibleUnits,
                format!(
                    "the reporting unit ({}) cannot express the result dimension ({}) by an exact \
                     scale; a conversion outside the template is refused",
                    dimension_note(dimension),
                    dimension_note(combined.dimension)
                ),
            ));
        }
        let value = combined
            .base
            .div(scale)
            .ok_or_else(|| overflow("unit conversion"))?;
        let reported = self.report(value)?;
        Ok(Evaluated {
            identity: identity.clone(),
            operation: self.operation,
            representation: self.representation,
            dimension,
            unit: UnitDecl(combined.report_unit),
            exact: value.text(),
            reported,
            // The bounded report and its residual are both exact statements about
            // the kept value, so this is a computation rather than an estimate.
            evidence: EvidenceClass::ExactComputation,
        })
    }

    /// Combines the resolved operands under the declared operation.
    fn combine(&self, lhs: &Sized<'_>, rhs: &Sized<'_>) -> Outcome<Combined> {
        if self.operation.additive() {
            self.additive(lhs, rhs)
        } else {
            self.multiplicative(lhs, rhs)
        }
    }

    /// The bounded-decimal report the representation asks for, if any.
    fn report(&self, value: Rational) -> Outcome<Option<Reported>> {
        match self.representation {
            Representation::Exact => Ok(None),
            Representation::BoundedDecimal { scale, rounding } => {
                bounded(value, scale, rounding).map(Some)
            }
            Representation::Floating | Representation::Interval => {
                // `evaluate` refuses these before computing; repeating the refusal
                // here keeps a future caller from getting a silent exact coercion.
                Err((
                    Refusal::UnsupportedRepresentation,
                    format!(
                        "no implementation is installed for {}; this template installs exact and \
                         bounded_decimal",
                        portable(self.representation)
                    ),
                ))
            }
        }
    }

    /// The unit a result is reported in: the declared one when the request
    /// supplies it, and only otherwise the unit `compose` derives from the
    /// operands. Deriving that unit can itself fail against the template's bounds,
    /// so a declared reporting unit must not be judged by a composed form it
    /// replaces: refusing a calculable problem over a unit nobody reads would
    /// invent a constraint the profile never declared.
    fn reporting_unit<F>(&self, compose: F) -> Outcome<BTreeMap<String, i8>>
    where
        F: FnOnce() -> Outcome<BTreeMap<String, i8>>,
    {
        match self.output_unit {
            Some(unit) => Ok(unit.clone()),
            None => compose(),
        }
    }

    /// Adds or subtracts after requiring one dimension. Operands need not name
    /// the same unit, only the same dimension: `1 km + 500 m` is one calculation.
    fn additive(&self, lhs: &Sized<'_>, rhs: &Sized<'_>) -> Outcome<Combined> {
        let differing = axes_note(lhs.dimension, rhs.dimension);
        if !differing.is_empty() {
            return Err((
                Refusal::IncompatibleUnits,
                format!(
                    "cannot {} operands declaring different dimensions ({})",
                    self.operation.verb(),
                    differing
                ),
            ));
        }
        let base = if self.operation == BinaryOp::Add {
            lhs.base.add(rhs.base)
        } else {
            lhs.base.sub(rhs.base)
        }
        .ok_or_else(|| overflow(self.operation.verb()))?;
        Ok(Combined {
            base,
            dimension: lhs.dimension,
            report_unit: self.reporting_unit(|| Ok(lhs.unit.clone()))?,
        })
    }

    /// Multiplies or divides, composing units and dimensions exactly.
    fn multiplicative(&self, lhs: &Sized<'_>, rhs: &Sized<'_>) -> Outcome<Combined> {
        let divide = self.operation == BinaryOp::Divide;
        // The operand's own value decides this, not its scaled form: a nonzero
        // quantity in a tiny unit is still not a zero divisor.
        if divide && rhs.value.is_zero() {
            return Err(domain(
                "division by zero is outside the exact domain; no reciprocal exists to divide by",
            ));
        }
        let report_unit = self.reporting_unit(|| compose_units(lhs.unit, rhs.unit, divide))?;
        let dimension = if divide {
            lhs.dimension.checked_sub(rhs.dimension)
        } else {
            lhs.dimension.checked_add(rhs.dimension)
        }
        .ok_or_else(|| overflow(self.operation.verb()))?;
        let base = if divide {
            lhs.base.div(rhs.base)
        } else {
            lhs.base.mul(rhs.base)
        }
        .ok_or_else(|| overflow(self.operation.verb()))?;
        Ok(Combined {
            base,
            dimension,
            report_unit,
        })
    }
}

/// One admitted operand together with what its declared unit makes it worth.
struct Sized<'a> {
    /// The operand's own exact value.
    value: Rational,
    /// That value in the template's base units.
    base: Rational,
    dimension: Dimension,
    unit: &'a BTreeMap<String, i8>,
}

impl<'a> Sized<'a> {
    fn resolve(operand: &AdmittedOperand<'a>, side: &str) -> Outcome<Self> {
        let (value, unit) = operand.value(side)?;
        let (scale, dimension) = unit_scale(unit)?;
        Ok(Self {
            base: value.mul(scale).ok_or_else(|| overflow("unit scaling"))?,
            value,
            dimension,
            unit,
        })
    }
}

/// Exact scale and dimension of one unit declaration, from the closed registry.
pub(crate) fn unit_scale(unit: &BTreeMap<String, i8>) -> Outcome<(Rational, Dimension)> {
    let mut scale = Rational { numer: 1, denom: 1 };
    let mut dimension = Dimension::SCALAR;
    for (symbol, exponent) in unit {
        let def = unit_def(symbol).ok_or_else(|| {
            (
                Refusal::UnsupportedUnit,
                format!(
                    "{symbol} is not in the closed unit template; name a supported symbol or \
                     convert it upstream"
                ),
            )
        })?;
        let factor = Rational {
            numer: def.numer,
            denom: def.denom,
        };
        scale = scale
            .mul(
                factor
                    .pow(*exponent)
                    .ok_or_else(|| overflow("the unit scale"))?,
            )
            .ok_or_else(|| overflow("the unit scale"))?;
        dimension = dimension
            .checked_add(
                def.dimension
                    .checked_scaled(*exponent)
                    .ok_or_else(|| overflow("the unit dimension"))?,
            )
            .ok_or_else(|| overflow("the unit dimension"))?;
    }
    Ok((scale, dimension))
}

/// Product or quotient of two unit declarations, kept inside the declared
/// exponent bound so a composed unit stays within the template's own contract.
pub(crate) fn compose_units(
    lhs: &BTreeMap<String, i8>,
    rhs: &BTreeMap<String, i8>,
    divide: bool,
) -> Outcome<BTreeMap<String, i8>> {
    let mut composed = lhs.clone();
    for (symbol, exponent) in rhs {
        let current = composed.get(symbol).copied().unwrap_or(0);
        let next = if divide {
            current.checked_sub(*exponent)
        } else {
            current.checked_add(*exponent)
        }
        .ok_or_else(|| overflow("the composed unit exponent"))?;
        if out_of_range(next) {
            return Err((
                Refusal::Overflow,
                format!(
                    "composing the units would need {symbol}^{next}, past the declared exponent \
                     bound \u{b1}{MAX_UNIT_EXPONENT}; the template refuses rather than widening it"
                ),
            ));
        }
        if next == 0 {
            composed.remove(symbol);
        } else {
            composed.insert(symbol.clone(), next);
        }
    }
    // A profile that reported a unit it could not admit would hand back a
    // declaration its own admission rule rejects.
    if composed.len() > MAX_UNIT_FACTORS {
        return Err((
            Refusal::DomainViolation,
            format!(
                "composing the units would name {} distinct factors, past the declared bound of \
                 {MAX_UNIT_FACTORS}; reduce the expression instead of reporting an unadmissible unit",
                composed.len()
            ),
        ));
    }
    Ok(composed)
}

/// Axes on which two dimensions disagree, with their exponents, or empty.
pub(crate) fn axes_note(lhs: Dimension, rhs: Dimension) -> String {
    let mut note = Vec::new();
    for (axis, mine, theirs) in [
        ("length", lhs.length, rhs.length),
        ("mass", lhs.mass, rhs.mass),
        ("time", lhs.time, rhs.time),
    ] {
        if mine != theirs {
            note.push(format!("{axis} {mine} vs {theirs}"));
        }
    }
    note.join(", ")
}

fn dimension_note(dimension: Dimension) -> String {
    format!(
        "length {}, mass {}, time {}",
        dimension.length, dimension.mass, dimension.time
    )
}

/// The bounded-decimal report: a fixed-scale statement plus the exact residual
/// between it and the kept value.
fn bounded(value: Rational, scale: u32, rounding: Rounding) -> Outcome<Reported> {
    let power = 10i128
        .checked_pow(scale)
        .ok_or_else(|| overflow("the declared decimal scale"))?;
    let numer = value
        .numer
        .checked_mul(power)
        .ok_or_else(|| overflow("the decimal scaling"))?;
    let denom = value.denom;
    // `denom > 0`, so Euclidean division gives the floor and a remainder in
    // `0..denom` without negating any intermediate out of the domain.
    let floor = numer.div_euclid(denom);
    let rest = numer.rem_euclid(denom);
    let digits = if rounds_up(rounding, numer, floor, rest, denom - rest) {
        floor
            .checked_add(1)
            .ok_or_else(|| overflow("the decimal rounding"))?
    } else {
        floor
    };
    let reported = Rational {
        numer: digits,
        denom: power,
    }
    .reduced();
    let residual = value
        .sub(reported)
        .ok_or_else(|| overflow("the exact residual"))?;
    Ok(Reported {
        scale,
        rounding,
        decimal: decimal_text(digits, scale),
        residual: residual.text(),
    })
}

/// Whether `rounding` moves the floor of `numer / denom` up by one, given the
/// remainder `rest` and the distance `beyond` from it to the next multiple.
fn rounds_up(rounding: Rounding, numer: i128, floor: i128, rest: i128, beyond: i128) -> bool {
    match rounding {
        Rounding::Down => false,
        // Ceil: any remainder moves up the number line.
        Rounding::Up => rest != 0,
        // Truncate: a negative floor moves back toward zero.
        Rounding::TowardZero => rest != 0 && numer.is_negative(),
        Rounding::HalfUp => past_half(rest, beyond, numer.is_positive()),
        Rounding::HalfEven => past_half(rest, beyond, floor % 2 != 0),
    }
}

/// Past the midpoint, or on it when the tie breaks upward.
fn past_half(rest: i128, beyond: i128, tie_up: bool) -> bool {
    rest > beyond || (rest == beyond && tie_up)
}

/// Fixed-scale decimal text of a scaled integer, with exactly `scale` fractional
/// digits and never a signed zero.
fn decimal_text(digits: i128, scale: u32) -> String {
    let sign = if digits < 0 { "-" } else { "" };
    let magnitude = digits.unsigned_abs().to_string();
    // The admitted scale is at most `MAX_DECIMAL_SCALE`, so this is lossless.
    let scale = scale as usize;
    if scale == 0 {
        return format!("{sign}{magnitude}");
    }
    let padded = if magnitude.len() > scale {
        magnitude
    } else {
        format!("{}{}", "0".repeat(scale - magnitude.len() + 1), magnitude)
    };
    let (whole, fraction) = padded.split_at(padded.len() - scale);
    format!("{sign}{whole}.{fraction}")
}

/// Serializes a declaration fragment. The template's own types are portable by
/// construction, so this cannot fail for an admitted value.
fn portable<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("a declared fragment is portable")
}

fn canonical_unit(unit: &BTreeMap<String, i8>) -> Value {
    Value::Object(
        unit.iter()
            .map(|(symbol, exponent)| (symbol.clone(), json!(i32::from(*exponent))))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_text_states_its_denominator_or_says_why_it_cannot() {
        let rational = |numer, denom| Ok(Rational { numer, denom });
        assert_eq!(Rational::admit("7"), rational(7, 1));
        assert_eq!(Rational::admit("1"), rational(1, 1));
        assert_eq!(Rational::admit("-0.50"), rational(-1, 2));
        assert_eq!(Rational::admit("3.000"), rational(3, 1));
        assert_eq!(Rational::admit("1/1"), rational(1, 1));
        assert_eq!(Rational::admit("6/4"), rational(3, 2));
        let widest = format!("0.{}1", "0".repeat(37));
        assert_eq!(Rational::admit(&widest), rational(1, 10i128.pow(38)));
        let too_fine = format!("0.{}1", "0".repeat(38));
        assert_eq!(
            Rational::admit(&too_fine),
            Err(domain(format!(
                "{too_fine:?} needs a decimal scale the i128 domain cannot hold"
            )))
        );
        let wide_divisor = format!("1/{}", 1u128 << 127);
        assert_eq!(
            Rational::admit(&wide_divisor),
            Err(domain(format!(
                "{wide_divisor:?} leaves the declared i128 domain"
            )))
        );
        let largest_divisor = format!("1/{}", i128::MAX);
        assert_eq!(Rational::admit(&largest_divisor), rational(1, i128::MAX));
    }
}
