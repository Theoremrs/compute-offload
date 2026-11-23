//! W10 T25 acceptance for the bounded positive-reachability view in
//! `compute_offload::incremental`.
//!
//! Every case compares the live view against a fresh complete-snapshot evaluation of the same
//! pinned Datalog program: once through the `datalog::Runtime` the crate already depends on and
//! once through the existing `DatalogExecutor` reachability operation. Assertions are over full
//! output sets and their support structure, not counts.
//!
//! Scope: CO-INC-01/02/04 and the in-process half of CO-INC-03 (duplicate and out-of-order
//! delivery), plus the bounded half of CO-INC-06 (refusing an unsupported program, declining an
//! unsupported semantic update). Durability and restart recovery are deferred, so no case here
//! claims them: the slice is partial on CO-INC-03's restart half and on all of CO-INC-05.

use std::collections::{BTreeMap, BTreeSet};

use compute_offload::contracts::ReceiptId;
use compute_offload::executors::{DatalogExecutor, ExecutionContext, OperationExecutor};
use compute_offload::incremental::{
    Applied, Change, ContextRef, DeclineReason, FactId, IncompleteReason, IncrementalView, NodeId,
    PathRow, Pending, SemanticChange, Snapshot, Support, Update, UpdateId, UpdateOutcome,
    ViewBudget, ViewDefinition, ViewError, ViewId, VIEW_BACKEND, VIEW_BACKEND_VERSION,
};
use compute_offload::{Operation, OperationKind};
use datalog::{ContentHash, Engine, FactPack, Runtime};
use serde_json::{json, Value};

fn definition() -> ViewDefinition {
    ViewDefinition::reachability(ViewId::new("view.offload.reachability").unwrap())
}

fn view() -> IncrementalView {
    IncrementalView::open(definition(), ViewBudget::default())
}

fn fact(id: &str) -> FactId {
    FactId::new(id).unwrap()
}

fn node(name: &str) -> NodeId {
    NodeId::new(name).unwrap()
}

fn pair(src: &str, dst: &str) -> (NodeId, NodeId) {
    (node(src), node(dst))
}

fn rows(edges: &[(&str, &str)]) -> Vec<(String, String)> {
    edges
        .iter()
        .map(|(src, dst)| ((*src).to_string(), (*dst).to_string()))
        .collect()
}

fn insert(id: &str, src: &str, dst: &str) -> Change {
    Change::Insert {
        fact: fact(id),
        src: node(src),
        dst: node(dst),
    }
}

fn retract(id: &str) -> Change {
    Change::Retract { fact: fact(id) }
}

fn correct(id: &str, src: &str, dst: &str) -> Change {
    Change::Correct {
        fact: fact(id),
        src: node(src),
        dst: node(dst),
    }
}

fn update(sequence: u64, id: &str, changes: Vec<Change>) -> Update {
    Update {
        sequence,
        id: UpdateId::new(id).unwrap(),
        changes,
        semantic: Vec::new(),
    }
}

fn applied(outcome: UpdateOutcome) -> Applied {
    match outcome {
        UpdateOutcome::Applied(applied) => *applied,
        other => panic!("expected an applied outcome, got {other:?}"),
    }
}

/// The live view's full derived output, as comparable endpoint pairs.
fn live(view: &IncrementalView) -> BTreeSet<(String, String)> {
    view.paths()
        .iter()
        .map(|row| (row.src.to_string(), row.dst.to_string()))
        .collect()
}

/// The base snapshot the view holds, in the view's canonical fact-identity order.
fn base(view: &IncrementalView) -> Vec<(String, String)> {
    view.base()
        .iter()
        .map(|row| (row.src.to_string(), row.dst.to_string()))
        .collect()
}

/// Fresh evaluation of the same program over the same complete snapshot, straight through the
/// pinned Datalog runtime rather than the view's own maintenance code. Returns the input
/// identity and the `path` output.
fn fresh(base: &[(String, String)]) -> (ContentHash, BTreeSet<(String, String)>) {
    let tuples: Vec<Vec<Value>> = base
        .iter()
        .map(|(src, dst)| vec![json!(src), json!(dst)])
        .collect();
    let pack = FactPack::new(BTreeMap::from([("edge".to_string(), tuples)]));
    let receipt = Runtime::new(definition().rules_text())
        .unwrap()
        .derive(&pack);
    receipt
        .ensure_complete()
        .expect("fresh run reaches a fixed point");
    let paths = receipt
        .derived
        .iter()
        .filter(|row| row.relation == "path")
        .map(|row| {
            (
                row.tuple[0].as_str().unwrap().to_string(),
                row.tuple[1].as_str().unwrap().to_string(),
            )
        })
        .collect();
    (pack.hash, paths)
}

fn fresh_over(base: &[(String, String)]) -> BTreeSet<(String, String)> {
    fresh(base).1
}

/// Every retained support must actually hold under the current snapshot: a base fact that is
/// present, or a join whose edge fact is present and whose path premise is itself derived.
/// Every conclusion having at least one support is the alternative-support invariant that keeps
/// a later retraction from orphaning a conclusion.
fn assert_supports_are_real(view: &IncrementalView) {
    let base_ids: BTreeSet<String> = view.base().iter().map(|row| row.id.to_string()).collect();
    let derived = live(view);
    for row in view.paths() {
        assert!(!row.supports.is_empty(), "{row:?} has no support");
        for support in &row.supports {
            match support {
                Support::Fact { fact } => assert!(
                    base_ids.contains(&fact.to_string()),
                    "{row:?} cites a missing base fact {support:?}"
                ),
                Support::Join { via, edge } => {
                    assert!(
                        base_ids.contains(&edge.to_string()),
                        "{row:?} cites a missing base fact {support:?}"
                    );
                    assert!(
                        derived.contains(&(via.to_string(), row.dst.to_string())),
                        "{row:?} relies on a missing path {support:?}"
                    );
                }
            }
        }
    }
}

/// One scripted maintenance history: each delivered update with the complete base snapshot it
/// produces, in the view's canonical fact-identity order.
fn scripted_history() -> Vec<(Update, Vec<(String, String)>)> {
    vec![
        (
            update(
                1,
                "u1.chain",
                vec![
                    insert("e1", "a", "b"),
                    insert("e2", "b", "c"),
                    insert("e3", "c", "d"),
                ],
            ),
            rows(&[("a", "b"), ("b", "c"), ("c", "d")]),
        ),
        // e4 duplicates the (a,c) conclusion the chain already derives, so it adds an
        // alternative support rather than a new conclusion.
        (
            update(2, "u2.alt", vec![insert("e4", "a", "c")]),
            rows(&[("a", "b"), ("b", "c"), ("c", "d"), ("a", "c")]),
        ),
        (
            update(3, "u3.drop-middle", vec![retract("e2")]),
            rows(&[("a", "b"), ("c", "d"), ("a", "c")]),
        ),
        // Correcting e4 to (a,e) removes the (a,c) alternative support and joins the remaining
        // conclusion onto the (c,d) tail.
        (
            update(4, "u4.correct-alt", vec![correct("e4", "a", "e")]),
            rows(&[("a", "b"), ("c", "d"), ("a", "e")]),
        ),
        (
            update(
                5,
                "u5.cycle",
                vec![insert("e5", "d", "e"), insert("e6", "e", "a")],
            ),
            rows(&[("a", "b"), ("c", "d"), ("a", "e"), ("d", "e"), ("e", "a")]),
        ),
        (
            update(
                6,
                "u6.back-edges",
                vec![insert("e7", "b", "a"), insert("e8", "c", "b")],
            ),
            rows(&[
                ("a", "b"),
                ("c", "d"),
                ("a", "e"),
                ("d", "e"),
                ("e", "a"),
                ("b", "a"),
                ("c", "b"),
            ]),
        ),
        (
            update(7, "u7.break-cycle", vec![retract("e6"), retract("e7")]),
            rows(&[("a", "b"), ("c", "d"), ("a", "e"), ("d", "e"), ("c", "b")]),
        ),
        // Deleting the last path into (a,b) and (a,e) leaves only the (c,d,e,b) region.
        (
            update(8, "u8.last-path", vec![retract("e1"), retract("e4")]),
            rows(&[("c", "d"), ("d", "e"), ("c", "b")]),
        ),
    ]
}

