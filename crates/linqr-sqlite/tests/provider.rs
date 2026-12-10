//! SQLite provider: live execution, the sealed row scope, cached artifacts that hold no
//! parameter values, `LIKE` escaping and NUL guards, and certification by the conformance kit.

use linqr::driver::*;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_sqlite::*;
use std::sync::Arc;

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
    async fn lookup_by_min_price(db: &AsyncSqliteDb<Product>, tenant: u64, min_price: i64) -> Result<Vec<u64>, DriverError> {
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

#[tokio::test]
async fn like_metacharacter_escaping_and_embedded_nul_domain_guard() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // 1. `"100%_"` contains both SQLite `LIKE` wildcards (`%` and `_`) and must match only `"100%_Literal_GPU"`.
    let hits: Vec<Product> = db.query(|p| p.name.starts_with("100%_")).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 3);

    // 2. An embedded NUL (`"a\0b"`) in a query parameter is rejected with `DataDomainError::EmbeddedNul`
    //    instead of letting SQLite C-strings silently truncate at `\0`.
    let nul_param_res: Result<Vec<Product>, DriverError> =
        db.query(|p| p.name.starts_with("a\0b")).await;
    assert!(matches!(
        nul_param_res,
        Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { .. }))
    ));

    // 3. An embedded NUL in the dataset is likewise caught at the ingest boundary.
    let mut bad_seed = seed;
    bad_seed[0].name = "a\0b".into();
    let bad_open = SqliteStore::open_in_memory(&bad_seed);
    assert!(matches!(
        bad_open,
        Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { .. }))
    ));

    Ok(())
}

/// The adapter the conformance kit drives: a fresh in-memory database per case.
#[derive(Clone)]
struct SqliteTarget;

impl ConformanceTarget for SqliteTarget {
    const NAME: &'static str = "linqr-sqlite";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, DriverError> {
        SqliteStore::open_in_memory(seed)?.exec_artifact_rows(&SqliteCompiler::compile(tpl)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, DriverError> {
        Ok(SqliteStore::open_in_memory(seed)?.exec_artifact_scalar_u64(&SqliteCompiler::compile(tpl)?, params)? as usize)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, DriverError> {
        Ok(SqliteStore::open_in_memory(seed)?.exec_artifact_scalar_u64(&SqliteCompiler::compile(tpl)?, params)? != 0)
    }
}

#[test]
fn sqlite_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&SqliteTarget).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(report.verified_capabilities.len(), CapabilityTag::ALL.len(), "{:#?}", report.outcomes);
}

#[test]
fn compile_fail() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
