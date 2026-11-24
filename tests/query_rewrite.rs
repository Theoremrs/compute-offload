#![cfg(feature = "query-rewrite")]

// Public-entry tests for the explicit Rusty Red query adapter. Every case drives
// the pinned upstream engine through `compute_offload::query_rewrite`; nothing
// here reimplements a rewrite or reads a standalone operation as query IR.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use compute_offload::executors::execute_operations;
use compute_offload::query_rewrite::upstream::{
    execute_query, known_rule_ids, replay_query_proof, semantic_fingerprint, AccessMethod,
    AccessMethodRegistry, AccessMethodRow, AmResult, Cost, CostSnapshot, GraphStoreError,
    JoinBacking, JoinPlanPoint, LayerRegistry, Predicate, PredicateMode, QueryIr, QueryRelation,
    RankingRegistry, RegistryHandles, RelationalLens, ResolvedRow, RowChange, RowIdStream,
    ScalarValue,
};
use compute_offload::query_rewrite::{
    check_lowering, check_plan_shape, check_replay, classify_stop_reason, declared_scope, saturate,
    Assurance, LiveDependency, QueryRequest, Refusal, Region, SearchLimits, StopReason,
    BACKEND_REVISION, RULE_LIBRARY, UNVERIFIED_ALLOWANCES,
};
use compute_offload::{Operation, PlannerConfig};
use serde_json::json;

fn store() -> RelationalLens {
    let mut store = RelationalLens::new();
    for (id, age, name) in [
        ("row:a", 7, "alpha"),
        ("row:b", 7, "alpine"),
        ("row:c", 8, "beta"),
    ] {
        store
            .upsert_row(ResolvedRow::new(
                "items",
                id,
                BTreeMap::from([
                    ("age".to_string(), ScalarValue::I64(age)),
                    ("name".to_string(), ScalarValue::String(name.to_string())),
                ]),
            ))
            .expect("the fixture row is admitted");
    }
    // A real native scan is what stamps the access-method watermark.
    execute_query(
        &store,
        QueryIr {
            relations: vec![QueryRelation {
                alias: "i".to_string(),
                relation: "items".to_string(),
                predicates: Vec::new(),
            }],
            ..QueryIr::default()
        },
    )
    .expect("the fixture scan runs");
    store
}

fn layers() -> LayerRegistry {
    LayerRegistry::with_native_defaults()
}

fn handles<'a>(store: &'a RelationalLens, layers: &'a LayerRegistry) -> RegistryHandles<'a> {
    RegistryHandles {
        access_methods: store.access_methods(),
        ranking_methods: store.ranking_methods(),
        layers,
        current_graph_version: store
            .access_methods()
            .indexed_graph_version()
            .expect("the fixture scan marks the watermark current"),
    }
}

fn query() -> QueryIr {
    QueryIr {
        relations: vec![QueryRelation {
            alias: "i".to_string(),
            relation: "items".to_string(),
            predicates: vec![
                Predicate::Equals {
                    column: "age".to_string(),
                    value: ScalarValue::I64(7),
                },
                Predicate::Prefix {
                    column: "name".to_string(),
                    prefix: "al".to_string(),
                },
            ],
        }],
        limit: Some(10),
        ..QueryIr::default()
    }
}

fn request(limits: SearchLimits, query: QueryIr) -> QueryRequest {
    QueryRequest {
        query,
        graph_version: 0,
        expected_snapshot_ref: None,
        limits,
    }
}

fn admitted(store: &RelationalLens) -> QueryRequest {
    QueryRequest {
        graph_version: store
            .access_methods()
            .indexed_graph_version()
            .expect("the fixture watermark"),
        ..request(SearchLimits::default(), query())
    }
}

