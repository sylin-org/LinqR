//! Closure capture: std mirrors, canonical equivalence of rewritten predicates, the replay
//! drift trap for non-deterministic closures, and the arena and decision amplification caps.

use linqr::ir::{MAX_ARENA_NODES, eval_unfused_rows};
use linqr::prelude::*;
use linqr_fixture::*;
use std::cell::Cell;

#[test]
fn analytic_replay_cannot_change_the_window_or_move_the_choice_inside_it() {
    use linqr::CaptureError;
    let window = || Product::plan().window().order_by(|p| p.id);
    let invalid = Some(CaptureError::InvalidOperands);
    assert_eq!(
        window()
            .select(|w| (
                w.id,
                if w.available {
                    w.running_count()
                } else {
                    w.partition().count()
                }
            ))
            .capture_error(),
        invalid
    );
    assert_eq!(
        window()
            .select(|w| (
                w.id,
                (
                    w.rank(),
                    if w.available {
                        w.lag(w.price, 1)
                    } else {
                        w.lag(w.price + 10, 1)
                    }
                )
            ))
            .capture_error(),
        invalid
    );
    assert_eq!(
        window()
            .select(|w| { (w.id, w.lag(w.price, if w.available { 1 } else { 2 })) })
            .capture_error(),
        invalid
    );
    assert_eq!(
        window()
            .select(|w| {
                (
                    w.id,
                    if w.available {
                        w.rank()
                    } else {
                        w.dense_rank()
                    },
                )
            })
            .capture_error(),
        invalid
    );

    // A checked condition with identical outcomes still has to run. With
    // no row expression to carry it the plan must be refused.
    assert_eq!(
        window()
            .select(|w| {
                let _checked = 1 / (w.price - 400) > 0;
                w.running_count()
            })
            .capture_error(),
        invalid
    );
    assert_eq!(
        window()
            .select(|w| {
                let _checked = 1 / (w.price - 400) > 0;
                (w.running_count(), w.id)
            })
            .on(&sample_rows())
            .all(),
        Err(EvalError::DivisionByZero)
    );
}

#[test]
fn a_lagged_choice_and_a_choice_between_lags_use_different_rows() {
    let rows = vec![(1_i64, true, 3_i64), (2, false, 3), (3, true, 2)];
    let window = || <(i64, bool, i64)>::plan().window().order_by(|s| s.0);
    let plan = window()
        .select(|w| {
            let chosen = w.value(|s| if s.1.is_true() { s.2 } else { s.0 });
            (w.0, w.1, w.lag(w.2, 1), w.lag(w.0, 1), w.lag(chosen, 1))
        })
        .select(|r| (r.0, if r.1.is_true() { r.2 } else { r.3 }, r.4));
    let explicit = window()
        .select(|w| {
            let chosen = w.value(q!(|s| if s.1 { s.2 } else { s.0 }));
            (w.0, w.1, w.lag(w.2, 1), w.lag(w.0, 1), w.lag(chosen, 1))
        })
        .select(q!(|r| (r.0, if r.1 { r.2 } else { r.3 }, r.4)));
    let expected = vec![
        (1, None, None),
        (2, Some(1), Some(3)),
        (3, Some(3), Some(2)),
    ];
    assert_eq!(plan.on(&rows).all().unwrap(), expected);
    assert_eq!(explicit.on(&rows).all().unwrap(), expected);
}

fn sample_rows() -> Vec<Product> {
    vec![
        Product {
            id: 1,
            tenant_id: 10,
            name: "  RTX 3060 Ti  ".into(),
            category: "GPU".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Vip,
            price: 400,
            discount: Some(25),
            tag: None,
        },
        Product {
            id: 2,
            tenant_id: 10,
            name: "RX 7900 XTX".into(),
            category: "GPU".into(),
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Vip,
            price: 950,
            discount: Some(100),
            tag: Some("FLAGSHIP".into()),
        },
        Product {
            id: 3,
            tenant_id: 10,
            name: "RTX 3050".into(),
            category: "GPU".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Clearance,
            price: 250,
            discount: None,
            tag: Some("INTERNAL".into()),
        },
        Product {
            id: 4,
            tenant_id: 10,
            name: "Thin Client".into(),
            category: "Node".into(),
            available: false,
            featured: true,
            adult_only: true,
            tier: Tier::Standard,
            price: 120,
            discount: Some(10),
            tag: None,
        },
    ]
}

fn is_public_active(p: &ProductProxy) -> bool {
    p.available && p.adult_only.is_false() && p.tag != Some("INTERNAL")
}