#[test]
fn every_revision_of_the_scripted_history_agrees_with_fresh_evaluation() {
    let mut view = view();
    let mut previous: BTreeSet<(String, String)> = BTreeSet::new();
    for (revision, expected_base) in scripted_history() {
        let applied = applied(view.apply(&revision).unwrap());
        assert_eq!(applied.revision, revision.sequence);
        assert_eq!(applied.frontier, revision.sequence);
        assert_eq!(view.frontier(), revision.sequence);

        // What this backend advertises it maintained, per revision.
        let assurance = &applied.assurance;
        assert_eq!(assurance.backend.as_str(), VIEW_BACKEND);
        assert_eq!(assurance.backend_version, VIEW_BACKEND_VERSION);
        assert_eq!(assurance.revision, revision.sequence);
        assert!(
            !assurance.maintained.whole_snapshot_reevaluated,
            "a revision that re-evaluated the snapshot must not be reported as incremental"
        );
        assert!(
            assurance.maintained.base_rows_touched > 0,
            "every scripted revision moves the base: {assurance:?}"
        );
        assert_eq!(
            assurance.rule_pack,
            ContentHash::digest(definition().rules_text().as_bytes()).to_string()
        );

        // The complete base snapshot, in the view's own canonical order.
        assert_eq!(base(&view), expected_base, "base at {:?}", revision.id);
        let (fresh_pack, fresh_paths) = fresh(&expected_base);

        // The full derived output, not a count.
        assert_eq!(
            live(&view),
            fresh_paths,
            "view disagrees with fresh evaluation at revision {}",
            revision.sequence
        );

        // The reported movement must reconstruct that output, so a correction cannot hide a
        // retracted-then-restored conclusion inside one revision.
        let inserted: BTreeSet<(String, String)> = applied
            .inserted
            .iter()
            .map(|row| (row.src.to_string(), row.dst.to_string()))
            .collect();
        let retracted: BTreeSet<(String, String)> = applied
            .retracted
            .iter()
            .map(|row| (row.src.to_string(), row.dst.to_string()))
            .collect();
        assert_eq!(
            inserted.intersection(&retracted).count(),
            0,
            "one conclusion cannot be both newly derived and withdrawn at a revision's end"
        );
        let mut expected_net: BTreeSet<(String, String)> =
            previous.difference(&retracted).cloned().collect();
        expected_net.extend(inserted.iter().cloned());
        assert_eq!(
            expected_net, fresh_paths,
            "the reported movement must reconstruct the derived set at revision {}",
            revision.sequence
        );
        previous = live(&view);

        // The identities a consumer needs to reproduce the fresh comparison itself.
        assert_eq!(assurance.fact_pack, fresh_pack.to_string());
        assert_eq!(view.fact_pack(), fresh_pack.to_string());
        assert_eq!(applied.assurance, view.assurance());

        // A revision preserves the conclusions it did not touch, so the examined region is a
        // subset of the derived set rather than a full re-evaluation of it.
        let maintained = &assurance.maintained;
        assert!(
            maintained.conclusions_examined + maintained.conclusions_preserved >= fresh_paths.len(),
            "examined plus preserved must cover the derived set: {maintained:?}"
        );
        assert_supports_are_real(&view);
    }
}

#[test]
fn deleting_one_of_two_independent_paths_retains_the_conclusion_and_deleting_the_last_retracts_it()
{
    let mut view = view();
    view.apply(&update(
        1,
        "u1.two-paths",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "c"),
            insert("e3", "a", "c"),
            insert("e4", "c", "d"),
        ],
    ))
    .unwrap();
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("a", "c"), ("c", "d")]))
    );
    assert_eq!(
        view.path(&node("a"), &node("c")).unwrap().supports,
        vec![
            Support::Fact { fact: fact("e3") },
            Support::Join {
                via: node("b"),
                edge: fact("e1")
            },
        ],
        "two independent derivations must both be retained"
    );

    // Delete the direct edge. The conclusion survives on its alternative derivation, and only
    // its recorded support set moves.
    let second = applied(
        view.apply(&update(2, "u2.drop-direct", vec![retract("e3")]))
            .unwrap(),
    );
    assert!(
        second.retracted.is_empty(),
        "nothing should retract: {second:?}"
    );
    assert_eq!(
        second.supports_changed,
        vec![pair("a", "c"), pair("a", "d")],
        "both conclusions keep a derivation but lose the support through e3"
    );
    assert_eq!(
        view.path(&node("a"), &node("c")).unwrap().supports,
        vec![Support::Join {
            via: node("b"),
            edge: fact("e1")
        }],
        "the retained derivation must be the surviving join"
    );
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("c", "d")]))
    );

    // Delete the surviving join's edge. The last derivation goes, and the context that cited
    // the conclusion is invalidated with it.
    view.attach_context(ContextRef {
        receipt: ReceiptId::new("packet.a-c").unwrap(),
        src: node("a"),
        dst: node("c"),
    })
    .unwrap();
    let before = live(&view);
    let third = applied(
        view.apply(&update(3, "u3.drop-final", vec![retract("e1")]))
            .unwrap(),
    );
    let after = live(&view);
    let withdrawn: BTreeSet<(String, String)> = third
        .retracted
        .iter()
        .map(|row| (row.src.to_string(), row.dst.to_string()))
        .collect();
    assert_eq!(
        withdrawn,
        before.difference(&after).cloned().collect(),
        "a retraction must report exactly the conclusions the view no longer holds"
    );
    assert!(withdrawn.contains(&("a".to_string(), "c".to_string())));
    assert_eq!(view.path(&node("a"), &node("c")), None);
    assert_eq!(
        third.invalidated_context,
        vec![ReceiptId::new("packet.a-c").unwrap()],
        "dependent context must be invalidated with the conclusion it cited"
    );
    assert!(view.context().is_empty());
    assert_eq!(live(&view), fresh_over(&rows(&[("b", "c"), ("c", "d")])));
    assert_supports_are_real(&view);
}

#[test]
fn a_correction_keeps_the_fact_identity_and_retargets_dependent_conclusions() {
    let mut view = view();
    view.apply(&update(
        1,
        "u1.entity",
        vec![insert("e1", "a", "b"), insert("e2", "b", "c")],
    ))
    .unwrap();
    let before: Vec<String> = view.base().iter().map(|row| row.id.to_string()).collect();

    let moved = applied(
        view.apply(&update(2, "u2.merge", vec![correct("e1", "x", "b")]))
            .unwrap(),
    );
    assert_eq!(
        moved.base,
        vec![correct("e1", "x", "b")],
        "a correction is one move of one row, not a delete plus an insert"
    );
    assert!(moved.unchanged.is_empty());
    assert_eq!(
        view.base()
            .iter()
            .map(|row| row.id.to_string())
            .collect::<Vec<_>>(),
        before,
        "the fact identity must survive the correction"
    );
    assert_eq!(base(&view), rows(&[("x", "b"), ("b", "c")]));
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("x", "b"), ("b", "c")])),
        "a corrected entity identity must not leave stale conclusions behind"
    );
    assert!(!live(&view).contains(&("a".to_string(), "b".to_string())));
    assert_eq!(view.path(&node("a"), &node("c")), None);
    assert_eq!(
        view.path(&node("x"), &node("c")).unwrap().supports,
        vec![Support::Join {
            via: node("b"),
            edge: fact("e1")
        }]
    );
    assert_supports_are_real(&view);

    // A restated correction is a documented no-op, reported as such.
    let restated = applied(
        view.apply(&update(3, "u3.restate", vec![correct("e1", "x", "b")]))
            .unwrap(),
    );
    assert_eq!(restated.unchanged, vec![fact("e1")]);
    assert!(restated.base.is_empty());
    assert!(restated.inserted.is_empty() && restated.retracted.is_empty());

    // A correction naming no row is an error rather than a silent state change, and a rejected
    // payload claims no revision slot.
    assert!(matches!(
        view.apply(&update(4, "u4.unknown", vec![correct("e9", "q", "r")])),
        Err(ViewError::UnknownFact { .. })
    ));
    assert!(
        view.pending().is_empty(),
        "a rejected payload holds nothing"
    );
    assert_eq!(
        view.frontier(),
        3,
        "a refused revision cannot advance the frontier"
    );
    assert_eq!(base(&view), rows(&[("x", "b"), ("b", "c")]));
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("x", "b"), ("b", "c")])),
        "a refused revision must leave the derived output exactly as it was"
    );

    // The open slot is filled by a later delivery under another identity.
    view.apply(&update(4, "u4.edge", vec![insert("e5", "p", "q")]))
        .unwrap();
    assert_eq!(view.frontier(), 4);

    // An insert reusing a live identity for different endpoints is refused the same way, and the
    // host can still fill that slot afterwards.
    assert!(matches!(
        view.apply(&update(5, "u5.clash", vec![insert("e1", "y", "z")])),
        Err(ViewError::FactIdentityConflict { .. })
    ));
    assert!(view.pending().is_empty());
    view.apply(&update(5, "u5.fixed", vec![insert("e6", "p", "r")]))
        .unwrap();
    assert_eq!(view.frontier(), 5);
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("x", "b"), ("b", "c"), ("p", "q"), ("p", "r")]))
    );
    assert_supports_are_real(&view);
}