#[test]
fn real_engine_rewrites_an_explicit_query_under_authoritative_identity() {
    let store = store();
    let layers = layers();
    let request = admitted(&store);
    let rewrite = saturate(&request, &handles(&store, &layers)).expect("the pinned engine runs");

    // Registry and snapshot identity come from the live registries, not the caller.
    let captured = CostSnapshot::capture(
        &request.query,
        handles(&store, &layers).access_methods,
        handles(&store, &layers).ranking_methods,
        &layers,
    )
    .expect("the same registries capture a snapshot");
    assert_eq!(
        rewrite.identity.cost_snapshot_ref, captured.snapshot_ref,
        "the reported snapshot is the registry-derived cost model"
    );
    assert_eq!(rewrite.identity.graph_version, request.graph_version);
    assert_eq!(rewrite.identity.backend_revision, BACKEND_REVISION);
    assert_eq!(rewrite.identity.rule_library, RULE_LIBRARY);
    assert_eq!(
        rewrite.identity.input_term, rewrite.proof.input_term,
        "the bound input term is the engine input term"
    );

    // The search ran to a fixed point under the requested bounds and says so.
    assert_eq!(rewrite.search.limits, SearchLimits::default());
    assert_eq!(rewrite.search.stop_reason, StopReason::FixedPoint);
    assert!(rewrite.search.saturated);
    assert!(!rewrite.search.truncated);

    // The admitted library did work, and its own terms bound the rewrite steps.
    assert_eq!(rewrite.proof.library, RULE_LIBRARY);
    assert!(rewrite.proof.verified);
    assert!(!rewrite.proof.steps.is_empty());
    let rules = known_rule_ids();
    for step in &rewrite.proof.steps {
        assert!(
            rules.contains(&step.rule_id.as_str()),
            "rule {}",
            step.rule_id
        );
        assert_ne!(step.before_term, step.after_term);
    }
    assert_eq!(rewrite.proof.output_term, rewrite.extracted_term);

    // Assurance is a same-library check, never a certificate.
    assert_eq!(rewrite.assurance, Assurance::CheckedRewriteReplay);
    assert_eq!(
        serde_json::to_value(rewrite.assurance).unwrap(),
        json!("checked_rewrite_replay")
    );
    assert!(rewrite.replay.verified, "{:.?}", rewrite.replay);
    assert_eq!(rewrite.replay.terminal_term, rewrite.proof.output_term);
    assert_eq!(
        semantic_fingerprint(&rewrite.proof.input_term).unwrap(),
        semantic_fingerprint(&rewrite.proof.output_term).unwrap(),
        "the rewrite preserves the query's semantic fingerprint"
    );

    // Only the plan shape outside the rewrite region is untouched, and the
    // extracted term really differs from the declared one.
    let plan = &rewrite.rewritten;
    assert_eq!(plan.relations.len(), 1);
    assert_eq!(plan.relations[0].alias, "i");
    assert_eq!(plan.relations[0].relation, "items");
    assert_eq!(plan.joins, request.query.joins);
    assert_eq!(plan.projection, request.query.projection);
    assert_eq!(plan.fusion, request.query.fusion);
    assert_eq!(plan.semiring, request.query.semiring);
    assert_eq!(plan.limit, request.query.limit);
    assert_eq!(
        plan.pinned_graph_version,
        request.query.pinned_graph_version
    );
    assert_ne!(
        rewrite.extracted_term, rewrite.identity.input_term,
        "the admitted library produced a different term"
    );

    // Cheaper under the bound cost model, which is a proposal, not a measurement.
    assert!(rewrite.extracted_cost <= rewrite.input_cost);
    assert!(UNVERIFIED_ALLOWANCES.contains(&"measured runtime"));
}

#[test]
fn same_identity_and_registries_reproduce_the_same_plan() {
    let layers = layers();
    let mut terms = Vec::new();
    for _ in 0..2 {
        let store = store();
        let rewrite = saturate(&admitted(&store), &handles(&store, &layers)).unwrap();
        terms.push((rewrite.extracted_term, rewrite.identity.cost_snapshot_ref));
    }
    assert_eq!(terms[0], terms[1], "the rewrite is deterministic");
}

#[test]
fn bounded_search_reports_truncation_instead_of_a_fixed_point() {
    let store = store();
    let layers = layers();
    for (limits, reason, reported) in [
        (
            SearchLimits {
                node_limit: 100_000,
                iteration_limit: 1,
                time_limit_ms: 1_000,
            },
            StopReason::IterationLimit,
            "IterationLimit(1)",
        ),
        (
            SearchLimits {
                node_limit: 1,
                iteration_limit: 20,
                time_limit_ms: 1_000,
            },
            StopReason::NodeLimit,
            "NodeLimit(",
        ),
    ] {
        let request = QueryRequest {
            limits,
            ..admitted(&store)
        };
        let rewrite =
            saturate(&request, &handles(&store, &layers)).expect("a bounded search still runs");

        assert_eq!(rewrite.search.limits, request.limits);
        assert_eq!(rewrite.search.stop_reason, reason);
        assert!(!rewrite.search.saturated, "{reason:?} is not a fixed point");
        assert!(rewrite.search.truncated);
        // The runner's own wording is carried through, with its bound data.
        assert!(
            rewrite.proof.runner_stop_reason.starts_with(reported),
            "{} does not report {reported:?}",
            rewrite.proof.runner_stop_reason
        );
        assert_eq!(rewrite.assurance, Assurance::CheckedRewriteReplay);
        assert!(
            rewrite.replay.verified,
            "a bounded candidate is still checked by the admitted library"
        );
        assert_eq!(
            semantic_fingerprint(&rewrite.proof.input_term).unwrap(),
            semantic_fingerprint(&rewrite.proof.output_term).unwrap()
        );
    }
}

