//! Live MongoDB certification and end-to-end async (`Mongo::db`) + sync (`MongoSync::db`) tests.
//!
//! Discovers MongoDB via `LINQR_TEST_MONGODB_URI`. Without a server, normal
//! `cargo test` prints `SKIPPED` and passes; `cargo test -p linqr-mongodb --test live -- --include-ignored`
//! enforces that a live MongoDB server is reachable.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::Decimal;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_live::mongo::{self as live, Fixture, Scratch, database, discover_uri};
use linqr_mongodb::*;
use linqr_store::{StorageError, SyncDriver};
use mongodb::error::{ErrorKind, WriteFailure};
use mongodb::options::{Collation, CollationStrength};

struct MongoTarget {
    left: Fixture,
    right: Fixture,
}

impl SplitStoreFixture for MongoTarget {
    const NAME: &'static str = "linqr-mongodb";
    const SIGNED_STORAGE: bool = true;

    fn seed_split<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        linqr_store::Dataset<
            '_,
            impl SyncDriver<Explanation = Result<linqr_store::ExecutionPlan, StorageError>>
            + linqr_store::SplitDriver,
            T,
        >,
        StorageError,
    > {
        if slot == 0 {
            self.left.load(rows)
        } else {
            self.right.load(rows)
        }
    }
}

#[test]
#[ignore = "fails when no MongoDB server is reachable; run with --include-ignored to enforce the live suite"]
fn a_mongodb_server_is_reachable() {
    let uri = discover_uri().expect("set LINQR_TEST_MONGODB_URI");
    live::scratch_database(&uri).unwrap_or_else(|why| panic!("MongoDB is unusable: {why}"));
}

#[tokio::test]
async fn dropped_mongo_pages_allow_a_fresh_read_on_one_connection() -> anyhow::Result<()> {
    use tokio::time::{Duration, timeout};

    #[derive(Queryable)]
    struct Job {
        id: i64,
    }
    let Some(raw) = database() else { return Ok(()) };
    let fixture = Fixture::new(&MongoSync::from_db(raw.clone()));
    let mut options = mongodb::options::ClientOptions::parse(discover_uri().unwrap()).await?;
    options.max_pool_size = Some(1);
    let client = mongodb::Client::with_options(options)?;
    let db = Mongo::from_db(client.database(raw.name()));
    let rows: Vec<_> = (1..=256).map(|id| Job { id }).collect();
    db.replace_ordered_named(fixture.name(), &rows).await?;
    let jobs = db.collection_named::<Job>(fixture.name());
    let mut pages = jobs.order_by(|r| r.id).select(|r| r.id).chunks(2)?;
    let deadline = Duration::from_secs(5);
    assert_eq!(timeout(deadline, pages.next()).await??, Some(vec![1, 2]));
    drop(pages);
    assert_eq!(timeout(deadline, jobs.count()).await??, 256);
    drop(jobs);
    drop(db);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn direct_cursor_stops_after_a_malformed_document() -> anyhow::Result<()> {
    use linqr_store::{AsyncCursor, AsyncDriver, Fetch, lower_to_physical};
    use mongodb::bson::doc;

    #[derive(Queryable)]
    struct Row {
        id: i64,
        label: String,
    }

    let Some(raw) = database() else { return Ok(()) };
    let fixture = Fixture::new(&MongoSync::from_db(raw.clone()));
    let db = Mongo::connect(&discover_uri().unwrap(), raw.name()).await?;
    db.raw_collection(fixture.name())
        .insert_many([
            doc! { "id": 1, "label": false },
            doc! { "id": 2, "label": "must not be delivered" },
        ])
        .await?;
    let plan = Row::plan().order_by(|r| r.id);
    let (template, params) = lower_to_physical(None, &plan, Fetch::All)?;
    let (_, mut cursor) = db
        .into_driver()
        .open_cursor_async(template, params, vec![fixture.name().to_owned()], false)
        .await?;
    assert!(cursor.next_item().await.is_err());
    assert!(cursor.next_item().await?.is_none());
    Ok(())
}

#[test]
fn mongodb_is_certified_across_its_supported_capabilities_and_every_mutant_is_caught() {
    let Some(raw_db) = database() else {
        return;
    };
    let db = MongoSync::from_db(raw_db.clone());
    let target = MongoTarget {
        left: Fixture::new(&db),
        right: Fixture::new(&db),
    };
    assert_capabilities(certify(&target).unwrap_or_else(|why| panic!("{why}")));

    let sync_local = certify_local(&target, 256).unwrap_or_else(|why| panic!("{why}"));

    // Reuse the scratch collection names and their drop guards. Seeding
    // and querying both go through the native asynchronous client.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let db = rt
        .block_on(Mongo::connect(&discover_uri().unwrap(), raw_db.name()))
        .unwrap();
    let fixture = AsyncMongo {
        rt,
        db,
        names: [target.left.name(), target.right.name()],
    };
    assert_capabilities(certify_async(&fixture).unwrap_or_else(|why| panic!("{why}")));
    let local = certify_local_async(&fixture, 256).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(local.local_budget, Some(256));
    assert_eq!(
        sync_local.verified_capabilities,
        local.verified_capabilities
    );
    for cap in [
        CapabilityTag::CaseFold,
        CapabilityTag::BytesOrder,
        CapabilityTag::TextPattern,
    ] {
        assert!(local.verified_capabilities.contains(&cap), "{cap:?}");
    }
    assert!(
        !local
            .verified_capabilities
            .contains(&CapabilityTag::SubMillisecondTimestamps)
    );
}

struct AsyncMongo<'a> {
    rt: tokio::runtime::Runtime,
    db: Db<'static, MongoDriver<'static>>,
    names: [&'a str; 2],
}

impl AsyncStoreFixture for AsyncMongo<'_> {
    const NAME: &'static str = "linqr-mongodb (async)";
    const SIGNED_STORAGE: bool = true;
    type Driver = MongoDriver<'static>;

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<Dataset<'static, Self::Driver, T>, StorageError> {
        let name = self.names[slot];
        self.block_on(self.db.replace_ordered_named(name, rows))?;
        Ok(self.db.collection_named(name))
    }
}

