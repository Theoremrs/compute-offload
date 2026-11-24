//! CO-CTX-04 slice: an explicit, deterministic host preference over the units a
//! pack gives up, declared as data and scored without inference.
//!
//! [`crate::context::Material`] already decides *what may move*: its mandatory, bundle and
//! evidence declarations generate connected components, and a strict pack includes
//! or omits each component whole, so budget pressure can never strand a claim of
//! its support or its disconfirmation. What it does not decide is *which optional
//! component a tight limit gives up first* — that has always been declared order,
//! the same rule as the legacy truncation path. A [`Policy`] replaces only that.
//!
//! A policy is the host's own statement of preference, and nothing else:
//!
//! - [`Weights`] says how much each axis counts, per mille;
//! - [`Policy::relevance`] rates individual facts for this request,
//! - [`Policy::prefer_source`] ranks producers,
//! - [`Policy::value_coverage`] ranks declared coverage scopes.
//!
//! Every value is declared by the caller and carried on the wire inside the
//! material, so a serialized policy can be read back and a reviewer can see what was
//! asked for. Compute Offload computes no preference: no embeddings, no
//! reranking call, no keyword matching, no inferred importance, and no access to
//! any tool. A fact nobody declared is worth zero on every axis, which is exactly
//! how declared-order truncation treats it.
//!
//! Scoring is integer arithmetic over those declared values, so it is
//! deterministic and order-independent in the ways that matter (see
//! [`Policy::score`]), and it is deliberately blind to three things the packet
//! already reports:
//!
//! - producer-recorded `quality` — it rides the render for the model to weigh,
//!   and treating a model's self-report as a preference would confuse CO-EVID-04
//!   with CO-CTX-04;
//! - evidence class — support and contradiction are declared roles in
//!   [`crate::context::Material`], not properties a score may re-weigh on its own, so the
//!   contradiction axis is only ever a host's declared weight on a declared
//!   [`crate::context::EvidenceRole::Disconfirmation`];
//! - recency — the resolved envelope carries no timestamp today, so this slice
//!   declares no axis for it rather than inventing one. Where the vocabulary
//!   belongs is [`Weights`]; what is missing is data on [`crate::context::ContextFact`].
//!
//! What a policy cannot do is the point of the design. It has no channel to the
//! limit verdict, the token basis, the envelope or the omissions: units are the
//! material's own components, mandatory units are never traded regardless of
//! score, and a mandatory set that cannot fit still yields
//! [`crate::context::Fit::NeedsMoreBudget`] with nothing reordered. Rendered order stays
//! declared order, because this slice claims nothing about placement — only about
//! survival. [`Policy::is_inert`] is the one degenerate case: all-zero weights
//! cannot reorder anything, and the pack then truncates exactly as before.
//!
//! Comparisons against order-only truncation are made on bounded fixtures in
//! `tests/context_ranking.rs`, in both directions: declared preference reaches
//! survivor sets a prefix cannot express, and it spends room on facts a host
//! rated highly where the exact material the model may prefer to see goes
//! unrendered. Those are facts about those declarations at those limits, not
//! workload-quality results.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::context::{resolve, EvidenceRole, FactRef, PackError, ResolvedContext};
use crate::contracts::{ContractError, ContractErrorCode, CoverageScope};

/// One declared magnitude, per mille: a whole number of thousandths, so every
/// preference and weight is exactly comparable and exactly reproducible. A
/// magnitude above the scale is unrepresentable rather than silently clamped,
/// on the API and on the wire.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct PerMille(u16);

impl PerMille {
    /// The top of the scale, worth 1.0.
    pub const MAX: u16 = 1_000;
    /// No declared preference.
    pub const ZERO: Self = Self(0);
    /// The top of the scale, as a value.
    pub const FULL: Self = Self(Self::MAX);

