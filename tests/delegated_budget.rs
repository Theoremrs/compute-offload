//! CO-RUN-04 acceptance (T10/T15): recursive budgets and capabilities.
//!
//! Every case drives one [`DelegationTree`] over one shared [`BudgetLedger`] and
//! asserts that a bound declared at the root still refuses work after the tree
//! has grown, that a child may only narrow a bound, and that the axes the ledger
//! owns (money, calls) stay cumulative across the whole tree.

use std::collections::BTreeSet;
use std::sync::Arc;

use compute_offload::budget::{
    BudgetError, BudgetLedger, BudgetLimits, ReservationState, SpendKind,
};
use compute_offload::budget_tree::{AttemptHandle, SettleError};
use compute_offload::budget_tree::{
    AttemptSpec, DelegateError, DelegationTree, DispatchError, LimitAxis, ScopeLimits,
    ScopeRequest, Settlement, ShiftedClock, TreeLimits, MAX_SCOPE_COUNT,
};
use compute_offload::executors::ExecutionReceipt;
use compute_offload::{CostEstimate, ExecutorKind, Operation, OperationKind};
use serde_json::{json, Value};

fn prompts(tokens: f64) -> CostEstimate {
    CostEstimate {
        prompt_tokens: tokens,
        ..CostEstimate::default()
    }
}

fn granted(capabilities: &[&str]) -> BTreeSet<String> {
    capabilities.iter().map(|cap| (*cap).to_string()).collect()
}

fn request(limits: TreeLimits) -> ScopeRequest {
    ScopeRequest {
        limits: Some(limits),
        capabilities: None,
    }
}

fn operation(id: &str) -> Operation {
    Operation::new(id, OperationKind::NeuralSynthesis)
}

fn receipt_for(operation: &Operation, output: Value, prompt_tokens: f64) -> ExecutionReceipt {
    ExecutionReceipt::finalize_with_model(
        operation,
        ExecutorKind::CheapModel,
        None,
        prompts(prompt_tokens),
        output,
    )
}

fn receipt_with_model(
    operation: &Operation,
    model_id: &str,
    output: Value,
    prompt_tokens: f64,
) -> ExecutionReceipt {
    ExecutionReceipt::finalize_with_model(
        operation,
        ExecutorKind::ExpensiveModel,
        Some(model_id.to_string()),
        prompts(prompt_tokens),
        output,
    )
}

fn spec<'a>(operation_id: &'a str, invocation_id: &'a str) -> AttemptSpec<'a> {
    AttemptSpec {
        operation_id,
        invocation_id,
        kind: SpendKind::RecursiveCall,
        estimated: prompts(1.0),
        model_id: None,
        output_allowance: None,
        required_capabilities: &[],
    }
}

/// Root bounds that keep every axis small enough to exhaust with a handful of
/// calls, so a limit that could be reset by delegation trips immediately.
fn tight_root_limits() -> TreeLimits {
    TreeLimits {
        max_depth: Some(2),
        max_inquiries: Some(8),
        max_calls: Some(3),
        max_concurrent: Some(2),
        max_wall_millis: Some(1_000),
        max_output_bytes: None,
    }
}

/// A root that bounds output, so attempts under it must declare an allowance.
fn output_root_limits() -> TreeLimits {
    TreeLimits {
        max_output_bytes: Some(100),
        ..tight_root_limits()
    }
}

fn opened<'a>(
    ledger: &'a BudgetLedger,
    limits: TreeLimits,
    capabilities: BTreeSet<String>,
) -> DelegationTree<'a> {
    DelegationTree::new(ledger, limits, capabilities).expect("test root limits are honoured")
}

fn opened_with_clock<'a>(
    ledger: &'a BudgetLedger,
    limits: TreeLimits,
    capabilities: BTreeSet<String>,
    clock: Arc<ShiftedClock>,
) -> DelegationTree<'a> {
    DelegationTree::with_clock(ledger, limits, capabilities, clock)
        .expect("test root limits are honoured")
}

#[test]
fn root_bounds_come_from_the_shared_ledger_where_they_overlap() {
    let limits = BudgetLimits {
        max_calls: Some(7),
        max_concurrent: Some(4),
        max_prompt_tokens: Some(1_000.0),
        ..BudgetLimits::default()
    };
    let tree_limits = TreeLimits::from_budget_limits(&limits);
    assert_eq!(tree_limits.max_calls, Some(7));
    assert_eq!(tree_limits.max_concurrent, Some(4));
    // The axes only the tree can express stay unbounded until the host names them.
    assert_eq!(tree_limits.max_depth, None);
    assert_eq!(tree_limits.max_wall_millis, None);
    assert_eq!(tree_limits.max_output_bytes, None);

    let ledger = BudgetLedger::new(limits);
    let tree = opened(&ledger, tree_limits, granted(&[]));
    // Token allowances are not duplicated into the tree: the ledger settles them.
    assert_eq!(
        tree.report(tree.root()).unwrap().limits.unbounded_axes(),
        [
            LimitAxis::Depth,
            LimitAxis::Inquiries,
            LimitAxis::WallMillis,
            LimitAxis::OutputBytes
        ]
    );
    // The axes the ledger does bound are reported as the ledger's numbers.
    assert_eq!(tree.report(tree.root()).unwrap().limits.max_calls, Some(7));
    assert_eq!(
        tree.report(tree.root()).unwrap().limits.max_concurrent,
        Some(4)
    );
}

#[test]
fn child_scopes_can_only_narrow_never_widen() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&["read_source"]));

    for (axis, widened) in [
        (
            LimitAxis::Depth,
            TreeLimits {
                max_depth: Some(3),
                ..TreeLimits::default()
            },
        ),
        (
            LimitAxis::Calls,
            TreeLimits {
                max_calls: Some(4),
                ..TreeLimits::default()
            },
        ),
        (
            LimitAxis::Concurrent,
            TreeLimits {
                max_concurrent: Some(3),
                ..TreeLimits::default()
            },
        ),
        (
            LimitAxis::WallMillis,
            TreeLimits {
                max_wall_millis: Some(2_000),
                ..TreeLimits::default()
            },
        ),
        (
            LimitAxis::OutputBytes,
            TreeLimits {
                max_output_bytes: Some(200),
                ..TreeLimits::default()
            },
        ),
    ] {
        assert_eq!(
            tree.delegate(tree.root(), &request(widened)),
            Err(match axis {
                LimitAxis::Depth => DelegateError::Widened {
                    axis,
                    requested: 3,
                    ceiling: 1,
                },
                LimitAxis::Calls => DelegateError::Widened {
                    axis,
                    requested: 4,
                    ceiling: 3,
                },
                LimitAxis::Concurrent => DelegateError::Widened {
                    axis,
                    requested: 3,
                    ceiling: 2,
                },
                LimitAxis::WallMillis => DelegateError::Widened {
                    axis,
                    requested: 2_000,
                    ceiling: 1_000,
                },
                _ => DelegateError::Widened {
                    axis,
                    requested: 200,
                    ceiling: 100,
                },
            }),
            "{axis:?} must refuse a wider child"
        );
    }

    // Equal and narrower children are accepted, and inherit what they omit.
    let equal = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_calls: Some(3),
                max_output_bytes: Some(100),
                ..TreeLimits::default()
            }),
        )
        .expect("equal scope is allowed");
    let report = tree.report(&equal).unwrap();
    assert_eq!(report.limits.max_calls, Some(3));
    assert_eq!(
        report.limits.max_depth,
        Some(1),
        "depth is consumed by delegating"
    );
    assert_eq!(
        report.limits.max_wall_millis,
        Some(1_000),
        "an omitted axis inherits the parent bound, not a fresh one"
    );
    assert_eq!(report.limits.capabilities, granted(&["read_source"]));

    let narrow = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_depth: Some(0),
                max_calls: Some(1),
                max_concurrent: Some(1),
                max_wall_millis: Some(500),
                max_output_bytes: Some(20),
                ..TreeLimits::default()
            }),
        )
        .expect("narrower scope is allowed");
    let limits = tree.report(&narrow).unwrap().limits;
    assert_eq!(
        (
            limits.max_calls,
            limits.max_concurrent,
            limits.max_output_bytes
        ),
        (Some(1), Some(1), Some(20))
    );
    assert_eq!(limits.max_wall_millis, Some(500));
    assert_eq!(limits.max_depth, Some(0));
}

