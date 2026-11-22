//! CO-CTX-02 / T14: context packing against the full rendered request.
//!
//! These tests are written against the public surface only. They record the
//! audited defect (raw line accounting undercounts the rendered annotated
//! prompt), and the strict path's obligations: exact target-tokenizer counting
//! or an explicit conservative bound over instructions, evidence labels, the
//! omission summary, host stable prefix/tool overhead and reserved output; an
//! explicit needs-more-budget outcome for mandatory material; and unverified
//! fit that can never satisfy a strict limit.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use compute_offload::contracts::EvidenceClass;
use compute_offload::executors::{
    execute_operations_with_planner, execute_operations_with_registry, ExecutionContext,
    ExecutionReceipt, ExecutorRegistry, OperationExecutor,
};
use compute_offload::resumable::{
    execute_until_synthesis_with, resume_plan_with, ExecutionError, ExecutionOutcome,
    SynthesisResult,
};
use compute_offload::{
    CostEstimate, ExecutorKind, Operation, OperationKind, OperationPlanner, PlannerConfig,
};

use compute_offload::context::{
    byte_bound, Admission, AdmissionRefusal, ConservativeBound, ContextPacket, EvidenceLink,
    EvidenceRole, FactRef, Fit, Limits, Material, PackBasis, PackError, PromptEnvelope,
    PromptPolicy, ResolvedContext, StrictBasis, StrictPacket, TokenCounter, TokenCounters,
    UnverifiedReason,
};
use proptest::prelude::*;
use serde_json::{json, Value};

/// A limit treated as unlimited; real totals stay far below it.
const ROOM: u64 = 1_000_000;

fn receipt(id: &str, kind: OperationKind, output: Value) -> ExecutionReceipt {
    let operation = Operation {
        input_key: output.clone(),
        ..Operation::new(id, kind)
    };
    ExecutionReceipt::finalize_with_model(
        &operation,
        ExecutorKind::CpuAffordance,
        None,
        CostEstimate {
            quality: 0.9,
            ..CostEstimate::default()
        },
        output,
    )
}

/// One exact producer with a relation output and one neural producer.
///
/// Fact order: closure pairs 0..=2, `count` 3, `draft` 4.
fn mixed_context() -> ResolvedContext {
    let receipts: BTreeMap<String, ExecutionReceipt> = BTreeMap::from([
        (
            "reach".to_string(),
            receipt(
                "reach",
                OperationKind::DatalogDerivation,
                json!({"closure": [["a", "b"], ["b", "c"], ["c", "d"]], "derived_count": 3}),
            ),
        ),
        (
            "draft".to_string(),
            receipt(
                "draft",
                OperationKind::NeuralSynthesis,
                json!({"note": "payments fail intermittently under load"}),
            ),
        ),
    ]);
    let declared = json!({
        "instruction": "Summarize the incident for the on-call engineer.",
        "closure": {"$from": "reach", "path": ""},
        "count": {"$from": "reach", "path": "/derived_count"},
        "draft": {"$from": "draft", "path": "/note"},
    });
    let resolved = json!({
        "instruction": "Summarize the incident for the on-call engineer.",
        "closure": [["a", "b"], ["b", "c"], ["c", "d"]],
        "count": 3,
        "draft": "payments fail intermittently under load",
    });
    ResolvedContext::from_resolved_input(&declared, &resolved, &receipts)
}

/// A hypothesis declared before the exact material that backs it, so declared
/// priority alone would keep the claim and drop its support.
fn claim_context() -> ResolvedContext {
    let receipts: BTreeMap<String, ExecutionReceipt> = BTreeMap::from([
        (
            "hypo".to_string(),
            receipt(
                "hypo",
                OperationKind::NeuralSynthesis,
                json!({"text": "the outage followed the 03:12 config rollover"}),
            ),
        ),
        (
            "audit".to_string(),
            receipt(
                "audit",
                OperationKind::DatalogDerivation,
                json!({
                    "qualifies": "rollback was available and was not taken",
                    "supports": [["rollover", "incident"]]
                }),
            ),
        ),
    ]);
    let declared = json!({
        "instruction": "Explain the outage.",
        "a_claim": {"$from": "hypo", "path": "/text"},
        "b_support": {"$from": "audit", "path": "/supports"},
        "c_qualification": {"$from": "audit", "path": "/qualifies"},
    });
    let resolved = json!({
        "instruction": "Explain the outage.",
        "a_claim": "the outage followed the 03:12 config rollover",
        "b_support": [["rollover", "incident"]],
        "c_qualification": "rollback was available and was not taken",
    });
    ResolvedContext::from_resolved_input(&declared, &resolved, &receipts)
}

fn envelope() -> PromptEnvelope {
    PromptEnvelope {
        stable_prefix_tokens: 120,
        tool_overhead_tokens: 40,
        reserved_output_tokens: 200,
    }
}

fn render_of(context: &ResolvedContext) -> String {
    ContextPacket::pack(context, ROOM).render()
}

fn labels(packet: &ContextPacket) -> Vec<&str> {
    packet
        .facts
        .iter()
        .map(|fact| fact.label.as_str())
        .collect()
}

fn omitted(packet: &ContextPacket) -> Vec<&str> {
    packet
        .omissions
        .iter()
        .map(|omission| omission.label.as_str())
        .collect()
}

/// The audited defect: `injected_tokens` charges raw materialized lines at
/// chars/4, while the prompt actually sent is the annotated render carrying the
/// instruction, evidence labels, omission summary and residual instruction.
#[test]
fn legacy_accounting_undercounts_the_rendered_prompt() {
    let context = mixed_context();
    let packet = ContextPacket::pack(&context, 4_000);
    assert!(
        !packet.verified,
        "the legacy path is explicitly unverified and stays that way"
    );
    assert_eq!(packet.fit_basis, PackBasis::Heuristic);
    assert_eq!(packet.omissions, Vec::new());

    let raw_lines: u64 = packet
        .facts
        .iter()
        .map(|fact| (fact.line.len() as u64).div_ceil(4) + 1)
        .sum();
    assert_eq!(
        packet.injected_tokens, raw_lines,
        "the legacy figure is still the raw per-line count callers priced on"
    );

    let rendered = byte_bound(&render_of(&context));
    assert!(
        packet.injected_tokens * 2 < rendered,
        "charged {} vs rendered prompt bound {}: annotated output costs more",
        packet.injected_tokens,
        rendered
    );
    // The gap is the labeling and framing, not the fact text.
    assert!(render_of(&context).contains("[exact_computation]"));
    assert!(render_of(&context).contains("[model_hypothesis]"));
}

#[test]
fn legacy_pack_keeps_its_order_omissions_and_handles() {
    let context = mixed_context();
    let packet = ContextPacket::pack(&context, 12);
    assert!(packet.truncated);
    assert!(!packet.facts.is_empty());
    assert_eq!(packet.total_available, context.facts.len());
    assert_eq!(
        packet.omissions.len(),
        context.facts.len() - packet.facts.len(),
        "nothing is dropped without a handle"
    );
    for omission in &packet.omissions {
        assert!(
            matches!(omission.producer.as_str(), "reach" | "draft"),
            "every omission names a real producer: {omission:?}"
        );
        assert!(!omission.reason.is_empty());
    }
    assert!(packet.render().contains("omitted"));
}