#[test]
fn captures_compound_rust_predicates_and_std_mirrors() {
    let rows = sample_rows();
    let plan = Product::plan().query(|p| {
        is_public_active(p)
            && (300..=1000).contains(&p.price)
            && p.discount.is_some_and(|d| d >= 20)
            && (p.tier == Tier::Clearance || p.tier == Tier::Vip)
            && p.name.trim().len() >= 11
    });

    let matched = eval_unfused_rows(None, &plan, &rows).unwrap();
    let ids: Vec<u64> = matched.iter().map(|p| p.id).collect();
    assert_eq!(ids, vec![1, 2]);

    // The PII-redacted `Debug` output never prints literal values.
    let dbg_str = format!("{plan:?}");
    assert!(dbg_str.contains("[REDACTED;"));
    assert!(!dbg_str.contains("INTERNAL"));
}

#[derive(Queryable)]
struct Line {
    exempt: bool,
    price: i64,
    units: i64,
    owner: Option<i64>,
}

#[test]
fn checked_predicates_preserve_short_circuit_order() {
    let rows = [Line {
        exempt: true,
        price: 120,
        units: 0,
        owner: None,
    }];

    let guard_first = Line::plan().query(|l| l.exempt || l.price / l.units > 0);
    let explicit_guard_first = Line::plan().query(q!(|l| l.exempt || l.price / l.units > 0));
    for plan in [guard_first, explicit_guard_first] {
        assert_eq!(plan.on(&rows).count(), Ok(1));
        assert_eq!(eval_unfused_rows(None, &plan, &rows).unwrap().len(), 1);
    }

    let division_first = Line::plan().query(|l| l.price / l.units > 0 || l.exempt);
    let explicit_division_first = Line::plan().query(q!(|l| l.price / l.units > 0 || l.exempt));
    for plan in [&division_first, &explicit_division_first] {
        let description = plan.describe();
        assert_eq!(description.matches(" Div ").count(), 1);
        assert!(description.find(" Div ").unwrap() < description.find("exempt").unwrap());
    }
    let inline_true = Line::plan().query(|l| l.price / l.units > 0 || true);
    let explicit_true = Line::plan().query(q!(|l| l.price / l.units > 0 || true));
    let inline_false = Line::plan().query(|l| l.price / l.units > 0 && false);
    let explicit_false = Line::plan().query(q!(|l| l.price / l.units > 0 && false));
    for plan in [
        division_first,
        explicit_division_first,
        inline_true,
        explicit_true,
        inline_false,
        explicit_false,
    ] {
        assert_eq!(plan.on(&rows).count(), Err(EvalError::DivisionByZero));
        assert_eq!(
            eval_unfused_rows(None, &plan, &rows).err(),
            Some(EvalError::DivisionByZero)
        );
    }

    assert_eq!(
        rows.query(q!(|l| true || l.price / l.units > 0)).count(),
        Ok(1)
    );
    assert_eq!(
        rows.query(q!(|l| false && l.price / l.units > 0)).count(),
        Ok(0)
    );
}

#[test]
fn branch_selects_order_of_checked_conditions() {
    let inline = Line::plan().query(|l| {
        #[allow(clippy::if_same_then_else)]
        if l.exempt {
            l.price / l.units > 0 || l.price + 1 > 0
        } else {
            l.price + 1 > 0 || l.price / l.units > 0
        }
    });
    let explicit = Line::plan().query(q!(|l| {
        if l.exempt {
            l.price / l.units > 0 || l.price + 1 > 0
        } else {
            l.price + 1 > 0 || l.price / l.units > 0
        }
    }));
    for plan in [inline, explicit] {
        for (exempt, error) in [
            (true, EvalError::DivisionByZero),
            (false, EvalError::ArithmeticOverflow),
        ] {
            let rows = [Line {
                exempt,
                price: i64::MAX,
                units: 0,
                owner: None,
            }];
            assert_eq!(plan.on(&rows).count(), Err(error));
        }
    }
}

#[test]
fn checked_projection_condition_runs_even_when_both_branches_return_the_same_value() {
    let rows = [Line {
        exempt: false,
        price: 120,
        units: 0,
        owner: None,
    }];
    let safe_rows = [Line {
        exempt: false,
        price: 120,
        units: 2,
        owner: None,
    }];
    let inline = Line::plan().select(|l| {
        let _ = l.price / l.units > 0;
        l.price
    });
    let explicit = Line::plan().select(q!(|l| if l.price / l.units > 0 {
        l.price
    } else {
        l.price
    }));
    for plan in [inline, explicit] {
        assert_eq!(plan.on(&rows).all(), Err(EvalError::DivisionByZero));
        assert_eq!(plan.on(&safe_rows).all().unwrap(), [120]);
    }
}