    /// A declared magnitude in `[0, MAX]`. Out of range is a malformed
    /// declaration, never a clamp: a caller that means "most" must say so at the
    /// scale the policy documents.
    pub fn new(value: u16) -> Result<Self, ContractError> {
        if value > Self::MAX {
            return Err(ContractError::new(
                ContractErrorCode::Malformed,
                "ranking",
                format!(
                    "expected a per-mille magnitude in [0, {}], found {value}",
                    Self::MAX
                ),
            ));
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for PerMille {
    type Error = ContractError;
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PerMille> for u16 {
    fn from(value: PerMille) -> Self {
        value.0
    }
}

/// How much each axis counts when a unit's declared total is added up, per
/// mille. This is the host's own trade-off, and the only place a relative
/// importance is stated: nothing here is inferred, and no default prefers any
/// axis. [`Weights::default`] — all zeros — is the inert policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Weights {
    /// How much the host wants a fact in this request.
    pub relevance: PerMille,
    /// How much the producer a fact came from is worth to the host.
    pub source: PerMille,
    /// How much a fact's declared coverage scope is worth to the host.
    pub coverage: PerMille,
    /// How much carrying a declared disconfirmation is worth to the host.
    pub contradiction: PerMille,
}

impl Weights {
    /// True when no axis can contribute, so no unit can be reordered.
    fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

/// What one unit is worth on each axis, in the same per-mille scale: the highest
/// declaration any of its members carries, so a unit is worth its best member
/// rather than the sum of its rows. Counting rows would let a large relation make
/// a small preference win, which is not what any host declared.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Components {
    pub relevance: PerMille,
    pub source: PerMille,
    pub coverage: PerMille,
    pub contradiction: PerMille,
}

/// One unit a pack decides about: the resolved facts the material's declarations
/// join into a single atom, and the evidence roles declared inside it. Members are
/// indices into `ResolvedContext::facts`; both lists are normalized to ascending,
/// duplicate-free order, so a unit means the same thing however it is assembled
/// and its first member is always the earliest declared fact in it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Unit {
    members: Vec<usize>,
    roles: Vec<EvidenceRole>,
}

impl Unit {
    #[must_use]
    pub fn new(
        members: impl IntoIterator<Item = usize>,
        roles: impl IntoIterator<Item = EvidenceRole>,
    ) -> Self {
        let mut members: Vec<usize> = members.into_iter().collect();
        members.sort_unstable();
        members.dedup();
        let mut roles: Vec<EvidenceRole> = roles.into_iter().collect();
        roles.sort_unstable();
        roles.dedup();
        Self { members, roles }
    }

    /// The facts this unit carries, earliest declared first.
    #[must_use]
    pub fn members(&self) -> &[usize] {
        &self.members
    }

    /// The evidence roles declared inside this unit.
    #[must_use]
    pub fn roles(&self) -> &[EvidenceRole] {
        &self.roles
    }

    fn carries_disconfirmation(&self) -> bool {
        self.roles.contains(&EvidenceRole::Disconfirmation)
    }
}

/// One unit's inspected worth: what it is made of, what was declared for it on
/// each axis, and the total the pack sorted it by.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UnitScore {
    /// The facts of the unit, earliest declared first.
    pub members: Vec<usize>,
    /// The evidence roles declared inside it.
    pub roles: Vec<EvidenceRole>,
    /// The declared magnitude reached on each axis.
    pub components: Components,
    /// `Σ weights[axis] × components[axis]`, saturating at `u64::MAX`.
    pub total: u64,
}

impl UnitScore {
    fn first(&self) -> usize {
        self.members[0]
    }
}

/// The one rule that ranks units: highest declared total is most preferred, and a
/// tie keeps the earlier-declared fact, because that is what declared-order
/// truncation already keeps. Units come out most preferred first, so a tight limit
/// gives up the tail.
pub(crate) fn preference(total: u64, first: usize) -> (Reverse<u64>, usize) {
    (Reverse(total), first)
}

/// A fact's declared relevance for one request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Preference {
    /// Which fact. Resolved against the context actually being packed, by the
    /// same rule as the material's evidence declarations, so an unresolvable
    /// reference is refused rather than ignored.
    pub fact: FactRef,
    pub value: PerMille,
}

/// A declared coverage scope's worth. Scopes are a closed set with no ordering of
/// their own, so this is a declared table rather than a map; a scope nobody
/// declares is worth zero, which is a host's statement, not a default judgement
/// about partial coverage.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CoveragePreference {
    pub scope: CoverageScope,
    pub value: PerMille,
}

/// The host's declared preferences for one request, as data.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default)]
    weights: Weights,
    /// Declared relevance per fact, in the order the host listed them. Duplicates
    /// keep the higher value, so assembling a policy from fragments does not
    /// depend on fragment order.
    #[serde(default)]
    relevance: Vec<Preference>,
    /// Declared worth per producer identity. A producer name is open-ended, so
    /// this one is a map; a literal fact has no producer and no source component.
    #[serde(default)]
    sources: BTreeMap<String, PerMille>,
    #[serde(default)]
    coverage: Vec<CoveragePreference>,
}