/// A host-provided measurement is over the full rendered request, not per line.
#[test]
fn strict_pack_measures_the_full_rendered_request_with_the_host_tokenizer() {
    let context = mixed_context();
    let counter: TokenCounter = Arc::new(|text: &str| {
        // Deterministic stand-in for a target tokenizer: one token per word.
        text.split_whitespace().count() as u64
    });
    let render = render_of(&context);
    let content = counter(&render);
    let limits = Limits::exact(
        content + 360,
        "fixture-whitespace-tokenizer",
        counter.clone(),
    );

    let packed =
        StrictPacket::pack(&context, &envelope(), &limits, &Material::default()).expect("material");

    assert!(matches!(packed.basis(), PackBasis::Exact { .. }));
    assert!(packed.fits(), "{:?}", packed.fit());
    assert_eq!(packed.content_tokens(), content);
    assert_eq!(packed.header_tokens().unwrap(), 160);
    assert_eq!(packed.reserved_output_tokens(), 200);
    assert_eq!(packed.total_tokens().unwrap(), content + 360);
    assert_eq!(packed.limit(), Some(content + 360));
    assert_eq!(
        packed.packet().render(),
        render,
        "the measured text is the dispatched text"
    );
    assert!(packed.packet().verified);
    assert!(matches!(packed.packet().fit_basis, PackBasis::Exact { .. }));
    assert_eq!(packed.packet().render_tokens, content);
    assert_eq!(packed.packet().envelope, envelope());
}

/// Without a tokenizer, an explicit conservative bound may carry the strict
/// limit, and it is recorded as a bound rather than a measurement.
#[test]
fn strict_pack_admits_an_explicit_conservative_bound() {
    let context = mixed_context();
    let whole = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &Material::default(),
    )
    .expect("material");
    assert!(whole.fits());
    assert!(matches!(whole.basis(), PackBasis::Conservative { .. }));
    assert_eq!(whole.limit(), Some(ROOM));
    assert_eq!(
        whole.content_tokens(),
        byte_bound(&render_of(&context)),
        "the bound covers the annotated render, not the raw lines"
    );
    assert!(whole.content_tokens() > ContextPacket::pack(&context, ROOM).injected_tokens);
    assert!(matches!(
        whole.packet().fit_basis,
        PackBasis::Conservative {
            bytes_per_token: NonZeroU32::MIN
        }
    ));
    assert!(
        whole.packet().verified,
        "a bound that meets the limit is verified"
    );

    // The same request measured exactly costs less than the bound carries: a
    // bound holds the limit by reserving more, never by undercounting.
    let counter: TokenCounter = Arc::new(|text: &str| text.split_whitespace().count() as u64);
    let exact = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::exact(ROOM, "fixture-whitespace-tokenizer", counter.clone()),
        &Material::default(),
    )
    .expect("material");
    assert!(exact.fits());
    assert_eq!(exact.content_tokens(), counter(&render_of(&context)));
    assert!(exact.content_tokens() < whole.content_tokens());
}

/// A limit that is neither measured nor conservatively bounded is unverified
/// and cannot satisfy a strict limit.
#[test]
fn unverified_fit_cannot_satisfy_a_strict_limit() {
    let context = mixed_context();
    let packed = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::unverified(),
        &Material::default(),
    )
    .expect("material");

    assert_eq!(*packed.basis(), PackBasis::Heuristic);
    assert!(!packed.fits(), "unverified fit never satisfies a limit");
    assert_eq!(
        packed.fit(),
        Fit::Unverified {
            limit: None,
            reason: UnverifiedReason::NoBasis,
        }
    );
    assert_eq!(packed.limit(), None, "no verified limit is claimed");
    assert_eq!(
        packed.total_tokens().unwrap(),
        packed.content_tokens() + 360
    );
    assert_eq!(packed.header_tokens().unwrap(), 160);
    assert_eq!(packed.reserved_output_tokens(), 200);
    // The figure reported is an estimate of the render, so it exceeds the raw
    // line charge the legacy path priced on, and stays under the sound bound.
    assert!(
        packed.content_tokens() > ContextPacket::pack(&context, ROOM).injected_tokens,
        "{} vs raw lines",
        packed.content_tokens()
    );
    assert!(packed.content_tokens() < byte_bound(&packed.packet().render()));
    // Material is still packed and still describes itself honestly.
    assert_eq!(packed.packet().facts.len(), context.facts.len());
    assert!(!packed.packet().verified);
    assert_eq!(packed.packet().fit_basis, PackBasis::Heuristic);
    assert!(packed.packet().render().contains("Summarize the incident"));
}

/// Mandatory material that cannot fit yields an explicit outcome; nothing is
/// dropped quietly and nothing half-ships.
#[test]
fn mandatory_material_that_cannot_fit_yields_needs_more_budget() {
    let context = mixed_context();
    let full = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &Material::default(),
    )
    .expect("material");
    let all = [0usize, 1, 2, 3, 4];

    let tight = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(full.total_tokens().unwrap() - 1),
        &Material::new().mandatory(all),
    )
    .expect("material");

    let shortfall = match tight.fit() {
        Fit::NeedsMoreBudget { shortfall, .. } => shortfall,
        other => panic!("expected an explicit needs-more-budget outcome, got {other:?}"),
    };
    assert_eq!(shortfall, 1);
    assert!(!tight.fits());
    assert!(!tight.packet().verified, "an unmet limit is never verified");
    assert_eq!(
        tight.packet().facts.len(),
        context.facts.len(),
        "mandatory material is delivered in full rather than half-shipped or hidden"
    );
    assert_eq!(tight.packet().omissions.len(), 0);
    assert_eq!(tight.packet().total_available, context.facts.len());
    assert_eq!(
        tight.total_tokens().unwrap(),
        full.total_tokens().unwrap(),
        "the reported total is what the request actually needs"
    );
    assert_eq!(
        tight.total_tokens().unwrap(),
        tight.limit().unwrap() + shortfall
    );
    assert_eq!(tight.packet().render(), full.packet().render());
}

#[test]
fn an_atomic_bundle_never_strands_a_claim_of_its_qualification() {
    let context = claim_context();
    let bundles = Material::new().bundle([0, 1, 2]);

    // With room, the claim ships with its support and qualification.
    let roomy = StrictPacket::pack(&context, &envelope(), &Limits::conservative(ROOM), &bundles)
        .expect("material");
    assert!(roomy.fits());
    assert_eq!(
        labels(roomy.packet()),
        vec!["a_claim", "b_support", "c_qualification"]
    );
    assert_eq!(omitted(roomy.packet()), Vec::<&str>::new());

    // One token below that, the pair cannot be kept whole, so the bundle moves
    // as a unit rather than leaving the claim alone in the prompt.
    let limit = roomy.total_tokens().unwrap() - 1;
    let grouped = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(limit),
        &bundles,
    )
    .expect("material");
    assert_eq!(
        labels(grouped.packet()),
        Vec::<&str>::new(),
        "a bundle is never delivered in part: {:?}",
        labels(grouped.packet())
    );
    assert_eq!(
        omitted(grouped.packet()),
        vec!["a_claim", "b_support", "c_qualification"]
    );
    assert_eq!(grouped.packet().total_available, 3);
    for omission in &grouped.packet().omissions {
        assert!(
            omission.reason.contains("group"),
            "a group omission says so: {omission:?}"
        );
        assert!(
            omission.producer == "hypo" || omission.producer == "audit",
            "{omission:?}"
        );
    }

    // Ungrouped under the same limit, the declared priority keeps the claim and
    // drops what backs it: exactly the stranding grouping prevents.
    let ungrouped = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(limit),
        &Material::default(),
    )
    .expect("material");
    assert!(
        labels(ungrouped.packet()).contains(&"a_claim"),
        "{:?}",
        labels(ungrouped.packet())
    );
    assert!(
        !omitted(ungrouped.packet()).is_empty(),
        "an ungrouped pack sheds only part of the set"
    );
    assert_ne!(ungrouped.packet().facts, grouped.packet().facts);
}

/// Grouping is orthogonal to a strict limit: when the disclosure frame itself
/// cannot fit, the outcome is still an explicit needs-more-budget, never a
/// falsely verified empty packet.
#[test]
fn a_frame_that_cannot_fit_is_reported_not_hidden() {
    let context = claim_context();
    let packed = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(10),
        &Material::new().bundle([0, 1, 2]),
    )
    .expect("material");
    assert!(!packed.fits());
    assert!(
        matches!(packed.fit(), Fit::NeedsMoreBudget { .. }),
        "{:?}",
        packed.fit()
    );
    assert!(
        !packed.packet().verified,
        "an unmet limit is never verified"
    );
    assert_eq!(packed.packet().facts.len(), 0);
    assert_eq!(omitted(packed.packet()).len(), context.facts.len());
}

