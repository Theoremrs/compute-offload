//! Evidence-aware context construction over resolved typed inputs.
//!
//! The v0 [`crate::FactBlock`] renders strings. This module keeps the typed
//! envelope: every fact knows which producer and pointer it came from, how it
//! was obtained and how good it is, and every omitted fact keeps whatever
//! handle reopens it — a producer pointer for a derived value, an exact source
//! citation for corpus text — or says plainly that nothing does. Construction
//! never re-reads unresolved binding objects; it pairs the declared input with
//! the resolved input and the producer receipts, or reopens cited corpus text
//! under the grant in hand.
//!
//! Two packing paths exist, and they differ in what they claim:
//!
//! - [`ContextPacket::pack`] is the legacy path. It budgets the raw
//!   materialized fact lines at a chars/4 heuristic, which excludes the
//!   instruction, evidence labels, omission summary and residual instruction
//!   that `render` emits, so it undercounts the prompt actually sent. Such a
//!   packet reports [`PackBasis::Heuristic`] and `verified == false`; its
//!   token figure is an estimate and is never a limit check.
//! - [`StrictPacket::pack`] accounts for the full rendered request against an
//!   exact target-tokenizer measurement or an explicit conservative bound,
//!   including the host's stable prefix, tool overhead and reserved output. A
//!   limit it can neither measure nor bound leaves fit [`Fit::Unverified`] and
//!   never reports success; a bound whose condition nobody attested stays
//!   unverified too, which is the correct basis for a tokenizer owned by someone
//!   else. Mandatory material that cannot fit yields [`Fit::NeedsMoreBudget`]
//!   with the shortfall; no fact is dropped silently, and support/qualification
//!   groups ship whole or not at all. [`Material::evidence`] takes the caller's
//!   typed support/qualification/disconfirmation declarations, resolves them
//!   against the context being packed, and folds them into those groups
//!   transitively, so budget pressure cannot select a claim stripped of the
//!   evidence declared for it — including evidence that contradicts it.
//!
//! Above both paths sits one optional, opt-in layer: [`ranking::Policy`]. It
//! changes only which *optional* unit a tight limit gives up first, scoring the
//! units [`Material`] already protects — never their composition, the limit
//! verdict, the token basis or the omission handles. With no policy declared, or
//! with an inert one, truncation stays what it has always been: declared order.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod ranking;

use self::ranking::{preference, Components, Policy, Unit, UnitScore};
use crate::binding::binding_parts;
use crate::contracts::{CoverageScope, EvidenceClass, RunId};
use crate::corpus::{CorpusAccess, CorpusError, FileCorpus, SourceCitation};
use crate::executors::ExecutionReceipt;
use crate::{estimate_fact_tokens, FactBlock, OperationKind};

