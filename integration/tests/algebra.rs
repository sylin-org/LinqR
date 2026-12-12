//! The ordered stage algebra and its fusion barriers, checked by fixed cases and by property
//! tests that require every execution path to agree on randomized datasets and pipelines:
//!   - `eval_unfused_rows`: the naive sequential stage interpreter (ground truth)
//!   - `eval_fused_rows`: the evaluator of the fused multi-block template
//!   - `SqliteCompiler` and `JsonDocCompiler` artifacts run on SQLite and on the document provider,
//!     for plans captured by both frontends

#[path = "algebra/observable.rs"]
mod observable;

use linqr_storage::*;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::rows_match_by_order_state;
use linqr_jsondoc::*;
use linqr_mongodb::{live, MongoCompiler, MongoDatabase};
use linqr_sqlite::*;
use proptest::prelude::*;
use std::sync::Arc;

fn stage_order_fixture() -> Vec<Product> {
    (1..=8)
        .map(|i| Product {
            id: i,
            tenant_id: 1,
            name: format!("Item-{i}"),
            category: if i % 2 == 0 { "Even".into() } else { "Odd".into() },
            // IDs 1, 2 are not available; IDs 3..=8 are.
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
async fn distinguishes_take_then_filter_from_filter_then_take_across_all_three_oracles() {
    let data = stage_order_fixture();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data).unwrap()));

    // Query A: `order_by(id).take(4).query(|p| p.available)`
    // Takes IDs [1, 2, 3, 4], then filters `available` -> must yield [3, 4] (2 rows).
    let plan_take_first = Product::plan().order_by(|p| p.id).take(4).query(|p| p.available);
    let unfused_a = eval_unfused_rows(None, &plan_take_first, &data).unwrap();
    let (tpl_a, params_a) = lower_to_physical(
        None,
        &plan_take_first,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    ).unwrap();
    assert_eq!(tpl_a.blocks.len(), 2, "Take -> Filter must create a 2-block fusion barrier!");
    let fused_a = eval_fused_rows(&tpl_a, &params_a, &data).unwrap();
    let sql_a: Vec<Product> = db.order_by(|p| p.id).take(4).query(|p| p.available).await.unwrap();

    assert_eq!(unfused_a, fused_a);
    assert_eq!(unfused_a, sql_a);
    assert_eq!(sql_a.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);

    // Query B: `order_by(id).query(|p| p.available).take(4)`
    // Filters `available` [3..=8], then takes 4 -> must yield [3, 4, 5, 6] (4 rows) in one fused block.
    let plan_filter_first = Product::plan().order_by(|p| p.id).query(|p| p.available).take(4);
    let unfused_b = eval_unfused_rows(None, &plan_filter_first, &data).unwrap();
    let (tpl_b, params_b) = lower_to_physical(
        None,
        &plan_filter_first,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    ).unwrap();
    assert_eq!(tpl_b.blocks.len(), 1, "Sort -> Filter -> Take must fuse into 1 QueryBlock!");
    let fused_b = eval_fused_rows(&tpl_b, &params_b, &data).unwrap();
    let sql_b: Vec<Product> = db.order_by(|p| p.id).query(|p| p.available).take(4).await.unwrap();

    assert_eq!(unfused_b, fused_b);
    assert_eq!(unfused_b, sql_b);
    assert_eq!(sql_b.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4, 5, 6]);
}

#[tokio::test]
async fn fuses_take_then_skip_and_preserves_take_zero_cardinality() {
    let data = stage_order_fixture();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data).unwrap()));

    // `order_by(id).take(6).skip(2)` -> items [1..=6] skip 2 -> [3, 4, 5, 6] (4 items, not 6)
    let plan = Product::plan().order_by(|p| p.id).take(6).skip(2);
    let unfused = eval_unfused_rows(None, &plan, &data).unwrap();
    let (tpl, params) = lower_to_physical(
        None,
        &plan,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    ).unwrap();
    assert_eq!(tpl.blocks.len(), 1);
    let fused = eval_fused_rows(&tpl, &params, &data).unwrap();
    let sql_rows: Vec<Product> = db.order_by(|p| p.id).take(6).skip(2).await.unwrap();
    let sql_cnt = db.order_by(|p| p.id).take(6).skip(2).count().await.unwrap();

    assert_eq!(unfused, fused);
    assert_eq!(unfused, sql_rows);
    assert_eq!(sql_cnt, 4);
    assert_eq!(sql_rows.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4, 5, 6]);

    // `.take(0)` across `Option<Product>`, `.count()`, and `.exists()`:
    let opt_zero: Option<Product> = db.query(|p| p.available).take(0).await.unwrap();
    let cnt_zero = db.query(|p| p.available).take(0).count().await.unwrap();
    let bool_zero = db.query(|p| p.available).take(0).exists().await.unwrap();
    assert_eq!(opt_zero, None);
    assert_eq!(cnt_zero, 0);
    assert!(!bool_zero);
}

#[test]
fn checked_arithmetic_does_not_reorder_fallible_expression_ahead_of_guard() {
    let mut data = stage_order_fixture();
    // Row 0 has `price = i64::MAX`, which would overflow `p.price + 100`, but `p.available == false` guards it.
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
    ).unwrap();
    let fused = eval_fused_rows(&tpl, &params, &data).unwrap();
    assert_eq!(unfused, fused);

    let store = SqliteStore::open_in_memory(&data).unwrap();
    let sql_art = SqliteCompiler::compile(&tpl).unwrap();
    let sql_rows = store.exec_artifact_rows(&sql_art, &params).unwrap();
    assert_eq!(unfused, sql_rows);

    // Without the guard, SQLite's checked arithmetic reports the same EvalError::ArithmeticOverflow.
    let unguarded = Product::plan().query(|p| (p.price + 100) >= 300);
    assert_eq!(
        eval_unfused_rows(None, &unguarded, &data),
        Err(EvalError::ArithmeticOverflow)
    );
    let (bad_tpl, bad_params) = lower_to_physical(
        None,
        &unguarded,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    ).unwrap();
    let bad_art = SqliteCompiler::compile(&bad_tpl).unwrap();
    let bad_err = store.exec_artifact_rows(&bad_art, &bad_params).unwrap_err();
    assert!(matches!(bad_err, StorageError::Eval(EvalError::ArithmeticOverflow)));
}

// --- Property-based equivalence of the execution paths (`proptest`) ---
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

// Give each property its own collections. Replacing their small datasets also
// isolates shrink attempts, without creating a new collection and index per case.
fn mongo_database() -> Option<MongoDatabase> {
    let db = live::database().cloned().map(MongoDatabase::new);
    assert!(
        db.is_some() || std::env::var_os("LINQR_REQUIRE_LIVE_DATABASES").is_none(),
        "the live property gate requires MongoDB"
    );
    db
}

fn algebra_config() -> ProptestConfig {
    use proptest::test_runner::FileFailurePersistence;
    ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    }
}