/// Support and qualification travel together: a bundle ships whole or not at
/// all, so budget pressure cannot strand a claim of its support.
#[test]
fn atomic_bundles_ship_whole_when_they_fit() {
    let context = mixed_context();
    let packed = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &Material::new().bundle([0, 1, 2]).mandatory([4]),
    )
    .expect("material");

    assert!(packed.fits());
    assert_eq!(packed.packet().facts.len(), context.facts.len());
    assert_eq!(packed.packet().omissions.len(), 0);
}

/// Host stable prefix, tool overhead and reserved output are part of the limit
/// check, not an afterthought.
#[test]
fn host_prefix_tool_overhead_and_reserved_output_are_inside_the_limit() {
    let context = mixed_context();
    let material = Material::new().mandatory([0, 1, 2, 3, 4]);

    let no_header = StrictPacket::pack(
        &context,
        &PromptEnvelope::default(),
        &Limits::conservative(ROOM),
        &material,
    )
    .expect("material");
    let with_header = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &material,
    )
    .expect("material");
    assert_eq!(no_header.header_tokens().unwrap(), 0);
    assert_eq!(
        with_header.total_tokens().unwrap() - no_header.total_tokens().unwrap(),
        360,
        "the full request grows by the header and reserved output"
    );

    // A limit the fact material alone would satisfy still fails, because the
    // host prefix and reserved output occupy real budget.
    let tight = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(no_header.total_tokens().unwrap()),
        &material,
    )
    .expect("material");
    assert!(
        !tight.fits(),
        "ignoring host overhead and reserved output would wrongly pass"
    );
    assert_eq!(
        tight.fit(),
        Fit::NeedsMoreBudget {
            limit: no_header.total_tokens().unwrap(),
            shortfall: 360
        },
        "the shortfall is the host overhead and reserved output"
    );
}

/// Invalid material is a typed error, never a silent reinterpretation.
#[test]
fn material_indices_are_validated() {
    let context = mixed_context();
    assert!(
        matches!(
            StrictPacket::pack(
                &context,
                &envelope(),
                &Limits::unverified(),
                &Material::new().mandatory([9])
            ),
            Err(PackError::IndexOutOfRange { index: 9, len: 5 })
        ),
        "{:?}",
        StrictPacket::pack(
            &context,
            &envelope(),
            &Limits::unverified(),
            &Material::new().mandatory([9])
        )
    );
    assert!(matches!(
        StrictPacket::pack(
            &context,
            &envelope(),
            &Limits::unverified(),
            &Material::new().bundle([0, 1, 1])
        ),
        Err(PackError::DuplicateIndex { index: 1 })
    ));
}

#[test]
fn an_empty_context_still_reports_a_verified_fit() {
    let packed = StrictPacket::pack(
        &ResolvedContext::default(),
        &PromptEnvelope::default(),
        &Limits::conservative(ROOM),
        &Material::default(),
    )
    .expect("material");
    assert!(packed.fits());
    assert!(packed.packet().facts.is_empty());
    assert!(packed.packet().render().contains("No facts were supplied"));
}

/// No input fact ever disappears: each is included or named in the omissions,
/// on every path.
#[test]
fn every_input_fact_is_included_or_named() {
    let context = mixed_context();
    for limits in [
        Limits::conservative(ROOM),
        Limits::conservative(40),
        Limits::conservative(1),
        Limits::unattested_bound(40),
        Limits::unverified(),
    ] {
        for material in [
            Material::default(),
            Material::new().mandatory([3]),
            Material::new().bundle([0, 1, 2]).mandatory([4]),
            Material::new().evidence([EvidenceLink::new(
                FactRef::Index(4),
                FactRef::Index(3),
                EvidenceRole::Disconfirmation,
            )]),
        ] {
            let packed =
                StrictPacket::pack(&context, &envelope(), &limits, &material).expect("material");
            let named = packed
                .packet()
                .facts
                .len()
                .saturating_add(packed.packet().omissions.len());
            assert_eq!(
                named,
                context.facts.len(),
                "limits {limits:?} material {material:?}"
            );
            assert_eq!(packed.packet().total_available, context.facts.len());
        }
    }
}

/// A legacy packet keeps its v0 wire encoding, so anything keyed on that
/// encoding (cache identity, host comparisons) is unaffected by the new fields.
#[test]
fn a_legacy_packet_serializes_exactly_as_before() {
    let context = mixed_context();
    let packet = ContextPacket::pack(&context, 12);
    let value = serde_json::to_value(&packet).expect("serializable");
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "facts",
            "injected_tokens",
            "instruction",
            "omissions",
            "total_available",
            "truncated"
        ]
    );
    let restored: ContextPacket = serde_json::from_value(value).expect("deserializable");
    assert_eq!(restored, packet);
    assert!(!restored.verified);
    assert_eq!(restored.fit_basis, PackBasis::Heuristic);
}

/// A strict packet says on the wire how it was counted and whether it fits.
#[test]
fn a_strict_packet_records_its_basis_on_the_wire() {
    let context = mixed_context();
    let packed = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &Material::default(),
    )
    .expect("material");
    let value = serde_json::to_value(packed.packet()).expect("serializable");
    assert_eq!(value["fit_basis"]["basis"], "conservative");
    assert_eq!(value["fit_basis"]["bytes_per_token"], 1);
    assert_eq!(value["verified"], true);
    assert_eq!(value["render_tokens"], packed.content_tokens());
    assert_eq!(value["envelope"]["stable_prefix_tokens"], 120);
    let restored: ContextPacket = serde_json::from_value(value).expect("deserializable");
    assert_eq!(restored, *packed.packet());
}

/// A bound verifies a limit only under the caller's attestation. Choosing
/// `Limits::conservative` *is* that attestation; a bound supplied without one is
/// counted for information and leaves the limit unverified, naming the requested
/// limit rather than pretending none was asked for.
#[test]
fn an_unattested_bound_counts_but_never_verifies() {
    let context = mixed_context();
    let whole = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &Material::default(),
    )
    .expect("material");
    let limit = whole.total_tokens().unwrap();

    let unattested = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::unattested_bound(limit),
        &Material::default(),
    )
    .expect("material");

    assert_eq!(
        unattested.fit(),
        Fit::Unverified {
            limit: Some(limit),
            reason: UnverifiedReason::UnattestedBound {
                bytes_per_token: NonZeroU32::MIN,
            },
        },
        "the requested limit is named, and the reason says the bound was unattested"
    );
    assert!(!unattested.fits());
    assert!(!unattested.packet().verified);
    assert_eq!(
        unattested.basis(),
        whole.basis(),
        "the accounting is still the declared bound"
    );
    assert_eq!(unattested.content_tokens(), whole.content_tokens());
    assert_eq!(
        unattested.packet().render(),
        whole.packet().render(),
        "nothing is trimmed to chase a limit that was never in play"
    );
    assert_eq!(unattested.packet().facts.len(), context.facts.len());
    assert_eq!(unattested.limit(), Some(limit));
}

/// A zero multiplier would undercount every text, so it cannot be represented,
/// and a bound arriving over the wire with one is rejected rather than trusted.
#[test]
fn a_bound_cannot_carry_a_zero_multiplier() {
    for encoded in [
        json!({ "basis": "conservative", "bytes_per_token": 0 }),
        json!({ "basis": "conservative", "bytes_per_token": -1 }),
        json!({ "basis": "conservative" }),
    ] {
        assert!(
            serde_json::from_value::<PackBasis>(encoded.clone()).is_err(),
            "{encoded} must not deserialize as a usable bound"
        );
    }
    let valid = json!({ "basis": "conservative", "bytes_per_token": 1 });
    let basis: PackBasis =
        serde_json::from_value(valid).expect("a positive multiplier round-trips");
    assert_eq!(
        basis,
        PackBasis::Conservative {
            bytes_per_token: NonZeroU32::MIN
        }
    );
    // And the bound it describes cannot undercount: every text costs at least
    // one token.
    assert!(ConservativeBound::one_token_per_byte().tokens("") >= 1);
}

