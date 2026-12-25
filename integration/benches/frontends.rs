//! Benchmark: concolic `.query(|p| ..)` vs explicit `.query(q!(|p| ..))`, same plan type.
//! Run: cargo bench -p linqr-integration --bench frontends
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;
use std::cell::Cell;
use std::hint::black_box;
use std::time::{Duration, Instant};

const CAPTURE_ITERS: u32 = 100_000;
const E2E_ITERS: u32 = 20_000;

fn per_iter(total: Duration, iters: u32) -> String {
    let ns = total.as_nanos() as f64 / iters as f64;
    if ns >= 1000.0 {
        format!("{:>8.2} us", ns / 1000.0)
    } else {
        format!("{:>8.0} ns", ns)
    }
}

#[derive(Queryable)]
struct Flags {
    b0: bool,
    b1: bool,
    b2: bool,
    b3: bool,
    b4: bool,
    b5: bool,
    b6: bool,
    b7: bool,
    b8: bool,
    b9: bool,
    b10: bool,
    b11: bool,
    price: i64,
}

macro_rules! capture_bench {
    ($label:expr, |$p:ident| $body:expr, $min:ident) => {
        capture_bench!(Product, $label, |$p| $body, $min)
    };
    ($row:ty, $label:expr, |$p:ident| $body:expr, $min:ident) => {{
        // closure invocations for one concolic capture
        let runs = Cell::new(0u32);
        let $min = 350i64;
        <$row>::plan()
            .try_query(|$p| {
                runs.set(runs.get() + 1);
                $body
            })
            .unwrap();
        <$row>::plan().try_query(q!(|$p| $body)).unwrap();

        let t = Instant::now();
        for i in 0..CAPTURE_ITERS {
            let $min = black_box(i as i64 % 1000);
            black_box(<$row>::plan().query(|$p| $body));
        }
        let concolic = t.elapsed();

        let t = Instant::now();
        for i in 0..CAPTURE_ITERS {
            let $min = black_box(i as i64 % 1000);
            black_box(<$row>::plan().query(q!(|$p| $body)));
        }
        let explicit = t.elapsed();

        println!(
            "| {:<28} | {:>6} | {} | {} | {:>6.1}x |",
            $label,
            runs.get(),
            per_iter(concolic, CAPTURE_ITERS),
            per_iter(explicit, CAPTURE_ITERS),
            concolic.as_secs_f64() / explicit.as_secs_f64()
        );
    }};
}

fn seed() -> Vec<Product> {
    (1..=200u64)
        .map(|id| Product {
            id,
            tenant_id: 1,
            name: format!("Item {id}"),
            category: if id % 3 == 0 {
                "GPU".into()
            } else {
                "Art".into()
            },
            available: id % 2 == 0,
            featured: id % 5 == 0,
            adult_only: false,
            tier: Tier::ALL[(id % 3) as usize],
            price: (id as i64 * 37) % 1000,
            discount: if id % 4 == 0 {
                None
            } else {
                Some((id % 50) as i64)
            },
            tag: None,
        })
        .collect()
}

