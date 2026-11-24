//! CO-CTX-04 (slice): an opt-in host ranking policy over the material a strict
//! pack already protects.
//!
//! The policy decides one thing: which *optional* unit a tight limit gives up
//! first, using only the host's declared relevance and source/coverage
//! preferences. It is subordinate to [`Material`] as it stands today — units are
//! the connected components of the declared mandatory/bundle/evidence
//! declarations, so a score can never separate a claim from its support or its
//! disconfirmation; mandatory units outrank every total; and the limit verdict,
//! token basis and omission handles are untouched. Rendered order stays declared
//! order, because this slice claims nothing about placement.
//!
//! Every comparison is against the current order-only truncation on one bounded
//! fixture, and each direction — where the richer policy helps and where it
//! costs — is asserted as a fact about these declarations at these limits, not
//! as a workload-quality result.

use std::collections::BTreeMap;

use compute_offload::context::ranking::{Components, PerMille, Policy, Unit, UnitScore, Weights};
use compute_offload::context::{
    ContextFact, EvidenceLink, EvidenceRole, FactOrigin, FactRef, Fit, Limits, Material,
    PromptEnvelope, ResolvedContext, StrictPacket,
};
use compute_offload::contracts::{CoverageScope, EvidenceClass};
use serde_json::json;

const ROOM: u64 = 1_000_000;

/// Declared order of the fixture, which is also its render order.
const ALL: [&str; 5] = ["a_claim", "b_pair_1", "b_pair_2", "c_scope", "d_dispute"];

/// The claim/support/disqualification unit of the evidence fixture.
const UNIT: [&str; 3] = ["a_claim", "b_pair_1", "d_dispute"];

fn pm(value: u16) -> PerMille {
    PerMille::new(value).expect("within the per-mille range")
}

fn fact(
    label: &str,
    producer: &str,
    evidence: EvidenceClass,
    quality: Option<f64>,
    coverage: Option<CoverageScope>,
    value: &str,
) -> ContextFact {
    ContextFact {
        label: label.to_string(),
        value: json!(value),
        origin: FactOrigin::Bound {
            producer: producer.to_string(),
            path: "/note".to_string(),
        },
        evidence,
        quality,
        coverage,
        line: format!("{label}: {value}"),
    }
}

/// Five facts whose declared order has nothing to do with what the host wants
/// kept, spanning three evidence classes, three producers and four coverage
/// scopes. `b_pair_*` are the exact, fully-covered material; `c_scope` and
/// `d_dispute` are the ones the host declares relevant.
fn fixture() -> ResolvedContext {
    ResolvedContext {
        instruction: Some("Explain the outage.".to_string()),
        facts: vec![
            fact(
                "a_claim",
                "draft",
                EvidenceClass::ModelHypothesis,
                Some(0.95),
                None,
                "the outage followed the 03:12 rollover",
            ),
            fact(
                "b_pair_1",
                "reach",
                EvidenceClass::ExactComputation,
                None,
                Some(CoverageScope::Full),
                "rollover -> incident",
            ),
            fact(
                "b_pair_2",
                "reach",
                EvidenceClass::ExactComputation,
                None,
                Some(CoverageScope::Full),
                "restart -> recovered",
            ),
            fact(
                "c_scope",
                "audit",
                EvidenceClass::SolverResult,
                Some(0.95),
                Some(CoverageScope::CandidateSubset),
                "checked 40 of 61 revisions",
            ),
            fact(
                "d_dispute",
                "judge",
                EvidenceClass::SemanticJudgment,
                Some(0.95),
                Some(CoverageScope::Unknown),
                "one source blames the cache flush",
            ),
        ],
    }
}

fn envelope() -> PromptEnvelope {
    PromptEnvelope {
        stable_prefix_tokens: 120,
        tool_overhead_tokens: 40,
        reserved_output_tokens: 200,
    }
}

fn weights() -> Weights {
    Weights {
        relevance: pm(1000),
        source: pm(300),
        coverage: pm(200),
        contradiction: pm(400),
    }
}

