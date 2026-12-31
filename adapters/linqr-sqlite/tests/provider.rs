//! SQLite provider: live sync & async (`AsyncAdapter`) execution, sealed row scopes & `Permit`s,
//! value-free cached artifacts, literal prefix/suffix matching, NUL guards, composite & left joins,
//! `seek_after`, and capability certification with table fixture reuse.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::{CaptureError, ColumnDef, EvalError};
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_sqlite::*;
use linqr_store::{Fetch, PlanCompiler, StorageError, SyncDriver, lower_to_physical};
use std::collections::HashSet;
use std::sync::Mutex;

fn refused(error: &StorageError) -> Option<&SqliteRefusal> {
    matches!(error, StorageError::Value(_))
        .then(|| error.reason::<SqliteRefusal>())
        .flatten()
}

#[test]
fn headless_sqlite_refuses_checked_arithmetic() {
    let decimal = LedgerLine::plan().select(|l| l.unit_price / l.qty);
    let error = compile_sqlite(&decimal).unwrap_err();
    assert!(matches!(error, StorageError::Unsupported(_)));
    assert_eq!(
        error.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::DecimalArithmetic)
    );

    let integer = Product::plan().select(|p| p.price / p.discount.unwrap_or(1));
    let error = compile_sqlite(&integer).unwrap_err();
    assert!(matches!(error, StorageError::Unsupported(_)));
    assert_eq!(
        error.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::IntegerArithmetic)
    );
}

fn multi_tenant_seed() -> Vec<Product> {
    vec![
        Product {
            id: 1,
            tenant_id: 99,
            name: "Tenant99 Secret A".into(),
            category: "GPU".into(),
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Vip,
            price: 999,
            discount: None,
            tag: None,
        },
        Product {
            id: 2,
            tenant_id: 99,
            name: "Tenant99 Secret B".into(),
            category: "GPU".into(),
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Vip,
            price: 888,
            discount: None,
            tag: None,
        },
        Product {
            id: 3,
            tenant_id: 42,
            name: "100%_Literal_GPU".into(),
            category: "GPU".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Vip,
            price: 500,
            discount: None,
            tag: None,
        },
        Product {
            id: 4,
            tenant_id: 42,
            name: "1000X_Wildcard_Trap".into(),
            category: "GPU".into(),
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Standard,
            price: 600,
            discount: None,
            tag: None,
        },
    ]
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

#[tokio::test]
async fn first_on_a_worker_table_respects_the_permit() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Product>()?;
    assert_eq!(table.first().await?, None);
    db.insert(&multi_tenant_seed())?;
    let permit = Permit::from(Product::rule(|p| p.tenant_id == 42));
    assert_eq!(table.first().await?.unwrap().id, 1);
    assert_eq!(table.under(&permit).first().await?.unwrap().id, 3);
    Ok(())
}