/// Where a resolved value came from. `Literal` values were already in the
/// request; `Bound` values were produced by an earlier operation; `Source`
/// values are the text of one cited corpus range.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "origin")]
pub enum FactOrigin {
    Literal,
    Bound {
        producer: String,
        path: String,
    },
    /// The exact bytes [`SourceCitation`] names. The citation is an identifier,
    /// not authority: the text only enters a fact by reopening it under a grant
    /// the host holds now.
    Source {
        citation: SourceCitation,
    },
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
            FactOrigin::Literal | FactOrigin::Source { .. } => None,
        }
    }

    /// The source range this fact was read from, when it came from the corpus
    /// rather than a producer or the request itself.
    pub fn source_citation(&self) -> Option<&SourceCitation> {
        match &self.origin {
            FactOrigin::Source { citation } => Some(citation),
            FactOrigin::Literal | FactOrigin::Bound { .. } => None,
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
        let Value::Object(resolved_fields) = resolved else {
            context.push_fact(String::new(), resolved, binding_parts(declared), receipts);
            return context;
        };
        let declared_fields = declared.as_object();
        for (key, value) in resolved_fields {
            if matches!(key.as_str(), "instruction" | "prompt") && value.is_string() {
                context.instruction = value.as_str().map(str::to_string);
                continue;
            }
            let binding = declared_fields
                .and_then(|fields| fields.get(key))
                .and_then(binding_parts);
            context.push_fact(key.clone(), value, binding, receipts);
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
            let line = labeled(&label, line);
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

    /// Add one fact whose entire value is cited corpus text, read here under the
    /// grant in hand rather than supplied by the caller.
    ///
    /// The bytes come from [`FileCorpus::reopen`] on `citation`, so a fact cannot
    /// carry text its own handle does not reopen. That is the whole point of
    /// re-reading: [`crate::corpus::SourceRead`] is a response anyone can build,
    /// so equal source references establish nothing about content. The grant in
    /// hand governs — same store, run, scope, snapshot and unexpired handle, and
    /// the cited range within its byte limit — or the fact is refused with
    /// [`SourceFactError::Denied`] and no text enters the context. A citation
    /// carried over from an earlier process authorizes nothing on its own; it
    /// names what the host chose to read, and this re-read confirms the current
    /// policy still permits exactly those bytes. The fact is a
    /// [`EvidenceClass::SourceAssertion`]: the read establishes what the source
    /// says, not whether it is true.
    pub fn push_source_fact(
        &mut self,
        label: &str,
        corpus: &FileCorpus,
        access: &CorpusAccess,
        run: &RunId,
        citation: &SourceCitation,
    ) -> Result<(), SourceFactError> {
        let read = corpus
            .reopen(access, run, citation)
            .map_err(SourceFactError::Denied)?;
        let Ok(text) = std::str::from_utf8(&read.bytes) else {
            return Err(SourceFactError::NotText);
        };
        let value = Value::String(text.to_string());
        self.facts.push(ContextFact {
            label: label.to_string(),
            line: labeled(label, value.to_string()),
            origin: FactOrigin::Source {
                citation: citation.clone(),
            },
            value,
            evidence: EvidenceClass::SourceAssertion,
            quality: None,
            coverage: None,
        });
        Ok(())
    }
}

/// The rendered line of one fact: the declared label, then its value, so an
/// omission and a rendering name the same thing.
fn labeled(label: &str, line: String) -> String {
    if label.is_empty() {
        line
    } else {
        format!("{label}: {line}")
    }
}

/// Why a cited source range could not become a text fact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum SourceFactError {
    /// The grant in hand does not authorize reopening the cited range; `detail`
    /// is the corpus's own reason. The store decided, so no text was read and no
    /// fact was added — a citation that does not match the live grant introduces
    /// nothing, however it was serialized.
    #[error("grant does not authorize the cited source: {0}")]
    Denied(CorpusError),
    /// The cited range holds bytes that are not UTF-8, so no text fact can claim
    /// them. Lossy conversion would put a rendering in the prompt that the
    /// citation cannot reopen.
    #[error("cited source range is not valid UTF-8 text")]
    NotText,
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
        OperationKind::ConstraintCheck
        | OperationKind::ConstraintOptimize
        | OperationKind::EqualityRewrite
        | OperationKind::UnarySynthesis => EvidenceClass::SolverResult,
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
    /// The exact source range, when the omitted fact was corpus text. An
    /// identifier and not the body: the omitted bytes stay in the corpus and
    /// reopen under a freshly issued grant. A producer fact reopens through
    /// `producer` and `path`, and a literal from the request reopens nowhere,
    /// so neither carries a citation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation: Option<SourceCitation>,
}

impl Omission {
    /// Whether the material behind this omission can be fetched again: it cites
    /// the range it was read from, or names the producer and pointer that made
    /// it. A literal has neither, so the render says so rather than promising a
    /// handle that does not exist.
    fn reopenable(&self) -> bool {
        self.citation.is_some() || !self.producer.is_empty()
    }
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
    /// Legacy heuristic charge: chars/4 of each materialized fact line plus one
    /// token per line join. It excludes the instruction, evidence labels, the
    /// omission summary and the residual instruction that `render` emits, so it
    /// undercounts the prompt that is actually sent.
    pub injected_tokens: u64,
    pub total_available: usize,
    pub truncated: bool,
    /// True when the accounting on this packet satisfies the limit it was
    /// packed against: an attested basis whose request fits. The heuristic legacy
    /// path is never verified, and neither is a strict pack whose limit went
    /// unmet or whose bound went unattested. [`Self::fit_basis`] says how the
    /// figures were obtained.
    #[serde(default, skip_serializing_if = "is_false")]
    pub verified: bool,
    /// How this packet's token figures were obtained. The legacy heuristic path
    /// is [`PackBasis::Heuristic`]; a strict pack records the exact tokenizer or
    /// the bound it carried, whatever the limit verdict turned out to be.
    #[serde(default, skip_serializing_if = "PackBasis::is_heuristic")]
    pub fit_basis: PackBasis,
    /// Tokens of `render()` under [`Self::fit_basis`]. Zero unless a strict path
    /// produced this packet, because the legacy path never measures the render.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub render_tokens: u64,
    /// The host framing a strict path charged against; default for legacy
    /// packets, which charge no framing.
    #[serde(default, skip_serializing_if = "PromptEnvelope::is_empty")]
    pub envelope: PromptEnvelope,
}

impl ContextPacket {
    /// Pack facts heuristically under a token budget over raw fact lines.
    ///
    /// Facts keep their declared order so a mandatory first fact is never
    /// dropped in favor of a later one; every dropped fact becomes an omission
    /// with the handle that reopens it — producer pointer, source citation, or
    /// neither for a literal. The budget is not applied to the rendered
    /// prompt, so the result is explicitly unverified
    /// ([`PackBasis::Heuristic`], `verified == false`). Use [`StrictPacket::pack`]
    /// where the limit has to hold.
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

    /// The prompt text: instruction, annotated fact lines, omission summary and
    /// residual instruction. This is exactly the string [`StrictPacket`] measures.
    #[must_use]
    pub fn render(&self) -> String {
        render_prompt(
            self.instruction.as_deref(),
            &self.facts,
            &self.omissions,
            self.total_available,
            self.truncated,
        )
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

/// The dispatchable prompt for a chosen fact set and its omissions.
fn render_prompt(
    instruction: Option<&str>,
    facts: &[ContextFact],
    omissions: &[Omission],
    total_available: usize,
    truncated: bool,
) -> String {
    let mut lines: Vec<String> = facts.iter().map(rendered_line).collect();
    if truncated {
        lines.push(format!(
            "({} of {} facts shown; {} omitted{})",
            facts.len(),
            total_available,
            omissions.len(),
            if omissions.iter().all(Omission::reopenable) {
                ", reopenable by handle"
            } else {
                ""
            }
        ));
    }
    let body = lines.join("\n");
    let instruction = instruction.unwrap_or("");
    let residual = residual_instruction(facts, omissions);
    if instruction.is_empty() {
        format!("Facts:\n{body}\n\n{residual}")
    } else {
        format!("{instruction}\n\nFacts:\n{body}\n\n{residual}")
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
        FactOrigin::Literal | FactOrigin::Source { .. } => (String::new(), String::new()),
    };
    Omission {
        label: fact.label.clone(),
        producer,
        path,
        evidence: fact.evidence.clone(),
        reason: reason.to_string(),
        citation: fact.source_citation().cloned(),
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
        if omissions
            .iter()
            .all(|omission| !omission.producer.is_empty())
        {
            instruction
                .push_str(" Omitted facts keep producer handles; a partial set is not exhaustive.");
        } else if omissions.iter().all(Omission::reopenable) {
            instruction.push_str(" Omitted facts keep the handles that reopen them; a partial set is not exhaustive.");
        } else {
            instruction.push_str(
                " Some omitted facts have no reopen handle; a partial set is not exhaustive.",
            );
        }
    }
    instruction
}

fn class_name(class: &EvidenceClass) -> String {
    wire_name(class, "unresolved")
}

fn coverage_name(coverage: &CoverageScope) -> String {
    wire_name(coverage, "unknown")
}

/// The snake_case wire name of a serde enum unit, with a fallback.
fn wire_name<T: serde::Serialize>(value: &T, fallback: &str) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| fallback.to_string())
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

/// The strict accounting fields are additive on purpose: a legacy packet holds
/// every one of them at its default, so it serializes exactly as before.
fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// How a packet's token figures were obtained.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "basis")]
pub enum PackBasis {
    /// Counted with the named target tokenizer over the exact dispatched text.
    Exact { tokenizer: String },
    /// Counted by a declared rule with a positive multiplier, so the real count
    /// cannot exceed it. The rule is only a limit check when the caller has
    /// attested its condition for the target tokenizer; see [`Limits`].
    Conservative { bytes_per_token: NonZeroU32 },
    /// Estimated with the chars/4 heuristic over raw fact lines. This is the
    /// legacy basis: it never verifies a limit and never satisfies a strict one.
    #[default]
    Heuristic,
}

impl PackBasis {
    /// The legacy basis is a packet's default, so it is the one encoding a v0
    /// packet never carries: a heuristic packet serializes exactly as before.
    fn is_heuristic(&self) -> bool {
        matches!(self, Self::Heuristic)
    }
}

/// A rule whose [`ConservativeBound::tokens`] is never below the real token
/// count of a text, so a limit checked against it holds only if the rule's
/// condition actually holds for the target tokenizer.
///
/// The condition is the caller's to attest: the tokenizer emits at most
/// `bytes_per_token` tokens per *original* byte (no byte expanding into many
/// tokens, no tokenizer that counts sub-byte pieces), and every normalization,
/// chat-template marker and framing token the provider bills lands inside the
/// counted bytes plus the [`PromptEnvelope`] charge. A BPE-style tokenizer that
/// emits one token for several bytes satisfies the first half; a tokenizer or
/// template that inserts tokens outside the counted text does not satisfy the
/// second, and no bound can be inferred for it. A zero multiplier would
/// undercount every text, so the type cannot represent one.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConservativeBound {
    bytes_per_token: NonZeroU32,
}

impl ConservativeBound {
    /// One token per UTF-8 byte, plus one for a split boundary: the coarsest
    /// rule that cannot undercount the text it is given, since a tokenizer
    /// never spends more than one token per byte of *its own* output. It says
    /// nothing about tokens a provider bills outside that text — see the type's
    /// condition — so pairing it with a tokenizer still needs the caller's
    /// attestation. Reserve accordingly; it over-charges rather than under-
    /// charges.
    pub const fn one_token_per_byte() -> Self {
        Self {
            bytes_per_token: NonZeroU32::MIN,
        }
    }

    pub const fn bytes_per_token(&self) -> NonZeroU32 {
        self.bytes_per_token
    }

    #[must_use]
    pub fn tokens(&self, text: &str) -> u64 {
        u64::from(self.bytes_per_token.get())
            .saturating_mul(text.len() as u64)
            .saturating_add(1)
    }
}

/// Upper bound on `text`'s token count when no target tokenizer is available:
/// one token per UTF-8 byte plus one, which no tokenizer can spend fewer than.
/// Prefer a [`Limits::exact`] measurement. It only bounds the text it is handed;
/// whether that covers what a provider *bills* is the condition a caller has to
/// attest, so use [`Limits::unattested_bound`] unless you own the tokenizer.
#[must_use]
pub fn byte_bound(text: &str) -> u64 {
    ConservativeBound::one_token_per_byte().tokens(text)
}

/// A host's token counter for the model the request will actually reach. The
/// host owns tokenizer choice, version and chat-template semantics; Compute
/// Offload only applies it to the rendered request.
pub type TokenCounter = Arc<dyn Fn(&str) -> u64 + Send + Sync>;

/// The limit basis for strict packing: what the packed request is checked
/// against, how it is counted, and who asserted that the counting is sound.
#[derive(Clone)]
pub enum Limits {
    /// `limit` is checked against exact counts from `counter` over the rendered
    /// request, attributed to `tokenizer`. The counter is the host's own
    /// tokenizer, so its scope needs no separate attestation.
    Exact {
        limit: u64,
        tokenizer: String,
        counter: TokenCounter,
    },
    /// `limit` is checked against `bound`, which never undercounts *provided the
    /// bound's condition holds for the target tokenizer*. Constructing this is
    /// the caller's attestation of that condition; a wire caller cannot attest
    /// through this variant, and must use [`Limits::unattested_bound`].
    Conservative {
        limit: u64,
        bound: ConservativeBound,
    },
    /// The request is counted by `bound` for information, but nobody has attested
    /// that the bound's condition holds for the tokenizer behind `limit`, so the
    /// limit stays unverified and is never reported as satisfied.
    Unattested {
        limit: u64,
        bound: ConservativeBound,
    },
    /// No measurement and no bound is available, so fit stays unverified and
    /// cannot satisfy a strict limit.
    Unverified,
}

impl Limits {
    /// An exact target-tokenizer limit. `counter` must count the same tokenizer
    /// the dispatched request will be billed against.
    pub fn exact(limit: u64, tokenizer: impl Into<String>, counter: TokenCounter) -> Self {
        Self::Exact {
            limit,
            tokenizer: tokenizer.into(),
            counter,
        }
    }

    /// A strict limit carried by the one-token-per-byte bound, attesting that
    /// the bound's condition holds for the target tokenizer: at most one token
    /// per original byte, with all normalization, markers and framing tokens
    /// inside the counted bytes and the envelope charge. Only a caller that owns
    /// the tokenizer choice can assert this.
    pub fn conservative(limit: u64) -> Self {
        Self::conservative_with(limit, ConservativeBound::one_token_per_byte())
    }

    /// As [`Self::conservative`], with a declared bound. Choosing the bound *is*
    /// the attestation, so it is recorded on the packet and never inferred by a
    /// downstream reader for another provider.
    pub const fn conservative_with(limit: u64, bound: ConservativeBound) -> Self {
        Self::Conservative { limit, bound }
    }

    /// A limit counted by the bound but *without* attestation that the bound's
    /// condition holds. The accounting is still reported — bound figure, envelope
    /// and the requested `limit` — but fit is [`Fit::Unverified`] with
    /// [`UnverifiedReason::UnattestedBound`], so nothing claims the limit.
    /// This is the correct basis for a request whose tokenizer is someone else's.
    pub fn unattested_bound(limit: u64) -> Self {
        Self::unattested_bound_with(limit, ConservativeBound::one_token_per_byte())
    }

    /// [`Self::unattested_bound`] with a declared bound.
    pub const fn unattested_bound_with(limit: u64, bound: ConservativeBound) -> Self {
        Self::Unattested { limit, bound }
    }

    /// No counting available: packing still discloses omissions, but fit is
    /// reported as unverified and never as satisfied.
    pub const fn unverified() -> Self {
        Self::Unverified
    }

    fn basis(&self) -> PackBasis {
        match self {
            Self::Exact { tokenizer, .. } => PackBasis::Exact {
                tokenizer: tokenizer.clone(),
            },
            Self::Conservative { bound, .. } | Self::Unattested { bound, .. } => {
                PackBasis::Conservative {
                    bytes_per_token: bound.bytes_per_token(),
                }
            }
            Self::Unverified => PackBasis::Heuristic,
        }
    }

    /// The limit this basis can actually verify. An unattested bound verifies
    /// nothing, so no verdict is drawn against it and no material is trimmed to
    /// chase it.
    fn verifiable_limit(&self) -> Option<u64> {
        match self {
            Self::Exact { limit, .. } | Self::Conservative { limit, .. } => Some(*limit),
            Self::Unattested { .. } | Self::Unverified => None,
        }
    }

    fn count(&self, text: &str) -> u64 {
        match self {
            Self::Exact { counter, .. } => counter(text),
            Self::Conservative { bound, .. } | Self::Unattested { bound, .. } => bound.tokens(text),
            // Basis-consistent estimate of the render. Reported for pricing,
            // never treated as a limit check.
            Self::Unverified => crate::estimate_fact_tokens(text),
        }
    }

    /// The verdict for a request whose whole rendered size is `total`, summed
    /// wider than `u64` so an overflowing envelope cannot read as fitting.
    fn verdict(&self, total: u128) -> Fit {
        match self {
            Self::Exact { limit, .. } | Self::Conservative { limit, .. } => {
                if total <= u128::from(*limit) {
                    Fit::Verified { limit: *limit }
                } else {
                    Fit::NeedsMoreBudget {
                        limit: *limit,
                        shortfall: saturating_sub_u64(total, *limit),
                    }
                }
            }
            Self::Unattested { limit, bound } => Fit::Unverified {
                limit: Some(*limit),
                reason: UnverifiedReason::UnattestedBound {
                    bytes_per_token: bound.bytes_per_token(),
                },
            },
            Self::Unverified => Fit::Unverified {
                limit: None,
                reason: UnverifiedReason::NoBasis,
            },
        }
    }
}

/// The shortfall of a request that exceeds its limit, saturating at
/// `u64::MAX`: the true shortfall is *at least* the reported figure.
fn saturating_sub_u64(total: u128, limit: u64) -> u64 {
    u64::try_from(total - u128::from(limit)).unwrap_or(u64::MAX)
}

impl fmt::Debug for Limits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact {
                limit, tokenizer, ..
            } => f
                .debug_struct("Exact")
                .field("limit", limit)
                .field("tokenizer", tokenizer)
                .finish_non_exhaustive(),
            Self::Conservative { limit, bound } => f
                .debug_struct("Conservative")
                .field("limit", limit)
                .field("bound", bound)
                .finish(),
            Self::Unattested { limit, bound } => f
                .debug_struct("Unattested")
                .field("limit", limit)
                .field("bound", bound)
                .finish(),
            Self::Unverified => f.write_str("Unverified"),
        }
    }
}

