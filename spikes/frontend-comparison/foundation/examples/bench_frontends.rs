//! Spike benchmark: concolic `.query(|p| ..)` vs explicit `.filter(q!(|p| ..))`, same plan type.
//! Run: cargo run --release --example bench_frontends
use linqr_foundation::prelude::*;
use linqr_foundation::q;
use std::cell::Cell;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CAPTURE_ITERS: u32 = 100_000;
const E2E_ITERS: u32 = 20_000;

fn per_iter(total: Duration, iters: u32) -> String {
    let ns = total.as_nanos() as f64 / iters as f64;
    if ns >= 1000.0 { format!("{:>8.2} us", ns / 1000.0) } else { format!("{:>8.0} ns", ns) }
}

macro_rules! capture_bench {
    ($label:expr, |$p:ident| $body:expr, $min:ident) => {{
        // closure invocations for ONE concolic capture
        let runs = Cell::new(0u32);
        let $min = 350i64;
        let _ = Product::plan().query(|$p| { runs.set(runs.get() + 1); $body });

        let t = Instant::now();
        for i in 0..CAPTURE_ITERS {
            let $min = black_box(i as i64 % 1000);
            black_box(Product::plan().query(|$p| $body));
        }
        let concolic = t.elapsed();

        let t = Instant::now();
        for i in 0..CAPTURE_ITERS {
            let $min = black_box(i as i64 % 1000);
            black_box(Product::plan().filter(q!(|$p| $body)));
        }
        let explicit = t.elapsed();

        println!(
            "| {:<28} | {:>6} | {} | {} | {:>6.1}x |",
            $label, runs.get(), per_iter(concolic, CAPTURE_ITERS), per_iter(explicit, CAPTURE_ITERS),
            concolic.as_secs_f64() / explicit.as_secs_f64()
        );
    }};
}

fn seed() -> Vec<Product> {
    (1..=200u64)
        .map(|id| Product {
            id, tenant_id: 1, name: format!("Item {id}"), category: if id % 3 == 0 { "GPU".into() } else { "Art".into() },
            available: id % 2 == 0, featured: id % 5 == 0, adult_only: false,
            tier: Tier::ALL[(id % 3) as usize], price: (id as i64 * 37) % 1000,
            discount: if id % 4 == 0 { None } else { Some((id % 50) as i64) }, tag: None,
        })
        .collect()
}

fn main() -> anyhow::Result<()> {
    let cat = "GPU";
    let d = 20i64;
    println!("\nCapture only: build a plan from a predicate, {CAPTURE_ITERS} iterations, `min` changes every call\n");
    println!("| predicate                    | closure runs per concolic capture | concolic | q! | ratio |");
    println!("| --- | --- | --- | --- | --- |");
    capture_bench!("1 comparison", |p| p.price >= min, min);
    capture_bench!("2 bools + 1 comparison", |p| p.available && !p.featured && p.price >= min, min);
    capture_bench!(
        "2 bools + 3 comparisons",
        |p| p.available && !p.featured && p.price >= min && p.category == cat && p.discount != Some(d),
        min
    );
    capture_bench!(
        "2 bools + enum + 3 comparisons",
        |p| p.available && !p.featured && p.price >= min && p.category == cat && p.discount != Some(d)
            && matches!(p.tier, Tier::Vip | Tier::Standard),
        min
    );
    capture_bench!(
        "or-heavy, 4 comparisons",
        |p| (p.price >= min || p.category == cat) && (p.discount != Some(d) || p.price < 900) && p.available,
        min
    );

    let seed = seed();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    println!("\nEnd to end: capture + lower + cached SQL + execute on in-memory SQLite (200 rows), {E2E_ITERS} iterations\n");
    println!("| predicate | concolic | q! | ratio |");
    println!("| --- | --- | --- | --- |");
    rt.block_on(async {
        let mut check = 0usize;
        let t = Instant::now();
        for i in 0..E2E_ITERS {
            let min = black_box(i as i64 % 1000);
            let n: usize = db.query(|p| p.available && !p.featured && p.price >= min && p.category == cat).await?;
            check += n;
        }
        let concolic = t.elapsed();
        let mut check_q = 0usize;
        let t = Instant::now();
        for i in 0..E2E_ITERS {
            let min = black_box(i as i64 % 1000);
            let n: usize = db.filter(q!(|p| p.available && !p.featured && p.price >= min && p.category == cat)).await?;
            check_q += n;
        }
        let explicit = t.elapsed();
        assert_eq!(check, check_q, "both frontends must count the same rows");
        println!(
            "| count, 2 bools + 2 comparisons | {} | {} | {:.2}x |",
            per_iter(concolic, E2E_ITERS), per_iter(explicit, E2E_ITERS),
            concolic.as_secs_f64() / explicit.as_secs_f64()
        );
        anyhow::Ok(())
    })?;
    Ok(())
}
