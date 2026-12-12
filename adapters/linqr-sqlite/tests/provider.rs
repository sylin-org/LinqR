//! SQLite provider: live execution, the sealed row scope, cached artifacts that hold no
//! parameter values, literal prefix matching and NUL guards, and certification by the conformance kit.

use linqr_storage::*;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_sqlite::*;
use std::sync::Arc;

/// The adapter's reason, when the error is a refused value.
fn refused(error: &StorageError) -> Option<&SqliteRefusal> {
    matches!(error, StorageError::Value(_)).then(|| error.reason::<SqliteRefusal>()).flatten()
}

#[test]
fn headless_sqlite_refuses_checked_arithmetic() {
    let decimal = LedgerLine::plan().select(|l| l.unit_price / l.qty);
    let error = compile_sqlite(&decimal).unwrap_err();
    assert!(matches!(error, StorageError::Unsupported(_)));
    assert_eq!(error.reason::<SqliteRefusal>(), Some(&SqliteRefusal::DecimalArithmetic));

    let integer = Product::plan().select(|p| p.price / p.discount.unwrap_or(1));
    let error = compile_sqlite(&integer).unwrap_err();
    assert!(matches!(error, StorageError::Unsupported(_)));
    assert_eq!(error.reason::<SqliteRefusal>(), Some(&SqliteRefusal::IntegerArithmetic));
}

fn multi_tenant_seed() -> Vec<Product> {
    vec![
        // Tenant 99 rows occupy the lowest IDs (1, 2), so `tenant_db.take(2)` would expose a cross-tenant slot leak.
        Product {
            id: 1, tenant_id: 99, name: "Tenant99 Secret A".into(), category: "GPU".into(),
            available: true, featured: true, adult_only: false,
            tier: Tier::Vip, price: 999, discount: None, tag: None,
        },
        Product {
            id: 2, tenant_id: 99, name: "Tenant99 Secret B".into(), category: "GPU".into(),
            available: true, featured: true, adult_only: false,
            tier: Tier::Vip, price: 888, discount: None, tag: None,
        },
        Product {
            id: 3, tenant_id: 42, name: "100%_Literal_GPU".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Vip, price: 500, discount: None, tag: None,
        },
        Product {
            id: 4, tenant_id: 42, name: "1000X_Wildcard_Trap".into(), category: "GPU".into(),
            available: true, featured: true, adult_only: false,
            tier: Tier::Standard, price: 600, discount: None, tag: None,
        },
    ]
}

#[tokio::test]
async fn sealed_row_scope_defeats_or_broadening_and_take_slot_leakage() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    let tenant_42 = db.scoped(|p| p.tenant_id == 42);

    // 1. `.or(|p| p.featured)` disjoins only with the user's
    //    filter (`tier == Vip OR featured`) and stays inside `tenant_id == 42`.
    //    Even `.or(|_| true)` cannot escape `tenant_id == 42`.
    let rows: Vec<Product> = tenant_42
        .query(|p| p.tier == Tier::Clearance)
        .or(|p| p.featured || p.available)
        .order_by(|p| p.id)
        .await?;
    assert_eq!(rows.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);
    assert!(rows.iter().all(|p| p.tenant_id == 42));

    // 2. `tenant_42.order_by(|p| p.id).take(2)` filters `tenant_id == 42` before counting 2 rows.
    //    (If the scope ran after `take(2)`, IDs 1 and 2 from tenant 99 would fill the window and yield `[]`.)
    let top_two: Vec<Product> = tenant_42.order_by(|p| p.id).take(2).await?;
    assert_eq!(top_two.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);

    Ok(())
}

#[tokio::test]
async fn call_site_cached_artifact_never_retains_stale_parameter_values() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // The helper runs the same query shape repeatedly with changing parameters.
    async fn lookup_by_min_price(db: &AsyncSqliteDb<Product>, tenant: u64, min_price: i64) -> Result<Vec<u64>, StorageError> {
        let rows: Vec<Product> = db
            .query(|p| p.tenant_id == tenant && p.price >= min_price)
            .order_by(|p| p.id)
            .await?;
        Ok(rows.into_iter().map(|p| p.id).collect())
    }

    // Call 1 compiles and caches the `Arc<SqliteArtifact>` for this template:
    let first_call = lookup_by_min_price(&db, 42, 550).await?;
    assert_eq!(first_call, vec![4]);

    // Call 2 hits the cached `Arc<SqliteArtifact>` with completely different parameter values:
    let second_call = lookup_by_min_price(&db, 42, 450).await?;
    assert_eq!(second_call, vec![3, 4]);

    let third_call = lookup_by_min_price(&db, 99, 900).await?;
    assert_eq!(third_call, vec![1]);

    Ok(())
}