#[test]
fn the_revalidation_gates_refuse_what_they_cannot_account_for() {
    // Forged inputs, so the two public re-validation gates are covered by more
    // than the happy path that saturate already exercises. `check_lowering` does
    // not judge whether a snapshot ref is *authoritative* - only the registries
    // can, and that is `saturate`'s identity gate. What this gate catches is a
    // term the pinned lowering cannot carry in both directions.
    let declared = query();
    let registry = AccessMethodRegistry::with_native_defaults();
    registry.mark_current(7);
    let snapshot = CostSnapshot::capture(&declared, &registry, &RankingRegistry::new(), &layers())
        .expect("the declared shape captures");
    let term =
        check_lowering(&declared, 7, &snapshot.snapshot_ref).expect("the declared shape lowers");
    assert!(term.starts_with("(query "), "{term}");

    // A rank predicate over several layers has no defined lowering, so it cannot
    // be encoded and decoded as one term. Refusing beats planning a guess.
    let multi_layer = QueryIr {
        relations: vec![QueryRelation {
            alias: "e".to_string(),
            relation: "items".to_string(),
            predicates: vec![Predicate::Expand {
                from: "row:a".to_string(),
                layers: vec!["temporal".into(), "authority".into()],
                dir: compute_offload::query_rewrite::upstream::Direction::Out,
                mode: PredicateMode::Rank,
            }],
        }],
        ..QueryIr::default()
    };
    match check_lowering(&multi_layer, 7, &snapshot.snapshot_ref) {
        Err(Refusal::Lowering { detail }) => {
            assert!(detail.contains("rank mode requires"), "{detail}")
        }
        other => panic!("multi-layer rank must refuse -> {other:?}"),
    }

    // Every part of the plan outside the admitted region is checked.
    let mut relations = declared.relations.clone();
    relations[0].predicates.truncate(1);
    for (field, plan) in [
        (
            "relation count",
            QueryIr {
                relations: Vec::new(),
                ..declared.clone()
            },
        ),
        (
            "relation identity",
            QueryIr {
                relations: vec![QueryRelation {
                    alias: "other".to_string(),
                    ..declared.relations[0].clone()
                }],
                ..declared.clone()
            },
        ),
        (
            "limit",
            QueryIr {
                relations: relations.clone(),
                limit: Some(999),
                ..declared.clone()
            },
        ),
        (
            "pinned_graph_version",
            QueryIr {
                relations: relations.clone(),
                pinned_graph_version: Some(4),
                ..declared.clone()
            },
        ),
        (
            "projection",
            QueryIr {
                relations: relations.clone(),
                projection: vec![compute_offload::query_rewrite::upstream::Projection {
                    alias: "i".to_string(),
                    column: "name".to_string(),
                }],
                ..declared.clone()
            },
        ),
    ] {
        match check_plan_shape(&declared, &plan) {
            Err(Refusal::Shape { detail }) => {
                assert!(detail.starts_with(field), "{field}: {detail}")
            }
            other => panic!("{field} must refuse -> {other:?}"),
        }
    }

    // A live scorer that the declared query never asked for is outside the
    // region, even when everything else matches.
    let scored = QueryIr {
        relations: vec![QueryRelation {
            alias: "i".to_string(),
            relation: "items".to_string(),
            predicates: vec![
                Predicate::Knn {
                    column: "vector".to_string(),
                    query: vec![0.0, 1.0],
                    k: 2,
                },
                declared.relations[0].predicates[0].clone(),
            ],
        }],
        ..declared.clone()
    };
    match check_plan_shape(&declared, &scored) {
        Err(Refusal::Shape { detail }) => assert!(detail.contains("live scorer call"), "{detail}"),
        other => panic!("injected scorer must refuse -> {other:?}"),
    }

    // The declared query itself passes.
    check_plan_shape(&declared, &declared).expect("an unchanged plan is inside the region");
}