#[tokio::test]
async fn sync_and_async_scope_permit_seek_and_cache() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = Sqlite::in_memory()?;
    let products_tbl = db.create_table::<Product>()?;
    db.insert(&seed)?;
    let tenant_42_tbl = (&products_tbl).scoped(|p| p.tenant_id == 42);
    let tenant_42 = &tenant_42_tbl;

    let direct = db.blocking().table::<Product>();
    let products = &direct;
    let named = direct
        .query(|p| p.tenant_id == 42)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()?;
    let awaited = products_tbl
        .query(|p| p.tenant_id == 42)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .await?;
    assert_eq!(awaited, named);
    let tenant_rows = Product::rule(|p| p.tenant_id == 42).count();
    assert_eq!(direct.ask(&tenant_rows)?, named.len());
    assert_eq!(
        products_tbl.query(|p| p.tenant_id == 42).count().await?,
        named.len()
    );

    // 1. Direct and worker reads return identical results.
    let rows_sync: Vec<Product> = direct
        .scoped(|p| p.tenant_id == 42)
        .query(|p| p.tier == Tier::Clearance || p.featured || p.available)
        .order_by(|p| p.id)
        .all()?;
    let rows_async: Vec<Product> = tenant_42
        .query(|p| p.tier == Tier::Clearance || p.featured || p.available)
        .order_by(|p| p.id)
        .all()
        .await?;
    assert_eq!(rows_sync, rows_async);
    assert_eq!(
        rows_sync.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![3, 4]
    );

    let top_two: Vec<Product> = tenant_42.order_by(|p| p.id).take(2).all().await?;
    assert_eq!(top_two.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);

    // 2. `.under(&permit)` enforces column access & mandatory row scope.
    let permit = Permit::new(
        Product::rule(|p| p.tenant_id == 42),
        Guard::allow_unclassified().with(DenyDiscount),
        (),
    );
    assert!(matches!(
        products_tbl.under(&permit).all().await,
        Err(GuardedError::Denied(_))
    ));
    let permitted_ids: Vec<u64> = products_tbl
        .under(&permit)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .await?;
    assert_eq!(permitted_ids, vec![3, 4]);

    // 3. `.seek_after(..)` paginates cleanly.
    let p1 = tenant_42.order_by(|p| p.id).seek_after(None, 1).await?;
    assert_eq!(p1.items.len(), 1);
    assert_eq!(p1.items[0].id, 3);
    let p2 = tenant_42
        .order_by(|p| p.id)
        .seek_after(p1.next_cursor.as_ref(), 1)
        .await?;
    assert_eq!(p2.items.len(), 1);
    assert_eq!(p2.items[0].id, 4);

    // 4. `%` and `_` are literal in prefix/suffix, and NUL is refused.
    let hits = products.query(|p| p.name.starts_with("100%_")).all()?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 3);
    let nul_err = products
        .query(|p| p.name.starts_with("a\0b"))
        .all()
        .unwrap_err();
    assert!(matches!(
        refused(&nul_err),
        Some(SqliteRefusal::EmbeddedNul { .. })
    ));

    // 5. Invalid capture is rejected before execution.
    let tick = std::cell::Cell::new(0);
    let unstable = |p: &<Product as Queryable>::Proxy| {
        tick.set(tick.get() + 1);
        p.price >= tick.get()
    };
    let plan = Product::plan().query(unstable);
    assert!(matches!(
        plan.on(products).count(),
        Err(StorageError::Eval(EvalError::Capture(
            CaptureError::ReplayDrift
        )))
    ));

    Ok(())
}

/// Reusable SQLite fixture across all TCK cases & mutants (DDL created once per table slot).
struct SqliteTarget {
    db: Db<'static, SqliteDriver>,
    rt: tokio::runtime::Runtime,
    created: Mutex<HashSet<String>>,
}

impl SqliteTarget {
    fn new() -> Self {
        Self {
            db: Sqlite::in_memory().expect("in-memory sqlite"),
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            created: Mutex::new(HashSet::new()),
        }
    }

    fn load<T: TckEntity>(&self, slot: usize, seed: &[T]) -> Result<String, StorageError> {
        let name = format!("_tck_{slot}_{}", T::schema().entity.to_lowercase());
        {
            let mut created = self.created.lock().unwrap();
            if !created.contains(&name) {
                self.db.create_table_named::<T>(&name)?;
                created.insert(name.clone());
            }
        }
        self.db.replace_rows_named(&name, seed)?;
        Ok(name)
    }
}

impl AsyncStoreFixture for SqliteTarget {
    const NAME: &'static str = "linqr-sqlite";
    const SIGNED_STORAGE: bool = true;
    type Driver = SqliteDriver;

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<linqr_store::Dataset<'static, Self::Driver, T>, StorageError> {
        Ok(self.db.dataset_named(self.load(slot, rows)?))
    }
}

impl SplitStoreFixture for SqliteTarget {
    const NAME: &'static str = "linqr-sqlite";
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
        Ok(self.db.blocking().dataset_named(self.load(slot, rows)?))
    }
}

#[test]
fn sqlite_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let target = SqliteTarget::new();
    let report = certify(&target).unwrap_or_else(|why| panic!("{why}"));
    let local = certify_local(&target, 256).unwrap_or_else(|why| panic!("{why}"));
    let worker = certify_async(&target).unwrap_or_else(|why| panic!("{why}"));
    let worker_local = certify_local_async(&target, 256).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(worker.verified_capabilities, report.verified_capabilities);
    assert_eq!(
        worker_local.verified_capabilities,
        local.verified_capabilities
    );
    assert_eq!(worker_local.local_budget, Some(256));
    assert_eq!(local.local_budget, Some(256));
    assert!(
        local
            .verified_capabilities
            .contains(&CapabilityTag::TextPattern)
    );
    matrix::check(&report);
    let expected: Vec<_> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|c| *c != CapabilityTag::TextPattern)
        .collect();
    assert_eq!(
        report.verified_capabilities.into_iter().collect::<Vec<_>>(),
        expected,
        "{:#?}",
        report.outcomes
    );
}

