//! F5 (spike): the explicit `q!` frontend against the concolic frontend, on the same plan type.
//!
//! Each `case!` takes ONE predicate body and checks five evaluations of it agree:
//!   1. the body compiled as an ordinary Rust closure over `&Product` (ground truth)
//!   2. concolic capture  -> plan -> reference evaluator
//!   3. `q!` capture      -> plan -> reference evaluator
//!   4. concolic capture  -> plan -> live SQLite
//!   5. `q!` capture      -> plan -> live SQLite

use linqr_foundation::ir::eval_unfused_rows;
use linqr_foundation::prelude::*;
use std::cell::Cell;
use std::sync::Arc;

fn seed() -> Vec<Product> {
    let mk = |id: u64, name: &str, cat: &str, avail, feat, adult, tier, price, discount, tag: Option<&str>| Product {
        id, tenant_id: 1, name: name.into(), category: cat.into(), available: avail, featured: feat,
        adult_only: adult, tier, price, discount, tag: tag.map(Into::into),
    };
    vec![
        mk(1, "RTX 3060 Ti", "GPU", true, false, false, Tier::Vip, 400, Some(20), None),
        mk(2, "RX 7900 XTX", "GPU", true, true, false, Tier::Vip, 950, Some(100), Some("LAUNCH")),
        mk(3, "Archive Poster", "Art", true, false, true, Tier::Standard, 600, None, Some("LEGACY")),
        mk(4, "RTX 3050", "GPU", true, false, false, Tier::Clearance, 300, Some(10), None),
        mk(5, "Thin Client", "Node", false, false, false, Tier::Clearance, 80, None, Some("LEGACY")),
        mk(6, "RX 7800 XT", "GPU", false, true, false, Tier::Standard, 500, Some(25), None),
        mk(7, "RTX 4090", "GPU", true, true, false, Tier::Vip, 1600, Some(0), Some("vip")),
        mk(8, "Sticker", "Art", true, false, false, Tier::Clearance, 5, Some(5), None),
    ]
}

fn ids(rows: &[Product]) -> Vec<u64> {
    let mut v: Vec<u64> = rows.iter().map(|p| p.id).collect();
    v.sort();
    v
}

macro_rules! case {
    ($db:expr, $seed:expr, |$p:ident| $body:expr) => {{
        let native: Vec<u64> = $seed.iter().filter(|$p| $body).map(|x| x.id).collect();
        let concolic = Product::plan().query(|$p| $body);
        let explicit = Product::plan().query(q!(|$p| $body));
        let mem_c = ids(&eval_unfused_rows(None, &concolic, &$seed).unwrap());
        let mem_q = ids(&eval_unfused_rows(None, &explicit, &$seed).unwrap());
        let sql_c: Vec<Product> = $db.query(|$p| $body).await?;
        let sql_q: Vec<Product> = $db.query(q!(|$p| $body)).await?;
        let what = stringify!($body);
        assert_eq!(mem_c, native, "concolic/memory: {what}");
        assert_eq!(mem_q, native, "q!/memory: {what}");
        assert_eq!(ids(&sql_c), native, "concolic/sqlite: {what}");
        assert_eq!(ids(&sql_q), native, "q!/sqlite: {what}");
        native
    }};
}

#[tokio::test]
async fn f5_one_predicate_body_five_agreeing_evaluations() -> anyhow::Result<()> {
    let seed = seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    let (min, cat, cheap) = (350i64, String::from("GPU"), 10i64);

    case!(db, seed, |p| p.available);
    case!(db, seed, |p| !p.available);
    case!(db, seed, |p| p.available && !p.featured);
    case!(db, seed, |p| p.available && p.price >= min);
    case!(db, seed, |p| p.price > min + 50 && p.price < 1000);
    case!(db, seed, |p| p.available && (p.featured || p.price < cheap * 40));
    case!(db, seed, |p| p.category == "GPU" && p.price - p.discount.unwrap_or(0) >= min);
    case!(db, seed, |p| p.category == cat.as_str() && p.name.starts_with("RTX"));
    case!(db, seed, |p| matches!(p.tier, Tier::Clearance | Tier::Vip) && p.available);
    case!(db, seed, |p| p.tier == Tier::Standard || p.id == 1);
    case!(db, seed, |p| p.discount == Some(20) || p.discount.is_none());
    case!(db, seed, |p| p.discount != Some(20));
    case!(db, seed, |p| !(p.price < 100) && p.discount.is_some());
    let empty = case!(db, seed, |p| p.available && !p.available);
    assert!(empty.is_empty());
    Ok(())
}