#[test]
fn the_declared_admitted_surface_matches_the_pinned_lowering() {
    // CO-EQ-01 asks the adapter to declare its admitted IR. This sweeps every
    // predicate and plan shape the probe identified, and pins what the adapter
    // actually does with each: the lowering must round-trip, and saturation must
    // either return a checked plan or refuse for a nameable reason. A future
    // upstream lowering that drops a field breaks here rather than quietly
    // planning a term that is not the caller's request.
    use compute_offload::query_rewrite::upstream as u;
    let rel = |preds: Vec<Predicate>| QueryIr {
        relations: vec![QueryRelation {
            alias: "i".to_string(),
            relation: "items".to_string(),
            predicates: preds,
        }],
        ..QueryIr::default()
    };
    let text = |mode| Predicate::TextMatch {
        column: "name".to_string(),
        query: "al".to_string(),
        mode,
    };
    let expand = |layers: &[&str]| {
        rel(vec![Predicate::Expand {
            from: "row:a".to_string(),
            layers: layers.iter().map(|layer| (*layer).into()).collect(),
            dir: u::Direction::Out,
            mode: PredicateMode::Filter,
        }])
    };
    let equals = || Predicate::Equals {
        column: "age".to_string(),
        value: ScalarValue::I64(7),
    };
    let bound = u::ScalarBound::Included(ScalarValue::I64(7));
    let shapes = [
        (
            "two filters",
            query(),
            Some(vec![
                Region::SetAlgebra,
                Region::PredicateAlgebra,
                Region::TopKAlgebra,
            ]),
        ),
        (
            "geowithin with live index address",
            rel(vec![Predicate::GeoWithin {
                column: "place".to_string(),
                region: u::RegionRef::Bbox {
                    min_lat: 0.0,
                    min_lon: 0.0,
                    max_lat: 1.0,
                    max_lon: 1.0,
                },
                lat_property: Some("lat".to_string()),
                lon_property: Some("lon".to_string()),
                label: Some("poi".to_string()),
            }]),
            Some(vec![]),
        ),
        (
            "time range",
            rel(vec![Predicate::TimeRange {
                column: "t".to_string(),
                lo_ms: 1,
                hi_ms: 9,
            }]),
            Some(vec![]),
        ),
        (
            "text match filter",
            rel(vec![text(PredicateMode::Filter)]),
            Some(vec![]),
        ),
        (
            "text match rank",
            rel(vec![text(PredicateMode::Rank)]),
            Some(vec![Region::TopKAlgebra]),
        ),
        (
            "expand rank single layer",
            rel(vec![Predicate::Expand {
                from: "row:a".to_string(),
                layers: vec!["temporal".into()],
                dir: u::Direction::Out,
                mode: PredicateMode::Rank,
            }]),
            Some(vec![Region::LayerAlgebra, Region::TopKAlgebra]),
        ),
        (
            "weighted fusion naming a live ranker",
            QueryIr {
                fusion: u::FusionPolicy::Weighted {
                    weights: BTreeMap::from([("text_rank".to_string(), 0.5)]),
                },
                ..rel(vec![text(PredicateMode::Rank)])
            },
            Some(vec![Region::TopKAlgebra]),
        ),
        (
            "provenance semiring",
            QueryIr {
                semiring: Some(u::ProvenanceSemiringKind::Boolean),
                ..rel(vec![])
            },
            Some(vec![]),
        ),
        (
            "asof join",
            QueryIr {
                relations: vec![
                    QueryRelation {
                        alias: "a".to_string(),
                        relation: "items".to_string(),
                        predicates: vec![],
                    },
                    QueryRelation {
                        alias: "b".to_string(),
                        relation: "items".to_string(),
                        predicates: vec![],
                    },
                ],
                joins: vec![u::JoinPredicate {
                    left_alias: "a".to_string(),
                    left_column: "t".to_string(),
                    right_alias: "b".to_string(),
                    right_column: "t".to_string(),
                    kind: u::JoinKind::Asof,
                }],
                ..QueryIr::default()
            },
            Some(vec![Region::SetAlgebra]),
        ),
        (
            "pinned revision",
            QueryIr {
                pinned_graph_version: Some(5),
                ..rel(vec![])
            },
            Some(vec![]),
        ),
        ("unbounded scan", rel(vec![]), Some(vec![])),
        (
            "repeated predicate",
            rel(vec![equals(), equals()]),
            Some(vec![Region::SetAlgebra, Region::PredicateAlgebra]),
        ),
        (
            "join and projection",
            QueryIr {
                relations: vec![
                    QueryRelation {
                        alias: "a".to_string(),
                        relation: "items".to_string(),
                        predicates: vec![equals()],
                    },
                    QueryRelation {
                        alias: "b".to_string(),
                        relation: "items".to_string(),
                        predicates: vec![Predicate::Prefix {
                            column: "name".to_string(),
                            prefix: "al".to_string(),
                        }],
                    },
                ],
                joins: vec![u::JoinPredicate {
                    left_alias: "a".to_string(),
                    left_column: "age".to_string(),
                    right_alias: "b".to_string(),
                    right_column: "age".to_string(),
                    ..Default::default()
                }],
                projection: vec![u::Projection {
                    alias: "a".to_string(),
                    column: "name".to_string(),
                }],
                ..QueryIr::default()
            },
            Some(vec![Region::SetAlgebra, Region::PredicateAlgebra]),
        ),
        (
            "sorted expand layers",
            expand(&["authority", "temporal"]),
            Some(vec![Region::SetAlgebra, Region::LayerAlgebra]),
        ),
        (
            "unsorted expand layers",
            expand(&["temporal", "authority"]),
            Some(vec![Region::SetAlgebra, Region::LayerAlgebra]),
        ),
        (
            "degenerate range",
            rel(vec![Predicate::Range {
                column: "age".to_string(),
                lo: bound.clone(),
                hi: bound.clone(),
            }]),
            Some(vec![Region::PredicateAlgebra]),
        ),
        // Shapes the pinned lowering cannot carry, so no plan is produced.
        (
            "multi-layer rank",
            rel(vec![Predicate::Expand {
                from: "row:a".to_string(),
                layers: vec!["temporal".into(), "authority".into()],
                dir: u::Direction::Out,
                mode: PredicateMode::Rank,
            }]),
            None,
        ),
        (
            "weighted fusion naming an absent ranker",
            QueryIr {
                fusion: u::FusionPolicy::Weighted {
                    weights: BTreeMap::from([("trigram".to_string(), 0.5)]),
                },
                ..rel(vec![text(PredicateMode::Rank)])
            },
            None,
        ),
        ("no relations", QueryIr::default(), None),
    ];
    let layers = layers();
    for (name, shape, admitted) in shapes {
        let registry = AccessMethodRegistry::with_native_defaults();
        registry.mark_current(7);
        let ranking = RankingRegistry::with_native_defaults();
        let handles = RegistryHandles {
            access_methods: &registry,
            ranking_methods: &ranking,
            layers: &layers,
            current_graph_version: 7,
        };
        let snapshot = CostSnapshot::capture(&shape, &registry, &ranking, &layers)
            .unwrap_or_else(|error| panic!("{name}: capture refused {}", error.code));
        let lowered = check_lowering(&shape, 7, &snapshot.snapshot_ref);
        let request = QueryRequest {
            query: shape.clone(),
            graph_version: 7,
            expected_snapshot_ref: Some(snapshot.snapshot_ref.clone()),
            limits: SearchLimits::default(),
        };
        let (Some(expected_regions), Ok(term)) = (admitted, &lowered) else {
            // A shape outside the admitted surface must refuse under one of the
            // two gates, and must not report a plan.
            assert!(
                matches!(
                    lowered,
                    Err(Refusal::Lowering { .. } | Refusal::Request { .. })
                ),
                "{name}: expected a lowering or request refusal, got {lowered:?}"
            );
            match saturate(&request, &handles) {
                Err(Refusal::Lowering { .. } | Refusal::Request { .. }) => {}
                other => panic!("{name}: must refuse, got {other:?}"),
            }
            continue;
        };
        assert!(term.starts_with("(query "), "{name}: {term}");
        let rewrite = saturate(&request, &handles)
            .unwrap_or_else(|refusal| panic!("{name}: saturate refused {refusal:?}"));
        assert_eq!(rewrite.declared, shape, "{name}");
        assert_eq!(
            rewrite.identity.cost_snapshot_ref, snapshot.snapshot_ref,
            "{name}"
        );
        assert!(
            rewrite.search.saturated,
            "{name}: {:?}",
            rewrite.search.stop_reason
        );
        assert_eq!(rewrite.scope.admitted_regions, expected_regions, "{name}");
        check_plan_shape(&rewrite.declared, &rewrite.rewritten).expect("shape preserved");
        assert_eq!(
            semantic_fingerprint(&rewrite.proof.input_term).unwrap(),
            semantic_fingerprint(&rewrite.proof.output_term).unwrap(),
            "{name}"
        );
    }
}