fn assert_capabilities(report: TckReport) {
    matrix::check(&report);
    // MongoDB intentionally refuses:
    // - TextPattern (wildcard predicate)
    // - BytesOrder (BSON binary orders by length before byte content)
    // - SubMillisecondTimestamps (BSON DateTime keeps milliseconds)
    // - ExactDecimalDivision (Decimal128 rounds inexact quotients)
    // - CaseFold (MongoDB `$toLower`/`$toUpper` fold ASCII `A-Z`/`a-z` only, not Unicode)
    // - VectorDistance (exact vector distance operators are not yet mapped to MongoDB)
    let unsupported = [
        CapabilityTag::TextPattern,
        CapabilityTag::BytesOrder,
        CapabilityTag::SubMillisecondTimestamps,
        CapabilityTag::ExactDecimalDivision,
        CapabilityTag::CaseFold,
        CapabilityTag::VectorDistance,
    ];
    let expected: Vec<_> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|c| !unsupported.contains(c))
        .collect();
    assert_eq!(
        report.verified_capabilities.into_iter().collect::<Vec<_>>(),
        expected,
        "{:#?}",
        report.outcomes
    );
}

struct DenyDiscount;
impl GuardContributor<()> for DenyDiscount {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["discount"] {
            AccessDecision::Deny("restricted".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn live_mongo_async_and_sync_support_permit_rows_monitor_seek_joins_and_validators()
-> anyhow::Result<()> {
    let Some(raw_sync_db) = database() else {
        return Ok(());
    };
    let uri = discover_uri().unwrap();
    let async_db = Mongo::connect(&uri, raw_sync_db.name()).await?;

    // 1. Associative i64 sum (`[i64::MAX, 1, -1]` -> `i64::MAX`) + multi-line `\z` suffix matching:
    let products_seed = [
        Product {
            id: 1,
            tenant_id: 7,
            name: "alpha\n.rs".into(),
            category: "A".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Vip,
            price: i64::MAX,
            discount: Some(10),
            tag: None,
        },
        Product {
            id: 2,
            tenant_id: 7,
            name: "alpha.rs\n".into(), // trailing `\n` must NOT match `.ends_with(".rs")`!
            category: "A".into(),
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Standard,
            price: 1,
            discount: None,
            tag: Some("ok".into()),
        },
        Product {
            id: 3,
            tenant_id: 7,
            name: "BETA.RS".into(),
            category: "B".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Clearance,
            price: -1,
            discount: Some(5),
            tag: None,
        },
        Product {
            id: 4,
            tenant_id: 9,
            name: "other.rs".into(),
            category: "A".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Vip,
            price: 500,
            discount: None,
            tag: None,
        },
    ];
    let scratch = Scratch::seeded(raw_sync_db, &products_seed)?;
    let sync_products = &scratch.0;
    let async_products_owned = async_db.collection_named::<Product>(scratch.0.name());
    let tenant_owned = (&async_products_owned).scoped(|p| p.tenant_id == 7);
    let tenant = &tenant_owned;

    assert_eq!(tenant.sum(|p| p.price).await?, i64::MAX);
    assert_eq!(
        sync_products
            .scoped(|p| p.tenant_id == 7)
            .sum(|p| p.price)?,
        i64::MAX
    );

    // Trailing `\n` check for PCRE `\z`: only id 1 ends with `".rs"`, and Unicode case-folding is refused:
    let exact_rs: Vec<u64> = tenant
        .query(|p| p.name.ends_with(".rs"))
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .await?;
    assert_eq!(exact_rs, vec![1]);

    let ci_err = tenant
        .query(|p| p.name.iends_with(".rs"))
        .select(|p| p.id)
        .all()
        .await
        .unwrap_err();
    assert!(matches!(ci_err, StorageError::Unsupported(_)));

    // 2. `Permit`, `Rows` + `Chunks` + `Monitor` + `seek_after` + `explain`:
    let permit = Permit::new(
        Product::rule(|p| p.tenant_id == 7),
        Guard::allow_unclassified().with(DenyDiscount),
        (),
    );
    assert!(matches!(
        async_products_owned.under(&permit).all().await,
        Err(GuardedError::Denied(_))
    ));
    let permitted_ids: Vec<u64> = async_products_owned
        .under(&permit)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .await?;
    assert_eq!(permitted_ids, vec![1, 2, 3]);

    // Layered boundary permits intersect row scopes and preserve column rules;
    // `row_scope` lifts the mandatory row scope into multi-relation queries.
    let first = Permit::from(Product::rule(|p| p.id == 1));
    let layered = async_products_owned.under(&permit).under(&first);
    assert!(matches!(
        (&layered).all().await,
        Err(GuardedError::Denied(_))
    ));
    assert_eq!((&layered).select(|p| p.id).all().await?, vec![1]);
    let eligible = async_products_owned
        .under(&Product::rule(|p| p.tenant_id == 7))
        .under(&Product::rule(|p| p.id == 1));
    let visible = (&async_products_owned)
        .with(eligible.on(|p, e| p.id == e.id))
        .select(|p| p.discount)
        .all()
        .await?;
    assert_eq!(visible, vec![Some(10)]);

    let events = std::sync::Mutex::new(Vec::new());
    let mut partial = tenant
        .order_by(|p| p.id)
        .select(|p| p.id)
        .observe(
            Monitor::new()
                .on_start(|_| events.lock().unwrap().push(("start", 0)))
                .on_cancel(|p| events.lock().unwrap().push(("cancel", p.yielded))),
        )
        .stream();
    assert_eq!(partial.next().await?, Some(1));
    drop(partial);
    assert_eq!(events.into_inner().unwrap(), [("start", 0), ("cancel", 1)]);

    let seen = std::sync::Mutex::new(Vec::new());
    let mut pages = tenant
        .order_by(|p| p.id)
        .select(|p| p.id)
        .observe(Monitor::new().on_item(|id: &u64, _| seen.lock().unwrap().push(*id)))
        .with_total()
        .chunks(2)?;
    assert_eq!(pages.next().await?.unwrap(), vec![1, 2]);
    assert_eq!(pages.total(), Some(3));
    assert_eq!(pages.next().await?.unwrap(), vec![3]);
    assert_eq!(pages.next().await?, None);
    drop(pages);
    assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3]);

