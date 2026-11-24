# W12 — Exact unit calculation

## Admitted profile

The standalone Rust and JSON entry points in `compute_offload::numeric`
evaluate one binary arithmetic operation over exact rational or decimal-text
quantities. The `rational_si_units_v1` profile uses a closed exact registry for
length, mass, time, and dimensionless calculations. Compatible quantities can
be converted into a declared output unit. Missing input, upstream error,
incompatible dimensions, unsupported declarations, and arithmetic outside the
profile's checked integer domain are distinct refusals, never zero or success.

An optional bounded decimal report declares the scale and rounding rule and
retains the exact rational result and the exact rounding residual. The result's
identity includes the representation and units. Exact computation is over the
supplied declarations; it does not establish the accuracy of the input
measurements or the validity of the host's interpretation.

## Evidence and limits

`tests/numerical_profile.rs` covers exact metric unit conversion, explicit
rounding rules and residuals, changed problem identities, typed and JSON
entry-point parity, and bad input, domain and overflow refusals.

The integration regression exposed a panic when an untrusted unit exponent was
the smallest `i8`. Admission now compares directly against the signed range,
so that input returns a typed refusal. The 15 exact-only numerical tests,
focused Clippy with `-D warnings`, and formatting passed.

The review follow-up tests that explicit reporting units replace rather than
inherit limits from an unused default composition, and that emitted decimal
zero and trailing fractional zeros can be read back without changing the
rational value. Fixed-scale directional rounding must stay strictly below one
unit in the last place. Checked intermediate arithmetic can still refuse a
calculation even when its reduced final result would fit.

This is initial evidence for CO-NUM-01/T29, not general numerical
qualification. There is no planner/MCP integration, external SymPy or Numbat
integration, symbolic formula evaluation, or optimization solver in this
scalar profile.

## Exact rational enclosures

The separate Rust `Enclosure` profile uses the same checked rational arithmetic
and unit declarations. Its endpoints serialize as exact reduced strings and
are re-admitted on read. Arithmetic contains the values of the declared
intervals; a zero-crossing or zero-touching interval cannot establish strict
positivity, and a divisor containing zero is refused. Overflow is a refusal,
not an approximation. This does not qualify floating or transcendental
enclosures, linked-operand tightening, or a planner/MCP route.

## Cross-language value fixture

Run `cargo test --locked --no-default-features --test polyglot_values -- --ignored`
to exercise a Python stdlib host against the public Rust numeric and neutral
result contracts. Python independently checks a large integer and rational
result, and verifies the scale and residual of a bounded decimal report. The
Rust validator receives envelopes Python serialized from its own computed
amounts. Their explicit null, omitted fields, false, exact zero, empty output
and Unicode come from the Rust request, so they show that Python's `json`
preserves each through a round trip, not that Python produced them. A generic
JSON number is refused where the fixture schema declares exact text.

The test is opt-in so the normal Rust test run needs no interpreter. It
does not establish time-zone, non-finite, tie, or adapter-wide semantics.
