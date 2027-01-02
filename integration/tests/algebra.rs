//! The ordered stage algebra and its fusion barriers, checked by fixed cases and by property
//! tests that require every execution path to agree on randomized datasets and pipelines:
//!   - `eval_unfused_rows`: the naive sequential stage interpreter (ground truth)
//!   - `eval_fused_rows`: the evaluator of the fused multi-block template
//!   - `SqliteCompiler` and `JsonDocCompiler` artifacts run on SQLite and on the document provider,
//!     with Parquet and redb as additional independent storage paths, live PostgreSQL and
//!     MongoDB for relational cases, and live Qdrant for randomized vector queries.

#[path = "algebra/lookup.rs"]
mod lookup;
#[path = "algebra/observable.rs"]
mod observable;
#[path = "algebra/stage_sequences.rs"]
mod stage_sequences;

use linqr::join::{JoinBackend, JoinSource, JoinStart, JoinTree, JoinedSource};
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::rows_match_by_order_state;
use linqr_jsondoc::*;
use linqr_live::mongo as live;
use linqr_mongodb::{MongoCompiler, MongoSync, MongoSyncDriver};
use linqr_sqlite::*;
use linqr_store::*;
use proptest::prelude::*;
use std::sync::Mutex;

fn stage_order_fixture() -> Vec<Product> {
    (1..=8)
        .map(|i| Product {
            id: i,
            tenant_id: 1,
            name: format!("Item-{i}"),
            category: if i % 2 == 0 {
                "Even".into()
            } else {
                "Odd".into()
            },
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
    let sqlite_db = Sqlite::in_memory().unwrap();
    let db_owned = sqlite_db.create_table::<Product>().unwrap();
    sqlite_db.insert(&data).unwrap();
    let db = &db_owned;

    let plan_take_first = Product::plan()
        .order_by(|p| p.id)
        .take(4)
        .query(|p| p.available);
    let unfused_a = eval_unfused_rows(None, &plan_take_first, &data).unwrap();
    let (tpl_a, params_a) = lower_to_physical(None, &plan_take_first, Fetch::All).unwrap();
    assert_eq!(
        tpl_a.blocks.len(),
        2,
        "Take -> Filter must create a 2-block fusion barrier!"
    );
    let fused_a = eval_fused_rows(&tpl_a, &params_a, &data).unwrap();
    let sql_a: Vec<Product> = db
        .order_by(|p| p.id)
        .take(4)
        .query(|p| p.available)
        .all()
        .await
        .unwrap();

    assert_eq!(unfused_a, fused_a);
    assert_eq!(unfused_a, sql_a);
    assert_eq!(sql_a.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);

    let plan_filter_first = Product::plan()
        .order_by(|p| p.id)
        .query(|p| p.available)
        .take(4);
    let unfused_b = eval_unfused_rows(None, &plan_filter_first, &data).unwrap();
    let (tpl_b, params_b) = lower_to_physical(None, &plan_filter_first, Fetch::All).unwrap();
    assert_eq!(
        tpl_b.blocks.len(),
        1,
        "Sort -> Filter -> Take must fuse into 1 QueryBlock!"
    );
    let fused_b = eval_fused_rows(&tpl_b, &params_b, &data).unwrap();
    let sql_b: Vec<Product> = db
        .order_by(|p| p.id)
        .query(|p| p.available)
        .take(4)
        .all()
        .await
        .unwrap();

    assert_eq!(unfused_b, fused_b);
    assert_eq!(unfused_b, sql_b);
    assert_eq!(
        sql_b.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![3, 4, 5, 6]
    );
}

#[tokio::test]
async fn fuses_take_then_skip_and_preserves_take_zero_cardinality() {
    let data = stage_order_fixture();
    let sqlite_db = Sqlite::in_memory().unwrap();
    let db_owned = sqlite_db.create_table::<Product>().unwrap();
    sqlite_db.insert(&data).unwrap();
    let db = &db_owned;

    let plan = Product::plan().order_by(|p| p.id).take(6).skip(2);
    let unfused = eval_unfused_rows(None, &plan, &data).unwrap();
    let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
    assert_eq!(tpl.blocks.len(), 1);
    let fused = eval_fused_rows(&tpl, &params, &data).unwrap();
    let sql_rows: Vec<Product> = db.order_by(|p| p.id).take(6).skip(2).all().await.unwrap();
    let sql_cnt = db.order_by(|p| p.id).take(6).skip(2).count().await.unwrap();

    assert_eq!(unfused, fused);
    assert_eq!(unfused, sql_rows);
    assert_eq!(sql_cnt, 4);
    assert_eq!(
        sql_rows.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![3, 4, 5, 6]
    );

    let opt_zero: Option<Product> = db.query(|p| p.available).take(0).first().await.unwrap();
    let cnt_zero = db.query(|p| p.available).take(0).count().await.unwrap();
    let bool_zero = db.query(|p| p.available).take(0).exists().await.unwrap();
    assert_eq!(opt_zero, None);
    assert_eq!(cnt_zero, 0);
    assert!(!bool_zero);
}

#[test]
fn checked_arithmetic_does_not_reorder_fallible_expression_ahead_of_guard() {
    let mut data = stage_order_fixture();
    data[0].available = false;
    data[0].price = i64::MAX;

    let plan = Product::plan()
        .query(|p| p.available)
        .query(|p| (p.price + 100) >= 300);

    let unfused = eval_unfused_rows(None, &plan, &data).unwrap();
    let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
    let fused = eval_fused_rows(&tpl, &params, &data).unwrap();
    assert_eq!(unfused, fused);

    let sqlite_db = Sqlite::in_memory().unwrap().blocking();
    let sql_table = sqlite_db.create_table::<Product>().unwrap();
    sqlite_db.insert(&data).unwrap();
    let sql_rows = plan.on(&sql_table).all().unwrap();
    assert_eq!(unfused, sql_rows);

    let unguarded = Product::plan().query(|p| (p.price + 100) >= 300);
    assert_eq!(
        eval_unfused_rows(None, &unguarded, &data),
        Err(EvalError::ArithmeticOverflow)
    );
    let bad_err = unguarded.on(&sql_table).all().unwrap_err();
    assert!(matches!(
        bad_err,
        StorageError::Eval(EvalError::ArithmeticOverflow)
    ));
}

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
        prop_oneof![
            Just("Alpha".to_string()),
            Just("Café".to_string()),
            Just("100%_GPU".to_string())
        ],
        prop_oneof![Just("GPU".to_string()), Just("Node".to_string())],
        any::<bool>(),
        any::<bool>(),
        0usize..3,
        -500i64..=1500,
        prop::option::of(0i64..=100),
        prop::option::of(prop_oneof![
            Just("INTERNAL".to_string()),
            Just("VIP".to_string())
        ]),
    )
        .prop_map(
            move |(
                tenant_id,
                name,
                category,
                available,
                featured,
                tier_i,
                price,
                discount,
                tag,
            )| {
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
            },
        )
}

fn arb_dataset() -> impl Strategy<Value = Vec<Product>> {
    prop::collection::vec(0u8..1, 0..=12).prop_flat_map(|slots| {
        let strats: Vec<_> = (0..slots.len())
            .map(|i| arb_product((i + 1) as u64))
            .collect();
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

fn mongo_database() -> Option<Db<'static, MongoSyncDriver<'static>>> {
    live::database().cloned().map(MongoSync::from_db)
}

// Create one private collection per test. Keep it across proptest cases
// (including shrinking) and remove only the collection we actually created.
struct LiveVectors(linqr_qdrant::QdrantDb, String);

impl LiveVectors {
    fn discover() -> Option<Self> {
        let db = linqr_qdrant::Qdrant::connect(linqr_live::qdrant_uri()?);
        db.health_check().unwrap();
        let name = linqr_live::unique_name("algebra");
        db.create_collection_named::<VecDoc>(&name).unwrap();
        Some(Self(db, name))
    }

    fn load(&self, docs: &[VecDoc]) -> Dataset<'static, linqr_qdrant::QdrantDriver, VecDoc> {
        self.0.replace_named(&self.1, docs).unwrap();
        self.0.dataset_named(&self.1)
    }
}

impl Drop for LiveVectors {
    fn drop(&mut self) {
        linqr_live::check_cleanup(self.0.drop_collection(&self.1));
    }
}

// Reuse each database across generated cases. Bind both sides of a join
// to the same driver and run the very same assertions for every provider.
fn input_stores() -> (linqr_parquet::ParquetDb, linqr_redb::RedbDb) {
    (
        linqr_parquet::Parquet::with_row_group_size(2),
        linqr_redb::Redb::in_memory().unwrap(),
    )
}

macro_rules! check_inputs {
    ([$($store:ident),+], $($source:ident: $ty:ty = $seed:ident),+ => $checks:block) => {{
        macro_rules! run {
            ($db:ident) => {{
                $(
                    $db.replace_named(stringify!($seed), &$seed).unwrap();
                    let $source = &$db.dataset_named::<$ty>(stringify!($seed));
                )+
                $checks
            }};
        }
        $(run!($store);)+
    }};
}

fn algebra_config() -> ProptestConfig {
    use proptest::test_runner::FileFailurePersistence;
    ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn run_raw_rows<T: Queryable, D: SyncDriver>(
    driver: &D,
    rel: &str,
    tpl: &PhysicalTemplate,
    params: &[Scalar],
) -> Vec<T> {
    let rels = [rel.to_owned()];
    let raw = driver
        .query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &rels,
            exact_output_total: false,
        })
        .unwrap();
    decode_rows::<T>(raw).unwrap()
}

fn run_raw_projected<D: SyncDriver>(
    driver: &D,
    rel: &str,
    tpl: &PhysicalTemplate,
    params: &[Scalar],
) -> Vec<Vec<Scalar>> {
    let rels = [rel.to_owned()];
    driver
        .query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &rels,
            exact_output_total: false,
        })
        .unwrap()
}

fn run_raw_count<D: SyncDriver>(
    driver: &D,
    rel: &str,
    tpl: &PhysicalTemplate,
    params: &[Scalar],
) -> usize {
    if tpl.demand == TerminalDemand::Exists {
        return usize::from(run_raw_exists(driver, rel, tpl, params));
    }
    let rels = [rel.to_owned()];
    driver
        .query_count_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &rels,
            exact_output_total: false,
        })
        .unwrap()
}

fn run_raw_exists<D: SyncDriver>(
    driver: &D,
    rel: &str,
    tpl: &PhysicalTemplate,
    params: &[Scalar],
) -> bool {
    let rels = [rel.to_owned()];
    driver
        .query_exists_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &rels,
            exact_output_total: false,
        })
        .unwrap()
}