    let seek1 = tenant.order_by(|p| p.discount).seek_after(None, 2).await?;
    assert_eq!(
        seek1.items.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![2, 3]
    );
    let seek2 = tenant
        .order_by(|p| p.discount)
        .seek_after(seek1.next_cursor.as_ref(), 2)
        .await?;
    assert_eq!(
        seek2.items.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![1]
    );

    let explained = tenant.query(|p| p.id == 1).explain().await?;
    assert_eq!(explained.engine, "MongoDB");

    // 3. `left_join`, `join`, semi-joins, and cross-binding join refusal:
    let dec = |s: &str| s.parse::<Decimal>().unwrap();
    let orders_scratch = Scratch::seeded(
        raw_sync_db,
        &[
            LedgerOrder {
                id: 1,
                tenant_id: 7,
                region: "NA".into(),
                customer: "Acme".into(),
                tier: Tier::Vip,
                tax_rate: dec("0.08"),
                credit: None,
            },
            LedgerOrder {
                id: 2,
                tenant_id: 7,
                region: "NA".into(),
                customer: "Beta".into(),
                tier: Tier::Standard,
                tax_rate: dec("0.08"),
                credit: None,
            },
        ],
    )?;
    let lines_scratch = Scratch::seeded(
        raw_sync_db,
        &[LedgerLine {
            id: 10,
            order_id: 1,
            line_no: 1,
            sku: "GPU-1".into(),
            qty: dec("2"),
            unit_price: dec("150.00"),
            rebate: None,
        }],
    )?;
    let async_orders = async_db.collection_named::<LedgerOrder>(orders_scratch.0.name());
    let async_lines = async_db.collection_named::<LedgerLine>(lines_scratch.0.name());
    let left_joined: Vec<(u64, Option<String>)> = (&async_orders)
        .left_join(async_lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.sku))
        .order_by(|r| r.0)
        .all()
        .await?;
    assert_eq!(left_joined, vec![(1, Some("GPU-1".into())), (2, None)]);