#[test]
fn rebound_membership_matches_null_after_projection_distinct_and_grouping() {
    let rows = [None, Some(7), None, Some(7), Some(9)].map(|owner| Line {
        exempt: false,
        price: 0,
        units: 1,
        owner,
    });
    let owners = Line::plan().select(|l| l.owner).distinct();
    let nulls = owners.query(|o| o.is_in([None]));
    let explicit_nulls = owners.query(q!(|o| (*o).is_in([None])));
    for plan in [nulls, explicit_nulls] {
        assert_eq!(plan.on(&rows).all().unwrap(), [None]);
    }
    let mixed = owners.query(|o| o.is_in([None, Some(7)])).order_by(|o| *o);
    assert_eq!(mixed.on(&rows).all().unwrap(), [None, Some(7)]);
    let negated = owners.query(q!(|o| !(*o).is_in([None, Some(7)])));
    assert_eq!(negated.on(&rows).all().unwrap(), [Some(9)]);

    let projected = Line::plan().select(|l| {
        if l.owner == Some(9) {
            None.into()
        } else {
            l.owner
        }
    });
    let inline = projected.query(|o| o.is_in([None, Some(7)]));
    let explicit = projected.query(q!(|o| (*o).is_in([None, Some(7)])));
    for plan in [inline, explicit] {
        assert_eq!(
            plan.on(&rows).all().unwrap(),
            [None, Some(7), None, Some(7), None]
        );
    }

    let grouped = Line::plan()
        .group_by(|l| l.owner)
        .select(|g| (g.key(), g.count()));
    let nulls = grouped.query(|g| g.0.is_in([None]));
    let explicit_nulls = grouped.query(q!(|g| g.0.is_in([None])));
    for plan in [nulls, explicit_nulls] {
        assert_eq!(plan.on(&rows).all().unwrap(), [(None, 2)]);
    }
}

#[test]
fn traps_inline_nondeterministic_value_drift_across_replay() {
    // Simulates calling `Utc::now()` or `Uuid::new_v4()` inline inside a multi-decision closure:
    // probe 0 binds `tick = 1` for atom 0, and when the tracer replays prefix `[true]` to
    // explore atom 1 (`p.discount.is_some()`), atom 0 produces `tick = 2` != `prefix_atoms[0]`.
    let clock = Cell::new(0i64);
    let plan = Product::plan().try_query(|p| {
        let tick = clock.get() + 1;
        clock.set(tick);
        p.price >= tick && p.discount.is_some()
    });
    assert!(matches!(plan, Err(CaptureError::ReplayDrift)));

    let probe = Cell::new(0);
    let plan = Product::plan().try_query(|p| {
        probe.set(probe.get() + 1);
        probe.get() == 1 && p.price >= 50
    });
    assert!(matches!(plan, Err(CaptureError::ReplayDrift)));
}