/// The host-side space a rendered request must share: the stable prompt prefix
/// that stays in every request, per-request tool and schema overhead, and the
/// output space the host reserves. All three are charged against the limit.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PromptEnvelope {
    pub stable_prefix_tokens: u64,
    pub tool_overhead_tokens: u64,
    pub reserved_output_tokens: u64,
}

impl PromptEnvelope {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Everything except the rendered content: stable prefix, tool overhead and
    /// reserved output. `None` when it exceeds what a `u64` can express.
    pub fn framing(&self) -> Option<u64> {
        self.overhead()?.checked_add(self.reserved_output_tokens)
    }

    /// Space already spoken for before any fact is rendered, or `None` when it
    /// exceeds what a `u64` can express.
    pub fn overhead(&self) -> Option<u64> {
        self.stable_prefix_tokens
            .checked_add(self.tool_overhead_tokens)
    }

    /// What the whole request costs against a limit: header, reserved output and
    /// rendered content. `None` means the total exceeds `u64::MAX`, which is
    /// larger than every expressible limit — never a saturated stand-in for one.
    fn charge(&self, content: u64) -> Option<u64> {
        u64::try_from(self.total(content)).ok()
    }

    /// The same sum where it cannot overflow. Every verdict is drawn on this, so
    /// a saturated envelope cannot read as fitting under any limit.
    fn total(&self, content: u64) -> u128 {
        u128::from(self.stable_prefix_tokens)
            + u128::from(self.tool_overhead_tokens)
            + u128::from(self.reserved_output_tokens)
            + u128::from(content)
    }
}

