//! CO-VER-06, exact-check arm (acceptance case T28): one verbatim quote against
//! the revision-pinned locator it cites, over the corpus the crate already
//! ships and under a grant the host holds now.
//!
//! These tests are written against public surfaces only. They record the four
//! distinctions T28 requires, for the arm this profile performs:
//!
//! - A byte-exact quote is `Reproduced`, which licenses recording a source
//!   assertion and nothing else — a verbatim quote of a sentence the source
//!   itself marks unconfirmed still reproduces, and a paraphrase that keeps the
//!   meaning never matches, because no normalization is licensed here.
//! - A quote the store can answer but does not match is `Mismatch`, carrying
//!   where the two stop agreeing, and it stays textual: no other range,
//!   revision or source is judged.
//! - A citation the grant refuses — expired, re-scoped, outside the snapshot,
//!   past the byte ceiling, at an unsupported locator — is `Undecided` and asks
//!   for evidence. It is never a mismatch and never a negative.
//! - A store that cannot return bytes its grant authorizes is a verifier fault,
//!   a different instruction again.
//!
//! The last two are the acceptance clause that a failed verifier cannot be read
//! as a valid negative observation, and both are demonstrated against a real
//! `FileCorpus` on disk: the refusals come from the store's own policy and the
//! faults from tampered and deleted objects, not from a stand-in.

use std::num::NonZeroUsize;
use std::time::SystemTime;
use std::{fs, slice};

use compute_offload::context::ResolvedContext;
use compute_offload::contracts::{
    Coverage, CoverageScope, EvidenceClass, RelationHandle, RevisionId, RunId, SchemaId, ScopeId,
    SourceId, SourceLocator, SourceRef,
};
use compute_offload::corpus::{
    CorpusAccess, CorpusError, CorpusLimits, FileCorpus, PublishSource, Representation,
    SourceCitation,
};
use compute_offload::grounding::{
    check_quote, Divergence, NextStep, QuoteCheck, QuoteOutcome, QuotedClaim, Rejected,
};
use serde_json::json;

/// Context the citation below deliberately does not cover.
const PREAMBLE: &str = "Incident report, drafted by an operator.\n";
/// The sentence the claim quotes.
const QUOTE: &str = "Payments failed for 41 seconds after the 03:12 rollover.";
/// A sentence the report keeps after the quoted range, and marks unconfirmed.
const UNCONFIRMED: &str = "The retry ledger was never reconciled, so no total here is confirmed.";

fn report_body() -> String {
    format!("{PREAMBLE}{QUOTE}\n{UNCONFIRMED}")
}

fn published(id: &str) -> PublishSource {
    PublishSource {
        id: SourceId::new(id).unwrap(),
        schema: SchemaId::new("test.report.v1").unwrap(),
        representation: Representation::Text,
        extraction_version: RevisionId::new("extract-v1").unwrap(),
        segmentation_version: RevisionId::new("segments-v1").unwrap(),
        sources: vec![],
    }
}

fn range_of(source: &SourceRef, start: u64, end: u64) -> SourceRef {
    SourceRef {
        locator: SourceLocator::Bytes { start, end },
        ..source.clone()
    }
}

fn corpus_limits(bytes: u64, sources: usize) -> CorpusLimits {
    CorpusLimits {
        max_bytes: bytes,
        max_sources: NonZeroUsize::new(sources).unwrap(),
    }
}

/// The revision range one fragment of the report occupies, in the coordinates
/// a byte locator uses.
fn span(body: &str, fragment: &str) -> (u64, u64) {
    let start = body.find(fragment).expect("fragment occurs in the report") as u64;
    (start, start + fragment.len() as u64)
}

/// One published report, one live grant, and the citations the tests check.
struct Fixture {
    /// Held so the store stays on disk for the whole test; the corpus borrows it.
    _store: tempfile::TempDir,
    corpus: FileCorpus,
    access: CorpusAccess,
    run: RunId,
    body: String,
    report: SourceRef,
}