#[test]
fn fresh_capture_after_interrupted_replay_uses_current_parameters() {
    let interrupted = std::panic::catch_unwind(|| {
        Product::plan().query(|p| {
            if p.price >= 100 {
                panic!("interrupt the forced true branch");
            }
            false
        })
    });
    assert!(interrupted.is_err());

    let rows = sample_rows();
    for limit in [300, 200, 1_000] {
        let expected: Vec<_> = rows
            .iter()
            .filter(|p| {
                if p.available {
                    p.price < limit || p.price == 400
                } else {
                    p.price >= limit
                }
            })
            .map(|p| p.id)
            .collect();
        let actual: Vec<u64> = rows
            .query(|p| {
                if p.available {
                    p.price < limit || p.price == 400
                } else {
                    p.price >= limit
                }
            })
            .select(|p| p.id)
            .collect()
            .unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn bounds_intra_probe_arena_amplification() {
    // Even within a single probe (0 decisions), an arithmetic loop cannot grow `ExprId(u16)` without bound.
    let plan = Product::plan().try_query(|p| {
        let mut acc = p.price;
        for i in 1..=(MAX_ARENA_NODES as i64 + 10) {
            acc = acc + i;
        }
        acc >= 0
    });
    assert!(matches!(plan, Err(CaptureError::ArenaNodes)));
}

#[test]
fn bounds_exponential_pure_dynamic_cnf_amplification() {
    // Each additional disjunction doubles the number of paths that reach the next clause.
    let plan = Product::plan().try_query(|p| {
        (p.price == 1 || p.price == 2)
            && (p.price == 3 || p.price == 4)
            && (p.price == 5 || p.price == 6)
            && (p.price == 7 || p.price == 8)
            && (p.price == 9 || p.price == 10)
            && (p.price == 11 || p.price == 12)
            && (p.price == 13 || p.price == 14)
            && (p.price == 15 || p.price == 16)
            && (p.price == 17 || p.price == 18)
            && (p.price == 19 || p.price == 20)
            && (p.price == 21 || p.price == 22)
    });
    assert!(matches!(plan, Err(CaptureError::TotalDecisions)));
}

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
    title: String,
}

fn tickets() -> Vec<Ticket> {
    ["triage api", "api client", "client api", "UI", ""]
        .into_iter()
        .enumerate()
        .map(|(i, title)| Ticket {
            id: i as i64,
            open: i % 2 == 0,
            points: (i * 4) as i64,
            title: title.into(),
        })
        .collect()
}

#[test]
fn dynamic_capture_refusal_survives_staging_and_an_empty_source() {
    let keywords = [
        "triage", "api", "client", "UI", "data", "tests", "build", "qa", "docs",
    ];
    let wanted = |t: &TicketProxy| keywords.iter().filter(|kw| t.title.contains(kw)).count() >= 2;
    let rows = tickets();
    // 8 independent binary decisions visit 256 leaves, exactly 2,048 reads.
    for terms in [&keywords[..7], &keywords[..8]] {
        let plan =
            Ticket::try_rule(|t| terms.iter().filter(|kw| t.title.contains(kw)).count() >= 2)
                .unwrap();
        assert_eq!(rows.query(plan.test()).count(), Ok(3));
    }
    assert!(matches!(
        Ticket::try_rule(wanted),
        Err(CaptureError::TotalDecisions)
    ));
    assert_eq!(
        rows.query(wanted).count(),
        Err(EvalError::Capture(CaptureError::TotalDecisions))
    );
    let plan = Ticket::rule(wanted);
    assert_eq!(
        rows[..0].query(plan.test()).take(0).count(),
        Err(EvalError::Capture(CaptureError::TotalDecisions))
    );
    assert_eq!(
        rows.query(|t| t.open).then(&plan).exists(),
        Err(EvalError::Capture(CaptureError::TotalDecisions))
    );
    assert_eq!(
        rows.query(wanted).select(|t| t.id).count(),
        Err(EvalError::Capture(CaptureError::TotalDecisions))
    );
    assert_eq!(rows.query(|t| t.open).count(), Ok(3));
}

#[test]
fn individual_probe_and_parameter_limits_are_typed() {
    use linqr::ir::MAX_DECISIONS_PER_PROBE;
    let plan = Ticket::plan().try_query(|t| {
        (0..=MAX_DECISIONS_PER_PROBE)
            .filter(|_| t.points >= 8)
            .count()
            >= 2
    });
    assert!(matches!(plan, Err(CaptureError::DecisionsPerProbe)));

    let plan = Rule::<Ticket>::try_from_expr(|arena| {
        for n in 0..=MAX_ARENA_NODES {
            arena.alloc_param_id(Scalar::U64(n as u64));
        }
        arena.intern(linqr::ir::ExprNode::ConstBool(true))
    });
    assert!(matches!(
        plan,
        Err(linqr::PlanAlgebraError::Capture(
            CaptureError::ArenaParameters
        ))
    ));
}

#[test]
fn user_panics_are_not_replaced_by_a_capture_refusal() {
    let panic = std::panic::catch_unwind(|| {
        Ticket::try_rule(|t| -> bool {
            for _ in 0..=linqr::ir::MAX_DECISIONS_PER_PROBE {
                let _ = t.points >= 8;
            }
            std::panic::panic_any(41u32);
        })
    });
    assert_eq!(
        panic.unwrap_err().downcast::<u32>().map(|n| *n).unwrap(),
        41
    );
}

#[test]
fn threshold_keyword_search_agrees_with_rust_for_both_frontends() {
    let rows = tickets();
    let mut keywords: Vec<String> = (0..70).map(|i| format!("unused{i}")).collect();
    keywords.extend([
        "api".to_owned(),
        "client".to_owned(),
        "api".to_owned(),
        String::new(),
    ]);
    for terms in [&keywords[..], &keywords[..0]] {
        for minimum in [0, 1, 2, 3, 4, terms.len() + 1, usize::MAX] {
            let expected = rows
                .iter()
                .filter(|t| terms.iter().filter(|term| t.title.contains(*term)).count() >= minimum)
                .count();
            assert_eq!(
                rows.query(|t| t.title.contains_at_least(terms, minimum))
                    .count(),
                Ok(expected)
            );
            assert_eq!(
                rows.query(q!(|t| t.title.contains_at_least(terms, minimum)))
                    .count(),
                Ok(expected)
            );
        }
    }
}

#[test]
fn named_predicate_reuses_its_plan_and_original_bound_values() {
    let rows = tickets();
    let mut minimum = 8;
    let urgent = Ticket::rule(|t| t.points >= minimum);
    minimum = 16;
    let newer = Ticket::rule(|t| t.points >= minimum);
    assert_eq!(rows.query(urgent.test()).count(), Ok(3));
    assert_eq!(rows.query(newer.test()).count(), Ok(1));
    assert_eq!(rows.query(|t| t.open).then(&urgent).count(), Ok(2));
    assert_eq!(rows.take(2).then(&urgent).count(), Ok(0));
}

#[test]
fn nested_unadorned_capture_preserves_outer_driver_state() {
    let rows = sample_rows();
    let matched: Vec<u64> = rows
        .query(|p| {
            let min_vip_count = rows
                .query(|inner| inner.available && inner.tier == Tier::Vip && inner.price >= 300)
                .count()
                .unwrap() as i64;
            let _caught = std::panic::catch_unwind(|| {
                let _ = Product::plan().query(|bad| {
                    if bad.price >= 100 {
                        panic!("inner unwind does not clobber outer capture");
                    }
                    false
                });
            });
            p.available && p.price >= min_vip_count * 200 && p.discount.is_some()
        })
        .order_by(|p| {
            let _inner_sort = Product::plan().order_by(|x| (x.tier, x.id));
            p.id
        })
        .select(|p| p.id)
        .all()
        .unwrap();

    // `min_vip_count` is 2 (ids 1 and 2), so `price >= 400 && available && discount.is_some()` yields [1, 2].
    assert_eq!(matched, vec![1, 2]);
}

#[derive(Queryable, Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Draft,
    Review,
    Approved,
    Archived,
}