#[test]
fn unbounded_parent_axes_can_still_be_narrowed() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    assert!(tree.report(tree.root()).unwrap().limits.max_calls.is_none());

    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_calls: Some(2),
                max_depth: Some(1),
                ..TreeLimits::default()
            }),
        )
        .expect("bounding an unbounded axis is narrowing");
    assert_eq!(tree.report(&child).unwrap().limits.max_calls, Some(2));

    let grandchild = tree
        .delegate(
            &child,
            &request(TreeLimits {
                max_calls: Some(5),
                ..TreeLimits::default()
            }),
        )
        .expect_err("a grandchild may not widen past the child it grew from");
    assert_eq!(
        grandchild,
        DelegateError::Widened {
            axis: LimitAxis::Calls,
            requested: 5,
            ceiling: 2
        }
    );
}

#[test]
fn undeclared_capability_is_not_granted_to_a_child() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&["read_source"]));

    let error = tree
        .delegate(
            tree.root(),
            &ScopeRequest {
                limits: None,
                capabilities: Some(granted(&["read_source", "open_network"])),
            },
        )
        .expect_err("a child cannot acquire a capability the parent never held");
    assert_eq!(
        error,
        DelegateError::CapabilityNotGranted {
            capability: "open_network".into()
        }
    );

    let narrowed = tree
        .delegate(
            tree.root(),
            &ScopeRequest {
                limits: None,
                capabilities: Some(granted(&[])),
            },
        )
        .expect("dropping capabilities is narrowing");
    assert_eq!(
        tree.report(&narrowed).unwrap().limits.capabilities,
        granted(&[])
    );
}

#[test]
fn a_new_child_does_not_reset_the_tree_call_limit() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, tight_root_limits(), granted(&[]));

    // One call at the root, one two levels down, one in a sibling grown after
    // the limit was nearly used: the root bound must still cover all of them.
    let first = tree
        .dispatch(tree.root(), &spec("root-1", "inv-1"))
        .unwrap();
    let child = tree
        .delegate(tree.root(), &ScopeRequest::inherit())
        .expect("first delegation is inside the depth bound");
    let second = tree.dispatch(&child, &spec("child-1", "inv-2")).unwrap();
    tree.settle(&second, &receipt_for(&operation("child-1"), json!({}), 1.0))
        .unwrap();

    // Growing a fresh child after two calls spent must not publish a new call
    // counter for the same work.
    let grandchild = tree
        .delegate(&child, &ScopeRequest::inherit())
        .expect("second delegation is still inside the depth bound");
    assert_eq!(
        tree.report(&grandchild).unwrap().calls,
        0,
        "a scope reports only the calls its own subtree made"
    );
    assert_eq!(
        tree.report(tree.root()).unwrap().calls,
        2,
        "the root sees every descendant's calls"
    );

    let third = tree
        .dispatch(&grandchild, &spec("grandchild-1", "inv-3"))
        .unwrap();
    tree.settle(&first, &receipt_for(&operation("root-1"), json!({}), 1.0))
        .unwrap();
    tree.settle(
        &third,
        &receipt_for(&operation("grandchild-1"), json!({}), 1.0),
    )
    .unwrap();

    let exhausted = tree.dispatch(&grandchild, &spec("grandchild-2", "inv-4"));
    assert_eq!(
        exhausted,
        Err(DispatchError::Scope {
            axis: LimitAxis::Calls,
            used: 3,
            limit: 3
        }),
        "the root call bound must refuse work anywhere in the tree"
    );
    // A newly grown leaf scope cannot dispatch either: it shares the ancestor counter.
    let late = tree
        .delegate(&grandchild, &ScopeRequest::inherit())
        .expect_err("the depth bound stops the third delegation");
    assert_eq!(
        late,
        DelegateError::DepthExhausted {
            inquiry: grandchild.clone(),
            max_depth: 0
        }
    );
    assert_eq!(tree.report(tree.root()).unwrap().calls, 3);
    assert_eq!(
        tree.report(tree.root()).unwrap().inquiries,
        3,
        "the root aggregates its whole subtree: itself, the child and the grandchild"
    );
    assert_eq!(ledger.totals().calls, 3, "one ledger, one count of calls");
}

#[test]
fn an_invalid_estimate_is_the_ledgers_refusal_not_the_trees() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let invalid = AttemptSpec {
        estimated: CostEstimate {
            prompt_tokens: f64::NAN,
            ..CostEstimate::default()
        },
        ..spec("root-1", "inv-1")
    };

    assert_eq!(
        tree.dispatch(tree.root(), &invalid),
        Err(DispatchError::Ledger(BudgetError::InvalidEstimate {
            reason: "cost components must be finite and non-negative".into()
        })),
        "the tree reports the ledger's estimate rule rather than growing a second one"
    );
    assert_eq!(tree.report(tree.root()).unwrap().calls, 0);
    assert_eq!(ledger.totals().calls, 0, "a refused estimate holds nothing");
}

#[test]
fn concurrency_is_bounded_across_the_whole_tree() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, tight_root_limits(), granted(&[]));

    let root_call = tree
        .dispatch(tree.root(), &spec("root-1", "inv-1"))
        .unwrap();
    let child = tree
        .delegate(tree.root(), &request(TreeLimits::default()))
        .unwrap();
    let child_call = tree.dispatch(&child, &spec("child-1", "inv-2")).unwrap();

    // Third concurrent call, from a scope grown after the two in-flight calls,
    // is refused by the root bound rather than starting a fresh count.
    let other = tree
        .delegate(&child, &ScopeRequest::inherit())
        .expect("two levels is inside the depth bound");
    assert_eq!(
        tree.dispatch(&other, &spec("other-1", "inv-3")),
        Err(DispatchError::Scope {
            axis: LimitAxis::Concurrent,
            used: 2,
            limit: 2
        })
    );
    assert_eq!(tree.report(tree.root()).unwrap().in_flight, 2);

    tree.settle(
        &child_call,
        &receipt_for(&operation("child-1"), json!({}), 1.0),
    )
    .unwrap();
    assert_eq!(tree.report(tree.root()).unwrap().in_flight, 1);
    tree.dispatch(&other, &spec("other-1", "inv-3"))
        .expect("releasing one held call frees the shared concurrency bound");
    tree.cancel(&root_call).unwrap();
    assert_eq!(
        tree.report(tree.root()).unwrap().in_flight,
        1,
        "a cancelled attempt stops occupying the concurrency bound"
    );
}