/// Why a strict pack could not be attempted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "error")]
pub enum PackError {
    /// A material index is outside the resolved context.
    #[error("material index {index} is outside {len} resolved facts")]
    IndexOutOfRange { index: usize, len: usize },
    /// An index is repeated within one declaration, or a relation points at
    /// itself. Separate declarations sharing a fact are not a conflict: they
    /// compose into one group.
    #[error("material index {index} is declared more than once")]
    DuplicateIndex { index: usize },
    /// A declared label is carried by no resolved fact, so the relation it was
    /// meant to protect cannot be enforced.
    #[error("declared label '{label}' matches no resolved fact")]
    DanglingReference { label: String },
    /// A declared label is carried by more than one resolved fact, so the
    /// relation has no single target to enforce.
    #[error(
        "declared label '{label}' matches {matches} resolved facts, so it names no single fact"
    )]
    AmbiguousReference { label: String, matches: usize },
}

/// Which kind of relation a caller declares between a claim and its evidence.
///
/// Compute Offload never infers these. They are the caller's own statement
/// about which resolved facts belong with which claim, and packing enforces
/// exactly the declared set: every relation is carried through the same
/// evidence roles. A role adds no weight of its own — support, qualification
/// and disconfirmation are all kept atomically with their claim — and claims
/// nothing about textual entailment, graph edges or truth.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceRole {
    /// Backs the claim.
    Support,
    /// Bounds the claim's scope or coverage.
    Qualification,
    /// Disconfirms the claim, and so must not be dropped while the claim stands.
    Disconfirmation,
}

/// A reference to one fact in the resolved context a pack is given.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FactRef {
    /// Position in `ResolvedContext::facts`, checked against its length before
    /// anything is packed.
    Index(usize),
    /// A fact label, which must be carried by exactly one resolved fact. Labels
    /// that repeat are refused as ambiguous rather than resolved to the first.
    Label(String),
}

/// One declared relation: `evidence` belongs with `claim`, whatever the role.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EvidenceLink {
    claim: FactRef,
    evidence: FactRef,
    role: EvidenceRole,
}

impl EvidenceLink {
    #[must_use]
    pub fn new(claim: FactRef, evidence: FactRef, role: EvidenceRole) -> Self {
        Self {
            claim,
            evidence,
            role,
        }
    }
}

/// Which facts a strict pack must protect, and which must travel together.
/// Indices refer to `ResolvedContext::facts` order.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Material {
    mandatory: BTreeSet<usize>,
    groups: Vec<Vec<usize>>,
    evidence: Vec<EvidenceLink>,
    /// The host's declared preference over the optional units these declarations
    /// generate. `None` — the default, and the encoding a v0 caller sends —
    /// truncates in declared order. See [`ranking::Policy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ranking: Option<Policy>,
}

impl Material {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Facts that must reach the model together with everything they depend on.
    /// If they cannot fit, the outcome is [`Fit::NeedsMoreBudget`], not omission.
    #[must_use]
    pub fn mandatory(mut self, indices: impl IntoIterator<Item = usize>) -> Self {
        self.mandatory.extend(indices);
        self
    }

    /// Treat these facts atomically: the group is included whole or omitted
    /// whole, so budget pressure cannot strand a claim of its support or
    /// qualification. Ungrouped facts form groups of one.
    #[must_use]
    pub fn bundle(mut self, indices: impl IntoIterator<Item = usize>) -> Self {
        self.groups.push(indices.into_iter().collect());
        self
    }

    /// Declare which evidence belongs with which claim. Each declaration is
    /// resolved against the context being packed, and every fact it joins
    /// travels atomically with the others it joins, transitively: a claim's
    /// support's qualification is one unit with the claim. A mandatory claim
    /// therefore makes its declared evidence mandatory. Declarations that do not
    /// resolve to exactly one resolved fact are refused, so a claim never
    /// silently loses the evidence its caller said it needed.
    #[must_use]
    pub fn evidence(mut self, links: impl IntoIterator<Item = EvidenceLink>) -> Self {
        self.evidence.extend(links);
        self
    }

    /// Prefer some optional material over others when the limit forces a choice.
    /// The preference applies to the units this material already generates, whole
    /// unit against whole unit, and never to a unit's composition: a declared
    /// score cannot separate a claim from its support or its disconfirmation, and
    /// cannot move mandatory material at any score. Declaring a policy adds one
    /// key to the material wire; omitting it changes nothing.
    #[must_use]
    pub fn ranking(mut self, policy: Policy) -> Self {
        self.ranking = Some(policy);
        self
    }

