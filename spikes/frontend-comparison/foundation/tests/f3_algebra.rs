//! F3 — Ordered `LogicalStage` Algebra, Fusion Barriers & Three-Oracle Property-Based Equivalence.
//!
//! Compares THREE independent execution paths across randomized datasets and stage pipelines:
//!   - Path A: `eval_unfused_rows` (Naive sequential stage interpreter — Ground Truth Oracle)
//!   - Path B: `eval_fused_rows`   (Multi-block Stage Fuser evaluator)
//!   - Path C: `SqliteDriver`      (Compiled SQLite SQL executed on live `rusqlite::Connection`)

use linqr_foundation::ir::{
    eval_fused_rows, eval_unfused_rows, lower_to_physical, ProjectionShape, TerminalDemand,
};
use linqr_foundation::prelude::*;
use linqr_foundation::tck::rows_match_by_order_state;
use proptest::prelude::*;
use std::sync::Arc;

fn stage_order_fixture() -> Vec<Product> {
    (1..=8)
        .map(|i| Product {
            id: i,
            tenant_id: 1,
            name: format!("Item-{i}"),
            category: if i % 2 == 0 { "Even".into() } else { "Odd".into() },
            // IDs 1, 2 are NOT available; IDs 3..=8 ARE available!
            available: i >= 3,
            featured: i % 3 == 0,
            adult_only: false,
            tier: match i % 3 {
                0 => Tier::Vip,
                1 => Tier::Standard,
                _ => Tier::Clearance,
            },
            price: (i as i64) * 100,
            discount: if i % 2 == 0 { Some(20) } else { None },
            tag: None,
        })
        .collect()
}

#[tokio::test]
async fn f3_distinguishes_take_then_filter_from_filter_then_take_across_all_three_oracles() {
    let data = stage_order_fixture();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data).unwrap()));

    // Query A: `order_by(id).take(4).query(|p| p.available)`
    // Takes IDs [1, 2, 3, 4], THEN filters `available` -> MUST yield [3, 4] (2 rows)!
    let plan_take_first = Product::plan().order_by(|p| p.id).take(4).query(|p| p.available);
    let unfused_a = eval_unfused_rows(None, &plan_take_first, &data).unwrap();
    let (tpl_a, params_a) = lower_to_physical(
        None,
        &plan_take_first,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    );
    assert_eq!(tpl_a.blocks.len(), 2, "Take -> Filter must create a 2-block fusion barrier!");
    let fused_a = eval_fused_rows(&tpl_a, &params_a, &data).unwrap();
    let sql_a: Vec<Product> = db.order_by(|p| p.id).take(4).query(|p| p.available).await.unwrap();

    assert_eq!(unfused_a, fused_a);
    assert_eq!(unfused_a, sql_a);
    assert_eq!(sql_a.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);

    // Query B: `order_by(id).query(|p| p.available).take(4)`
    // Filters `available` [3..=8], THEN takes 4 -> MUST yield [3, 4, 5, 6] (4 rows) in ONE fused block!
    let plan_filter_first = Product::plan().order_by(|p| p.id).query(|p| p.available).take(4);
    let unfused_b = eval_unfused_rows(None, &plan_filter_first, &data).unwrap();
    let (tpl_b, params_b) = lower_to_physical(
        None,
        &plan_filter_first,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    );
    assert_eq!(tpl_b.blocks.len(), 1, "Sort -> Filter -> Take must fuse into 1 QueryBlock!");
    let fused_b = eval_fused_rows(&tpl_b, &params_b, &data).unwrap();
    let sql_b: Vec<Product> = db.order_by(|p| p.id).query(|p| p.available).take(4).await.unwrap();

    assert_eq!(unfused_b, fused_b);
    assert_eq!(unfused_b, sql_b);
    assert_eq!(sql_b.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4, 5, 6]);
}