/// An envelope whose total cannot be expressed in `u64` is larger than every
/// expressible limit, so it is never Verified and never saturates into one.
#[test]
fn an_unrepresentable_total_never_reads_as_fitting() {
    let context = mixed_context();
    let enormous = PromptEnvelope {
        stable_prefix_tokens: u64::MAX,
        tool_overhead_tokens: u64::MAX,
        reserved_output_tokens: u64::MAX,
    };
    for limit in [u64::MAX, 4_000] {
        let packed = StrictPacket::pack(
            &context,
            &enormous,
            &Limits::conservative(limit),
            &Material::default(),
        )
        .expect("material");
        assert!(
            !packed.fits(),
            "a saturated total must not satisfy limit {limit}"
        );
        assert!(
            matches!(packed.fit(), Fit::NeedsMoreBudget { .. }),
            "limit {limit}: {:?}",
            packed.fit()
        );
        assert_eq!(packed.total_tokens(), None, "the true total exceeds u64");
        assert_eq!(packed.header_tokens(), None);
        // The reported shortfall is a floor on the true gap, not a wrapped value.
        match packed.fit() {
            Fit::NeedsMoreBudget { shortfall, .. } => assert!(shortfall > 0),
            other => panic!("{other:?}"),
        }
    }
    // Even the largest limit is not met by an overflowing request, and an
    // in-range request still verifies normally.
    let sane = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(u64::MAX),
        &Material::default(),
    )
    .expect("material");
    assert!(sane.fits());
}

/// The counted text, its basis and its verdict are one snapshot: a caller cannot
/// edit the material out from under a verdict drawn on it.
#[test]
fn the_verdict_cannot_be_edited_out_of_the_packet() {
    let context = mixed_context();
    let packed = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &Material::default(),
    )
    .expect("material");
    let counted = packed.packet().render();
    assert!(packed.fits());

    // No handle lets the caller mutate through the verdict.
    let view: fn(&StrictPacket) -> &ContextPacket = StrictPacket::packet;
    assert_eq!(view(&packed).render(), counted);

    // Editing a clone of the material changes nothing about the verdict, which
    // stays pinned to the bytes it was drawn on.
    let mut edited = packed.packet().clone();
    edited.facts.pop();
    assert_ne!(edited.render(), counted);
    assert_eq!(
        packed.packet().render(),
        counted,
        "the verdict is untouched"
    );
    assert!(packed.fits());

    // A different limit is a fresh pack with a fresh verdict on its own bytes.
    let repacked = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(40),
        &Material::default(),
    )
    .expect("material");
    assert_ne!(repacked.packet().render(), counted);
    match repacked.fit() {
        Fit::Verified { limit } => {
            assert_eq!(limit, 40);
            assert!(repacked.total_tokens().unwrap() <= 40);
        }
        Fit::NeedsMoreBudget { limit, shortfall } => {
            assert_eq!(limit, 40);
            assert_eq!(repacked.total_tokens().unwrap(), 40 + shortfall);
        }
        other => panic!("an attested limit always yields a verdict: {other:?}"),
    }
}

/// CO-CTX-03: a caller-owned declaration of which evidence belongs with which
/// claim. Nothing here is inferred by Compute Offload; the roles name the
/// caller's own relation, and packing only enforces what was declared.
fn claim_evidence(role: EvidenceRole) -> Vec<EvidenceLink> {
    vec![
        EvidenceLink::new(
            FactRef::Label("a_claim".into()),
            FactRef::Label("b_support".into()),
            role,
        ),
        EvidenceLink::new(
            FactRef::Label("b_support".into()),
            FactRef::Label("c_qualification".into()),
            role,
        ),
    ]
}

/// A declared unit is never delivered in part: at any limit, either every
/// member is selected or none is.
fn assert_whole(unit: &[&str], selected: &[&str]) {
    let chosen: BTreeSet<&str> = selected.iter().copied().collect();
    let members = unit
        .iter()
        .filter(|member| chosen.contains(*member))
        .count();
    assert!(
        members == 0 || members == unit.len(),
        "partial unit {unit:?} selected {chosen:?}"
    );
}

/// A declared support chain is transitive and atomic: the qualification rides
/// with the support even though it was never linked to the claim directly.
#[test]
fn declared_evidence_forms_one_transitive_atomic_group() {
    let context = claim_context();
    let unit = ["a_claim", "b_support", "c_qualification"];
    let material = Material::new().evidence(claim_evidence(EvidenceRole::Support));

    let whole = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &material,
    )
    .expect("declarations resolve");
    assert!(whole.fits());
    assert_eq!(labels(whole.packet()), unit);
    assert_eq!(omitted(whole.packet()), Vec::<&str>::new());

    // At every tighter limit the chain stays intact, and nothing is lost: each
    // fact is either selected or named in the omissions.
    for delta in 0..6 {
        let packed = StrictPacket::pack(
            &context,
            &envelope(),
            &Limits::conservative(whole.total_tokens().unwrap() - delta),
            &material,
        )
        .expect("declarations resolve");
        assert_whole(&unit, &labels(packed.packet()));
        assert_eq!(
            labels(packed.packet()).len() + omitted(packed.packet()).len(),
            unit.len(),
            "delta {delta}: {:?}",
            packed.fit()
        );
        for omission in packed.packet().omissions.iter() {
            assert!(
                omission.reason.contains("declared evidence group"),
                "{omission:?}"
            );
            assert!(omission.reason.contains("support"), "{omission:?}");
        }
    }

    // One token short of the whole request, the unit moves as a unit.
    let grouped = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(whole.total_tokens().unwrap() - 1),
        &material,
    )
    .expect("declarations resolve");
    assert!(grouped.fits(), "{:?}", grouped.fit());
    assert_eq!(labels(grouped.packet()), Vec::<&str>::new());
    assert_eq!(omitted(grouped.packet()), unit);

    // The same limit without the declaration strands the claim: its support and
    // qualification go, the claim stays selected.
    let ungrouped = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(whole.total_tokens().unwrap() - 1),
        &Material::default(),
    )
    .expect("material");
    assert_eq!(labels(ungrouped.packet()), vec!["a_claim"]);
    assert_eq!(
        omitted(ungrouped.packet()),
        vec!["b_support", "c_qualification"]
    );
}

/// A mandatory claim makes its declared evidence mandatory too: when the unit
/// cannot fit, the outcome is an explicit needs-more-budget, not omission.
#[test]
fn a_mandatory_claim_carries_its_declared_evidence_into_needs_more_budget() {
    let context = claim_context();
    let material = Material::new()
        .mandatory([0])
        .evidence(claim_evidence(EvidenceRole::Qualification));

    let whole = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &material,
    )
    .expect("declarations resolve");
    assert!(whole.fits());

    let tight = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(whole.total_tokens().unwrap() - 1),
        &material,
    )
    .expect("declarations resolve");
    assert_eq!(
        tight.fit(),
        Fit::NeedsMoreBudget {
            limit: whole.total_tokens().unwrap() - 1,
            shortfall: 1
        },
        "the whole declared unit is demanded, not thinned"
    );
    assert_eq!(
        labels(tight.packet()),
        vec!["a_claim", "b_support", "c_qualification"]
    );
    assert_eq!(omitted(tight.packet()), Vec::<&str>::new());
    assert_eq!(tight.packet().render(), whole.packet().render());
}

