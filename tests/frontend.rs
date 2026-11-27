//! The automatic semantic frontend, exercised the way a harness calls it: hand
//! it a task, act on the compilation, resume with a formulation emission, and
//! read evidence and unresolved obligations back.

use compute_offload::contracts::EvidenceClass;
use compute_offload::executors::ExecutorRegistry;
use compute_offload::frontend::{
    self, CapabilityIndex, CapabilityMatch, Compilation, Frontend, FrontendError,
    OpportunityScorer, Stage, TaskState, UnresolvedReason,
};
use compute_offload::{OperationKind, OperationPlanner, PlannerConfig};
use serde_json::{json, Value};

fn registry() -> ExecutorRegistry {
    ExecutorRegistry::with_default_cpu_arms()
}

fn builtin() -> Frontend {
    Frontend::new(CapabilityIndex::builtin(&registry()))
}

fn planner() -> OperationPlanner {
    OperationPlanner::new(PlannerConfig::default())
}

const OVERLAP_TASK: &str = "Which customers appear in both the March list and the April list? \
    March: ana, ben, cy. April: ben, cy, dee.";

fn overlap_operation(id: &str) -> Value {
    json!({
        "operation_id": id,
        "kind": "set_intersection",
        "input_key": {"left": ["ana", "ben", "cy"], "right": ["ben", "cy", "dee"]}
    })
}

fn formulation(task: &TaskState) -> (frontend::FormulationRequest, frontend::FormulationState) {
    match builtin().compile(task).expect("compiles") {
        Compilation::NeedsFormulation { request, state, .. } => (*request, *state),
        other => panic!("expected a formulation request, got {other:?}"),
    }
}

#[test]
fn ordinary_conversation_passes_without_a_model_call() {
    let task = TaskState::new("t1", "Thanks, that makes sense. How was your weekend?");
    let Compilation::Pass { record } = builtin().compile(&task).expect("compiles") else {
        panic!("conversation must pass");
    };
    assert_eq!(record.decided_by, Stage::Retrieval);
    assert!(record.matches.is_empty());
    assert!(!record.record_hash.is_empty());
}

#[test]
fn an_explicit_operation_dag_lowers_deterministically_and_executes_to_evidence() {
    let task = TaskState::new("t2", "overlap of the two lists")
        .with_structured("operations", json!([overlap_operation("overlap")]));
    let compiled = builtin().compile(&task).expect("compiles");
    let Compilation::Ready {
        obligations,
        record,
    } = compiled.clone()
    else {
        panic!("explicit DAG must be ready, got {compiled:?}");
    };
    assert_eq!(record.decided_by, Stage::Structural);
    assert_eq!(builtin().compile(&task).expect("compiles"), compiled);

    let outcomes = frontend::execute(obligations, None, &planner(), &registry());
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
    assert_eq!(outcome.evidence.len(), 1);
    let evidence = &outcome.evidence[0];
    assert_eq!(evidence.operation_id, "overlap");
    assert!(evidence.handle.starts_with("offload:"));
    assert_eq!(evidence.classes, vec![EvidenceClass::ExactComputation]);
    assert_eq!(evidence.value["intersection"], json!(["ben", "cy"]));
}

#[test]
fn a_malformed_explicit_dag_is_reported_so_the_agent_can_fix_it() {
    let task = TaskState::new("t3", "x").with_structured(
        "operations",
        json!([{"operation_id": "a", "kind": "no_such_kind"}]),
    );
    assert!(matches!(
        builtin().compile(&task),
        Err(FrontendError::Lowering(_))
    ));
}