    /// The declared preference, if any, so a host can show what it asked for.
    #[must_use]
    pub const fn policy(&self) -> Option<&Policy> {
        self.ranking.as_ref()
    }

    /// Every declaration as an undirected edge between resolved fact indices.
    /// Bundles contribute a chain and evidence links contribute one pair each;
    /// both feed the same equivalence relation, so overlapping declarations
    /// merge rather than conflict.
    fn edges(&self, context: &ResolvedContext) -> Result<Vec<Edge>, PackError> {
        let len = context.facts.len();
        let mut edges = Vec::new();
        for declared in &self.groups {
            edges.extend(chain(declared, len)?);
        }
        for index in &self.mandatory {
            if *index >= len {
                return Err(PackError::IndexOutOfRange { index: *index, len });
            }
        }
        for link in &self.evidence {
            let claim = resolve(&link.claim, context)?;
            let evidence = resolve(&link.evidence, context)?;
            if claim == evidence {
                return Err(PackError::DuplicateIndex { index: claim });
            }
            edges.push(Edge {
                claim,
                evidence,
                role: Some(link.role),
            });
        }
        Ok(edges)
    }

    fn plan(&self, context: &ResolvedContext) -> Result<Plan, PackError> {
        let len = context.facts.len();
        let edges = self.edges(context)?;
        let mut groups = components(len, &edges);
        let slot = owner_of(&groups, len);
        for edge in &edges {
            if let Some(role) = edge.role {
                groups[slot[edge.claim]].roles.insert(role);
            }
        }
        for group in &mut groups {
            group.mandatory = group
                .members
                .iter()
                .any(|index| self.mandatory.contains(index));
        }
        // The preference is declared over the units the declarations generate,
        // so it orders atoms it never got to define.
        if let Some(policy) = &self.ranking {
            let units: Vec<_> = groups
                .iter()
                .map(|group| Unit::new(group.members.iter().copied(), group.roles.iter().copied()))
                .collect();
            for (group, score) in groups.iter_mut().zip(policy.score(context, &units)?) {
                group.components = score.components;
                group.total = score.total;
            }
        }
        // Mandatory groups are decided first and never traded; among optional
        // ones the declared total decides, and a tie keeps declared order — which
        // is the whole of what truncation did before any preference existed.
        groups.sort_by_key(|group| (!group.mandatory, preference(group.total, group.first())));
        Ok(Plan {
            owner: owner_of(&groups, len),
            groups,
        })
    }
}

/// One declaration's contribution to the grouping relation: a pair of fact
/// indices, and the evidence role when it was an evidence link.
struct Edge {
    claim: usize,
    evidence: usize,
    role: Option<EvidenceRole>,
}

/// A bundle as a chain of pairs, which connects exactly its members.
fn chain(declared: &[usize], len: usize) -> Result<Vec<Edge>, PackError> {
    let mut sorted = declared.to_vec();
    sorted.sort_unstable();
    for index in &sorted {
        if *index >= len {
            return Err(PackError::IndexOutOfRange { index: *index, len });
        }
    }
    let mut edges = Vec::new();
    for pair in sorted.windows(2) {
        if pair[0] == pair[1] {
            return Err(PackError::DuplicateIndex { index: pair[0] });
        }
        edges.push(Edge {
            claim: pair[0],
            evidence: pair[1],
            role: None,
        });
    }
    Ok(edges)
}

/// Resolve one declared reference against the context actually being packed.
fn resolve(reference: &FactRef, context: &ResolvedContext) -> Result<usize, PackError> {
    let len = context.facts.len();
    match reference {
        FactRef::Index(index) if *index < len => Ok(*index),
        FactRef::Index(index) => Err(PackError::IndexOutOfRange { index: *index, len }),
        FactRef::Label(label) => {
            let found: Vec<usize> = context
                .facts
                .iter()
                .enumerate()
                .filter(|(_, fact)| &fact.label == label)
                .map(|(index, _)| index)
                .collect();
            match found.as_slice() {
                [] => Err(PackError::DanglingReference {
                    label: label.clone(),
                }),
                [one] => Ok(*one),
                many => Err(PackError::AmbiguousReference {
                    label: label.clone(),
                    matches: many.len(),
                }),
            }
        }
    }
}

struct Group {
    members: Vec<usize>,
    mandatory: bool,
    /// The declared evidence roles this unit carries, so an omission can say
    /// which relations it took away rather than only that a group moved.
    roles: BTreeSet<EvidenceRole>,
    /// What the declared preference reached on each axis: zeroes unless a policy
    /// scored this unit.
    components: Components,
    /// The total the pack ranked this unit by: zero for an unscored or inert
    /// policy, which is what leaves declared-order truncation untouched.
    total: u64,
}

impl Group {
    fn new(members: Vec<usize>) -> Self {
        Self {
            members,
            mandatory: false,
            roles: BTreeSet::new(),
            components: Components::default(),
            total: 0,
        }
    }

    fn first(&self) -> usize {
        self.members[0]
    }

    fn score(&self) -> UnitScore {
        UnitScore {
            members: self.members.clone(),
            roles: self.roles.iter().copied().collect(),
            components: self.components,
            total: self.total,
        }
    }
}

/// Components of the relation the declarations generate, ordered by smallest
/// member. A fact nobody declared is a component of one.
fn components(len: usize, edges: &[Edge]) -> Vec<Group> {
    let mut adjacency: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); len];
    for edge in edges {
        adjacency[edge.claim].insert(edge.evidence);
        adjacency[edge.evidence].insert(edge.claim);
    }
    let mut seen = vec![false; len];
    let mut groups = Vec::with_capacity(len);
    for start in 0..len {
        if seen[start] {
            continue;
        }
        let mut members = Vec::new();
        let mut queue = VecDeque::from([start]);
        seen[start] = true;
        while let Some(index) = queue.pop_front() {
            members.push(index);
            for next in &adjacency[index] {
                if !seen[*next] {
                    seen[*next] = true;
                    queue.push_back(*next);
                }
            }
        }
        members.sort_unstable();
        groups.push(Group::new(members));
    }
    groups
}

fn owner_of(groups: &[Group], len: usize) -> Vec<usize> {
    let mut owner = vec![0usize; len];
    for (position, group) in groups.iter().enumerate() {
        for index in &group.members {
            owner[*index] = position;
        }
    }
    owner
}

struct Plan {
    groups: Vec<Group>,
    owner: Vec<usize>,
}

impl Plan {
    /// Every unit the pack decided about, in the order it decides: mandatory
    /// first, then optional ones most preferred first, with the last entry the
    /// first thing a tight limit gives up. The components and totals are the
    /// declared preference the ranking was drawn on, so what a host inspects here
    /// is what the truncation used; with no policy, or an inert one, every entry
    /// is zero and the order is declared order.
    fn ranking(&self) -> Vec<UnitScore> {
        self.groups.iter().map(Group::score).collect()
    }