/// The host's declared preferences, as one reusable policy value.
fn policy() -> Policy {
    Policy::new()
        .weights(weights())
        .relevance(FactRef::Label("c_scope".into()), pm(900))
        .relevance(FactRef::Label("d_dispute".into()), pm(800))
        .prefer_source("audit", pm(1000))
        .prefer_source("judge", pm(400))
        .value_coverage(CoverageScope::Full, pm(1000))
        .value_coverage(CoverageScope::CandidateSubset, pm(600))
        .value_coverage(CoverageScope::Sampled, pm(300))
        .value_coverage(CoverageScope::Unknown, pm(100))
}

fn pack(context: &ResolvedContext, material: &Material, limit: u64) -> StrictPacket {
    StrictPacket::pack(context, &envelope(), &Limits::conservative(limit), material)
        .expect("material resolves")
}

fn kept(packet: &StrictPacket) -> Vec<String> {
    packet
        .packet()
        .facts
        .iter()
        .map(|fact| fact.label.clone())
        .collect()
}

fn given_up(packet: &StrictPacket) -> Vec<String> {
    packet
        .packet()
        .omissions
        .iter()
        .map(|omission| omission.label.clone())
        .collect()
}

/// One truncation point, as the limit falls: the highest limit that produced it,
/// what survived, what was given up, and whether the request satisfies its limit.
struct Step {
    limit: u64,
    kept: Vec<String>,
    omitted: Vec<String>,
    fits: bool,
}

/// Every truncation point a material passes through as its limit falls, loosest
/// first. The recorded sets are the comparison: which unit a pack gives up at
/// which point, without hard-coding a single token count.
fn ladder(context: &ResolvedContext, material: &Material) -> Vec<Step> {
    let room = pack(context, material, ROOM);
    assert!(
        room.fits() && room.packet().omissions.is_empty(),
        "the fixture fits with room: {:?}",
        room.fit()
    );
    let full = room.total_tokens().expect("total");
    let mut steps = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for limit in (0..full).rev() {
        let packet = pack(context, material, limit);
        let omitted = given_up(&packet);
        if omitted == seen {
            continue;
        }
        seen = omitted.clone();
        steps.push(Step {
            limit,
            kept: kept(&packet),
            omitted,
            fits: packet.fits(),
        });
    }
    steps
}

/// Status quo: `Material::default()` truncates the declared order, so whatever
/// survives is a prefix and a fact can only be reached by keeping everything
/// declared before it.
#[test]
fn order_only_truncation_keeps_a_declared_prefix_at_every_limit() {
    let steps = ladder(&fixture(), &Material::default());
    let ladder_of: Vec<Vec<String>> = steps.iter().map(|step| step.omitted.clone()).collect();
    assert_eq!(
        ladder_of,
        vec![
            // No limit yields exactly one omission: dropping the last fact saves
            // fewer bytes than the omission summary and residual clause it adds,
            // so the first reachable truncation gives up two.
            vec!["c_scope", "d_dispute"],
            vec!["b_pair_2", "c_scope", "d_dispute"],
            vec!["b_pair_1", "b_pair_2", "c_scope", "d_dispute"],
            ALL.to_vec(),
        ],
        "the truncation points order-only packing can reach"
    );
    for step in &steps {
        assert!(
            steps_prefix_of_all(&step.kept),
            "order-only survival is a declared prefix, got {:?}",
            step.kept
        );
        assert!(step.fits, "{:?} at limit {}", step.kept, step.limit);
    }
    assert_eq!(
        steps[0].kept,
        vec!["a_claim", "b_pair_1", "b_pair_2"],
        "the model's hypothesis, declared first and rated nothing, is the hardest thing to give up"
    );
}