/// Declared contradicting evidence stays with its claim under budget pressure,
/// and an omission says which declared relations it took away.
#[test]
fn declared_disconfirmation_stays_with_the_claim() {
    let context = claim_context();
    let unit = ["a_claim", "c_qualification"];
    let material = Material::new().evidence([EvidenceLink::new(
        FactRef::Label("a_claim".into()),
        FactRef::Label("c_qualification".into()),
        EvidenceRole::Disconfirmation,
    )]);

    let whole = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(ROOM),
        &material,
    )
    .expect("declarations resolve");
    assert!(whole.fits());
    assert_eq!(
        labels(whole.packet()),
        vec!["a_claim", "b_support", "c_qualification"]
    );

    // At every tighter limit the claim never stands without the evidence that
    // contradicts it, while the unlinked support comes and goes on its own.
    for delta in 0..8 {
        let packed = StrictPacket::pack(
            &context,
            &envelope(),
            &Limits::conservative(whole.total_tokens().unwrap() - delta),
            &material,
        )
        .expect("declarations resolve");
        assert_whole(&unit, &labels(packed.packet()));
        assert_eq!(
            labels(packed.packet()).len() + omitted(packed.packet()).len(),
            3,
            "delta {delta}: {:?}",
            packed.fit()
        );
    }

    // A limit that forces the unit to move discloses what was withheld: the two
    // linked facts name their declared relation, the unlinked one does not.
    let squeezed = StrictPacket::pack(&context, &envelope(), &Limits::conservative(1), &material)
        .expect("declarations resolve");
    assert!(!squeezed.fits());
    assert!(
        matches!(squeezed.fit(), Fit::NeedsMoreBudget { .. }),
        "{:?}",
        squeezed.fit()
    );
    assert_eq!(labels(squeezed.packet()), Vec::<&str>::new());
    assert_eq!(
        omitted(squeezed.packet()),
        vec!["a_claim", "b_support", "c_qualification"]
    );
    let reasons: BTreeMap<&str, &str> = squeezed
        .packet()
        .omissions
        .iter()
        .map(|omission| (omission.label.as_str(), omission.reason.as_str()))
        .collect();
    for label in unit {
        let reason = reasons[label];
        assert!(
            reason.contains("declared evidence group"),
            "{label}: {reason}"
        );
        assert!(
            reason.contains("disconfirmation"),
            "the withheld contradicting evidence is disclosed: {label}: {reason}"
        );
    }
    assert_eq!(
        reasons["b_support"], "did not fit the token budget",
        "an unlinked fact carries no declared relation"
    );
}

/// Declarations that do not resolve to exactly one resolved fact are refused
/// before anything is packed, rather than dropped or guessed.
#[test]
fn unresolved_declarations_are_refused() {
    let claims = claim_context();
    let mixed = mixed_context();
    let links = |claim: FactRef, evidence: FactRef, role: EvidenceRole| {
        Material::new().evidence([EvidenceLink::new(claim, evidence, role)])
    };
    let pack = |context: &ResolvedContext, material: &Material| {
        StrictPacket::pack(context, &envelope(), &Limits::conservative(ROOM), material)
    };

    // A label no fact carries, whether as claim or as evidence.
    assert_eq!(
        pack(
            &claims,
            &links(
                FactRef::Label("a_claim".into()),
                FactRef::Label("absent".into()),
                EvidenceRole::Support
            )
        )
        .err(),
        Some(PackError::DanglingReference {
            label: "absent".to_string()
        })
    );
    assert_eq!(
        pack(
            &claims,
            &links(
                FactRef::Label("absent".into()),
                FactRef::Label("a_claim".into()),
                EvidenceRole::Support
            )
        )
        .err(),
        Some(PackError::DanglingReference {
            label: "absent".to_string()
        })
    );

    // A label more than one fact carries is ambiguous, not a first match.
    assert_eq!(
        pack(
            &mixed,
            &links(
                FactRef::Label("draft".into()),
                FactRef::Label("closure".into()),
                EvidenceRole::Support
            )
        )
        .err(),
        Some(PackError::AmbiguousReference {
            label: "closure".to_string(),
            matches: 3
        })
    );

    // An index outside the resolved context, and a self-relation.
    assert_eq!(
        pack(
            &claims,
            &links(FactRef::Index(0), FactRef::Index(9), EvidenceRole::Support)
        )
        .err(),
        Some(PackError::IndexOutOfRange { index: 9, len: 3 })
    );
    assert_eq!(
        pack(
            &claims,
            &links(
                FactRef::Label("a_claim".into()),
                FactRef::Index(0),
                EvidenceRole::Support
            )
        )
        .err(),
        Some(PackError::DuplicateIndex { index: 0 })
    );

    // Unique labels resolve, so a well-formed declaration packs.
    assert!(pack(
        &claims,
        &links(
            FactRef::Label("a_claim".into()),
            FactRef::Label("b_support".into()),
            EvidenceRole::Support
        )
    )
    .expect("resolves")
    .fits());
}

/// Bundles and evidence declarations are one rule: every declaration composes
/// into a single equivalence relation, so overlapping groups merge instead of
/// being refused as a contradiction.
#[test]
fn declarations_compose_into_one_equivalence_relation() {
    let context = claim_context();
    let merged = Material::new().bundle([0, 1]).bundle([1, 2]);
    let whole = StrictPacket::pack(&context, &envelope(), &Limits::conservative(ROOM), &merged)
        .expect("material");
    assert!(whole.fits());

    let squeezed = StrictPacket::pack(
        &context,
        &envelope(),
        &Limits::conservative(whole.total_tokens().unwrap() - 1),
        &merged,
    )
    .expect("material");
    assert_eq!(
        omitted(squeezed.packet()),
        vec!["a_claim", "b_support", "c_qualification"],
        "the overlapping declarations formed one unit"
    );

    // A fact repeated inside a single declaration is still malformed.
    assert!(matches!(
        StrictPacket::pack(
            &context,
            &envelope(),
            &Limits::conservative(ROOM),
            &Material::new().bundle([0, 1, 1])
        ),
        Err(PackError::DuplicateIndex { index: 1 })
    ));
}

/// CO-CTX-02 follow-up: opt-in strict admission of a synthesis prompt before
/// any budget hold or external dispatch. The policy is data that rides the
/// plan and its checkpoint; the tokenizer itself is a runtime service the host
/// re-injects, so nothing serializes a closure.
fn counters() -> TokenCounters {
    TokenCounters::new().insert("fixture-whitespace-tokenizer", word_counter())
}

fn word_counter() -> TokenCounter {
    Arc::new(|text: &str| text.split_whitespace().count() as u64)
}

/// The prompt a synthesis step actually hands the host, so admission counts the
/// dispatched bytes rather than a per-line approximation of them.
fn dispatched_prompt(context: &ResolvedContext) -> String {
    ContextPacket::pack(context, ROOM).render()
}

#[test]
fn a_legacy_policy_hands_the_prompt_over_unchecked() {
    let prompt = dispatched_prompt(&mixed_context());
    assert_eq!(
        PromptPolicy::default().admit(&counters(), &prompt),
        Admission::Unchecked
    );
    // The default stays the legacy wire: no policy key is emitted for a run
    // that never opts in, so request_state bytes and their digest are untouched.
    assert_eq!(
        serde_json::to_value(PromptPolicy::default()).expect("serializable"),
        json!({ "policy": "legacy" })
    );
    assert_eq!(
        serde_json::from_value::<PromptPolicy>(json!({"policy": "legacy"}))
            .expect("deserializable"),
        PromptPolicy::default()
    );
    // A checkpoint written before this change carries no key at all.
    let v0_config = json!({
        "graph_version": 3,
        "cost_weights": compute_offload::CostWeights::default(),
        "fusion_follow_on_cost_ratio": 0.35,
        "observed_costs": null
    });
    let restored: PlannerConfig =
        serde_json::from_value(v0_config).expect("a v0 config still decodes");
    assert_eq!(restored.prompt_policy, PromptPolicy::Legacy);
    assert_eq!(restored.graph_version, 3);
    assert!(PromptPolicy::default().is_legacy());

    let strict = PromptPolicy::strict(4_000, StrictBasis::exact("fixture-whitespace-tokenizer"));
    assert!(!strict.is_legacy());
    let encoded = serde_json::to_value(&strict).expect("serializable");
    assert_eq!(encoded["policy"], "strict");
    assert_eq!(encoded["limit"], 4_000);
    assert_eq!(encoded["basis"]["basis"], "exact");
    assert_eq!(
        encoded["basis"]["tokenizer"],
        "fixture-whitespace-tokenizer"
    );
    assert_eq!(
        serde_json::from_value::<PromptPolicy>(encoded).expect("deserializable"),
        strict,
        "a checkpoint round-trips the policy without any tokenizer closure"
    );
}