#[derive(Queryable)]
struct Address {
    city: String,
}

#[relational(table = "people")]
#[derive(Queryable)]
struct Person {
    id: u64,
    #[relational(column = "full_name")]
    name: String,
    home: Address,
}

#[tokio::test]
async fn relational_attributes_joins_left_joins_and_self_joins() -> Result<(), StorageError> {
    let dec = |s: &str| s.parse::<linqr::Decimal>().unwrap();
    let db = Sqlite::in_memory()?;

    let people_tbl = db.create_table::<Person>()?;
    db.insert(&[
        Person {
            id: 1,
            name: "Ada".into(),
            home: Address {
                city: "Paris".into(),
            },
        },
        Person {
            id: 2,
            name: "Bo".into(),
            home: Address {
                city: "Paris".into(),
            },
        },
        Person {
            id: 3,
            name: "Cy".into(),
            home: Address {
                city: "Oslo".into(),
            },
        },
    ])?;
    let people = &people_tbl;

    let plan = Person::plan().query(|p| p.name == "Bo");
    let (tpl, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
    let sql = SqliteCompiler::compile(&tpl).expect("supported").sql;
    assert!(
        sql.contains("FROM \"people\" AS")
            && sql.contains("full_name")
            && sql.contains("home_city"),
        "{sql}"
    );

    let pairs: Vec<(String, String)> = people
        .join(people.on(|a, b| a.home.city == b.home.city))
        .query(|a, b| a.id < b.id)
        .select(|a, b| (a.name, b.name))
        .order_by(|p| (p.0, p.1))
        .all()
        .await?;
    assert_eq!(pairs, vec![("Ada".to_owned(), "Bo".to_owned())]);

    // Both contributions are necessary to select Bo. Rebinding the same base
    // for a self-join must leave the other leaf independent.
    let paris = Permit::from(Person::rule(|p| p.home.city == "Paris"));
    let bo = paris.and(&Permit::from(Person::rule(|p| p.id > 1)));
    let layered_permit = people.under(&paris).under(&bo);
    assert_eq!((&layered_permit).count().await.unwrap(), 1);
    let city = people.under(&Person::rule(|p| p.home.city == "Paris"));
    let selected = city.under(&Person::rule(|p| p.id > 1));
    assert_eq!((&selected).count().await?, 1);
    let pairs = (&selected)
        .join(city.on(|a, b| a.home.city == b.home.city))
        .select(|a, b| (a.id, b.id))
        .order_by(|p| p.1)
        .all()
        .await?;
    assert_eq!(pairs, [(2, 1), (2, 2)]);
    assert_eq!(
        people
            .with(selected.on(|p, q| p.id == q.id))
            .select(|p| p.id)
            .all()
            .await?,
        [2]
    );

    let orders_tbl = db.create_table::<LedgerOrder>()?;
    db.insert(&[
        LedgerOrder {
            id: 1,
            tenant_id: 7,
            region: "NA".into(),
            customer: "Acme".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.08"),
            credit: Some(dec("5.00")),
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
    ])?;
    let lines_tbl = db.create_table::<LedgerLine>()?;
    db.insert(&[LedgerLine {
        id: 10,
        order_id: 1,
        line_no: 1,
        sku: "GPU".into(),
        qty: dec("2"),
        unit_price: dec("100.50"),
        rebate: None,
    }])?;
    let scoped_orders_tbl = orders_tbl.scoped(|o| o.tenant_id == 7);
    let scoped_orders = &scoped_orders_tbl;
    let lines = &lines_tbl;

    let left_rows: Vec<(u64, Option<String>)> = scoped_orders
        .left_join(lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.sku))
        .order_by(|r| r.0)
        .all()
        .await?;
    assert_eq!(left_rows, vec![(1, Some("GPU".to_owned())), (2, None)]);

    let total: linqr::Decimal = scoped_orders
        .join(lines.on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    assert_eq!(total, dec("201.00"));
    Ok(())
}

#[test]
fn managed_fixtures_refuse_nullable_keys_before_sqlite_can_assign_a_rowid() {
    #[derive(Queryable)]
    struct Draft {
        id: Option<i64>,
    }
    let db = Sqlite::in_memory().unwrap();
    let err = db.create_table::<Draft>().unwrap_err();
    assert_eq!(
        err.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::NullableKey)
    );
}

#[test]
fn an_integer_in_a_float_column_is_read_exactly_or_refused() -> anyhow::Result<()> {
    #[derive(Queryable, Debug)]
    struct Reading {
        id: i64,
        ratio: f64,
    }

    // A column without REAL affinity keeps the integers a caller stored in it.
    let conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE readings (id INTEGER PRIMARY KEY, ratio);
         INSERT INTO readings VALUES (1, 3), (2, 9007199254740992), (3, 9007199254740993),
            (4, 9223372036854775807);",
    )?;
    let db = Sqlite::from_connection(conn)?.blocking();
    let readings = db.table_named::<Reading>("readings");
    let ratio = |id: i64| (&readings).query(|r| r.id == id).select(|r| r.ratio).all();

    assert_eq!(ratio(1)?, [3.0]);
    assert_eq!(ratio(2)?, [9_007_199_254_740_992.0]);
    for id in [3, 4] {
        let err = ratio(id).unwrap_err();
        assert!(matches!(err, StorageError::Engine(_)), "{err:?}");
    }
    Ok(())
}