impl Fixture {
    fn new(byte_ceiling: u64) -> Self {
        let store = tempfile::tempdir().unwrap();
        let corpus = FileCorpus::open(store.path()).unwrap();
        let body = report_body();
        let report = corpus
            .publish_source(published("report"), body.as_bytes())
            .unwrap();
        let run = RunId::new("answer").unwrap();
        let snapshot = corpus.publish_snapshot(slice::from_ref(&report)).unwrap();
        let access = corpus
            .grant(
                run.clone(),
                ScopeId::new("reports").unwrap(),
                snapshot,
                corpus_limits(byte_ceiling, 4),
            )
            .unwrap();
        Self {
            _store: store,
            corpus,
            access,
            run,
            body,
            report,
        }
    }

    fn cite(&self, fragment: &str) -> SourceCitation {
        let (start, end) = span(&self.body, fragment);
        self.cite_range(start, end)
    }

    fn cite_range(&self, start: u64, end: u64) -> SourceCitation {
        self.corpus
            .cite(
                &self.access,
                &self.run,
                self.access.handle(),
                &range_of(&self.report, start, end),
            )
            .expect("the granted snapshot holds the report revision")
    }

    fn handle(&self) -> &RelationHandle {
        self.access.handle()
    }

    /// The claim's own quote against the range it says it reproduces.
    fn claim(&self, quote: &str, citation: SourceCitation) -> QuotedClaim {
        QuotedClaim::new(quote, citation).expect("a bounded, nonempty quote is admitted")
    }

    fn check(&self, quote: &str, citation: SourceCitation) -> QuoteCheck {
        let claim = self.claim(quote, citation);
        check_quote(&self.corpus, &self.access, &self.run, &claim)
    }
}

/// The quoted store's bytes, at the range it cites: a source assertion, and
/// only that. The report's own unconfirmed sentence reproduces just as cleanly,
/// which is the point — fidelity says the source says these words here, never
/// that they hold.
#[test]
fn a_verbatim_quote_reproduces_and_claims_no_entailment() {
    let fixture = Fixture::new(512 * 1024);
    let (start, end) = span(&fixture.body, QUOTE);

    let check = fixture.check(QUOTE, fixture.cite(QUOTE));
    assert_eq!(check.outcome, QuoteOutcome::Reproduced);
    assert_eq!(check.next_step(), NextStep::RecordReproduction);
    assert_eq!(check.evidence_class(), EvidenceClass::SourceAssertion);
    assert_eq!(
        check.coverage,
        Coverage {
            scope: CoverageScope::Full,
            evaluated: 1,
            total: Some(1),
            omissions: vec![],
        },
        "a completed comparison is full coverage over the one citation it read"
    );
    assert_eq!(check.cited, range_of(&fixture.report, start, end));

    // A byte-exact quote of wording the report itself disclaims is still only a
    // reproduction: the check carries no support judgment to override it.
    let caveat = fixture.check(UNCONFIRMED, fixture.cite(UNCONFIRMED));
    assert_eq!(caveat.outcome, QuoteOutcome::Reproduced);
    assert_eq!(
        caveat.next_step(),
        NextStep::RecordReproduction,
        "reproduction licenses recording the assertion, never endorsing it"
    );

    // The verdict names the pair and the range; it carries no wording of its
    // own, because the revision pin already fixes the bytes compared.
    let wire = serde_json::to_string(&check).unwrap();
    assert!(!wire.contains(QUOTE), "the quote does not travel: {wire}");
    assert!(!wire.contains(UNCONFIRMED), "nor does the source's text");
    assert_eq!(
        check.claim_hash,
        fixture.claim(QUOTE, fixture.cite(QUOTE)).claim_hash()
    );

    // Round-trip: a stored or forwarded record keeps its arm and its coverage.
    let value = serde_json::to_value(&check).unwrap();
    assert_eq!(value["outcome"], json!({ "outcome": "reproduced" }));
    assert_eq!(serde_json::from_value::<QuoteCheck>(value).unwrap(), check);
}