/// An exact admission counts the prompt that will be dispatched, and the host
/// framing is inside the check.
#[test]
fn strict_exact_admission_counts_the_dispatched_prompt() {
    let prompt = dispatched_prompt(&mixed_context());
    let measured = counters()
        .resolve("fixture-whitespace-tokenizer")
        .expect("injected")(&prompt);
    let envelope = envelope();

    let admitted = PromptPolicy::strict(
        measured + envelope.framing().expect("framing"),
        StrictBasis::exact("fixture-whitespace-tokenizer"),
    )
    .with_envelope(envelope)
    .admit(&counters(), &prompt);
    assert_eq!(
        admitted,
        Admission::Fitted {
            tokens: measured,
            limit: measured + envelope.framing().expect("framing"),
            basis: PackBasis::Exact {
                tokenizer: "fixture-whitespace-tokenizer".to_string(),
            },
        },
        "the figure is the counter applied to these exact bytes"
    );

    // A limit the prompt alone would satisfy still refuses: stable prefix,
    // tool overhead and reserved output are already spent.
    let tight = PromptPolicy::strict(measured, StrictBasis::exact("fixture-whitespace-tokenizer"))
        .with_envelope(envelope)
        .admit(&counters(), &prompt);
    assert_eq!(
        tight,
        Admission::Refused(AdmissionRefusal::NeedsMoreBudget {
            limit: measured,
            shortfall: envelope.framing().expect("framing"),
        }),
        "ignoring the host framing would wrongly admit"
    );
}

/// A restart that does not re-inject the tokenizer gets a refusal, never a
/// guess: no basis means no admission, and the missing counter is named.
#[test]
fn a_restart_without_the_counter_refuses_rather_than_guessing() {
    let prompt = dispatched_prompt(&mixed_context());
    let policy = PromptPolicy::strict(
        1_000_000,
        StrictBasis::exact("fixture-whitespace-tokenizer"),
    );

    assert_eq!(
        policy.admit(&TokenCounters::new(), &prompt),
        Admission::Refused(AdmissionRefusal::MissingCounter {
            tokenizer: "fixture-whitespace-tokenizer".to_string(),
        }),
        "an ample limit is still refused when nothing can count it"
    );
    // A different tokenizer id is a different tokenizer, not a substitute.
    let other = TokenCounters::new().insert("another-model", word_counter());
    assert_eq!(
        policy.admit(&other, &prompt),
        Admission::Refused(AdmissionRefusal::MissingCounter {
            tokenizer: "fixture-whitespace-tokenizer".to_string(),
        })
    );
    // Re-injecting it is all the restart needs; no policy change is required.
    assert!(matches!(
        policy.admit(&counters(), &prompt),
        Admission::Fitted { .. }
    ));
}

/// A bound nobody attested cannot carry a strict limit, exactly as in CTX-02.
#[test]
fn an_unattested_bound_refuses_a_strict_limit() {
    let prompt = dispatched_prompt(&mixed_context());
    let unattested = PromptPolicy::strict(1_000_000, StrictBasis::bound(NonZeroU32::MIN, false))
        .admit(&counters(), &prompt);
    assert_eq!(
        unattested,
        Admission::Refused(AdmissionRefusal::UnattestedBound {
            bytes_per_token: NonZeroU32::MIN,
        }),
        "a bound is not a basis until its condition is attested"
    );

    let attested = PromptPolicy::strict(1_000_000, StrictBasis::bound(NonZeroU32::MIN, true))
        .admit(&counters(), &prompt);
    match attested {
        Admission::Fitted {
            tokens,
            basis: PackBasis::Conservative { bytes_per_token },
            ..
        } => {
            assert_eq!(bytes_per_token, NonZeroU32::MIN);
            assert_eq!(
                tokens,
                byte_bound(&prompt),
                "the bound is over these exact bytes"
            );
        }
        other => panic!("an attested bound admits: {other:?}"),
    }
    // A bound never needs a counter, so it survives a restart unchanged.
    assert_eq!(
        PromptPolicy::strict(1_000_000, StrictBasis::bound(NonZeroU32::MIN, true))
            .admit(&TokenCounters::new(), &prompt),
        attested
    );
}

/// An envelope that cannot be summed in `u64` is larger than every limit, so it
/// refuses instead of saturating into an admission.
#[test]
fn an_unrepresentable_total_never_admits() {
    let prompt = dispatched_prompt(&mixed_context());
    let enormous = PromptEnvelope {
        stable_prefix_tokens: u64::MAX,
        tool_overhead_tokens: u64::MAX,
        reserved_output_tokens: u64::MAX,
    };
    let policy = PromptPolicy::strict(u64::MAX, StrictBasis::bound(NonZeroU32::MIN, true))
        .with_envelope(enormous);
    match policy.admit(&counters(), &prompt) {
        Admission::Refused(AdmissionRefusal::NeedsMoreBudget { limit, shortfall }) => {
            assert_eq!(limit, u64::MAX);
            assert!(shortfall >= 1, "shortfall {shortfall}");
        }
        other => panic!("an overflowing request must refuse, got {other:?}"),
    }
}

/// Admission is decided on the final bytes, so a caller cannot admit one thing
/// and dispatch another: the same string always yields the same verdict.
#[test]
fn admission_is_a_function_of_the_dispatched_bytes_alone() {
    let context = mixed_context();
    let prompt = dispatched_prompt(&context);
    let policy = PromptPolicy::strict(64, StrictBasis::exact("fixture-whitespace-tokenizer"));
    let first = policy.admit(&counters(), &prompt);
    for _ in 0..3 {
        assert_eq!(policy.admit(&counters(), &prompt), first);
    }
    // A shorter prompt under the same policy and limit is a separate verdict.
    let shorter = "fewer words here";
    assert_eq!(
        policy.admit(&counters(), shorter),
        Admission::Fitted {
            tokens: 3,
            limit: 64,
            basis: PackBasis::Exact {
                tokenizer: "fixture-whitespace-tokenizer".to_string(),
            },
        }
    );
    assert!(matches!(
        first,
        Admission::Refused(..) | Admission::Fitted { .. }
    ));
}

/// CO-CTX-02 runtime admission: a strict policy checked the prompt actually
/// handed to the host, and a refusal stopped dispatch before any budget hold.
fn recording_registry() -> (ExecutorRegistry, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(RecordingSynthesis {
        prompts: Arc::clone(&seen),
    }));
    (registry, seen)
}

/// A registry with exact CPU arms and no model executor, so synthesis work is
/// pended to the host rather than run in process.
fn host_registry() -> ExecutorRegistry {
    ExecutorRegistry::with_default_cpu_arms()
}

struct RecordingSynthesis {
    prompts: Arc<Mutex<Vec<String>>>,
}

impl OperationExecutor for RecordingSynthesis {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::NeuralSynthesis
    }
    fn execute(&self, op: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        self.prompts.lock().unwrap().push(match &op.input_key {
            Value::String(text) => text.clone(),
            value => value.to_string(),
        });
        ExecutionReceipt::finalize_with_model(
            op,
            ExecutorKind::CheapModel,
            Some("fixture-model".into()),
            CostEstimate {
                quality: 0.9,
                ..CostEstimate::default()
            },
            json!({"received": op.input_key}),
        )
    }
}

/// One exact producer feeding one synthesis step, so the synthesis prompt is a
/// packet render rather than a literal input.
fn synthesis_operations() -> Vec<Operation> {
    vec![
        Operation {
            input_key: json!({"edges": [["a", "b"], ["b", "c"]]}),
            ..Operation::new("reach", OperationKind::DatalogDerivation)
        },
        Operation {
            dependencies: vec!["reach".to_string()],
            input_key: json!({
                "instruction": "Name the transitive pairs.",
                "pairs": {"$from": "reach", "path": "/closure"},
            }),
            ..Operation::new("note", OperationKind::NeuralSynthesis)
        },
    ]
}