#[test]
fn proptest_pipeline_equivalence() {
    let (parquet, redb) = input_stores();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pg = linqr_live::postgres::discover_uri()
        .map(|uri| linqr_live::postgres::Fixture::connect(&rt, &uri).unwrap());
    let scratch = mongo_database().map(|db| live::Fixture::new(&db));
    let sqlite_db = Sqlite::in_memory().unwrap();
    let sql_table = sqlite_db.create_table::<Product>().unwrap();
    let sql_rel = sql_table.name().to_owned();
    let json_db = JsonDoc::new();
    let json_coll = json_db.collection::<Product>();
    let json_rel = json_coll.name().to_owned();

    proptest!(algebra_config(), |(
        dataset in arb_dataset(),
        steps in prop::collection::vec(arb_step(), 1..=6),
        threshold in -500i64..=1500,
    )| {
        sqlite_db.replace_rows(&dataset).unwrap();
        json_db.replace(&dataset).unwrap();

        // The store can filter and order these candidates. The local wildcard
        // stops after the skipped match and four deliveries, or at exhaustion.
        let mut candidates: Vec<_> = dataset.iter().filter(|p| p.price < threshold).collect();
        candidates.sort_by_key(|p| (p.price, p.id));
        let mut seen = 0;
        let expected_split: Vec<_> = candidates.iter().inspect(|_| seen += 1)
            .filter(|p| p.name.contains('a')).skip(1).take(4)
            .map(|p| (p.id, p.discount)).collect();
        let split = Product::plan()
            .query(|p| p.price < threshold && p.name.matches_pattern("*a*", None))
            .order_by(|p| (p.price, p.id)).skip(1).take(4).select(|p| (p.id, p.discount));
        let explicit = Product::plan()
            .query(q!(|p| p.price < threshold && p.name.matches_pattern("*a*", None)))
            .order_by(q!(|p| (p.price, p.id))).skip(1).take(4).select(q!(|p| (p.id, p.discount)));
        prop_assert_eq!(split.on(&dataset).all().unwrap(), &expected_split[..]);
        let check_split = |(rows, report): (Vec<_>, RunReport)| {
            prop_assert_eq!(rows, &expected_split[..]);
            prop_assert_eq!(report.progress.seen, Some(seen as u64));
            prop_assert_eq!(report.progress.yielded, expected_split.len() as u64);
            Ok(())
        };
        check_split(explicit.on(&json_coll.locally(seen)).measure().all().unwrap())?;
        check_split(rt.block_on(async { split.on(&sql_table.locally(seen)).measure().all().await }).unwrap())?;
        if seen > 0 {
            let limit = seen - 1;
            let sql = rt.block_on(async { explicit.on(&sql_table.locally(limit)).all().await });
            let doc = split.on(&json_coll.locally(limit)).all();
            prop_assert!(matches!(sql, Err(StorageError::Unsupported(_))));
            prop_assert!(matches!(doc, Err(StorageError::Unsupported(_))));
        }

        let below = dataset.iter().any(|p| p.price < threshold);
        prop_assert_eq!(dataset.query(|p| p.price < threshold).exists().unwrap(), below);
        prop_assert_eq!(dataset.query(q!(|p| p.price < threshold)).exists().unwrap(), below);
        let kept = dataset.iter().filter(|p| p.available && p.price < threshold).skip(1).take(5);
        let total = kept.clone().map(|p| p.price).sum::<i64>();
        let bound = Product::plan().query(|p| p.available && p.price < threshold).skip(1).take(5);
        prop_assert_eq!(bound.on(&dataset).count().unwrap(), kept.count());
        prop_assert_eq!(bound.on(&dataset).sum(|p| p.price), Ok(total));
        let population = dataset.iter().filter(|p| p.available && p.price < threshold).skip(1).take(5);
        let expected_summary = (population.clone().count() as u64, population.filter_map(|p| p.discount).sum::<i64>());
        prop_assert_eq!(bound.on(&dataset).aggregate(|g| (g.count(), g.discount.sum())), Ok(expected_summary));
        prop_assert_eq!(dataset.query(q!(|p| p.available && p.price < threshold)).skip(1).take(5)
            .aggregate(|g| (g.count(), g.value(q!(|p| p.discount)).sum())), Ok(expected_summary));

        let summary = bound.aggregate(|g| (g.count(), g.discount.sum()));
        let (template, params) = lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
        let expected_agg = vec![Scalar::U64(expected_summary.0), Scalar::I64(expected_summary.1)];
        prop_assert_eq!(eval_fused_aggregate(&template, &params, &dataset).unwrap(), expected_agg.clone());
        prop_assert_eq!(run_raw_projected(sqlite_db.blocking().driver(), &sql_rel, &template, &params), vec![expected_agg.clone()]);
        prop_assert_eq!(run_raw_projected(json_db.driver(), &json_rel, &template, &params), vec![expected_agg]);

        let projected = bound.select(|p| p.id);
        let expected_ids: Vec<_> = dataset.iter().filter(|p| p.available && p.price < threshold)
            .skip(1).take(5).map(|p| p.id).collect();
        let from_vec = Mutex::new(Vec::new());
        let (_, vec_report) = projected.on(&dataset)
            .observe(Monitor::new().on_item(|id: &u64, _| from_vec.lock().unwrap().push(*id)))
            .all()
            .unwrap();
        let from_feed = Mutex::new(Vec::new());
        let feed_percent = Mutex::new(Vec::new());
        let feed = linqr_stream::Feed::new(futures_util::stream::iter(dataset.clone()));
        let streamed = rt
            .block_on(
                projected.on(feed)
                    .observe(
                        Monitor::new()
                            .on_item(|id: &u64, _| from_feed.lock().unwrap().push(*id))
                            .on_percent(|p| feed_percent.lock().unwrap().push(p)),
                    )
                    .for_each(async |_| {}),
            )
            .unwrap();
        prop_assert_eq!(from_vec.into_inner().unwrap(), &expected_ids[..]);
        prop_assert_eq!(from_feed.into_inner().unwrap(), &expected_ids[..]);
        prop_assert_eq!(vec_report.progress.facts.input_total, Some(dataset.len() as u64));
        prop_assert_eq!(streamed.progress.facts, RunFacts::stream());
        prop_assert_eq!(streamed.progress.yielded, vec_report.progress.yielded);
        prop_assert!(feed_percent.into_inner().unwrap().is_empty());
        prop_assert_eq!(dataset.query(q!(|p| p.available && p.price < threshold)).skip(1).take(5)
            .sum(q!(|p| p.price)), Ok(total));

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
                    plan.query(|p| p.tier == Tier::Clearance || p.tier == Tier::Vip)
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

        let oracle_a = eval_unfused_rows(None, &plan, &dataset).unwrap();
        let (tpl_rows, params_rows) = lower_to_physical(
            None,
            &plan,
            Fetch::All,
        ).unwrap();
        let oracle_b = eval_fused_rows(&tpl_rows, &params_rows, &dataset).unwrap();
        let art_rows = SqliteCompiler::compile(&tpl_rows).unwrap();
        let oracle_c: Vec<Product> = run_raw_rows(sqlite_db.blocking().driver(), &sql_rel, &tpl_rows, &params_rows);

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

        let q_mem = eval_unfused_rows(None, &plan_q, &dataset).unwrap();
        let (tpl_q, params_q) = lower_to_physical(
            None,
            &plan_q,
            Fetch::All,
        ).unwrap();
        let q_sql: Vec<Product> = run_raw_rows(sqlite_db.blocking().driver(), &sql_rel, &tpl_q, &params_q);
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &q_mem, order_state),
            "closure plan != q! plan (reference evaluator) for steps={steps:?}"
        );
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &q_sql, order_state),
            "closure plan != q! plan (SQLite) for steps={steps:?}"
        );

        let pipeline = JsonDocCompiler::compile(&tpl_rows).unwrap();
        let doc_c: Vec<Product> = run_raw_rows(json_db.driver(), &json_rel, &tpl_rows, &params_rows);
        let doc_q: Vec<Product> = run_raw_rows(json_db.driver(), &json_rel, &tpl_q, &params_q);
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &doc_c, order_state),
            "Unfused (A) != documents for steps={steps:?}, pipeline={}",
            pipeline.to_json()
        );
        prop_assert!(
            rows_match_by_order_state(&oracle_a, &doc_q, order_state),
            "closure plan != q! plan (documents) for steps={steps:?}"
        );

        let (tpl_cnt, p_cnt) = lower_to_physical(None, plan.count().plan(), Fetch::All).unwrap();
        let sql_cnt = run_raw_count(sqlite_db.blocking().driver(), &sql_rel, &tpl_cnt, &p_cnt);
        prop_assert_eq!(sql_cnt, oracle_a.len());

        let (tpl_ex, p_ex) = lower_to_physical(None, plan.exists().plan(), Fetch::All).unwrap();
        let sql_ex = run_raw_exists(sqlite_db.blocking().driver(), &sql_rel, &tpl_ex, &p_ex);
        prop_assert_eq!(sql_ex, !oracle_a.is_empty());
        prop_assert_eq!(run_raw_count(json_db.driver(), &json_rel, &tpl_cnt, &p_cnt), oracle_a.len());
        prop_assert_eq!(run_raw_exists(json_db.driver(), &json_rel, &tpl_ex, &p_ex), !oracle_a.is_empty());

        let bound = (threshold.unsigned_abs() % 9) as usize;
        let expected = oracle_a.len();
        prop_assert_eq!(plan.on(&dataset).at_least(bound).unwrap(), expected >= bound);
        prop_assert_eq!(plan_q.on(&dataset).at_least(bound).unwrap(), expected >= bound);
        prop_assert_eq!(plan.on(&dataset).exactly(1).unwrap(), expected == 1);
        prop_assert_eq!(plan_q.on(&dataset).exactly(1).unwrap(), expected == 1);
        let (bounded, args) = lower_to_physical(None, plan.at_least(bound).plan(), Fetch::All).unwrap();
        prop_assert_eq!(eval_fused_rows(&bounded, &args, &dataset).unwrap().len(), expected.min(bound));
        prop_assert_eq!(run_raw_count(sqlite_db.blocking().driver(), &sql_rel, &bounded, &args), expected.min(bound));
        prop_assert_eq!(run_raw_count(json_db.driver(), &json_rel, &bounded, &args), expected.min(bound));

        check_inputs!([parquet, redb], table: Product = dataset => {
            for saved in [&plan, &plan_q] {
                let rows = saved.on(table).all().unwrap();
                prop_assert!(rows_match_by_order_state(&oracle_a, &rows, order_state), "rows for {steps:?}");
            }
            prop_assert_eq!(plan.on(table).count().unwrap(), expected);
            prop_assert_eq!(plan_q.on(table).exists().unwrap(), expected != 0);
            prop_assert_eq!(plan.on(table).at_least(bound).unwrap(), expected >= bound);
        });

        if let Some(pg) = &pg {
            let table = &pg.load(0, &dataset).unwrap();
            check_split(rt.block_on(async { explicit.on(&table.locally(seen)).measure().all().await }).unwrap())?;
            for saved in [&plan, &plan_q] {
                let actual = rt.block_on(async { saved.on(table).all().await }).unwrap();
                prop_assert!(rows_match_by_order_state(&oracle_a, &actual, order_state), "PostgreSQL rows for {steps:?}");
            }
            prop_assert_eq!(rt.block_on(async { plan.on(table).count().await }).unwrap(), expected);
            prop_assert_eq!(rt.block_on(async { plan_q.on(table).exists().await }).unwrap(), expected != 0);
            prop_assert_eq!(rt.block_on(async { plan.on(table).at_least(bound).await }).unwrap(), expected >= bound);
        }

        if let Some(scratch) = &scratch {
            let mongo = scratch.load(&dataset).unwrap();
            check_split(split.on(&mongo.locally(seen)).measure().all().unwrap())?;
            let mongo_rel = mongo.name().to_owned();
            let art = MongoCompiler::compile(&tpl_rows).unwrap();
            let mongo_c: Vec<Product> = run_raw_rows(mongo.driver(), &mongo_rel, &tpl_rows, &params_rows);
            let mongo_q: Vec<Product> = run_raw_rows(mongo.driver(), &mongo_rel, &tpl_q, &params_q);
            prop_assert!(
                rows_match_by_order_state(&oracle_a, &mongo_c, order_state),
                "Unfused (A) != MongoDB for steps={steps:?}, pipeline={:?}",
                art.bind(&params_rows)
            );
            prop_assert!(
                rows_match_by_order_state(&oracle_a, &mongo_q, order_state),
                "closure plan != q! plan (MongoDB) for steps={steps:?}"
            );
            prop_assert_eq!(run_raw_count(mongo.driver(), &mongo_rel, &bounded, &args), expected.min(bound));
            prop_assert_eq!(run_raw_count(mongo.driver(), &mongo_rel, &tpl_cnt, &p_cnt), oracle_a.len());
            prop_assert_eq!(run_raw_exists(mongo.driver(), &mongo_rel, &tpl_ex, &p_ex), !oracle_a.is_empty());
        }
    });
}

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
        prop_oneof![
            Just("fix".to_string()),
            Just("Café 🦀".to_string()),
            Just("".to_string())
        ],
        any::<bool>(),
        -20i64..=40,
        0i64..=6,
        0usize..4,
        prop::option::of(prop_oneof![Just("ana".to_string()), Just("bo".to_string())]),
    )
        .prop_map(
            move |(title, done, points, updated_at, pri, reviewer)| WorkItem {
                id,
                title,
                done,
                points,
                meta: WorkMeta {
                    updated_at: updated_at * 50,
                    priority: Priority::ALL[pri],
                    reviewer,
                },
            },
        )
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
fn proptest_pipeline_equivalence_on_nested_entity() {
    let (parquet, redb) = input_stores();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pg = linqr_live::postgres::discover_uri()
        .map(|uri| linqr_live::postgres::Fixture::connect(&rt, &uri).unwrap());
    let scratch = mongo_database().map(|db| live::Fixture::new(&db));
    let sqlite_db = Sqlite::in_memory().unwrap();
    let sql_table = sqlite_db.create_table::<WorkItem>().unwrap();
    let sql_rel = sql_table.name().to_owned();
    let json_db = JsonDoc::new();
    let json_coll = json_db.collection::<WorkItem>();
    let json_rel = json_coll.name().to_owned();

    proptest!(algebra_config(), |(
        dataset in prop::collection::vec(0u8..1, 0..=12).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_work_item((i + 1) as u64)).collect::<Vec<_>>()
        }),
        steps in prop::collection::vec(arb_work_step(), 1..=6),
    )| {
        sqlite_db.replace_rows(&dataset).unwrap();
        json_db.replace(&dataset).unwrap();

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
                    plan.query(|w| (w.meta.priority == Priority::Critical || w.meta.priority == Priority::Low) || w.title.len() == 10usize),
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

        let demand = || Fetch::All;
        let order_state = plan.order_state(OrderState::UnorderedBag);
        let same = |a: &[WorkItem], b: &[WorkItem]| rows_match_by_order_state(a, b, order_state);

        let reference = eval_unfused_rows(None, &plan, &dataset).unwrap();
        let reference_q = eval_unfused_rows(None, &plan_q, &dataset).unwrap();
        prop_assert!(same(&reference, &reference_q), "closure != q! (reference) for {steps:?}");

        let (tpl, params) = lower_to_physical(None, &plan, demand()).unwrap();
        let (tpl_q, params_q) = lower_to_physical(None, &plan_q, demand()).unwrap();
        let fused = eval_fused_rows(&tpl, &params, &dataset).unwrap();
        prop_assert!(same(&reference, &fused), "reference != fused for {steps:?}");

        let expected_points = reference.iter().map(|w| w.points).filter(|p| *p >= 0).collect::<Vec<_>>();
        let selected = plan.select(|w| w.points).query(|p| *p >= 0);
        let selected_q = plan_q.select(q!(|w| w.points)).query(q!(|p| *p >= 0));
        prop_assert_eq!(selected.on(&dataset).all().unwrap(), &expected_points[..]);
        prop_assert_eq!(selected_q.on(&dataset).all().unwrap(), &expected_points[..]);

        let sql = SqliteCompiler::compile(&tpl).unwrap();
        let sqlite: Vec<WorkItem> = run_raw_rows(sqlite_db.blocking().driver(), &sql_rel, &tpl, &params);
        let sqlite_q: Vec<WorkItem> = run_raw_rows(sqlite_db.blocking().driver(), &sql_rel, &tpl_q, &params_q);
        prop_assert!(same(&reference, &sqlite), "reference != SQLite for {steps:?}, sql={}", sql.sql);
        prop_assert!(same(&reference, &sqlite_q), "reference != SQLite (q!) for {steps:?}");

        let pipeline = JsonDocCompiler::compile(&tpl).unwrap();
        let doc: Vec<WorkItem> = run_raw_rows(json_db.driver(), &json_rel, &tpl, &params);
        let doc_q: Vec<WorkItem> = run_raw_rows(json_db.driver(), &json_rel, &tpl_q, &params_q);
        prop_assert!(same(&reference, &doc), "reference != documents for {steps:?}, pipeline={}", pipeline.to_json());
        prop_assert!(same(&reference, &doc_q), "reference != documents (q!) for {steps:?}");

        let (tpl_cnt, p_cnt) = lower_to_physical(None, plan.count().plan(), Fetch::All).unwrap();
        let (tpl_ex, p_ex) = lower_to_physical(None, plan_q.exists().plan(), Fetch::All).unwrap();
        prop_assert_eq!(run_raw_count(sqlite_db.blocking().driver(), &sql_rel, &tpl_cnt, &p_cnt), reference.len());
        prop_assert_eq!(run_raw_count(json_db.driver(), &json_rel, &tpl_cnt, &p_cnt), reference.len());
        prop_assert_eq!(run_raw_exists(sqlite_db.blocking().driver(), &sql_rel, &tpl_ex, &p_ex), !reference.is_empty());
        prop_assert_eq!(run_raw_exists(json_db.driver(), &json_rel, &tpl_ex, &p_ex), !reference.is_empty());

        let expected_sum = reference.iter().map(|row| row.points).sum::<i64>();
        let sum = plan.sum(|w| w.points);
        let sum_q = plan_q.sum(q!(|w| w.points));
        let (tpl_sum, p_sum) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
        let (tpl_sum_q, p_sum_q) = lower_to_physical(None, sum_q.plan(), Fetch::All).unwrap();
        let expected_sum_row = vec![vec![Scalar::I64(expected_sum)]];
        prop_assert_eq!(
            run_raw_projected(sqlite_db.blocking().driver(), &sql_rel, &tpl_sum, &p_sum),
            expected_sum_row.clone(),
        );
        prop_assert_eq!(
            run_raw_projected(sqlite_db.blocking().driver(), &sql_rel, &tpl_sum_q, &p_sum_q),
            expected_sum_row.clone(),
        );
        prop_assert_eq!(
            run_raw_projected(json_db.driver(), &json_rel, &tpl_sum, &p_sum),
            expected_sum_row.clone(),
        );
        prop_assert_eq!(
            run_raw_projected(json_db.driver(), &json_rel, &tpl_sum_q, &p_sum_q),
            expected_sum_row,
        );

        check_inputs!([parquet, redb], table: WorkItem = dataset => {
            for saved in [&plan, &plan_q] {
                prop_assert!(same(&reference, &saved.on(table).all().unwrap()), "nested rows for {steps:?}");
                prop_assert_eq!(saved.on(table).sum(|w| w.points).unwrap(), expected_sum);
            }
            prop_assert_eq!(selected_q.on(table).all().unwrap(), &expected_points[..]);
            prop_assert_eq!(plan.on(table).count().unwrap(), reference.len());
            prop_assert_eq!(plan_q.on(table).exists().unwrap(), !reference.is_empty());
        });

        if let Some(pg) = &pg {
            let table = &pg.load(0, &dataset).unwrap();
            for saved in [&plan, &plan_q] {
                let actual = rt.block_on(async { saved.on(table).all().await }).unwrap();
                prop_assert!(same(&reference, &actual), "PostgreSQL rows for {steps:?}");
                prop_assert_eq!(rt.block_on(async { saved.on(table).sum(|w| w.points).await }).unwrap(), expected_sum);
            }
            prop_assert_eq!(rt.block_on(async { plan.on(table).count().await }).unwrap(), reference.len());
            prop_assert_eq!(rt.block_on(async { plan_q.on(table).exists().await }).unwrap(), !reference.is_empty());
        }

        if let Some(scratch) = &scratch {
            let mongo = scratch.load(&dataset).unwrap();
            let mongo_rel = mongo.name().to_owned();
            let art = MongoCompiler::compile(&tpl).unwrap();
            let sum = reference.iter().map(|row| row.points).sum::<i64>();
            prop_assert_eq!(plan.on(&mongo).sum(|w| w.points).unwrap(), sum);
            prop_assert_eq!(plan_q.on(&mongo).sum(q!(|w| w.points)).unwrap(), sum);
            let got: Vec<WorkItem> = run_raw_rows(mongo.driver(), &mongo_rel, &tpl, &params);
            let got_q: Vec<WorkItem> = run_raw_rows(mongo.driver(), &mongo_rel, &tpl_q, &params_q);
            prop_assert!(same(&reference, &got), "reference != MongoDB for {steps:?}, pipeline={:?}", art.bind(&params));
            prop_assert!(same(&reference, &got_q), "reference != MongoDB (q!) for {steps:?}");
            prop_assert_eq!(run_raw_count(mongo.driver(), &mongo_rel, &tpl_cnt, &p_cnt), reference.len());
            prop_assert_eq!(run_raw_exists(mongo.driver(), &mongo_rel, &tpl_ex, &p_ex), !reference.is_empty());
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
        // Per-row `value * quantity` is checked in `i64`; outer `.sum(..)` accumulates associatively in `i128`!
        let expected = orders.iter().filter(|o| o.paid)
            .flat_map(|o| items.iter().take(right_limit).filter(move |i| o.id == i.order_id))
            .try_fold(0i128, |sum, i| {
                let prod = i.value.checked_mul(i.quantity).ok_or(linqr::EvalError::ArithmeticOverflow)?;
                Ok(sum + i128::from(prod))
            })
            .and_then(|wide| i64::try_from(wide).map_err(|_| linqr::EvalError::ArithmeticOverflow));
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
            if available { orders.with(on).all().unwrap() } else { orders.without(on).all().unwrap() }
        };
        for (available, expected) in [(true, with), (false, without)] {
            let actual = related(available);
            prop_assert_eq!(actual.len(), expected.len());
            prop_assert!(actual.into_iter().zip(&expected).all(|(a, e)| std::ptr::eq(a, *e)));
            let query = orders.query(|o| o.paid);
            let cached = if available {
                query.with(indexed.on(|o, i| o.id == i.order_id)).all().unwrap()
            } else {
                query.without(indexed.on(|o, i| o.id == i.order_id)).all().unwrap()
            };
            prop_assert_eq!(cached.len(), expected.len());
            prop_assert!(cached.into_iter().zip(expected).all(|(a, e)| std::ptr::eq(a, e)));
        }

        let mut pages = orders.query(q!(|o| o.paid)).order_by(|o| o.id)
            .take(right_limit).select(q!(|o| o.id)).stream();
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

// A fixed input must yield exactly the independently ordered chunks, including
// an empty first page. Bound the loop even if a cursor fails to advance.
fn check_pages<T: std::fmt::Debug + PartialEq>(
    expected: &[T],
    size: usize,
    mut read: impl FnMut(Option<&Cursor>) -> SeekPage<T>,
) -> Result<(), TestCaseError> {
    let mut cursor = None;
    let mut remaining = expected;
    loop {
        let page = read(cursor.as_ref());
        let (chunk, rest) = remaining.split_at(size.min(remaining.len()));
        prop_assert_eq!(page.items.as_slice(), chunk);
        prop_assert_eq!(page.has_more, !rest.is_empty());
        prop_assert_eq!(page.next.is_some(), page.has_more);
        if rest.is_empty() {
            return Ok(());
        }
        cursor = page.next;
        remaining = rest;
    }
}

#[test]
fn proptest_grouped_and_aggregate_oracle_equivalence() {
    let (parquet, redb) = input_stores();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pg = linqr_live::postgres::discover_uri()
        .map(|uri| linqr_live::postgres::Fixture::connect(&rt, &uri).unwrap());
    let scratch = mongo_database().map(|db| live::Fixture::new(&db));
    let sqlite_db = Sqlite::in_memory().unwrap();
    let sqlite_owned = sqlite_db.create_table::<WorkItem>().unwrap();
    let sqlite_rel = sqlite_owned.name().to_owned();
    let sqlite_tbl = &sqlite_owned;
    let docs_db = JsonDoc::new();
    let docs_owned = docs_db.collection::<WorkItem>();
    let docs_rel = docs_owned.name().to_owned();
    let docs = &docs_owned;

    proptest!(algebra_config(), |(
        dataset in prop::collection::vec(0u8..1, 0..=14).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_work_item((i + 1) as u64)).collect::<Vec<_>>()
        }),
        min_points in -25i64..=35,
        min_group_count in 0u64..=3,
        window_skip in 0usize..=2,
        window_take in 0usize..=4,
    )| {
        sqlite_db.replace_rows(&dataset).unwrap();
        docs_db.replace(&dataset).unwrap();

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

        prop_assert_eq!(base.on(&dataset).min(|w| w.meta.priority).unwrap(), expected_min_pri);
        prop_assert_eq!(base_q.on(slice).max(q!(|w| w.meta.priority)).unwrap(), expected_max_pri);
        prop_assert_eq!(
            base.on(&dataset).aggregate(|g| (
                g.count(),
                g.points.sum(),
                g.points.min(),
                g.points.max(),
                g.meta.priority.min(),
                g.meta.priority.max(),
            )).unwrap(),
            expected_summary,
        );
        prop_assert_eq!(
            base_q.on(slice).aggregate(|g| (
                g.count(),
                g.value(q!(|w| w.points)).sum(),
                g.value(q!(|w| w.points)).min(),
                g.value(q!(|w| w.points)).max(),
                g.value(q!(|w| w.meta.priority)).min(),
                g.value(q!(|w| w.meta.priority)).max(),
            )).unwrap(),
            expected_summary,
        );

        let feed_summary = rt.block_on(async {
            base.on(linqr_stream::Feed::new(futures_util::stream::iter(dataset.clone())))
                .aggregate(|g| (
                    g.count(),
                    g.points.sum(),
                    g.points.min(),
                    g.points.max(),
                    g.meta.priority.min(),
                    g.meta.priority.max(),
                ))
                .await
        }).unwrap();
        prop_assert_eq!(feed_summary, expected_summary);

        prop_assert_eq!(
            rt.block_on(async {
                base.on(sqlite_tbl).aggregate(|g| (
                    g.count(),
                    g.points.sum(),
                    g.points.min(),
                    g.points.max(),
                    g.meta.priority.min(),
                    g.meta.priority.max(),
                )).await
            }).unwrap(),
            expected_summary,
        );
        prop_assert_eq!(
            base_q.on(docs).aggregate(|g| (
                g.count(),
                g.value(q!(|w| w.points)).sum(),
                g.value(q!(|w| w.points)).min(),
                g.value(q!(|w| w.points)).max(),
                g.value(q!(|w| w.meta.priority)).min(),
                g.value(q!(|w| w.meta.priority)).max(),
            )).unwrap(),
            expected_summary,
        );

        let sql_avg = rt.block_on(async { base.on(sqlite_tbl).avg(|w| w.points).await }).unwrap();
        let doc_avg = base.on(docs).avg(|w| w.points).unwrap();
        match (expected_avg, sql_avg, doc_avg) {
            (None, None, None) => {}
            (Some(e), Some(s), Some(d)) => {
                prop_assert!((e - s).abs() <= 1e-11, "sqlite avg {s} != {e}");
                prop_assert!((e - d).abs() <= 1e-11, "jsondoc avg {d} != {e}");
            }
            other => prop_assert!(false, "avg mismatch: {other:?}"),
        }

        let grouped = base
            .clone()
            .group_by(|w| (w.done, w.meta.priority))
            .select(|g| (
                g.key(),
                g.count(),
                g.points.sum(),
                g.points.min(),
                g.points.max(),
                g.meta.updated_at.max(),
            ))
            .query(move |r| r.1 >= min_group_count)
            .order_by(|r| (r.0.0, r.0.1.desc()))
            .skip(window_skip)
            .take(window_take);

        let grouped_q = base_q
            .clone()
            .group_by(q!(|w| (w.done, w.meta.priority)))
            .select(|g| (
                g.key(),
                g.count(),
                g.value(q!(|w| w.points)).sum(),
                g.value(q!(|w| w.points)).min(),
                g.value(q!(|w| w.points)).max(),
                g.value(q!(|w| w.meta.updated_at)).max(),
            ))
            .query(q!(|r| r.1 >= min_group_count))
            .order_by(q!(|r| (r.0.0, r.0.1.desc())))
            .skip(window_skip)
            .take(window_take);

        let expected_groups = grouped.on(&dataset).all().unwrap();
        prop_assert_eq!(grouped_q.on(slice).all().unwrap(), expected_groups.clone());
        prop_assert_eq!(grouped.on(&sqlite_db.blocking().table::<WorkItem>()).all().unwrap(), expected_groups.clone());
        prop_assert_eq!(rt.block_on(async { grouped_q.on(sqlite_tbl).all().await }).unwrap(), expected_groups.clone());
        prop_assert_eq!(grouped.on(docs).all().unwrap(), expected_groups.clone());
        prop_assert_eq!(grouped_q.on(docs).all().unwrap(), expected_groups.clone());

        let (tpl_g, params_g) = lower_to_physical(
            None,
            &grouped,
            Fetch::All,
        ).unwrap();
        let fused_scalars = eval_fused_projected(&tpl_g, &params_g, &dataset).unwrap();
        let sql_scalars = run_raw_projected(sqlite_db.blocking().driver(), &sqlite_rel, &tpl_g, &params_g);
        let doc_scalars = run_raw_projected(docs_db.driver(), &docs_rel, &tpl_g, &params_g);
        prop_assert_eq!(&fused_scalars, &sql_scalars);
        prop_assert_eq!(&fused_scalars, &doc_scalars);

        // Repeated composite keys collapse before paging. Counts tie and
        // missing reviewers sort last in descending order.
        let mut counts = std::collections::BTreeMap::new();
        for row in &filtered {
            *counts.entry((row.done, row.meta.reviewer.clone())).or_insert(0u64) += 1;
        }
        let mut expected_pages: Vec<_> = counts.into_iter().collect();
        expected_pages.sort_by(|((a, x), n), ((b, y), m)| {
            m.cmp(n).then_with(|| y.cmp(x)).then_with(|| a.cmp(b))
        });
        let size = window_take + 1;
        let pages = base.clone()
            .group_by(|w| (w.done, w.meta.reviewer))
            .select(|g| (g.key(), g.count()))
            .order_by(|r| (r.1.desc(), r.0.1.desc(), r.0.0));
        let explicit_pages = base_q.clone()
            .group_by(q!(|w| (w.done, w.meta.reviewer)))
            .select(|g| (g.key(), g.count()))
            .order_by(q!(|r| (r.1.desc(), r.0.1.desc(), r.0.0)));
        prop_assert_eq!(pages.on(slice).all().unwrap(), &expected_pages[..]);
        let jump = explicit_pages.page(size).number(2).with_total();
        let second = slice.ask(&jump).unwrap();
        let expected_window: Vec<_> = expected_pages.iter().skip(size).take(size).cloned().collect();
        prop_assert_eq!(&second.items, &expected_window);
        prop_assert_eq!(second.total, expected_pages.len());
        prop_assert_eq!(second.has_more, expected_pages.len() > size * 2);
        prop_assert_eq!(&second, &docs.ask(&jump).unwrap());
        prop_assert_eq!(&second, &rt.block_on(async { sqlite_tbl.ask(&jump).await }).unwrap());
        check_pages(&expected_pages, size, |cursor| {
            explicit_pages.on(slice).page(size).after(cursor).run().unwrap()
        })?;
        check_pages(&expected_pages, size, |cursor| {
            rt.block_on(async { pages.on(sqlite_tbl).page(size).after(cursor).await }).unwrap()
        })?;
        check_pages(&expected_pages, size, |cursor| {
            explicit_pages.on(docs).page(size).after(cursor).run().unwrap()
        })?;

        let by_reviewer = base
            .clone()
            .group_by(|w| w.meta.reviewer)
            .select(|g| (g.key(), g.count(), g.points.sum(), g.meta.priority.min(), g.meta.priority.max()))
            .order_by(|r| r.0);
        let by_reviewer_q = base_q
            .clone()
            .group_by(q!(|w| w.meta.reviewer))
            .select(|g| (
                g.key(),
                g.count(),
                g.value(q!(|w| w.points)).sum(),
                g.value(q!(|w| w.meta.priority)).min(),
                g.value(q!(|w| w.meta.priority)).max(),
            ))
            .order_by(q!(|r| r.0));
        let expected_reviewers = by_reviewer.on(&dataset).all().unwrap();
        prop_assert_eq!(by_reviewer_q.on(slice).all().unwrap(), expected_reviewers.clone());
        prop_assert_eq!(rt.block_on(async { by_reviewer.on(sqlite_tbl).all().await }).unwrap(), expected_reviewers.clone());
        prop_assert_eq!(by_reviewer_q.on(docs).all().unwrap(), expected_reviewers.clone());

        check_inputs!([parquet, redb], table: WorkItem = dataset => {
            let summary = base.on(table).aggregate(|g| (
                g.count(), g.points.sum(), g.points.min(), g.points.max(),
                g.meta.priority.min(), g.meta.priority.max(),
            )).unwrap();
            prop_assert_eq!(summary, expected_summary);
            match (expected_avg, base_q.on(table).avg(|w| w.points).unwrap()) {
                (None, None) => {}
                (Some(e), Some(a)) => prop_assert!((e - a).abs() <= 1e-11, "avg {a} != {e}"),
                other => prop_assert!(false, "avg mismatch {other:?}"),
            }
            prop_assert_eq!(&grouped.on(table).all().unwrap(), &expected_groups);
            prop_assert_eq!(&by_reviewer_q.on(table).all().unwrap(), &expected_reviewers);
            check_pages(&expected_pages, size, |cursor| {
                pages.on(table).page(size).after(cursor).run().unwrap()
            })?;
        });

        if let Some(pg) = &pg {
            let table = &pg.load(0, &dataset).unwrap();
            let summary = rt.block_on(async { base.on(table).aggregate(|g| (
                g.count(), g.points.sum(), g.points.min(), g.points.max(),
                g.meta.priority.min(), g.meta.priority.max(),
            )).await }).unwrap();
            prop_assert_eq!(summary, expected_summary);
            let avg = rt.block_on(async { base_q.on(table).avg(|w| w.points).await }).unwrap();
            match (expected_avg, avg) {
                (None, None) => {}
                (Some(e), Some(a)) => prop_assert!((e - a).abs() <= 1e-11, "PostgreSQL avg {a} != {e}"),
                other => prop_assert!(false, "PostgreSQL avg mismatch {other:?}"),
            }
            prop_assert_eq!(rt.block_on(async { grouped.on(table).all().await }).unwrap(), expected_groups.clone());
            prop_assert_eq!(rt.block_on(async { by_reviewer_q.on(table).all().await }).unwrap(), expected_reviewers.clone());
            check_pages(&expected_pages, size, |cursor| {
                rt.block_on(async { explicit_pages.on(table).page(size).after(cursor).await }).unwrap()
            })?;
        }

        if let Some(scratch) = &scratch {
            let mongo = scratch.load(&dataset).unwrap();
            let mongo = &mongo;
            prop_assert_eq!(
                base.on(mongo).aggregate(|g| (
                    g.count(),
                    g.points.sum(),
                    g.points.min(),
                    g.points.max(),
                    g.meta.priority.min(),
                    g.meta.priority.max(),
                )).unwrap(),
                expected_summary,
            );
            let mongo_avg = base.on(mongo).avg(|w| w.points).unwrap();
            match (expected_avg, mongo_avg) {
                (None, None) => {}
                (Some(e), Some(m)) => prop_assert!((e - m).abs() <= 1e-11, "mongo avg {m} != {e}"),
                other => prop_assert!(false, "mongo avg mismatch: {other:?}"),
            }
            prop_assert_eq!(grouped.on(mongo).all().unwrap(), expected_groups);
            prop_assert_eq!(by_reviewer_q.on(mongo).all().unwrap(), expected_reviewers);
            check_pages(&expected_pages, size, |cursor| {
                pages.on(mongo).page(size).after(cursor).run().unwrap()
            })?;
        }
    });
}

