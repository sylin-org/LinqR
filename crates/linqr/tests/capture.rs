//! Closure capture: std mirrors, canonical equivalence of rewritten predicates, the replay
//! drift trap for non-deterministic closures, and the arena and decision amplification caps.

use linqr::ir::{
    eval_unfused_rows, lower_to_physical, ProjectionShape, TerminalDemand, MAX_ARENA_NODES,
};
use linqr::prelude::*;
use linqr_conformance::fixture::*;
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
fn canonicalizes_commuted_and_demorgan_equivalent_closures() {
    let p1 = Product::plan().query(|p| p.price >= 400 && p.category == "GPU" && p.available);
    let p2 = Product::plan().query(|p| !(!p.available || p.price <= 399 || p.category != "GPU"));
    let p3 = Product::plan().query(|p| 399 < p.price && p.available && p.category == "GPU");

    let (tpl1, binds1) = lower_to_physical(None, &p1, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let (tpl2, binds2) = lower_to_physical(None, &p2, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let (tpl3, binds3) = lower_to_physical(None, &p3, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));

    // Equal templates share one cache entry and one compiled artifact in every provider.
    assert!(tpl1 == tpl2, "commuted conjunction lowers to the same template");
    assert!(tpl1 == tpl3, "mirrored comparison lowers to the same template");
    assert_eq!(binds1, binds2);
    assert_eq!(binds1, binds3);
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