#[derive(Queryable)]
struct WideEntity {
    id: u64,
    b0: bool,
    b1: bool,
    b2: bool,
    b3: bool,
    b4: bool,
    b5: bool,
    b6: bool,
    b7: bool,
    b8: bool,
    b9: bool,
    s0: Stage,
    s1: Stage,
    s2: Stage,
    amount: i64,
    note: Option<String>,
}

fn filter_wide_entities(
    rows: &[WideEntity],
    min_amount: i64,
) -> Result<Vec<&WideEntity>, EvalError> {
    rows.query(q!(|r| r.b0
        && !r.b9
        && (r.s0 == Stage::Approved
            || matches!(r.s1, Stage::Review | Stage::Approved))))
        .query(q!(|r| r.amount >= min_amount && r.note.is_none()))
        .collect()
}

#[test]
fn wide_entity_executes_with_all_capture_spellings() {
    let make = |id, b0, b9, s0, s1, amount, note: Option<&str>| WideEntity {
        id,
        b0,
        b1: false,
        b2: true,
        b3: false,
        b4: false,
        b5: false,
        b6: false,
        b7: false,
        b8: false,
        b9,
        s0,
        s1,
        s2: Stage::Draft,
        amount,
        note: note.map(str::to_owned),
    };
    let rows = vec![
        make(1, true, false, Stage::Approved, Stage::Draft, 500, None),
        make(2, true, true, Stage::Approved, Stage::Approved, 900, None),
        make(3, true, false, Stage::Draft, Stage::Review, 450, None),
        make(
            4,
            true,
            false,
            Stage::Approved,
            Stage::Draft,
            600,
            Some("hold"),
        ),
        make(5, true, false, Stage::Draft, Stage::Review, 200, None),
    ];

    let via_plain = rows
        .query(|r| {
            r.b0 && !r.b9
                && (r.s0 == Stage::Approved || r.s1 == Stage::Review || r.s1 == Stage::Approved)
        })
        .query(|r| r.amount >= 400 && r.note.is_none())
        .select(|r| r.id)
        .all()
        .unwrap();
    assert_eq!(via_plain, [1, 3]);
    let via_helper = filter_wide_entities(&rows, 400).unwrap();
    let via_q: Vec<&WideEntity> = rows
        .query(q!(|r| r.b0
            && !r.b9
            && (r.s0 == Stage::Approved
                || matches!(r.s1, Stage::Review | Stage::Approved))))
        .query(q!(|r| r.amount >= 400 && r.note.is_none()))
        .collect()
        .unwrap();

    let helper_ids: Vec<u64> = via_helper.iter().map(|r| r.id).collect();
    let q_ids: Vec<u64> = via_q.iter().map(|r| r.id).collect();
    assert_eq!(helper_ids, vec![1, 3]);
    assert_eq!(q_ids, vec![1, 3]);
}

#[derive(Queryable)]
struct Pair {
    have: Option<i64>,
    want: Option<i64>,
}

#[test]
fn optional_comparisons_have_one_meaning_in_both_frontends() {
    let rows: Vec<_> = [None, Some(0), Some(1)]
        .into_iter()
        .flat_map(|have| [None, Some(0), Some(1)].map(|want| Pair { have, want }))
        .collect();
    macro_rules! compare {
        ($r:ident, $expr:expr) => {{
            let expected: Vec<_> = rows
                .iter()
                .filter(|$r| $expr)
                .map(|p| (p.have, p.want))
                .collect();
            let plain = Pair::plan().query(|$r| $expr);
            let explicit = Pair::plan().query(q!(|$r| $expr));
            assert_eq!(plain.describe(), explicit.describe());
            assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
            for plan in [plain, explicit] {
                assert_eq!(
                    plan.on(&rows).select(|p| (p.have, p.want)).all().unwrap(),
                    expected
                );
            }
            assert_eq!(rows.query(|$r| $expr).count(), Ok(expected.len()));
            assert_eq!(rows.query(q!(|$r| $expr)).count(), Ok(expected.len()));
        }};
    }
    compare!(r, r.have == r.want);
    compare!(r, r.have != r.want);
    compare!(r, r.have == r.have);
    for value in [None, Some(0), Some(1)] {
        compare!(r, r.have == value);
        compare!(r, r.have != value);
    }
}