#[tokio::test]
async fn f3_fuses_take_then_skip_and_preserves_take_zero_cardinality() {
    let data = stage_order_fixture();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data).unwrap()));

    // `order_by(id).take(6).skip(2)` -> items [1..=6] skip 2 -> [3, 4, 5, 6] (4 items, NOT 6!)
    let plan = Product::plan().order_by(|p| p.id).take(6).skip(2);
    let unfused = eval_unfused_rows(None, &plan, &data).unwrap();
    let (tpl, params) = lower_to_physical(
        None,
        &plan,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    );
    assert_eq!(tpl.blocks.len(), 1);
    let fused = eval_fused_rows(&tpl, &params, &data).unwrap();
    let sql_rows: Vec<Product> = db.order_by(|p| p.id).take(6).skip(2).await.unwrap();
    let sql_cnt: usize = db.order_by(|p| p.id).take(6).skip(2).await.unwrap();

    assert_eq!(unfused, fused);
    assert_eq!(unfused, sql_rows);
    assert_eq!(sql_cnt, 4);
    assert_eq!(sql_rows.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4, 5, 6]);

    // `.take(0)` across `Option<Product>`, `usize`, and `bool`:
    let opt_zero: Option<Product> = db.query(|p| p.available).take(0).await.unwrap();
    let cnt_zero: usize = db.query(|p| p.available).take(0).await.unwrap();
    let bool_zero: bool = db.query(|p| p.available).take(0).await.unwrap();
    assert_eq!(opt_zero, None);
    assert_eq!(cnt_zero, 0);
    assert!(!bool_zero);
}

#[test]
fn f3_checked_arithmetic_does_not_reorder_fallible_expression_ahead_of_guard() {
    let mut data = stage_order_fixture();
    // Row 0 has `price = i64::MAX` which would overflow `p.price + 100`, EXCEPT `p.available == false`!
    data[0].available = false;
    data[0].price = i64::MAX;

    let plan = Product::plan()
        .query(|p| p.available)
        .query(|p| (p.price + 100) >= 300);

    let unfused = eval_unfused_rows(None, &plan, &data).unwrap();
    let (tpl, params) = lower_to_physical(
        None,
        &plan,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    );
    let fused = eval_fused_rows(&tpl, &params, &data).unwrap();
    assert_eq!(unfused, fused);
}

// --- Property-Based Three-Oracle Equivalence (`proptest`) ---
#[derive(Clone, Debug)]
enum OpStep {
    FilterAvailable,
    FilterMinPrice(i64),
    FilterTagNotInternal,
    FilterTierVipOrClearance,
    SortPriceDesc,
    SortCategoryAsc,
    SortIdAsc,
    Skip(usize),
    Take(usize),
}

fn arb_product(id: u64) -> impl Strategy<Value = Product> {
    (
        1u64..=2,
        prop_oneof![Just("Alpha".to_string()), Just("Café".to_string()), Just("100%_GPU".to_string())],
        prop_oneof![Just("GPU".to_string()), Just("Node".to_string())],
        any::<bool>(),
        any::<bool>(),
        0usize..3,
        -500i64..=1500,
        prop::option::of(0i64..=100),
        prop::option::of(prop_oneof![Just("INTERNAL".to_string()), Just("VIP".to_string())]),
    )
        .prop_map(move |(tenant_id, name, category, available, featured, tier_i, price, discount, tag)| {
            Product {
                id,
                tenant_id,
                name,
                category,
                available,
                featured,
                adult_only: false,
                tier: Tier::ALL[tier_i],
                price,
                discount,
                tag,
            }
        })
}

fn arb_dataset() -> impl Strategy<Value = Vec<Product>> {
    prop::collection::vec(0u8..1, 0..=12).prop_flat_map(|slots| {
        let strats: Vec<_> = (0..slots.len()).map(|i| arb_product((i + 1) as u64)).collect();
        strats
    })
}