#[test]
fn stop_reason_classification_pins_the_runner_wording() {
    for (reported, reason) in [
        ("Saturated", StopReason::FixedPoint),
        ("IterationLimit(1)", StopReason::IterationLimit),
        ("IterationLimit(20)", StopReason::IterationLimit),
        ("NodeLimit(100000)", StopReason::NodeLimit),
        ("TimeLimit(1)", StopReason::TimeLimit),
    ] {
        assert_eq!(
            classify_stop_reason(reported).unwrap(),
            reason,
            "{reported}"
        );
    }
    // An unclassified reason is refused, so a truncated search can never be
    // relabelled a fixed point by an upstream change this slice did not review.
    for reported in ["Other(\"halt\")", "EmptyRuleset", "", "Saturated-ish"] {
        match classify_stop_reason(reported) {
            Err(Refusal::Unreported { reason }) => assert_eq!(reason, reported),
            other => panic!("{reported} -> {other:?}"),
        }
    }
}

#[test]
fn search_allowances_outside_the_adapter_bounds_are_refused_before_the_engine() {
    let store = store();
    let layers = layers();
    for limits in [
        SearchLimits {
            node_limit: 0,
            iteration_limit: 4,
            time_limit_ms: 1_000,
        },
        SearchLimits {
            node_limit: 100_000,
            iteration_limit: 0,
            time_limit_ms: 1_000,
        },
        // Zero means "no time limit" to the pinned runner, which the adapter
        // cannot report as bounded.
        SearchLimits {
            node_limit: 100_000,
            iteration_limit: 4,
            time_limit_ms: 0,
        },
        SearchLimits {
            node_limit: 1 << 30,
            iteration_limit: 4,
            time_limit_ms: 1_000,
        },
        SearchLimits {
            node_limit: 100_000,
            iteration_limit: 1_000,
            time_limit_ms: 1_000,
        },
        SearchLimits {
            node_limit: 100_000,
            iteration_limit: 4,
            time_limit_ms: 60_000,
        },
    ] {
        let request = QueryRequest {
            limits,
            ..admitted(&store)
        };
        let refusal = saturate(&request, &handles(&store, &layers))
            .err()
            .unwrap_or_else(|| panic!("{limits:?} must be refused"));
        assert!(
            matches!(refusal, Refusal::Request { .. }),
            "{limits:?} -> {refusal:?}"
        );
    }
}

