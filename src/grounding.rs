//! Verbatim-quote checking against a revision-pinned source locator
//! (`CO-VER-06`; the exact-check arm of `T28`).
//!
//! An answer that quotes a source owes one exact check before it travels: are
//! these the bytes the source holds at that locator? [`QuotedClaim`] pairs one
//! quote with the one [`SourceCitation`] it claims to reproduce, and
//! [`check_quote`] compares that pair under the grant in hand. The
//! [`QuoteCheck`] it returns keeps three answers apart — reproduced, mismatch,
//! undecided — and reports the one machine-readable instruction a repair loop
//! needs through [`QuoteCheck::next_step`] beside the assurance axis through
//! [`QuoteCheck::evidence_class`].
//!
//! Three rules the rest of the module exists to keep:
//!
//! 1. **A match is fidelity, never entailment.** `Reproduced` states that the
//!    store returned exactly the quote's bytes for the pinned range, and
//!    nothing else. It does not state that the source supports what the quote
//!    asserts, that the quote is representative, or that the surrounding text
//!    agrees with it; a byte-identical quote of a false statement stays false.
//!    The comparison is over raw bytes, so no normalization, folding,
//!    collation, tokenization or case mapping is applied — and none is
//!    licensed by this outcome. A quote published as `Text` that differs from
//!    the stored bytes by one newline is a mismatch, not a near match.
//! 2. **A mismatch is textual, never contradiction.** `Mismatch` means the
//!    store answered and its bytes for that range are not the quote's. That is
//!    the exact-claim arm only: no other range, revision or source is assessed,
//!    so it is not `T28`'s "contradictory source" arm, which needs two sources
//!    read and compared. [`Divergence`] reports where the two stop agreeing,
//!    in revision coordinates, with both lengths beside it, so repairing the
//!    wording or re-citing the span the quote actually reproduces is mechanical
//!    rather than a guess.
//! 3. **A check that did not run decides nothing.** Authorization, snapshot,
//!    range and store failures are reported as `Undecided`, carrying the
//!    corpus's own reason verbatim. They never become a mismatch, an empty
//!    match or a negative observation: an expired grant says the host cannot
//!    read the citation now, and a corrupt object says the store could not
//!    answer — neither is evidence about the quoted content. [`NextStep`] is
//!    where those two are told apart, as evidence gathering versus a reported
//!    verifier fault, because a repair loop must not retry the store for a
//!    scope it simply no longer holds, nor treat a missing span as a fault.
//!
//! No second data owner. The source side of the comparison comes only from
//! [`FileCorpus::reopen`] under the [`CorpusAccess`] grant the host holds now,
//! with the corpus's own scope, snapshot, expiry and byte limits deciding
//! whether it runs. A citation therefore supplies identifiers and never
//! content, while a quote supplies text and never bytes attributed to a source:
//! agreement of identifiers is not agreement of content, and nothing here
//! resolves a handle into text it did not read.
//!
//! Search and materialization already exist elsewhere, and this is not a third
//! copy of either. [`FileCorpus::find_literal`] answers where a phrase occurs
//! across caller-named ranges, and [`crate::context::ResolvedContext::push_source_fact`]
//! turns cited bytes into one prompt fact. Neither answers whether a particular
//! quote reproduces *its own* citation, and neither carries a verdict, a repair
//! instruction or an evidence class. This module is that check only, over the
//! same reader.
//!
//! Bounding: one claim per call, so one read per call, and that read is the
//! store's own — its grant limits apply before any body is loaded. There is no
//! ledger here: no engine dialogue is spent and a caller cannot reset a limit
//! it never held, so `CO-VER-04` accounting stays with the corpus and the run.
//! Quotes must be nonempty and fit [`MAX_QUOTE_BYTES`] before they are copied
//! or hashed. A refusal ([`Rejected`]) makes no claim about the source.
//!
//! Not delivered: textual-support assessment (a learned judgment),
//! contradiction assessment across sources, retrieval ranking or sufficiency,
//! any normalization tolerance, multi-claim or batch checking, an operation
//! kind, a wire schema, an MCP route, a repair loop, or persistence. This is a
//! Rust library profile, so a host calls it in-process and owns whatever it
//! decides to do with the outcome.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::contracts::{Coverage, CoverageScope, EvidenceClass, RunId, SourceLocator, SourceRef};
use crate::corpus::{CorpusAccess, CorpusError, FileCorpus, SourceCitation};
use crate::graph::stable_hash;