    let other_binding = Mongo::connect(&uri, raw_sync_db.name()).await?;
    let foreign_lines = other_binding.collection_named::<LedgerLine>(lines_scratch.0.name());
    let cross_err = (&async_orders)
        .join(foreign_lines.on(|o, l| o.id == l.order_id))
        .count()
        .await
        .unwrap_err();
    assert!(cross_err.is_refusal());

    // 4. Case-insensitive collection collation still obeys LinqR binary string semantics, and
    //    `$expr` server collection validator rejects violating writes with code 121:
    let ci_coll_name = "ci_collation_check";
    let collation = Collation::builder()
        .locale("en")
        .strength(CollationStrength::Secondary)
        .build();
    async_db
        .database()
        .create_collection(ci_coll_name)
        .collation(collation)
        .await?;
    async_db
        .insert_ordered_named(ci_coll_name, &products_seed[..3])
        .await?;
    let ci_coll = async_db.collection_named::<Product>(ci_coll_name);
    assert!(!ci_coll.query(|p| p.name == "beta.rs").exists().await?);
    async_db.raw_collection(ci_coll_name).drop().await?;

    let val_coll_name = "validator_check";
    let rule = Product::plan().query(|p| p.price > 0);
    let validator = MongoArtifact::validator(&rule)?;
    async_db
        .database()
        .create_collection(val_coll_name)
        .validator(validator)
        .await?;
    let raw_val_coll = async_db.raw_collection(val_coll_name);
    raw_val_coll
        .insert_one(to_document(&products_seed[1])?)
        .await?;
    let rejected = raw_val_coll
        .insert_one(to_document(&products_seed[2])?)
        .await
        .unwrap_err();
    assert!(
        matches!(
            rejected.kind.as_ref(),
            ErrorKind::Write(WriteFailure::WriteError(err)) if err.code == 121
        ),
        "{rejected}"
    );
    raw_val_coll.drop().await?;
    Ok(())
}

