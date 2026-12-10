//! F4 — Live SQLite Execution, Sealed Row Authorization, Parameter Cache Isolation & Mutant TCK.

use linqr_foundation::prelude::*;
use std::sync::Arc;

fn multi_tenant_seed() -> Vec<Product> {
    vec![
        // Tenant 99 rows occupy lowest IDs (1, 2) to test `tenant_db.take(2)` cross-tenant slot leakage!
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
async fn f4_sealed_row_scope_defeats_or_broadening_and_take_slot_leakage() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    let tenant_42 = db.scoped(|p| p.tenant_id == 42);

    // 1. Regression for r4 Bug #1: Calling `.or(|p| p.featured)` MUST disjoin ONLY with the user's
    //    filter (`tier == Vip OR featured`), remaining strictly inside `tenant_id == 42`!
    //    Even `.or(|_| true)` cannot escape `tenant_id == 42`!
    let rows: Vec<Product> = tenant_42
        .query(|p| p.tier == Tier::Clearance)
        .or(|p| p.featured || p.available)
        .order_by(|p| p.id)
        .await?;
    assert_eq!(rows.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);
    assert!(rows.iter().all(|p| p.tenant_id == 42));

    // 2. `tenant_42.order_by(|p| p.id).take(2)` MUST filter `tenant_id == 42` BEFORE counting 2 rows!
    //    (If scope ran after `take(2)`, IDs 1 & 2 from tenant 99 would consume the window and yield `[]`!)
    let top_two: Vec<Product> = tenant_42.order_by(|p| p.id).take(2).await?;
    assert_eq!(top_two.iter().map(|p| p.id).collect::<Vec<_>>(), vec![3, 4]);

    Ok(())
}

#[tokio::test]
async fn f4_call_site_cached_artifact_never_retains_stale_parameter_values() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // Helper executes the EXACT SAME `#[track_caller]` call site in a loop with changing parameters!
    async fn lookup_by_min_price(db: &AsyncSqliteDb, tenant: u64, min_price: i64) -> Result<Vec<u64>, DriverError> {
        let rows: Vec<Product> = db
            .query(|p| p.tenant_id == tenant && p.price >= min_price)
            .order_by(|p| p.id)
            .await?;
        Ok(rows.into_iter().map(|p| p.id).collect())
    }

    // Call 1 compiles and caches `Arc<SqliteArtifact>` at `lookup_by_min_price`'s line/col:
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
async fn f4_like_metacharacter_escaping_and_embedded_nul_domain_guard() -> anyhow::Result<()> {
    let seed = multi_tenant_seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));

    // 1. `"100%_"` contains BOTH SQLite `LIKE` wildcards (`%` and `_`) — must match ONLY `"100%_Literal_GPU"`!
    let hits: Vec<Product> = db.query(|p| p.name.starts_with("100%_")).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 3);

    // 2. Embedded NUL (`"a\0b"`) in query parameter is rejected cleanly with `DataDomainError::EmbeddedNul`
    //    rather than letting SQLite C-strings silently truncate at `\0`!
    let nul_param_res: Result<Vec<Product>, DriverError> =
        db.query(|p| p.name.starts_with("a\0b")).await;
    assert!(matches!(
        nul_param_res,
        Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { .. }))
    ));

    // 3. Embedded NUL in dataset ingest is likewise caught at the boundary!
    let mut bad_seed = seed;
    bad_seed[0].name = "a\0b".into();
    let bad_open = SqliteStore::open_in_memory(&bad_seed);
    assert!(matches!(
        bad_open,
        Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { .. }))
    ));

    Ok(())
}

#[test]
fn f4_tck_verifies_sqlite_and_catches_all_four_sabotaged_mutant_drivers() {
    // 1. Live `SqliteConformanceDriver` MUST pass 100% of TCK cases and all Mandatory Baseline Capabilities!
    let sqlite_report = run_conformance_suite(&SqliteConformanceDriver);
    assert!(
        sqlite_report.is_compliant(),
        "SqliteConformanceDriver failed TCK: {sqlite_report:?}"
    );
    assert!(sqlite_report.missing_mandatory.is_empty());
    assert_eq!(sqlite_report.verified_capabilities.len(), 13); // SPIKE: three capabilities added (enum order, enum comparison, nested path)

    // 2. Vacuous `RejectAllDriver` MUST FAIL compliance (caught by `MANDATORY_BASELINE_CAPABILITIES`)!
    let vacuous_report = run_conformance_suite(&RejectAllDriver);
    assert!(
        !vacuous_report.is_compliant(),
        "Vacuous RejectAllDriver must NOT pass TCK!"
    );
    assert_eq!(
        vacuous_report.missing_mandatory.len(),
        MANDATORY_BASELINE_CAPABILITIES.len()
    );

    // 3. `FilterDroppingDriver` MUST FAIL with `TckOutcome::Failed`!
    let filter_drop_report = run_conformance_suite(&FilterDroppingDriver(SqliteConformanceDriver));
    assert!(!filter_drop_report.is_compliant());
    assert!(filter_drop_report.outcomes.iter().any(|o| matches!(
        o,
        TckOutcome::Failed { capability: CapabilityTag::BasicFilter, .. }
    )));

    // 4. `SortReversingDriver` MUST FAIL with `TckOutcome::Failed` on `TotalOrderSort`!
    let sort_rev_report = run_conformance_suite(&SortReversingDriver(SqliteConformanceDriver));
    assert!(!sort_rev_report.is_compliant());
    assert!(sort_rev_report.outcomes.iter().any(|o| matches!(
        o,
        TckOutcome::Failed { capability: CapabilityTag::TotalOrderSort, .. }
    )));

    // 5. `OffsetIgnoringDriver` MUST FAIL on `WindowTakeOffset`, `WindowedCount`, AND `WindowedExists`!
    let offset_ignore_report = run_conformance_suite(&OffsetIgnoringDriver(SqliteConformanceDriver));
    assert!(!offset_ignore_report.is_compliant());
    for expected_failed_cap in [
        CapabilityTag::WindowTakeOffset,
        CapabilityTag::WindowedCount,
        CapabilityTag::WindowedExists,
    ] {
        assert!(
            offset_ignore_report.outcomes.iter().any(|o| matches!(
                o,
                TckOutcome::Failed { capability, .. } if *capability == expected_failed_cap
            )),
            "OffsetIgnoringDriver should have failed {expected_failed_cap:?}"
        );
    }
}