#[test]
fn page_offsets_reuse_sqlite_artifacts_and_bind_current_windows() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Ticket {
        id: u64,
        points: i64,
    }

    let page = |offset, size| {
        Ticket::plan()
            .query(|t| t.points >= 8)
            .order_by(|t| t.id)
            .skip(offset)
            .take(size)
    };
    let demand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
    let (template, _) = lower_to_physical(None, &page(1, 20), demand.clone()).unwrap();
    let (artifact, hit) = compile_cached_sqlite(&template)?;
    assert!(!hit);
    let hits = (2..=1_000)
        .map(|offset| {
            let (template, _) = lower_to_physical(None, &page(offset, 20), demand.clone()).unwrap();
            let (cached, hit) = compile_cached_sqlite(&template).unwrap();
            assert!(Arc::ptr_eq(&artifact, &cached));
            usize::from(hit)
        })
        .sum::<usize>();
    assert_eq!(hits, 999);

    let tickets: Vec<_> = (1..=15).map(|id| Ticket { id, points: id as i64 }).collect();
    let store = SqliteStore::open_in_memory(&tickets)?;
    for (offset, size, expected) in [(2, 2, vec![10, 11]), (3, 1, vec![11])] {
        let (template, params) = lower_to_physical(None, &page(offset, size), demand.clone()).unwrap();
        assert!(template == lower_to_physical(None, &page(1, 20), demand.clone()).unwrap().0);
        let rows = store.exec_artifact_rows(&artifact, &params)?;
        assert_eq!(rows.into_iter().map(|row| row.id).collect::<Vec<_>>(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn invalid_captures_fail_before_sql_is_emitted_or_a_scope_executes() -> anyhow::Result<()> {
    let tick = std::cell::Cell::new(0);
    let unstable = |p: &<Product as Queryable>::Proxy| {
        tick.set(tick.get() + 1);
        p.price >= tick.get() && p.discount.is_some()
    };
    let plan = Product::plan().query(unstable);
    let rejected = |error| matches!(
        error,
        StorageError::Eval(EvalError::Capture(CaptureError::ReplayDrift))
    );
    assert!(rejected(compile_sqlite(&plan).unwrap_err()));
    assert!(rejected(compile_sqlite_where(&plan).unwrap_err()));

    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    assert!(rejected(db.apply(&plan).take(0).count().await.unwrap_err()));
    assert!(rejected(db.apply(&plan).at_least(0).await.unwrap_err()));
    assert!(rejected(db.scoped(unstable).at_least(0).await.unwrap_err()));
    assert!(rejected(db.scoped(unstable).count().await.unwrap_err()));
    Ok(())
}

#[tokio::test]
async fn prefix_metacharacters_and_embedded_nul_domain_guard() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // `%` and `_` are literal characters in the prefix.
    let hits: Vec<Product> = db.query(|p| p.name.starts_with("100%_")).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 3);

    // 2. An embedded NUL (`"a\0b"`) in a query parameter is rejected with `SqliteRefusal::EmbeddedNul`
    //    instead of letting SQLite C-strings silently truncate at `\0`.
    let nul_param_res: Result<Vec<Product>, StorageError> =
        db.query(|p| p.name.starts_with("a\0b")).await;
    assert!(matches!(nul_param_res.as_ref().err().and_then(refused), Some(SqliteRefusal::EmbeddedNul { .. })));

    // 3. An embedded NUL in the dataset is likewise caught at the ingest boundary.
    let mut bad_seed = seed;
    bad_seed[0].name = "a\0b".into();
    let bad_open = SqliteStore::open_in_memory(&bad_seed);
    assert!(matches!(bad_open.as_ref().err().and_then(refused), Some(SqliteRefusal::EmbeddedNul { .. })));

    Ok(())
}

/// The adapter the conformance kit drives: a fresh in-memory database per case.
#[derive(Clone)]
struct SqliteTarget;

impl ConformanceTarget for SqliteTarget {
    const NAME: &'static str = "linqr-sqlite";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        SqliteStore::open_in_memory(seed)?.exec_artifact_rows(&SqliteCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        Ok(SqliteStore::open_in_memory(seed)?.exec_artifact_scalar_u64(&SqliteCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)? as usize)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        Ok(SqliteStore::open_in_memory(seed)?.exec_artifact_scalar_u64(&SqliteCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)? != 0)
    }
    fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        let artifact = SqliteCompiler::compile(tpl).map_err(StorageError::unsupported)?;
        SqliteStore::open_in_memory(seed)?.exec_artifact_aggregate(&artifact, params)
    }
    fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let artifact = SqliteCompiler::compile(tpl).map_err(StorageError::unsupported)?;
        SqliteStore::open_in_memory(seed)?.exec_artifact_projected(&artifact, params)
    }
    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let db = SqliteDatabase::open_in_memory()?;
        db.create_table_named("_tck_left", left_seed)?;
        db.create_table_named("_tck_right", right_seed)?;
        let slots = relation_slot_count(tpl);
        let mut tables = Vec::with_capacity(slots);
        tables.push("_tck_left".to_owned());
        for _ in 1..slots {
            tables.push("_tck_right".to_owned());
        }
        db.exec_template_projected(tpl, params, &tables)
    }
}