#[test]
fn delegation_stops_at_the_depth_bound() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, tight_root_limits(), granted(&[]));

    let child = tree
        .delegate(tree.root(), &ScopeRequest::inherit())
        .unwrap();
    assert_eq!(tree.report(&child).unwrap().depth, 1);
    let grandchild = tree.delegate(&child, &ScopeRequest::inherit()).unwrap();
    assert_eq!(tree.report(&grandchild).unwrap().depth, 2);
    assert_eq!(tree.report(&grandchild).unwrap().limits.max_depth, Some(0));

    assert_eq!(
        tree.delegate(&grandchild, &ScopeRequest::inherit()),
        Err(DelegateError::DepthExhausted {
            inquiry: grandchild.clone(),
            max_depth: 0
        }),
        "recursion cannot continue past the declared depth"
    );
    // Requests are measured against the remaining depth, not the root's number.
    assert_eq!(
        tree.delegate(
            &child,
            &request(TreeLimits {
                max_depth: Some(1),
                ..TreeLimits::default()
            })
        ),
        Err(DelegateError::Widened {
            axis: LimitAxis::Depth,
            requested: 1,
            ceiling: 0
        })
    );
    assert_eq!(
        tree.delegate(
            &grandchild,
            &request(TreeLimits {
                max_depth: Some(0),
                ..TreeLimits::default()
            })
        ),
        Err(DelegateError::DepthExhausted {
            inquiry: grandchild.clone(),
            max_depth: 0
        }),
        "even a leaf request cannot grow from an exhausted scope"
    );
}

#[test]
fn wall_time_is_one_shared_deadline_that_delegation_cannot_reset() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let clock = Arc::new(ShiftedClock::new());
    let tree = opened_with_clock(&ledger, tight_root_limits(), granted(&[]), clock.clone());

    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_wall_millis: Some(500),
                ..TreeLimits::default()
            }),
        )
        .expect("a narrower wall bound is allowed");

    clock.advance(100);
    let attempt = tree.dispatch(&child, &spec("child-1", "inv-1")).unwrap();
    clock.advance(300);
    assert_eq!(
        tree.report(&child).unwrap().limits.remaining_wall_millis,
        Some(100),
        "the child window closes before the root's 1_000 ms"
    );
    assert_eq!(
        tree.report(tree.root())
            .unwrap()
            .limits
            .remaining_wall_millis,
        Some(600)
    );
    tree.settle(
        &attempt,
        &receipt_for(&operation("child-1"), json!({}), 1.0),
    )
    .unwrap();

    clock.advance(200);
    assert_eq!(
        tree.dispatch(&child, &spec("child-2", "inv-2")),
        Err(DispatchError::DeadlineExceeded {
            inquiry: child.clone()
        }),
        "the child's own window has closed"
    );
    // The root still has time, so work at the root and in a fresh equal child
    // proceeds; what cannot happen is a child reclaiming the spent window.
    tree.dispatch(tree.root(), &spec("root-2", "inv-3"))
        .unwrap();
    clock.advance(700);
    assert_eq!(
        tree.delegate(tree.root(), &ScopeRequest::inherit()),
        Err(DelegateError::DeadlineExceeded {
            inquiry: tree.root().clone()
        }),
        "growing a child after the root deadline cannot obtain new time"
    );
    assert_eq!(
        tree.dispatch(tree.root(), &spec("root-3", "inv-4")),
        Err(DispatchError::DeadlineExceeded {
            inquiry: tree.root().clone()
        })
    );
    assert_eq!(
        tree.report(&child).unwrap().limits.remaining_wall_millis,
        Some(0),
        "a closed scope reports no remaining time rather than a negative or reset one"
    );
}

#[test]
fn output_size_is_bounded_across_the_tree() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));

    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_output_bytes: Some(40),
                ..TreeLimits::default()
            }),
        )
        .unwrap();

    // A declared allowance larger than the scope's remaining output is refused
    // before any reservation is held, so the host never performs the work.
    assert_eq!(
        tree.dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(50),
                ..spec("child-1", "inv-1")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 50,
            remaining: 40
        })
    );

    let attempt = tree
        .dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(30),
                ..spec("child-1", "inv-1")
            },
        )
        .unwrap();
    assert_eq!(tree.report(&child).unwrap().held_output_bytes, 30);
    assert_eq!(
        tree.dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(15),
                ..spec("child-2", "inv-2")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 15,
            remaining: 10
        }),
        "an in-flight allowance occupies the scope's output budget"
    );

    // 46 bytes against a 30-byte declaration and a 40-byte scope: output is only
    // known after the call returns, so over-delivery is charged to the scope
    // that made the call rather than refused in advance.
    let output = json!({ "text": "01234567890123456789012345678901234" });
    let actual = serde_json::to_string(&output).unwrap().len() as u64;
    tree.settle(&attempt, &receipt_for(&operation("child-1"), output, 1.0))
        .unwrap();
    let report = tree.report(&child).unwrap();
    assert_eq!(report.output_bytes, actual);
    assert_eq!(report.held_output_bytes, actual);
    assert_eq!(
        tree.dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(1),
                ..spec("child-3", "inv-3")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 1,
            remaining: 0
        }),
        "a scope that over-delivered has nothing left to give"
    );

    // The same bytes are the root's output, so the root's 100-byte ceiling is
    // now 54 bytes wide, and a scope grown afterwards inherits that, not a fresh
    // 40 or 100.
    let root_report = tree.report(tree.root()).unwrap();
    assert_eq!(root_report.output_bytes, actual);
    assert_eq!(root_report.held_output_bytes, actual);
    tree.dispatch(
        tree.root(),
        &AttemptSpec {
            output_allowance: Some(54),
            ..spec("root-1", "inv-4")
        },
    )
    .expect("the root's remaining output is what the child left");
    assert_eq!(
        tree.dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(1),
                ..spec("root-2", "inv-5")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 1,
            remaining: 0
        })
    );
    assert_eq!(
        tree.dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(1),
                ..spec("child-4", "inv-6")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 1,
            remaining: 0
        }),
        "a sibling's output occupies the shared ancestor allowance too"
    );
    assert_eq!(tree.report(tree.root()).unwrap().calls, 2);
}

#[test]
fn token_and_dollar_spend_is_cumulative_across_the_tree() {
    let ledger = BudgetLedger::new(BudgetLimits {
        max_prompt_tokens: Some(100.0),
        pricing_version: Some("2026-07".into()),
        ..BudgetLimits::default()
    });
    // The tree names no token or dollar axis at all: the ledger settles money.
    let tree = opened(&ledger, tight_root_limits(), granted(&[]));

    let root = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                estimated: prompts(60.0),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();
    tree.settle(&root, &receipt_for(&operation("root-1"), json!({}), 60.0))
        .unwrap();

    let child = tree
        .delegate(tree.root(), &ScopeRequest::inherit())
        .unwrap();
    assert_eq!(
        tree.dispatch(
            &child,
            &AttemptSpec {
                estimated: prompts(60.0),
                ..spec("child-1", "inv-2")
            }
        ),
        Err(DispatchError::Ledger(BudgetError::AllowanceExceeded {
            axis: "prompt_tokens".into(),
            remaining: 40.0,
            requested: 60.0
        })),
        "a child spends the parent's remaining allowance, not a fresh one"
    );
    assert_eq!(
        tree.report(&child).unwrap().calls,
        0,
        "a refused dispatch does not occupy the scope's call budget"
    );

    // Pricing stays root-owned: a model absent from the root's price list is
    // recorded unpriced by the ledger, and no scope can re-price or re-base it.
    let priced = tree
        .dispatch(
            &child,
            &AttemptSpec {
                estimated: prompts(40.0),
                model_id: Some("not-in-the-price-list"),
                ..spec("child-1", "inv-2")
            },
        )
        .unwrap();
    tree.settle(
        &priced,
        &receipt_with_model(
            &operation("child-1"),
            "not-in-the-price-list",
            json!({}),
            40.0,
        ),
    )
    .unwrap();
    let totals = ledger.totals();
    assert_eq!(totals.calls, 2);
    assert_eq!(totals.observed_prompt_tokens, 100.0);
    assert_eq!(totals.unpriced_events, 1);
    assert_eq!(totals.priced_dollars, 0.0);
    // The tree expresses exactly six axes; money is not among them, so a child
    // has nothing to re-price. Output stays unbounded here because the root
    // limits above name no output bound.
    assert_eq!(
        tree.report(&child).unwrap().limits.unbounded_axes(),
        [LimitAxis::OutputBytes],
        "no money axis exists to narrow, so dollars cannot be re-based by delegation"
    );
}