fn arb_ledger_order(id: u64) -> impl Strategy<Value = LedgerOrder> {
    (
        1u64..=2,
        prop_oneof![
            Just("NA".to_string()),
            Just("EU".to_string()),
            Just("APAC".to_string())
        ],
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

struct SlotJoin(StorageRelation<usize>);

impl std::borrow::Borrow<StorageRelation<usize>> for SlotJoin {
    fn borrow(&self) -> &StorageRelation<usize> {
        &self.0
    }
}

impl<T: Queryable> linqr::LinqSource for SlotTable<T> {
    type Entity = T;
    type Family = linqr::SyncAdapter;
}

impl<T: Queryable> JoinSource for SlotTable<T> {
    type Backend = SlotJoin;
    fn join_leaf(self, plan: linqr::ir::LogicalPlan<T>) -> SlotJoin {
        SlotJoin(StorageRelation::from_table::<T>(self.0, None).with_plan(&plan))
    }
}

impl<T: Queryable> JoinStart for SlotTable<T> {}

impl JoinBackend for SlotJoin {
    type Family = linqr::SyncAdapter;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;
    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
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
        prop_assert_eq!(distinct_plan.on(&orders).all().unwrap(), expected_regions.clone());
        prop_assert_eq!(distinct_plan_q.on(order_slice).all().unwrap(), expected_regions);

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
                .all()
                .unwrap(),
            expected_with
        );
        prop_assert_eq!(
            order_slice
                .query(q!(|o| o.tenant_id == 1))
                .without(line_slice.on(|o, l| o.id == l.order_id))
                .select(q!(|o| o.id))
                .all()
                .unwrap(),
            expected_without
        );

        let pairs = order_slice
            .query(|o| o.tenant_id == 1 && o.customer.contains(needle))
            .join(line_slice.on(|o, l| o.id == l.order_id))
            .pairs()
            .unwrap();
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
            .select(|g| (g.key(), g.count(), g.1.sum()))
            .order_by(|r| r.0)
            .all()
            .unwrap();
        let grouped_q = order_slice
            .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
            .join(line_slice.on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(q!(|row| row.0))
            .select(|g| (g.key(), g.count(), g.value(q!(|row| row.1)).sum()))
            .order_by(q!(|r| r.0))
            .all()
            .unwrap();
        prop_assert_eq!(&grouped_vec, &grouped_q);

        let slot_q = SlotTable::<LedgerOrder>(0, std::marker::PhantomData)
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .join(SlotTable::<LedgerLine>(1, std::marker::PhantomData).on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key(), g.count(), g.1.sum()))
            .order_by(|r| r.0);
        let (slot_src, post_plan) = slot_q.into_parts();
        let (tpl, params, slots) =
            lower_join_to_physical(slot_src.tree(), &post_plan, Fetch::All).unwrap();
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
fn proptest_cross_topology_oracles() {
    let (parquet, redb) = input_stores();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mongo = mongo_database().map(|db| (live::Fixture::new(&db), live::Fixture::new(&db)));
    let pg = linqr_live::postgres::discover_uri().map(|uri| {
        linqr_live::postgres::Fixture::connect(&rt, &uri)
            .expect("reachable PostgreSQL must open a test pool")
    });

    let sqlite_db = Sqlite::in_memory().unwrap();
    let sq_orders_owned = sqlite_db
        .create_table_named::<LedgerOrder>("orders")
        .unwrap();
    let sq_lines_owned = sqlite_db.create_table_named::<LedgerLine>("lines").unwrap();
    let sq_orders = &sq_orders_owned;
    let sq_lines = &sq_lines_owned;

    let json_db = JsonDoc::new();

    proptest!(algebra_config(), |(
        orders in prop::collection::vec(0u8..1, 0..=7).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_order((i + 1) as u64)).collect::<Vec<_>>()
        }),
        lines in prop::collection::vec(0u8..1, 0..=10).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_line((i + 1) as u64)).collect::<Vec<_>>()
        }),
        needle in arb_needle(),
    )| {
        sqlite_db.replace_rows_named("orders", &orders).unwrap();
        sqlite_db.replace_rows_named("lines", &lines).unwrap();

        let zero = linqr::Decimal::ZERO;

        // Unit prices are in cents and quantities run from 1 to 8. Three
        // additional places cover every terminating quotient in this range.
        let unit_prices: Result<Vec<_>, _> = lines.iter().map(|l| {
            let price = l.unit_price;
            let units = price.mantissa() * 10_i128.pow(5 - u32::from(price.scale()));
            let qty = l.qty.mantissa();
            if units % qty == 0 {
                Ok(Decimal::try_new(units / qty, 5).unwrap())
            } else {
                Err(EvalError::InexactDivision)
            }
        }).collect();
        let shares = LedgerLine::plan().order_by(|l| l.id).select(|l| l.unit_price / l.qty);
        let shares_q = LedgerLine::plan().order_by(q!(|l| l.id)).select(q!(|l| l.unit_price / l.qty));
        prop_assert_eq!(shares.on(&lines).all(), unit_prices.clone());
        prop_assert_eq!(shares_q.on(&lines).all(), unit_prices.clone());
        let check_shares = |result: Result<Vec<Decimal>, StorageError>| {
            let actual = result.map_err(|error| match error {
                StorageError::Eval(e) => e,
                other => panic!("unexpected unit price failure: {other}"),
            });
            prop_assert_eq!(actual, unit_prices.clone());
            Ok(())
        };
        check_shares(rt.block_on(async { shares.on(sq_lines).all().await }))?;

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

        let expected_regions = distinct_plan.on(&orders).all().unwrap();
        let expected_without: Vec<u64> = orders
            .query(|o| o.tenant_id == 1)
            .without((&lines).on(|o, l| o.id == l.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .all()
            .unwrap();
        let expected_rollup: Vec<(Tier, u64, linqr::Decimal)> = orders
            .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key(), g.count(), g.1.sum()))
            .order_by(|r| r.0)
            .all()
            .unwrap();
        let expected_line_sum: linqr::Decimal = lines
            .query(move |l| l.sku.contains(needle))
            .sum(move |l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
            .unwrap();

        let feed_sum = rt.block_on(async {
            linqr_stream::Feed::new(futures_util::stream::iter(lines.clone()))
                .query(move |l| l.sku.contains(needle))
                .sum(move |l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
                .await
        }).unwrap();
        prop_assert_eq!(feed_sum, expected_line_sum);

        prop_assert_eq!(
            rt.block_on(async { distinct_plan_q.on(sq_orders).all().await }).unwrap(),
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
                    .select(|g| (g.key(), g.count(), g.value(q!(|row| row.1)).sum()))
                    .order_by(q!(|r| r.0))
                    .all()
                    .await
            }).unwrap(),
            expected_rollup.clone()
        );

        check_inputs!([json_db, parquet, redb], headers: LedgerOrder = orders, details: LedgerLine = lines => {
            prop_assert_eq!(distinct_plan.on(headers).all().unwrap(), expected_regions.clone());
            prop_assert_eq!(
                headers
                    .query(q!(|o| o.tenant_id == 1))
                    .without(details.on(|o, l| o.id == l.order_id))
                    .order_by(q!(|o| o.id))
                    .select(q!(|o| o.id))
                    .all()
                    .unwrap(),
                expected_without.clone()
            );
            prop_assert_eq!(
                headers
                    .query(move |o| o.tenant_id == 1 && o.customer.contains(needle))
                    .join(details.on(|o, l| o.id == l.order_id))
                    .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                    .group_by(|row| row.0)
                    .select(|g| (g.key(), g.count(), g.1.sum()))
                    .order_by(|r| r.0)
                    .all()
                    .unwrap(),
                expected_rollup.clone()
            );
        });

        if let Some(fixture) = &pg {
            let pg_orders_owned = fixture.load(0, &orders).unwrap();
            let pg_lines_owned = fixture.load(1, &lines).unwrap();
            let pg_orders = &pg_orders_owned;
            let pg_lines = &pg_lines_owned;
            check_shares(rt.block_on(async { shares_q.on(pg_lines).all().await }))?;
            let (pg_regions, pg_without, pg_rollup) = rt.block_on(async {
                let r1 = distinct_plan_q.on(pg_orders).all().await.unwrap();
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
                    .select(|g| (g.key(), g.count(), g.1.sum()))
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

        if let Some((ord, lin)) = &mongo {
            let ord_owned = ord.load(&orders).unwrap();
            let lin_owned = lin.load(&lines).unwrap();
            let ord_coll = &ord_owned;
            let lin_coll = &lin_owned;
            let m_regions = distinct_plan.on(ord_coll).all().unwrap();
            let m_without = ord_coll
                .query(q!(|o| o.tenant_id == 1))
                .without(lin_coll.on(|o, l| o.id == l.order_id))
                .order_by(q!(|o| o.id))
                .select(q!(|o| o.id))
                .all()
                .unwrap();
            let m_rollup = ord_coll
                .query(q!(|o| o.tenant_id == 1 && o.customer.contains(needle)))
                .join(lin_coll.on(|o, l| o.id == l.order_id))
                .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                .group_by(q!(|row| row.0))
                .select(|g| (g.key(), g.count(), g.value(q!(|row| row.1)).sum()))
                .order_by(q!(|r| r.0))
                .all()
                .unwrap();
            prop_assert_eq!(m_regions, expected_regions);
            prop_assert_eq!(m_without, expected_without);
            prop_assert_eq!(m_rollup, expected_rollup);
        }
    });
}

// ============================================================================
// Suffix matching (`EndsWith`), Unicode case folding (`Lower`/`Upper`),
// `Option` ordering, composite & `left_join`, and `.with` / `.without` across
// both frontends and all live engines.
// ============================================================================

#[test]
fn proptest_rebuild_operators_and_left_join_across_oracles() {
    let (parquet, redb) = input_stores();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mongo = mongo_database().map(|db| (live::Fixture::new(&db), live::Fixture::new(&db)));
    let pg = linqr_live::postgres::discover_uri().map(|uri| {
        linqr_live::postgres::Fixture::connect(&rt, &uri)
            .expect("reachable PostgreSQL must open a test pool")
    });

    let sqlite_db = Sqlite::in_memory().unwrap().blocking();
    let sq_orders_owned = sqlite_db
        .create_table_named::<LedgerOrder>("orders")
        .unwrap();
    let sq_lines_owned = sqlite_db.create_table_named::<LedgerLine>("lines").unwrap();
    let sq_orders = &sq_orders_owned;
    let sq_lines = &sq_lines_owned;

    let json_db = JsonDoc::new();

    let suffix_strat = prop_oneof![
        Just("Corp"),
        Just("*EU"),
        Just("[Lab]"),
        Just("Co"),
        Just(""),
    ];

    proptest!(algebra_config(), |(
        orders in prop::collection::vec(0u8..1, 0..=6).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_order((i + 1) as u64)).collect::<Vec<_>>()
        }),
        lines in prop::collection::vec(0u8..1, 0..=8).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_ledger_line((i + 1) as u64)).collect::<Vec<_>>()
        }),
        suffix in suffix_strat,
        credit_floor in -100i64..=1000,
    )| {
        sqlite_db.replace_rows_named("orders", &orders).unwrap();
        sqlite_db.replace_rows_named("lines", &lines).unwrap();

        let floor_opt = Some(linqr::Decimal::new(credit_floor, 2));

        // 1. `ends_with` + `Option<Decimal>` ordering (`None < Some(..)`) across all available engines & both frontends:
        let plan_c = LedgerOrder::plan()
            .query(move |o| o.customer.ends_with(suffix) && o.credit >= floor_opt)
            .order_by(|o| (o.credit, o.id))
            .select(|o| o.id);
        let plan_q = LedgerOrder::plan()
            .query(q!(|o| o.customer.ends_with(suffix) && o.credit >= floor_opt))
            .order_by(q!(|o| (o.credit, o.id)))
            .select(q!(|o| o.id));

        let mut want_rows: Vec<&LedgerOrder> = orders
            .iter()
            .filter(|o| o.customer.ends_with(suffix) && o.credit >= floor_opt)
            .collect();
        want_rows.sort_by_key(|o| (o.credit, o.id));
        let expected_ids: Vec<u64> = want_rows.into_iter().map(|o| o.id).collect();

        prop_assert_eq!(plan_c.on(&orders).all().unwrap(), expected_ids.clone());
        prop_assert_eq!(plan_q.on(&orders).all().unwrap(), expected_ids.clone());
        prop_assert_eq!(plan_c.on(sq_orders).all().unwrap(), expected_ids.clone());
        prop_assert_eq!(plan_q.on(sq_orders).all().unwrap(), expected_ids.clone());

        // 2. Unicode case-folding (`to_lowercase`, `to_uppercase`, `iends_with`) on Vec, SQLite, JsonDoc, and Postgres:
        let fold_c = LedgerOrder::plan()
            .query(move |o| o.customer.iends_with(suffix))
            .order_by(|o| o.id)
            .select(|o| (o.id, o.customer.to_lowercase(), o.region.to_uppercase()));
        let fold_q = LedgerOrder::plan()
            .query(q!(|o| o.customer.iends_with(suffix)))
            .order_by(q!(|o| o.id))
            .select(q!(|o| (o.id, o.customer.to_lowercase(), o.region.to_uppercase())));
        let expected_folded = fold_c.on(&orders).all().unwrap();
        prop_assert_eq!(fold_q.on(&orders).all().unwrap(), expected_folded.clone());
        prop_assert_eq!(fold_c.on(sq_orders).all().unwrap(), expected_folded.clone());

        // 3. Composite-key `left_join` with multi-row `q!(|o, l| ..)` and unadorned `|o, l|` across all available engines:
        let expected_left: Vec<(u64, Option<u64>)> = orders
            .left_join(lines.on(|o, l| o.id == l.order_id && o.tenant_id == l.id))
            .select(|o, l| (o.id, l.id))
            .order_by(|r| (r.0, r.1))
            .all()
            .unwrap();
        let vec_left_q: Vec<(u64, Option<u64>)> = orders
            .left_join(lines.on(q!(|o, l| o.id == l.order_id && o.tenant_id == l.id)))
            .select(q!(|o, l| (o.id, l.id)))
            .order_by(q!(|r| (r.0, r.1)))
            .all()
            .unwrap();
        prop_assert_eq!(&vec_left_q, &expected_left);
        prop_assert_eq!(
            sq_orders
                .left_join(sq_lines.on(|o, l| o.id == l.order_id && o.tenant_id == l.id))
                .select(|o, l| (o.id, l.id))
                .order_by(|r| (r.0, r.1))
                .all()
                .unwrap(),
            expected_left.clone()
        );

        // 4. Metamorphic stateless pagination law across chained sorts, intervening filter, and `id.desc()`:
        //    `concatenate(all page pages) == execute(complete ordered query)` across all available engines.
        let seek_plan = LedgerOrder::plan()
            .order_by(|o| o.id.desc())
            .query(move |o| o.credit >= floor_opt || o.credit.is_none())
            .order_by(|o| o.credit)
            .select(|o| (o.id, o.credit));
        let expected_seek = seek_plan.on(&orders).all().unwrap();
        let page_size = 2usize;

        let mut vec_pages = Vec::new();
        let mut cur = None;
        loop {
            let page = seek_plan.on(&orders).page(page_size).after(cur.as_ref()).run().unwrap();
            vec_pages.extend(page.items);
            if !page.has_more {
                break;
            }
            cur = page.next;
        }
        prop_assert_eq!(&vec_pages, &expected_seek);

        let mut sq_pages = Vec::new();
        let mut cur = None;
        loop {
            let page = seek_plan.on(sq_orders).page(page_size).after(cur.as_ref()).run().unwrap();
            sq_pages.extend(page.items);
            if !page.has_more {
                break;
            }
            cur = page.next;
        }
        prop_assert_eq!(&sq_pages, &expected_seek);


        check_inputs!([json_db, parquet, redb], headers: LedgerOrder = orders, details: LedgerLine = lines => {
            prop_assert_eq!(plan_c.on(headers).all().unwrap(), expected_ids.clone());
            prop_assert_eq!(plan_q.on(headers).all().unwrap(), expected_ids.clone());
            prop_assert_eq!(fold_q.on(headers).all().unwrap(), expected_folded.clone());
            prop_assert_eq!(
                headers
                    .left_join(details.on(q!(|o, l| o.id == l.order_id && o.tenant_id == l.id)))
                    .select(q!(|o, l| (o.id, l.id)))
                    .order_by(q!(|r| (r.0, r.1)))
                    .all()
                    .unwrap(),
                expected_left.clone()
            );
            let mut pages = Vec::new();
            let mut cur = None;
            loop {
                let page = seek_plan.on(headers).page(page_size).after(cur.as_ref()).run().unwrap();
                pages.extend(page.items);
                if !page.has_more {
                    break;
                }
                cur = page.next;
            }
            prop_assert_eq!(&pages, &expected_seek);
        });

        if let Some(fixture) = &pg {
            let pg_orders_owned = fixture.load(0, &orders).unwrap();
            let pg_lines_owned = fixture.load(1, &lines).unwrap();
            let pg_orders = &pg_orders_owned;
            let pg_lines = &pg_lines_owned;
            let (pg_ids, pg_folded, pg_left, pg_pages) = rt.block_on(async {
                let r1 = plan_q.on(pg_orders).all().await.unwrap();
                let r2 = fold_c.on(pg_orders).all().await.unwrap();
                let r3 = pg_orders
                    .left_join(pg_lines.on(q!(|o, l| o.id == l.order_id && o.tenant_id == l.id)))
                    .select(|o, l| (o.id, l.id))
                    .order_by(|r| (r.0, r.1))
                    .all()
                    .await
                    .unwrap();
                let mut pages = Vec::new();
                let mut cur = None;
                loop {
                    let page = seek_plan.on(pg_orders)
                        .page(page_size).after(cur.as_ref())
                        .await
                        .unwrap();
                    pages.extend(page.items);
                    if !page.has_more {
                        break;
                    }
                    cur = page.next;
                }
                (r1, r2, r3, pages)
            });
            prop_assert_eq!(pg_ids, expected_ids.clone());
            prop_assert_eq!(pg_folded, expected_folded);
            prop_assert_eq!(pg_left, expected_left.clone());
            prop_assert_eq!(&pg_pages, &expected_seek);
        }

        if let Some((ord, lin)) = &mongo {
            let ord_owned = ord.load(&orders).unwrap();
            let lin_owned = lin.load(&lines).unwrap();
            let ord_coll = &ord_owned;
            let lin_coll = &lin_owned;
            prop_assert_eq!(plan_c.on(ord_coll).all().unwrap(), expected_ids.clone());
            prop_assert_eq!(plan_q.on(ord_coll).all().unwrap(), expected_ids);
            prop_assert_eq!(
                ord_coll
                    .left_join(lin_coll.on(|o, l| o.id == l.order_id && o.tenant_id == l.id))
                    .select(|o, l| (o.id, l.id))
                    .order_by(|r| (r.0, r.1))
                    .all()
                    .unwrap(),
                expected_left
            );
            let mut mongo_pages = Vec::new();
            let mut cur = None;
            loop {
                let page = seek_plan.on(ord_coll)
                    .page(page_size).after(cur.as_ref()).run()
                    .unwrap();
                mongo_pages.extend(page.items);
                if !page.has_more {
                    break;
                }
                cur = page.next;
            }
            prop_assert_eq!(&mongo_pages, &expected_seek);
        }
    });
}