    /// Highest-priority optional group still included, so the last choice to
    /// give up is the least important one.
    fn last_optional_kept(&self, kept: &[bool]) -> Option<usize> {
        (0..self.groups.len())
            .rev()
            .find(|position| kept[*position] && !self.groups[*position].mandatory)
    }

    fn selection(
        &self,
        context: &ResolvedContext,
        kept: &[bool],
    ) -> (Vec<ContextFact>, Vec<Omission>) {
        let reasons: Vec<String> = (0..self.groups.len())
            .map(|position| self.omission_reason(position))
            .collect();
        let mut facts = Vec::new();
        let mut omissions = Vec::new();
        for (index, fact) in context.facts.iter().enumerate() {
            let position = self.owner[index];
            if kept[position] {
                facts.push(fact.clone());
            } else {
                omissions.push(omission_of(fact, &reasons[position]));
            }
        }
        (facts, omissions)
    }

    /// Say what moving this unit took away. A group carrying declared evidence
    /// names the roles, so a withheld disconfirmation is visible rather than
    /// merely implied by an omitted line.
    fn omission_reason(&self, position: usize) -> String {
        let group = &self.groups[position];
        if group.roles.is_empty() {
            return if group.members.len() > 1 {
                "did not fit the token budget, and was omitted with its group".to_string()
            } else {
                "did not fit the token budget".to_string()
            };
        }
        let roles: Vec<String> = group
            .roles
            .iter()
            .map(|role| wire_name(role, "evidence"))
            .collect();
        format!(
            "did not fit the token budget, and was omitted with its declared evidence group ({})",
            roles.join(", ")
        )
    }
}

/// Whether the packed request satisfies its limit.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "fit")]
pub enum Fit {
    /// The full rendered request, including envelope and reserved output, is at
    /// or under `limit` on an attested basis.
    Verified { limit: u64 },
    /// Mandatory material cannot fit: the request needs `shortfall` more tokens
    /// than `limit` allows. Nothing was dropped to hide this. `shortfall`
    /// saturates at `u64::MAX`, so it is a floor on the true gap.
    NeedsMoreBudget { limit: u64, shortfall: u64 },
    /// The limit was not verified. `limit` is the one the caller asked to be
    /// checked against, when one was asked, so an unverified request never reads
    /// as an unbounded one; `reason` says why it cannot be trusted.
    Unverified {
        limit: Option<u64>,
        reason: UnverifiedReason,
    },
}

/// Why a strict pack could not verify its limit.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum UnverifiedReason {
    /// No target-tokenizer count and no conservative bound was supplied.
    NoBasis,
    /// A bound was supplied and used for the accounting, but nobody attested its
    /// condition for the tokenizer behind `limit`: at most one token per original
    /// byte, with all normalization, markers and framing tokens inside the
    /// counted bytes and the envelope charge. Wire callers report this rather
    /// than assuming every provider fits the bound.
    UnattestedBound { bytes_per_token: NonZeroU32 },
}

/// Why a prompt was refused admission. Every variant names what the host must
/// change; none of them silently downgrades to an unchecked dispatch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum AdmissionRefusal {
    /// The named counter was not injected into this process. On a durable
    /// restart this is the expected signal that the host has not yet
    /// re-injected the tokenizer, not a reason to guess a count.
    #[error("no counter injected for tokenizer '{tokenizer}'")]
    MissingCounter { tokenizer: String },
    /// The bound's condition was never attested for the target tokenizer, so it
    /// cannot carry a strict limit. Same rule as CO-CTX-02 packing.
    #[error("a {bytes_per_token}-byte-per-token bound was not attested for the target tokenizer")]
    UnattestedBound { bytes_per_token: NonZeroU32 },
    /// The full request exceeds `limit` by `shortfall` tokens. The host must
    /// make room or raise the limit; the prompt is not trimmed to fit.
    #[error("the request needs {shortfall} more tokens than the limit {limit} allows")]
    NeedsMoreBudget { limit: u64, shortfall: u64 },
}

/// The outcome of admitting one rendered prompt against a policy.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "admission")]
pub enum Admission {
    /// The counted prompt fits `limit` on an attested `basis`.
    Fitted {
        tokens: u64,
        limit: u64,
        basis: PackBasis,
    },
    /// The policy is legacy: nothing was checked, so the prompt is handed over
    /// exactly as before. This is not a fit claim.
    Unchecked,
    /// The prompt may not reach a host: `reason` says what to change.
    Refused(AdmissionRefusal),
}

/// Which counter, or which bound, a strict policy counts with. This is data:
/// the tokenizer itself is injected at run time through [`TokenCounters`], so a
/// checkpoint carries the policy without serializing a closure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "basis")]
pub enum StrictBasis {
    /// Count with the host counter registered under `tokenizer`. A restart must
    /// re-inject it; without it admission refuses rather than guessing.
    Exact { tokenizer: String },
    /// Bound the token count by `bytes_per_token` times the UTF-8 byte length.
    /// `attested` records the caller's assertion that the bound's condition
    /// holds for the target tokenizer; false leaves the limit unverifiable.
    Bound {
        bytes_per_token: NonZeroU32,
        attested: bool,
    },
}

impl StrictBasis {
    #[must_use]
    pub fn exact(tokenizer: impl Into<String>) -> Self {
        Self::Exact {
            tokenizer: tokenizer.into(),
        }
    }

    /// Declare a bound and whether its condition has been attested. Attesting is
    /// asserting: at most `bytes_per_token` tokens per original byte, with every
    /// normalization, marker and framing token inside the counted prompt and the
    /// policy's envelope.
    #[must_use]
    pub const fn bound(bytes_per_token: NonZeroU32, attested: bool) -> Self {
        Self::Bound {
            bytes_per_token,
            attested,
        }
    }

    fn pack_basis(&self) -> PackBasis {
        match self {
            Self::Exact { tokenizer } => PackBasis::Exact {
                tokenizer: tokenizer.clone(),
            },
            Self::Bound {
                bytes_per_token, ..
            } => PackBasis::Conservative {
                bytes_per_token: *bytes_per_token,
            },
        }
    }
}

/// How a synthesis prompt is admitted before dispatch. Data, so it rides the
/// plan and its checkpoint; the [`TokenCounters`] it may name are re-injected by
/// the host on restart, exactly as the executor registry is.
///
/// [`PromptPolicy::Legacy`] is the v0 behavior and the default: the prompt is
/// handed over unchecked, priced only by the chars/4 estimate over raw fact
/// lines, which is not a limit check. A host that needs the limit to hold opts
/// in with [`Self::strict`]; nothing about the default wire changes.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "policy")]
pub enum PromptPolicy {
    /// Hand the prompt over without checking it, as v0 does.
    #[default]
    Legacy,
    /// Require the rendered prompt plus the host envelope to fit `limit`,
    /// counted on `basis`, before any budget hold or dispatch.
    Strict {
        limit: u64,
        basis: StrictBasis,
        #[serde(default)]
        envelope: PromptEnvelope,
        /// Whether the output schema instruction is part of the counted prompt.
        /// Skip-serialized when false, so a policy that does not project writes
        /// the same key set it always did.
        #[serde(default, skip_serializing_if = "is_omitted")]
        schema_projection: bool,
    },
}