#[test]
fn attempt_identity_refuses_a_replayed_dispatch() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    // Only depth matters here: call and concurrency bounds would refuse these
    // several held attempts for a different reason than the identity check.
    let tree = opened(
        &ledger,
        TreeLimits {
            max_depth: Some(2),
            ..TreeLimits::default()
        },
        granted(&[]),
    );

    let first = tree
        .dispatch(tree.root(), &spec("root-1", "inv-1"))
        .unwrap();
    assert_eq!(
        tree.dispatch(tree.root(), &spec("root-1", "inv-1")),
        Err(DispatchError::DuplicateAttempt {
            attempt: first.attempt_id.clone()
        }),
        "the same scope, operation and invocation is one attempt, however often it is retried"
    );
    assert_eq!(tree.report(tree.root()).unwrap().calls, 1);
    assert_eq!(
        ledger.totals().calls,
        1,
        "a replay must not hold a second reservation"
    );

    // A different scope, or a different invocation in the same scope, is a new
    // attempt and pays for itself.
    let child = tree
        .delegate(tree.root(), &ScopeRequest::inherit())
        .unwrap();
    assert!(tree.dispatch(&child, &spec("root-1", "inv-1")).is_ok());
    assert!(tree.dispatch(tree.root(), &spec("root-1", "inv-2")).is_ok());

    // Cancelling leaves the identity taken, so the uncertain attempt cannot be
    // dispatched twice under the reservation it no longer holds.
    tree.cancel(&first).unwrap();
    assert_eq!(
        tree.dispatch(tree.root(), &spec("root-1", "inv-1")),
        Err(DispatchError::DuplicateAttempt {
            attempt: first.attempt_id.clone()
        }),
        "cancelling frees the concurrency slot but not the attempt identity"
    );
    tree.settle(&first, &receipt_for(&operation("root-1"), json!({}), 1.0))
        .expect("a late receipt still settles the attempt it was dispatched as");

    // The identity is what both books join on, so a host can find the ledger's
    // reservation from the attempt alone.
    assert_eq!(
        ledger.state(&first.reservation),
        Some(ReservationState::Reconciled)
    );
    assert_eq!(first.attempt_id.as_str(), first.reservation.invocation_id);
    assert_eq!(
        first.invocation_id, "inv-1",
        "the host's own invocation identity stays on the handle"
    );
}

#[test]
fn scope_bounds_travel_with_a_snapshot_but_the_attempt_book_does_not() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let clock = Arc::new(ShiftedClock::new());
    let tree = opened_with_clock(
        &ledger,
        tight_root_limits(),
        granted(&["read_source"]),
        clock.clone(),
    );
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_calls: Some(1),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    let attempt = tree.dispatch(&child, &spec("child-1", "inv-1")).unwrap();
    assert_eq!(tree.report(&child).unwrap().in_flight, 1);
    clock.advance(400);

    // Effective bounds and counters are portable data, so a host can record what
    // a run enforced alongside the ledger's own snapshot.
    let limits = tree.report(&child).unwrap().limits;
    let encoded = serde_json::to_string(&limits).unwrap();
    let decoded: ScopeLimits = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, limits);
    assert_eq!(decoded.max_calls, Some(1));
    assert_eq!(decoded.capabilities, granted(&["read_source"]));

    // A restarted process can rebuild the ledger's reservations, because those
    // live in BudgetSnapshot. What it cannot do is rebuild this tree: a fresh
    // tree opens with fresh bounds and an empty attempt book, so the spent
    // attempt is free to dispatch again under the new scope. Restoring delegated
    // scope, deadline and attempt authority is the open seam the durable
    // recovery work owns, not something this type pretends to preserve.
    let reopened = BudgetLedger::restore(ledger.snapshot()).expect("v1 snapshot reopens");
    // The host re-declares the bounds it configured, since nothing in the
    // snapshot carries them.
    let fresh = opened(&reopened, tight_root_limits(), granted(&["read_source"]));
    assert_eq!(
        reopened.totals().calls,
        1,
        "the reservation survived the restart"
    );
    assert_eq!(
        fresh.report(fresh.root()).unwrap().calls,
        0,
        "the attempt book did not"
    );
    let live_remaining = tree.report(&child).unwrap().limits.remaining_wall_millis;
    let fresh_remaining = fresh
        .report(fresh.root())
        .unwrap()
        .limits
        .remaining_wall_millis;
    assert_eq!(live_remaining, Some(600), "the live scope has spent 400 ms");
    assert!(
        fresh_remaining > live_remaining && fresh_remaining <= Some(1_000),
        "a restarted scope measures from the restart, not from the original start: {live_remaining:?} vs {fresh_remaining:?}"
    );
    assert_eq!(
        reopened.totals().in_flight,
        1,
        "the ledger still holds the exposure"
    );
    assert_eq!(attempt.inquiry, child);
}

#[test]
fn racing_children_cannot_reset_the_shared_concurrency_bound() {
    use std::thread;

    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(
        &ledger,
        TreeLimits {
            max_depth: Some(1),
            max_concurrent: Some(4),
            max_calls: Some(10),
            ..TreeLimits::default()
        },
        granted(&[]),
    );

    // Eight sibling scopes, each convinced it may hold four calls at once. They
    // dispatch concurrently and never settle, so every held attempt still
    // occupies the one shared bound.
    let scopes: Vec<_> = (0..8)
        .map(|_| {
            tree.delegate(tree.root(), &ScopeRequest::inherit())
                .unwrap()
        })
        .collect();
    let tree = &tree;
    let won: Vec<usize> = thread::scope(|group| {
        let joins: Vec<_> = scopes
            .iter()
            .enumerate()
            .map(|(index, scope)| {
                let calls: Vec<(String, String)> = (0..4)
                    .map(|call| {
                        (
                            format!("scope-{index}-op-{call}"),
                            format!("scope-{index}-inv-{call}"),
                        )
                    })
                    .collect();
                thread::Builder::new()
                    .spawn_scoped(group, move || {
                        let mut won = 0;
                        for (operation, invocation) in &calls {
                            match tree.dispatch(
                                scope,
                                &AttemptSpec {
                                    operation_id: operation,
                                    invocation_id: invocation,
                                    kind: SpendKind::RecursiveCall,
                                    estimated: prompts(1.0),
                                    model_id: None,
                                    output_allowance: None,
                                    required_capabilities: &[],
                                },
                            ) {
                                Ok(_) => won += 1,
                                // Either book may refuse, and both report the
                                // same shared bound rather than a per-scope one.
                                Err(DispatchError::Scope {
                                    axis: LimitAxis::Concurrent,
                                    limit: 4,
                                    ..
                                })
                                | Err(DispatchError::Ledger(BudgetError::ConcurrencyExceeded {
                                    limit: 4,
                                    ..
                                })) => break,
                                Err(error) => panic!("unexpected refusal: {error}"),
                            }
                        }
                        won
                    })
                    .unwrap()
            })
            .collect();
        joins.into_iter().map(|join| join.join().unwrap()).collect()
    });

    assert_eq!(
        won.iter().sum::<usize>(),
        4,
        "the tree holds exactly the concurrency bound, not four calls per scope"
    );
    assert_eq!(tree.report(tree.root()).unwrap().in_flight, 4);
    assert_eq!(
        ledger.totals().in_flight,
        4,
        "both books agree on what is held"
    );
    assert_eq!(tree.report(tree.root()).unwrap().calls, 4);
}