#[test]
fn stale_or_mismatched_registry_identity_refuses_before_any_plan() {
    let layers = layers();
    let ranking = RankingRegistry::new();
    let registry = AccessMethodRegistry::with_native_defaults();
    let bare = |advertised: u64| RegistryHandles {
        access_methods: &registry,
        ranking_methods: &ranking,
        layers: &layers,
        current_graph_version: advertised,
    };

    // No watermark: there is no current index to plan against.
    let refusal = saturate(&request(SearchLimits::default(), query()), &bare(1)).unwrap_err();
    let Refusal::Identity {
        registry_version, ..
    } = refusal
    else {
        panic!("unindexed registry -> {refusal:?}");
    };
    assert_eq!(registry_version, None);

    // The requested revision disagrees with the live watermark.
    registry.mark_current(7);
    let mismatch = QueryRequest {
        graph_version: 8,
        ..request(SearchLimits::default(), query())
    };
    let refusal = saturate(&mismatch, &bare(7)).unwrap_err();
    let Refusal::Identity {
        registry_version,
        requested_version,
        ..
    } = refusal
    else {
        panic!("watermark mismatch -> {refusal:?}");
    };
    assert_eq!(registry_version, Some(7));
    assert_eq!(requested_version, 8);

    // The handles themselves may advertise an older revision than the registry
    // they carry, which is also a refused identity.
    let stale_handles = QueryRequest {
        graph_version: 7,
        ..request(SearchLimits::default(), query())
    };
    let refusal = saturate(&stale_handles, &bare(6)).unwrap_err();
    let Refusal::Identity { error, .. } = refusal else {
        panic!("handle revision mismatch -> {refusal:?}");
    };
    assert!(error.contains("registry handles advertise"), "{error}");

    // A snapshot pinned to an older revision is rejected instead of reused.
    let pinned = CostSnapshot::capture(&query(), &registry, &ranking, &layers).unwrap();
    assert_eq!(pinned.indexed_graph_version, 7);
    registry.mark_current(8);
    let stale = QueryRequest {
        graph_version: 8,
        expected_snapshot_ref: Some(pinned.snapshot_ref.clone()),
        ..request(SearchLimits::default(), query())
    };
    let refusal = saturate(&stale, &bare(8)).unwrap_err();
    let Refusal::Identity { error, .. } = refusal else {
        panic!("stale snapshot -> {refusal:?}");
    };
    assert!(error.contains("expected cost snapshot"), "{error}");

    // A live store still answers for its own current identity.
    let store = store();
    let rewrite = saturate(&admitted(&store), &handles(&store, &layers)).unwrap();
    assert!(rewrite.search.saturated);
}

#[test]
fn a_watermark_that_moved_past_the_handle_revision_refuses() {
    // The handles advertise revision 7 and the request agrees, but the registry
    // behind them has been rebuilt to 9. Only the watermark check sees this, so
    // the plan must refuse rather than quote a snapshot of a newer index.
    let layers = layers();
    let registry = AccessMethodRegistry::with_native_defaults();
    registry.mark_current(9);
    let handles = RegistryHandles {
        access_methods: &registry,
        ranking_methods: &RankingRegistry::new(),
        layers: &layers,
        current_graph_version: 7,
    };
    let request = QueryRequest {
        graph_version: 7,
        ..request(SearchLimits::default(), query())
    };
    let refusal = saturate(&request, &handles).unwrap_err();
    let Refusal::Identity {
        registry_version,
        requested_version,
        error,
    } = refusal
    else {
        panic!("moved watermark -> {refusal:?}");
    };
    assert_eq!(registry_version, Some(9));
    assert_eq!(requested_version, 7);
    assert!(
        error.contains("access-method watermark is Some(9)"),
        "{error}"
    );
}

/// A native access method whose cost estimate advances once per complete
/// snapshot capture, without any graph write. The watermark therefore never
/// moves, which is the drift the pinned revision check cannot see and the
/// adapter's re-capture must.
#[derive(Default)]
struct DriftState {
    calls: AtomicUsize,
    per_capture: AtomicUsize,
}

struct DriftingCost {
    state: std::sync::Arc<DriftState>,
}

impl DriftingCost {
    /// Returns the method and a handle the test keeps, so it can observe calls
    /// after the registry owns the method.
    fn new() -> (Self, std::sync::Arc<DriftState>) {
        let state = std::sync::Arc::new(DriftState::default());
        (
            Self {
                state: std::sync::Arc::clone(&state),
            },
            state,
        )
    }

    /// Learns how many `cost` invocations one capture makes, so drift is keyed
    /// to whole captures rather than a hard-coded count.
    fn calibrate(state: &DriftState, registry: &AccessMethodRegistry, layers: &LayerRegistry) {
        let probe = CostSnapshot::capture(&query(), registry, &RankingRegistry::new(), layers);
        let calls = state.calls.swap(0, Ordering::SeqCst);
        assert!(
            probe.is_ok() && calls > 0,
            "a capture must consult the method"
        );
        state.per_capture.store(calls, Ordering::SeqCst);
    }
}