#[test]
fn proptest_three_oracle_equivalence() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let scratch = mongo_database().map(|db| live::Fixture::new(&db));

    proptest!(ProptestConfig { cases: 150, ..algebra_config() }, |(
        dataset in arb_dataset(),
        steps in prop::collection::vec(arb_step(), 1..=6),
        threshold in -500i64..=1500,
    )| {
        let below = dataset.iter().any(|p| p.price < threshold);
        prop_assert_eq!(dataset.query(|p| p.price < threshold).exists().unwrap(), below);
        prop_assert_eq!(dataset.query(q!(|p| p.price < threshold)).exists().unwrap(), below);
        let kept = dataset.iter().filter(|p| p.available && p.price < threshold).skip(1).take(5);
        let total = kept.clone().map(|p| p.price).sum::<i64>();
        let bound = Product::plan().query(|p| p.available && p.price < threshold).skip(1).take(5);
        prop_assert_eq!(dataset.apply(&bound).count().unwrap(), kept.count());
        prop_assert_eq!(dataset.apply(&bound).sum(|p| p.price), Ok(total));
        let population = dataset.iter().filter(|p| p.available && p.price < threshold).skip(1).take(5);
        let expected_summary = (population.clone().count() as u64, population.filter_map(|p| p.discount).sum::<i64>());
        prop_assert_eq!(dataset.apply(&bound).summarize(|g| (g.count(), g.sum(|p| p.discount))), Ok(expected_summary));
        prop_assert_eq!(dataset.query(q!(|p| p.available && p.price < threshold)).skip(1).take(5)
            .summarize(|g| (g.count(), g.sum(q!(|p| p.discount)))), Ok(expected_summary));
        let selection = bound.clone().select(|p| p.discount);
        let demand = TerminalDemand::Aggregate(vec![
            AggregateOp::Count,
            AggregateOp::Sum { expr: selection.projections()[0], total: ValueKind::I64 },
        ]);
        let (template, params) = lower_to_physical(None, &selection, demand).unwrap();
        let expected_agg = vec![Scalar::U64(expected_summary.0), Scalar::I64(expected_summary.1)];
        prop_assert_eq!(eval_fused_aggregate(&template, &params, &dataset).unwrap(), expected_agg.clone());
        let sqlite = SqliteStore::open_in_memory(&dataset).unwrap();
        let artifact = linqr_sqlite::SqliteCompiler::compile(&template).unwrap();
        prop_assert_eq!(sqlite.exec_artifact_aggregate(&artifact, &params).unwrap(), expected_agg.clone());
        let doc_agg = JsonDocStore::new(&dataset).unwrap();
        prop_assert_eq!(doc_agg.exec_aggregate(&JsonDocCompiler::compile(&template).unwrap(), &params).unwrap(), expected_agg);
        // One detached projection, two independently opened executions and their own startup facts.
        let projected = bound.select(|p| p.id);
        let expected_ids: Vec<_> = dataset.iter().filter(|p| p.available && p.price < threshold)
            .skip(1).take(5).map(|p| p.id).collect();
        let mut from_vec = Vec::new();
        let vector = dataset.apply(&projected).on_each(|id| from_vec.push(id)).run().unwrap();
        let mut from_feed = Vec::new();
        let mut feed_percent = Vec::new();
        let feed = linqr_stream::Feed::new(futures_util::stream::iter(dataset.clone()));
        let watch = feed.apply(&projected)
            .on_each(|id| from_feed.push(id)).on_percent(|p| feed_percent.push(p));
        let streamed = rt.block_on(watch.run()).unwrap();
        prop_assert_eq!(from_vec, &expected_ids[..]);
        prop_assert_eq!(from_feed, &expected_ids[..]);
        prop_assert_eq!(vector.facts.input_total, Some(dataset.len() as u64));
        prop_assert_eq!(streamed.facts, RunFacts::stream());
        prop_assert_eq!(streamed.yielded, vector.yielded);
        prop_assert!(feed_percent.is_empty());
        prop_assert_eq!(dataset.query(q!(|p| p.available && p.price < threshold)).skip(1).take(5)
            .sum(q!(|p| p.price)), Ok(total));

        // The plan starts with a deterministic total order (`order_by(|p| p.id)`) whenever windows
        // appear, so row identity across arbitrary `Skip`/`Take` sequences is well-defined on SQLite;
        // without windows the results are compared as unordered multisets.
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

        // The same pipeline built through the explicit `q!` frontend.
        let mut plan_q = Product::plan();
        if has_window {
            plan_q = plan_q.order_by(q!(|p| p.id));
        }
        for step in &steps {
            plan_q = match *step {
                OpStep::FilterAvailable => plan_q.query(q!(|p| p.available)),
                OpStep::FilterMinPrice(m) => plan_q.query(q!(|p| p.price - p.discount.unwrap_or(0) >= m)),
                OpStep::FilterTagNotInternal => plan_q.query(q!(|p| p.tag != Some("INTERNAL"))),
                OpStep::FilterTierVipOrClearance => {
                    plan_q.query(q!(|p| matches!(p.tier, Tier::Clearance | Tier::Vip)))
                }
                OpStep::SortPriceDesc => {
                    if has_window {
                        plan_q.order_by(q!(|p| ((p.price, SortDir::Desc), p.id)))
                    } else {
                        plan_q.order_by(q!(|p| (p.price, SortDir::Desc)))
                    }
                }
                OpStep::SortCategoryAsc => {
                    if has_window {
                        plan_q.order_by(q!(|p| (p.category, p.id)))
                    } else {
                        plan_q.order_by(q!(|p| p.category))
                    }
                }
                OpStep::SortIdAsc => plan_q.order_by(q!(|p| p.id)),
                OpStep::Skip(n) => plan_q.skip(n),
                OpStep::Take(n) => plan_q.take(n),
            };
        }

        // Oracle A: unfused sequential stage interpreter
        let oracle_a = eval_unfused_rows(None, &plan, &dataset).unwrap();

        // Oracle B: fused multi-block `PhysicalTemplate` evaluator
        let (tpl_rows, params_rows) = lower_to_physical(
            None,
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        ).unwrap();
        let oracle_b = eval_fused_rows(&tpl_rows, &params_rows, &dataset).unwrap();

        // Oracle C: compiled SQL executed on live SQLite (`rusqlite`)
        let store = SqliteStore::open_in_memory(&dataset).unwrap();
        let art_rows = SqliteCompiler::compile(&tpl_rows).unwrap();
        let oracle_c = store.exec_artifact_rows(&art_rows, &params_rows).unwrap();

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

        // The `q!`-built pipeline: same rows from the reference evaluator and from live SQLite.
        let q_mem = eval_unfused_rows(None, &plan_q, &dataset).unwrap();
        let (tpl_q, params_q) = lower_to_physical(
            None,
            &plan_q,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        ).unwrap();
        let q_sql = store.exec_artifact_rows(&SqliteCompiler::compile(&tpl_q).unwrap(), &params_q).unwrap();
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &q_mem, order_state),
            "closure plan != q! plan (reference evaluator) for steps={steps:?}"
        );
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &q_sql, order_state),
            "closure plan != q! plan (SQLite) for steps={steps:?}"
        );

        // The document-tree provider, for both frontends' plans. With the reference
        // pair (A, q! on the evaluator), the fused template (B) and SQLite for both frontends, that
        // is six agreeing executions of every generated pipeline.
        let docs = JsonDocStore::new(&dataset).unwrap();
        let pipeline = JsonDocCompiler::compile(&tpl_rows).unwrap();
        let doc_c = docs.exec_rows(&pipeline, &params_rows).unwrap();
        let doc_q = docs.exec_rows(&JsonDocCompiler::compile(&tpl_q).unwrap(), &params_q).unwrap();
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &doc_c, order_state),
            "Unfused (A) != documents for steps={steps:?}, pipeline={}",
            pipeline.to_json()
        );
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &doc_q, order_state),
            "closure plan != q! plan (documents) for steps={steps:?}"
        );

        // `Count` and `Exists` demands are checked against oracle A as well.
        let (tpl_cnt, p_cnt) = lower_to_physical(None, &plan, TerminalDemand::Count).unwrap();
        let art_cnt = SqliteCompiler::compile(&tpl_cnt).unwrap();
        let sql_cnt = store.exec_artifact_scalar_u64(&art_cnt, &p_cnt).unwrap() as usize;
        prop_assert_eq!(sql_cnt, oracle_a.len());

        let (tpl_ex, p_ex) = lower_to_physical(None, &plan, TerminalDemand::Exists).unwrap();
        let art_ex = SqliteCompiler::compile(&tpl_ex).unwrap();
        let sql_ex = store.exec_artifact_scalar_u64(&art_ex, &p_ex).unwrap() != 0;
        prop_assert_eq!(sql_ex, !oracle_a.is_empty());
        prop_assert_eq!(docs.exec_count(&JsonDocCompiler::compile(&tpl_cnt).unwrap(), &p_cnt).unwrap(), oracle_a.len());
        prop_assert_eq!(docs.exec_exists(&JsonDocCompiler::compile(&tpl_ex).unwrap(), &p_ex).unwrap(), !oracle_a.is_empty());

        let bound = (threshold.unsigned_abs() % 9) as usize;
        let expected = oracle_a.len();
        prop_assert_eq!(dataset.apply(&plan).at_least(bound).unwrap(), expected >= bound);
        prop_assert_eq!(dataset.apply(&plan_q).at_least(bound).unwrap(), expected >= bound);
        prop_assert_eq!(dataset.apply(&plan).is_unique().unwrap(), expected == 1);
        prop_assert_eq!(dataset.apply(&plan_q).is_unique().unwrap(), expected == 1);
        let (bounded, args) = lower_bounded_count(None, &plan, bound).unwrap();
        let sql = SqliteCompiler::compile(&bounded).unwrap();
        prop_assert_eq!(eval_fused_rows(&bounded, &args, &dataset).unwrap().len(), expected.min(bound));
        prop_assert_eq!(store.exec_artifact_scalar_u64(&sql, &args).unwrap() as usize, expected.min(bound));
        prop_assert_eq!(docs.exec_count(&JsonDocCompiler::compile(&bounded).unwrap(), &args).unwrap(), expected.min(bound));

        // A live MongoDB server, when one is reachable: both frontends' plans, count and exists.
        if let Some(scratch) = &scratch {
            let mongo = scratch.load(&dataset).unwrap();
            let art = MongoCompiler::compile(&tpl_rows).unwrap();
            let mongo_c = mongo.exec_rows(&art, &params_rows).unwrap();
            let mongo_q = mongo.exec_rows(&MongoCompiler::compile(&tpl_q).unwrap(), &params_q).unwrap();
            prop_assert!(
                rows_match_by_order_state(&oracle_a, &mongo_c, order_state),
                "Unfused (A) != MongoDB for steps={steps:?}, pipeline={:?}",
                art.bind(&params_rows)
            );
            prop_assert!(
                rows_match_by_order_state(&oracle_a, &mongo_q, order_state),
                "closure plan != q! plan (MongoDB) for steps={steps:?}"
            );
            let bounded_command = MongoCompiler::compile(&bounded).unwrap();
            prop_assert_eq!(mongo.exec_count(&bounded_command, &args).unwrap(), expected.min(bound));
            prop_assert_eq!(mongo.exec_count(&MongoCompiler::compile(&tpl_cnt).unwrap(), &p_cnt).unwrap(), oracle_a.len());
            prop_assert_eq!(mongo.exec_exists(&MongoCompiler::compile(&tpl_ex).unwrap(), &p_ex).unwrap(), !oracle_a.is_empty());
        }
    });
}