#[test]
fn complex_ends_with_and_nullable_in_set_execute_on_sqlite() -> anyhow::Result<()> {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Tagged {
        id: i64,
        tag: Option<String>,
        alt: Option<String>,
    }

    let db = Sqlite::in_memory()?.blocking();
    let tbl = db.create_table::<Tagged>()?;
    db.insert(&[
        Tagged {
            id: 1,
            tag: Some("alpha_fix".into()),
            alt: Some("z".into()),
        },
        Tagged {
            id: 2,
            tag: None,
            alt: Some("a".into()),
        },
        Tagged {
            id: -1,
            tag: Some("nope".into()),
            alt: Some("a".into()),
        },
        Tagged {
            id: -2,
            tag: Some("nope".into()),
            alt: None,
        },
    ])?;

    let fallback = "fallback_fix".to_string();
    let matched_ew: Vec<i64> = (&tbl)
        .query(|r| r.tag.unwrap_or(fallback.clone()).ends_with("fix"))
        .order_by(|r| r.id)
        .select(|r| r.id)
        .all()?;
    assert_eq!(matched_ew, vec![1, 2]);

    let targets = [Some("a".to_string()), None];
    let matched_in: Vec<i64> = (&tbl)
        .query(q!(
            |r| (if r.id > 0 { r.tag } else { r.alt }).is_in(targets.as_slice())
        ))
        .order_by(|r| r.id)
        .select(|r| r.id)
        .all()?;
    assert_eq!(matched_in, vec![-2, -1, 2]);
    Ok(())
}