impl AccessMethod for DriftingCost {
    fn name(&self) -> &'static str {
        "drifting-cost"
    }

    fn supports(&self, relation: &str, predicate: &Predicate) -> bool {
        relation == "items" && !matches!(predicate, Predicate::Expand { .. })
    }

    fn cost(&self, relation: &str, predicate: &Predicate) -> Option<Cost> {
        if !self.supports(relation, predicate) {
            return None;
        }
        let per_capture = self.state.per_capture.load(Ordering::SeqCst).max(1);
        let capture = self.state.calls.fetch_add(1, Ordering::SeqCst) / per_capture;
        // One distinct estimate per capture, so consecutive captures differ in
        // content while the graph revision stays put.
        Some(Cost::new(1.0, capture as f64))
    }

    fn scan(&self, _relation: &str, predicate: &Predicate) -> AmResult<RowIdStream> {
        Err(GraphStoreError::new(
            "drifting_cost_method_reads_nothing",
            format!("this method prices {} only", predicate.kind_name()),
        ))
    }

    fn rebuild_from_graph_rows(&self, _rows: &[AccessMethodRow]) -> AmResult<()> {
        Ok(())
    }

    fn on_write(&self, _change: &RowChange) -> AmResult<()> {
        Ok(())
    }
}

#[test]
fn cost_content_that_drifts_during_the_search_without_a_new_revision_refuses() {
    let layers = layers();
    let (method, state) = DriftingCost::new();
    let mut registry = AccessMethodRegistry::new();
    registry.register(method);
    // Registering invalidates the watermark, so the revision is stamped after it.
    registry.mark_current(7);
    let handles = RegistryHandles {
        access_methods: &registry,
        ranking_methods: &RankingRegistry::new(),
        layers: &layers,
        current_graph_version: 7,
    };
    DriftingCost::calibrate(&state, &registry, &layers);

    // Same revision before and after, different cost content in between.
    let request = QueryRequest {
        graph_version: 7,
        ..request(SearchLimits::default(), query())
    };
    let refusal = saturate(&request, &handles).unwrap_err();
    let Refusal::Invariant { what, detail } = refusal else {
        panic!("drifting cost model -> {refusal:?}");
    };
    assert_eq!(what, "cost_snapshot_stable");
    assert!(
        detail.starts_with("cost model moved during the search: "),
        "{detail}"
    );
}

#[test]
fn the_adapter_refuses_plan_fields_the_pinned_lowering_resets() {
    let store = store();
    let layers = layers();
    let cases: [(QueryIr, &str); 5] = [
        (
            QueryIr {
                join_plan_point: JoinPlanPoint::Generic,
                ..query()
            },
            "join_plan_point",
        ),
        (
            QueryIr {
                join_backing: JoinBacking::Mask,
                ..query()
            },
            "join_backing",
        ),
        (
            QueryIr {
                join_candidate: Some("native-hash-join".to_string()),
                ..query()
            },
            "join_candidate",
        ),
        (
            QueryIr {
                join_steering_reason: Some("observed".to_string()),
                ..query()
            },
            "join_steering_reason",
        ),
        (
            QueryIr {
                join_observation_count: Some(3),
                ..query()
            },
            "join_observation_count",
        ),
    ];
    for (query, field) in cases {
        let request = QueryRequest {
            query,
            ..admitted(&store)
        };
        let refusal = saturate(&request, &handles(&store, &layers))
            .err()
            .unwrap_or_else(|| panic!("{field} must be refused"));
        match refusal {
            Refusal::Unsupported {
                field: found,
                reason,
            } => {
                assert_eq!(found, field, "{reason}");
                assert!(reason.contains("reset"), "{field}: {reason}");
            }
            other => panic!("{field} -> {other:?}"),
        }
    }
}

#[test]
fn a_standalone_operation_is_never_read_as_query_ir() {
    // Operation and operation-DAG shapes are not query requests.
    for input in [
        json!({
            "operation_id": "rewrite",
            "kind": "equality_rewrite",
            "input_key": {"profile": "i64_add_zero_v1"},
            "candidates": [{"executor": "expensive_model", "cost": {}}]
        }),
        json!({
            "operations": [
                {"operation_id": "a", "kind": "datalog", "input_key": {}, "candidates": []},
                {"operation_id": "b", "kind": "predicate_filter", "input_key": {}, "candidates": []}
            ],
            "edges": [{"from": "a", "to": "b"}]
        }),
        json!({
            "graph": {"nodes": ["row:a", "row:b"], "edges": []},
            "relations": [{"alias": "i", "relation": "items"}]
        }),
    ] {
        let refusal = match QueryRequest::parse(&input) {
            Err(refusal) => refusal,
            Ok(parsed) => saturate(
                &QueryRequest {
                    graph_version: 1,
                    ..parsed.clone()
                },
                &RegistryHandles {
                    access_methods: &AccessMethodRegistry::with_native_defaults(),
                    ranking_methods: &RankingRegistry::new(),
                    layers: &layers(),
                    current_graph_version: 1,
                },
            )
            .err()
            .unwrap_or_else(|| panic!("{input} must not produce a plan: {parsed:?}")),
        };
        assert!(
            matches!(refusal, Refusal::Request { .. }),
            "{input} -> {refusal:?}"
        );
    }

    // The reverse direction also refuses: the shipped equality operation cannot
    // be handed query IR, so neither route borrows the other's input.
    let request = serde_json::to_value(request(SearchLimits::default(), query())).unwrap();
    let operation: Operation = serde_json::from_value(json!({
        "operation_id": "rewrite",
        "kind": "equality_rewrite",
        "input_key": request,
        "candidates": [{"executor": "expensive_model", "cost": {}}]
    }))
    .expect("the public operation kind is recognized");
    let run = execute_operations(vec![operation], None, PlannerConfig::default());
    assert_eq!(run.receipts[0].output["status"], "invalid_input");
    assert!(run.receipts[0].output.get("plan").is_none());
}