#[tokio::test]
async fn mixed_appends_after_deletion_and_ordered_group_folds() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Charge {
        id: i64,
        account: i64,
        amount: Decimal,
        rate: f64,
    }

    let Some(raw) = database() else {
        return Ok(());
    };
    let db = Mongo::connect(&discover_uri().unwrap(), raw.name()).await?;
    let rows: Vec<_> = (0..=4096)
        .map(|id| Charge {
            id,
            account: 1,
            amount: Decimal::new(25, 2),
            rate: 0.25,
        })
        .collect();
    let scratch = Scratch::seeded(raw, &rows[..2])?;
    let name = scratch.0.name();
    db.raw_collection(name)
        .delete_one(mongodb::bson::doc! { "id": 0_i64 })
        .await?;
    scratch.0.driver().insert_ordered_named(name, &rows[2..4])?;
    db.insert_ordered_named(name, &rows[4..]).await?;

    let source = db.collection_named::<Charge>(name);
    let plan = Charge::plan()
        .order_by(|r| r.id)
        .group_by(|r| r.account)
        .select(|g| (g.key(), g.count(), g.amount.sum(), g.rate.sum()));
    let expected = plan.on(&rows[1..]).all()?;
    assert_eq!(plan.on(&source).all().await?, expected);
    assert_eq!(plan.on(&scratch.0).all()?, expected);
    Ok(())
}