/// A quote that keeps the meaning but changes the wording is a mismatch, and a
/// one-byte alteration is localized to the exact offset. No normalization,
/// collation or semantic comparison is applied, and none is implied.
#[test]
fn a_mismatch_is_textual_and_points_at_where_it_diverges() {
    let fixture = Fixture::new(512 * 1024);
    let (start, end) = span(&fixture.body, QUOTE);
    let citation = fixture.cite(QUOTE);

    // Same length, one altered byte: the offset names the alteration exactly.
    let altered = QUOTE.replace("41", "42");
    assert_eq!(altered.len(), QUOTE.len());
    let digits = QUOTE.find("41").unwrap();
    // The two agree on the leading `4`, so the first byte that differs is the
    // digit — an offset a host can re-read without holding the quote.
    let check = fixture.check(&altered, citation.clone());
    let QuoteOutcome::Mismatch { divergence } = &check.outcome else {
        panic!(
            "a quote with one altered byte is a mismatch, got {:?}",
            check.outcome
        );
    };
    assert_eq!(
        divergence,
        &Divergence {
            offset: start + digits as u64 + 1,
            quote_bytes: QUOTE.len() as u64,
            source_bytes: QUOTE.len() as u64,
        },
        "revision coordinates, so a host can re-read the same byte without the quote"
    );
    // The coordinate rule this divergence exists to make usable: the offset is
    // the cited start plus the shared prefix, so it sits inside the range rather
    // than inside either length — here 62 past a 56-byte side on a range that
    // began at byte 39 of the revision.
    assert!(
        divergence.offset >= start
            && divergence.offset - start < divergence.quote_bytes.max(divergence.source_bytes),
        "divergence {:?} is not inside the cited range starting at {start}",
        divergence.offset
    );
    assert_eq!(check.next_step(), NextStep::ReviseQuote);
    assert_eq!(
        check.evidence_class(),
        EvidenceClass::SourceAssertion,
        "the store said what it holds here, which is evidence about the source"
    );
    assert_eq!(check.coverage.scope, CoverageScope::Full);

    // A paraphrase — semantically the same sentence — is a mismatch too.
    let paraphrase = "Payments were down for 41 seconds following the 03:12 rollover.";
    let paraphrased = fixture.check(paraphrase, citation.clone());
    let QuoteOutcome::Mismatch { divergence } = &paraphrased.outcome else {
        panic!("a paraphrase is not a match: {:?}", paraphrased.outcome);
    };
    assert!(
        divergence.offset > start && divergence.offset < end,
        "the two agree for a while and then stop: {:?}",
        divergence.offset
    );
    assert_eq!(divergence.source_bytes, QUOTE.len() as u64);
    assert_eq!(divergence.quote_bytes, paraphrase.len() as u64);
    assert_eq!(paraphrased.next_step(), NextStep::ReviseQuote);

    // Neither arm of a mismatch asserts anything about another source, and the
    // verdict carries no source text to reason over.
    let wire = serde_json::to_string(&paraphrased).unwrap();
    assert!(
        !wire.contains(QUOTE),
        "a mismatch reports offsets, not the bytes: {wire}"
    );
    assert!(
        !wire.contains("contradict"),
        "and never uses a contradiction word"
    );
}