// ============================================================================
// Six-way equivalence over the nested entity (`WorkItem { meta: WorkMeta }`)
// ============================================================================
//
// Every sort here ends in the unique key, so results are compared as exact sequences. That makes
// the declaration-order enum sort, the computed key and the nested paths observable on every
// engine, with or without a window.

#[derive(Clone, Copy, Debug)]
enum WorkStep {
    FilterOpen,
    FilterFresh(i64),
    FilterProductAbove(i64),
    FilterUnreviewed,
    FilterReviewerNot,
    FilterAtLeast(usize),
    FilterUrgentOrLow,
    SortPriority(bool),
    SortUpdatedDesc,
    SortDoneThenPriority,
    SortComputed,
    SortId,
    Skip(usize),
    Take(usize),
}

fn arb_work_item(id: u64) -> impl Strategy<Value = WorkItem> {
    (
        prop_oneof![Just("fix".to_string()), Just("Café 🦀".to_string()), Just("".to_string())],
        any::<bool>(),
        -20i64..=40,
        0i64..=6,
        0usize..4,
        prop::option::of(prop_oneof![Just("ana".to_string()), Just("bo".to_string())]),
    )
        .prop_map(move |(title, done, points, updated_at, pri, reviewer)| WorkItem {
            id,
            title,
            done,
            points,
            meta: WorkMeta { updated_at: updated_at * 50, priority: Priority::ALL[pri], reviewer },
        })
}

fn arb_work_step() -> impl Strategy<Value = WorkStep> {
    prop_oneof![
        Just(WorkStep::FilterOpen),
        (-50i64..=300).prop_map(WorkStep::FilterFresh),
        (-6000i64..=12000).prop_map(WorkStep::FilterProductAbove),
        Just(WorkStep::FilterUnreviewed),
        Just(WorkStep::FilterReviewerNot),
        (0usize..4).prop_map(WorkStep::FilterAtLeast),
        Just(WorkStep::FilterUrgentOrLow),
        any::<bool>().prop_map(WorkStep::SortPriority),
        Just(WorkStep::SortUpdatedDesc),
        Just(WorkStep::SortDoneThenPriority),
        Just(WorkStep::SortComputed),
        Just(WorkStep::SortId),
        (0usize..=4).prop_map(WorkStep::Skip),
        (0usize..=6).prop_map(WorkStep::Take),
    ]
}