/// Documents another writer stored: a missing field, a null in a required field, an enum name
/// this build does not declare, a value of another type. A mandatory scope decides the same
/// rows whatever the caller's query adds, and admits no document it cannot read.
#[test]
fn a_scope_decides_the_same_rows_in_every_query_and_refuses_what_it_cannot_read()
-> anyhow::Result<()> {
    use mongodb::bson::{Bson, doc};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    enum Clearance {
        Public,
        Internal,
        Secret,
    }

    #[derive(Debug, Queryable)]
    struct Paper {
        id: i64,
        level: i64,
        clearance: Clearance,
        public: bool,
        price: i64,
        qty: i64,
    }

    // Each `price * qty` is 6, so a sum counts the rows that reached it.
    macro_rules! seen_through {
        ($scoped:expr) => {{
            let scoped = &$scoped;
            let ids = |mut found: Vec<i64>| {
                found.sort_unstable();
                found
            };
            let plain = ids(scoped.select(|p| p.id).all()?);
            let checked = ids(scoped
                .query(|p| p.price * p.qty > 0)
                .select(|p| p.id)
                .all()?);
            let windowed = ids(scoped
                .query(|p| p.price * p.qty > 0)
                .order_by(|p| p.id)
                .take(100)
                .select(|p| p.id)
                .all()?);
            let n = plain.len();
            assert_eq!(
                checked, plain,
                "a checked filter changed the rows of the scope"
            );
            assert_eq!(
                windowed, plain,
                "a checked, windowed filter changed the rows of the scope"
            );
            assert_eq!(scoped.count()?, n);
            assert_eq!(scoped.query(|p| p.price * p.qty > 0).count()?, n);
            assert_eq!(scoped.query(|p| p.qty > 0).count()?, n);
            assert_eq!(scoped.exists()?, n > 0);
            assert_eq!(scoped.sum(|p| p.qty)?, 3 * n as i64);
            assert_eq!(
                scoped
                    .query(|p| p.price * p.qty > 0)
                    .sum(|p| p.price * p.qty)?,
                6 * n as i64
            );
            plain
        }};
    }

    let Some(raw) = database() else {
        return Ok(());
    };
    let scratch = Scratch::<Paper>::seeded(raw, &[])?;
    let papers = &scratch.0;
    let stored = |id: i64, level: Bson, clearance: Bson, public: Bson| {
        let mut paper = doc! { "id": id, "clearance": clearance, "public": public, "price": 2_i64, "qty": 3_i64 };
        if level != Bson::Undefined {
            paper.insert("level", level);
        }
        paper
    };
    papers
        .driver()
        .raw_collection(papers.name())
        .insert_many([
            stored(1, Bson::Int64(1), "Public".into(), true.into()),
            stored(2, Bson::Int64(9), "Secret".into(), false.into()),
            // No `level`, and a clearance this build does not declare.
            stored(3, Bson::Undefined, "TopSecret".into(), true.into()),
            // A null where the entity requires a value.
            stored(4, Bson::Null, "Internal".into(), true.into()),
            // A flag of another type.
            stored(5, Bson::Int64(2), "Internal".into(), "yes".into()),
        ])
        .run()?;

    assert_eq!(seen_through!(papers.scoped(|p| p.level <= 3)), [1, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level != 9)), [1, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level >= 0)), [1, 2, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level <= p.price)), [1, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level != p.price)), [1, 2]);
    assert_eq!(
        seen_through!(papers.scoped(|p| p.clearance <= Clearance::Internal)),
        [1, 4, 5]
    );
    assert_eq!(
        seen_through!(papers.scoped(|p| p.clearance >= Clearance::Public)),
        [1, 2, 4, 5]
    );
    assert_eq!(
        seen_through!(papers.scoped(|p| p.clearance > Clearance::Secret)),
        [0i64; 0]
    );
    assert_eq!(seen_through!(papers.scoped(|p| p.public)), [1, 3, 4]);
    assert_eq!(
        seen_through!(papers.scoped(|p| p.public && p.level <= 3)),
        [1]
    );

    // Reading a field the document does not hold is an error, never a default value.
    assert!(
        papers
            .scoped(|p| p.id == 3)
            .select(|p| p.level)
            .all()
            .is_err()
    );
    assert!(
        papers
            .scoped(|p| p.id == 3)
            .select(|p| p.clearance)
            .all()
            .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn live_mongo_non_default_collation_and_replica_set_topology() -> anyhow::Result<()> {
    use mongodb::bson::doc;

    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct Token {
        id: i64,
        code: String,
        score: i64,
    }

    let replica = linqr_live::endpoint("LINQR_TEST_MONGODB_RS_URI", &[]);
    let uri = replica.clone().or_else(discover_uri);
    let Some(uri) = uri else {
        return Ok(());
    };
    let db_name = linqr_live::unique_name("linqr_m13_topo");
    let db = Mongo::connect(&uri, &db_name).await?;

    let rows = vec![
        Token {
            id: 1,
            code: "b".into(),
            score: 10,
        },
        Token {
            id: 2,
            code: "B".into(),
            score: 20,
        },
        Token {
            id: 3,
            code: "a".into(),
            score: 30,
        },
        Token {
            id: 4,
            code: "A".into(),
            score: 40,
        },
    ];

    // Create a collection with a case-insensitive English collation (`strength: 2`).
    let coll_name = "ci_tokens";
    let ci = Collation::builder()
        .locale("en")
        .strength(CollationStrength::Secondary)
        .build();
    db.database()
        .create_collection(coll_name)
        .collation(ci)
        .await?;
    db.insert_ordered_named(coll_name, &rows).await?;

    let coll = db.collection_named::<Token>(coll_name);

    // Ordering, range filter, `group_by`, and analytic `window` must all use LinqR's
    // exact binary (`simple`) collation despite the collection default.
    let ord_plan = Token::plan().order_by(|t| t.code).select(|t| t.code);
    assert_eq!(ord_plan.on(&coll).all().await?, ord_plan.on(&rows).all()?);

    let grp_plan = Token::plan()
        .group_by(|t| t.code)
        .select(|g| (g.key(), g.score.sum()))
        .order_by(|r| r.0);
    assert_eq!(grp_plan.on(&coll).all().await?, grp_plan.on(&rows).all()?);

    let win_plan = Token::plan()
        .window()
        .order_by(|t| (t.code, t.id))
        .select(|w| (w.code, w.row_number(), w.running_sum(w.score)))
        .order_by(|r| r.1);
    assert_eq!(win_plan.on(&coll).all().await?, win_plan.on(&rows).all()?);

    // If connected to a replica set (e.g. `LINQR_TEST_MONGODB_RS_URI` with `rs0`), verify
    // `hello` reports the replica set and multi-collection `$lookup` + `$setWindowFields` succeed.
    let hello = db.database().run_command(doc! { "hello": 1 }).await?;
    if replica.is_some() {
        assert!(
            hello.get_str("setName").is_ok(),
            "LINQR_TEST_MONGODB_RS_URI must target an initialized replica set, got {hello:?}"
        );
    }
    let join_coll_name = "rs_right";
    db.insert_ordered_named(join_coll_name, &rows).await?;
    let right = db.collection_named::<Token>(join_coll_name);
    let theta_cnt = (&coll)
        .left_join(right.on(|l, r| l.score < r.score))
        .select(|l, r| (l.id, r.id))
        .count()
        .await?;
    let expected_cnt = (&rows)
        .left_join((&rows).on(|l, r| l.score < r.score))
        .select(|l, r| (l.id, r.id))
        .count()?;
    assert_eq!(theta_cnt, expected_cnt);

    db.database().drop().await?;
    Ok(())
}