/// Predicates the concolic proxy cannot express in native syntax, because the column is a
/// `Val<bool>` there (`#[linq(val)]`). `q!` takes them as written.
#[tokio::test]
async fn f5_q_keeps_native_syntax_for_every_bool_column() -> anyhow::Result<()> {
    let seed = seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    let native: Vec<u64> = seed.iter().filter(|p| !p.adult_only && p.available).map(|p| p.id).collect();
    let rows: Vec<Product> = db.query(q!(|p| !p.adult_only && p.available)).await?;
    assert_eq!(ids(&rows), native);
    let native: Vec<u64> = seed.iter().filter(|p| p.available == p.featured).map(|p| p.id).collect();
    let rows: Vec<Product> = db.query(q!(|p| p.available == p.featured)).await?;
    assert_eq!(ids(&rows), native);
    Ok(())
}

// Helper predicates: plain functions over the proxy returning `Pred`, callable inside another `q!`
// as `helper(p, args..)`. The body is a `q!` closure applied to the proxy (the parameter type is
// written because nothing else gives it one here).
fn purchasable(p: &ProxyOf<Product>) -> Pred {
    q!(Product => |p| p.available && !p.adult_only)(p)
}
fn net_price_at_least(p: &ProxyOf<Product>, min: i64) -> Pred {
    q!(Product => |p| p.price - p.discount.unwrap_or(0) >= min)(p)
}

#[tokio::test]
async fn f5_helper_functions_compose_inside_q() -> anyhow::Result<()> {
    let seed = seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    for min in [0i64, 300, 600, 2000] {
        let native: Vec<u64> = seed
            .iter()
            .filter(|p| (p.available && !p.adult_only) && p.price - p.discount.unwrap_or(0) >= min && p.category == "GPU")
            .map(|p| p.id)
            .collect();
        let rows: Vec<Product> = db
            .query(q!(|p| purchasable(p) && net_price_at_least(p, min) && p.category == "GPU"))
            .await?;
        assert_eq!(ids(&rows), native, "min={min}");
    }
    Ok(())
}

/// How many times does each frontend run user code to capture one predicate?
#[test]
fn f5_user_code_runs_once_under_q_and_many_times_under_concolic() {
    let min = 350i64;
    let calls = Cell::new(0u32);
    let _ = Product::plan().query(|p| {
        calls.set(calls.get() + 1);
        p.available && !p.featured && p.price >= min
    });
    let concolic_runs = calls.get();

    let evals = Cell::new(0u32);
    let bump = |v: i64| {
        evals.set(evals.get() + 1);
        v
    };
    let _ = Product::plan().query(q!(|p| p.available && !p.featured && p.price >= bump(min)));
    println!("captured-expression evaluations: concolic closure runs = {concolic_runs}, q! = {}", evals.get());
    assert_eq!(evals.get(), 1, "q! evaluates each captured expression exactly once");
    assert!(concolic_runs > 1, "concolic capture re-runs the closure per probe");
}

/// One call site, different captured values on each call. The foundation dedups equal parameter
/// values, so `lo == hi` yields a different plan shape from `lo != hi` at the same call site.
#[tokio::test]
async fn f5_same_call_site_survives_changing_and_colliding_captures() -> anyhow::Result<()> {
    let seed = seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    for (lo, hi) in [(300i64, 600i64), (400, 400), (0, 5), (950, 950), (100, 2000)] {
        let native: Vec<u64> = seed.iter().filter(|p| p.price >= lo && p.price <= hi).map(|p| p.id).collect();
        let via_q: Vec<Product> = db.query(q!(|p| p.price >= lo && p.price <= hi)).await?;
        assert_eq!(ids(&via_q), native, "q! lo={lo} hi={hi}");
        let via_c: Vec<Product> = db.query(|p| p.price >= lo && p.price <= hi).await?;
        assert_eq!(ids(&via_c), native, "concolic lo={lo} hi={hi}");
    }
    Ok(())
}

/// Same call site, plan shape changes with a captured `bool` (the `.when()` situation).
#[tokio::test]
async fn f5_same_call_site_survives_shape_change() -> anyhow::Result<()> {
    let seed = seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    for only_featured in [false, true, false] {
        let native: Vec<u64> =
            seed.iter().filter(|p| p.available && (!only_featured || p.featured)).map(|p| p.id).collect();
        let via_q: Vec<Product> = db.query(q!(|p| p.available && (!only_featured || p.featured))).await?;
        assert_eq!(ids(&via_q), native, "q! only_featured={only_featured}");
        let via_c: Vec<Product> = db.query(|p| p.available && (!only_featured || p.featured)).await?;
        assert_eq!(ids(&via_c), native, "concolic only_featured={only_featured}");
    }
    Ok(())
}

#[test]
fn f5_q_rejects_bad_predicates_at_compile_time() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
