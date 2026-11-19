//! Evidence-aware context construction over resolved typed inputs.
//!
//! The v0 [`crate::FactBlock`] renders strings. This module keeps the typed
//! envelope: every fact knows which producer and pointer it came from, how it
//! was obtained and how good it is, and every omitted fact keeps the same
//! handle so a host can reopen it. Construction never re-reads unresolved
//! binding objects; it pairs the declared input with the resolved input and
//! the producer receipts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::binding::binding_parts;
use crate::contracts::{CoverageScope, EvidenceClass};
use crate::executors::ExecutionReceipt;
use crate::{estimate_fact_tokens, FactBlock, OperationKind};

/// Where a resolved value came from. `Literal` values were already in the
/// request; `Bound` values were produced by an earlier operation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "origin")]
pub enum FactOrigin {
    Literal,
    Bound { producer: String, path: String },
}

/// One resolved input member with its evidence, ready for packing.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ContextFact {
    /// Field name in the request, or the array index for positional members.
    pub label: String,
    pub value: Value,
    pub origin: FactOrigin,
    pub evidence: EvidenceClass,
    /// Producer's recorded quality; `None` when the producer recorded none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<CoverageScope>,
    /// Canonical one-line rendering used for token accounting.
    pub line: String,
}

impl ContextFact {
    pub fn producer(&self) -> Option<&str> {
        match &self.origin {
            FactOrigin::Bound { producer, .. } => Some(producer),
            FactOrigin::Literal => None,
        }
    }

    fn tokens(&self) -> u64 {
        estimate_fact_tokens(&self.line) + 1
    }
}

/// The typed input a synthesis step receives after binding resolution.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ResolvedContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    pub facts: Vec<ContextFact>,
}

impl ResolvedContext {
    /// Pair the declared input (with binding objects) with the resolved input
    /// and the producer receipts. Values are taken only from `resolved`.
    #[must_use]
    pub fn from_resolved_input(
        declared: &Value,
        resolved: &Value,
        receipts: &BTreeMap<String, ExecutionReceipt>,
    ) -> Self {
        let mut context = Self::default();
        match (declared, resolved) {
            (Value::Object(declared_fields), Value::Object(resolved_fields)) => {
                for (key, value) in resolved_fields {
                    if matches!(key.as_str(), "instruction" | "prompt") && value.is_string() {
                        context.instruction = value.as_str().map(str::to_string);
                        continue;
                    }
                    let binding = declared_fields.get(key).and_then(binding_parts);
                    context.push_fact(key.clone(), value, binding, receipts);
                }
            }
            (_, Value::Object(resolved_fields)) => {
                for (key, value) in resolved_fields {
                    if matches!(key.as_str(), "instruction" | "prompt") && value.is_string() {
                        context.instruction = value.as_str().map(str::to_string);
                        continue;
                    }
                    context.push_fact(key.clone(), value, None, receipts);
                }
            }
            _ => {
                let binding = binding_parts(declared);
                context.push_fact(String::new(), resolved, binding, receipts);
            }
        }
        context
    }

    fn push_fact(
        &mut self,
        label: String,
        value: &Value,
        binding: Option<(&str, &str)>,
        receipts: &BTreeMap<String, ExecutionReceipt>,
    ) {
        let (origin, receipt) = match binding {
            Some((producer, path)) => (
                FactOrigin::Bound {
                    producer: producer.to_string(),
                    path: path.to_string(),
                },
                receipts.get(producer),
            ),
            None => (FactOrigin::Literal, None),
        };
        let evidence = receipt.map_or(EvidenceClass::ModelHypothesis, evidence_of);
        let quality = receipt.map(|receipt| receipt.cost.quality);
        let coverage = receipt.and_then(|receipt| {
            receipt
                .coverage
                .as_ref()
                .map(|coverage| coverage.scope.clone())
        });
        // A pointer selects one value; it stays one fact so an omission handle
        // names exactly what was left out. Whole-output bindings may render as
        // relation lines.
        let lines = match &origin {
            FactOrigin::Bound { path, .. } if !path.is_empty() && pair_lines(value).is_none() => {
                vec![value.to_string()]
            }
            _ => fact_lines(value),
        };
        for line in lines {
            let line = if label.is_empty() {
                line
            } else {
                format!("{label}: {line}")
            };
            self.facts.push(ContextFact {
                label: label.clone(),
                value: value.clone(),
                origin: origin.clone(),
                evidence: evidence.clone(),
                quality,
                coverage: coverage.clone(),
                line,
            });
        }
    }
}

/// How a producer's result was obtained. Structural checks stay structural;
/// model output stays a hypothesis until an external observation says more.
#[must_use]
pub fn evidence_of(receipt: &ExecutionReceipt) -> EvidenceClass {
    if !receipt.evidence.is_empty() {
        return receipt.evidence[0].clone();
    }
    if receipt.error.is_some() || receipt.output.get("error").is_some() {
        return EvidenceClass::Unresolved;
    }
    match receipt.kind {
        OperationKind::VerificationCheck => EvidenceClass::StructuralValidation,
        OperationKind::ConstraintCheck | OperationKind::ConstraintOptimize => {
            EvidenceClass::SolverResult
        }
        OperationKind::NeuralSynthesis => EvidenceClass::ModelHypothesis,
        _ => EvidenceClass::ExactComputation,
    }
}

/// A fact left out of the packet, with the handle needed to reopen it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Omission {
    pub label: String,
    pub producer: String,
    pub path: String,
    pub evidence: EvidenceClass,
    pub reason: String,
}