fn strict(limit: u64, basis: StrictBasis) -> PlannerConfig {
    PlannerConfig {
        prompt_policy: PromptPolicy::strict(limit, basis).with_envelope(envelope()),
        ..PlannerConfig::default()
    }
}

fn prompt_of(receipt: &ExecutionReceipt) -> Option<String> {
    if receipt.operation_id != "note" {
        return None;
    }
    receipt.output["received"].as_str().map(str::to_string)
}

#[test]
fn a_legacy_run_is_untouched_and_its_wire_omits_the_policy() {
    // The default policy serializes to nothing, so PlannerConfig keeps its v0
    // encoding and a pre-change checkpoint still decodes.
    let default_config = serde_json::to_value(PlannerConfig::default()).expect("serializable");
    assert!(
        default_config.get("prompt_policy").is_none(),
        "a run that never opted in adds no wire key: {default_config}"
    );
    let legacy_keys: BTreeSet<&str> = default_config
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        legacy_keys,
        BTreeSet::from([
            "cost_weights",
            "fusion_follow_on_cost_ratio",
            "graph_version",
            "observed_costs"
        ]),
        "the v0 config keys are exactly the ones a pre-change reader knows"
    );

    let (registry, seen) = recording_registry();
    let run = execute_operations_with_registry(
        synthesis_operations(),
        None,
        PlannerConfig::default(),
        &registry,
    );
    assert_eq!(seen.lock().unwrap().len(), 1, "the host was called");
    let prompt = seen.lock().unwrap()[0].clone();
    assert!(prompt.contains("[exact_computation]"), "{prompt}");
    assert!(prompt.contains("Name the transitive pairs."), "{prompt}");
    // Legacy dispatches the annotated render unchecked, as before.
    let receipt = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "note")
        .expect("synthesis receipt");
    assert_eq!(prompt_of(receipt).as_deref(), Some(prompt.as_str()));
    assert!(receipt.output.get("prompt_refused").is_none());
    assert!(receipt.degraded.is_none());
}

/// Run the plan through the strict-sync seam: the counters ride the planner,
/// which is the only public entry point that can carry them.
fn run_with_counters(
    operations: Vec<Operation>,
    config: PlannerConfig,
    registry: &ExecutorRegistry,
) -> compute_offload::executors::ExecutionRun {
    let planner = OperationPlanner::new(config).with_counters(counters());
    execute_operations_with_planner(operations, None, &planner, registry)
}

/// The bytes admission counted are the bytes the host received.
#[test]
fn strict_admission_hands_over_the_counted_prompt() {
    let (registry, seen) = recording_registry();
    let policy = PromptPolicy::strict(100_000, StrictBasis::exact("fixture-whitespace-tokenizer"))
        .with_envelope(envelope());
    let run = run_with_counters(
        synthesis_operations(),
        PlannerConfig {
            prompt_policy: policy.clone(),
            ..PlannerConfig::default()
        },
        &registry,
    );
    let prompt = seen.lock().unwrap().pop().expect("the host ran");
    match policy.admit(&counters(), &prompt) {
        Admission::Fitted {
            tokens,
            limit,
            basis,
        } => {
            assert_eq!(
                basis,
                PackBasis::Exact {
                    tokenizer: "fixture-whitespace-tokenizer".to_string()
                }
            );
            assert_eq!(limit, 100_000);
            assert_eq!(
                tokens,
                prompt.split_whitespace().count() as u64,
                "the counted figure is over these exact dispatched bytes"
            );
            assert!(tokens + envelope().framing().expect("framing") <= limit);
        }
        other => panic!("a generous strict limit should admit: {other:?}"),
    }
    let receipt = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "note")
        .expect("synthesis receipt");
    assert_eq!(prompt_of(receipt).as_deref(), Some(prompt.as_str()));
    assert!(run
        .receipts
        .iter()
        .all(|receipt| receipt.output.get("prompt_refused").is_none()));
}

/// An exact policy reached through an entry point that cannot carry counters is
/// refused rather than dispatched: the host is never handed an unchecked prompt
/// just because the seam lacked the tokenizer.
#[test]
fn a_counter_less_entry_point_refuses_an_exact_policy() {
    let (registry, seen) = recording_registry();
    let run = execute_operations_with_registry(
        synthesis_operations(),
        None,
        strict(100_000, StrictBasis::exact("fixture-whitespace-tokenizer")),
        &registry,
    );
    assert!(seen.lock().unwrap().is_empty(), "no counters, no dispatch");
    let receipt = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "note")
        .expect("a refusal receipt");
    assert_eq!(
        receipt.output["prompt_refused"]["reason"],
        "missing_counter"
    );
}

/// No room under the limit: the refusal is recorded, the host is never called,
/// and nothing holds budget.
#[test]
fn strict_refusal_stops_before_the_host_call_and_the_budget_hold() {
    let (registry, seen) = recording_registry();
    let config = PlannerConfig {
        budget: Some(compute_offload::budget::BudgetLimits {
            max_calls: Some(4),
            ..Default::default()
        }),
        ..strict(1, StrictBasis::exact("fixture-whitespace-tokenizer"))
    };
    let mut operations = synthesis_operations();
    operations.push(Operation {
        input_key: json!({"rows": {"$from": "note", "path": ""}}),
        ..Operation::new("consumer", OperationKind::PredicateFilter)
    });
    let run = run_with_counters(operations, config, &registry);
    assert!(seen.lock().unwrap().is_empty(), "the host was never called");
    let receipt = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "note")
        .expect("a refusal receipt");
    assert_eq!(
        receipt.output["prompt_refused"]["reason"],
        "needs_more_budget"
    );
    assert_eq!(receipt.output["prompt_refused"]["limit"], 1);
    assert!(
        receipt.output["prompt_refused"]["shortfall"]
            .as_u64()
            .unwrap()
            >= 1,
        "{}",
        receipt.output
    );
    assert_eq!(receipt.cost, CostEstimate::default(), "nothing was spent");
    assert_eq!(receipt.evidence, vec![EvidenceClass::Unresolved]);
    let consumer = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "consumer")
        .expect("a blocked consumer receipt");
    assert_eq!(
        consumer.error,
        Some(compute_offload::binding::BindingError::ProducerFailed {
            operation_id: "note".into(),
        })
    );
    let budget = run.budget.expect("a budget snapshot");
    assert!(
        budget
            .reservations
            .iter()
            .all(|entry| entry.reservation.operation_id != "note"),
        "refused before the hold: {:?}",
        budget.reservations
    );
    assert_eq!(
        compute_offload::budget::BudgetLedger::restore(budget)
            .expect("restorable")
            .totals()
            .in_flight,
        0,
        "no reservation is in flight for the refused synthesis"
    );
}

/// A policy naming a counter this process was never given refuses at runtime,
/// rather than borrowing a bound or shipping the prompt unchecked.
#[test]
fn a_policy_naming_an_uninjected_counter_refuses() {
    let (registry, seen) = recording_registry();
    let run = run_with_counters(
        synthesis_operations(),
        strict(100_000, StrictBasis::exact("never-injected-tokenizer")),
        &registry,
    );
    assert!(seen.lock().unwrap().is_empty(), "no basis, no dispatch");
    let receipt = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "note")
        .expect("a refusal receipt");
    assert_eq!(
        receipt.output["prompt_refused"]["reason"],
        "missing_counter"
    );
    assert_eq!(
        receipt.output["prompt_refused"]["tokenizer"],
        "never-injected-tokenizer"
    );
}

/// An unattested bound cannot carry a strict limit at runtime either.
#[test]
fn an_unattested_bound_refuses_at_runtime() {
    let (registry, seen) = recording_registry();
    let run = run_with_counters(
        synthesis_operations(),
        strict(100_000, StrictBasis::bound(NonZeroU32::MIN, false)),
        &registry,
    );
    assert!(seen.lock().unwrap().is_empty());
    let receipt = run
        .receipts
        .iter()
        .find(|receipt| receipt.operation_id == "note")
        .expect("a refusal receipt");
    assert_eq!(
        receipt.output["prompt_refused"]["reason"],
        "unattested_bound"
    );
}