#[test]
fn a_retrieved_capability_requests_formulation_with_only_the_selected_schemas() {
    let task = TaskState::new("t4", OVERLAP_TASK);
    let (request, state) = formulation(&task);
    assert!(request
        .capabilities
        .contains(&OperationKind::SetIntersection));
    assert!(!request
        .capabilities
        .contains(&OperationKind::UnarySynthesis));
    assert!(request.prompt.contains("set_intersection"));
    assert!(!request.prompt.contains("unary_synthesis"));
    assert!(request.prompt.contains(OVERLAP_TASK));
    let kinds =
        &request.output_schema["properties"]["operations"]["items"]["properties"]["kind"]["enum"];
    let kinds: Vec<&str> = kinds
        .as_array()
        .expect("kind enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(kinds.contains(&"set_intersection"));
    assert!(kinds.contains(&"neural_synthesis"));
    assert!(!kinds.contains(&"unary_synthesis"));
    assert_eq!(state.task.text, OVERLAP_TASK);
}

#[test]
fn resuming_with_an_emission_validates_and_executes_it() {
    let task = TaskState::new("t5", OVERLAP_TASK);
    let (_, state) = formulation(&task);
    let emission = json!({
        "objective": "customers present in both months",
        "assumptions": ["names are exact identifiers"],
        "ambiguities": [],
        "acceptance": ["every listed customer is in both lists"],
        "operations": [overlap_operation("both-months")]
    });
    let Compilation::Ready {
        obligations,
        record,
    } = builtin().resume(&state, &emission).expect("resumes")
    else {
        panic!("emission must be ready");
    };
    assert_eq!(record.decided_by, Stage::Formulation);
    let grounding = &obligations[0].grounding;
    assert_eq!(grounding.objective, OVERLAP_TASK);
    assert_eq!(
        grounding.interpretation.as_deref(),
        Some("customers present in both months")
    );
    assert_eq!(grounding.assumptions, vec!["names are exact identifiers"]);
    assert_eq!(
        grounding.acceptance,
        vec!["every listed customer is in both lists"]
    );

    let outcomes = frontend::execute(obligations, None, &planner(), &registry());
    assert_eq!(
        outcomes[0].evidence[0].value["intersection"],
        json!(["ben", "cy"])
    );
}

#[test]
fn an_emission_naming_an_unselected_kind_is_refused() {
    let task = TaskState::new("t6", OVERLAP_TASK);
    let (_, state) = formulation(&task);
    let emission = json!({"operations": [{"operation_id": "u", "kind": "unary_synthesis"}]});
    assert!(matches!(
        builtin().resume(&state, &emission),
        Err(FrontendError::UnselectedKind { ref operation_id, .. }) if operation_id == "u"
    ));
}

#[test]
fn an_empty_emission_is_an_explicit_pass() {
    let task = TaskState::new("t7", OVERLAP_TASK);
    let (_, state) = formulation(&task);
    let Compilation::Pass { record } = builtin()
        .resume(&state, &json!({"operations": []}))
        .expect("resumes")
    else {
        panic!("empty emission must pass");
    };
    assert_eq!(record.decided_by, Stage::Formulation);
}

#[test]
fn a_tampered_formulation_state_is_refused() {
    let task = TaskState::new("t8", OVERLAP_TASK);
    let (_, mut state) = formulation(&task);
    state.task.text = "something the model was never asked".into();
    assert_eq!(
        builtin().resume(&state, &json!({"operations": []})),
        Err(FrontendError::IntegrityMismatch)
    );
}

#[test]
fn model_routed_and_failed_operations_are_unresolved_not_evidence() {
    let task = TaskState::new("t9", "explain and compute").with_structured(
        "operations",
        json!([
            {"operation_id": "explain", "kind": "neural_synthesis", "input_key": {"instruction": "explain"}},
            {"operation_id": "broken", "kind": "set_intersection", "input_key": {"left": "not a set"}}
        ]),
    );
    let Compilation::Ready { obligations, .. } = builtin().compile(&task).expect("compiles") else {
        panic!("explicit DAG must be ready");
    };
    let outcomes = frontend::execute(obligations, None, &planner(), &registry());
    let outcome = &outcomes[0];
    assert!(outcome.evidence.is_empty(), "{:?}", outcome.evidence);
    let reason = |id: &str| {
        &outcome
            .unresolved
            .iter()
            .find(|u| u.operation_id == id)
            .unwrap_or_else(|| panic!("{id} unresolved"))
            .reason
    };
    assert!(matches!(
        reason("explain"),
        UnresolvedReason::ModelRouted { .. }
    ));
    assert!(matches!(reason("broken"), UnresolvedReason::Failed { .. }));
}

#[test]
fn an_unavailable_capability_is_never_selected() {
    let frontend = Frontend::new(CapabilityIndex::builtin(&ExecutorRegistry::new()));
    let task = TaskState::new("t10", OVERLAP_TASK);
    let Compilation::Pass { record } = frontend.compile(&task).expect("compiles") else {
        panic!("nothing available must pass");
    };
    assert_eq!(record.decided_by, Stage::Retrieval);
}

struct Never;

impl OpportunityScorer for Never {
    fn score(&self, _: &TaskState, _: &[CapabilityMatch]) -> Option<f64> {
        Some(0.0)
    }
}

#[test]
fn a_learned_scorer_below_the_floor_passes_before_any_model_call() {
    let frontend = builtin().with_scorer(Box::new(Never));
    let Compilation::Pass { record } = frontend
        .compile(&TaskState::new("t11", OVERLAP_TASK))
        .expect("compiles")
    else {
        panic!("scorer must pass");
    };
    assert_eq!(record.decided_by, Stage::Learned);
    assert!(!record.matches.is_empty());
}

#[test]
fn every_operation_kind_has_one_descriptor() {
    let index = CapabilityIndex::builtin(&registry());
    for kind in frontend::ALL_KINDS {
        assert_eq!(
            index
                .descriptors()
                .iter()
                .filter(|d| d.kind == *kind)
                .count(),
            1,
            "{kind:?}"
        );
    }
}

#[test]
fn ordinary_requests_pass_and_exact_tasks_nominate_their_operator_first() {
    let frontend = builtin();
    for text in [
        "Thanks, that makes sense. How was your weekend?",
        "Can you rewrite this paragraph to sound friendlier?",
        "What do you think about the new design?",
        "Please review my pull request and leave comments",
        "Tell me a joke about cats",
        "I am feeling stressed about my exam tomorrow",
        "Summarize this article for me",
        "Help me plan my day",
    ] {
        assert!(
            matches!(
                frontend.compile(&TaskState::new("c", text)),
                Ok(Compilation::Pass { .. })
            ),
            "{text}"
        );
    }
    for (text, kind) in [
        (
            "Which customers appear in both lists? A: x, y. B: y, z.",
            OperationKind::SetIntersection,
        ),
        (
            "Pick the projects that maximize value within a budget of 10",
            OperationKind::ConstraintOptimize,
        ),
        (
            "Which modules are reachable from main given these import edges?",
            OperationKind::DatalogDerivation,
        ),
        (
            "Keep only the orders with total greater than 100",
            OperationKind::PredicateFilter,
        ),
        (
            "What is the shortest path from a to b in this graph?",
            OperationKind::GraphShortestPath,
        ),
        (
            "Schedule these five tasks across two engineers",
            OperationKind::ConstraintOptimize,
        ),
        (
            "How reliable is this source after 3 confirmations and 1 contradiction?",
            OperationKind::ProbabilisticReliability,
        ),
    ] {
        let compilation = frontend.compile(&TaskState::new("e", text)).unwrap();
        if kind == OperationKind::ConstraintOptimize && !cfg!(feature = "cp") {
            match compilation {
                Compilation::Pass { .. } => {}
                Compilation::NeedsFormulation { request, .. } => {
                    assert!(!request.capabilities.contains(&kind), "{text}");
                }
                Compilation::Ready { .. } => panic!("{text} supplied no operation inputs"),
            }
        } else {
            let Compilation::NeedsFormulation { request, .. } = compilation else {
                panic!("{text} must request formulation");
            };
            assert_eq!(request.capabilities[0], kind, "{text}");
        }
    }
}

/// Places descriptor text about links and one query word on the same axis,
/// and everything else orthogonal to it.
struct LinkAxis;

impl frontend::Embedder for LinkAxis {
    fn embed(&self, text: &str) -> Option<Vec<f32>> {
        let on_axis = text.contains("link prediction") || text.contains("befriend");
        Some(if on_axis {
            vec![1.0, 0.0]
        } else {
            vec![0.0, 1.0]
        })
    }
}

#[test]
fn an_embedder_nominates_a_capability_lexical_retrieval_misses() {
    let index = CapabilityIndex::builtin(&registry());
    let text = "would they befriend";
    let lexical = Frontend::new(CapabilityIndex::builtin(&registry()));
    assert!(matches!(
        lexical.compile(&TaskState::new("s", text)),
        Ok(Compilation::Pass { .. })
    ));
    let semantic = Frontend::new(index.with_embedder(Box::new(LinkAxis)));
    let Ok(Compilation::NeedsFormulation {
        request, record, ..
    }) = semantic.compile(&TaskState::new("s", text))
    else {
        panic!("the embedder must nominate");
    };
    assert_eq!(request.capabilities, vec![OperationKind::AdamicAdar]);
    assert_eq!(record.matches[0].semantic, Some(1.0));
}

#[test]
fn malformed_grounding_fields_are_named_so_the_model_can_correct_them() {
    let task = TaskState::new("g", OVERLAP_TASK);
    let (_, state) = formulation(&task);
    for (field, value) in [
        ("objective", json!(7)),
        ("assumptions", json!("one string")),
        ("acceptance", json!([1])),
    ] {
        let mut emission = json!({"operations": [overlap_operation("o")]});
        emission[field] = value;
        assert!(
            matches!(
                builtin().resume(&state, &emission),
                Err(FrontendError::InvalidGrounding { field: f, .. }) if f == field
            ),
            "{field}"
        );
    }
}

/// Lowers a host form the crate knows nothing about.
struct ConstantLowerer;

impl frontend::StructuralLowerer for ConstantLowerer {
    fn lower(&self, task: &TaskState) -> Option<Result<Vec<frontend::Obligation>, FrontendError>> {
        let sql = task.structured.get("sql")?;
        if sql.as_str() != Some("select 1") {
            return Some(Err(FrontendError::HostLowering {
                structure: "sql".into(),
                reason: "only select 1 is understood".into(),
            }));
        }
        Some(Ok(vec![frontend::Obligation {
            id: "host".into(),
            origin: Stage::Structural,
            grounding: frontend::Grounding {
                objective: task.text.clone(),
                ..Default::default()
            },
            operations: Vec::new(),
        }]))
    }
}

#[test]
fn a_host_lowerer_claims_its_own_structure() {
    let frontend = builtin().with_lowerer(Box::new(ConstantLowerer));
    let task = TaskState::new("h", "count the rows").with_structured("sql", json!("select 1"));
    let Ok(Compilation::Ready {
        obligations,
        record,
    }) = frontend.compile(&task)
    else {
        panic!("host structure must lower");
    };
    assert_eq!(obligations[0].id, "host");
    assert_eq!(record.decided_by, Stage::Structural);
}

#[test]
fn a_host_lowerer_reports_its_own_malformed_structure() {
    let frontend = builtin().with_lowerer(Box::new(ConstantLowerer));
    let task = TaskState::new("h", "count the rows").with_structured("sql", json!("selec"));
    let error = frontend
        .compile(&task)
        .expect_err("malformed host structure");
    assert_eq!(
        error.to_string(),
        "host structure 'sql' did not lower: only select 1 is understood"
    );
}

#[test]
fn the_policy_bounds_how_many_capabilities_formulation_sees() {
    let wide = frontend::DetectionPolicy {
        lexical_floor: 0.1,
        relative_floor: 0.0,
        max_capabilities: 1,
        ..Default::default()
    };
    let text = "What is the shortest path from a to b in this graph?";
    let Ok(Compilation::NeedsFormulation { request, .. }) = builtin()
        .with_policy(wide)
        .compile(&TaskState::new("p", text))
    else {
        panic!("must formulate");
    };
    assert_eq!(request.capabilities, vec![OperationKind::GraphShortestPath]);
}

fn runtime<'a>(
    planner: &'a OperationPlanner,
    registry: &'a ExecutorRegistry,
) -> frontend::Runtime<'a> {
    frontend::Runtime {
        snapshot: None,
        planner,
        registry,
    }
}