#[tokio::test]
async fn mapped_tables_verify_the_live_sqlite_schema() -> anyhow::Result<()> {
    use linqr_store::SchemaDrift;

    #[derive(Queryable)]
    struct Item {
        id: i64,
        title: String,
        score: i64,
    }

    // 1. Managed create_table passes on the worker and on the calling thread.
    let db = Sqlite::in_memory()?;
    let tbl = db.create_table::<Item>()?;
    tbl.verify().await?;
    db.blocking().table::<Item>().verify()?;

    // 2. Missing table.
    let missing = db.table_named::<Item>("missing_tbl");
    let err = missing.verify().await.unwrap_err();
    assert!(matches!(
        err.reason::<SchemaDrift>(),
        Some(SchemaDrift::MissingTable { table }) if table == "missing_tbl"
    ));

    // 3. Missing column, type mismatch, nullability mismatch, collation mismatch, missing unique key.
    let conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE missing_col (id INTEGER PRIMARY KEY, title TEXT NOT NULL);
         CREATE TABLE bad_type (id INTEGER PRIMARY KEY, title INTEGER NOT NULL, score INTEGER NOT NULL);
         CREATE TABLE bad_null (id INTEGER PRIMARY KEY, title TEXT NULL, score INTEGER NOT NULL);
         CREATE TABLE bad_coll (id INTEGER PRIMARY KEY, title TEXT NOT NULL COLLATE NOCASE, score INTEGER NOT NULL);
         CREATE TABLE no_pk (id INTEGER NOT NULL, title TEXT NOT NULL, score INTEGER NOT NULL);",
    )?;
    let raw = Sqlite::from_connection(conn)?;

    assert!(matches!(
        raw.blocking().table_named::<Item>("missing_col").verify().unwrap_err().reason::<SchemaDrift>(),
        Some(SchemaDrift::MissingColumn { column, .. }) if column == "score"
    ));
    assert!(matches!(
        raw.blocking().table_named::<Item>("bad_type").verify().unwrap_err().reason::<SchemaDrift>(),
        Some(SchemaDrift::TypeMismatch { column, .. }) if column == "title"
    ));
    assert!(matches!(
        raw.blocking().table_named::<Item>("bad_null").verify().unwrap_err().reason::<SchemaDrift>(),
        Some(SchemaDrift::NullabilityMismatch { column, expected_nullable: false, actual_nullable: true, .. }) if column == "title"
    ));
    assert!(matches!(
        raw.blocking().table_named::<Item>("bad_coll").verify().unwrap_err().reason::<SchemaDrift>(),
        Some(SchemaDrift::CollationMismatch { column, expected, actual, .. }) if column == "title" && expected == "BINARY" && actual == "NOCASE"
    ));
    assert!(matches!(
        raw.blocking().table_named::<Item>("no_pk").verify().unwrap_err().reason::<SchemaDrift>(),
        Some(SchemaDrift::MissingUniqueKey { columns, .. }) if columns == &["id"]
    ));
    Ok(())
}

#[test]
fn collation_belongs_to_one_exact_identifier() -> anyhow::Result<()> {
    use linqr_store::SchemaDrift;
    #[derive(Queryable)]
    struct Name {
        name: String,
    }
    #[derive(Queryable)]
    struct Alternate {
        name_alt: String,
    }
    #[derive(Queryable)]
    struct Title {
        title: String,
    }
    let conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE labels (
        name TEXT NOT NULL DEFAULT 'COLLATE NOCASE',
        `name_alt` TEXT NOT NULL COLLATE NOCASE,
        [title] VARCHAR(40) NOT NULL COLLATE\nNOCASE
    )",
    )?;
    let db = Sqlite::from_connection(conn)?.blocking();
    db.table_named::<Name>("labels").verify()?;
    for (expected, result) in [
        ("name_alt", db.table_named::<Alternate>("labels").verify()),
        ("title", db.table_named::<Title>("labels").verify()),
    ] {
        assert!(matches!(result.unwrap_err().reason::<SchemaDrift>(),
            Some(SchemaDrift::CollationMismatch {column, actual, ..})
                if column == expected && actual == "NOCASE"));
    }
    Ok(())
}

#[test]
fn sqlite_diagnostics_do_not_turn_names_into_evaluation_errors() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Reading {
        id: i64,
    }
    let db = Sqlite::in_memory()?.blocking();
    for name in [
        "integer overflow",
        "linqr.eval.overflow",
        "linqr.eval.div_zero",
        "linqr.eval.inexact_div",
        "linqr.eval.non_finite",
    ] {
        let error = db.table_named::<Reading>(name).count().unwrap_err();
        assert!(
            matches!(error, StorageError::Engine(_)),
            "{name}: {error:?}"
        );
    }
    let table = db.create_table::<Reading>()?;
    db.execute_batch(
        "CREATE TRIGGER reject_zero BEFORE INSERT ON readings
        WHEN NEW.id = 0 BEGIN SELECT RAISE(ABORT, 'linqr.eval.overflow'); END;",
    )?;
    assert!(matches!(
        db.insert(&[Reading { id: 0 }]),
        Err(StorageError::Engine(_))
    ));
    db.insert(&[Reading { id: i64::MAX }])?;
    assert!(matches!(
        table.select(|r| r.id + 1).all(),
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table.select(|r| r.id / (r.id - r.id)).all(),
        Err(StorageError::Eval(EvalError::DivisionByZero))
    ));
    Ok(())
}