/// A citation that covers more or less than the quote is repaired by reading
/// the divergence, not by loosening the comparison: the reported offset and
/// lengths make the corrected range computable, and re-checking it reproduces.
#[test]
fn a_range_that_stops_or_continues_early_is_a_mechanical_recite() {
    let fixture = Fixture::new(512 * 1024);
    let (start, end) = span(&fixture.body, QUOTE);

    // Cited range is the quote plus the newline that follows it.
    let wider = fixture.check(QUOTE, fixture.cite_range(start, end + 1));
    let QuoteOutcome::Mismatch { divergence } = &wider.outcome else {
        panic!("a wider citation is not a match: {:?}", wider.outcome);
    };
    assert_eq!(
        divergence.offset, end,
        "the extra byte is the first that differs"
    );
    assert_eq!(divergence.quote_bytes, QUOTE.len() as u64);
    assert_eq!(divergence.source_bytes, QUOTE.len() as u64 + 1);

    // The host cuts the citation to the length the report gives it, and the
    // same quote now reproduces — no wording changed, no tolerance applied.
    let narrowed = fixture.check(
        QUOTE,
        fixture.cite_range(start, start + divergence.quote_bytes),
    );
    assert_eq!(narrowed.outcome, QuoteOutcome::Reproduced);
    assert_eq!(narrowed.next_step(), NextStep::RecordReproduction);

    // The opposite: the quote runs past the cited range, so the range stops
    // early. That is not the source lacking the wording anywhere.
    let longer = format!("{QUOTE} (gateway_timeout on 2,918 charges)");
    let extended = fixture.check(&longer, fixture.cite(QUOTE));
    let QuoteOutcome::Mismatch { divergence } = &extended.outcome else {
        panic!("a longer quote is not a match: {:?}", extended.outcome);
    };
    assert_eq!(
        divergence.offset, end,
        "everything inside the range agreed; the divergence is the range's end"
    );
    assert!(
        divergence.source_bytes < divergence.quote_bytes,
        "so the repair is a wider citation: {:?}",
        divergence
    );
    assert_eq!(extended.next_step(), NextStep::ReviseQuote);
}