/// Maximum UTF-8 byte length of one quote; the source read separately obeys
/// the current corpus grant.
pub const MAX_QUOTE_BYTES: usize = crate::contracts::MAX_CONTROL_BYTES;

/// Why a quoted claim could not be formed. Admission only, carried in a
/// `Result` and never an outcome: it reports through [`fmt::Display`], decides
/// nothing about a source, and blames no store.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Rejected {
    /// A zero-byte quote reproduces nothing, so there is no comparison to run.
    /// Checking it would report whatever the citation covers as a mismatch, or
    /// a match on an empty range — either way a verdict about an absence of
    /// wording rather than about the source.
    EmptyQuote,
    /// The quote exceeds the profile's byte ceiling.
    QuoteTooLarge { bytes: usize },
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyQuote => write!(f, "a quoted claim needs at least one byte of quote"),
            Self::QuoteTooLarge { bytes } => {
                write!(
                    f,
                    "quote is {bytes} bytes; the maximum is {MAX_QUOTE_BYTES}"
                )
            }
        }
    }
}

impl std::error::Error for Rejected {}

/// One quote and the one citation it claims to reproduce.
///
/// The pair is opaque and constructed, so it cannot be decoded into an
/// unchecked shape: [`QuotedClaim::new`] is the only way to hold one, and a
/// claim always names both sides. Keeping them together is the point — a host
/// that checked quote A against citation B has measured nothing, and a stored
/// verdict that cannot say which pair it measured is unusable.
///
/// Neither half carries authority. The citation is the identifier
/// [`crate::corpus::FileCorpus::cite`] issued and decides nothing but what to
/// try to read; the quote is caller wording and never enters the comparison as
/// source content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuotedClaim {
    quote: String,
    citation: SourceCitation,
}

impl QuotedClaim {
    /// Pair one quote with the citation it claims to reproduce. The citation
    /// comes from [`FileCorpus::cite`] — or from a host's own record of one —
    /// and is moved into the claim.
    ///
    /// # Errors
    ///
    /// Rejects empty quotes and quotes larger than [`MAX_QUOTE_BYTES`].
    pub fn new(quote: &str, citation: SourceCitation) -> Result<Self, Rejected> {
        if quote.is_empty() {
            return Err(Rejected::EmptyQuote);
        }
        if quote.len() > MAX_QUOTE_BYTES {
            return Err(Rejected::QuoteTooLarge { bytes: quote.len() });
        }
        Ok(Self {
            quote: quote.to_owned(),
            citation,
        })
    }

    /// The wording being checked, as supplied by the host.
    pub fn quote(&self) -> &str {
        &self.quote
    }

    /// The revision-pinned range the quote claims to reproduce.
    pub fn citation(&self) -> &SourceCitation {
        &self.citation
    }

    /// Identity of the pair, covering the quote's bytes and the whole
    /// citation — handle, source, revision, extraction and locator. A retry
    /// that changed either side is a different claim, so a verdict cannot be
    /// reused across pairs (the correlation rule `CO-VER-01` states for solver
    /// answers).
    pub fn claim_hash(&self) -> String {
        stable_hash(json!({
            "quote": self.quote,
            "citation": self.citation,
        }))
    }
}

/// Where the quote and the bytes the citation covers stop agreeing.
///
/// Offsets are in revision coordinates — the cited locator's own start plus the
/// bytes the two sides share — so the same number narrows a citation without
/// recomputing anything. Both lengths travel beside it because they say which
/// repair applies: a quote shorter than the range it cites is reproduced by
/// cutting the citation down to `quote_bytes`; a quote longer than the range is
/// not evidence of any wording the source lacks there, only of a range that
/// stops early.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Divergence {
    /// Offset of the first byte that differs, or of the first byte one side
    /// carries and the other does not. Measured from the cited range's own
    /// start, it is always below the longer side's length, because the two sides
    /// are never equal when this is reported; for a byte-range citation the
    /// revision-coordinate offset is that start plus the shared prefix, so it
    /// can sit past the end of either side on its own.
    pub offset: u64,
    pub quote_bytes: u64,
    pub source_bytes: u64,
}