fn main() -> anyhow::Result<()> {
    let cat = "GPU";
    let d = 20i64;
    println!(
        "\nCapture only: build a plan from a predicate, {CAPTURE_ITERS} iterations, varying `min` for comparisons\n"
    );
    println!(
        "| predicate                    | closure runs per concolic capture | concolic | q! | ratio |"
    );
    println!("| --- | --- | --- | --- | --- |");
    capture_bench!("1 native flag", |p| p.available, _min);
    capture_bench!("1 comparison", |p| p.price >= min, min);
    capture_bench!(
        "2 bools + 1 comparison",
        |p| p.available && !p.featured && p.price >= min,
        min
    );
    capture_bench!(
        "2 bools + 3 comparisons",
        |p| p.available
            && !p.featured
            && p.price >= min
            && p.category == cat
            && p.discount != Some(d),
        min
    );
    capture_bench!(
        "enum alternatives with OR",
        |p| p.available
            && !p.featured
            && p.price >= min
            && p.category == cat
            && p.discount != Some(d)
            && (p.tier == Tier::Vip || p.tier == Tier::Standard),
        min
    );
    capture_bench!(
        "enum alternatives with is_in",
        |p| p.available
            && !p.featured
            && p.price >= min
            && p.category == cat
            && p.discount != Some(d)
            && p.tier.is_in([Tier::Vip, Tier::Standard]),
        min
    );
    capture_bench!(
        "or-heavy, 4 comparisons",
        |p| (p.price >= min || p.category == cat)
            && (p.discount != Some(d) || p.price < 900)
            && p.available,
        min
    );

    capture_bench!(Flags, "12 flags, first only", |p| p.b0, _min);
    capture_bench!(Flags, "12 flags, last only", |p| p.b11, _min);
    capture_bench!(Flags, "12 flags, none read", |p| p.price >= min, min);
    capture_bench!(
        Flags,
        "12 flags, last read",
        |p| p.b11 && p.price >= min,
        min
    );
    capture_bench!(
        Flags,
        "12 flags, reverse pair",
        |p| p.b11 && !p.b0 && p.price >= min,
        min
    );
    capture_bench!(
        Flags,
        "12 flags, all AND",
        |p| p.b11
            && p.b10
            && p.b9
            && p.b8
            && p.b7
            && p.b6
            && p.b5
            && p.b4
            && p.b3
            && p.b2
            && p.b1
            && p.b0
            && p.price >= min,
        min
    );

    // Sort keys and a projection with a `match`.
    macro_rules! stage_bench {
        ($label:expr, $method:ident, |$p:ident| $body:expr) => {{
            let t = Instant::now();
            for _ in 0..CAPTURE_ITERS {
                black_box(Product::plan().$method(|$p| $body));
            }
            let concolic = t.elapsed();
            let t = Instant::now();
            for _ in 0..CAPTURE_ITERS {
                black_box(Product::plan().$method(q!(|$p| $body)));
            }
            let explicit = t.elapsed();
            println!(
                "| {:<28} | {:>6} | {} | {} | {:>6.1}x |",
                $label,
                "",
                per_iter(concolic, CAPTURE_ITERS),
                per_iter(explicit, CAPTURE_ITERS),
                concolic.as_secs_f64() / explicit.as_secs_f64()
            );
        }};
    }
    stage_bench!("sum, one field", sum, |p| p.price);
    static EMPTY: Vec<Product> = Vec::new();
    fn db_less() -> &'static Vec<Product> {
        &EMPTY
    }
    stage_bench!("order_by, 3 keys", order_by, |p| (
        p.category,
        (p.price, SortDir::Desc),
        p.id
    ));
    // An enum column and a native flag as sort keys.
    stage_bench!("order_by, enum + bool + id", order_by, |p| (
        (p.tier, SortDir::Desc),
        p.featured,
        p.id
    ));
    {
        let t = Instant::now();
        for _ in 0..CAPTURE_ITERS {
            let q = db_less().select(|p| {
                (
                    p.id,
                    if p.tier == Tier::Clearance {
                        p.price / 2
                    } else if p.tier == Tier::Vip && p.featured {
                        p.price - 50
                    } else {
                        p.price
                    },
                )
            });
            black_box(q.plan().stages().len());
        }
        let concolic = t.elapsed();
        let t = Instant::now();
        for _ in 0..CAPTURE_ITERS {
            let q = db_less().select(q!(|p| {
                (
                    p.id,
                    match p.tier {
                        Tier::Clearance => p.price / 2,
                        Tier::Vip if p.featured => p.price - 50,
                        _ => p.price,
                    },
                )
            }));
            black_box(q.plan().stages().len());
        }
        let explicit = t.elapsed();
        println!(
            "| {:<28} | {:>6} | {} | {} | {:>6.1}x |",
            "select, conditional price",
            "",
            per_iter(concolic, CAPTURE_ITERS),
            per_iter(explicit, CAPTURE_ITERS),
            concolic.as_secs_f64() / explicit.as_secs_f64()
        );
    }

    let seed = seed();
    let sqlite_db = Sqlite::in_memory()?;
    let table_owned = sqlite_db.create_table::<Product>()?;
    sqlite_db.insert(&seed)?;
    let db = &table_owned;
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    println!(
        "\nEnd to end: capture + lower + cached SQL + execute on in-memory SQLite (200 rows), {E2E_ITERS} iterations\n"
    );
    println!("| predicate | concolic | q! | ratio |");
    println!("| --- | --- | --- | --- |");
    rt.block_on(async {
        let mut check = 0usize;
        let t = Instant::now();
        for i in 0..E2E_ITERS {
            let min = black_box(i as i64 % 1000);
            let n = db
                .query(|p| p.available && !p.featured && p.price >= min && p.category == cat)
                .count()
                .await?;
            check += n;
        }
        let concolic = t.elapsed();
        let mut check_q = 0usize;
        let t = Instant::now();
        for i in 0..E2E_ITERS {
            let min = black_box(i as i64 % 1000);
            let n = db
                .query(q!(|p| p.available
                    && !p.featured
                    && p.price >= min
                    && p.category == cat))
                .count()
                .await?;
            check_q += n;
        }
        let explicit = t.elapsed();
        assert_eq!(check, check_q, "both frontends must count the same rows");
        println!(
            "| count, 2 bools + 2 comparisons | {} | {} | {:.2}x |",
            per_iter(concolic, E2E_ITERS),
            per_iter(explicit, E2E_ITERS),
            concolic.as_secs_f64() / explicit.as_secs_f64()
        );
        anyhow::Ok(())
    })?;

    // The same query on the document-tree provider (200 nested JSON documents).
    let jsondoc_db = JsonDoc::new();
    jsondoc_db.replace(&seed)?;
    let docs_owned = jsondoc_db.collection::<Product>();
    let docs = &docs_owned;
    println!(
        "\nEnd to end: capture + lower + cached pipeline + execute on the document provider (200 documents), {E2E_ITERS} iterations\n"
    );
    println!("| predicate | concolic | q! | ratio |");
    println!("| --- | --- | --- | --- |");
    let (mut check, mut check_q) = (0usize, 0usize);
    let t = Instant::now();
    for i in 0..E2E_ITERS {
        let min = black_box(i as i64 % 1000);
        check += docs
            .query(|p| p.available && !p.featured && p.price >= min && p.category == cat)
            .count()?;
    }
    let concolic = t.elapsed();
    let t = Instant::now();
    for i in 0..E2E_ITERS {
        let min = black_box(i as i64 % 1000);
        check_q += docs
            .query(q!(|p| p.available
                && !p.featured
                && p.price >= min
                && p.category == cat))
            .count()?;
    }
    let explicit = t.elapsed();
    assert_eq!(
        check, check_q,
        "both frontends must count the same documents"
    );
    println!(
        "| count, 2 bools + 2 comparisons | {} | {} | {:.2}x |",
        per_iter(concolic, E2E_ITERS),
        per_iter(explicit, E2E_ITERS),
        concolic.as_secs_f64() / explicit.as_secs_f64()
    );
    Ok(())
}