#[test]
fn computed_membership_uses_the_same_operand_in_both_frontends() {
    let rows = sample_rows();
    let expected = rows.iter().filter(|p| p.name.trim() == "GPU").count();
    for plan in [
        Product::rule(|p| p.name.trim().is_in(["GPU".to_owned()])),
        Product::rule(q!(|p| p.name.trim().is_in(["GPU".to_owned()]))),
    ] {
        assert_eq!(rows.query(plan.test()).count(), Ok(expected));
    }
}

fn attributed_pair_count(rows: &Vec<Pair>) -> Result<usize, EvalError> {
    rows.query(q!(|r| r.have == r.want)).count()
}

#[test]
fn attributed_comparisons_use_the_shared_nullable_operation() {
    let rows = vec![
        Pair {
            have: None,
            want: None,
        },
        Pair {
            have: Some(7),
            want: None,
        },
    ];
    assert_eq!(attributed_pair_count(&rows), Ok(1));
}

#[test]
fn integer_normalization_and_expression_order_are_shared() {
    let plain = Product::plan().query(|p| p.price > 399);
    let explicit = Product::plan().query(q!(|p| p.price > 399));
    let canonical = Product::plan().query(|p| p.price >= 400);
    for plan in [plain, explicit] {
        assert_eq!(plan.describe(), canonical.describe());
        assert_eq!(plan.params_unredacted(), canonical.params_unredacted());
    }
    let rows = [Line {
        price: i64::MAX,
        units: 0,
        owner: None,
        exempt: false,
    }];
    // The earlier operand determines which error is observed. A commutative
    // operation cannot freely swap checked operands to improve its cache key.
    for plan in [
        Line::plan().select(|l| (l.price / l.units) + (l.price + 1)),
        Line::plan().select(q!(|l| (l.price / l.units) + (l.price + 1))),
    ] {
        assert_eq!(plan.on(&rows).all(), Err(EvalError::DivisionByZero));
    }
}

#[test]
fn optional_text_accepts_an_untyped_none_and_a_borrowed_literal() {
    let rows = sample_rows();
    assert_eq!(rows.query(|p| p.tag == None).count(), Ok(2));
    assert_eq!(rows.query(q!(|p| p.tag == None)).count(), Ok(2));
    assert_eq!(rows.query(|p| p.tag == Some("INTERNAL")).count(), Ok(1));
    assert_eq!(
        rows.query(q!(|p| None != p.tag && p.tag == Some("INTERNAL")))
            .count(),
        Ok(1)
    );
    let tag = Some("INTERNAL".to_owned());
    assert_eq!(rows.query(q!(|p| p.tag == tag)).count(), Ok(1));
}

#[allow(
    clippy::redundant_comparisons,
    reason = "exercise equivalent comparisons during capture replay"
)]
#[test]
fn capture_visits_reachable_paths_and_reuses_answers() {
    let calls = Cell::new(0);
    let probe = |test: fn(&WideEntityProxy) -> bool| {
        calls.set(0);
        WideEntity::plan()
            .try_query(|p| {
                calls.set(calls.get() + 1);
                test(p)
            })
            .unwrap();
        calls.get()
    };
    assert_eq!(probe(|_| true), 1);
    assert_eq!(probe(|p| p.amount > 3), 2);
    assert_eq!(probe(|p| p.b9), 2);
    assert_eq!(probe(|p| p.b9 && p.b0 && p.b9), 3);
    assert_eq!(
        probe(|p| p.b0 || p.b1 || p.b2 || p.b3 || p.b4 || p.b5 || p.b6 || p.b7 || p.b8 || p.b9),
        11
    );
    assert_eq!(probe(|p| p.b9 && (p.amount > 3 || p.b0)), 4);
    assert_eq!(probe(|p| p.amount > 3 && p.amount > 3), 2);
    calls.set(0);
    let _ = WideEntity::plan().select(|p| {
        calls.set(calls.get() + 1);
        (p.amount, p.id)
    });
    assert_eq!(calls.get(), 1);
}

#[test]
fn replay_checks_native_identity_and_restores_pending_reads() {
    let first = Cell::new(true);
    let drift = WideEntity::try_rule(|p| if first.replace(false) { p.b0 } else { p.b9 });
    assert!(matches!(drift, Err(CaptureError::ReplayDrift)));
    let nested = WideEntity::plan().query(|p| {
        let left = p.b9;
        let _ = Ticket::plan().query(|t| t.open);
        left && p.b0
    });
    assert_eq!(
        nested.describe(),
        WideEntity::plan().query(q!(|p| p.b9 && p.b0)).describe()
    );
}

#[derive(Projection, Debug, PartialEq)]
struct Bits {
    a: bool,
    b: bool,
    c: bool,
    d: bool,
    e: bool,
    f: bool,
    g: bool,
    h: bool,
}