#[test]
fn cycles_reach_a_fixed_point_that_fresh_evaluation_agrees_with() {
    let mut view = view();
    view.apply(&update(
        1,
        "u1.ring",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "c"),
            insert("e3", "c", "a"),
        ],
    ))
    .unwrap();
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("c", "a")]))
    );
    assert_eq!(
        view.path(&node("a"), &node("b")).unwrap().supports,
        vec![
            Support::Fact { fact: fact("e1") },
            Support::Join {
                via: node("b"),
                edge: fact("e1")
            },
        ],
        "inside a ring, one conclusion can cite the same base row through two distinct \n         derivations -- the case that requires a retraction to remove exactly the \n         support it invalidates rather than every pair naming the conclusion"
    );
    assert_eq!(
        view.path(&node("a"), &node("a")),
        Some(PathRow {
            src: node("a"),
            dst: node("a"),
            // Every node in a cycle reaches itself, so a ring derives its reflexive pairs with
            // no loop edge present in the base snapshot at all.
            supports: vec![Support::Join {
                via: node("b"),
                edge: fact("e1")
            }],
        }),
        "a cycle reaches itself"
    );
    assert_supports_are_real(&view);

    // A self loop is derived once and stays consistent with the evaluator.
    view.apply(&update(2, "u2.loop", vec![insert("e4", "a", "a")]))
        .unwrap();
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("c", "a"), ("a", "a")]))
    );
    assert_eq!(
        view.path(&node("a"), &node("a")).unwrap().supports,
        vec![
            Support::Fact { fact: fact("e4") },
            Support::Join {
                via: node("a"),
                edge: fact("e4")
            },
            Support::Join {
                via: node("b"),
                edge: fact("e1")
            },
        ],
        "every derivation the pinned program offers is retained, including the cyclic one"
    );
    assert_supports_are_real(&view);

    // Breaking the ring reports exactly the conclusions fresh evaluation drops.
    let before = live(&view);
    let broken = applied(
        view.apply(&update(3, "u3.break-ring", vec![retract("e3")]))
            .unwrap(),
    );
    let after = live(&view);
    assert_eq!(
        after,
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("a", "a")]))
    );
    assert_eq!(
        broken
            .retracted
            .iter()
            .map(|row| (row.src.to_string(), row.dst.to_string()))
            .collect::<BTreeSet<_>>(),
        before.difference(&after).cloned().collect(),
        "{broken:?}"
    );
    assert_supports_are_real(&view);
}

#[test]
fn duplicate_and_out_of_order_deliveries_converge_on_the_supported_snapshot() {
    let ordered = scripted_history();
    let mut reference = view();
    for (revision, _) in &ordered {
        reference.apply(revision).unwrap();
    }

    // Redelivery: an identity the view already applied must not change the snapshot twice.
    let mut retried = view();
    for (revision, _) in &ordered {
        assert!(
            !retried.apply(revision).unwrap().is_duplicate(),
            "{} reported as a duplicate on first delivery",
            revision.id
        );
        let redelivered = retried.apply(revision).unwrap();
        assert!(
            redelivered.is_duplicate(),
            "{} must be recognised as a redelivery",
            revision.id
        );
        assert_eq!(redelivered.frontier(), revision.sequence);
        assert_eq!(retried.frontier(), revision.sequence);
    }
    assert_eq!(live(&retried), live(&reference));
    assert_eq!(base(&retried), base(&reference));

    // Out of order: 8, 1, 6, 2, 7, 3, 4, 5 must converge on the same supported snapshot. A held
    // revision applies the moment its slot becomes contiguous, so a later delivery can find the
    // frontier already past it.
    let mut out_of_order = view();
    for sequence in [8u64, 1, 6, 2, 7, 3, 4, 5] {
        let revision = &ordered[sequence as usize - 1].0;
        let frontier_before = out_of_order.frontier();
        let outcome = out_of_order.apply(revision).unwrap();
        if sequence > frontier_before + 1 {
            assert!(
                matches!(outcome, UpdateOutcome::Deferred { .. }),
                "a future revision must be held, not applied: {outcome:?}"
            );
            // The held delivery still reports where completeness actually stands, so a consumer
            // that only reads the outcome cannot mistake the gap for a frontier.
            assert_eq!(outcome.frontier(), frontier_before);
            continue;
        }
        assert!(
            matches!(
                outcome,
                UpdateOutcome::Applied(..) | UpdateOutcome::Duplicate { .. }
            ),
            "the next contiguous revision must apply or already be applied: {outcome:?}"
        );
        let frontier_after = out_of_order.frontier();
        assert!(
            frontier_after >= sequence,
            "the frontier cannot fall behind the revision it just completed"
        );
        // No hole below the frontier: every completed slot is current or superseded.
        for slot in 1..=frontier_after {
            assert!(
                !matches!(out_of_order.snapshot_at(slot), Snapshot::Pending { .. }),
                "slot {slot} is below the frontier at {frontier_after} but reports pending"
            );
        }
    }
    assert_eq!(out_of_order.frontier(), 8);
    assert!(out_of_order.pending().is_empty());
    assert_eq!(live(&out_of_order), live(&reference));
    assert_eq!(base(&out_of_order), base(&reference));
    assert_eq!(out_of_order.fact_pack(), reference.fact_pack());
    assert_supports_are_real(&out_of_order);

    // One identity, two payloads, and two identities for one slot: both are conflicts, and
    // neither disturbs the applied snapshot.
    let mut conflicting = view();
    conflicting
        .apply(&update(1, "u1.edge", vec![insert("e1", "a", "b")]))
        .unwrap();
    assert!(matches!(
        conflicting.apply(&update(1, "u1.edge", vec![insert("e1", "c", "d")])),
        Err(ViewError::UpdateIdentityConflict { slot: 1, .. })
    ));
    assert!(matches!(
        conflicting.apply(&update(1, "u1.other", vec![insert("e1", "a", "b")])),
        Err(ViewError::UpdateIdentityConflict { slot: 1, .. })
    ));
    assert_eq!(base(&conflicting), rows(&[("a", "b")]));
    assert_eq!(conflicting.frontier(), 1);
}