/// Every way a grant can refuse the read leaves the quote undecided and asks
/// for evidence. None of them is a mismatch, and none consumes the claim as
/// disproved: the store declined to answer, which says nothing about content.
#[test]
fn a_refused_read_gathers_evidence_and_observes_nothing() {
    let fixture = Fixture::new(512 * 1024);
    let (start, end) = span(&fixture.body, QUOTE);
    let citation = fixture.cite(QUOTE);

    // A grant the host let expire, while the store still holds the bytes.
    let expired = fixture.access.clone().expiring_at(SystemTime::UNIX_EPOCH);
    let claim = fixture.claim(QUOTE, citation.clone());
    let check = check_quote(&fixture.corpus, &expired, &fixture.run, &claim);

    // A citation retargeted at a scope the live grant does not carry.
    let mut retargeted = serde_json::to_value(&citation).unwrap();
    retargeted["handle"]["scope"] = json!("other-reports");
    let retargeted: SourceCitation = serde_json::from_value(retargeted).unwrap();

    // A revision the granted snapshot does not hold at all.
    let unknown: SourceCitation = serde_json::from_value(json!({
        "handle": fixture.handle(),
        "source": {
            "id": "elsewhere",
            "revision": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "extraction": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "locator": {"kind": "whole"},
        },
    }))
    .unwrap();

    // A range past the end of the revision, and a locator this store cannot
    // resolve, both refused before any byte is compared.
    let past_end = fixture.cite(QUOTE);
    let mut out_of_range = serde_json::to_value(&past_end).unwrap();
    out_of_range["source"]["locator"] = json!({"kind":"bytes","start":start,"end":end+4_096});
    let out_of_range: SourceCitation = serde_json::from_value(out_of_range).unwrap();
    let paged: SourceCitation = serde_json::from_value(json!({
        "handle": fixture.handle(),
        "source": {
            "id": "report",
            "revision": fixture.report.revision.as_str(),
            "extraction": fixture.report.extraction.as_str(),
            "locator": {"kind": "page", "page": 1},
        },
    }))
    .unwrap();

    // A citation no grant can carry: the store holds the range, its ceiling
    // does not. A different fixture, because the ceiling belongs to the grant.
    let tight = Fixture::new(16);

    let checks = [
        check,
        fixture.check(QUOTE, retargeted),
        fixture.check(QUOTE, unknown),
        fixture.check(QUOTE, out_of_range),
        fixture.check(QUOTE, paged),
        tight.check(QUOTE, tight.cite(QUOTE)),
    ];
    let reasons = [
        CorpusError::Expired,
        CorpusError::ScopeDenied,
        CorpusError::UnknownSource,
        CorpusError::InvalidRange,
        CorpusError::UnsupportedLocator,
        CorpusError::LimitExceeded {
            axis: "transfer_bytes".into(),
            maximum: 16,
        },
    ];
    for (check, reason) in checks.iter().zip(reasons) {
        assert_eq!(
            check.outcome,
            QuoteOutcome::Undecided {
                detail: reason.clone()
            },
            "the corpus's own reason is carried verbatim, got {:?}",
            check.outcome
        );
        assert_eq!(check.next_step(), NextStep::GatherEvidence);
        assert_eq!(check.evidence_class(), EvidenceClass::Unresolved);
        assert_eq!(check.coverage.scope, CoverageScope::Unknown);
        assert_eq!(check.coverage.evaluated, 0);
        assert_eq!(check.coverage.total, Some(1));
        assert!(
            !check.coverage.omissions.is_empty(),
            "the unevaluated citation is named, not silently dropped"
        );
        let wire = serde_json::to_string(check).unwrap();
        assert!(
            !wire.contains("\"mismatch\""),
            "a refusal is not a mismatch: {wire}"
        );
        assert!(!wire.contains(QUOTE), "and it carries no wording: {wire}");
    }

    // The omission names the range to fetch again, in the coordinates a host
    // would re-cite it with.
    assert_eq!(
        check_quote(
            &fixture.corpus,
            &fixture.access.clone().expiring_at(SystemTime::UNIX_EPOCH),
            &fixture.run,
            &fixture.claim(QUOTE, citation.clone())
        )
        .coverage
        .omissions,
        vec![format!("report/bytes {start}..{end}")]
    );

    // The claim survives untouched: a refused read consumed nothing, so the
    // same pair can be re-checked once the host has evidence again.
    let intact = fixture.claim(QUOTE, citation);
    assert_eq!(intact.quote(), QUOTE);
    assert_eq!(
        fixture.check(QUOTE, intact.citation().clone()).outcome,
        QuoteOutcome::Reproduced,
        "the store always held the right bytes; only the grant differed"
    );
}

/// A store that cannot return bytes its grant authorizes is a verifier fault,
/// told apart from retrieval insufficiency because re-granting will not help
/// and because the quote may be exactly right.
#[test]
fn a_store_that_cannot_answer_is_a_fault_not_a_negative() {
    let fixture = Fixture::new(512 * 1024);
    let chunks = fixture._store.path().join("chunks");
    let object = fs::read_dir(&chunks)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.path().is_file())
        .expect("the published body is one chunk")
        .path();

    // Correct grant, correct citation, wrong bytes on disk: the digest check
    // inside the reader refuses rather than substituting a rendering.
    fs::write(
        &object,
        b"rewritten by something that is not sha256 of the body",
    )
    .unwrap();
    let tampered = fixture.check(QUOTE, fixture.cite(QUOTE));
    assert_eq!(tampered.next_step(), NextStep::ReportVerifierFault);
    assert_eq!(tampered.evidence_class(), EvidenceClass::Unresolved);
    assert_eq!(tampered.coverage.scope, CoverageScope::Unknown);
    assert_eq!(tampered.coverage.evaluated, 0);
    assert!(
        matches!(
            tampered.outcome,
            QuoteOutcome::Undecided {
                detail: CorpusError::Corrupt { .. }
            }
        ),
        "the store reports its own corruption, got {:?}",
        tampered.outcome
    );
    assert!(
        !matches!(tampered.outcome, QuoteOutcome::Mismatch { .. }),
        "an outage must not become a mismatch, which a host could read as the claim failing"
    );

    // The object gone entirely: same instruction, because nothing was observed.
    fs::remove_file(&object).unwrap();
    let missing = fixture.check(QUOTE, fixture.cite(QUOTE));
    assert_eq!(missing.next_step(), NextStep::ReportVerifierFault);
    assert_eq!(missing.coverage.evaluated, 0);
    assert!(matches!(
        missing.outcome,
        QuoteOutcome::Undecided {
            detail: CorpusError::Corrupt { .. }
        }
    ));

    let wire = serde_json::to_string(&missing).unwrap();
    assert!(
        !wire.contains(QUOTE),
        "a fault report carries no wording: {wire}"
    );
    assert_eq!(
        serde_json::from_value::<QuoteCheck>(serde_json::to_value(&missing).unwrap()).unwrap(),
        missing
    );
}