/// What one check concluded. The three arms are the exact-check distinction
/// `T28` requires, and they are never collapsed into a Boolean: there is no
/// `passed` here, because a check that did not run and a check that found
/// different bytes owe opposite instructions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum QuoteOutcome {
    /// The store returned exactly the quote's bytes for the cited range.
    /// Fidelity of reproduction, and nothing about what the quote asserts.
    Reproduced,
    /// The store returned the cited bytes and they are not the quote's.
    /// Textual mismatch only: no other range, revision or source was read.
    Mismatch { divergence: Divergence },
    /// No comparison happened. The store refused or failed the read, so no
    /// observation about the quoted content was made.
    Undecided {
        /// The corpus's own reason, kept verbatim rather than paraphrased, so a
        /// host can see which obligation refused it without this module
        /// inventing a second taxonomy over the same ten variants.
        detail: CorpusError,
    },
}

/// What the outcome licenses a host to do next, and what it forbids.
///
/// One rule keyed on the outcome alone, exposed by [`QuoteCheck::next_step`]
/// rather than stored beside it: a verdict cannot disagree with its own
/// instruction, and the wire record gains no redundant field. The classification
/// of [`CorpusError`] is written out variant by variant, so a new corpus reason
/// is a build failure here rather than a silent default into whichever arm the
/// wildcard kept.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NextStep {
    /// Record the quote as a source assertion for the pinned range, with the
    /// citation attached. It establishes only that the source says these bytes
    /// here; anything the quote is offered to support still needs its own check.
    RecordReproduction,
    /// Repair the wording, or re-cite the span the quote actually reproduces.
    /// The store answered, so this is a comparison the host can finish by
    /// reading [`Divergence`] — and it is not permission to record a
    /// contradiction, a false claim, or a judgment on any other source.
    ReviseQuote,
    /// Obtain the evidence again: reopen under a live grant, refresh the
    /// snapshot, cite a range the snapshot holds at a supported locator, widen
    /// the citation within the grant's byte ceiling, or rank and retrieve a
    /// different span. Nothing about the quoted content was observed, so no
    /// negative may be recorded and no omission may be reported as exhaustion.
    GatherEvidence,
    /// The store could not answer a read its grant authorizes: I/O failed or an
    /// object did not match its digest. Report the outage and retry or escalate.
    /// Never interpret it as absence — the bytes may be exactly the quote's.
    ReportVerifierFault,
}

/// One bounded check, correlated to the pair it measured.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteCheck {
    /// [`QuotedClaim::claim_hash`] of the pair this verdict belongs to.
    pub claim_hash: String,
    /// The revision-pinned range the claim cited, as the citation carried it.
    /// Identification, not proof it was read: [`Self::outcome`] says whether the
    /// store returned those bytes, and a refused read still names what the host
    /// asked for, so an omission can be repaired without the claim in hand.
    pub cited: SourceRef,
    pub outcome: QuoteOutcome,
    /// Whether anything was compared. One citation is one unit of coverage, so a
    /// completed comparison is `Full` over `1` and a refused one is `Unknown`
    /// with the citation named as the omission (the `CO-EVID-03` rule that a
    /// result from a subset is never an exhaustive result).
    pub coverage: Coverage,
}

impl QuoteCheck {
    /// The assurance axis: what this conclusion rests on. A completed
    /// comparison rests on an authorized read of the source, which is a
    /// [`EvidenceClass::SourceAssertion`] — what the source says, not whether it
    /// is true — and nothing here reaches `SolverResult` or `ExactComputation`.
    /// A comparison that did not run is [`EvidenceClass::Unresolved`], so a
    /// refusal cannot be consumed as a negative observation.
    pub fn evidence_class(&self) -> EvidenceClass {
        match self.outcome {
            QuoteOutcome::Reproduced | QuoteOutcome::Mismatch { .. } => {
                EvidenceClass::SourceAssertion
            }
            QuoteOutcome::Undecided { .. } => EvidenceClass::Unresolved,
        }
    }