fn arb_step() -> impl Strategy<Value = OpStep> {
    prop_oneof![
        Just(OpStep::FilterAvailable),
        (-200i64..=1200).prop_map(OpStep::FilterMinPrice),
        Just(OpStep::FilterTagNotInternal),
        Just(OpStep::FilterTierVipOrClearance),
        Just(OpStep::SortPriceDesc),
        Just(OpStep::SortCategoryAsc),
        Just(OpStep::SortIdAsc),
        (0usize..=4).prop_map(OpStep::Skip),
        (0usize..=6).prop_map(OpStep::Take),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(150))]

    #[test]
    fn f3_proptest_three_oracle_equivalence(
        dataset in arb_dataset(),
        steps in prop::collection::vec(arb_step(), 1..=6),
    ) {
        // Build `Plan` starting with deterministic total order (`order_by(|p| p.id)`) Whenever windows
        // appear so SQLite row identity across arbitrary `Skip`/`Take` sequences is 100% well-defined,
        // AND test unordered multiset equivalence when no windows appear!
        let has_window = steps.iter().any(|s| matches!(s, OpStep::Skip(_) | OpStep::Take(_)));
        let mut plan = Product::plan();
        if has_window {
            plan = plan.order_by(|p| p.id);
        }

        for step in &steps {
            plan = match *step {
                OpStep::FilterAvailable => plan.query(|p| p.available),
                OpStep::FilterMinPrice(m) => plan.query(move |p| p.price - p.discount.unwrap_or(0) >= m),
                OpStep::FilterTagNotInternal => plan.query(|p| p.tag != Some("INTERNAL")),
                OpStep::FilterTierVipOrClearance => {
                    plan.query(|p| matches!(p.tier, Tier::Clearance | Tier::Vip))
                }
                OpStep::SortPriceDesc => {
                    if has_window {
                        plan.order_by(|p| ((p.price, SortDir::Desc), p.id))
                    } else {
                        plan.order_by(|p| (p.price, SortDir::Desc))
                    }
                }
                OpStep::SortCategoryAsc => {
                    if has_window {
                        plan.order_by(|p| (p.category, p.id))
                    } else {
                        plan.order_by(|p| p.category)
                    }
                }
                OpStep::SortIdAsc => plan.order_by(|p| p.id),
                OpStep::Skip(n) => plan.skip(n),
                OpStep::Take(n) => plan.take(n),
            };
        }

        // ORACLE A: Unfused sequential stage interpreter
        let oracle_a = eval_unfused_rows(None, &plan, &dataset).unwrap();

        // ORACLE B: Fused multi-block `PhysicalTemplate` evaluator
        let (tpl_rows, params_rows) = lower_to_physical(
            None,
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        let oracle_b = eval_fused_rows(&tpl_rows, &params_rows, &dataset).unwrap();

        // ORACLE C: Compiled Live SQLite Execution (`rusqlite`)
        let store = SqliteStore::open_in_memory(&dataset).unwrap();
        let art_rows = SqliteCompiler::compile(&tpl_rows).unwrap();
        let oracle_c = store.exec_artifact_products(&art_rows, &params_rows).unwrap();

        let order_state = plan.order_state(OrderState::UnorderedBag);
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &oracle_b, order_state),
            "Unfused (A) != Fused (B) for steps={steps:?}, order_state={order_state:?}"
        );
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &oracle_c, order_state),
            "Unfused (A) != SQLite (C) for steps={steps:?}, sql={}",
            art_rows.sql
        );

        // Also verify `Count` and `Exists` demands against Oracle A!
        let (tpl_cnt, p_cnt) = lower_to_physical(None, &plan, TerminalDemand::Count);
        let art_cnt = SqliteCompiler::compile(&tpl_cnt).unwrap();
        let sql_cnt = store.exec_artifact_scalar_u64(&art_cnt, &p_cnt).unwrap() as usize;
        prop_assert_eq!(sql_cnt, oracle_a.len());

        let (tpl_ex, p_ex) = lower_to_physical(None, &plan, TerminalDemand::Exists);
        let art_ex = SqliteCompiler::compile(&tpl_ex).unwrap();
        let sql_ex = store.exec_artifact_scalar_u64(&art_ex, &p_ex).unwrap() != 0;
        prop_assert_eq!(sql_ex, !oracle_a.is_empty());
    }
}