#[test]
fn proptest_six_way_equivalence_on_nested_entity() {
    let scratch = mongo_database().map(|db| live::Fixture::new(&db));

    proptest!(ProptestConfig { cases: 150, ..algebra_config() }, |(
        dataset in prop::collection::vec(0u8..1, 0..=12).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_work_item((i + 1) as u64)).collect::<Vec<_>>()
        }),
        steps in prop::collection::vec(arb_work_step(), 1..=6),
    )| {
        let has_window = steps.iter().any(|s| matches!(s, WorkStep::Skip(_) | WorkStep::Take(_)));
        let (mut plan, mut plan_q) = (WorkItem::plan(), WorkItem::plan());
        if has_window {
            plan = plan.order_by(|w| w.id);
            plan_q = plan_q.order_by(q!(|w| w.id));
        }
        for step in &steps {
            (plan, plan_q) = match *step {
                WorkStep::FilterOpen => (plan.query(|w| !w.done), plan_q.query(q!(|w| !w.done))),
                WorkStep::FilterFresh(m) => (
                    plan.query(move |w| w.meta.updated_at - w.points >= m),
                    plan_q.query(q!(|w| w.meta.updated_at - w.points >= m)),
                ),
                WorkStep::FilterProductAbove(m) => (
                    plan.query(move |w| w.points * w.meta.updated_at > m),
                    plan_q.query(q!(|w| w.points * w.meta.updated_at > m)),
                ),
                WorkStep::FilterUnreviewed => (
                    plan.query(|w| w.meta.reviewer.is_none()),
                    plan_q.query(q!(|w| w.meta.reviewer.is_none())),
                ),
                WorkStep::FilterReviewerNot => (
                    plan.query(|w| w.meta.reviewer != Some("ana")),
                    plan_q.query(q!(|w| w.meta.reviewer != Some("ana"))),
                ),
                WorkStep::FilterAtLeast(i) => {
                    let min = Priority::ALL[i];
                    (plan.query(move |w| w.meta.priority >= min), plan_q.query(q!(|w| w.meta.priority >= min)))
                }
                WorkStep::FilterUrgentOrLow => (
                    plan.query(|w| matches!(w.meta.priority, Priority::Critical | Priority::Low) || w.title.len() == 10usize),
                    plan_q.query(q!(|w| matches!(w.meta.priority, Priority::Critical | Priority::Low) || w.title == "Café 🦀")),
                ),
                WorkStep::SortPriority(desc) => {
                    let dir = if desc { SortDir::Desc } else { SortDir::Asc };
                    (
                        plan.order_by(move |w| ((w.meta.priority, dir), w.id)),
                        plan_q.order_by(q!(|w| ((w.meta.priority, dir), w.id))),
                    )
                }
                WorkStep::SortUpdatedDesc => (
                    plan.order_by(|w| ((w.meta.updated_at, SortDir::Desc), w.id)),
                    plan_q.order_by(q!(|w| ((w.meta.updated_at, SortDir::Desc), w.id))),
                ),
                WorkStep::SortDoneThenPriority => (
                    plan.order_by(|w| (w.done, w.meta.priority.desc(), w.id)),
                    plan_q.order_by(q!(|w| (w.done, w.meta.priority.desc(), w.id))),
                ),
                WorkStep::SortComputed => (
                    plan.order_by(|w| (if w.done { 0.into() } else { w.points }, w.id)),
                    plan_q.order_by(q!(|w| (if w.done { 0 } else { w.points }, w.id))),
                ),
                WorkStep::SortId => (plan.order_by(|w| w.id), plan_q.order_by(q!(|w| w.id))),
                WorkStep::Skip(n) => (plan.skip(n), plan_q.skip(n)),
                WorkStep::Take(n) => (plan.take(n), plan_q.take(n)),
            };
        }

        let demand = || TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
        let order_state = plan.order_state(OrderState::UnorderedBag);
        let same = |a: &[WorkItem], b: &[WorkItem]| rows_match_by_order_state(a, b, order_state);

        // 1. reference, unfused: closure plan and q! plan
        let reference = eval_unfused_rows(None, &plan, &dataset).unwrap();
        let reference_q = eval_unfused_rows(None, &plan_q, &dataset).unwrap();
        prop_assert!(same(&reference, &reference_q), "closure != q! (reference) for {steps:?}");

        // 2. fused template
        let (tpl, params) = lower_to_physical(None, &plan, demand()).unwrap();
        let (tpl_q, params_q) = lower_to_physical(None, &plan_q, demand()).unwrap();
        let fused = eval_fused_rows(&tpl, &params, &dataset).unwrap();
        prop_assert!(same(&reference, &fused), "reference != fused for {steps:?}");

        let expected_points = reference.iter().map(|w| w.points).filter(|p| *p >= 0).collect::<Vec<_>>();
        let selected = plan.clone().select(|w| w.points).query(|p| *p >= 0);
        let selected_q = plan_q.clone().select(q!(|w| w.points)).query(q!(|p| *p >= 0));
        prop_assert_eq!(dataset.apply(&selected).to_vec().unwrap(), &expected_points[..]);
        prop_assert_eq!(dataset.apply(&selected_q).to_vec().unwrap(), &expected_points[..]);

        // 3. live SQLite, flattened columns: closure plan and q! plan
        let store = SqliteStore::open_in_memory(&dataset).unwrap();
        let sql = SqliteCompiler::compile(&tpl).unwrap();
        let sqlite = store.exec_artifact_rows(&sql, &params).unwrap();
        let sqlite_q = store.exec_artifact_rows(&SqliteCompiler::compile(&tpl_q).unwrap(), &params_q).unwrap();
        prop_assert!(same(&reference, &sqlite), "reference != SQLite for {steps:?}, sql={}", sql.sql);
        prop_assert!(same(&reference, &sqlite_q), "reference != SQLite (q!) for {steps:?}");

        // 4. document tree, nested objects: closure plan and q! plan
        let docs = JsonDocStore::new(&dataset).unwrap();
        let pipeline = JsonDocCompiler::compile(&tpl).unwrap();
        let doc = docs.exec_rows(&pipeline, &params).unwrap();
        let doc_q = docs.exec_rows(&JsonDocCompiler::compile(&tpl_q).unwrap(), &params_q).unwrap();
        prop_assert!(same(&reference, &doc), "reference != documents for {steps:?}, pipeline={}", pipeline.to_json());
        prop_assert!(same(&reference, &doc_q), "reference != documents (q!) for {steps:?}");

        // Count, Exists, and checked Sum on both providers.
        let (tpl_cnt, p_cnt) = lower_to_physical(None, &plan, TerminalDemand::Count).unwrap();
        let (tpl_ex, p_ex) = lower_to_physical(None, &plan_q, TerminalDemand::Exists).unwrap();
        prop_assert_eq!(store.exec_artifact_scalar_u64(&SqliteCompiler::compile(&tpl_cnt).unwrap(), &p_cnt).unwrap() as usize, reference.len());
        prop_assert_eq!(docs.exec_count(&JsonDocCompiler::compile(&tpl_cnt).unwrap(), &p_cnt).unwrap(), reference.len());
        prop_assert_eq!(store.exec_artifact_scalar_u64(&SqliteCompiler::compile(&tpl_ex).unwrap(), &p_ex).unwrap() != 0, !reference.is_empty());
        prop_assert_eq!(docs.exec_exists(&JsonDocCompiler::compile(&tpl_ex).unwrap(), &p_ex).unwrap(), !reference.is_empty());
        let expected_sum = reference.iter().map(|row| row.points).sum::<i64>();
        let points_sel = plan.clone().select(|w| w.points);
        let points_sel_q = plan_q.clone().select(q!(|w| w.points));
        let (tpl_sum, p_sum) = lower_to_physical(
            None,
            &points_sel,
            TerminalDemand::Aggregate(vec![AggregateOp::Sum {
                expr: points_sel.projections()[0],
                total: ValueKind::I64,
            }]),
        ).unwrap();
        let (tpl_sum_q, p_sum_q) = lower_to_physical(
            None,
            &points_sel_q,
            TerminalDemand::Aggregate(vec![AggregateOp::Sum {
                expr: points_sel_q.projections()[0],
                total: ValueKind::I64,
            }]),
        ).unwrap();
        let expected_sum_row = vec![Scalar::I64(expected_sum)];
        prop_assert_eq!(
            store.exec_artifact_aggregate(&SqliteCompiler::compile(&tpl_sum).unwrap(), &p_sum).unwrap(),
            expected_sum_row.clone(),
        );
        prop_assert_eq!(
            store.exec_artifact_aggregate(&SqliteCompiler::compile(&tpl_sum_q).unwrap(), &p_sum_q).unwrap(),
            expected_sum_row.clone(),
        );
        prop_assert_eq!(
            docs.exec_aggregate(&JsonDocCompiler::compile(&tpl_sum).unwrap(), &p_sum).unwrap(),
            expected_sum_row.clone(),
        );
        prop_assert_eq!(
            docs.exec_aggregate(&JsonDocCompiler::compile(&tpl_sum_q).unwrap(), &p_sum_q).unwrap(),
            expected_sum_row,
        );

        // 5. a live MongoDB server, when one is reachable: closure plan and q! plan
        if let Some(scratch) = &scratch {
            let mongo = scratch.load(&dataset).unwrap();
            let art = MongoCompiler::compile(&tpl).unwrap();
            let sum = reference.iter().map(|row| row.points).sum::<i64>();
            prop_assert_eq!(mongo.apply(&plan).sum(|w| w.points).unwrap(), sum);
            prop_assert_eq!(mongo.apply(&plan_q).sum(q!(|w| w.points)).unwrap(), sum);
            let got = mongo.exec_rows(&art, &params).unwrap();
            let got_q = mongo.exec_rows(&MongoCompiler::compile(&tpl_q).unwrap(), &params_q).unwrap();
            prop_assert!(same(&reference, &got), "reference != MongoDB for {steps:?}, pipeline={:?}", art.bind(&params));
            prop_assert!(same(&reference, &got_q), "reference != MongoDB (q!) for {steps:?}");
            prop_assert_eq!(mongo.exec_count(&MongoCompiler::compile(&tpl_cnt).unwrap(), &p_cnt).unwrap(), reference.len());
            prop_assert_eq!(mongo.exec_exists(&MongoCompiler::compile(&tpl_ex).unwrap(), &p_ex).unwrap(), !reference.is_empty());
        }
    });
}