impl Policy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How much each axis counts. Without weights a policy declares preferences
    /// that cannot move anything; see [`Self::is_inert`].
    #[must_use]
    pub fn weights(mut self, weights: Weights) -> Self {
        self.weights = weights;
        self
    }

    /// Declare how relevant one fact is to this request.
    #[must_use]
    pub fn relevance(mut self, fact: FactRef, value: PerMille) -> Self {
        self.relevance.push(Preference { fact, value });
        self
    }

    /// Declare how much material from one producer is worth.
    #[must_use]
    pub fn prefer_source(mut self, producer: impl Into<String>, value: PerMille) -> Self {
        let producer = producer.into();
        let entry = self.sources.entry(producer).or_insert(PerMille::ZERO);
        if value > *entry {
            *entry = value;
        }
        self
    }

    /// Declare how much a coverage scope is worth.
    #[must_use]
    pub fn value_coverage(mut self, scope: CoverageScope, value: PerMille) -> Self {
        self.coverage.push(CoveragePreference { scope, value });
        self
    }

    /// True when no axis carries weight, so the policy cannot reorder any unit and
    /// the pack truncates in declared order exactly as it does with no policy.
    /// Declared preferences with no weights are reported here rather than applied
    /// invisibly.
    #[must_use]
    pub fn is_inert(&self) -> bool {
        self.weights.is_zero()
    }

    /// The worth of each unit in the order it was given, inspecting every axis it
    /// reached. Resolution and index checks use the material's own rules, so a
    /// declaration that does not name exactly one fact is refused as
    /// [`PackError`] rather than quietly dropped; a unit whose members all lack a
    /// declaration scores zero.
    pub fn score(
        &self,
        context: &ResolvedContext,
        units: &[Unit],
    ) -> Result<Vec<UnitScore>, PackError> {
        let len = context.facts.len();
        for unit in units {
            for member in unit.members() {
                if *member >= len {
                    return Err(PackError::IndexOutOfRange {
                        index: *member,
                        len,
                    });
                }
            }
        }
        let relevance = self.relevance_of(context, len)?;
        let weights = self.weights;

        let mut scored = Vec::with_capacity(units.len());
        for unit in units {
            let mut components = Components {
                relevance: PerMille::ZERO,
                source: PerMille::ZERO,
                coverage: PerMille::ZERO,
                contradiction: if unit.carries_disconfirmation() {
                    PerMille::FULL
                } else {
                    PerMille::ZERO
                },
            };
            for member in unit.members() {
                let fact = &context.facts[*member];
                components.relevance = components.relevance.max(relevance[*member]);
                components.source = components.source.max(
                    fact.producer()
                        .and_then(|producer| self.sources.get(producer))
                        .copied()
                        .unwrap_or(PerMille::ZERO),
                );
                components.coverage = components.coverage.max(fact.coverage.as_ref().map_or(
                    PerMille::ZERO,
                    |scope| {
                        self.coverage
                            .iter()
                            .filter(|declared| declared.scope == *scope)
                            .map(|declared| declared.value)
                            .max()
                            .unwrap_or(PerMille::ZERO)
                    },
                ));
            }
            let total = [
                (weights.relevance, components.relevance),
                (weights.source, components.source),
                (weights.coverage, components.coverage),
                (weights.contradiction, components.contradiction),
            ]
            .into_iter()
            .map(|(weight, component)| u64::from(weight.get()) * u64::from(component.get()))
            .sum();
            scored.push(UnitScore {
                members: unit.members().to_vec(),
                roles: unit.roles().to_vec(),
                components,
                total,
            });
        }
        Ok(scored)
    }

    /// The units ranked most preferred first, which is the order the pack holds
    /// them in: a tight limit gives up the tail first. Same rule as the pack, one
    /// place, so what a host inspects is what was used.
    pub fn order(
        &self,
        context: &ResolvedContext,
        units: &[Unit],
    ) -> Result<Vec<UnitScore>, PackError> {
        let mut scored = self.score(context, units)?;
        scored.sort_by_key(|score| preference(score.total, score.first()));
        Ok(scored)
    }

    /// Declared relevance per fact index, highest declaration winning.
    fn relevance_of(
        &self,
        context: &ResolvedContext,
        len: usize,
    ) -> Result<Vec<PerMille>, PackError> {
        let mut relevance = vec![PerMille::ZERO; len];
        for declared in &self.relevance {
            let index = resolve(&declared.fact, context)?;
            relevance[index] = relevance[index].max(declared.value);
        }
        Ok(relevance)
    }
}