#[test]
fn a_racing_replay_holds_one_reservation_not_two() {
    use std::thread;

    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));

    let won: Vec<bool> = thread::scope(|group| {
        let joins: Vec<_> = (0..8)
            .map(|_| {
                thread::Builder::new()
                    .spawn_scoped(group, || {
                        match tree.dispatch(tree.root(), &spec("contended", "same-invocation")) {
                            Ok(_) => true,
                            Err(DispatchError::DuplicateAttempt { .. }) => false,
                            Err(error) => panic!("unexpected refusal: {error}"),
                        }
                    })
                    .unwrap()
            })
            .collect();
        joins.into_iter().map(|join| join.join().unwrap()).collect()
    });

    assert_eq!(
        won.iter().filter(|dispatched| **dispatched).count(),
        1,
        "one attempt identity, one winner"
    );
    assert_eq!(
        ledger.totals().calls,
        1,
        "the losers hold no second reservation"
    );
    assert_eq!(tree.report(tree.root()).unwrap().calls, 1);
}

#[test]
fn releasing_a_held_attempt_frees_the_shared_slot() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(
        &ledger,
        TreeLimits {
            max_concurrent: Some(1),
            ..TreeLimits::default()
        },
        granted(&[]),
    );
    let child = tree
        .delegate(tree.root(), &ScopeRequest::inherit())
        .unwrap();

    let held = tree
        .dispatch(tree.root(), &spec("root-1", "inv-1"))
        .unwrap();
    assert_eq!(
        tree.dispatch(&child, &spec("child-1", "inv-2")),
        Err(DispatchError::Scope {
            axis: LimitAxis::Concurrent,
            used: 1,
            limit: 1
        }),
        "a child inherits the parent's occupied slot"
    );
    tree.cancel(&held).unwrap();
    tree.dispatch(&child, &spec("child-1", "inv-2"))
        .expect("a released attempt no longer occupies the shared slot");
}

#[test]
fn cancelled_attempts_stay_visible_and_still_count_as_calls() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, tight_root_limits(), granted(&[]));

    let attempt = tree
        .dispatch(tree.root(), &spec("root-1", "inv-1"))
        .unwrap();
    tree.cancel(&attempt).unwrap();
    assert_eq!(tree.report(tree.root()).unwrap().calls, 1);
    assert_eq!(ledger.totals().unresolved_in_flight, 1);
    assert_eq!(
        ledger.state(&attempt.reservation),
        Some(ReservationState::CancelledUnresolved)
    );

    // A late receipt still reconciles the same attempt in both books.
    tree.settle(&attempt, &receipt_for(&operation("root-1"), json!({}), 1.0))
        .unwrap();
    assert_eq!(ledger.totals().unresolved_in_flight, 0);
    assert_eq!(ledger.totals().reconciled_events, 1);
    assert_eq!(tree.report(tree.root()).unwrap().in_flight, 0);
}

// CO-RUN-04/CO-RUN-06 follow-up: settlement must be attributable, one-shot, and
// must separate the provider spend that already happened from the question of
// whether a scope can admit the result that came back.

fn big_output() -> Value {
    json!({ "text": "01234567890123456789012345678901234" })
}

#[test]
fn settle_refuses_a_receipt_sealed_for_another_operation() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let attempt = tree
        .dispatch(tree.root(), &spec("child-1", "inv-1"))
        .unwrap();

    let foreign = receipt_for(&operation("some-other-operation"), json!({}), 1.0);
    assert_eq!(
        tree.settle(&attempt, &foreign),
        Err(SettleError::UnrelatedReceipt {
            attempt: attempt.attempt_id.clone(),
            expected: "child-1".into(),
            found: "some-other-operation".into(),
        }),
        "a receipt sealed for another call cannot settle this attempt"
    );

    // Both books are untouched: the spend stays visible as held exposure
    // rather than being reconciled against work that did not happen here.
    let report = tree.report(tree.root()).unwrap();
    assert_eq!(report.output_bytes, 0);
    assert_eq!(report.in_flight, 1);
    assert_eq!(ledger.totals().calls, 1);
    assert_eq!(ledger.totals().in_flight, 1);
    assert_eq!(ledger.totals().reconciled_events, 0);
    assert_eq!(
        ledger.state(&attempt.reservation),
        Some(ReservationState::InFlight)
    );

    // The attempt is still settleable by its own receipt afterwards.
    tree.settle(
        &attempt,
        &receipt_for(&operation("child-1"), json!({}), 1.0),
    )
    .expect("the refusal left no scar on the attempt");
}

#[test]
fn settle_refuses_a_receipt_whose_contents_do_not_match_its_seal() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let attempt = tree
        .dispatch(tree.root(), &spec("child-1", "inv-1"))
        .unwrap();

    // A receipt whose output was changed after sealing: its hash no longer
    // covers what it claims to record.
    let mut tampered = receipt_for(&operation("child-1"), json!({ "small": true }), 1.0);
    tampered.output = json!({ "text": "a great deal more output than was sealed" });
    assert!(!tampered.verify_hash());

    assert_eq!(
        tree.settle(&attempt, &tampered),
        Err(SettleError::UnverifiedReceipt {
            attempt: attempt.attempt_id.clone(),
            receipt_hash: tampered.receipt_hash.clone(),
        }),
        "an unsealed receipt cannot advance either book"
    );
    assert_eq!(tree.report(tree.root()).unwrap().output_bytes, 0);
    assert_eq!(ledger.totals().observed_prompt_tokens, 0.0);
    assert_eq!(ledger.totals().in_flight, 1);
}

#[test]
fn settle_reports_how_far_a_result_exceeded_what_the_attempt_reserved() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_output_bytes: Some(40),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    let attempt = tree
        .dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(30),
                ..spec("child-1", "inv-1")
            },
        )
        .unwrap();

    let output = big_output();
    let actual = serde_json::to_string(&output).unwrap().len() as u64;
    let settlement = tree
        .settle(
            &attempt,
            &receipt_for(&operation("child-1"), output.clone(), 1.0),
        )
        .unwrap();

    assert_eq!(
        settlement,
        Settlement::OverDelivered {
            output_bytes: actual,
            reserved_bytes: 30,
            over_reserved_bytes: actual - 30,
            over_bound_bytes: Some(actual - 40),
        },
        "the result is admitted because it already came back, but the breach is stated"
    );

    // The provider spend is recorded in full and separately from the breach:
    // tokens the model already produced are a fact, not an admission decision.
    assert_eq!(ledger.totals().reconciled_events, 1);
    assert_eq!(ledger.totals().observed_prompt_tokens, 1.0);

    // Output accounting stays honest: the scope holds what actually arrived.
    let report = tree.report(&child).unwrap();
    assert_eq!(report.output_bytes, actual);
    assert_eq!(report.over_delivered_bytes, actual - 30);
    assert_eq!(
        report.output_bytes - report.limits.max_output_bytes.unwrap(),
        actual - 40,
        "the scope's own bound is overrun by the same bytes the settlement stated"
    );
    // And the ancestor sees the same bytes against its wider bound.
    let root = tree.report(tree.root()).unwrap();
    assert_eq!(root.output_bytes, actual);
    assert_eq!(root.over_delivered_bytes, actual - 30);
    assert_eq!(root.limits.max_output_bytes, Some(100));
}