proptest! {
    #![proptest_config(algebra_config())]

    #[test]
    fn proptest_join_matches_stable_nested_loop(
        left in prop::collection::vec((0i64..7, any::<bool>()), 0..14),
        right in prop::collection::vec((0i64..9, prop_oneof![(-20i64..20), Just(i64::MAX)], -1i64..4), 0..16),
        right_limit in 0usize..16,
    ) {
        #[derive(Queryable)]
        struct Order {
            id: i64,
            paid: bool,
        }
        #[derive(Queryable)]
        struct Item {
            order_id: i64,
            value: i64,
            quantity: i64,
        }
        let orders: Vec<_> = left.into_iter().map(|(id, paid)| Order { id, paid }).collect();
        let items: Vec<_> = right.into_iter().map(|(order_id, value, quantity)| {
            Item { order_id, value, quantity }
        }).collect();
        let expected = orders.iter().filter(|o| o.paid)
            .flat_map(|o| items.iter().take(right_limit).filter(move |i| o.id == i.order_id))
            .try_fold(0i64, |sum, i| sum.checked_add(i.value.checked_mul(i.quantity)?));
        let expected = expected.ok_or(linqr::EvalError::ArithmeticOverflow);
        let actual = orders.query(|o| o.paid)
            .join(linqr::LinqSource::take(&items, right_limit).on(|o, i| o.id == i.order_id))
            .sum(|_, i| i.value * i.quantity);
        prop_assert_eq!(actual, expected);

        let (with, without): (Vec<_>, Vec<_>) = orders.iter().filter(|o| o.paid)
            .partition(|o| items.iter().take(right_limit).any(|i| o.id == i.order_id));
        let indexed = items[..right_limit.min(items.len())].indexed();
        let related = |available| {
            let orders = orders.query(|o| o.paid);
            let matches: fn(&ProxyOf<Order>, &ProxyOf<Item>) -> bool = |o, i| o.id == i.order_id;
            let on = linqr::LinqSource::take(&items, right_limit).on(matches);
            if available { orders.with(on).to_vec().unwrap() } else { orders.without(on).to_vec().unwrap() }
        };
        for (available, expected) in [(true, with), (false, without)] {
            let actual = related(available);
            prop_assert_eq!(actual.len(), expected.len());
            prop_assert!(actual.into_iter().zip(&expected).all(|(a, e)| std::ptr::eq(a, *e)));
            let query = orders.query(|o| o.paid);
            let cached = if available {
                query.with(indexed.on(|o, i| o.id == i.order_id)).to_vec().unwrap()
            } else {
                query.without(indexed.on(|o, i| o.id == i.order_id)).to_vec().unwrap()
            };
            prop_assert_eq!(cached.len(), expected.len());
            prop_assert!(cached.into_iter().zip(expected).all(|(a, e)| std::ptr::eq(a, e)));
        }

        let mut pages = orders.query(q!(|o| o.paid)).order_by(|o| o.id)
            .take(right_limit).select(q!(|o| o.id)).paging();
        let mut paged = Vec::new();
        while let Some(page) = pages.pull(1 + items.len() % 5).unwrap() {
            paged.extend(page);
            prop_assert_eq!(pages.position(), paged.len() as u64);
        }
        let mut expected_ids: Vec<_> = orders.iter().filter(|o| o.paid).map(|o| o.id).collect();
        expected_ids.sort();
        expected_ids.truncate(right_limit);
        prop_assert_eq!(paged, expected_ids);
    }
}

