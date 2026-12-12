use linqr::prelude::*;
use linqr_rules::{Policy, RuleSeverity, Validate};
use std::hint::black_box;
use std::time::Instant;

#[derive(Queryable)]
struct Order {
    total: i64,
    paid: bool,
}

fn sample(mut f: impl FnMut()) -> f64 {
    let mut elapsed = [0.0; 7];
    for current in &mut elapsed {
        let start = Instant::now();
        for _ in 0..1_000 {
            f();
        }
        *current = start.elapsed().as_secs_f64() * 1_000.0;
    }
    elapsed.sort_by(f64::total_cmp);
    elapsed[3]
}

fn main() {
    let rows: Vec<_> = (0..100_000)
        .map(|i| Order {
            total: i + 1,
            paid: true,
        })
        .collect();
    let policy = Policy::new()
        .with_rule(
            "paid",
            RuleSeverity::Must,
            "Paid",
            Order::plan().query(|order| order.paid),
        )
        .unwrap()
        .with_rule(
            "total",
            RuleSeverity::Must,
            "Positive total",
            Order::plan().query(|order| order.total > 0),
        )
        .unwrap();
    let compliant = policy.compliant_plan();
    assert!(rows.as_slice().validate(&policy).is_ok());
    assert_eq!(rows.apply(&compliant).count().unwrap(), rows.len());

    let native = sample(|| {
        assert!(black_box(&rows).iter().all(|row| row.paid && row.total > 0));
    });
    let selection = sample(|| {
        assert_eq!(black_box(&rows).apply(&compliant).count().unwrap(), rows.len());
    });
    let validation = sample(|| {
        assert!(black_box(rows.as_slice()).validate(&policy).is_ok());
    });
    println!("100,000 accepted rows, median us/call");
    println!(
        "native all: {native:.3}; LinqR count: {selection:.3}; policy validate: {validation:.3}"
    );
}