/// The encoding of an absent opt-in flag: never on the wire unless it is set.
fn is_omitted(flag: &bool) -> bool {
    !*flag
}

impl PromptPolicy {
    /// A strict policy with no host framing declared and no schema projection.
    /// A host that bills a stable prefix, tool overhead or reserved output must
    /// add them with [`Self::with_envelope`], or the check under-states the real
    /// request.
    #[must_use]
    pub fn strict(limit: u64, basis: StrictBasis) -> Self {
        Self::Strict {
            limit,
            basis,
            envelope: PromptEnvelope::default(),
            schema_projection: false,
        }
    }

    /// Charge the host's stable prefix, tool overhead and reserved output inside
    /// the same limit. Keeps whatever schema projection the policy already had:
    /// the envelope is the host's own framing, the projection is the
    /// dispatcher's, and the two are independent declarations.
    #[must_use]
    pub fn with_envelope(self, envelope: PromptEnvelope) -> Self {
        match self {
            // Legacy checks nothing, so there is no framing to charge.
            Self::Legacy => Self::Legacy,
            Self::Strict {
                limit,
                basis,
                schema_projection,
                ..
            } => Self::Strict {
                limit,
                basis,
                envelope,
                schema_projection,
            },
        }
    }

    /// Count the output schema instruction as part of the prompt, rather than
    /// as framing.
    ///
    /// A dispatcher that appends a schema instruction to the prompt it hands the
    /// host would otherwise admit bytes it never counted, so a host with no
    /// access to the emitted text could not honestly charge them. Under this
    /// flag the counted prompt *is* the message that reaches the host, and the
    /// instruction is inside it exactly once: never also in the envelope.
    ///
    /// Only a dispatcher that appends the instruction should set it. It is a
    /// per-declaration flag, not a per-operation one, because it describes what
    /// the transport does, and the same run may be resumed by a client whose
    /// message does not carry it — see the fallback note on
    /// [`Self::projects_schema`].
    #[must_use]
    pub fn with_schema_projection(self) -> Self {
        match self {
            // Legacy checks nothing, so there is nothing to project into a check.
            Self::Legacy => Self::Legacy,
            Self::Strict {
                limit,
                basis,
                envelope,
                ..
            } => Self::Strict {
                limit,
                basis,
                envelope,
                schema_projection: true,
            },
        }
    }

    /// Whether this policy counts the schema instruction inside the prompt.
    ///
    /// `false` never counts it, so a dispatcher that appends one under a
    /// non-projecting policy is charging the host nothing it can measure. A
    /// pre-native-transport reply is admitted against the projected message all
    /// the same when the flag is set: the longer count is the safe direction for
    /// a run that may be resumed by a transport that does send it, and it never
    /// changes the shorter string that transport is handed.
    #[must_use]
    pub const fn projects_schema(&self) -> bool {
        match self {
            Self::Legacy => false,
            Self::Strict {
                schema_projection, ..
            } => *schema_projection,
        }
    }

    /// True when this policy imposes no check, which is also the encoding a v0
    /// request omits.
    #[must_use]
    pub const fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }

    /// Admit one rendered prompt. The verdict applies only to these bytes plus
    /// the declared envelope. A custom host executor must not add undeclared
    /// framing or replace the prompt after admission.
    #[must_use]
    pub fn admit(&self, counters: &TokenCounters, prompt: &str) -> Admission {
        let Self::Strict {
            limit,
            basis,
            envelope,
            ..
        } = self
        else {
            return Admission::Unchecked;
        };
        let tokens = match basis {
            StrictBasis::Exact { tokenizer } => match counters.resolve(tokenizer) {
                Some(counter) => counter(prompt),
                None => {
                    return Admission::Refused(AdmissionRefusal::MissingCounter {
                        tokenizer: tokenizer.clone(),
                    })
                }
            },
            StrictBasis::Bound {
                bytes_per_token,
                attested,
            } => {
                if !attested {
                    return Admission::Refused(AdmissionRefusal::UnattestedBound {
                        bytes_per_token: *bytes_per_token,
                    });
                }
                ConservativeBound {
                    bytes_per_token: *bytes_per_token,
                }
                .tokens(prompt)
            }
        };
        // Summed wider than u64, so an envelope that overflows is larger than
        // every expressible limit and cannot be mistaken for a fit.
        let total = envelope.total(tokens);
        if total <= u128::from(*limit) {
            return Admission::Fitted {
                tokens,
                limit: *limit,
                basis: basis.pack_basis(),
            };
        }
        Admission::Refused(AdmissionRefusal::NeedsMoreBudget {
            limit: *limit,
            shortfall: saturating_sub_u64(total, *limit),
        })
    }
}

/// A host's token counters, keyed by tokenizer id, injected at run time rather
/// than serialized. A strict policy names the id it needs; a restart that does
/// not re-inject it is refused, not guessed.
#[derive(Clone, Default)]
pub struct TokenCounters {
    counters: BTreeMap<String, TokenCounter>,
}

impl TokenCounters {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the counter for a tokenizer identity. Use a new identity when
    /// the tokenizer changes, so pending policies continue to name the same
    /// counting basis after restart.
    #[must_use]
    pub fn insert(mut self, tokenizer: impl Into<String>, counter: TokenCounter) -> Self {
        self.counters.insert(tokenizer.into(), counter);
        self
    }

    /// The counter registered for `tokenizer`, or `None` when this process has
    /// not been given one. `None` is a refusal, never a fallback.
    #[must_use]
    pub fn resolve(&self, tokenizer: &str) -> Option<&TokenCounter> {
        self.counters.get(tokenizer)
    }
}