#[test]
fn checked_replay_uses_the_declared_library_version() {
    let store = store();
    let layers = layers();
    let rewrite = saturate(&admitted(&store), &handles(&store, &layers)).unwrap();

    // Same library, same pinned engine: the adapter's independent recheck agrees
    // with the engine's own replay.
    assert!(check_replay(&rewrite.proof).unwrap().verified);
    assert!(replay_query_proof(&rewrite.proof).verified);

    // A proof labelled with another library version is not replayed here.
    let mut mislabelled = rewrite.proof.clone();
    mislabelled.library = "query-rewrite-library-v0".to_string();
    match check_replay(&mislabelled) {
        Err(Refusal::Library {
            installed,
            declared,
        }) => {
            assert_eq!(installed, RULE_LIBRARY);
            assert_eq!(declared, "query-rewrite-library-v0");
        }
        other => panic!("mismatched library version -> {other:?}"),
    }

    // Tampering is reported by the check, and cannot become a verified result.
    let mut unknown_rule = rewrite.proof.clone();
    unknown_rule.steps[0].rule_id = "unknown-rule".to_string();
    let report = check_replay(&unknown_rule).unwrap();
    assert!(!report.verified);
    assert!(
        report.message.contains("unknown-rule"),
        "{}",
        report.message
    );

    let mut forged_output = rewrite.proof.clone();
    forged_output.output_term = "layers-empty".to_string();
    assert!(!check_replay(&forged_output).unwrap().verified);
}

#[test]
fn live_scorer_dependences_are_declared_and_never_reordered() {
    let store = store();
    let layers = layers();

    let plain = declared_scope(&query());
    assert!(plain.live_dependencies.is_empty());
    assert!(plain.admitted_regions.contains(&Region::PredicateAlgebra));

    // A learned scorer stays a live boundary; the rewrite may reorder the set
    // operands feeding it, but cannot change the scorer call itself.
    let scored = QueryIr {
        relations: vec![QueryRelation {
            alias: "i".to_string(),
            relation: "items".to_string(),
            predicates: vec![
                Predicate::Knn {
                    column: "vector".to_string(),
                    query: vec![0.0, 1.0],
                    k: 2,
                },
                Predicate::Equals {
                    column: "age".to_string(),
                    value: ScalarValue::I64(7),
                },
                Predicate::Prefix {
                    column: "name".to_string(),
                    prefix: "al".to_string(),
                },
            ],
        }],
        ..QueryIr::default()
    };
    let scope = declared_scope(&scored);
    assert_eq!(scope.live_dependencies, vec![LiveDependency::RankingScorer]);
    for boundary in ["ranker determinism", "bag/order/tie behaviour", "memory"] {
        assert!(
            scope.unverified.contains(&boundary),
            "{boundary}: {:?}",
            scope.unverified
        );
    }

    let mut dropped = scored.clone();
    dropped.relations[0].predicates.remove(0);
    assert!(check_plan_shape(&scored, &dropped).is_err());
    let mut duplicated = scored.clone();
    duplicated.relations[0]
        .predicates
        .push(scored.relations[0].predicates[0].clone());
    assert!(check_plan_shape(&scored, &duplicated).is_err());

    let request = QueryRequest {
        query: scored.clone(),
        ..admitted(&store)
    };
    let rewrite = saturate(&request, &handles(&store, &layers)).expect("a scored query routes");
    let plan = &rewrite.rewritten;
    let scorers = |plan: &QueryIr| {
        plan.relations[0]
            .predicates
            .iter()
            .filter(|predicate| matches!(predicate, Predicate::Knn { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        scorers(plan),
        scorers(&request.query),
        "the semantic call is passed through unchanged"
    );
    assert_eq!(rewrite.identity.rule_library, RULE_LIBRARY);
    assert!(rewrite.replay.verified);
    assert!(UNVERIFIED_ALLOWANCES.contains(&"memory"));
}