#[test]
fn wide_projections_and_self_join_bind_each_flag_to_its_own_row() {
    let rows = vec![
        Bits {
            a: true,
            b: false,
            c: false,
            d: false,
            e: true,
            f: false,
            g: true,
            h: false,
        },
        Bits {
            a: false,
            b: true,
            c: true,
            d: true,
            e: true,
            f: false,
            g: true,
            h: true,
        },
    ];
    let q = Bits::plan().query(|p| p.h && !p.a);
    assert_eq!(
        q.describe(),
        Bits::plan().query(q!(|p| p.h && !p.a)).describe()
    );
    assert_eq!(q.on(&rows).count(), Ok(1));
    assert_eq!(
        rows.order_by(|p| p.h).select(|p| (p.a, p.h)).all().unwrap(),
        [(true, false), (false, true)]
    );
    assert_eq!(
        rows.join(rows.on(|l, r| l.e == r.e))
            .query(|l, r| l.a && !r.a && r.h)
            .select(|l, r| (r.h, l.h))
            .all()
            .unwrap(),
        [(true, false)]
    );
}

#[test]
fn direct_comparisons_keep_their_binding_order_when_the_tree_grows() {
    let min = 300;
    let plain = Product::plan().query(|p| p.price >= min && p.category == "GPU");
    let explicit = Product::plan().query(q!(|p| p.price >= min && p.category == "GPU"));
    assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
    assert_eq!(plain.describe(), explicit.describe());

    let rows = sample_rows();
    let ceiling = 950;
    let range =
        Product::plan().query(|p| p.price >= min && p.price < ceiling && p.category == "GPU");
    let exact = Product::plan().query(q!(|p| p.price >= min
        && p.price < ceiling
        && p.category == "GPU"));
    assert_eq!(range.params_unredacted(), exact.params_unredacted());
    assert_eq!(range.describe(), exact.describe());
    let by_threshold = |min| Product::rule(|p| p.price > min);
    let early = by_threshold(299);
    let late = by_threshold(949);
    for (filter, value) in [(&early, 299), (&late, 949), (&early, 299)] {
        let expected = rows.iter().filter(|p| p.price > value).count();
        assert_eq!(rows.query(filter.test()).count(), Ok(expected));
        assert_eq!(
            rows.query(filter.test()).query(|p| p.available).count(),
            Ok(rows
                .iter()
                .filter(|p| p.price > value && p.available)
                .count())
        );
    }
}

#[allow(
    clippy::redundant_comparisons,
    clippy::neg_cmp_op_on_partial_ord,
    reason = "exercise equivalent and negated comparisons during capture replay"
)]
#[test]
fn compact_predicates_retain_both_replay_outcomes() {
    let rows = tickets();
    let calls = Cell::new(0);
    let direct = Ticket::rule(|t| {
        calls.set(calls.get() + 1);
        t.points > 7 && t.points >= 8
    });
    assert_eq!(calls.get(), 2);
    assert_eq!(rows.query(direct.test()).count(), Ok(3));

    assert_eq!(rows.query(|t| !(t.points > 7)).count(), Ok(2));
    assert_eq!(
        rows.query(|t| if t.points > 7 { t.open } else { !t.open })
            .count(),
        Ok(rows.iter().filter(|t| (t.points > 7) == t.open).count())
    );
    let drift = Cell::new(4);
    assert!(matches!(
        Ticket::try_rule(|t| t.points >= drift.replace(8)),
        Err(CaptureError::ReplayDrift)
    ));
}

#[test]
fn single_measure_and_checked_fallback_observe_the_same_rows() {
    let rows = tickets();
    let open = Ticket::rule(|t| t.open);
    let calls = Cell::new(0);
    let sum = rows.query(open.test()).sum(|t| {
        calls.set(calls.get() + 1);
        t.points
    });
    assert_eq!(calls.get(), 1);
    assert_eq!(sum, rows.query(open.test()).sum(q!(|t| t.points)));
    assert_eq!(
        rows.query(open.test()).sum(|t| 9 / t.points),
        Err(EvalError::DivisionByZero)
    );
    assert_eq!(
        rows.query(open.test()).sum(q!(|t| 9 / t.points)),
        Err(EvalError::DivisionByZero)
    );
    let guarded = rows
        .query(open.test())
        .sum(|t| if t.points > 0 { 9 / t.points } else { t.points });
    assert_eq!(guarded, Ok(1));
    assert_eq!(
        guarded,
        rows.query(open.test())
            .sum(q!(|t| if t.points > 0 { 9 / t.points } else { t.points }))
    );
}