/// Bounded, evidence-aware prompt material. `render` describes what is actually
/// supplied, including uncertainty and omissions, instead of calling every
/// fact exact.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ContextPacket {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    pub facts: Vec<ContextFact>,
    pub omissions: Vec<Omission>,
    pub injected_tokens: u64,
    pub total_available: usize,
    pub truncated: bool,
}

impl ContextPacket {
    /// Pack facts under a token budget. Facts keep their declared order so a
    /// mandatory first fact is never dropped in favor of a later one; every
    /// dropped fact becomes an omission with its producer handle.
    #[must_use]
    pub fn pack(context: &ResolvedContext, token_budget: u64) -> Self {
        let mut packet = Self {
            instruction: context.instruction.clone(),
            total_available: context.facts.len(),
            ..Self::default()
        };
        for fact in &context.facts {
            let cost = fact.tokens();
            if packet.injected_tokens + cost > token_budget {
                packet.truncated = true;
                packet
                    .omissions
                    .push(omission_of(fact, "did not fit the token budget"));
                continue;
            }
            packet.injected_tokens += cost;
            packet.facts.push(fact.clone());
        }
        packet
    }

    /// The prompt text. Each fact line names its evidence class and, for
    /// non-exact evidence, its recorded quality and coverage.
    #[must_use]
    pub fn render(&self) -> String {
        let mut lines: Vec<String> = self.facts.iter().map(rendered_line).collect();
        if self.truncated {
            lines.push(format!(
                "({} of {} facts shown; {} omitted, reopenable by handle)",
                self.facts.len(),
                self.total_available,
                self.omissions.len()
            ));
        }
        let facts = lines.join("\n");
        let instruction = self.instruction.as_deref().unwrap_or("");
        let residual = residual_instruction(&self.facts, &self.omissions);
        if instruction.is_empty() {
            format!("Facts:\n{facts}\n\n{residual}")
        } else {
            format!("{instruction}\n\nFacts:\n{facts}\n\n{residual}")
        }
    }

    /// The v0 string block for hosts that only consume `FactBlock`.
    #[must_use]
    pub fn fact_block(&self) -> FactBlock {
        FactBlock {
            facts: self.facts.iter().map(|fact| fact.line.clone()).collect(),
            injected_tokens: self.injected_tokens,
            truncated: self.truncated,
            total_available: self.total_available,
        }
    }
}

fn rendered_line(fact: &ContextFact) -> String {
    let class = serde_json::to_value(&fact.evidence)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unresolved".to_string());
    let mut line = format!("{} [{class}]", fact.line);
    if fact.evidence != EvidenceClass::ExactComputation {
        if let Some(quality) = fact.quality {
            line.push_str(&format!(" (q={quality:.2}"));
            if let Some(coverage) = &fact.coverage {
                line.push_str(&format!(", cov={}", coverage_name(coverage)));
            }
            line.push(')');
        }
    }
    line
}

fn omission_of(fact: &ContextFact, reason: &str) -> Omission {
    let (producer, path) = match &fact.origin {
        FactOrigin::Bound { producer, path } => (producer.clone(), path.clone()),
        FactOrigin::Literal => (String::new(), String::new()),
    };
    Omission {
        label: fact.label.clone(),
        producer,
        path,
        evidence: fact.evidence.clone(),
        reason: reason.to_string(),
    }
}

/// Describe the evidence actually supplied. Never tells the model that
/// uncertain or partial material is exact. Wording is bounded: it names the
/// classes present, not a paragraph per fact.
#[must_use]
pub fn residual_instruction(facts: &[ContextFact], omissions: &[Omission]) -> String {
    let classes: std::collections::BTreeSet<String> = facts
        .iter()
        .map(|fact| class_name(&fact.evidence))
        .collect();
    let only_exact = classes.len() == 1 && classes.contains("exact_computation");
    if only_exact && omissions.is_empty() {
        return "The facts above are exact over their inputs. Do not recompute them.".to_string();
    }
    let mut instruction = format!(
        "Facts are labeled by evidence class: {}. Only exact_computation is exact over its inputs; other classes are claims with the stated quality and coverage, not verified truth.",
        classes.iter().cloned().collect::<Vec<_>>().join(", ")
    );
    if facts.is_empty() {
        instruction.push_str(" No facts were supplied.");
    }
    if !omissions.is_empty() {
        instruction
            .push_str(" Omitted facts keep producer handles; a partial set is not exhaustive.");
    }
    instruction
}

fn class_name(class: &EvidenceClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unresolved".to_string())
}

fn coverage_name(coverage: &CoverageScope) -> String {
    serde_json::to_value(coverage)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

fn fact_lines(value: &Value) -> Vec<String> {
    pair_lines(value).unwrap_or_else(|| vec![value.to_string()])
}

fn pair_lines(output: &Value) -> Option<Vec<String>> {
    let pairs = output
        .get("closure")
        .and_then(Value::as_array)
        .or_else(|| output.as_array())?;
    let is_relation = !pairs.is_empty()
        && pairs.iter().all(|pair| {
            pair.as_array().is_some_and(|items| {
                items.len() >= 2 && items[0].is_string() && items[1].is_string()
            })
        });
    is_relation.then(|| {
        pairs
            .iter()
            .filter_map(|pair| {
                let pair = pair.as_array()?;
                Some(format!("{},{}", pair[0].as_str()?, pair[1].as_str()?))
            })
            .collect()
    })
}