#[test]
fn a_pending_frontier_is_reported_as_pending_and_never_as_current() {
    let mut view = view();
    assert_eq!(
        view.snapshot_at(0),
        Snapshot::Pending {
            requested: 0,
            frontier: 0,
            waiting: Vec::new(),
        },
        "the initial frontier is not a completed source revision"
    );
    view.apply(&update(
        1,
        "u1.base",
        vec![insert("e1", "a", "b"), insert("e5", "d", "e")],
    ))
    .unwrap();
    // Revision 3 arrives before 2, so revision 2 is the gap that blocks completeness.
    let held = view
        .apply(&update(3, "u3.later", vec![insert("e3", "c", "d")]))
        .unwrap();
    let UpdateOutcome::Deferred {
        revision,
        frontier,
        waiting,
    } = &held
    else {
        panic!("a future revision must be held: {held:?}")
    };
    assert_eq!((*revision, *frontier), (3, 1));
    assert_eq!(waiting, &waiting_u3());
    assert_eq!(view.frontier(), 1);
    assert_eq!(view.pending(), waiting_u3());

    match view.snapshot_at(3) {
        Snapshot::Pending {
            requested,
            frontier,
            waiting,
        } => {
            assert_eq!(requested, 3);
            assert_eq!(frontier, 1);
            assert_eq!(waiting, waiting_u3());
        }
        other => panic!("a pending revision cannot be reported as current: {other:?}"),
    }
    let Snapshot::Current {
        revision,
        assurance,
    } = view.snapshot_at(1)
    else {
        panic!("the frontier must be reported as current")
    };
    assert_eq!(revision, 1);
    assert_eq!(assurance, view.assurance());
    match view.snapshot_at(0) {
        Snapshot::Superseded {
            requested,
            frontier,
        } => {
            assert_eq!(requested, 0);
            assert_eq!(frontier, 1);
        }
        other => panic!("an older revision must be named as superseded: {other:?}"),
    }

    // Redelivery while held reports the same gap rather than applying out of order.
    assert_eq!(
        view.apply(&update(3, "u3.later", vec![insert("e3", "c", "d")]))
            .unwrap(),
        held
    );

    // Closing the gap applies revision 2 and drains the held revision 3 in order.
    let gap = applied(
        view.apply(&update(
            2,
            "u2.gap",
            vec![insert("e2", "b", "c"), insert("e4", "x", "y")],
        ))
        .unwrap(),
    );
    assert_eq!(gap.drained, vec![3], "the held revision folds in, in order");
    assert_eq!(gap.frontier, 3);
    assert_eq!(view.frontier(), 3);
    assert!(view.pending().is_empty());
    let Snapshot::Current {
        revision,
        assurance,
    } = view.snapshot_at(3)
    else {
        panic!("revision 3 is complete now")
    };
    assert_eq!(revision, 3);
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[
            ("a", "b"),
            ("b", "c"),
            ("c", "d"),
            ("d", "e"),
            ("x", "y")
        ]))
    );
    assert_eq!(assurance, view.assurance());
    assert_eq!(assurance.fact_pack, fresh(&base(&view)).0.to_string());
    assert_supports_are_real(&view);
}

fn waiting_u3() -> Vec<Pending> {
    vec![Pending {
        id: UpdateId::new("u3.later").unwrap(),
        sequence: 3,
    }]
}

#[test]
fn a_revision_beyond_the_bounded_shape_is_refused_and_never_reported_complete() {
    let budgets = ViewBudget {
        max_derived_facts: 4,
        ..ViewBudget::default()
    };
    let mut view = IncrementalView::open(definition(), budgets);
    let heavy = update(
        1,
        "u1.chain",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "c"),
            insert("e3", "c", "d"),
        ],
    );
    let UpdateOutcome::Incomplete {
        requested,
        frontier,
        reason,
    } = view.apply(&heavy).unwrap()
    else {
        panic!("a view over its derived ceiling must report incompleteness")
    };
    assert_eq!(
        (requested, frontier),
        (1, 0),
        "nothing may be claimed complete"
    );
    assert_eq!(reason, IncompleteReason::DerivedCeiling { limit: 4 });
    assert_eq!(view.frontier(), 0);
    assert!(live(&view).is_empty());
    assert!(
        view.base().is_empty(),
        "a refused revision leaves no base rows"
    );
    assert_eq!(
        view.pending(),
        vec![Pending {
            id: UpdateId::new("u1.chain").unwrap(),
            sequence: 1,
        }],
        "the refused revision stays pending for an honest retry"
    );
    assert!(matches!(
        view.snapshot_at(1),
        Snapshot::Pending {
            requested: 1,
            frontier: 0,
            ..
        }
    ));

    // A delivery beyond admission is refused as an error before it touches state.
    let too_many_changes = Update {
        sequence: 2,
        id: UpdateId::new("u2.bulk").unwrap(),
        changes: (0..64)
            .map(|index| insert(&format!("f{index}"), "a", "b"))
            .collect(),
        semantic: Vec::new(),
    };
    assert!(matches!(
        view.apply(&too_many_changes),
        Err(ViewError::LimitExceeded { axis, maximum })
            if axis == "changes_per_update" && maximum == 16
    ));
    assert_eq!(view.frontier(), 0);
    assert!(view.base().is_empty());

    // Raising the ceiling and retrying the same delivery applies it.
    view.set_budgets(ViewBudget {
        max_derived_facts: 64,
        ..ViewBudget::default()
    });
    assert!(matches!(
        view.apply(&heavy).unwrap(),
        UpdateOutcome::Applied(_)
    ));
    assert_eq!(view.frontier(), 1);
    assert!(view.pending().is_empty());
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("c", "d")]))
    );
    assert_supports_are_real(&view);

    // A retry of an applied revision is a duplicate even under tightened ceilings, because
    // duplicate prevention is by identity rather than by admission.
    view.set_budgets(budgets);
    assert!(view.apply(&heavy).unwrap().is_duplicate());
    assert_eq!(view.frontier(), 1);
}

#[test]
fn only_the_pinned_positive_reachability_program_is_admitted() {
    // The shipped rule-pack identity is the one the existing reachability operation evaluates,
    // so the fresh comparison in the other cases is apples-to-apples.
    let receipt = DatalogExecutor.execute(
        &Operation {
            input_key: json!({"edges": [["a", "b"]]}),
            ..Operation::new("reach", OperationKind::DatalogDerivation)
        },
        &ExecutionContext::default(),
    );
    assert_eq!(receipt.cost.quality, 1.0, "{}", receipt.output);
    assert_eq!(
        definition().rule_pack(),
        receipt.output["derivation_receipt"]["rule_pack"]
            .as_str()
            .expect("rule pack identity")
    );
    assert_eq!(
        definition().rule_pack(),
        ContentHash::digest(definition().rules_text().as_bytes()).to_string()
    );
    assert_eq!(
        definition().id(),
        &ViewId::new("view.offload.reachability").unwrap()
    );

    // Every variant outside the pinned text is refused, quoting a line of the pinned program so
    // the refusal points at what was not advertised. Negation, aggregates, extra relations and
    // non-String columns therefore cannot be approximated here.
    let pinned_definition = definition();
    let pinned: Vec<&str> = pinned_definition.rules_text().lines().collect();
    let mutations = [
        (
            0usize,
            "(relation edge (String String) (relation path (String String))",
        ),
        (1, "(relation edge (i64 i64))"),
        (
            2,
            "(rule ((edge x y) (not (path y z))) ((path x z)) :name \"negated\")",
        ),
        (
            2,
            "(rule ((edge x y)) ((path x y) (edge x y)) :name \"two-heads\")",
        ),
        (
            2,
            "(rule ((edge \"a\" y)) ((path \"a\" y)) :name \"literal\")",
        ),
        (
            3,
            "(rule ((edge x y) (count (path y z))) ((path x z)) :name \"aggregate\")",
        ),
        (
            3,
            "(rule ((edge x y) (reach y z)) ((reach x z)) :name \"extra-relation\")",
        ),
        (3, ""),
    ];
    for (line, replacement) in mutations {
        let mut edited: Vec<&str> = pinned.clone();
        edited[line] = replacement;
        let program = edited.join("\n");
        let error = ViewDefinition::parse(ViewId::new("view.refused").unwrap(), &program)
            .expect_err("a program outside the pinned shape must be refused");
        let ViewError::UnsupportedSemantics { reason } = &error else {
            panic!("expected UnsupportedSemantics, got {error:?}")
        };
        assert!(
            reason.contains("pinned positive reachability program"),
            "{reason:?}"
        );
        assert!(
            pinned.iter().any(|candidate| reason.contains(candidate)),
            "{reason:?} should quote a pinned line"
        );
    }
    // Truncation and unrelated text are refused too, and never become a view.
    for program in ["", "(relation edge (String String))", "garbage ("] {
        assert!(matches!(
            ViewDefinition::parse(ViewId::new("view.refused").unwrap(), program),
            Err(ViewError::UnsupportedSemantics { .. })
        ));
    }
    assert!(IncrementalView::open(definition(), ViewBudget::default())
        .paths()
        .is_empty());
}