#[test]
fn proptest_grouped_and_aggregate_oracle_equivalence() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let scratch = mongo_database().map(|db| live::Fixture::new(&db));

    proptest!(ProptestConfig { cases: 150, ..algebra_config() }, |(
        dataset in prop::collection::vec(0u8..1, 0..=14).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_work_item((i + 1) as u64)).collect::<Vec<_>>()
        }),
        min_points in -25i64..=35,
        min_group_count in 0u64..=3,
        window_skip in 0usize..=2,
        window_take in 0usize..=4,
    )| {
        let slice: &[WorkItem] = &dataset;
        let filtered: Vec<&WorkItem> = dataset.iter().filter(|w| w.points >= min_points).collect();
        let expected_cnt = filtered.len() as u64;
        let expected_sum: i64 = filtered.iter().map(|w| w.points).sum();
        let expected_min_pts: Option<i64> = filtered.iter().map(|w| w.points).min();
        let expected_max_pts: Option<i64> = filtered.iter().map(|w| w.points).max();
        let expected_min_pri: Option<Priority> = filtered.iter().map(|w| w.meta.priority).min();
        let expected_max_pri: Option<Priority> = filtered.iter().map(|w| w.meta.priority).max();
        let expected_avg: Option<f64> = if filtered.is_empty() {
            None
        } else {
            Some(expected_sum as f64 / filtered.len() as f64)
        };
        let expected_summary = (
            expected_cnt,
            expected_sum,
            expected_min_pts,
            expected_max_pts,
            expected_min_pri,
            expected_max_pri,
        );

        let base = WorkItem::plan().query(move |w| w.points >= min_points);
        let base_q = WorkItem::plan().query(q!(|w| w.points >= min_points));

        // Whole-query `min`, `max`, `avg`, and 6-measure `summarize` across Vec, slice, Feed, SQLite, and JsonDoc.
        prop_assert_eq!(dataset.apply(&base).min(|w| w.meta.priority).unwrap(), expected_min_pri);
        prop_assert_eq!(slice.apply(&base_q).max(q!(|w| w.meta.priority)).unwrap(), expected_max_pri);
        prop_assert_eq!(
            dataset.apply(&base).summarize(|g| (
                g.count(),
                g.sum(|w| w.points),
                g.min(|w| w.points),
                g.max(|w| w.points),
                g.min(|w| w.meta.priority),
                g.max(|w| w.meta.priority),
            )).unwrap(),
            expected_summary,
        );
        prop_assert_eq!(
            slice.apply(&base_q).summarize(|g| (
                g.count(),
                g.sum(q!(|w| w.points)),
                g.min(q!(|w| w.points)),
                g.max(q!(|w| w.points)),
                g.min(q!(|w| w.meta.priority)),
                g.max(q!(|w| w.meta.priority)),
            )).unwrap(),
            expected_summary,
        );


        let feed_summary = rt.block_on(
            linqr_stream::Feed::new(futures_util::stream::iter(dataset.clone()))
                .apply(&base)
                .summarize(|g| (
                    g.count(),
                    g.sum(|w| w.points),
                    g.min(|w| w.points),
                    g.max(|w| w.points),
                    g.min(|w| w.meta.priority),
                    g.max(|w| w.meta.priority),
                ))
        ).unwrap();
        prop_assert_eq!(feed_summary, expected_summary);

        let store = Arc::new(SqliteStore::open_in_memory(&dataset).unwrap());
        let sqlite_db = AsyncSqliteDb::new(Arc::clone(&store));
        let docs = JsonDocStore::new(&dataset).unwrap();

        prop_assert_eq!(
            rt.block_on(sqlite_db.apply(&base).summarize(|g| (
                g.count(),
                g.sum(|w| w.points),
                g.min(|w| w.points),
                g.max(|w| w.points),
                g.min(|w| w.meta.priority),
                g.max(|w| w.meta.priority),
            ))).unwrap(),
            expected_summary,
        );
        prop_assert_eq!(
            docs.apply(&base_q).summarize(|g| (
                g.count(),
                g.sum(q!(|w| w.points)),
                g.min(q!(|w| w.points)),
                g.max(q!(|w| w.points)),
                g.min(q!(|w| w.meta.priority)),
                g.max(q!(|w| w.meta.priority)),
            )).unwrap(),
            expected_summary,
        );

        let sql_avg = rt.block_on(sqlite_db.apply(&base).avg(|w| w.points)).unwrap();
        let doc_avg = docs.apply(&base).avg(|w| w.points).unwrap();
        match (expected_avg, sql_avg, doc_avg) {
            (None, None, None) => {}
            (Some(e), Some(s), Some(d)) => {
                prop_assert!((e - s).abs() <= 1e-11, "sqlite avg {s} != {e}");
                prop_assert!((e - d).abs() <= 1e-11, "jsondoc avg {d} != {e}");
            }
            other => prop_assert!(false, "avg mismatch: {other:?}"),
        }

        // Grouped pipeline 1: composite `(done, priority)` key + HAVING + declaration-order sort + window.
        let grouped = base
            .clone()
            .group_by(|w| (w.done, w.meta.priority))
            .select(|g| (
                g.key,
                g.count(),
                g.sum(|w| w.points),
                g.min(|w| w.points),
                g.max(|w| w.points),
                g.max(|w| w.meta.updated_at),
            ))
            .query(move |r| r.1 >= min_group_count)
            .order_by(|r| (r.0.0, r.0.1.desc()))
            .skip(window_skip)
            .take(window_take);

        let grouped_q = base_q
            .clone()
            .group_by(q!(|w| (w.done, w.meta.priority)))
            .select(|g| (
                g.key,
                g.count(),
                g.sum(q!(|w| w.points)),
                g.min(q!(|w| w.points)),
                g.max(q!(|w| w.points)),
                g.max(q!(|w| w.meta.updated_at)),
            ))
            .query(q!(|r| r.1 >= min_group_count))
            .order_by(q!(|r| (r.0.0, r.0.1.desc())))
            .skip(window_skip)
            .take(window_take);

        let expected_groups = dataset.apply(&grouped).to_vec().unwrap();
        prop_assert_eq!(slice.apply(&grouped_q).to_vec().unwrap(), expected_groups.clone());
        prop_assert_eq!(sqlite_db.apply(&grouped).to_vec().unwrap(), expected_groups.clone());
        prop_assert_eq!(rt.block_on(async { sqlite_db.apply::<Vec<_>, _, _>(&grouped_q).await }).unwrap(), expected_groups.clone());
        prop_assert_eq!(docs.apply(&grouped).to_vec().unwrap(), expected_groups.clone());
        prop_assert_eq!(docs.apply(&grouped_q).to_vec().unwrap(), expected_groups.clone());

        let (tpl_g, params_g) = lower_to_physical(
            None,
            &grouped,
            TerminalDemand::Rows(ProjectionShape::Exprs(grouped.projections().to_vec())),
        ).unwrap();
        let fused_scalars = eval_fused_projected(&tpl_g, &params_g, &dataset).unwrap();
        let sql_scalars = store.exec_artifact_projected(&SqliteCompiler::compile(&tpl_g).unwrap(), &params_g).unwrap();
        let doc_scalars = docs.exec_projected(&JsonDocCompiler::compile(&tpl_g).unwrap(), &params_g).unwrap();
        prop_assert_eq!(&fused_scalars, &sql_scalars);
        prop_assert_eq!(&fused_scalars, &doc_scalars);

        // Grouped pipeline 2: nullable `Option<String>` key (`meta.reviewer`) with null bucket ordered first.
        let by_reviewer = base
            .clone()
            .group_by(|w| w.meta.reviewer)
            .select(|g| (g.key, g.count(), g.sum(|w| w.points), g.min(|w| w.meta.priority), g.max(|w| w.meta.priority)))
            .order_by(|r| r.0);
        let by_reviewer_q = base_q
            .clone()
            .group_by(q!(|w| w.meta.reviewer))
            .select(|g| (
                g.key,
                g.count(),
                g.sum(q!(|w| w.points)),
                g.min(q!(|w| w.meta.priority)),
                g.max(q!(|w| w.meta.priority)),
            ))
            .order_by(q!(|r| r.0));
        let expected_reviewers = dataset.apply(&by_reviewer).to_vec().unwrap();
        prop_assert_eq!(slice.apply(&by_reviewer_q).to_vec().unwrap(), expected_reviewers.clone());
        prop_assert_eq!(rt.block_on(async { sqlite_db.apply::<Vec<_>, _, _>(&by_reviewer).await }).unwrap(), expected_reviewers.clone());
        prop_assert_eq!(docs.apply(&by_reviewer_q).to_vec().unwrap(), expected_reviewers.clone());

        if let Some(scratch) = &scratch {
            let mongo = scratch.load(&dataset).unwrap();
            prop_assert_eq!(
                mongo.apply(&base).summarize(|g| (
                    g.count(),
                    g.sum(|w| w.points),
                    g.min(|w| w.points),
                    g.max(|w| w.points),
                    g.min(|w| w.meta.priority),
                    g.max(|w| w.meta.priority),
                )).unwrap(),
                expected_summary,
            );
            let mongo_avg = mongo.apply(&base).avg(|w| w.points).unwrap();
            match (expected_avg, mongo_avg) {
                (None, None) => {}
                (Some(e), Some(m)) => prop_assert!((e - m).abs() <= 1e-11, "mongo avg {m} != {e}"),
                other => prop_assert!(false, "mongo avg mismatch: {other:?}"),
            }
            prop_assert_eq!(mongo.apply(&grouped).to_vec().unwrap(), expected_groups);
            prop_assert_eq!(mongo.apply(&by_reviewer_q).to_vec().unwrap(), expected_reviewers);
        }
    });
}

// ============================================================================
// Epic 07: `Decimal`, `.contains(..)`, `.distinct()`, semi-joins, and projected
// `join -> select -> group_by` across both frontends and every topology ring
// ============================================================================

fn arb_ledger_order(id: u64) -> impl Strategy<Value = LedgerOrder> {
    (
        1u64..=2,
        prop_oneof![Just("NA".to_string()), Just("EU".to_string()), Just("APAC".to_string())],
        prop_oneof![
            Just("Acme.Corp".to_string()),
            Just("Globex*EU".to_string()),
            Just("Initech+Co".to_string()),
            Just("Umbrella[Lab]".to_string()),
        ],
        0usize..3,
        0i64..=2500,
        prop::option::of(-500i64..=2500),
    )
        .prop_map(
            move |(tenant_id, region, customer, tier_i, tax_bps, credit_cents)| LedgerOrder {
                id,
                tenant_id,
                region,
                customer,
                tier: Tier::ALL[tier_i],
                tax_rate: linqr::Decimal::new(tax_bps, 4),
                credit: credit_cents.map(|c| linqr::Decimal::new(c, 2)),
            },
        )
}

fn arb_ledger_line(id: u64) -> impl Strategy<Value = LedgerLine> {
    (
        1u64..=8,
        1i64..=4,
        prop_oneof![
            Just("SKU.GPU".to_string()),
            Just("SKU*RAM".to_string()),
            Just("SKU+SSD".to_string()),
        ],
        1i64..=8,
        50i64..=5000,
        prop::option::of(0i64..=250),
    )
        .prop_map(
            move |(order_id, line_no, sku, qty, unit_cents, rebate_cents)| LedgerLine {
                id,
                order_id,
                line_no,
                sku,
                qty: linqr::Decimal::new(qty, 0),
                unit_price: linqr::Decimal::new(unit_cents, 2),
                rebate: rebate_cents.map(|c| linqr::Decimal::new(c, 2)),
            },
        )
}

#[derive(Clone)]
struct SlotTable<T>(usize, std::marker::PhantomData<fn() -> T>);

#[derive(Clone)]
struct SlotJoin(StorageRelation<usize>);

impl<T: Queryable> linqr::LinqSource for SlotTable<T> {
    type Entity = T;
}

impl<T: Queryable> JoinSource for SlotTable<T> {
    type Backend = SlotJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> SlotJoin {
        SlotJoin(StorageRelation::from_table::<T>(self.0, None).with_plan(&plan))
    }
}

impl<T: Queryable> JoinStart for SlotTable<T> {}