/// The ranked policy on the same fixture: the undeclared hypothesis and the
/// lowest-rated pair go first, and the facts the host declared relevant go last.
#[test]
fn declared_preferences_decide_which_optional_fact_goes_first() {
    let steps = ladder(&fixture(), &Material::new().ranking(policy()));
    let ladder_of: Vec<Vec<String>> = steps.iter().map(|step| step.omitted.clone()).collect();
    assert_eq!(
        ladder_of,
        vec![
            vec!["a_claim", "b_pair_2"],
            vec!["a_claim", "b_pair_1", "b_pair_2"],
            vec!["a_claim", "b_pair_1", "b_pair_2", "d_dispute"],
            ALL.to_vec(),
        ]
    );
    // Selection changes; presentation does not.
    for step in &steps {
        assert!(
            ascending(&step.kept),
            "kept facts stay in declared order, got {:?}",
            step.kept
        );
        assert!(step.fits, "{:?} at limit {}", step.kept, step.limit);
    }
    assert_eq!(
        steps[2].kept,
        vec!["c_scope"],
        "the fact the host rated highest is the last thing given up"
    );
    assert_eq!(
        steps[0].omitted,
        vec!["a_claim", "b_pair_2"],
        "the two least-preferred facts are traded together before any declared one"
    );
}