impl fmt::Debug for TokenCounters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenCounters")
            .field("tokenizers", &self.counters.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A strict pack: the packet to dispatch, the limit verdict, the host framing it
/// was checked against, and the preference order it was decided by. Every token
/// figure is derived from the first three, so the accounting cannot disagree with
/// the verdict.
///
/// The four are held privately and read through accessors: the counted text, its
/// basis and its verdict are one snapshot, and no caller can edit the material
/// out from under a verdict that was drawn on it. Edit a clone if you need a
/// different packet; the clone carries no verdict.
#[derive(Clone, Debug)]
pub struct StrictPacket {
    packet: ContextPacket,
    fit: Fit,
    envelope: PromptEnvelope,
    ranking: Vec<UnitScore>,
}

impl StrictPacket {
    /// Pack `context` against a full-request limit.
    ///
    /// The check covers the rendered annotated prompt, the host's stable prefix
    /// and tool overhead, and reserved output. Optional groups are dropped
    /// lowest priority first, whole, keeping each fact's handle where one exists.
    /// Priority follows the declared [`ranking::Policy`], or declared order
    /// without one. If mandatory
    /// material still cannot fit, every fact is kept and the outcome is
    /// [`Fit::NeedsMoreBudget`] with the shortfall, so the caller makes room
    /// rather than receiving a silently shortened mandatory set. A basis that
    /// cannot verify the limit — no counting, or a bound nobody attested — gives
    /// [`Fit::Unverified`] and keeps every fact: nothing is trimmed to chase a
    /// limit that was never in play.
    pub fn pack(
        context: &ResolvedContext,
        envelope: &PromptEnvelope,
        limits: &Limits,
        material: &Material,
    ) -> Result<Self, PackError> {
        let plan = material.plan(context)?;
        let mut kept = vec![true; plan.groups.len()];
        let mut packet = Self::packet_for(context, &plan, &kept, limits, envelope);
        while let Some(ceiling) = limits.verifiable_limit() {
            let Some(total) = envelope.charge(packet.render_tokens) else {
                break;
            };
            if total <= ceiling {
                break;
            }
            let Some(position) = plan.last_optional_kept(&kept) else {
                break;
            };
            kept[position] = false;
            packet = Self::packet_for(context, &plan, &kept, limits, envelope);
        }
        // One rule, one place: the packet is verified exactly when its
        // accounting, summed wider than u64, satisfies an attested limit.
        let fit = limits.verdict(envelope.total(packet.render_tokens));
        packet.verified = matches!(fit, Fit::Verified { .. });
        Ok(Self {
            packet,
            fit,
            envelope: *envelope,
            ranking: plan.ranking(),
        })
    }

    /// Whether the request satisfies a strict limit. Unverified fit never does.
    pub fn fits(&self) -> bool {
        matches!(self.fit, Fit::Verified { .. })
    }

    /// The dispatched material. `render()` is the exact text the verdict was
    /// drawn on, and it cannot be edited through this handle.
    pub fn packet(&self) -> &ContextPacket {
        &self.packet
    }

    /// The limit verdict.
    pub fn fit(&self) -> Fit {
        self.fit
    }

    /// The envelope charged against.
    pub fn envelope(&self) -> PromptEnvelope {
        self.envelope
    }

    /// How the token figures were obtained.
    pub fn basis(&self) -> &PackBasis {
        &self.packet.fit_basis
    }

    /// Every unit the pack decided about, in decision order: mandatory first, then
    /// optional ones most preferred first, so the last entry is the first thing a
    /// tighter limit gives up. Each entry carries the declared components and the
    /// total it was ranked by, which is the inspection half of a preference: a
    /// host can see why material moved without re-running the scorer.
    #[must_use]
    pub fn ranking(&self) -> &[UnitScore] {
        &self.ranking
    }

    /// The limit the request was checked against, whether or not the basis could
    /// verify it. `None` only when no limit was asked for, so an unverified
    /// request never reads as an unbounded one.
    pub fn limit(&self) -> Option<u64> {
        match self.fit {
            Fit::Verified { limit } | Fit::NeedsMoreBudget { limit, .. } => Some(limit),
            Fit::Unverified { limit, .. } => limit,
        }
    }

    /// Tokens of the rendered request: instruction, evidence labels, omission
    /// summary and residual instruction.
    pub fn content_tokens(&self) -> u64 {
        self.packet.render_tokens
    }

    /// Host stable prefix plus per-request tool and schema overhead, or `None`
    /// when it exceeds a `u64`.
    pub fn header_tokens(&self) -> Option<u64> {
        self.envelope.overhead()
    }

    /// Output space the host reserves ahead of dispatch.
    pub fn reserved_output_tokens(&self) -> u64 {
        self.envelope.reserved_output_tokens
    }

    /// The whole request: header, reserved output and rendered content. `None`
    /// when the total exceeds `u64::MAX`, which no limit can accommodate.
    pub fn total_tokens(&self) -> Option<u64> {
        self.envelope.charge(self.packet.render_tokens)
    }

    fn packet_for(
        context: &ResolvedContext,
        plan: &Plan,
        kept: &[bool],
        limits: &Limits,
        envelope: &PromptEnvelope,
    ) -> ContextPacket {
        let (facts, omissions) = plan.selection(context, kept);
        let truncated = !omissions.is_empty();
        let mut packet = ContextPacket {
            instruction: context.instruction.clone(),
            injected_tokens: facts.iter().map(ContextFact::tokens).sum(),
            total_available: context.facts.len(),
            truncated,
            fit_basis: limits.basis(),
            envelope: *envelope,
            facts,
            omissions,
            ..ContextPacket::default()
        };
        packet.render_tokens = limits.count(&packet.render());
        packet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn three() -> NonZeroU32 {
        NonZeroU32::new(3).expect("three is not zero")
    }

    #[test]
    fn every_source_fact_error_message_is_pinned() {
        let cases = [
            (
                SourceFactError::Denied(CorpusError::Expired),
                "grant does not authorize the cited source: corpus grant expired",
            ),
            (
                SourceFactError::NotText,
                "cited source range is not valid UTF-8 text",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn every_pack_error_message_is_pinned() {
        let cases = [
            (
                PackError::IndexOutOfRange { index: 4, len: 2 },
                "material index 4 is outside 2 resolved facts",
            ),
            (
                PackError::DuplicateIndex { index: 1 },
                "material index 1 is declared more than once",
            ),
            (
                PackError::DanglingReference {
                    label: "claim".to_string(),
                },
                "declared label 'claim' matches no resolved fact",
            ),
            (
                PackError::AmbiguousReference {
                    label: "claim".to_string(),
                    matches: 2,
                },
                "declared label 'claim' matches 2 resolved facts, so it names no single fact",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn every_admission_refusal_message_is_pinned() {
        let cases = [
            (
                AdmissionRefusal::MissingCounter {
                    tokenizer: "o200k".to_string(),
                },
                "no counter injected for tokenizer 'o200k'",
            ),
            (
                AdmissionRefusal::UnattestedBound {
                    bytes_per_token: three(),
                },
                "a 3-byte-per-token bound was not attested for the target tokenizer",
            ),
            (
                AdmissionRefusal::NeedsMoreBudget {
                    limit: 100,
                    shortfall: 7,
                },
                "the request needs 7 more tokens than the limit 100 allows",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn limits_debug_names_every_basis_without_the_counter() {
        let counter: TokenCounter = Arc::new(|text: &str| text.len() as u64);
        let bound = ConservativeBound {
            bytes_per_token: three(),
        };
        let cases = [
            (
                Limits::exact(5, "o200k", counter),
                "Exact { limit: 5, tokenizer: \"o200k\", .. }",
            ),
            (
                Limits::conservative_with(6, bound),
                "Conservative { limit: 6, bound: ConservativeBound { bytes_per_token: 3 } }",
            ),
            (
                Limits::unattested_bound_with(7, bound),
                "Unattested { limit: 7, bound: ConservativeBound { bytes_per_token: 3 } }",
            ),
            (Limits::unverified(), "Unverified"),
        ];
        for (limits, debug) in cases {
            assert_eq!(format!("{limits:?}"), debug);
        }
    }
}