#[test]
fn settle_admits_a_result_inside_its_reservation() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    let attempt = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(100),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();
    let output = json!({ "text": "short" });
    let actual = serde_json::to_string(&output).unwrap().len() as u64;

    assert_eq!(
        tree.settle(&attempt, &receipt_for(&operation("root-1"), output, 1.0))
            .unwrap(),
        Settlement::Admitted {
            output_bytes: actual,
            reserved_bytes: 100,
        }
    );
    assert_eq!(tree.report(tree.root()).unwrap().over_delivered_bytes, 0);
}

#[test]
fn a_released_attempt_still_settles_late_against_its_original_reservation() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_output_bytes: Some(40),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    let attempt = tree
        .dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(30),
                ..spec("child-1", "inv-1")
            },
        )
        .unwrap();

    tree.cancel(&attempt).unwrap();
    assert_eq!(
        tree.report(&child).unwrap().in_flight,
        0,
        "a released attempt stops occupying concurrency"
    );

    let output = big_output();
    let actual = serde_json::to_string(&output).unwrap().len() as u64;
    assert_eq!(
        tree.settle(&attempt, &receipt_for(&operation("child-1"), output, 1.0))
            .unwrap(),
        Settlement::OverDelivered {
            output_bytes: actual,
            reserved_bytes: 30,
            over_reserved_bytes: actual - 30,
            over_bound_bytes: Some(actual - 40),
        },
        "cancelling forfeits the slot, not the record of what the host declared"
    );
    let report = tree.report(&child).unwrap();
    assert_eq!(report.output_bytes, actual);
    assert_eq!(report.in_flight, 0);
    assert_eq!(ledger.totals().unresolved_in_flight, 0);
    assert_eq!(ledger.totals().reconciled_events, 1);
}

#[test]
fn a_duplicate_settlement_replays_the_recorded_outcome_and_a_conflicting_one_is_refused() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let attempt = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(30),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();

    let small = json!({ "text": "few" });
    let small_bytes = serde_json::to_string(&small).unwrap().len() as u64;
    let first = receipt_for(&operation("root-1"), small, 1.0);
    let recorded = tree.settle(&attempt, &first).unwrap();
    assert_eq!(
        recorded,
        Settlement::Admitted {
            output_bytes: small_bytes,
            reserved_bytes: 30,
        }
    );

    // Replaying the same receipt is a no-op that reports the same outcome.
    assert_eq!(tree.settle(&attempt, &first).unwrap(), recorded);
    assert_eq!(tree.report(tree.root()).unwrap().output_bytes, small_bytes);

    // A different receipt for an attempt that already settled is refused by the
    // tree before the ledger is reached, so output accounting cannot be
    // rewritten underneath a settled attempt.
    let output = big_output();
    let actual = serde_json::to_string(&output).unwrap().len() as u64;
    let second = receipt_for(&operation("root-1"), output, 9_000.0);
    assert!(
        actual > small_bytes,
        "the conflicting receipt must claim more output than the settled one"
    );
    assert_eq!(
        tree.settle(&attempt, &second),
        Err(SettleError::ConflictingSettlement {
            attempt: attempt.attempt_id.clone(),
            settled_hash: first.receipt_hash.clone(),
            conflicting_hash: second.receipt_hash.clone(),
        })
    );

    let report = tree.report(tree.root()).unwrap();
    assert_eq!(
        report.output_bytes, small_bytes,
        "the first settlement stands"
    );
    assert_eq!(report.calls, 1);
    assert_eq!(ledger.totals().observed_prompt_tokens, 1.0);
    assert_eq!(ledger.totals().calls, 1);
}

#[test]
fn an_over_delivered_result_leaves_no_room_for_the_next_call() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_output_bytes: Some(40),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    let attempt = tree
        .dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(30),
                ..spec("child-1", "inv-1")
            },
        )
        .unwrap();
    let output = big_output();
    let actual = serde_json::to_string(&output).unwrap().len() as u64;
    tree.settle(&attempt, &receipt_for(&operation("child-1"), output, 1.0))
        .unwrap();

    assert_eq!(
        tree.dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(1),
                ..spec("child-2", "inv-2")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 1,
            remaining: 0
        }),
        "a scope that over-delivered has nothing left to admit"
    );
    // The breach travels up: the root's own 100-byte bound now holds only what
    // the over-delivery left of it.
    let root_remaining = 100 - actual;
    tree.dispatch(
        tree.root(),
        &AttemptSpec {
            output_allowance: Some(root_remaining),
            ..spec("root-1", "inv-3")
        },
    )
    .expect("the root still owns the output its subtree did not overrun");
    assert_eq!(
        tree.dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(1),
                ..spec("root-2", "inv-4")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 1,
            remaining: 0
        })
    );
}

#[test]
fn a_spent_deadline_gates_admission_and_does_not_retroactively_void_an_attempt() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let clock = Arc::new(ShiftedClock::new());
    let tree = opened_with_clock(&ledger, tight_root_limits(), granted(&[]), clock.clone());
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_wall_millis: Some(300),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    let attempt = tree
        .dispatch(
            &child,
            &AttemptSpec {
                output_allowance: Some(20),
                ..spec("child-1", "inv-1")
            },
        )
        .unwrap();

    // The window closes while the host call is still running. The tree cannot
    // interrupt it; it can only stop admitting new work.
    clock.advance(5_000);
    assert_eq!(
        tree.dispatch(&child, &spec("child-2", "inv-2")),
        Err(DispatchError::DeadlineExceeded {
            inquiry: child.clone()
        })
    );
    assert_eq!(
        tree.delegate(&child, &ScopeRequest::inherit()),
        Err(DelegateError::DeadlineExceeded {
            inquiry: child.clone()
        })
    );

    let output = json!({ "text": "some" });
    let actual = serde_json::to_string(&output).unwrap().len() as u64;
    assert_eq!(
        tree.settle(&attempt, &receipt_for(&operation("child-1"), output, 1.0))
            .unwrap(),
        Settlement::Admitted {
            output_bytes: actual,
            reserved_bytes: 20,
        },
        "a spent window does not erase the spend or the output of work already sent"
    );
    assert_eq!(ledger.totals().reconciled_events, 1);
    assert_eq!(tree.report(&child).unwrap().output_bytes, actual);
    assert_eq!(
        tree.report(&child).unwrap().limits.remaining_wall_millis,
        Some(0),
        "the scope reports no remaining time rather than a reset one"
    );
}

#[test]
fn a_bounded_scope_requires_an_explicit_output_allowance() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_output_bytes: Some(40),
                ..TreeLimits::default()
            }),
        )
        .unwrap();

    // 0 already means "no payload", so it cannot also mean "unbounded". Under a
    // bounded scope an undeclared allowance is refused rather than read as 0.
    assert_eq!(
        tree.dispatch(&child, &spec("child-1", "inv-1")),
        Err(DispatchError::OutputAllowanceUndeclared {
            inquiry: child.clone(),
            bound: 40
        }),
        "the tightest ancestor bound is named so the host knows what to declare"
    );
    assert_eq!(tree.report(&child).unwrap().calls, 0);
    assert_eq!(
        ledger.totals().calls,
        0,
        "an undeclared attempt holds nothing"
    );

    // An unbounded scope still accepts an undeclared attempt: there is no bound
    // for the declaration to fit inside.
    let open = opened(&ledger, TreeLimits::default(), granted(&[]));
    open.dispatch(open.root(), &spec("root-1", "inv-1"))
        .expect("an unbounded scope needs no declaration");
}