#[test]
fn proxy_fields_are_local_to_their_capture() {
    #[derive(Queryable)]
    struct Key {
        id: i64,
    }

    let rows = tickets();
    let keys = vec![Key { id: 2 }];
    let rejected = CaptureError::ForeignCapture;
    let outer = Ticket::try_rule(|o| {
        // Same field number, a different field number, an expression and a native flag.
        assert_eq!(Key::try_rule(|i| i.id == o.id).err(), Some(rejected));
        assert_eq!(Key::try_rule(|i| o.points == i.id).err(), Some(rejected));
        assert_eq!(Key::try_rule(|_| o.id >= 1).err(), Some(rejected));
        let next = o.points + 1;
        assert_eq!(Key::try_rule(|i| i.id == next).err(), Some(rejected));
        assert_eq!(Key::try_rule(|_| o.open).err(), Some(rejected));
        assert_eq!(
            Key::plan().select(|_| o.points).capture_error(),
            Some(rejected)
        );
        assert_eq!(
            Key::plan().order_by(|_| o.points).capture_error(),
            Some(rejected)
        );
        o.open && keys.query(|k| k.id == 2).exists().unwrap()
    })
    .unwrap();
    assert_eq!(rows.query(outer.test()).count(), Ok(3));
    assert_eq!(
        rows.with(keys.on(|a, b| a.id == b.id))
            .select(|r| r.id)
            .all(),
        Ok(vec![2])
    );
}

#[test]
fn a_proxy_cannot_survive_capture_or_alias_a_later_run() {
    let saved = Cell::new(None);
    let _ = Ticket::rule(|t| {
        saved.set(Some(t.points));
        true
    });
    assert_eq!(
        Ticket::try_rule(|t| t.points == saved.get().unwrap()).err(),
        Some(CaptureError::ForeignCapture)
    );
}

#[test]
fn composed_explicit_predicates_cannot_exchange_same_typed_slots() {
    use linqr::explicit::{Pred, Q};
    let _outer = Ticket::rule(|outer| {
        let foreign: Pred = (q!(|t: &TicketProxy| t.points == 12))(outer);
        let inner = Ticket::rule(|inner| {
            let _local = (q!(|t: &TicketProxy| t.id == 1))(inner);
            Q(foreign.0)
        });
        let rejected = Some(CaptureError::ForeignCapture);
        assert_eq!(inner.capture_error(), rejected);
        assert_eq!(
            Ticket::plan().select(|_| Q(foreign.0)).capture_error(),
            rejected
        );
        assert_eq!(
            Ticket::plan().order_by(|_| Q(foreign.0)).capture_error(),
            rejected
        );
        let nested = Ticket::rule(|inner| {
            linqr::explicit::with_arena(inner, |a| Q(linqr::expression::ops::not(a, foreign.0)))
        });
        assert_eq!(nested.capture_error(), rejected);
        let borrowed = Ticket::rule(|inner| {
            let _local = (q!(|t: &TicketProxy| t.id == 1))(inner);
            (q!(|t: &TicketProxy| t.points == 12))(outer)
        });
        assert_eq!(borrowed.capture_error(), rejected);
        foreign
    });
}

#[test]
fn composed_raw_roots_refuse_invalid_slots() {
    use linqr::explicit::{Ex, Q};
    use linqr::ir::ExprId;
    let forged = Ticket::rule(|_| Q(Ex::<bool>::new(ExprId(99))));
    assert_eq!(forged.capture_error(), Some(CaptureError::InvalidReference));
    let forged = Ticket::rule(|_| linqr::capture::Val::<bool>::new(ExprId(99)));
    assert_eq!(forged.capture_error(), Some(CaptureError::InvalidReference));
    let missing = Ticket::rule(|_| linqr::capture::Val::<bool>::field(linqr::ir::FieldId(99)));
    assert_eq!(
        missing.capture_error(),
        Some(CaptureError::InvalidReference)
    );
    let wrong_kind = |p: &TicketProxy| {
        let _integer = (q!(|t: &TicketProxy| t.points))(p);
        Q(Ex::<bool>::new(ExprId(0)))
    };
    let rejected = CaptureError::InvalidReference;
    assert_eq!(Ticket::rule(wrong_kind).capture_error(), Some(rejected));
    assert_eq!(
        tickets().query(wrong_kind).count(),
        Err(EvalError::Capture(rejected))
    );
    let wrong_kind = Ticket::rule(|t| {
        let _integer = t.id + 1;
        linqr::capture::Val::<bool>::new(ExprId(0))
    });
    assert_eq!(wrong_kind.capture_error(), Some(rejected));
}

#[test]
fn a_flat_helper_cannot_lend_a_proxy_to_an_inner_capture() {
    use linqr::capture::Val;
    let outer = i64::rule(|x| {
        let inner = i64::rule(|_| (q!(|n: &Val<i64>| *n == 7))(x));
        assert_eq!(inner.capture_error(), Some(CaptureError::ForeignCapture));
        (q!(|n: &Val<i64>| *n == 3))(x)
    });
    assert_eq!(outer.capture_error(), None);
}