#[test]
fn sqlite_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&SqliteTarget).unwrap_or_else(|why| panic!("{why}"));
    let expected: Vec<_> = CapabilityTag::ALL.iter().copied().filter(|c| *c != CapabilityTag::TextPattern).collect();
    assert_eq!(report.verified_capabilities.into_iter().collect::<Vec<_>>(), expected, "{:#?}", report.outcomes);
}

#[tokio::test]
async fn sqlite_checked_arithmetic_detects_overflow_and_division_by_zero_across_stages() -> anyhow::Result<()> {
    let mut seed = multi_tenant_seed();
    seed[0].price = 0;
    seed[1].price = i64::MAX;
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // Division by zero in filter and projection returns `StorageError::Eval(EvalError::DivisionByZero)`:
    let div_filter: Result<Vec<Product>, StorageError> =
        db.query(q!(|p| 100 / p.price > 1)).all().await;
    assert!(matches!(
        div_filter,
        Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
    ));
    let div_proj: Result<Vec<i64>, StorageError> = db.select(q!(|p| 100 / p.price)).all().await;
    assert!(matches!(
        div_proj,
        Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
    ));

    // Signed 64-bit integer overflow in filter, projection, and `.sum(..)` returns `ArithmeticOverflow`:
    let ovf_proj: Result<Vec<i64>, StorageError> =
        db.query(|p| p.id == 2).select(q!(|p| p.price + 1)).all().await;
    assert!(matches!(
        ovf_proj,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    let ovf_sum = db.sum(|p| p.price).await;
    assert!(matches!(
        ovf_sum,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));

    // In-range standalone checked `.sum(..)` succeeds:
    let tenant_42_sum = db.scoped(|p| p.tenant_id == 42).sum(|p| p.price).await?;
    assert_eq!(tenant_42_sum, 1100);
    Ok(())
}

#[test]
fn compile_fail() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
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
async fn a_relational_attribute_names_the_table_and_columns() -> Result<(), StorageError> {
    let person = |id, name: &str, city: &str| Person { id, name: name.into(), home: Address { city: city.into() } };
    let seed = [person(1, "Ada", "Paris"), person(2, "Bo", "Oslo"), person(3, "Cy", "Paris")];
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // The query is written against the type; the names are the adapter's.
    let found: Vec<Person> = db.query(|p| p.home.city == "Paris" && p.name != "Ada").await?;
    assert_eq!(found.iter().map(|p| (p.id, p.name.as_str())).collect::<Vec<_>>(), [(3, "Cy")]);
    let names: Vec<String> = db.order_by(q!(|p| (p.name, SortDir::Desc))).select(|p| p.name).await?;
    assert_eq!(names, ["Cy", "Bo", "Ada"]);

    let plan = Person::plan().query(|p| p.name == "Bo");
    let (tpl, _) = lower_to_physical(None, &plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();
    let sql = SqliteCompiler::compile(&tpl).expect("supported").sql;
    assert!(sql.contains("FROM people AS") && sql.contains("full_name") && sql.contains("home_city"), "{sql}");
    assert!(!sql.contains("persons") && !sql.contains(" name"), "{sql}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn sqlite_database_multi_table_joins_semi_joins_and_self_joins() -> Result<(), StorageError> {
    let dec = |s: &str| s.parse::<linqr::Decimal>().unwrap();
    let db = SqliteDatabase::open_in_memory()?;
    let orders = db.create_table(&[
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
            tax_rate: dec("0.080"),
            credit: None,
        },
        LedgerOrder {
            id: 3,
            tenant_id: 9,
            region: "EU".into(),
            customer: "OtherTenant".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.20"),
            credit: None,
        },
    ])?;
    let lines = db.create_table(&[
        LedgerLine {
            id: 10,
            order_id: 1,
            line_no: 1,
            sku: "GPU".into(),
            qty: dec("2"),
            unit_price: dec("100.50"),
            rebate: None,
        },
        LedgerLine {
            id: 11,
            order_id: 1,
            line_no: 2,
            sku: "NIC".into(),
            qty: dec("1"),
            unit_price: dec("50.25"),
            rebate: Some(dec("1.25")),
        },
        LedgerLine {
            id: 12,
            order_id: 3,
            line_no: 1,
            sku: "GPU".into(),
            qty: dec("5"),
            unit_price: dec("100.00"),
            rebate: None,
        },
    ])?;

    let scoped_orders = orders.scoped(|o| o.tenant_id == 7);

    // Semi-joins `.with` / `.without`
    let with_lines: Vec<u64> = scoped_orders
        .with(lines.on(|o, l| o.id == l.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(with_lines, vec![1]);

    let without_lines: Vec<u64> = scoped_orders
        .without(lines.on(|o, l| o.id == l.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(without_lines, vec![2]);

    // Joined `.select(..).group_by(..)` + `.sum(..)` + `.count()` + `.exists()`
    let rollup: Vec<(String, u64, linqr::Decimal)> = scoped_orders
        .join(lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.region.clone(), l.qty * l.unit_price))
        .group_by(|r| r.0.clone())
        .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
        .order_by(|r| r.0.clone())
        .all()
        .await?;
    assert_eq!(rollup, vec![("NA".to_owned(), 2, dec("251.25"))]);

    let total: linqr::Decimal = scoped_orders
        .join(lines.on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    assert_eq!(total, dec("251.25"));

    let invalid = scoped_orders
        .join(lines.on(|o, l| o.id < l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await;
    assert!(matches!(
        invalid,
        Err(StorageError::Eval(EvalError::UnsupportedJoin(_)))
    ));

    assert_eq!(
        scoped_orders
            .join(lines.on(|o, l| o.id == l.order_id))
            .count()
            .await?,
        2
    );
    assert!(
        scoped_orders
            .join(lines.on(|o, l| o.id == l.order_id))
            .exists()
            .await?
    );

    // Self-join on entity with `#[relational(column = "...")]` must not collide column aliases.
    let people = db.create_table(&[
        Person { id: 1, name: "Ada".into(), home: Address { city: "Paris".into() } },
        Person { id: 2, name: "Bo".into(), home: Address { city: "Paris".into() } },
        Person { id: 3, name: "Cy".into(), home: Address { city: "Oslo".into() } },
    ])?;
    let pairs: Vec<(String, String)> = people
        .join(people.on(|a, b| a.home.city == b.home.city))
        .query(|a, b| a.id < b.id)
        .select(|a, b| (a.name.clone(), b.name.clone()))
        .order_by(|p| (p.0.clone(), p.1.clone()))
        .all()
        .await?;
    assert_eq!(pairs, vec![("Ada".to_owned(), "Bo".to_owned())]);

    Ok(())
}

#[tokio::test]
async fn managed_fixtures_keep_reserved_names_and_exact_float_membership() -> Result<(), StorageError> {
    #[derive(Queryable)]
    struct Sample { id: i64, group: i64, value: Option<f64> }

    let numbers = [None, Some(1e-250), Some(-1e-250), Some(f64::MAX), Some(-0.0),
        Some(f64::from_bits(1)), Some(f64::from_bits(1e-250_f64.to_bits() + 1))];
    let rows: Vec<_> = numbers.into_iter().enumerate()
        .map(|(i, value)| Sample { id: i as i64, group: i as i64, value }).collect();
    let db = SqliteDatabase::open_in_memory()?;
    let table = db.create_table(&rows)?;
    for x in numbers.into_iter().chain([Some(0.0)]) {
        let expected: Vec<_> = rows.iter().filter(|s| s.value == x).map(|s| s.group).collect();
        let filter = Sample::plan().query(|s| s.value.is_in([x]));
        assert_eq!(table.scoped_plan(&filter)?.select(|s| s.group).all().await?, expected);
        assert_eq!(compile_sqlite_where(&filter).unwrap_err().reason::<SqliteRefusal>(),
                   Some(&SqliteRefusal::FloatMembership));
        let member = filter.select(|s| s.group);
        assert_eq!(table.apply(&member).all().await?, expected);
        assert_eq!(table.query(|s| s.value == x).select(|s| s.group).all().await?, expected);
        assert_eq!(compile_sqlite(&member).unwrap_err().reason::<SqliteRefusal>(),
                   Some(&SqliteRefusal::FloatMembership));
    }
    Ok(())
}

#[test]
fn managed_fixtures_refuse_nullable_keys_before_sqlite_can_assign_a_rowid() {
    #[derive(Queryable)]
    struct Draft { id: Option<i64> }
    let Err(error) = SqliteStore::open_in_memory(&[Draft { id: None }]) else {
        panic!("accepted a nullable key");
    };
    assert_eq!(error.reason::<SqliteRefusal>(), Some(&SqliteRefusal::NullableKey));
}