#[test]
fn an_ancestor_bound_reaches_a_deeply_nested_attempt() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    // The child and grandchild name no output bound of their own.
    let child = tree
        .delegate(tree.root(), &ScopeRequest::inherit())
        .unwrap();
    let grandchild = tree.delegate(&child, &ScopeRequest::inherit()).unwrap();

    assert_eq!(
        tree.dispatch(&grandchild, &spec("grandchild-1", "inv-1")),
        Err(DispatchError::OutputAllowanceUndeclared {
            inquiry: grandchild.clone(),
            bound: 100
        }),
        "the root's bound still requires a declaration two levels down"
    );
    assert_eq!(
        tree.dispatch(
            &grandchild,
            &AttemptSpec {
                output_allowance: Some(101),
                ..spec("grandchild-1", "inv-1")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 101,
            remaining: 100
        })
    );
}

#[test]
fn cancelling_keeps_the_reserved_output_charged_to_the_scope() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, output_root_limits(), granted(&[]));
    let attempt = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(30),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();

    tree.cancel(&attempt).unwrap();
    let held = tree.report(tree.root()).unwrap();
    assert_eq!(held.in_flight, 0, "the concurrency slot is released");
    assert_eq!(
        held.held_output_bytes, 30,
        "an uncertain outcome may still return output, so the reservation stays charged"
    );
    assert_eq!(held.output_bytes, 0, "nothing was measured yet");
    assert_eq!(
        tree.dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(71),
                ..spec("root-2", "inv-2")
            }
        ),
        Err(DispatchError::OutputAllowanceExceeded {
            requested: 71,
            remaining: 70
        }),
        "the next attempt is admitted against what the uncertain one still holds"
    );

    // Only a confirmed absence of charge frees the reservation.
    tree.write_off(&attempt).unwrap();
    let released = tree.report(tree.root()).unwrap();
    assert_eq!(released.held_output_bytes, 0);
    tree.dispatch(
        tree.root(),
        &AttemptSpec {
            output_allowance: Some(100),
            ..spec("root-2", "inv-2")
        },
    )
    .expect("a written-off attempt returns its bytes to the scope");
    assert_eq!(ledger.totals().cancelled_exposure_prompt_tokens, 0.0);
}

#[test]
fn write_off_requires_a_recorded_uncertain_outcome_first() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let attempt = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(10),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();

    assert_eq!(
        tree.write_off(&attempt),
        Err(SettleError::NotReleased {
            attempt: attempt.attempt_id.clone()
        }),
        "while the outcome is genuinely unknown the charge cannot be confirmed absent"
    );
    tree.cancel(&attempt).unwrap();
    tree.write_off(&attempt).unwrap();
    assert_eq!(
        tree.write_off(&attempt),
        Ok(()),
        "re-confirming an already written-off attempt is a no-op"
    );

    // A settled attempt is closed by its receipt and cannot be written off.
    let settled = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(10),
                ..spec("root-2", "inv-2")
            },
        )
        .unwrap();
    tree.settle(
        &settled,
        &receipt_for(&operation("root-2"), json!({ "a": 1 }), 1.0),
    )
    .unwrap();
    assert_eq!(
        tree.write_off(&settled),
        Err(SettleError::ClosedAttempt {
            attempt: settled.attempt_id.clone()
        })
    );
    assert_eq!(
        tree.cancel(&settled),
        Err(SettleError::ClosedAttempt {
            attempt: settled.attempt_id.clone()
        }),
        "a settled receipt cannot be re-opened as uncertain exposure"
    );
}

#[test]
fn a_handle_the_tree_did_not_issue_cannot_close_an_attempt() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let attempt = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(10),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();
    let receipt = receipt_for(&operation("root-1"), json!({ "a": 1 }), 1.0);

    // A handle rebuilt with the right identity but the wrong operation is not the
    // one this tree issued, and must be refused before either book moves.
    let forged = AttemptHandle {
        attempt_id: attempt.attempt_id.clone(),
        inquiry: attempt.inquiry.clone(),
        invocation_id: attempt.invocation_id.clone(),
        operation_id: "some-other-operation".into(),
        reservation: attempt.reservation.clone(),
    };
    assert_eq!(
        tree.settle(&forged, &receipt),
        Err(SettleError::UnboundHandle {
            attempt: attempt.attempt_id.clone()
        })
    );
    assert_eq!(
        tree.cancel(&forged),
        Err(SettleError::UnboundHandle {
            attempt: attempt.attempt_id.clone()
        })
    );
    assert_eq!(tree.report(tree.root()).unwrap().output_bytes, 0);
    assert_eq!(ledger.totals().reconciled_events, 0);

    // A reservation carrying a different estimate is not the one issued, so it is
    // refused even when every identity field matches.
    let other_ledger = BudgetLedger::new(BudgetLimits::default());
    let inflated = other_ledger
        .reserve_invocation(
            "root-1",
            attempt.attempt_id.as_str(),
            SpendKind::RecursiveCall,
            prompts(1_000.0),
            None,
        )
        .unwrap();
    let swapped = AttemptHandle {
        reservation: inflated,
        ..attempt.clone()
    };
    assert_eq!(
        tree.settle(&swapped, &receipt),
        Err(SettleError::UnboundHandle {
            attempt: attempt.attempt_id.clone()
        }),
        "a handle bearing someone else's allowance cannot close this attempt"
    );
    assert_eq!(ledger.totals().reconciled_events, 0);
    assert_eq!(other_ledger.totals().reconciled_events, 0);

    // The genuine handle still works afterwards.
    tree.settle(&attempt, &receipt).unwrap();
    assert_eq!(ledger.totals().reconciled_events, 1);
}

#[test]
fn a_receipt_with_an_unrepresentable_cost_is_refused_before_either_book_moves() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let attempt = tree
        .dispatch(
            tree.root(),
            &AttemptSpec {
                output_allowance: Some(10),
                ..spec("root-1", "inv-1")
            },
        )
        .unwrap();

    // A receipt whose seal is genuine but whose measured cost is not a valid
    // estimate cannot enter either book. It is sealed with the bad cost so the
    // hash check cannot be what stops it.
    let corrupt = ExecutionReceipt::finalize_with_model(
        &operation("root-1"),
        ExecutorKind::CheapModel,
        None,
        CostEstimate {
            prompt_tokens: f64::INFINITY,
            ..CostEstimate::default()
        },
        json!({ "a": 1 }),
    );
    assert!(corrupt.verify_hash(), "the seal covers the unusable cost");
    let sealed = corrupt.receipt_hash.clone();
    let attempt_id_before = attempt.attempt_id.clone();
    match tree.settle(&attempt, &corrupt) {
        Err(SettleError::InvalidCost {
            attempt: id,
            reason,
        }) => {
            assert_eq!(id, attempt_id_before);
            assert!(!reason.is_empty(), "a refusal should explain itself");
        }
        other => panic!("expected an invalid-cost refusal, got {other:?} (seal {sealed})"),
    }
    assert_eq!(tree.report(tree.root()).unwrap().output_bytes, 0);
    assert_eq!(ledger.totals().in_flight, 1);
    assert_eq!(ledger.totals().reconciled_events, 0);
}