#[test]
fn an_unsupported_semantic_update_is_declined_with_the_artifacts_it_cannot_update() {
    let mut view = view();
    view.apply(&update(
        1,
        "u1.entity",
        vec![insert("e1", "a", "b"), insert("e2", "b", "c")],
    ))
    .unwrap();
    view.attach_context(ContextRef {
        receipt: ReceiptId::new("packet.a-c").unwrap(),
        src: node("a"),
        dst: node("c"),
    })
    .unwrap();
    view.attach_context(ContextRef {
        receipt: ReceiptId::new("packet.b-c").unwrap(),
        src: node("b"),
        dst: node("c"),
    })
    .unwrap();

    let semantic = Update {
        sequence: 2,
        id: UpdateId::new("u2.judgment").unwrap(),
        changes: Vec::new(),
        semantic: vec![SemanticChange {
            kind: "learned_judgment".to_string(),
            target: Some(fact("e1")),
            detail: "reclassify the citation as low confidence".to_string(),
        }],
    };
    let UpdateOutcome::Declined {
        revision,
        frontier,
        reason,
        affected_paths,
        affected_context,
    } = view.apply(&semantic).unwrap()
    else {
        panic!("an unsupported semantic update must be declined, not answered")
    };
    assert_eq!(
        (revision, frontier),
        (2, 1),
        "the exact view stays complete at 1"
    );
    assert_eq!(
        reason,
        DeclineReason::UnsupportedSemantic {
            kinds: vec!["learned_judgment".to_string()],
        }
    );
    assert_eq!(
        affected_paths,
        vec![pair("a", "b"), pair("a", "c")],
        "the artifacts a re-judgment must revisit are enumerated, closed under the join"
    );
    assert_eq!(
        affected_context,
        vec![ReceiptId::new("packet.a-c").unwrap()],
        "only the packet citing an affected conclusion is named"
    );
    // Nothing moved: no fabricated incremental answer and no silent state change.
    assert_eq!(live(&view), fresh_over(&rows(&[("a", "b"), ("b", "c")])));
    assert_eq!(view.frontier(), 1);
    assert_eq!(view.context().len(), 2);
    assert!(
        view.pending().is_empty(),
        "a decline is reported to the host, not held as work this view can do later"
    );

    // Redelivery of the same semantic update is declined again, identically.
    let UpdateOutcome::Declined {
        affected_paths: retry_paths,
        affected_context: retry_context,
        ..
    } = view.apply(&semantic).unwrap()
    else {
        panic!("a declined update must stay declined")
    };
    assert_eq!(retry_paths, affected_paths);
    assert_eq!(retry_context, affected_context);

    // Two axes in one update are both named, and the affected set is closed over both.
    let both = Update {
        sequence: 2,
        id: UpdateId::new("u2.both").unwrap(),
        changes: Vec::new(),
        semantic: vec![
            SemanticChange {
                kind: "learned_judgment".to_string(),
                target: Some(fact("e2")),
                detail: "reclassify the second citation".to_string(),
            },
            SemanticChange {
                kind: "extraction_version".to_string(),
                target: Some(fact("e1")),
                detail: "re-extract the first source".to_string(),
            },
        ],
    };
    let UpdateOutcome::Declined {
        reason: two_reason,
        affected_paths: two_paths,
        ..
    } = view.apply(&both).unwrap()
    else {
        panic!("expected a decline")
    };
    assert_eq!(
        two_reason,
        DeclineReason::UnsupportedSemantic {
            kinds: vec![
                "extraction_version".to_string(),
                "learned_judgment".to_string()
            ],
        }
    );
    assert_eq!(
        two_paths,
        vec![pair("a", "b"), pair("a", "c"), pair("b", "c")],
        "every affected conclusion is enumerated, closed under the join"
    );

    // A judgment with no row scope affects every conclusion the view holds.
    let unscoped = Update {
        sequence: 2,
        id: UpdateId::new("u2.global").unwrap(),
        changes: Vec::new(),
        semantic: vec![SemanticChange {
            kind: "extraction_version".to_string(),
            target: None,
            detail: "re-extract every source under a new version".to_string(),
        }],
    };
    let UpdateOutcome::Declined {
        affected_paths: global_paths,
        affected_context: global_context,
        ..
    } = view.apply(&unscoped).unwrap()
    else {
        panic!("expected a decline")
    };
    assert_eq!(global_paths.len(), 3, "{global_paths:?}");
    assert_eq!(
        global_context,
        vec![
            ReceiptId::new("packet.a-c").unwrap(),
            ReceiptId::new("packet.b-c").unwrap(),
        ]
    );

    // The exact change the judgment implies fills the open slot and advances the frontier.
    view.apply(&update(2, "u2.merge", vec![correct("e1", "x", "b")]))
        .unwrap();
    assert_eq!(view.frontier(), 2);
    assert!(view.pending().is_empty());
    assert_eq!(live(&view), fresh_over(&rows(&[("x", "b"), ("b", "c")])));
    assert_eq!(
        view.snapshot_at(2),
        Snapshot::Current {
            revision: 2,
            assurance: view.assurance(),
        }
    );
}

#[test]
fn positive_cycles_cannot_justify_each_other_after_the_only_path_in_is_removed() {
    // The shape that per-support decrement gets wrong. With `a -> b`, `b -> a`, `b -> c` the
    // conclusions `(a, c)` and `(b, c)` each hold a derivation through the other: `(a, c)` from
    // `edge(a,b)` plus `path(b,c)`, `(b, c)` from `edge(b,a)` plus `path(a,c)`. Retracting the
    // only real path into `c` must retract both. Decrementing one conclusion's support set at a
    // time leaves the pair standing, justifying each other across the cycle; the affected region
    // is deleted together and re-derived from the surviving rows instead.
    let mut view = view();
    view.apply(&update(
        1,
        "u1.cycle-tail",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "a"),
            insert("e3", "b", "c"),
        ],
    ))
    .unwrap();
    let cycle_base = rows(&[("a", "b"), ("b", "a"), ("b", "c")]);
    assert_eq!(live(&view), fresh_over(&cycle_base));
    assert!(view.derives(&node("a"), &node("c")));
    assert!(view.derives(&node("b"), &node("c")));

    let retracted = applied(
        view.apply(&update(2, "u2.cut-tail", vec![retract("e3")]))
            .unwrap(),
    );
    let surviving = rows(&[("a", "b"), ("b", "a")]);
    assert_eq!(
        live(&view),
        fresh_over(&surviving),
        "after the only path into `c` is cut, no conclusion about `c` may survive"
    );
    assert!(!view.derives(&node("a"), &node("c")));
    assert!(!view.derives(&node("b"), &node("c")));
    let withdrawn: BTreeSet<(String, String)> = retracted
        .retracted
        .iter()
        .map(|row| (row.src.to_string(), row.dst.to_string()))
        .collect();
    assert_eq!(
        withdrawn,
        set(&[("a", "c"), ("b", "c")]),
        "the whole cycle-dependent region must be reported as retracted: {retracted:?}"
    );
    assert!(retracted.inserted.is_empty());
    // The conclusions the cycle still grounds are untouched, not re-derived.
    assert_eq!(
        live(&view),
        set(&[("a", "a"), ("a", "b"), ("b", "a"), ("b", "b")])
    );
    assert_supports_are_real(&view);

    // Re-adding the path restores exactly what fresh evaluation derives, so the region deletion
    // did not lose anything the surviving rows still ground.
    view.apply(&update(3, "u3.reattach", vec![insert("e3", "b", "c")]))
        .unwrap();
    assert_eq!(live(&view), fresh_over(&cycle_base));
    assert_supports_are_real(&view);
}