    /// The one instruction this outcome supports. See [`NextStep`].
    pub fn next_step(&self) -> NextStep {
        match &self.outcome {
            QuoteOutcome::Reproduced => NextStep::RecordReproduction,
            QuoteOutcome::Mismatch { .. } => NextStep::ReviseQuote,
            QuoteOutcome::Undecided { detail } => match detail {
                // The store had the grant's blessing and still could not answer.
                CorpusError::Io { .. } | CorpusError::Corrupt { .. } => {
                    NextStep::ReportVerifierFault
                }
                // The citation is out of reach as written: authorization,
                // snapshot, range, locator or ceiling refused it. Re-reading is
                // the repair, and no attempt to read was made on that basis.
                CorpusError::ScopeDenied
                | CorpusError::Expired
                | CorpusError::StaleSnapshot
                | CorpusError::InvalidHandle
                | CorpusError::UnknownSource
                | CorpusError::UnsupportedLocator
                | CorpusError::InvalidRange
                | CorpusError::LimitExceeded { .. } => NextStep::GatherEvidence,
                // Held by the taxonomy, unreachable from one reopen: a snapshot
                // publishes whole revisions and a literal search is not this
                // check's route. Listed so the split stays exhaustive.
                CorpusError::SnapshotRequiresWholeSource
                | CorpusError::EmptySearch
                | CorpusError::MissingLineage => NextStep::GatherEvidence,
            },
        }
    }
}

/// Check one quoted claim against the source bytes its citation covers, under
/// the grant in hand. The only entry point: one claim, one read, one outcome.
///
/// The comparison never decodes the source. [`FileCorpus::reopen`] returns the
/// bytes for the cited range as stored, and a declared representation is not
/// rechecked there, so a range that holds non-UTF-8 bytes is answered with them
/// and simply is not the quote — which is fidelity talk, not a fault.
pub fn check_quote(
    corpus: &FileCorpus,
    access: &CorpusAccess,
    run: &RunId,
    claim: &QuotedClaim,
) -> QuoteCheck {
    let cited = claim.citation().source().clone();
    let outcome = match corpus.reopen(access, run, claim.citation()) {
        Err(detail) => QuoteOutcome::Undecided { detail },
        Ok(read) => {
            let quote = claim.quote().as_bytes();
            if quote == read.bytes.as_slice() {
                QuoteOutcome::Reproduced
            } else {
                QuoteOutcome::Mismatch {
                    divergence: divergence(quote, &read.bytes, &cited),
                }
            }
        }
    };
    let coverage = coverage(&cited, &outcome);
    QuoteCheck {
        claim_hash: claim.claim_hash(),
        cited,
        outcome,
        coverage,
    }
}

/// The offset at which the two sides stop agreeing, in revision coordinates.
fn divergence(quote: &[u8], source: &[u8], cited: &SourceRef) -> Divergence {
    let shared = quote
        .iter()
        .zip(source.iter())
        .take_while(|(a, b)| a == b)
        .count();
    Divergence {
        offset: range_start(cited) + shared as u64,
        quote_bytes: quote.len() as u64,
        source_bytes: source.len() as u64,
    }
}

/// Where the cited range begins inside its revision. A read only completes for
/// a whole revision or a byte range, so no other locator contributes an offset.
fn range_start(cited: &SourceRef) -> u64 {
    match cited.locator {
        SourceLocator::Bytes { start, .. } => start,
        SourceLocator::Whole => 0,
        SourceLocator::Page { .. } | SourceLocator::Cells { .. } => 0,
    }
}

/// Whether the check compared anything, and what it therefore left unevaluated.
fn coverage(cited: &SourceRef, outcome: &QuoteOutcome) -> Coverage {
    let compared = !matches!(outcome, QuoteOutcome::Undecided { .. });
    Coverage {
        scope: if compared {
            CoverageScope::Full
        } else {
            CoverageScope::Unknown
        },
        evaluated: u64::from(compared),
        total: Some(1),
        omissions: if compared {
            Vec::new()
        } else {
            vec![describe(cited)]
        },
    }
}

/// Name the range a refused check asked for, so an omission identifies what to
/// fetch again rather than restating a failure the outcome already carries.
fn describe(cited: &SourceRef) -> String {
    let locator = match &cited.locator {
        SourceLocator::Whole => "whole".to_string(),
        SourceLocator::Bytes { start, end } => format!("bytes {start}..{end}"),
        SourceLocator::Page { page } => format!("page {page}"),
        SourceLocator::Cells {
            table,
            row_start,
            row_end,
            column_start,
            column_end,
        } => format!(
            "cells {}[{row_start}..{row_end}][{column_start}..{column_end}]",
            table.as_str()
        ),
    };
    format!("{}/{locator}", cited.id.as_str())
}
