//! Narrow, pure expression adapter to the pinned RustyRedDB equality engine.

use std::fmt;
use std::time::Instant;

use egraph::{Atom, ContentHash, CostModel, Engine, RulePack, Schedule, TermValue};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};

use super::{ExecutionContext, ExecutionReceipt, OperationExecutor};
use crate::contracts::{check_json_bounds, EvidenceClass};
use crate::{CostEstimate, ExecutorKind, Operation, OperationKind};

pub(crate) const AFFORDANCE_ID: &str = "equality.rewrite";
const BACKEND_REVISION: &str = "bf6e58ef633de88ae6e0816a9ac43db0bce6b942";
const MAX_NODES: usize = 127;
const MAX_ITERATIONS: usize = 16;
const RULESET: &str = "simplify";

// The pinned upstream parity fixture's rule pack. The only rule merges an
// existing Add node with its existing left child; it introduces no terms.
const ADD_ZERO: &str = r#"
(datatype Math (Num i64) (Add Math Math :cost 10))
(ruleset simplify)
(rewrite (Add x (Num 0)) x :ruleset simplify)
"#;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Profile {
    I64AddZeroV1,
}

impl Profile {
    fn pack(self) -> RulePack {
        match self {
            Self::I64AddZeroV1 => RulePack::new(ADD_ZERO, CostModel::default()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    profile: Profile,
    expression: IntExpr,
    max_iterations: usize,
    expected_rule_pack: Option<ContentHash>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum IntExpr {
    Integer(
        #[serde(
            deserialize_with = "deserialize_integer",
            serialize_with = "serialize_integer"
        )]
        i64,
    ),
    Add(Box<[IntExpr; 2]>),
}

fn deserialize_integer<'de, D: Deserializer<'de>>(de: D) -> Result<i64, D::Error> {
    let text = String::deserialize(de)?;
    let value: i64 = text.parse().map_err(serde::de::Error::custom)?;
    if value.to_string() != text {
        return Err(serde::de::Error::custom("expected a canonical i64 decimal"));
    }
    Ok(value)
}

fn serialize_integer<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

impl fmt::Display for IntExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(value) => write!(f, "(Num {value})"),
            Self::Add(terms) => write!(f, "(Add {} {})", terms[0], terms[1]),
        }
    }
}

impl IntExpr {
    fn nodes(&self) -> usize {
        match self {
            Self::Integer(_) => 1,
            Self::Add(terms) => 1 + terms[0].nodes() + terms[1].nodes(),
        }
    }

    fn from_term(term: &TermValue) -> Result<Self, egraph::Error> {
        if let TermValue::App(name, children) = term {
            match (name.as_str(), children.as_slice()) {
                ("Num", [TermValue::Atom(Atom::I64(value))]) => return Ok(Self::Integer(*value)),
                ("Add", [left, right]) => {
                    return Ok(Self::Add(Box::new([
                        Self::from_term(left)?,
                        Self::from_term(right)?,
                    ])));
                }
                _ => {}
            }
        }
        Err(egraph::Error::Invalid(
            "extracted term is outside the admitted expression profile".into(),
        ))
    }
}

impl Request {
    fn parse(input: &Value) -> Result<Self, String> {
        check_json_bounds(input).map_err(|err| err.to_string())?;
        let request = Self::deserialize(input).map_err(|err| err.to_string())?;
        if !(1..=MAX_ITERATIONS).contains(&request.max_iterations) {
            return Err(format!("max_iterations must be in 1..={MAX_ITERATIONS}"));
        }
        if request.expression.nodes() > MAX_NODES {
            return Err(format!("the expression exceeds {MAX_NODES} nodes"));
        }
        Ok(request)
    }

    fn run(&self, pack: RulePack) -> Result<Value, egraph::Error> {
        let costs = pack.cost_model.clone();
        let mut engine = Engine::new(pack)?;
        let root = engine.root(&self.expression.to_string())?;
        let saturation = engine.saturate(Schedule::FixedPoint {
            rulesets: vec![RULESET.into()],
            max_iterations: self.max_iterations,
        })?;
        let (term, extraction) = engine.extract(root, &costs)?;
        let candidate = IntExpr::from_term(&term.value)?;
        engine.execute(&format!("(check (= {} {candidate}))", self.expression))?;
        Ok(json!({
            "status": "candidate",
            "profile": self.profile,
            "max_iterations": self.max_iterations,
            "input": self.expression,
            "candidate": candidate,
            "assurance": "same_engine_equality_check",
            "saturation": saturation,
            "extraction": extraction,
        }))
    }
}

/// Native executor for the installed pure expression profile.
pub struct EqualityExecutor;

impl OperationExecutor for EqualityExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::EqualityRewrite
    }

    fn execute(&self, op: &Operation, _ctx: &ExecutionContext) -> ExecutionReceipt {
        let request = match Request::parse(&op.input_key) {
            Ok(request) => request,
            Err(error) => {
                return identify_engine(refusal(
                    op,
                    json!({"status": "invalid_input", "error": error}),
                ));
            }
        };
        let pack = request.profile.pack();
        if request
            .expected_rule_pack
            .as_ref()
            .is_some_and(|expected| expected != &pack.id)
        {
            return identify_engine(refusal(
                op,
                json!({
                    "status": "stale_rule_pack",
                    "error": "expected rule pack does not match installed profile",
                    "installed_rule_pack": pack.id,
                }),
            ));
        }
        let start = Instant::now();
        let (output, evidence) = match request.run(pack) {
            Ok(output) => (output, EvidenceClass::SolverResult),
            Err(error) => (
                json!({"status": "engine_failure", "error": error.to_string()}),
                EvidenceClass::Unresolved,
            ),
        };
        let cost = CostEstimate {
            latency_ms: start.elapsed().as_secs_f64() * 1_000.0,
            ..CostEstimate::default()
        };
        identify_engine(
            ExecutionReceipt::finalize(op, ExecutorKind::CpuAffordance, cost, output)
                .with_evidence(vec![evidence])
                .with_unobserved_cpu(),
        )
    }
}

pub(super) fn unavailable_receipt(op: &Operation) -> ExecutionReceipt {
    refusal(
        op,
        json!({"status": "unavailable", "error": "no equality executor is registered"}),
    )
}

fn refusal(op: &Operation, output: Value) -> ExecutionReceipt {
    ExecutionReceipt::refused(op, ExecutorKind::CpuAffordance, output).with_unobserved_cpu()
}

fn identify_engine(receipt: ExecutionReceipt) -> ExecutionReceipt {
    receipt.resealed(|receipt| {
        receipt.executor_id = Some("rustyred-egraph".into());
        receipt.executor_version = Some(BACKEND_REVISION.into());
    })
}