/// A conclusion the region deletes can come back grounded on a different derivation, and the
/// report must show that as changed supports rather than as a retraction. Here `(b, c)` held both
/// the base row `e3` and the join through `(a, c)`; cutting `e3` deletes the whole cycle-dependent
/// region, and `(b, c)` is re-derived from the join alone, so nothing is net retracted.
#[test]
fn a_deleted_region_member_that_comes_back_on_another_derivation_is_not_a_retraction() {
    let mut view = view();
    view.apply(&update(
        1,
        "u1.diamond",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "a"),
            insert("e3", "b", "c"),
            insert("e4", "a", "c"),
        ],
    ))
    .unwrap();
    assert_eq!(
        view.path(&node("b"), &node("c")).unwrap().supports,
        vec![
            Support::Fact { fact: fact("e3") },
            Support::Join {
                via: node("a"),
                edge: fact("e2")
            },
        ]
    );
    let outcome = applied(
        view.apply(&update(2, "u2.cut", vec![retract("e3")]))
            .unwrap(),
    );
    let surviving = rows(&[("a", "b"), ("b", "a"), ("a", "c")]);
    assert_eq!(live(&view), fresh_over(&surviving));
    assert!(
        view.derives(&node("b"), &node("c")),
        "`(b, c)` is still reachable through `(a, c)`, so it must survive"
    );
    assert_eq!(
        view.path(&node("b"), &node("c")).unwrap().supports,
        vec![Support::Join {
            via: node("a"),
            edge: fact("e2")
        }],
        "the surviving derivation must be the one the re-derivation restored, not the removed \n         base row"
    );
    assert!(
        outcome.retracted.is_empty(),
        "a conclusion that comes back grounded elsewhere is not a net retraction: {:?}",
        outcome.retracted
    );
    assert!(outcome.inserted.is_empty());
    assert_eq!(
        outcome.supports_changed,
        vec![pair("b", "c")],
        "the region member that changed derivations must be reported as changed"
    );
    assert_eq!(
        outcome.invalidated_context,
        Vec::<ReceiptId>::new(),
        "a conclusion that survives elsewhere must not lose the context citing it"
    );
    assert_supports_are_real(&view);
}

/// Cutting the only path into a sink retracts the region, and a conclusion grounded independently
/// on a surviving base row is untouched rather than reported as changed.
#[test]
fn a_region_member_grounding_on_a_surviving_base_row_is_reported_unmoved() {
    let mut view = view();
    view.apply(&update(
        1,
        "u1.tail",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "a"),
            insert("e3", "b", "c"),
            insert("e4", "c", "d"),
        ],
    ))
    .unwrap();
    let outcome = applied(
        view.apply(&update(2, "u2.cut", vec![retract("e3")]))
            .unwrap(),
    );
    let surviving = rows(&[("a", "b"), ("b", "a"), ("c", "d")]);
    assert_eq!(live(&view), fresh_over(&surviving));
    // `(c, d)` is a base row in the cycle's dependent region only through `(b, c)`; it stays
    // exactly as it was, so it appears in neither set.
    assert!(view.derives(&node("c"), &node("d")));
    assert!(!view.derives(&node("a"), &node("c")));
    assert!(!view.derives(&node("b"), &node("c")));
    assert_eq!(
        outcome
            .retracted
            .iter()
            .map(key_of)
            .collect::<BTreeSet<_>>(),
        set(&[("a", "c"), ("b", "c"), ("a", "d"), ("b", "d")]),
        "{outcome:?}"
    );
    assert!(
        !outcome
            .retracted
            .iter()
            .any(|row| row.src.to_string() == "c" && row.dst.to_string() == "d"),
        "a surviving base row must not be reported retracted: {:?}",
        outcome.retracted
    );
    assert_supports_are_real(&view);
}

/// Drained revisions can cancel each other inside one delivery, and a movement report must net
/// them: a conclusion created and removed within the same delivery is neither inserted nor
/// retracted, and the three reported sets stay disjoint.
#[test]
fn a_delivery_that_drains_cancelling_revisions_reports_the_net_movement_only() {
    let mut view = view();
    view.apply(&update(1, "u1.anchor", vec![insert("e1", "b", "c")]))
        .unwrap();
    // Revision 3 removes a row that revision 2 is about to add, and arrives first.
    let held = view
        .apply(&update(3, "u3.remove", vec![retract("e2")]))
        .unwrap();
    assert!(matches!(held, UpdateOutcome::Deferred { .. }), "{held:?}");
    let delivery = applied(
        view.apply(&update(2, "u2.add", vec![insert("e2", "a", "b")]))
            .unwrap(),
    );
    assert_eq!(delivery.drained, vec![3]);
    assert_eq!(delivery.frontier, 3);
    // `(a,b)` and `(a,c)` were created by revision 2 and removed by the drained revision 3, so
    // nothing net moved: the derived set is what it was after revision 1 alone.
    assert_eq!(
        delivery.inserted,
        Vec::<PathRow>::new(),
        "a conclusion created and removed in one delivery is not a net insert"
    );
    assert_eq!(
        delivery.retracted,
        Vec::<PathRow>::new(),
        "a conclusion that never existed before this delivery is not a net retraction"
    );
    assert!(delivery.supports_changed.is_empty());
    assert_eq!(base(&view), rows(&[("b", "c")]));
    assert_eq!(live(&view), fresh_over(&rows(&[("b", "c")])));
    assert_supports_are_real(&view);
}

#[test]
fn changed_supports_exclude_inserted_and_retracted_conclusions() {
    let mut view = view();
    view.apply(&update(
        1,
        "u1.two-paths",
        vec![
            insert("e1", "a", "b"),
            insert("e2", "b", "c"),
            insert("e3", "a", "c"),
            insert("e4", "c", "d"),
        ],
    ))
    .unwrap();
    // One delivery that both loses an alternative derivation and cuts the tail: `(a,c)` keeps its
    // join so it is a support change, `(a,d)` loses its last derivation so it is a retraction, and
    // the two sets must not overlap.
    let outcome = applied(
        view.apply(&update(2, "u2.both", vec![retract("e3"), retract("e1")]))
            .unwrap(),
    );
    let inserted: BTreeSet<(String, String)> = outcome.inserted.iter().map(key_of).collect();
    let retracted: BTreeSet<(String, String)> = outcome.retracted.iter().map(key_of).collect();
    let changed: BTreeSet<(String, String)> = outcome
        .supports_changed
        .iter()
        .map(|(s, d)| (s.to_string(), d.to_string()))
        .collect();
    assert!(
        inserted.is_disjoint(&retracted),
        "{inserted:?} {retracted:?}"
    );
    assert!(inserted.is_disjoint(&changed), "{inserted:?} {changed:?}");
    assert!(
        retracted.is_disjoint(&changed),
        "{retracted:?} {changed:?}: a conclusion the view no longer holds cannot also report \n         changed supports"
    );
    assert_eq!(
        retracted,
        set(&[("a", "b"), ("a", "c"), ("a", "d")]),
        "{outcome:?}: cutting both `e1` and `e3` also retracts the base row `(a, b)` that \n         `e1` grounded"
    );
    assert_eq!(
        outcome.retracted.iter().find(|row| key_of(row) == ("a".to_string(), "c".to_string()))
            .map(|row| row.supports.len()),
        Some(2),
        "a retraction carries every derivation the conclusion held, not one witness \n         picked arbitrarily"
    );
    assert_eq!(live(&view), fresh_over(&rows(&[("b", "c"), ("c", "d")])));
    assert_supports_are_real(&view);
}

/// A semantic update must be declined on delivery even when it arrives ahead of the frontier.
/// Queuing it would let the drain loop apply it as ordinary maintenance the moment its slot
/// became contiguous, advancing the frontier past work this view cannot do.
#[test]
fn a_semantic_update_arriving_out_of_order_is_declined_before_queueing() {
    let mut view = view();
    view.apply(&update(1, "u1.base", vec![insert("e1", "a", "b")]))
        .unwrap();
    let early = Update {
        sequence: 3,
        id: UpdateId::new("u3.judgment").unwrap(),
        changes: vec![insert("e3", "c", "d")],
        semantic: vec![SemanticChange {
            kind: "learned_judgment".to_string(),
            target: Some(fact("e1")),
            detail: "reclassify the citation".to_string(),
        }],
    };
    let UpdateOutcome::Declined { frontier, .. } = view.apply(&early).unwrap() else {
        panic!("an update carrying a semantic change must be declined, whatever its revision")
    };
    assert_eq!(
        frontier, 1,
        "the decline must not report itself as complete at 3"
    );
    assert!(
        view.pending().is_empty(),
        "a declined update is never queued for the drain loop to apply later"
    );
    assert!(
        view.base().is_empty() || !view.base().iter().any(|row| row.src.to_string() == "c"),
        "the exact changes riding with a declined semantic update must not be applied: {:?}",
        view.base()
    );
    assert_eq!(live(&view), fresh_over(&rows(&[("a", "b")])));

    // Closing the gap cannot drag the declined revision in behind it.
    view.apply(&update(2, "u2.gap", vec![insert("e2", "b", "c")]))
        .unwrap();
    assert_eq!(view.frontier(), 2, "revision 3 stays unapplied");
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c")])),
        "no `(c, d)` may appear: its insertion rode with a declined update"
    );
}