/// The split between gathering evidence and reporting a fault is total over the
/// corpus's reasons, and written out variant by variant: a new `CorpusError`
/// variant is a build failure here rather than a silent default.
#[test]
fn every_corpus_reason_lands_on_one_next_step() {
    let report = SourceRef {
        id: SourceId::new("report").unwrap(),
        revision: RevisionId::new(
            "sha256:2222222222222222222222222222222222222222222222222222222222222222",
        )
        .unwrap(),
        extraction: RevisionId::new(
            "sha256:3333333333333333333333333333333333333333333333333333333333333333",
        )
        .unwrap(),
        locator: SourceLocator::Whole,
    };
    let check = |detail| QuoteCheck {
        claim_hash: "sha256:4444444444444444444444444444444444444444444444444444444444444444"
            .into(),
        cited: report.clone(),
        outcome: QuoteOutcome::Undecided { detail },
        coverage: Coverage {
            scope: CoverageScope::Unknown,
            evaluated: 0,
            total: Some(1),
            omissions: vec!["report/whole".into()],
        },
    };
    let faults = [
        CorpusError::Io {
            operation: "read object".into(),
            reason: "permission denied".into(),
        },
        CorpusError::Corrupt {
            reason: "object digest mismatch".into(),
        },
    ];
    let retrievable = [
        CorpusError::ScopeDenied,
        CorpusError::Expired,
        CorpusError::StaleSnapshot,
        CorpusError::InvalidHandle,
        CorpusError::UnknownSource,
        CorpusError::UnsupportedLocator,
        CorpusError::SnapshotRequiresWholeSource,
        CorpusError::InvalidRange,
        CorpusError::EmptySearch,
        CorpusError::MissingLineage,
        CorpusError::LimitExceeded {
            axis: "transfer_bytes".into(),
            maximum: 16,
        },
    ];
    for detail in faults {
        assert_eq!(check(detail).next_step(), NextStep::ReportVerifierFault);
    }
    for detail in retrievable {
        assert_eq!(check(detail).next_step(), NextStep::GatherEvidence);
    }
    // Both instructions are equally not a negative: neither reports the quote
    // reproduced, and neither reports it mismatched.
    let any = check(CorpusError::ScopeDenied);
    assert_eq!(any.evidence_class(), EvidenceClass::Unresolved);
    assert!(!matches!(
        any.outcome,
        QuoteOutcome::Reproduced | QuoteOutcome::Mismatch { .. }
    ));
}

