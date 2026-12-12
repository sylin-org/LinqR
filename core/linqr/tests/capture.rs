//! Closure capture: std mirrors, canonical equivalence of rewritten predicates, the replay
//! drift trap for non-deterministic closures, and the arena and decision amplification caps.

use linqr::ir::{eval_unfused_rows, MAX_ARENA_NODES};
use linqr::prelude::*;
use linqr_fixture::*;
use std::cell::Cell;

fn sample_rows() -> Vec<Product> {
    vec![
        Product {
            id: 1, tenant_id: 10, name: "  RTX 3060 Ti  ".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Vip, price: 400, discount: Some(25), tag: None,
        },
        Product {
            id: 2, tenant_id: 10, name: "RX 7900 XTX".into(), category: "GPU".into(),
            available: true, featured: true, adult_only: false,
            tier: Tier::Vip, price: 950, discount: Some(100), tag: Some("FLAGSHIP".into()),
        },
        Product {
            id: 3, tenant_id: 10, name: "RTX 3050".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 250, discount: None, tag: Some("INTERNAL".into()),
        },
        Product {
            id: 4, tenant_id: 10, name: "Thin Client".into(), category: "Node".into(),
            available: false, featured: true, adult_only: true,
            tier: Tier::Standard, price: 120, discount: Some(10), tag: None,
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
            && matches!(p.tier, Tier::Clearance | Tier::Vip)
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

#[test]
#[should_panic(expected = "Nondeterministic inline closure drift detected")]
fn traps_inline_nondeterministic_value_drift_across_replay() {
    // Simulates calling `Utc::now()` or `Uuid::new_v4()` inline inside a multi-decision closure:
    // probe 0 binds `tick = 1` for atom 0, and when `step_dynamic` replays prefix `[true]` to
    // explore atom 1 (`p.discount.is_some()`), atom 0 produces `tick = 2` != `prefix_atoms[0]`.
    let clock = Cell::new(0i64);
    let _ = Product::plan().query(|p| {
        let tick = clock.get() + 1;
        clock.set(tick);
        p.price >= tick && p.discount.is_some()
    });
}

#[test]
fn fresh_capture_after_interrupted_replay_uses_current_parameters() {
    let interrupted = std::panic::catch_unwind(|| {
        Product::plan().query(|p| {
            if p.price >= 100 { panic!("interrupt the forced true branch"); }
            false
        })
    });
    assert!(interrupted.is_err());

    let rows = sample_rows();
    for limit in [300, 200, 1_000] {
        let expected: Vec<_> = rows.iter()
            .filter(|p| if p.available { p.price < limit || p.price == 400 } else { p.price >= limit })
            .map(|p| p.id).collect();
        let actual: Vec<u64> = rows.query(|p| {
            if p.available { p.price < limit || p.price == 400 } else { p.price >= limit }
        }).select(|p| p.id).collect_into().unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
#[should_panic(expected = "MAX_ARENA_NODES")]
fn bounds_intra_probe_arena_amplification() {
    // Even within a single probe (0 decisions), an arithmetic loop cannot grow `ExprId(u16)` without bound.
    let _ = Product::plan().query(|p| {
        let mut acc = p.price;
        for i in 1..=(MAX_ARENA_NODES as i64 + 10) {
            acc = acc + i;
        }
        acc >= 0
    });
}

#[test]
#[should_panic(expected = "MAX_TOTAL_DECISIONS")]
fn bounds_exponential_pure_dynamic_cnf_amplification() {
    // A pure closure with no static booleans (`STATIC_BRANCH_STATES` unaffected),
    // chaining `(p.price == 1 || p.price == 2) && ...` across 14 clauses (2^14 > 2048).
    let _ = Product::plan().query(|p| {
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
}

#[test]
fn nested_unadorned_capture_preserves_outer_driver_state() {
    let rows = sample_rows();
    let matched: Vec<u64> = rows
        .query(|p| {
            let min_vip_count = rows
                .query(|inner| inner.available && inner.tier == Tier::Vip && inner.price >= 300)
                .count().unwrap() as i64;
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
        .to_vec().unwrap();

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

#[linqr::queries]
fn filter_wide_entities(rows: &[WideEntity], min_amount: i64) -> Result<Vec<&WideEntity>, EvalError> {
    let out: Result<Vec<_>, _> = rows
        .query(|r| r.b0 && !r.b9 && (r.s0 == Stage::Approved || matches!(r.s1, Stage::Review | Stage::Approved)))
        .and(|r| r.amount >= min_amount && r.note.is_none());
    out
}

#[test]
fn wide_entity_exceeding_64_states_executes_via_q_and_queries_attribute() {
    assert_eq!(WideEntity::STATIC_STATES, (1 << 10) * 4 * 4 * 4);
    let make = |id, b0, b9, s0, s1, amount, note: Option<&str>| WideEntity {
        id,
        b0, b1: false, b2: true, b3: false, b4: false,
        b5: false, b6: false, b7: false, b8: false, b9,
        s0, s1, s2: Stage::Draft,
        amount,
        note: note.map(str::to_owned),
    };
    let rows = vec![
        make(1, true, false, Stage::Approved, Stage::Draft, 500, None),
        make(2, true, true, Stage::Approved, Stage::Approved, 900, None),
        make(3, true, false, Stage::Draft, Stage::Review, 450, None),
        make(4, true, false, Stage::Approved, Stage::Draft, 600, Some("hold")),
        make(5, true, false, Stage::Draft, Stage::Review, 200, None),
    ];

    let via_attr = filter_wide_entities(&rows, 400).unwrap();
    let via_q: Vec<&WideEntity> = rows
        .query(q!(|r| r.b0 && !r.b9 && (r.s0 == Stage::Approved || matches!(r.s1, Stage::Review | Stage::Approved))))
        .and(q!(|r| r.amount >= 400 && r.note.is_none()))
        .collect_into().unwrap();

    let attr_ids: Vec<u64> = via_attr.iter().map(|r| r.id).collect();
    let q_ids: Vec<u64> = via_q.iter().map(|r| r.id).collect();
    assert_eq!(attr_ids, vec![1, 3]);
    assert_eq!(q_ids, vec![1, 3]);
}