#[test]
fn one_update_identity_cannot_occupy_two_pending_slots() {
    let mut view = view();
    view.apply(&update(1, "u1.base", vec![insert("e1", "a", "b")]))
        .unwrap();
    let third = update(3, "u3.shared", vec![insert("e3", "c", "d")]);
    assert!(matches!(
        view.apply(&third).unwrap(),
        UpdateOutcome::Deferred { .. }
    ));
    // The same identity, a different slot: refused rather than held twice, which would let one
    // payload be applied under two revision numbers.
    let clash = Update {
        sequence: 4,
        id: UpdateId::new("u3.shared").unwrap(),
        changes: vec![insert("e3", "c", "d")],
        semantic: Vec::new(),
    };
    assert!(matches!(
        view.apply(&clash),
        Err(ViewError::UpdateIdentityConflict { slot: 3, .. })
    ));
    let mut earlier = clash;
    earlier.sequence = 2;
    assert!(matches!(
        view.apply(&earlier),
        Err(ViewError::UpdateIdentityConflict { slot: 3, .. })
    ));
    assert_eq!(view.frontier(), 1);
    assert_eq!(
        view.pending(),
        vec![Pending {
            id: UpdateId::new("u3.shared").unwrap(),
            sequence: 3,
        }],
        "the rejected delivery must not displace the held revision"
    );
    // An exact re-delivery of the held revision still just reports the same gap.
    assert!(matches!(
        view.apply(&third).unwrap(),
        UpdateOutcome::Deferred { .. }
    ));
}

/// A pending payload that can never apply must release its revision slot, so the corrected
/// delivery the host offers next can fill it instead of the frontier being wedged.
#[test]
fn a_definitively_invalid_pending_payload_releases_its_slot() {
    let mut view = view();
    view.apply(&update(1, "u1.base", vec![insert("e1", "a", "b")]))
        .unwrap();
    // Revision 3 corrects a row the view has never held. It arrives ahead of the gap, so it is
    // held, and it stays definitively invalid when the gap closes.
    let bogus = update(3, "u3.ghost", vec![correct("e9", "q", "r")]);
    assert!(matches!(
        view.apply(&bogus).unwrap(),
        UpdateOutcome::Deferred { .. }
    ));
    view.apply(&update(2, "u2.gap", vec![insert("e2", "b", "c")]))
        .unwrap();
    assert_eq!(
        view.frontier(),
        2,
        "an invalid held revision cannot advance the frontier"
    );
    assert!(
        view.pending().is_empty(),
        "the impossible payload must not keep blocking slot 3: {:?}",
        view.pending()
    );
    // A later identity can now fill the hole, and the consumer was never misled about
    // completeness in the meantime.
    assert!(matches!(
        view.snapshot_at(3),
        Snapshot::Pending {
            requested: 3,
            frontier: 2,
            ..
        }
    ));
    view.apply(&update(3, "u3.fixed", vec![insert("e3", "c", "d")]))
        .unwrap();
    assert_eq!(view.frontier(), 3);
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("c", "d")]))
    );
    assert_supports_are_real(&view);
}

#[test]
fn a_retraction_charges_visits_to_the_supports_it_removes() {
    let mut view = view();
    view.apply(&update(1, "u1", vec![insert("loop", "a", "a")]))
        .unwrap();
    let removal = update(2, "u2", vec![retract("loop")]);
    // The self-loop's fact carries a `Fact` and a `Join` support. Retracting it
    // costs one seed, two unlinks, two premise checks and an empty saturate:
    // five units. One unit less is refused and leaves the view untouched, so
    // dropping either new charge, or letting a revision spend one unit past its
    // limit, fails here.
    const RETRACTION_WORK: u64 = 5;
    for limit in [1, RETRACTION_WORK - 1] {
        view.set_budgets(ViewBudget {
            max_work_per_revision: limit,
            ..ViewBudget::default()
        });
        let outcome = view.apply(&removal).unwrap();
        assert!(
            matches!(
                outcome,
                UpdateOutcome::Incomplete {
                    reason: IncompleteReason::WorkCeiling { limit: refused },
                    ..
                } if refused == limit
            ),
            "limit {limit}: {outcome:?}"
        );
        assert_eq!(view.frontier(), 1);
        assert_eq!(live(&view), BTreeSet::from([("a".into(), "a".into())]));
    }

    view.set_budgets(ViewBudget {
        max_work_per_revision: RETRACTION_WORK,
        ..ViewBudget::default()
    });
    view.apply(&removal).unwrap();
    assert_eq!(view.frontier(), 2);
    assert!(live(&view).is_empty());
}

#[test]
fn a_lowered_change_ceiling_holds_pending_work_but_recognizes_committed_replays() {
    let mut view = view();
    let first = update(
        1,
        "u1",
        vec![insert("e1", "a", "b"), insert("e2", "b", "c")],
    );
    let third = update(
        3,
        "u3",
        vec![insert("e3", "c", "d"), insert("e4", "d", "e")],
    );
    view.apply(&first).unwrap();
    assert!(matches!(
        view.apply(&third).unwrap(),
        UpdateOutcome::Deferred { .. }
    ));
    view.set_budgets(ViewBudget {
        max_changes_per_update: 1,
        ..ViewBudget::default()
    });
    assert!(matches!(
        view.apply(&first).unwrap(),
        UpdateOutcome::Duplicate { .. }
    ));
    let mut conflict = first.clone();
    conflict.changes.extend(third.changes.clone());
    assert!(matches!(
        view.apply(&conflict),
        Err(ViewError::UpdateIdentityConflict { .. })
    ));
    view.apply(&update(2, "u2", vec![])).unwrap();
    assert_eq!(view.frontier(), 2);
    assert_eq!(view.pending().len(), 1);

    view.set_budgets(ViewBudget::default());
    view.apply(&third).unwrap();
    assert_eq!(view.frontier(), 3);
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")]))
    );
}

/// The replay identity of accepted revisions is retained in full, so the total is capped by
/// refusing new admissions rather than by forgetting an identity and letting a retry re-apply it.
#[test]
fn the_accepted_update_cap_refuses_admissions_and_keeps_every_identity() {
    let budgets = ViewBudget {
        max_accepted_updates: 2,
        ..ViewBudget::default()
    };
    let mut view = IncrementalView::open(definition(), budgets);
    let first = update(1, "u1", vec![insert("e1", "a", "b")]);
    let second = update(2, "u2", vec![insert("e2", "b", "c")]);
    view.apply(&first).unwrap();
    view.apply(&second).unwrap();
    assert_eq!(view.frontier(), 2);

    let third = update(3, "u3", vec![insert("e3", "c", "d")]);
    assert!(matches!(
        view.apply(&third),
        Err(ViewError::LimitExceeded { axis, maximum })
            if axis == "accepted_updates" && maximum == 2
    ));
    assert_eq!(
        view.frontier(),
        2,
        "a refused admission must not advance the view"
    );
    assert_eq!(
        live(&view),
        fresh_over(&rows(&[("a", "b"), ("b", "c")])),
        "the derived set must still match fresh evaluation of the retained snapshot"
    );

    // The cap must not degrade duplicate prevention into a second application.
    assert!(view.apply(&first).unwrap().is_duplicate());
    assert!(view.apply(&second).unwrap().is_duplicate());
    assert_eq!(view.frontier(), 2);
    assert_eq!(base(&view), rows(&[("a", "b"), ("b", "c")]));
}