/// Both directions of the trade, at limits both policies actually reach.
#[test]
fn the_comparison_shows_where_the_policy_helps_and_where_it_costs() {
    let status = ladder(&fixture(), &Material::default());
    let ranked = ladder(&fixture(), &Material::new().ranking(policy()));

    // The same loosest truncation point, which makes the two survivors directly
    // comparable: order-only keeps the hypothesis and both exact pairs and
    // reaches neither declared-relevant fact, while ranking keeps both facts the
    // host rated and one pair.
    assert_eq!(status[0].limit, ranked[0].limit);
    assert_eq!(status[0].kept, vec!["a_claim", "b_pair_1", "b_pair_2"]);
    assert_eq!(ranked[0].kept, vec!["b_pair_1", "c_scope", "d_dispute"]);

    // Helps: ranking reaches a survivor set order-only truncation cannot express
    // at any limit. `ranked[2]` keeps only `c_scope` — the fact the host rated
    // highest — having given up the claim, both exact pairs and the disputed
    // fact. Order-only can never keep `c_scope` without `a_claim`, `b_pair_1`
    // and `b_pair_2`, because survival is a declared prefix.
    assert_eq!(ranked[2].kept, vec!["c_scope"]);
    assert!(
        !status
            .iter()
            .any(|step| step.kept.contains(&"c_scope".to_string())
                && !step.kept.contains(&"a_claim".to_string())),
        "order-only truncation cannot reach a later fact without the earlier ones"
    );

    // Costs: the exact, fully-covered pairs are the policy's early sacrifice, and
    // it can therefore never ship one of them while withholding a fact the host
    // declared relevant. Status quo does exactly that at the same limit.
    for step in &ranked {
        if step.kept.contains(&"b_pair_1".to_string()) {
            assert!(
                step.kept.contains(&"d_dispute".to_string()),
                "an exact pair survived without the declared fact: {:?}",
                step.kept
            );
        }
    }
    assert!(status[0].omitted.contains(&"d_dispute".to_string()));
    assert!(status[0].kept.contains(&"b_pair_1".to_string()));

    // The cost is visible in the packet, not just in this test: every omission
    // keeps its evidence class and producer handle, and the render says what was
    // withheld.
    let at = ranked[1].limit;
    let packet = pack(&fixture(), &Material::new().ranking(policy()), at);
    let omissions = &packet.packet().omissions;
    assert_eq!(
        omissions
            .iter()
            .map(|omission| (omission.label.as_str(), omission.evidence.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("a_claim", EvidenceClass::ModelHypothesis),
            ("b_pair_1", EvidenceClass::ExactComputation),
            ("b_pair_2", EvidenceClass::ExactComputation),
        ]
    );
    for omission in omissions {
        assert!(
            ["draft", "reach"].contains(&omission.producer.as_str()),
            "{omission:?}"
        );
        assert!(!omission.path.is_empty(), "{omission:?}");
        assert!(omission.reason.contains("did not fit the token budget"));
    }
    assert!(packet.fits(), "{:?}", packet.fit());
    assert!(packet.packet().truncated);
    assert_eq!(packet.packet().total_available, ALL.len());
    assert!(packet.packet().render().contains("of 5 facts shown"));
    assert_eq!(kept(&packet), vec!["c_scope", "d_dispute"]);
}

/// A score belongs to a unit, never to a member: the claim, its support and its
/// disconfirmation travel together at every limit, and the ranking only changes
/// which *other* unit it considers — never what a unit is made of.
#[test]
fn a_score_never_separates_a_claim_from_its_declared_evidence() {
    let context = fixture();
    let links = vec![
        EvidenceLink::new(
            FactRef::Label("a_claim".into()),
            FactRef::Label("b_pair_1".into()),
            EvidenceRole::Support,
        ),
        EvidenceLink::new(
            FactRef::Label("a_claim".into()),
            FactRef::Label("d_dispute".into()),
            EvidenceRole::Disconfirmation,
        ),
    ];
    let ranked = Material::new().evidence(links.clone()).ranking(policy());
    let unranked = Material::new().evidence(links);

    let steps = ladder(&context, &ranked);
    for step in &steps {
        let members: Vec<&str> = UNIT
            .iter()
            .copied()
            .filter(|member| step.kept.iter().any(|kept| kept == member))
            .collect();
        assert!(
            members.is_empty() || members.len() == UNIT.len(),
            "unit {UNIT:?} was split: kept {:?}",
            step.kept
        );
    }
    assert_eq!(steps[0].omitted, vec!["b_pair_2", "c_scope"]);
    assert_eq!(steps[1].omitted, ALL.to_vec());
    for omission in pack(&context, &ranked, steps[1].limit)
        .packet()
        .omissions
        .iter()
    {
        if UNIT.contains(&omission.label.as_str()) {
            assert!(
                omission.reason.contains("declared evidence group"),
                "{omission:?}"
            );
            assert!(
                omission.reason.contains("support") && omission.reason.contains("disconfirmation"),
                "the omission says what the moved unit took away: {omission:?}"
            );
        } else {
            assert_eq!(
                omission.reason, "did not fit the token budget",
                "a unit of one carries no declared relation: {omission:?}"
            );
        }
    }

    // The ranking orders the material's own atoms and adds none: both disclosures
    // name the same three units. With a policy the atom is ranked by what was
    // declared for it and comes out last; without one every total is zero and the
    // order is declared order.
    let at = steps[0].limit;
    let with = pack(&context, &ranked, at);
    let without = pack(&context, &unranked, at);
    let shape = |packet: &StrictPacket| {
        packet
            .ranking()
            .iter()
            .map(|score| (score.members.clone(), score.total, score.roles.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shape(&with),
        vec![
            (
                vec![0, 1, 4],
                1_520_000,
                vec![EvidenceRole::Support, EvidenceRole::Disconfirmation]
            ),
            (vec![3], 1_320_000, Vec::new()),
            (vec![2], 200_000, Vec::new()),
        ],
        "decision order is most preferred first, so the tail is what a tighter limit \
         gives up: the declared atom beats both singletons"
    );
    assert_eq!(
        shape(&without),
        vec![
            (
                vec![0, 1, 4],
                0,
                vec![EvidenceRole::Support, EvidenceRole::Disconfirmation]
            ),
            (vec![2], 0, Vec::new()),
            (vec![3], 0, Vec::new()),
        ],
        "no policy: the same atoms, all worth nothing declared, in declared order"
    );
    assert_eq!(
        with.ranking()[0].components,
        Components {
            relevance: pm(800),
            source: pm(400),
            coverage: pm(1000),
            contradiction: pm(1000),
        },
        "the atom is worth its best member on each axis: d_dispute's relevance and \
         judge's source, b_pair_1's full coverage, and the declared disconfirmation \
         role the material carries"
    );

    // On this fixture the two also reach the same truncation points: with one
    // atom and two small units, no limit exists at which the order alone changes
    // which set fits. That is the fixture's shape, not a property of ranking —
    // the singleton comparison above is where the order decides.
    let plain = ladder(&context, &unranked);
    assert_eq!(
        steps
            .iter()
            .map(|step| step.omitted.clone())
            .collect::<Vec<_>>(),
        plain
            .iter()
            .map(|step| step.omitted.clone())
            .collect::<Vec<_>>()
    );
}

/// Mandatory material is above the ranking, not inside it.
#[test]
fn mandatory_material_outranks_every_score_and_still_decides_its_own_outcome() {
    let context = fixture();
    let material = Material::new().mandatory([0]).ranking(policy());
    let steps = ladder(&context, &material);

    assert_eq!(steps.len(), 2, "one mandatory unit, four optional ones");
    for step in &steps {
        assert!(
            step.kept.contains(&"a_claim".to_string()),
            "the mandatory fact scored 0 yet never moves: {:?}",
            step.kept
        );
    }
    // Optional units go lowest-score first even against a mandatory fact that
    // scores nothing: at the loosest truncation point the host's highest-rated
    // fact outlives three exact and disputed ones.
    assert_eq!(steps[0].kept, vec!["a_claim", "c_scope"]);
    assert_eq!(
        steps[1].omitted,
        ["b_pair_1", "b_pair_2", "c_scope", "d_dispute"]
    );
    assert_eq!(steps[1].kept, vec!["a_claim"]);

    // The disclosure puts the mandatory unit first whatever it scored, then the
    // optional ones most preferred first.
    assert_eq!(
        pack(&context, &material, steps[0].limit)
            .ranking()
            .iter()
            .map(|score| (score.members.clone(), score.total))
            .collect::<Vec<_>>(),
        vec![
            (vec![0], 0),
            (vec![3], 1_320_000),
            (vec![4], 940_000),
            (vec![1], 200_000),
            (vec![2], 200_000),
        ]
    );

    // Once only mandatory material is left, the policy has nothing to reorder:
    // both materials hand over the same request on the same verdict, so ranking
    // can neither rescue nor worsen an unmet mandatory constraint.
    let plain = Material::new().mandatory([0]);
    let ranked_at = pack(&context, &material, 1);
    let unranked_at = pack(&context, &plain, 1);
    assert_eq!(
        kept(&ranked_at),
        vec!["a_claim"],
        "mandatory material is delivered rather than trimmed"
    );
    assert!(
        matches!(ranked_at.fit(), Fit::NeedsMoreBudget { limit: 1, .. }),
        "{:?}",
        ranked_at.fit()
    );
    assert_eq!(ranked_at.packet().render(), unranked_at.packet().render());
    assert_eq!(ranked_at.fit(), unranked_at.fit());
    assert_eq!(ranked_at.basis(), unranked_at.basis());
    assert_eq!(
        ranked_at.total_tokens(),
        unranked_at.total_tokens(),
        "the verdict is drawn on the same bytes either way"
    );
}

/// What the policy reads is what the pack does: the scores a host can inspect
/// are the ordering the truncation ladder showed, and each component is a named
/// declared magnitude rather than an opaque number.
#[test]
fn scores_are_inspectable_and_do_not_count_rows_or_recorded_quality() {
    let context = fixture();
    let units: Vec<Unit> = (0..context.facts.len())
        .map(|index| Unit::new([index], []))
        .collect();
    let scores: Vec<UnitScore> = policy().score(&context, &units).expect("resolves");

    assert_eq!(
        scores
            .iter()
            .map(|score| (score.members[0], score.components, score.total))
            .collect::<Vec<_>>(),
        vec![
            (
                0,
                Components {
                    relevance: pm(0),
                    source: pm(0),
                    coverage: pm(0),
                    contradiction: pm(0),
                },
                0
            ),
            (
                1,
                Components {
                    relevance: pm(0),
                    source: pm(0),
                    coverage: pm(1000),
                    contradiction: pm(0),
                },
                200_000
            ),
            (
                2,
                Components {
                    relevance: pm(0),
                    source: pm(0),
                    coverage: pm(1000),
                    contradiction: pm(0),
                },
                200_000
            ),
            (
                3,
                Components {
                    relevance: pm(900),
                    source: pm(1000),
                    coverage: pm(600),
                    contradiction: pm(0),
                },
                1_320_000
            ),
            (
                4,
                Components {
                    relevance: pm(800),
                    source: pm(400),
                    coverage: pm(100),
                    contradiction: pm(0),
                },
                940_000
            ),
        ]
    );
    // Every total is `Σ weight × component` on the declared weights.
    for score in &scores {
        let w = weights();
        let expected = u64::from(w.relevance.get()) * u64::from(score.components.relevance.get())
            + u64::from(w.source.get()) * u64::from(score.components.source.get())
            + u64::from(w.coverage.get()) * u64::from(score.components.coverage.get())
            + u64::from(w.contradiction.get()) * u64::from(score.components.contradiction.get());
        assert_eq!(score.total, expected);
    }

    // The inspected order is the order the pack gave facts up in: each truncation
    // point gives up a lowest-preferred prefix of the units, whole.
    let ranked = policy()
        .order(&context, &units)
        .expect("resolves")
        .iter()
        .map(|score| score.members[0])
        .collect::<Vec<_>>();
    let mut least_first = ranked.clone();
    least_first.reverse();
    let ladder_of = ladder(&context, &Material::new().ranking(policy()));
    let mut given_up: Vec<usize> = Vec::new();
    for step in &ladder_of {
        for label in step.omitted.iter() {
            let index = ALL
                .iter()
                .position(|fact| fact == label)
                .expect("fixture label");
            if !given_up.contains(&index) {
                given_up.push(index);
            }
        }
        let mut set: Vec<usize> = step
            .omitted
            .iter()
            .map(|label| {
                ALL.iter()
                    .position(|fact| fact == label)
                    .expect("fixture label")
            })
            .collect();
        set.sort_unstable();
        let mut prefix = least_first[..set.len()].to_vec();
        prefix.sort_unstable();
        assert_eq!(
            set, prefix,
            "limit {} gave up {:?}, not a lowest-preferred prefix of {least_first:?}",
            step.limit, step.omitted
        );
    }
    assert_eq!(
        given_up, least_first,
        "the inspected ranking is the order the pack gave facts up in"
    );
    // A scored unit's own members and roles are disclosed with it, so the ranking
    // names atoms rather than offsets into an opaque list.
    let declared = policy()
        .relevance(FactRef::Label("b_pair_1".into()), pm(800))
        .relevance(FactRef::Label("b_pair_2".into()), pm(800));
    let grouped = declared
        .score(&context, &[Unit::new([1, 2], []), Unit::new([3], [])])
        .expect("resolves");
    assert_eq!(
        grouped[0].components,
        Components {
            relevance: pm(800),
            source: pm(0),
            coverage: pm(1000),
            contradiction: pm(0),
        },
        "a unit is worth its best member, not the sum of its rows"
    );
    assert_eq!(grouped[0].members, vec![1, 2]);
    assert_eq!(grouped[0].total, 1_000_000);
    assert_eq!(grouped[1].total, 1_320_000);

    // The pack's own disclosure is the same ranking, most preferred first: the
    // packet reports which units it ordered and what each was worth, so a host
    // sees why material moved without re-running the scorer.
    let packed = pack(
        &context,
        &Material::new().ranking(policy()),
        ladder_of[0].limit,
    );
    let disclosed: Vec<(Vec<usize>, u64)> = packed
        .ranking()
        .iter()
        .map(|score| (score.members.clone(), score.total))
        .collect();
    let expected: Vec<(Vec<usize>, u64)> = ranked
        .iter()
        .map(|index| {
            let score = scores
                .iter()
                .find(|score| score.members[0] == *index)
                .expect("scored unit");
            (vec![*index], score.total)
        })
        .collect();
    assert_eq!(disclosed, expected);
    // Unscored material discloses zeroes, which is the honest reading of "nothing
    // was declared": the order is then declared order, unchanged.
    let plain = pack(&context, &Material::default(), ladder_of[0].limit);
    assert!(plain
        .ranking()
        .iter()
        .all(|score| score.components == Components::default() && score.total == 0));
    assert_eq!(
        plain.ranking()[0].members,
        vec![0],
        "the units are the material's own, ranked or not"
    );

    // Declaring the same fact twice keeps the higher value, so a policy assembled
    // from several fragments does not depend on fragment order.
    let once = policy().relevance(FactRef::Label("c_scope".into()), pm(1000));
    let twice = policy().relevance(FactRef::Label("c_scope".into()), pm(500));
    let one_unit = || [Unit::new([3], [])];
    assert_eq!(
        once.score(&context, &one_unit()).expect("resolves")[0].total,
        1_420_000
    );
    assert_eq!(
        twice.score(&context, &one_unit()).expect("resolves")[0].total,
        1_320_000,
        "the lower repeat adds nothing"
    );

    // Producer-recorded quality is not a preference: two facts that differ only
    // in quality score the same.
    let mut quiet = fixture();
    quiet.facts[3].quality = Some(0.01);
    assert_eq!(
        policy().score(&quiet, &one_unit()).expect("resolves"),
        policy().score(&context, &one_unit()).expect("resolves"),
        "quality rides the render, not the ranking"
    );

    // A disconfirmed unit is worth more only because the host weighted it, and
    // the role itself comes from the material's own declaration.
    let with = policy()
        .score(&context, &[Unit::new([3], [EvidenceRole::Disconfirmation])])
        .expect("resolves");
    let without = policy().score(&context, &one_unit()).expect("resolves");
    assert_eq!(with[0].components.contradiction, pm(1000));
    assert_eq!(without[0].components.contradiction, pm(0));
    assert_eq!(
        with[0].total - without[0].total,
        u64::from(weights().contradiction.get()) * u64::from(PerMille::MAX)
    );

    // No weights declared means no reordering at all.
    let inert = Policy::new().relevance(FactRef::Label("c_scope".into()), pm(900));
    assert!(inert.is_inert());
    assert!(!policy().is_inert());
    assert_eq!(
        ladder(&context, &Material::new().ranking(inert))
            .iter()
            .map(|step| step.omitted.clone())
            .collect::<Vec<_>>(),
        ladder(&context, &Material::default())
            .iter()
            .map(|step| step.omitted.clone())
            .collect::<Vec<_>>(),
        "a policy nobody weighted truncates exactly as before"
    );
}

/// Bad or unusable declarations are refused rather than guessed, and the wire
/// only carries the policy when the host opted in.
#[test]
fn ranking_declarations_are_checked_and_the_default_wire_is_unchanged() {
    let context = fixture();
    let unit = [Unit::new([0], [])];
    assert_eq!(
        policy()
            .relevance(FactRef::Label("nope".into()), pm(1))
            .score(&context, &unit)
            .err(),
        Some(compute_offload::context::PackError::DanglingReference {
            label: "nope".to_string()
        })
    );
    assert_eq!(
        policy()
            .relevance(FactRef::Index(9), pm(1))
            .score(&context, &unit)
            .err(),
        Some(compute_offload::context::PackError::IndexOutOfRange { index: 9, len: 5 })
    );
    assert_eq!(
        policy().score(&context, &[Unit::new([7], [])]).err(),
        Some(compute_offload::context::PackError::IndexOutOfRange { index: 7, len: 5 })
    );

    // A label carried by several facts names no single fact, so a preference for
    // it is refused at pack time rather than applied to whichever one a reader
    // might guess.
    let mut doubled = fixture();
    doubled.facts.push(ContextFact {
        label: "a_claim".to_string(),
        ..doubled.facts[0].clone()
    });
    let material =
        Material::new().ranking(policy().relevance(FactRef::Label("a_claim".into()), pm(500)));
    assert!(
        matches!(
            StrictPacket::pack(
                &doubled,
                &envelope(),
                &Limits::conservative(ROOM),
                &material
            ),
            Err(compute_offload::context::PackError::AmbiguousReference {
                label,
                matches: 2
            }) if label == "a_claim"
        ),
        "{:?}",
        StrictPacket::pack(
            &doubled,
            &envelope(),
            &Limits::conservative(ROOM),
            &material
        )
    );
    // The same duplicate is harmless when the policy declares nothing about it.
    assert!(pack(&doubled, &Material::new().ranking(policy()), ROOM).fits());

    // A magnitude above the declared scale is unrepresentable, on the API and on
    // the wire.
    assert!(PerMille::new(PerMille::MAX + 1).is_err());
    assert!(PerMille::new(PerMille::MAX).is_ok());
    assert!(serde_json::from_value::<Policy>(json!({
        "weights": {
            "relevance": 1001,
            "source": 0,
            "coverage": 0,
            "contradiction": 0
        }
    }))
    .is_err());

    // The material wire a v0 caller sends is unchanged; opting in adds one key.
    let plain = serde_json::to_value(Material::new()).expect("serialize");
    assert_eq!(
        plain,
        json!({"mandatory": [], "groups": [], "evidence": []})
    );
    assert_eq!(
        serde_json::from_value::<Material>(plain.clone()).expect("parse"),
        Material::new()
    );
    let with_policy = serde_json::to_value(Material::new().ranking(policy())).expect("serialize");
    let mut keys: Vec<&str> = with_policy
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["evidence", "groups", "mandatory", "ranking"],
        "the preference is one nested object under a new key, not four fields \
         spread across the material: {with_policy}"
    );
    let ranking = with_policy.get("ranking").expect("ranking");
    assert_eq!(
        ranking.get("relevance"),
        Some(&json!([
            {"fact": {"label": "c_scope"}, "value": 900},
            {"fact": {"label": "d_dispute"}, "value": 800}
        ])),
        "every declared relevance is on the wire with the reference it names"
    );
    assert_eq!(
        ranking.get("weights"),
        Some(&json!({
            "relevance": 1000,
            "source": 300,
            "coverage": 200,
            "contradiction": 400
        })),
        "weights are on the wire so a checkpoint can be read back"
    );
    assert_eq!(
        serde_json::from_value::<Material>(with_policy.clone()).expect("round trip"),
        Material::new().ranking(policy())
    );

    // A declared source table round-trips as declared data.
    let table: BTreeMap<String, u16> =
        BTreeMap::from([("audit".to_string(), 1000u16), ("judge".to_string(), 400)]);
    assert_eq!(ranking.get("sources"), Some(&json!(table)), "{ranking}");
    assert_eq!(
        ranking.get("coverage"),
        Some(&json!([
            {"scope": "full", "value": 1000},
            {"scope": "candidate_subset", "value": 600},
            {"scope": "sampled", "value": 300},
            {"scope": "unknown", "value": 100}
        ])),
        "a coverage table is declared scope by scope, since scopes carry no \
         ordering of their own"
    );

    // An absent key parses as no policy, so an old request stays old.
    let mut stripped = with_policy.as_object().expect("object").clone();
    stripped.remove("ranking");
    assert_eq!(
        serde_json::from_value::<Material>(serde_json::Value::Object(stripped)).expect("parse"),
        Material::new()
    );
}

fn ascending(labels: &[String]) -> bool {
    labels.windows(2).all(|pair| {
        ALL.iter()
            .position(|fact| fact == &pair[0])
            .expect("fixture label")
            < ALL
                .iter()
                .position(|fact| fact == &pair[1])
                .expect("fixture label")
    })
}

fn steps_prefix_of_all(labels: &[String]) -> bool {
    labels
        .iter()
        .enumerate()
        .all(|(index, label)| ALL[index] == label)
}