/// An empty quote is admission, not an outcome: there is nothing to compare, so
/// no `QuoteCheck` exists to blame the source for. The opaque pair makes that
/// unrepresentable rather than merely discouraged.
#[test]
fn an_empty_quote_is_refused_before_any_read() {
    let fixture = Fixture::new(512 * 1024);
    assert_eq!(
        QuotedClaim::new("", fixture.cite(QUOTE)),
        Err(Rejected::EmptyQuote)
    );
    assert_eq!(
        Rejected::EmptyQuote.to_string(),
        "a quoted claim needs at least one byte of quote"
    );
    // Whitespace alone is a real quote of real bytes, and is admitted: the
    // store, not this module, decides whether the range holds them.
    assert!(QuotedClaim::new(
        "\n",
        fixture.cite_range(
            span(&fixture.body, QUOTE).1,
            span(&fixture.body, QUOTE).1 + 1
        )
    )
    .is_ok());
}

#[test]
fn the_quote_ceiling_counts_utf8_bytes_and_is_inclusive() {
    use compute_offload::grounding::MAX_QUOTE_BYTES;

    let fixture = Fixture::new(512 * 1024);
    let mut at_ceiling = "é".repeat(MAX_QUOTE_BYTES / 2);
    if MAX_QUOTE_BYTES % 2 == 1 {
        at_ceiling.push('x');
    }
    assert!(QuotedClaim::new(&at_ceiling, fixture.cite(QUOTE)).is_ok());
    let over = format!("{at_ceiling}x");
    assert_eq!(
        QuotedClaim::new(&over, fixture.cite(QUOTE)),
        Err(Rejected::QuoteTooLarge {
            bytes: MAX_QUOTE_BYTES + 1
        })
    );
}

/// A verdict belongs to the pair it measured: the same wording cited to two
/// ranges gets two answers and two identities, so no handle or label decides
/// content and no verdict can be reused across pairs.
#[test]
fn a_verdict_belongs_to_its_pair_not_its_label() {
    let fixture = Fixture::new(512 * 1024);
    let quote = UNCONFIRMED; // wording that belongs to the second range
    let first = fixture.check(quote, fixture.cite(QUOTE));
    let second = fixture.check(quote, fixture.cite(UNCONFIRMED));

    assert!(matches!(first.outcome, QuoteOutcome::Mismatch { .. }));
    assert_eq!(second.outcome, QuoteOutcome::Reproduced);
    assert_ne!(
        first.claim_hash, second.claim_hash,
        "different citations of the same wording are different claims"
    );
    assert_eq!(
        fixture.check(quote, fixture.cite(UNCONFIRMED)).claim_hash,
        second.claim_hash,
        "the same pair is the same claim, so a retry is correlatable"
    );
    assert_eq!(first.next_step(), NextStep::ReviseQuote);
    assert_eq!(second.next_step(), NextStep::RecordReproduction);
}

/// The host seam this check is for: text that entered a prompt as a cited
/// source fact is the same bytes the check compares, so an answer built from
/// that fact can be verified against the citation it traveled with — and an
/// answer that quietly re-worded it cannot.
#[test]
fn a_source_fact_in_a_prompt_is_the_quote_the_check_compares() {
    let fixture = Fixture::new(512 * 1024);
    let citation = fixture.cite(QUOTE);
    let mut context = ResolvedContext::default();
    context
        .push_source_fact(
            "quote",
            &fixture.corpus,
            &fixture.access,
            &fixture.run,
            &citation,
        )
        .expect("the live grant authorizes the cited range");
    let fact = context.facts.first().expect("one source fact");
    assert_eq!(fact.value.as_str(), Some(QUOTE));

    let echoed = fixture.check(fact.value.as_str().unwrap(), citation.clone());
    assert_eq!(echoed.outcome, QuoteOutcome::Reproduced);

    // An answer that rounded the number is a textual mismatch, whatever it
    // still means.
    let smoothed = fact
        .value
        .as_str()
        .unwrap()
        .replace("41 seconds", "about forty seconds");
    let drifted = fixture.check(&smoothed, citation);
    assert_eq!(drifted.next_step(), NextStep::ReviseQuote);
    assert!(matches!(drifted.outcome, QuoteOutcome::Mismatch { .. }));
}