fn wildcard_oracle<T: Eq>(
    value: &[T],
    pattern: &[T],
    star: T,
    single: impl Fn(&T, &T) -> bool,
) -> bool {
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
    use linqr_fs::prelude::{EntryKind, ExplicitPathMatches, FileEntry, PathMatches};
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    proptest!(algebra_config(), |(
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
        let saved = linqr_fs::fs.files(".").query(|f| f.matches(&pattern)).plan();
        let explicit = FileEntry::plan().query(q!(|f| f.path.matches(&pattern)));
        prop_assert_eq!(saved.on(&data).exists().unwrap(), expected);
        prop_assert_eq!(explicit.on(&data).exists().unwrap(), expected);
        prop_assert_eq!(data.query(|f| f.path.matches(&pattern)).exists().unwrap(), expected);
        let (tpl, params) = lower_to_physical(None, &saved, Fetch::All).unwrap();
        prop_assert_eq!(eval_fused_rows(&tpl, &params, &data).unwrap().len(), usize::from(expected));
        let feed = linqr_stream::Feed::new(futures_util::stream::iter(data));
        prop_assert_eq!(rt.block_on(async { saved.on(feed).exists().await }).unwrap(), expected);
    });
}

// ============================================================================
// Fixed-dimension `Vector<N>`, exact distances (`l2_distance`,
// `cosine_distance`, `inner_product`), `linqr-parquet` (multi-row-group
// projection & statistics pruning), and `linqr-redb` (B-tree key pushdown)
// across all five in-process engines and both frontends.
// ============================================================================