fn key_of(row: &PathRow) -> (String, String) {
    (row.src.to_string(), row.dst.to_string())
}

fn set(edges: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    rows(edges).into_iter().collect()
}

/// The affected-region rewrite is only trustworthy if it agrees with fresh evaluation on shapes
/// the scripted cases do not cover. This sweeps every base subset of a small directed graph, and
/// for each subset the full insert-then-retract maintenance history, comparing the live view
/// against fresh evaluation of the complete snapshot each revision leaves behind.
#[test]
fn every_base_subset_of_a_small_graph_maintains_the_fresh_result() {
    let nodes = ["a", "b", "c", "d"];
    // A graph with a 2-cycle, a 3-cycle, a self loop and edges into and out of the cycle, so both
    // region deletion and re-derivation are exercised from every direction.
    let candidates = [
        ("a", "b"),
        ("b", "a"),
        ("b", "c"),
        ("c", "a"),
        ("c", "d"),
        ("d", "c"),
        ("a", "a"),
        ("d", "b"),
    ];
    let combinations = 1usize << candidates.len();
    assert_eq!(
        combinations, 256,
        "every subset of the eight candidate edges"
    );
    for mask in 0..combinations {
        let subset: Vec<(usize, (NodeId, NodeId))> = candidates
            .iter()
            .enumerate()
            .filter(|(index, _)| mask >> index & 1 == 1)
            .map(|(index, (src, dst))| (index, pair(src, dst)))
            .collect();
        let edges: Vec<(String, String)> = subset
            .iter()
            .map(|(_, (src, dst))| (src.to_string(), dst.to_string()))
            .collect();
        let expected = fresh_over(&edges);

        // History one: the whole snapshot in one insert revision.
        let mut direct = view();
        direct
            .apply(&update(
                1,
                "u1.bulk",
                subset
                    .iter()
                    .map(|(index, (src, dst))| Change::Insert {
                        fact: fact(&format!("e{index}")),
                        src: src.clone(),
                        dst: dst.clone(),
                    })
                    .collect(),
            ))
            .unwrap();
        assert_eq!(live(&direct), expected, "mask {mask:#x} bulk insert");
        assert_supports_are_real(&direct);

        // History two: the same rows one revision each, then retracted in the opposite order,
        // which is where an unsound region repair leaves a conclusion justifying a cycle partner.
        let mut stepped = view();
        for (revision, (index, (src, dst))) in subset.iter().enumerate() {
            let outcome = stepped
                .apply(&update(
                    revision as u64 + 1,
                    &format!("u{}.add", revision + 1),
                    vec![Change::Insert {
                        fact: fact(&format!("e{index}")),
                        src: src.clone(),
                        dst: dst.clone(),
                    }],
                ))
                .unwrap();
            let applied = applied(outcome);
            // Every intermediate revision must also agree with fresh evaluation of the snapshot
            // delivered so far, not just the final one.
            let partial: Vec<(String, String)> = subset[..=revision]
                .iter()
                .map(|(_, (src, dst))| (src.to_string(), dst.to_string()))
                .collect();
            assert_eq!(
                live(&stepped),
                fresh_over(&partial),
                "mask {mask:#x} after adding revision {}",
                revision + 1
            );
            assert!(
                applied.assurance.maintained.base_rows_touched > 0,
                "mask {mask:#x}: {applied:?}"
            );
        }
        let mut revisions = subset.len() as u64;
        // Retract in reverse delivery order, comparing every intermediate snapshot fresh.
        for position in (0..subset.len()).rev() {
            revisions += 1;
            let (index, _) = subset[position].clone();
            stepped
                .apply(&update(
                    revisions,
                    &format!("u{revisions}.drop"),
                    vec![retract(&format!("e{index}"))],
                ))
                .unwrap();
            let partial: Vec<(String, String)> = subset[..position]
                .iter()
                .map(|(_, (src, dst))| (src.to_string(), dst.to_string()))
                .collect();
            assert_eq!(
                live(&stepped),
                fresh_over(&partial),
                "mask {mask:#x} after retracting e{index}"
            );
            assert_supports_are_real(&stepped);
        }
        assert_eq!(live(&stepped), set(&[]), "mask {mask:#x} empty snapshot");

        // History three: a correction of one row and a restated insert, both compared fresh.
        if let Some((index, (src, dst))) = subset.first().cloned() {
            let mut corrected = view();
            corrected
                .apply(&update(
                    1,
                    "u1.bulk",
                    subset
                        .iter()
                        .map(|(index, (src, dst))| Change::Insert {
                            fact: fact(&format!("e{index}")),
                            src: src.clone(),
                            dst: dst.clone(),
                        })
                        .collect(),
                ))
                .unwrap();
            // Retarget the first row to a fresh node outside the candidate set.
            let moved = nodes[0];
            corrected
                .apply(&update(
                    2,
                    "u2.correct",
                    vec![correct(&format!("e{index}"), moved, "z")],
                ))
                .unwrap();
            let mut retargeted: Vec<(String, String)> = subset[1..]
                .iter()
                .map(|(_, (src, dst))| (src.to_string(), dst.to_string()))
                .collect();
            retargeted.push((moved.to_string(), "z".to_string()));
            assert_eq!(
                live(&corrected),
                fresh_over(&retargeted),
                "mask {mask:#x} correcting e{index}"
            );
            assert_supports_are_real(&corrected);
            let _ = (src, dst);
        }
    }
}

#[test]
fn the_view_agrees_with_the_shipped_datalog_reachability_operation() {
    let mut view = view();
    for (revision, expected_base) in scripted_history() {
        view.apply(&revision).unwrap();
        let receipt = DatalogExecutor.execute(
            &Operation {
                input_key: json!({
                    "edges": expected_base.iter().map(|(src, dst)| json!([src, dst])).collect::<Vec<_>>()
                }),
                ..Operation::new("reach", OperationKind::DatalogDerivation)
            },
            &ExecutionContext::default(),
        );
        assert_eq!(receipt.cost.quality, 1.0, "{}", receipt.output);
        let mut actual: Vec<Value> = view
            .paths()
            .iter()
            .map(|row| json!([row.src.to_string(), row.dst.to_string()]))
            .collect();
        actual.sort_by_cached_key(|row| serde_json::to_string(row).unwrap());
        assert_eq!(
            Value::Array(actual),
            receipt.output["closure"],
            "revision {} disagrees with the shipped reachability operation",
            revision.sequence
        );
        assert_eq!(receipt.output["derived_count"], view.paths().len());
        assert_eq!(
            receipt.output["derivation_receipt"]["rule_pack"],
            Value::String(definition().rule_pack().to_string())
        );
    }
}

/// A handle must cite something the view derives, and a context budget cannot be exceeded by a
/// consumer that keeps packing packets onto one conclusion.
#[test]
fn context_handles_are_bounded_and_must_cite_a_derived_conclusion() {
    let budgets = ViewBudget {
        max_context_refs: 2,
        ..ViewBudget::default()
    };
    let mut view = IncrementalView::open(definition(), budgets);
    view.apply(&update(
        1,
        "u1.entity",
        vec![insert("e1", "a", "b"), insert("e2", "b", "c")],
    ))
    .unwrap();
    assert!(matches!(
        view.attach_context(ContextRef {
            receipt: ReceiptId::new("packet.a-z").unwrap(),
            src: node("a"),
            dst: node("z"),
        }),
        Err(ViewError::UnknownPath { .. })
    ));
    for (index, receipt) in ["packet.a-b", "packet.b-c"].iter().enumerate() {
        let (src, dst) = [("a", "b"), ("b", "c")][index];
        view.attach_context(ContextRef {
            receipt: ReceiptId::new(*receipt).unwrap(),
            src: node(src),
            dst: node(dst),
        })
        .unwrap();
    }
    assert!(matches!(
        view.attach_context(ContextRef {
            receipt: ReceiptId::new("packet.a-c").unwrap(),
            src: node("a"),
            dst: node("c"),
        }),
        Err(ViewError::LimitExceeded { axis, maximum })
            if axis == "context_refs" && maximum == 2
    ));
    assert_eq!(view.context().len(), 2);
    assert_eq!(view.frontier(), 1, "a refused handle cannot move the view");
}