/// A durable restart: the policy rides the checkpoint as data, the counter does
/// not. Re-injecting it admits the same bytes; omitting it refuses the next
/// frontier rather than guessing a count.
#[test]
fn a_restart_reinjects_the_counter_and_admits_the_same_bytes() {
    let policy = PromptPolicy::strict(100_000, StrictBasis::exact("fixture-whitespace-tokenizer"))
        .with_envelope(envelope());
    let config = PlannerConfig {
        prompt_policy: policy.clone(),
        ..PlannerConfig::default()
    };
    let injected = OperationPlanner::new(config.clone()).with_counters(counters());
    let outcome = execute_until_synthesis_with(
        chained_synthesis(),
        None,
        config.clone(),
        &host_registry(),
        &injected,
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("expected the first synthesis frontier, got {outcome:?}")
    };
    assert_eq!(pending.requests[0].operation_id, "note");
    let first = pending.requests[0].prompt.clone();
    assert!(first.contains("[exact_computation]"), "{first}");
    assert_eq!(
        policy.admit(&counters(), &first),
        Admission::Fitted {
            tokens: first.split_whitespace().count() as u64,
            limit: 100_000,
            basis: PackBasis::Exact {
                tokenizer: "fixture-whitespace-tokenizer".to_string()
            },
        },
        "the pended prompt is the admitted prompt"
    );

    // The checkpoint carries the policy as data: a tokenizer id and a limit,
    // with no counter to serialize.
    let state: Value = serde_json::from_str(&pending.request_state).expect("valid json");
    assert_eq!(
        state["state"]["config"]["prompt_policy"],
        json!({
            "policy": "strict",
            "limit": 100_000,
            "basis": {"basis": "exact", "tokenizer": "fixture-whitespace-tokenizer"},
            "envelope": {
                "stable_prefix_tokens": 120,
                "tool_overhead_tokens": 40,
                "reserved_output_tokens": 200
            }
        }),
        "{}",
        state["state"]["config"]
    );

    let reply = SynthesisResult {
        operation_id: "note".to_string(),
        output: json!({"answer": "a,b and b,c"}),
        cost: CostEstimate::default(),
        raw_confidence: Some(0.95),
        observed_success: Some(true),
        model_id: Some("fixture-model".into()),
    };

    // Resume without re-injecting the counter: the next frontier is refused,
    // never dispatched and never counted with a substitute.
    let bare = OperationPlanner::new(PlannerConfig::default());
    let resumed = resume_plan_with(
        &pending.request_state,
        vec![reply.clone()],
        &host_registry(),
        &bare,
    );
    let ExecutionOutcome::Blocked(failure) = resumed.expect("resume accepted") else {
        panic!("a restart without the counter must refuse, not dispatch")
    };
    assert_eq!(
        failure.error,
        ExecutionError::PromptRefused {
            operation_id: "restate".to_string(),
            refusal: AdmissionRefusal::MissingCounter {
                tokenizer: "fixture-whitespace-tokenizer".to_string()
            },
        }
    );
    assert!(failure
        .run
        .receipts
        .iter()
        .any(|receipt| receipt.operation_id == "restate"));
    assert!(!failure.run.resolved_inputs.contains_key("restate"));

    // Resume with the counter re-injected: the second frontier pends, and its
    // prompt is exactly what the policy counts.
    let resumed = resume_plan_with(
        &pending.request_state,
        vec![reply],
        &host_registry(),
        &injected,
    );
    let ExecutionOutcome::PendingSynthesis(second) = resumed.expect("resume accepted") else {
        panic!("re-injecting the counter should admit the next frontier")
    };
    assert_eq!(second.requests[0].operation_id, "restate");
    let prompt = second.requests[0].prompt.clone();
    assert!(prompt.contains("a,b and b,c"), "{prompt}");
    assert_eq!(
        policy.admit(&counters(), &prompt),
        Admission::Fitted {
            tokens: prompt.split_whitespace().count() as u64,
            limit: 100_000,
            basis: PackBasis::Exact {
                tokenizer: "fixture-whitespace-tokenizer".to_string()
            },
        }
    );
}

/// A synthesis chain whose second step reads the first step's reply, so a
/// restart has a further frontier to admit or refuse.
fn chained_synthesis() -> Vec<Operation> {
    let mut operations = synthesis_operations();
    operations.push(Operation {
        dependencies: vec!["note".to_string()],
        input_key: json!({
            "instruction": "Restate the pairs in one line.",
            "answer": {"$from": "note", "path": "/answer"},
        }),
        ..Operation::new("restate", OperationKind::NeuralSynthesis)
    });
    operations
}

/// Refusing a later request in a frontier releases the reservations its
/// siblings already took, exactly as a budget refusal does.
#[test]
fn a_refused_pend_releases_sibling_reservations() {
    // A literal synthesis input reaches the host as its canonical JSON text, so
    // the bound over that text is the admission figure.
    let short_prompt = json!({"prompt": "one"}).to_string();
    let limit = byte_bound(&short_prompt);
    let config = PlannerConfig {
        budget: Some(compute_offload::budget::BudgetLimits {
            max_calls: Some(4),
            ..Default::default()
        }),
        prompt_policy: PromptPolicy::strict(limit, StrictBasis::bound(NonZeroU32::MIN, true)),
        ..PlannerConfig::default()
    };
    let outcome = execute_until_synthesis_with(
        vec![
            synthesis_of("short", "one"),
            synthesis_of("long", &"x".repeat(400)),
        ],
        None,
        config,
        &host_registry(),
        &OperationPlanner::new(PlannerConfig::default()),
    );
    let ExecutionOutcome::Blocked(failure) = outcome else {
        panic!("expected a typed refusal block, got {outcome:?}")
    };
    match &failure.error {
        ExecutionError::PromptRefused {
            operation_id,
            refusal:
                AdmissionRefusal::NeedsMoreBudget {
                    limit: declared,
                    shortfall,
                },
        } => {
            assert_eq!(operation_id, "long", "the request that could not fit");
            assert_eq!(*declared, limit);
            assert!(*shortfall >= 1);
        }
        other => panic!("unexpected failure: {other:?}"),
    }
    let budget =
        compute_offload::budget::BudgetLedger::restore(failure.run.budget.expect("snapshot"))
            .expect("restorable");
    let totals = budget.totals();
    assert_eq!(totals.in_flight, 0, "the sibling hold was released");
    assert_eq!(
        totals.unresolved_in_flight, 0,
        "no requests were dispatched"
    );
    assert_eq!(totals.cancelled_exposure_prompt_tokens, 0.0);
    assert_eq!(totals.reserved_prompt_tokens, 0.0);
}

fn synthesis_of(id: &str, prompt: &str) -> Operation {
    Operation {
        input_key: json!({"prompt": prompt}),
        ..Operation::new(id, OperationKind::NeuralSynthesis)
    }
}

proptest! {
    /// The conservative bound is sound and super-additive, so summing bounds
    /// part by part never exceeds the bound of the joined text.
    #[test]
    fn a_bound_never_undercounts_and_never_breaks_under_summing(
        ref a in ".*",
        ref b in ".*",
    ) {
        let joined = format!("{a}\n{b}");
        prop_assert!(
            byte_bound(a) + byte_bound(b) <= byte_bound(&joined),
            "{} + {} vs {}", byte_bound(a), byte_bound(b), byte_bound(&joined)
        );
        // `str::len` is the UTF-8 byte length, which is what the bound counts.
        prop_assert!(byte_bound(a) >= a.len() as u64);
        prop_assert!(byte_bound(a) >= 1);
        let sound = ConservativeBound::one_token_per_byte();
        prop_assert_eq!(sound.tokens(&joined), byte_bound(&joined));
        prop_assert!(sound.tokens(&joined) >= 1);
    }
}