#[derive(Queryable, Debug, Clone, PartialEq)]
struct VecDoc {
    #[linqr(key)]
    id: u64,
    tenant_id: u64,
    score: i64,
    embedding: linqr::Vector<3>,
    backup: Option<linqr::Vector<3>>,
}

fn arb_vec3() -> impl Strategy<Value = linqr::Vector<3>> {
    prop::array::uniform3(-8i16..=8i16).prop_map(|[a, b, c]| {
        linqr::Vector::new([a as f32 * 0.25, b as f32 * 0.25, c as f32 * 0.25])
    })
}

fn arb_vec_doc(id: u64) -> impl Strategy<Value = VecDoc> {
    (
        1u64..=2,
        -20i64..=20,
        arb_vec3(),
        prop::option::of(arb_vec3()),
    )
        .prop_map(move |(tenant_id, score, embedding, backup)| VecDoc {
            id,
            tenant_id,
            score,
            embedding,
            backup,
        })
}

#[test]
fn proptest_vector_parquet_and_redb_oracles_agree_with_memory() {
    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq_docs_owned = sqlite.create_table_named::<VecDoc>("vec_docs").unwrap();
    let sq_docs = &sq_docs_owned;

    let jsondoc = JsonDoc::new();
    let jd_docs_owned = jsondoc.collection_named::<VecDoc>("vec_docs");
    let jd_docs = &jd_docs_owned;

    let qdrant = LiveVectors::discover();
    let parquet = linqr_parquet::Parquet::with_row_group_size(2);
    let pq_docs_owned = parquet.dataset_named::<VecDoc>("vec_docs");
    let pq_docs = &pq_docs_owned;

    let redb = linqr_redb::Redb::in_memory().unwrap();
    let rb_docs_owned = redb.table_named::<VecDoc>("vec_docs");
    let rb_docs = &rb_docs_owned;

    proptest!(algebra_config(), |(
        docs in prop::collection::vec(0u8..1, 0..=8).prop_flat_map(|slots| {
            (0..slots.len()).map(|i| arb_vec_doc((i + 1) as u64)).collect::<Vec<_>>()
        }),
        probe in arb_vec3(),
        lo_id in 1u64..=5,
        span in 0u64..=6,
        dist_limit in 0i16..=30,
        top_k in 1usize..=4,
    )| {
        let hi_id = lo_id + span;
        let limit = dist_limit as f64 * 0.25;

        sqlite.replace_rows_named("vec_docs", &docs).unwrap();
        jsondoc.replace_named("vec_docs", &docs).unwrap();
        parquet.replace_named("vec_docs", &docs).unwrap();
        redb.replace_named("vec_docs", &docs).unwrap();
        let live = qdrant.as_ref().map(|fixture| fixture.load(&docs));

        // 1. Exact Top-K L2 search with pre-filter exercising Parquet row-group pruning
        //    and Redb B-tree key-range pushdown across both frontends.
        let l2_c = VecDoc::plan()
            .query(move |d| d.tenant_id == 1 && d.id >= lo_id && d.id <= hi_id)
            .query(move |d| d.embedding.l2_distance(probe) <= limit)
            .order_by(move |d| (d.embedding.l2_distance(probe), d.id))
            .take(top_k)
            .select(move |d| (d.id, d.embedding.l2_distance(probe), d.embedding.inner_product(probe)));
        let l2_q = VecDoc::plan()
            .query(q!(|d| d.tenant_id == 1 && d.id >= lo_id && d.id <= hi_id))
            .query(q!(|d| d.embedding.l2_distance(probe) <= limit))
            .order_by(q!(|d| (d.embedding.l2_distance(probe), d.id)))
            .take(top_k)
            .select(q!(|d| (d.id, d.embedding.l2_distance(probe), d.embedding.inner_product(probe))));

        let expected_l2 = l2_c.on(&docs).all().unwrap();
        if let (Some(fixture), Some(input)) = (&qdrant, &live) {
            prop_assert_eq!(&l2_c.on(input).all().unwrap(), &expected_l2);
            prop_assert_eq!(&l2_q.on(input).all().unwrap(), &expected_l2);
            // A secondary key forces an exact scroll. Compare distances so
            // the native search may return tied neighbours in either order.
            fixture.0.reset_scan_stats();
            let nearest = VecDoc::plan()
                .query(|d| d.tenant_id == 1)
                .order_by(move |d| d.embedding.l2_distance(probe))
                .take(top_k)
                .select(move |d| d.embedding.l2_distance(probe));
            prop_assert_eq!(nearest.on(input).all().unwrap(), nearest.on(&docs).all().unwrap());
            prop_assert_eq!(fixture.0.scan_stats().vector_searches, 1);
        }
        prop_assert_eq!(l2_q.on(&docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_c.on(sq_docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_q.on(sq_docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_c.on(jd_docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_c.on(pq_docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_q.on(pq_docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_c.on(rb_docs).all().unwrap(), expected_l2.clone());
        prop_assert_eq!(l2_q.on(rb_docs).all().unwrap(), expected_l2);

        // 2. Cosine distance (including zero-norm `EvalError::NonFiniteFloat` parity) across the available oracles.
        let cos_plan = VecDoc::plan()
            .query(move |d| d.id >= lo_id && d.id <= hi_id)
            .order_by(|d| d.id)
            .select(move |d| (d.id, d.embedding.cosine_distance(probe)));

        let mem_cos = cos_plan.on(&docs).all();
        let sq_cos = cos_plan.on(sq_docs).all();
        let jd_cos = cos_plan.on(jd_docs).all();
        let pq_cos = cos_plan.on(pq_docs).all();
        let rb_cos = cos_plan.on(rb_docs).all();

        if let Some(input) = &live {
            match (&mem_cos, cos_plan.on(input).all()) {
                (Ok(want), Ok(got)) => prop_assert_eq!(&got, want),
                (Err(want), Err(StorageError::Eval(got))) => prop_assert_eq!(&got, want),
                other => prop_assert!(false, "Qdrant cosine mismatch: {other:?}"),
            }
        }
        match mem_cos {
            Ok(want) => {
                prop_assert_eq!(sq_cos.unwrap(), want.clone());
                prop_assert_eq!(jd_cos.unwrap(), want.clone());
                prop_assert_eq!(pq_cos.unwrap(), want.clone());
                prop_assert_eq!(rb_cos.unwrap(), want);
            }
            Err(want_err) => {
                prop_assert!(matches!(sq_cos, Err(linqr_store::StorageError::Eval(e)) if e == want_err));
                prop_assert!(matches!(jd_cos, Err(linqr_store::StorageError::Eval(e)) if e == want_err));
                prop_assert!(matches!(pq_cos, Err(linqr_store::StorageError::Eval(e)) if e == want_err));
                prop_assert!(matches!(rb_cos, Err(linqr_store::StorageError::Eval(e)) if e == want_err));
            }
        }

        // 3. Optional `Vector<3>` two-valued equality and nullable distance across the available oracles.
        let opt_plan = VecDoc::plan()
            .query(move |d| d.backup == Some(probe) || d.backup.l2_distance(probe) <= Some(limit))
            .order_by(|d| d.id)
            .select(|d| (d.id, d.backup));
        let expected_opt = opt_plan.on(&docs).all().unwrap();
        if let Some(input) = &live {
            prop_assert_eq!(&opt_plan.on(input).all().unwrap(), &expected_opt);
        }
        prop_assert_eq!(opt_plan.on(sq_docs).all().unwrap(), expected_opt.clone());
        prop_assert_eq!(opt_plan.on(jd_docs).all().unwrap(), expected_opt.clone());
        prop_assert_eq!(opt_plan.on(pq_docs).all().unwrap(), expected_opt.clone());
        prop_assert_eq!(opt_plan.on(rb_docs).all().unwrap(), expected_opt);
    });
}

#[path = "algebra/composed.rs"]
mod composed;

#[test]
fn proptest_group_window_and_correlated_semi_join_oracles_agree() {
    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct Parent {
        #[linqr(key)]
        id: u64,
        group: Option<i64>,
        score: i64,
        limit: i64,
    }
    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct Child {
        #[linqr(key)]
        id: u64,
        parent_id: u64,
        value: i64,
    }

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq_p_owned = sqlite.create_table_named::<Parent>("gw_parents").unwrap();
    let sq_c_owned = sqlite.create_table_named::<Child>("gw_children").unwrap();
    let (sq_p, sq_c) = (&sq_p_owned, &sq_c_owned);

    let jsondoc = JsonDoc::new();
    let jd_p_owned = jsondoc.collection_named::<Parent>("gw_parents");
    let jd_c_owned = jsondoc.collection_named::<Child>("gw_children");
    let (jd_p, jd_c) = (&jd_p_owned, &jd_c_owned);

    let parquet = linqr_parquet::Parquet::with_row_group_size(3);
    let pq_p_owned = parquet.dataset_named::<Parent>("gw_parents");
    let pq_c_owned = parquet.dataset_named::<Child>("gw_children");
    let (pq_p, pq_c) = (&pq_p_owned, &pq_c_owned);

    let redb = linqr_redb::Redb::in_memory().unwrap();
    let rb_p_owned = redb.table_named::<Parent>("gw_parents");
    let rb_c_owned = redb.table_named::<Child>("gw_children");
    let (rb_p, rb_c) = (&rb_p_owned, &rb_c_owned);

    proptest!(algebra_config(), |(
        parents in prop::collection::vec((prop::option::of(0i64..=3), -20i64..=20, -10i64..=30), 0..=10)
            .prop_map(|v| v.into_iter().enumerate().map(|(i, (group, score, limit))| Parent {
                id: (i + 1) as u64, group, score, limit,
            }).collect::<Vec<_>>()),
        children in prop::collection::vec((1u64..=10, -15i64..=35), 0..=14)
            .prop_map(|v| v.into_iter().enumerate().map(|(i, (parent_id, value))| Child {
                id: (i + 1) as u64, parent_id, value,
            }).collect::<Vec<_>>()),
        skip in 0usize..=3,
        take in prop::option::of(0usize..=3),
        top_n in 0usize..=3,
        at_most_n in 0usize..=3,
        sum_bound in -10i64..=30,
        margin in -5i64..=10,
    )| {
        sqlite.replace_rows_named("gw_parents", &parents).unwrap();
        sqlite.replace_rows_named("gw_children", &children).unwrap();
        jsondoc.replace_named("gw_parents", &parents).unwrap();
        jsondoc.replace_named("gw_children", &children).unwrap();
        parquet.replace_named("gw_parents", &parents).unwrap();
        parquet.replace_named("gw_children", &children).unwrap();
        redb.replace_named("gw_parents", &parents).unwrap();
        redb.replace_named("gw_children", &children).unwrap();

        // 1. Per-group top-N and skip/take window across all 6 oracles + both frontends.
        let top_c = Parent::plan()
            .group_by(|p| p.group)
            .top(top_n, |p| (p.score, p.id))
            .order_by(|p| p.id);
        let top_q = Parent::plan()
            .group_by(q!(|p| p.group))
            .top(top_n, q!(|p| (p.score, p.id)))
            .order_by(q!(|p| p.id));

        let expected_top = eval_unfused_rows(None, &top_c, &parents).unwrap();
        let (tpl_top, params_top) = lower_to_physical(None, &top_c, Fetch::All).unwrap();
        prop_assert_eq!(eval_fused_rows(&tpl_top, &params_top, &parents).unwrap(), expected_top.clone());
        prop_assert_eq!(
            top_q.on(&parents).all().unwrap().into_iter().cloned().collect::<Vec<_>>(),
            expected_top.clone()
        );
        prop_assert_eq!(top_c.on(sq_p).all().unwrap(), expected_top.clone());
        prop_assert_eq!(top_c.on(jd_p).all().unwrap(), expected_top.clone());
        prop_assert_eq!(top_c.on(pq_p).all().unwrap(), expected_top.clone());
        prop_assert_eq!(top_c.on(rb_p).all().unwrap(), expected_top);

        let win_plan = match take {
            Some(t) => Parent::plan()
                .group_by(|p| p.group)
                .order_by(|p| (p.score.desc(), p.id))
                .skip(skip)
                .take(t)
                .order_by(|p| p.id),
            None => Parent::plan()
                .group_by(|p| p.group)
                .order_by(|p| (p.score.desc(), p.id))
                .skip(skip)
                .into_plan()
                .order_by(|p| p.id),
        };
        let expected_win = eval_unfused_rows(None, &win_plan, &parents).unwrap();
        let (tpl_win, params_win) = lower_to_physical(None, &win_plan, Fetch::All).unwrap();
        prop_assert_eq!(eval_fused_rows(&tpl_win, &params_win, &parents).unwrap(), expected_win.clone());
        prop_assert_eq!(win_plan.on(sq_p).all().unwrap(), expected_win.clone());
        prop_assert_eq!(win_plan.on(jd_p).all().unwrap(), expected_win.clone());
        prop_assert_eq!(win_plan.on(pq_p).all().unwrap(), expected_win.clone());
        prop_assert_eq!(win_plan.on(rb_p).all().unwrap(), expected_win);

        // 2. Correlated semi-join (`on` residual + `every_with` + `at_most` + `RelatedSum::at_most`) across Memory, SQLite, JsonDoc, Parquet, Redb.
        let rel = linqr::Rel::<Parent, Child>::new(|p, c| p.id == c.parent_id);
        let corr = linqr::Rel::<Parent, Child>::new(move |p, c| {
            p.id == c.parent_id && c.value + margin > p.limit
        });

        let expected_corr: Vec<u64> = (&parents).with(corr.on(&children)).order_by(|p| p.id).select(|p| p.id).all().unwrap();
        prop_assert_eq!(sq_p.with(corr.on(sq_c)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_corr.clone());
        prop_assert_eq!(jd_p.with(corr.on(jd_c)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_corr.clone());
        prop_assert_eq!(pq_p.with(corr.on(pq_c)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_corr.clone());
        prop_assert_eq!(rb_p.with(corr.on(rb_c)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_corr);

        let expected_every: Vec<u64> = (&parents)
            .with(rel.on(&children).every_with(move |p, c| c.value <= p.limit + margin))
            .order_by(|p| p.id).select(|p| p.id).all().unwrap();
        prop_assert_eq!(sq_p.with(rel.on(sq_c).every_with(move |p, c| c.value <= p.limit + margin)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_every.clone());
        prop_assert_eq!(jd_p.with(rel.on(jd_c).every_with(move |p, c| c.value <= p.limit + margin)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_every.clone());
        prop_assert_eq!(pq_p.with(rel.on(pq_c).every_with(move |p, c| c.value <= p.limit + margin)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_every.clone());
        prop_assert_eq!(rb_p.with(rel.on(rb_c).every_with(move |p, c| c.value <= p.limit + margin)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_every);

        let expected_at_most: Vec<u64> = (&parents)
            .with(rel.on(&children).at_most(at_most_n))
            .order_by(|p| p.id).select(|p| p.id).all().unwrap();
        prop_assert_eq!(sq_p.with(rel.on(sq_c).at_most(at_most_n)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_at_most.clone());
        prop_assert_eq!(jd_p.with(rel.on(jd_c).at_most(at_most_n)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_at_most.clone());
        prop_assert_eq!(pq_p.with(rel.on(pq_c).at_most(at_most_n)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_at_most.clone());
        prop_assert_eq!(rb_p.with(rel.on(rb_c).at_most(at_most_n)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_at_most);

        let expected_sum: Vec<u64> = (&parents)
            .with(rel.on(&children).sum(|c| c.value).at_most(sum_bound))
            .order_by(|p| p.id).select(|p| p.id).all().unwrap();
        prop_assert_eq!(sq_p.with(rel.on(sq_c).sum(|c| c.value).at_most(sum_bound)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_sum.clone());
        prop_assert_eq!(jd_p.with(rel.on(jd_c).sum(|c| c.value).at_most(sum_bound)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_sum.clone());
        prop_assert_eq!(pq_p.with(rel.on(pq_c).sum(|c| c.value).at_most(sum_bound)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_sum.clone());
        prop_assert_eq!(rb_p.with(rel.on(rb_c).sum(|c| c.value).at_most(sum_bound)).order_by(|p| p.id).select(|p| p.id).all().unwrap(), expected_sum);
    });
}

#[test]
fn proptest_array_column_oracles_agree_across_engines_and_frontends() {
    use linqr_conformance::fixture::TaggedRecord;

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq_owned = sqlite
        .create_table_named::<TaggedRecord>("arr_records")
        .unwrap();
    let sq = &sq_owned;

    let jsondoc = JsonDoc::new();
    let jd_owned = jsondoc.collection_named::<TaggedRecord>("arr_records");
    let jd = &jd_owned;

    let parquet = linqr_parquet::Parquet::with_row_group_size(3);
    let pq_owned = parquet.dataset_named::<TaggedRecord>("arr_records");
    let pq = &pq_owned;

    let redb = linqr_redb::Redb::in_memory().unwrap();
    let rb_owned = redb.table_named::<TaggedRecord>("arr_records");
    let rb = &rb_owned;

    let tag_strat = prop_oneof![
        Just("rust".to_owned()),
        Just("sql".to_owned()),
        Just("urg".to_owned()),
        Just("urgent".to_owned()),
        Just("docs".to_owned()),
    ];
    let tier_strat = prop_oneof![Just(Tier::Clearance), Just(Tier::Standard), Just(Tier::Vip)];
    let row_strat = (
        tag_strat.clone(),
        -10i64..=10,
        prop::collection::vec(tag_strat.clone(), 0..=4),
        prop::collection::vec(-15i64..=15, 0..=4),
        prop::collection::vec(tier_strat.clone(), 0..=3),
        prop::option::of(prop::collection::vec(tag_strat.clone(), 0..=3)),
    );

    proptest!(algebra_config(), |(
        raw_rows in prop::collection::vec(row_strat, 0..=8),
        needle in tag_strat,
        needle_tier in tier_strat,
        min_len in 0usize..=4,
    )| {
        let rows: Vec<TaggedRecord> = raw_rows
            .into_iter()
            .enumerate()
            .map(|(i, (primary, threshold, tags, scores, tiers, extra))| TaggedRecord {
                id: (i + 1) as u64,
                primary,
                threshold,
                tags,
                scores,
                tiers,
                extra,
            })
            .collect();

        sqlite.replace_rows_named("arr_records", &rows).unwrap();
        jsondoc.replace_named("arr_records", &rows).unwrap();
        parquet.replace_named("arr_records", &rows).unwrap();
        redb.replace_named("arr_records", &rows).unwrap();

        // 1. `.contains(literal)` + `.contains(column)` + `.len()` + `.is_empty()` across both frontends
        let n1 = needle.clone();
        let p1_c = TaggedRecord::plan()
            .query(move |r| {
                r.tags.contains(n1.clone())
                    || r.tags.contains(r.primary)
                    || (r.tags.is_empty() && r.scores.len() >= min_len)
            })
            .order_by(|r| r.id);
        let n2 = needle.clone();
        let p1_q = TaggedRecord::plan()
            .query(q!(|r| {
                r.tags.contains(n2)
                    || r.tags.contains(r.primary)
                    || (r.tags.is_empty() && r.scores.len() >= min_len)
            }))
            .order_by(|r| r.id);

        let expected1: Vec<TaggedRecord> = eval_unfused_rows(None, &p1_c, &rows).unwrap();
        prop_assert_eq!(eval_unfused_rows(None, &p1_q, &rows).unwrap(), expected1.clone());
        prop_assert_eq!(p1_c.on(sq).all().unwrap(), expected1.clone());
        prop_assert_eq!(p1_q.on(sq).all().unwrap(), expected1.clone());
        prop_assert_eq!(p1_c.on(jd).all().unwrap(), expected1.clone());
        prop_assert_eq!(p1_c.on(pq).all().unwrap(), expected1.clone());
        prop_assert_eq!(p1_c.on(rb).all().unwrap(), expected1);

        // 2. `.any(...)` + `.all(...)` + enum array + `Option<Vec<T>>` across both frontends
        let p2_c = TaggedRecord::plan()
            .query(move |r| {
                (r.tags.any(|t| t.starts_with("urg")) && r.scores.all(|s| s > r.threshold))
                    || r.tiers.contains(needle_tier)
                    || r.extra.is_some_and(|xs| xs.any(|e| e == r.primary))
            })
            .order_by(|r| r.id)
            .select(|r| (r.id, r.tags, r.scores.len(), r.extra));
        let p2_q = TaggedRecord::plan()
            .query(q!(|r| {
                (r.tags.any(|t| t.starts_with("urg")) && r.scores.all(|s| s > r.threshold))
                    || r.tiers.contains(needle_tier)
                    || r.extra.is_some_and(|xs| xs.any(|e| e == r.primary))
            }))
            .order_by(|r| r.id)
            .select(|r| (r.id, r.tags, r.scores.len(), r.extra));

        let expected2 = p2_c.on(&rows).all().unwrap();
        prop_assert_eq!(p2_q.on(&rows).all().unwrap(), expected2.clone());
        prop_assert_eq!(p2_c.on(sq).all().unwrap(), expected2.clone());
        prop_assert_eq!(p2_q.on(sq).all().unwrap(), expected2.clone());
        prop_assert_eq!(p2_c.on(jd).all().unwrap(), expected2.clone());
        prop_assert_eq!(p2_c.on(pq).all().unwrap(), expected2.clone());
        prop_assert_eq!(p2_c.on(rb).all().unwrap(), expected2);
    });
}

#[test]
fn proptest_non_equi_outer_join_oracles_agree() {
    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct LeftRow {
        id: u64,
        group_id: i64,
        limit: i64,
    }
    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct RightRow {
        id: u64,
        group_id: i64,
        score: i64,
    }

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq_l_owned = sqlite.create_table_named::<LeftRow>("theta_left").unwrap();
    let sq_r_owned = sqlite
        .create_table_named::<RightRow>("theta_right")
        .unwrap();
    let (sq_l, sq_r) = (&sq_l_owned, &sq_r_owned);

    let jsondoc = JsonDoc::new();
    let jd_l_owned = jsondoc.collection_named::<LeftRow>("theta_left");
    let jd_r_owned = jsondoc.collection_named::<RightRow>("theta_right");
    let (jd_l, jd_r) = (&jd_l_owned, &jd_r_owned);

    let parquet = linqr_parquet::Parquet::with_row_group_size(3);
    let pq_l_owned = parquet.dataset_named::<LeftRow>("theta_left");
    let pq_r_owned = parquet.dataset_named::<RightRow>("theta_right");
    let (pq_l, pq_r) = (&pq_l_owned, &pq_r_owned);

    let redb = linqr_redb::Redb::in_memory().unwrap();
    let rb_l_owned = redb.table_named::<LeftRow>("theta_left");
    let rb_r_owned = redb.table_named::<RightRow>("theta_right");
    let (rb_l, rb_r) = (&rb_l_owned, &rb_r_owned);

    proptest!(algebra_config(), |(
        raw_l in prop::collection::vec((0i64..=3, -5i64..=5), 0..=6),
        raw_r in prop::collection::vec((0i64..=3, -5i64..=5), 0..=6),
        bonus in -2i64..=2,
    )| {
        let left: Vec<LeftRow> = raw_l
            .into_iter()
            .enumerate()
            .map(|(i, (group_id, limit))| LeftRow {
                id: (i + 1) as u64,
                group_id,
                limit,
            })
            .collect();
        let right: Vec<RightRow> = raw_r
            .into_iter()
            .enumerate()
            .map(|(i, (group_id, score))| RightRow {
                id: (i + 1) as u64,
                group_id,
                score,
            })
            .collect();

        sqlite.replace_rows_named("theta_left", &left).unwrap();
        sqlite.replace_rows_named("theta_right", &right).unwrap();
        jsondoc.replace_named("theta_left", &left).unwrap();
        jsondoc.replace_named("theta_right", &right).unwrap();
        parquet.replace_named("theta_left", &left).unwrap();
        parquet.replace_named("theta_right", &right).unwrap();
        redb.replace_named("theta_left", &left).unwrap();
        redb.replace_named("theta_right", &right).unwrap();

        // 1. Mixed equijoin + inequality residual on `left_join` (both frontends)
        let mixed_rel = linqr::Rel::<LeftRow, RightRow>::new(move |l, r| {
            l.group_id == r.group_id && r.score + bonus >= l.limit
        });
        let mixed_rel_q = linqr::Rel::<LeftRow, RightRow>::new(q!(|l, r| {
            l.group_id == r.group_id && r.score + bonus >= l.limit
        }));
        let expected_mixed: Vec<(u64, Option<u64>, Option<i64>)> = (&left)
            .left_join(mixed_rel.on(&right))
            .select(|l, r| (l.id, r.id, r.score))
            .order_by(|x| (x.0, x.1))
            .all()
            .unwrap();
        let expected_mixed_q: Vec<(u64, Option<u64>, Option<i64>)> = (&left)
            .left_join(mixed_rel_q.on(&right))
            .select(q!(|l, r| (l.id, r.id, r.score)))
            .order_by(|x| (x.0, x.1))
            .all()
            .unwrap();
        prop_assert_eq!(&expected_mixed_q, &expected_mixed);
        prop_assert_eq!(
            sq_l.left_join(mixed_rel.on(sq_r))
                .select(|l, r| (l.id, r.id, r.score))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_mixed.clone()
        );
        prop_assert_eq!(
            jd_l.left_join(mixed_rel_q.on(jd_r))
                .select(q!(|l, r| (l.id, r.id, r.score)))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_mixed.clone()
        );
        prop_assert_eq!(
            pq_l.left_join(mixed_rel.on(pq_r))
                .select(|l, r| (l.id, r.id, r.score))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_mixed.clone()
        );
        prop_assert_eq!(
            rb_l.left_join(mixed_rel.on(rb_r))
                .select(|l, r| (l.id, r.id, r.score))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_mixed
        );

        // 2. Pure non-equijoin theta `left_join` (no equijoin keys at all)
        let expected_theta: Vec<(u64, Option<u64>)> = (&left)
            .left_join(right.on(|l, r| r.score > l.limit && r.group_id != l.group_id))
            .select(|l, r| (l.id, r.id))
            .order_by(|x| (x.0, x.1))
            .all()
            .unwrap();
        prop_assert_eq!(
            sq_l.left_join(sq_r.on(|l, r| r.score > l.limit && r.group_id != l.group_id))
                .select(|l, r| (l.id, r.id))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_theta.clone()
        );
        prop_assert_eq!(
            jd_l.left_join(jd_r.on(|l, r| r.score > l.limit && r.group_id != l.group_id))
                .select(|l, r| (l.id, r.id))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_theta.clone()
        );
        prop_assert_eq!(
            pq_l.left_join(pq_r.on(|l, r| r.score > l.limit && r.group_id != l.group_id))
                .select(|l, r| (l.id, r.id))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_theta.clone()
        );
        prop_assert_eq!(
            rb_l.left_join(rb_r.on(|l, r| r.score > l.limit && r.group_id != l.group_id))
                .select(|l, r| (l.id, r.id))
                .order_by(|x| (x.0, x.1))
                .all()
                .unwrap(),
            expected_theta
        );
    });
}

#[test]
fn proptest_duration_oracles_agree() {
    use linqr::Duration;
    use linqr_conformance::fixture::SlaEvent;

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq_owned = sqlite.create_table_named::<SlaEvent>("sla_events").unwrap();
    let sq = &sq_owned;

    let jsondoc = JsonDoc::new();
    let jd_owned = jsondoc.collection_named::<SlaEvent>("sla_events");
    let jd = &jd_owned;

    let parquet = linqr_parquet::Parquet::with_row_group_size(3);
    let pq_owned = parquet.dataset_named::<SlaEvent>("sla_events");
    let pq = &pq_owned;

    let redb = linqr_redb::Redb::in_memory().unwrap();
    let rb_owned = redb.table_named::<SlaEvent>("sla_events");
    let rb = &rb_owned;

    let base_ts = 1_700_000_000_000_000i64;
    let row_strat = (
        0i64..=5_000,
        -2_000i64..=5_000,
        prop_oneof![Just(60_000_000i64), Just(120_000_000), Just(180_000_000)],
        -5_000_000i64..=5_000_000,
        prop::option::of(-5_000_000i64..=5_000_000),
    );

    proptest!(algebra_config(), |(
        raw_rows in prop::collection::vec(row_strat, 0..=8),
        grace_secs in -60i64..=60,
    )| {
        let rows: Vec<SlaEvent> = raw_rows
            .into_iter()
            .enumerate()
            .map(|(i, (open_ms, delta_ms, sla_us, adj_us, slack_us))| {
                let opened_at = Timestamp::from_micros(base_ts + open_ms * 1_000);
                let resolved_at = Timestamp::from_micros(base_ts + (open_ms + delta_ms) * 1_000);
                SlaEvent {
                    id: (i + 1) as u64,
                    opened_at,
                    resolved_at,
                    sla: Duration::from_micros(sla_us),
                    adjustment: Duration::from_micros(adj_us),
                    slack: slack_us.map(Duration::from_micros),
                    milestones: vec![Duration::from_micros(adj_us)],
                }
            })
            .collect();

        sqlite.replace_rows_named("sla_events", &rows).unwrap();
        jsondoc.replace_named("sla_events", &rows).unwrap();
        parquet.replace_named("sla_events", &rows).unwrap();
        redb.replace_named("sla_events", &rows).unwrap();

        let grace = Duration::from_secs(grace_secs).unwrap();
        let p_c = SlaEvent::plan()
            .query(move |e| {
                (e.resolved_at - e.opened_at > e.sla + grace)
                    || (-e.adjustment > Duration::ZERO && e.opened_at + e.sla >= e.resolved_at)
            })
            .order_by(|e| (e.adjustment, e.id))
            .select(move |e| {
                (
                    e.id,
                    e.resolved_at - e.opened_at,
                    e.sla + e.adjustment,
                    e.opened_at + grace,
                )
            });
        let p_q = SlaEvent::plan()
            .query(q!(|e| {
                (e.resolved_at - e.opened_at > e.sla + grace)
                    || (-e.adjustment > Duration::ZERO && e.opened_at + e.sla >= e.resolved_at)
            }))
            .order_by(q!(|e| (e.adjustment, e.id)))
            .select(q!(|e| (
                e.id,
                e.resolved_at - e.opened_at,
                e.sla + e.adjustment,
                e.opened_at + grace,
            )));

        let expected = p_c.on(&rows).all().unwrap();
        prop_assert_eq!(p_q.on(&rows).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(sq).all().unwrap(), expected.clone());
        prop_assert_eq!(p_q.on(sq).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(jd).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(pq).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(rb).all().unwrap(), expected);

        let grouped = SlaEvent::plan()
            .group_by(|e| e.sla)
            .select(|g| (g.key(), g.adjustment.sum(), g.adjustment.min(), g.adjustment.max()))
            .order_by(|r| r.0);
        let expected_g = grouped.on(&rows).all().unwrap();
        prop_assert_eq!(grouped.on(sq).all().unwrap(), expected_g.clone());
        prop_assert_eq!(grouped.on(jd).all().unwrap(), expected_g.clone());
        prop_assert_eq!(grouped.on(pq).all().unwrap(), expected_g.clone());
        prop_assert_eq!(grouped.on(rb).all().unwrap(), expected_g);
    });
}

#[test]
fn proptest_analytic_window_oracles_agree() {
    use linqr::FrameBound;

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq_owned = sqlite.create_table_named::<Product>("products").unwrap();
    let sq = &sq_owned;

    let jsondoc = JsonDoc::new();
    let jd_owned = jsondoc.collection_named::<Product>("products");
    let jd = &jd_owned;

    let parquet = linqr_parquet::Parquet::with_row_group_size(3);
    let pq_owned = parquet.dataset_named::<Product>("products");
    let pq = &pq_owned;

    let redb = linqr_redb::Redb::in_memory().unwrap();
    let rb_owned = redb.table_named::<Product>("products");
    let rb = &rb_owned;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mongo = mongo_database().map(|db| live::Fixture::new(&db));
    let pg = linqr_live::postgres::discover_uri().map(|uri| {
        linqr_live::postgres::Fixture::connect(&rt, &uri)
            .expect("reachable PostgreSQL must open a test pool")
    });

    let row_strat = (prop_oneof![Just("A"), Just("B"), Just("C")], -500i64..=500);

    proptest!(algebra_config(), |(
        raw_rows in prop::collection::vec(row_strat, 0..=10),
        max_rn in 1u64..=4,
    )| {
        let rows: Vec<Product> = raw_rows
            .into_iter()
            .enumerate()
            .map(|(i, (cat, price))| Product {
                id: (i + 1) as u64,
                tenant_id: 1,
                name: format!("item-{i}"),
                category: cat.to_owned(),
                available: i % 2 == 0,
                featured: false,
                adult_only: false,
                tier: Tier::Standard,
                price,
                discount: None,
                tag: None,
            })
            .collect();

        sqlite.replace_rows_named("products", &rows).unwrap();
        jsondoc.replace_named("products", &rows).unwrap();
        parquet.replace_named("products", &rows).unwrap();
        redb.replace_named("products", &rows).unwrap();

        // Decide on the current row, then contrast that with deciding on
        // the input to lag. Compute the answers without using a LinqR plan.
        let ambiguous = Product::plan().window().order_by(|p| p.id).select(|w| {
            (w.id, if w.available { w.lag(w.price, 1) } else { w.lag(w.price + 10, 1) })
        });
        prop_assert_eq!(ambiguous.capture_error(), Some(linqr::CaptureError::InvalidOperands));
        let choices = Product::plan().window().order_by(|p| p.id).select(|w| {
            let price = w.value(|p| if p.available { p.price } else { p.price + 10 });
            (w.id, w.available, w.lag(w.price, 1), w.lag(w.price + 10, 1),
                w.lag(price, 1), w.running_sum(w.id), w.partition().sum(w.id))
        }).select(|r| (r.0, if r.1.is_true() { r.2 } else { r.3 }, r.4, r.5, r.6))
            .order_by(|r| r.0);
        let explicit = Product::plan().window().order_by(q!(|p| p.id)).select(|w| {
            let price = w.value(q!(|p| if p.available { p.price } else { p.price + 10 }));
            (w.id, w.available, w.lag(w.price, 1), w.lag(w.value(q!(|p| p.price + 10)), 1),
                w.lag(price, 1), w.running_sum(w.id), w.partition().sum(w.id))
        }).select(q!(|r| (r.0, if r.1 { r.2 } else { r.3 }, r.4, r.5, r.6)))
            .order_by(q!(|r| r.0));
        let total = rows.iter().map(|p| p.id).sum::<u64>();
        let mut running = 0;
        let answers: Vec<_> = rows.iter().enumerate().map(|(i, p)| {
            let prev = i.checked_sub(1).map(|j| &rows[j]);
            running += p.id;
            (p.id, prev.map(|v| if p.available { v.price } else { v.price + 10 }),
                prev.map(|v| if v.available { v.price } else { v.price + 10 }), running, total)
        }).collect();
        prop_assert_eq!(choices.on(&rows).all().unwrap(), answers.clone());
        prop_assert_eq!(explicit.on(sq).all().unwrap(), answers.clone());
        prop_assert_eq!(choices.on(jd).all().unwrap(), answers.clone());

        let p_c = Product::plan()
            .window_by(|p| p.category)
            .order_by(|p| (p.price, p.id))
            .select(|w| {
                let win = w.rows(FrameBound::Preceding(1), FrameBound::CurrentRow);
                (
                    w.id,
                    w.row_number(),
                    w.lag(w.price, 1),
                    w.lead(w.price, 1),
                    w.running_sum(w.price),
                    win.sum(w.price),
                    w.partition().count(),
                )
            })
            .query(move |r| r.1 <= max_rn)
            .order_by(|r| r.0);

        let p_q = Product::plan()
            .window_by(q!(|p| p.category))
            .order_by(q!(|p| (p.price, p.id)))
            .select(|w| {
                let price = w.value(q!(|p| p.price));
                let win = w.rows(FrameBound::Preceding(1), FrameBound::CurrentRow);
                (
                    w.value(q!(|p| p.id)),
                    w.row_number(),
                    w.lag(price, 1),
                    w.lead(price, 1),
                    w.running_sum(price),
                    win.sum(price),
                    w.partition().count(),
                )
            })
            .query(q!(|r| r.1 <= max_rn))
            .order_by(q!(|r| r.0));

        let expected = p_c.on(&rows).all().unwrap();
        prop_assert_eq!(p_q.on(&rows).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(sq).all().unwrap(), expected.clone());
        prop_assert_eq!(p_q.on(sq).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(jd).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(pq).all().unwrap(), expected.clone());
        prop_assert_eq!(p_c.on(rb).all().unwrap(), expected.clone());

        let rank_plan = Product::plan()
            .window_by(|p| p.category)
            .order_by(|p| p.price)
            .select(|w| (w.id, w.rank(), w.dense_rank()))
            .order_by(|r| r.0);
        let expected_rank = rank_plan.on(&rows).all().unwrap();
        prop_assert_eq!(rank_plan.on(sq).all().unwrap(), expected_rank.clone());
        prop_assert_eq!(rank_plan.on(jd).all().unwrap(), expected_rank.clone());
        prop_assert_eq!(rank_plan.on(pq).all().unwrap(), expected_rank.clone());
        prop_assert_eq!(rank_plan.on(rb).all().unwrap(), expected_rank.clone());

        if let Some(pg_fix) = &pg {
            let ds = pg_fix.load(0, &rows).unwrap();
            let (pg_win, pg_rank, pg_choices) = rt.block_on(async {
                let a = p_c.on(&ds).all().await.unwrap();
                let b = rank_plan.on(&ds).all().await.unwrap();
                (a, b, explicit.on(&ds).all().await.unwrap())
            });
            prop_assert_eq!(pg_choices, answers.clone());
            prop_assert_eq!(pg_win, expected.clone());
            prop_assert_eq!(pg_rank, expected_rank.clone());
        }

        if let Some(m_fix) = &mongo {
            let ds = m_fix.load(&rows).unwrap();
            prop_assert_eq!(choices.on(&ds).all().unwrap(), answers);
            prop_assert_eq!(p_c.on(&ds).all().unwrap(), expected);
            prop_assert_eq!(rank_plan.on(&ds).all().unwrap(), expected_rank);
        }
    });
}