#[test]
fn breadth_is_bounded_independently_of_depth() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    // Depth 8 would allow a very wide tree; a named inquiry bound stops that.
    let tree = opened(
        &ledger,
        TreeLimits {
            max_depth: Some(8),
            max_inquiries: Some(4),
            ..TreeLimits::default()
        },
        granted(&[]),
    );
    let mut grown = Vec::new();
    for index in 0..3 {
        grown.push(
            tree.delegate(tree.root(), &ScopeRequest::inherit())
                .unwrap_or_else(|_| panic!("scope {} fits the bound", index)),
        );
    }
    assert_eq!(tree.report(tree.root()).unwrap().inquiries, 4);
    assert_eq!(
        tree.delegate(tree.root(), &ScopeRequest::inherit()),
        Err(DelegateError::InquiriesExhausted {
            inquiry: tree.root().clone(),
            max_inquiries: 4
        }),
        "depth alone does not bound breadth"
    );

    // A child's own breadth bound is measured over its own subtree, so siblings
    // already grown do not consume it, and it cannot exceed the parent's.
    assert_eq!(
        tree.delegate(
            tree.root(),
            &request(TreeLimits {
                max_inquiries: Some(9),
                ..TreeLimits::default()
            })
        ),
        Err(DelegateError::Widened {
            axis: LimitAxis::Inquiries,
            requested: 9,
            ceiling: 4
        })
    );
}

#[test]
fn the_fixed_scope_ceiling_applies_whether_or_not_a_limit_names_it() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    assert_eq!(
        DelegationTree::new(
            &ledger,
            TreeLimits {
                max_inquiries: Some(MAX_SCOPE_COUNT + 1),
                ..TreeLimits::default()
            },
            granted(&[])
        )
        .err(),
        Some(DelegateError::Widened {
            axis: LimitAxis::Inquiries,
            requested: MAX_SCOPE_COUNT + 1,
            ceiling: MAX_SCOPE_COUNT
        }),
        "no limits object can raise the fixed ceiling"
    );

    // Unbounded depth and breadth still cannot produce more scopes than the
    // ceiling, so the subtree walk each bound check performs stays bounded.
    let tree = opened(&ledger, TreeLimits::default(), granted(&[]));
    let mut created = 1;
    loop {
        match tree.delegate(tree.root(), &ScopeRequest::inherit()) {
            Ok(_) => created += 1,
            Err(DelegateError::ScopeCeilingReached { ceiling, .. }) => {
                assert_eq!(ceiling, MAX_SCOPE_COUNT);
                break;
            }
            Err(error) => panic!("unexpected refusal after {created} scopes: {error}"),
        }
    }
    assert_eq!(created, MAX_SCOPE_COUNT as usize);
    assert_eq!(tree.report(tree.root()).unwrap().inquiries, MAX_SCOPE_COUNT);
}

#[test]
fn the_root_reports_the_ledgers_call_and_concurrency_ceiling() {
    let ledger = BudgetLedger::new(BudgetLimits {
        max_calls: Some(5),
        max_concurrent: Some(2),
        ..BudgetLimits::default()
    });
    // The host names looser bounds than the ledger enforces.
    let tree = opened(
        &ledger,
        TreeLimits {
            max_calls: Some(9),
            max_concurrent: Some(9),
            ..TreeLimits::default()
        },
        granted(&[]),
    );
    let limits = &tree.report(tree.root()).unwrap().limits;
    assert_eq!(
        limits.max_calls,
        Some(5),
        "the scope reports the ceiling the ledger will enforce"
    );
    assert_eq!(limits.max_concurrent, Some(2));

    // A tighter host bound is still the one reported, and the ledger refuses the
    // looser work regardless of what either book says.
    let tight = opened(
        &ledger,
        TreeLimits {
            max_calls: Some(1),
            ..TreeLimits::default()
        },
        granted(&[]),
    );
    assert_eq!(
        tight.report(tight.root()).unwrap().limits.max_calls,
        Some(1)
    );
    tight
        .dispatch(tight.root(), &spec("root-1", "inv-1"))
        .unwrap();
    assert_eq!(
        tight.dispatch(tight.root(), &spec("root-2", "inv-2")),
        Err(DispatchError::Scope {
            axis: LimitAxis::Calls,
            used: 1,
            limit: 1
        })
    );
}

#[test]
fn an_extreme_wall_window_is_carried_as_an_absolute_deadline() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let clock = Arc::new(ShiftedClock::new());
    // A u64 millisecond window is about 584,942 years, which this platform's
    // monotonic clock can represent. The tree adds it once into an absolute
    // deadline rather than recomputing a relative window per check, so a child
    // can never rebase it.
    let tree = DelegationTree::with_clock(
        &ledger,
        TreeLimits {
            max_wall_millis: Some(u64::MAX / 2),
            ..TreeLimits::default()
        },
        granted(&[]),
        clock.clone(),
    )
    .expect("an extreme but representable window is honoured, not refused");
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_wall_millis: Some(1_000),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    clock.advance(500);
    assert_eq!(
        tree.report(&child).unwrap().limits.remaining_wall_millis,
        Some(500),
        "the child's own window closes independently of the root's enormous one"
    );
    assert_eq!(
        tree.report(tree.root())
            .unwrap()
            .limits
            .remaining_wall_millis,
        Some(u64::MAX / 2 - 500),
        "the root's deadline is the single absolute instant the tree computed at open"
    );
    // `DelegateError::DeadlineUnrepresentable` exists for a platform whose
    // monotonic range cannot hold the sum; on this target no u64 millisecond
    // window reaches it, so it is defensive arithmetic, not a covered branch.
}

#[test]
fn a_child_inherits_an_absolute_window_it_cannot_extend() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let clock = Arc::new(ShiftedClock::new());
    let tree = opened_with_clock(
        &ledger,
        TreeLimits {
            max_wall_millis: Some(1_000),
            ..TreeLimits::default()
        },
        granted(&[]),
        clock.clone(),
    );
    clock.advance(600);
    // Asking for 900 ms from now would be 1_500 ms from the root's start, so the
    // ceiling is the root's remaining 400 ms, not the root's original 1_000.
    assert_eq!(
        tree.delegate(
            tree.root(),
            &request(TreeLimits {
                max_wall_millis: Some(900),
                ..TreeLimits::default()
            })
        ),
        Err(DelegateError::Widened {
            axis: LimitAxis::WallMillis,
            requested: 900,
            ceiling: 400
        }),
        "the ceiling is measured against the inherited absolute window"
    );
    let child = tree
        .delegate(
            tree.root(),
            &request(TreeLimits {
                max_wall_millis: Some(400),
                ..TreeLimits::default()
            }),
        )
        .unwrap();
    assert_eq!(
        tree.report(&child).unwrap().limits.max_wall_millis,
        Some(400),
        "the child's declared window is its own, inside the parent's"
    );
    clock.advance(400);
    assert_eq!(
        tree.report(tree.root())
            .unwrap()
            .limits
            .remaining_wall_millis,
        Some(0),
        "and it closes with the parent's, never later"
    );
}

#[test]
fn a_declared_capability_gates_dispatch_not_just_delegation() {
    let ledger = BudgetLedger::new(BudgetLimits::default());
    let tree = opened(&ledger, TreeLimits::default(), granted(&["read_source"]));
    let child = tree
        .delegate(
            tree.root(),
            &ScopeRequest {
                limits: None,
                capabilities: Some(granted(&[])),
            },
        )
        .unwrap();

    let attempt = AttemptSpec {
        operation_id: "child-1",
        invocation_id: "inv-1",
        kind: SpendKind::RecursiveCall,
        estimated: prompts(1.0),
        model_id: None,
        output_allowance: None,
        required_capabilities: &["read_source"],
    };
    assert!(tree.dispatch(tree.root(), &attempt).is_ok());
    assert_eq!(
        tree.dispatch(&child, &attempt),
        Err(DispatchError::CapabilityNotHeld {
            inquiry: child.clone(),
            capability: "read_source".into()
        }),
        "a scope that narrowed the capability away cannot run an attempt that needs it"
    );
    assert_eq!(tree.report(&child).unwrap().calls, 0);
    assert_eq!(ledger.totals().calls, 1);
}