impl JoinBackend for SlotJoin {
    type Sum<V: linqr::group::SumTotal> = Result<V, StorageError>;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;
    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
    fn sum<Shape: Queryable, V: linqr::group::SumTotal>(
        _: JoinTree<Self>,
        _: Result<(LogicalPlan<Shape>, ExprId), EvalError>,
    ) -> Self::Sum<V> {
        unreachable!()
    }
}

fn map_slot_tree(tree: &JoinTree<SlotJoin>) -> JoinTree<StorageRelation<usize>> {
    match tree {
        JoinTree::Source(s) => JoinTree::Source(s.0.clone()),
        JoinTree::Invalid(e) => JoinTree::Invalid(e.clone()),
        JoinTree::Filter(inner, expr) => JoinTree::Filter(Box::new(map_slot_tree(inner)), expr.clone()),
        JoinTree::Inner { left, right, on, left_width } => JoinTree::Inner {
            left: Box::new(map_slot_tree(left)),
            right: right.0.clone(),
            on: on.clone(),
            left_width: *left_width,
        },
    }
}

fn arb_needle() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("."),
        Just("*"),
        Just("+"),
        Just("["),
        Just("Acme"),
        Just(""),
    ]
}

// Uncapped property suite so `PROPTEST_CASES=20000` exercises 20,000 randomized
// `Decimal` + `contains` + `distinct` + semi-join + `join -> select -> group_by`
// pipelines across `Vec`, slices, `.pairs()`, both frontends, and `eval_fused_multi_projected`.
proptest! {
    #![proptest_config(algebra_config())]

    #[test]
    fn proptest_decimal_contains_distinct_and_join_group_in_memory(
        orders in prop::collection::vec(0u8..1, 0..=8).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_order((i + 1) as u64)).collect::<Vec<_>>()
        }),
        lines in prop::collection::vec(0u8..1, 0..=12).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_line((i + 1) as u64)).collect::<Vec<_>>()
        }),
        needle in arb_needle(),
    ) {
        let zero = linqr::Decimal::ZERO;
        let order_slice: &[LedgerOrder] = &orders;
        let line_slice: &[LedgerLine] = &lines;

        // 1. `.contains(needle)` + `.distinct()` across unadorned closures and `q!`
        let distinct_plan = LedgerOrder::plan()
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .select(|o| o.region)
            .distinct()
            .order_by(|r| *r);
        let distinct_plan_q = LedgerOrder::plan()
            .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
            .select(q!(|o| o.region))
            .distinct()
            .order_by(q!(|r| *r));
        let mut expected_regions: Vec<String> = orders
            .iter()
            .filter(|o| o.tenant_id == 1 && o.customer.contains(needle))
            .map(|o| o.region.clone())
            .collect();
        expected_regions.sort();
        expected_regions.dedup();
        prop_assert_eq!(orders.apply(&distinct_plan).to_vec().unwrap(), expected_regions.clone());
        prop_assert_eq!(order_slice.apply(&distinct_plan_q).to_vec().unwrap(), expected_regions);

        // 2. `.with(..)` and `.without(..)` semi-joins vs ground-truth iterator partition
        let (expected_with, expected_without): (Vec<u64>, Vec<u64>) = {
            let (w, wo): (Vec<&LedgerOrder>, Vec<&LedgerOrder>) = orders
                .iter()
                .filter(|o| o.tenant_id == 1)
                .partition(|o| lines.iter().any(|l| l.order_id == o.id));
            (w.into_iter().map(|o| o.id).collect(), wo.into_iter().map(|o| o.id).collect())
        };
        prop_assert_eq!(
            orders
                .query(|o| o.tenant_id == 1)
                .with((&lines).on(|o, l| o.id == l.order_id))
                .select(|o| o.id)
                .to_vec().unwrap(),
            expected_with
        );
        prop_assert_eq!(
            order_slice
                .query(q!(|o| o.tenant_id == 1))
                .without(line_slice.on(|o, l| o.id == l.order_id))
                .select(q!(|o| o.id))
                .to_vec().unwrap(),
            expected_without
        );

        // 3. Projected `join -> select -> group_by -> select` + `eval_fused_multi_projected`
        let pairs = order_slice
            .query(|o| o.tenant_id == 1 && o.customer.contains(needle))
            .join(line_slice.on(|o, l| o.id == l.order_id))
            .pairs().unwrap();
        let expected_net: linqr::Decimal = pairs
            .iter()
            .fold(zero, |acc, (_, l)| {
                acc + (l.qty * l.unit_price - l.rebate.unwrap_or(zero))
            });
        let actual_net = orders
            .query(|o| o.tenant_id == 1 && o.customer.contains(needle))
            .join((&lines).on(|o, l| o.id == l.order_id))
            .sum(move |_, l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
            .unwrap();
        prop_assert_eq!(actual_net, expected_net);

        let grouped_vec = orders
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
            .order_by(|r| r.0)
            .to_vec().unwrap();
        let grouped_q = order_slice
            .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
            .join(line_slice.on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(q!(|row| row.0))
            .select(|g| (g.key, g.count(), g.sum(q!(|row| row.1))))
            .order_by(q!(|r| r.0))
            .to_vec().unwrap();
        prop_assert_eq!(&grouped_vec, &grouped_q);

        // Multi-relation physical lowering + `eval_fused_multi_projected` oracle check:
        let slot_q: Query<_, _, (), Projected, _> = SlotTable::<LedgerOrder>(0, std::marker::PhantomData)
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .join(SlotTable::<LedgerLine>(1, std::marker::PhantomData).on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
            .order_by(|r| r.0);
        let (slot_src, post_plan) = slot_q.into_parts();
        let (tpl, params, slots) = lower_join_to_physical(
            &map_slot_tree(slot_src.tree()),
            &post_plan,
            TerminalDemand::Rows(ProjectionShape::Exprs(post_plan.projections().to_vec())),
        )
        .unwrap();
        prop_assert_eq!(slots, vec![0usize, 1usize]);
        let fused_rows = eval_fused_multi_projected(
            &tpl,
            &params,
            &[relation_rows(&orders), relation_rows(&lines)],
        )
        .unwrap();
        let decoded_fused: Vec<(Tier, u64, linqr::Decimal)> = fused_rows
            .into_iter()
            .map(|r| <(Tier, u64, linqr::Decimal) as linqr::entity::FromRow>::try_from_row(&mut r.into_iter()).unwrap())
            .collect();
        prop_assert_eq!(decoded_fused, grouped_vec);
    }
}

#[test]
fn proptest_epic07_cross_topology_oracles() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mongo = mongo_database().map(|db| (live::Fixture::new(&db), live::Fixture::new(&db)));
    let pg = linqr_sqlx::live::discover_uri().map(|uri| {
        linqr_sqlx::live::Fixture::connect(&rt, &uri)
            .expect("reachable PostgreSQL must open a test pool")
    });
    assert!(
        pg.is_some() || std::env::var_os("LINQR_REQUIRE_LIVE_DATABASES").is_none(),
        "the live property gate requires PostgreSQL"
    );

    proptest!(ProptestConfig { cases: 150, ..algebra_config() }, |(
        orders in prop::collection::vec(0u8..1, 0..=7).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_order((i + 1) as u64)).collect::<Vec<_>>()
        }),
        lines in prop::collection::vec(0u8..1, 0..=10).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_line((i + 1) as u64)).collect::<Vec<_>>()
        }),
        needle in arb_needle(),
    )| {
        let zero = linqr::Decimal::ZERO;

        let distinct_plan = LedgerOrder::plan()
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .select(|o| o.region)
            .distinct()
            .order_by(|r| *r);
        let distinct_plan_q = LedgerOrder::plan()
            .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
            .select(q!(|o| o.region))
            .distinct()
            .order_by(q!(|r| *r));

        let expected_regions = orders.apply(&distinct_plan).to_vec().unwrap();
        let expected_without: Vec<u64> = orders
            .query(|o| o.tenant_id == 1)
            .without((&lines).on(|o, l| o.id == l.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .to_vec().unwrap();
        let expected_rollup: Vec<(Tier, u64, linqr::Decimal)> = orders
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
            .order_by(|r| r.0)
            .to_vec().unwrap();
        let expected_line_sum: linqr::Decimal = lines
            .query(move |l| l.sku.contains(needle))
            .sum(move |l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
            .unwrap();

        // 1. `Feed` streaming Decimal sum + `.contains(..)`
        let feed_sum = rt.block_on(
            linqr_stream::Feed::new(futures_util::stream::iter(lines.clone()))
                .query(move |l| l.sku.contains(needle))
                .sum(move |l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
        ).unwrap();
        prop_assert_eq!(feed_sum, expected_line_sum);

        // 2. `SqliteDatabase` (Relational Ring)
        let sqlite_db = SqliteDatabase::open_in_memory().unwrap();
        let sq_orders = sqlite_db.create_table_named("orders", &orders).unwrap();
        let sq_lines = sqlite_db.create_table_named("lines", &lines).unwrap();
        prop_assert_eq!(
            rt.block_on(async { sq_orders.apply(&distinct_plan_q).all().await }).unwrap(),
            expected_regions.clone()
        );
        prop_assert_eq!(
            rt.block_on(async {
                sq_orders
                    .query(|o| o.tenant_id == 1)
                    .without(sq_lines.on(|o, l| o.id == l.order_id))
                    .order_by(|o| o.id)
                    .select(|o| o.id)
                    .all()
                    .await
            }).unwrap(),
            expected_without.clone()
        );
        prop_assert_eq!(
            rt.block_on(async {
                sq_orders
                    .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
                    .join(sq_lines.on(|o, l| o.id == l.order_id))
                    .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                    .group_by(q!(|row| row.0))
                    .select(|g| (g.key, g.count(), g.sum(q!(|row| row.1))))
                    .order_by(q!(|r| r.0))
                    .all()
                    .await
            }).unwrap(),
            expected_rollup.clone()
        );

        // 3. `JsonDocDatabase` (Document Ring)
        let json_db = JsonDocDatabase::new();
        let jd_orders = json_db.insert("orders", &orders).unwrap();
        let jd_lines = json_db.insert("lines", &lines).unwrap();
        prop_assert_eq!(jd_orders.apply(&distinct_plan).to_vec().unwrap(), expected_regions.clone());
        prop_assert_eq!(
            jd_orders
                .query(q!(|o| o.tenant_id == 1))
                .without((&jd_lines).on(|o, l| o.id == l.order_id))
                .order_by(q!(|o| o.id))
                .select(q!(|o| o.id))
                .to_vec()
                .unwrap(),
            expected_without.clone()
        );
        prop_assert_eq!(
            jd_orders
                .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
                .join((&jd_lines).on(|o, l| o.id == l.order_id))
                .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                .group_by(|row| row.0)
                .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
                .order_by(|r| r.0)
                .to_vec()
                .unwrap(),
            expected_rollup.clone()
        );

        // 4. Live PostgreSQL when reachable
        if let Some(fixture) = &pg {
            let pg_orders = fixture.load(0, &orders).unwrap();
            let pg_lines = fixture.load(1, &lines).unwrap();
            let (pg_regions, pg_without, pg_rollup) = rt.block_on(async {
                let r1 = pg_orders.apply(&distinct_plan_q).all().await.unwrap();
                let r2 = pg_orders
                    .query(|o| o.tenant_id == 1)
                    .without(pg_lines.on(|o, l| o.id == l.order_id))
                    .order_by(|o| o.id)
                    .select(|o| o.id)
                    .all()
                    .await
                    .unwrap();
                let r3 = pg_orders
                    .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
                    .join(pg_lines.on(|o, l| o.id == l.order_id))
                    .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                    .group_by(|row| row.0)
                    .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
                    .order_by(|r| r.0)
                    .all()
                    .await
                    .unwrap();
                (r1, r2, r3)
            });
            prop_assert_eq!(pg_regions, expected_regions.clone());
            prop_assert_eq!(pg_without, expected_without.clone());
            prop_assert_eq!(pg_rollup, expected_rollup.clone());
        }

        // 5. Live MongoDB (`MongoDatabase`) when reachable
        if let Some((ord, lin)) = &mongo {
            let ord_coll = ord.load(&orders).unwrap();
            let lin_coll = lin.load(&lines).unwrap();
            let m_regions = ord_coll.apply(&distinct_plan).to_vec().unwrap();
            let m_without = ord_coll
                .query(q!(|o| o.tenant_id == 1))
                .without((&lin_coll).on(|o, l| o.id == l.order_id))
                .order_by(q!(|o| o.id))
                .select(q!(|o| o.id))
                .to_vec()
                .unwrap();
            let m_rollup = ord_coll
                .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
                .join((&lin_coll).on(|o, l| o.id == l.order_id))
                .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                .group_by(q!(|row| row.0))
                .select(|g| (g.key, g.count(), g.sum(q!(|row| row.1))))
                .order_by(q!(|r| r.0))
                .to_vec()
                .unwrap();
            prop_assert_eq!(m_regions, expected_regions);
            prop_assert_eq!(m_without, expected_without);
            prop_assert_eq!(m_rollup, expected_rollup);
        }
    });
}

// An independent dynamic-programming oracle for whole-value wildcards. The
// production matcher instead retries only the last wildcard without a matrix.
fn wildcard_oracle<T: Eq>(value: &[T], pattern: &[T], star: T, single: impl Fn(&T, &T) -> bool) -> bool {
    let mut hits = vec![false; value.len() + 1];
    hits[0] = true;
    for token in pattern {
        if token == &star {
            for i in 1..hits.len() {
                hits[i] |= hits[i - 1];
            }
        } else {
            for i in (1..hits.len()).rev() {
                hits[i] = hits[i - 1] && single(&value[i - 1], token);
            }
            hits[0] = false;
        }
    }
    hits[value.len()]
}

#[test]
fn proptest_wildcards_agree_across_paths_plans_and_streams() {
    use linqr_fs::prelude::{EntryKind, FileEntry, Matching, PathMatches, ExplicitPathMatches};
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    proptest!(ProptestConfig { cases: 150, ..algebra_config() }, |(
        path in "[abé/]{1,12}",
        pattern in "[abé/*?]{0,12}",
    )| {
        let parts = |s: &str| s.split('/').map(str::to_owned).collect::<Vec<_>>();
        let expected = wildcard_oracle(&parts(&path), &parts(&pattern), "**".into(), |s,p| {
            wildcard_oracle(&s.chars().collect::<Vec<_>>(), &p.chars().collect::<Vec<_>>(), '*',
                |c,t| *t == '?' || c == t)
        });
        let data = vec![FileEntry {
            path, name: String::new(), extension: None, depth: 1, kind: EntryKind::File,
            size: 0, readonly: false, modified_ns: None,
        }];
        let saved = linqr_fs::fs.files(".").matching(&pattern).plan();
        let explicit = FileEntry::plan().query(q!(|f| f.path.matches(&pattern)));
        prop_assert_eq!(data.apply(&saved).exists().unwrap(), expected);
        prop_assert_eq!(data.apply(&explicit).exists().unwrap(), expected);
        prop_assert_eq!(data.query(|f| f.path.matches(&pattern)).exists().unwrap(), expected);
        let (tpl, params) = lower_to_physical(None, &saved, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();
        prop_assert_eq!(eval_fused_rows(&tpl, &params, &data).unwrap().len(), usize::from(expected));
        let feed = linqr_stream::Feed::new(futures_util::stream::iter(data));
        prop_assert_eq!(rt.block_on(feed.apply(&saved).exists()).unwrap(), expected);
    });
}