#[test]
fn offload_takes_a_task_to_its_next_step_in_one_call() {
    let (planner, registry) = (planner(), registry());
    let frontend = builtin();
    let chat = TaskState::new("o1", "Tell me a joke about cats");
    assert!(matches!(
        frontend.offload(&chat, &runtime(&planner, &registry)),
        Ok(frontend::Offload::Pass { .. })
    ));

    let explicit = TaskState::new("o2", "overlap")
        .with_structured("operations", json!([overlap_operation("overlap")]));
    let Ok(frontend::Offload::Executed { outcomes, .. }) =
        frontend.offload(&explicit, &runtime(&planner, &registry))
    else {
        panic!("explicit work must execute");
    };
    assert_eq!(
        outcomes[0].evidence[0].value["intersection"],
        json!(["ben", "cy"])
    );

    let loose = TaskState::new("o3", OVERLAP_TASK);
    let Ok(frontend::Offload::NeedsFormulation { state, .. }) =
        frontend.offload(&loose, &runtime(&planner, &registry))
    else {
        panic!("a loose task must ask for formulation");
    };
    let emission = json!({"operations": [overlap_operation("both")]});
    let Ok(frontend::Offload::Executed { outcomes, .. }) =
        frontend.offload_resume(&state, &emission, &runtime(&planner, &registry))
    else {
        panic!("the emission must execute");
    };
    assert_eq!(outcomes[0].evidence[0].operation_id, "both");
}

#[test]
fn rendered_context_cites_each_result_and_names_what_is_left_to_the_model() {
    let (planner, registry) = (planner(), registry());
    let task = TaskState::new("r", OVERLAP_TASK).with_structured(
        "operations",
        json!([
            overlap_operation("overlap"),
            {"operation_id": "explain", "kind": "neural_synthesis", "description": "explain the overlap"}
        ]),
    );
    let Ok(frontend::Offload::Executed { outcomes, .. }) =
        builtin().offload(&task, &runtime(&planner, &registry))
    else {
        panic!("must execute");
    };
    let context = frontend::render_context(&outcomes);
    let handle = &outcomes[0].evidence[0].handle;
    assert!(context.contains(handle.as_str()), "{context}");
    assert!(context.contains(r#"["ben","cy"]"#), "{context}");
    assert!(context.contains("exact_computation"), "{context}");
    assert!(context.contains("explain the overlap"), "{context}");
    assert!(context.contains(OVERLAP_TASK), "{context}");
}
