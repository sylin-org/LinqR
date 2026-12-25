use linqr::prelude::*;
use std::collections::BTreeMap;

/// Intentionally derives NO `Clone`, proving zero-copy `.pairs()` and `.distinct()` need only `Queryable`.
#[derive(Queryable, Debug, PartialEq)]
struct LedgerAccount {
    id: u64,
    tenant_id: u64,
    region: String,
    label: String,
}

#[derive(Queryable, Debug, PartialEq)]
struct LedgerEntry {
    id: u64,
    account_id: u64,
    tenant_id: u64,
    memo: String,
    unit_price: Decimal,
    quantity: Decimal,
    fee: Option<Decimal>,
}

#[derive(Projection, Debug, PartialEq, Eq)]
struct RegionRollup {
    region: String,
    entries: u64,
    net_total: Decimal,
}

#[test]
fn decimal_normalization_ordering_ordered_bytes_and_checked_math() {
    let a = Decimal::new(1250, 2);
    let b = Decimal::new(125, 1);
    let c: Decimal = "12.5000".parse().unwrap();
    let neg_zero = Decimal::try_new(0, 18).unwrap();
    let neg_zero_str: Decimal = "-0.000".parse().unwrap();

    assert_eq!(a, b);
    assert_eq!(a, c);
    assert_eq!(a.to_string(), "12.5");
    assert_eq!(neg_zero, Decimal::ZERO);
    assert_eq!(neg_zero_str, Decimal::ZERO);
    assert_eq!(a.to_ordered_bytes(), b.to_ordered_bytes());

    let samples: Vec<Decimal> = [
        "-79228162514264337593543950335",
        "-1000.25",
        "-0.0000000000000000000000000001",
        "0",
        "0.0000000000000000000000000001",
        "0.05",
        "1.99",
        "12.5",
        "1000.25",
        "79228162514264337593543950335",
    ]
    .into_iter()
    .map(|s| s.parse().unwrap())
    .collect();

    for w in samples.windows(2) {
        assert!(w[0] < w[1], "{} < {}", w[0], w[1]);
        assert!(
            w[0].to_ordered_bytes() < w[1].to_ordered_bytes(),
            "ordered bytes mismatch for {} vs {}",
            w[0],
            w[1]
        );
    }
    for &d in &samples {
        let round = Decimal::from_ordered_bytes(d.to_ordered_bytes()).unwrap();
        assert_eq!(round, d);
    }

    assert_eq!(
        Decimal::new(1999, 2).checked_mul(Decimal::from(3)),
        Some(Decimal::new(5997, 2))
    );
    assert_eq!(
        Decimal::new(125, 2).checked_mul(Decimal::new(4, 2)),
        Some(Decimal::new(5, 2))
    );
    let max = Decimal::try_new(Decimal::MAX_MANTISSA, 0).unwrap();
    assert_eq!(max.checked_add(Decimal::ONE), None);
}

#[test]
fn decimal_division_is_exact_at_every_scale() {
    let max = Decimal::try_new(Decimal::MAX_MANTISSA, 0).unwrap();
    let scaled_max = Decimal::try_new(Decimal::MAX_MANTISSA, 28).unwrap();
    let smallest = Decimal::new(1, 28);
    for (left, right, expected) in [
        (
            Decimal::new(21, 0),
            Decimal::new(14, 0),
            Decimal::new(15, 1),
        ),
        (
            Decimal::new(-7, 2),
            Decimal::new(8, 1),
            Decimal::new(-875, 4),
        ),
        (
            Decimal::new(-7, 2),
            Decimal::new(-8, 1),
            Decimal::new(875, 4),
        ),
        (Decimal::new(2, 28), Decimal::new(2, 0), smallest),
        (smallest, smallest, Decimal::ONE),
        (
            max,
            scaled_max,
            "10000000000000000000000000000".parse().unwrap(),
        ),
        (-max, -Decimal::ONE, max),
        (Decimal::ZERO, smallest, Decimal::ZERO),
    ] {
        assert_eq!(left.checked_div(right), Some(expected));
        assert_eq!(left / right, expected);
    }

    assert_eq!(Decimal::ZERO.checked_div(Decimal::ZERO), None);
    assert_eq!(Decimal::ONE.checked_div(Decimal::new(3, 0)), None);
    assert_eq!(smallest.checked_div(Decimal::new(2, 0)), None);
    assert_eq!(max.checked_div(Decimal::new(1, 1)), None);
    assert_eq!(max.checked_div(Decimal::new(2, 0)), None);
}

#[derive(Queryable)]
struct DecimalRatio {
    numerator: Decimal,
    denominator: Decimal,
}

#[test]
fn decimal_division_frontends_agree_on_values_and_errors() {
    let two = Decimal::new(2, 0);
    let max = Decimal::try_new(Decimal::MAX_MANTISSA, 0).unwrap();
    for (numerator, denominator, expected) in [
        (
            Decimal::new(21, 0),
            Decimal::new(14, 0),
            Ok(Decimal::new(15, 1)),
        ),
        (Decimal::ZERO, Decimal::ZERO, Err(EvalError::DivisionByZero)),
        (
            Decimal::ONE,
            Decimal::new(3, 0),
            Err(EvalError::InexactDivision),
        ),
        (Decimal::new(1, 28), two, Err(EvalError::InexactDivision)),
        (
            max - Decimal::ONE,
            Decimal::new(3, 0),
            Err(EvalError::InexactDivision),
        ),
        (max, two, Err(EvalError::ArithmeticOverflow)),
        (max, Decimal::new(1, 1), Err(EvalError::ArithmeticOverflow)),
    ] {
        let ratios = vec![DecimalRatio {
            numerator,
            denominator,
        }];
        assert_eq!(ratios.sum(|r| r.numerator / r.denominator), expected);
        assert_eq!(ratios.sum(q!(|r| r.numerator / r.denominator)), expected);
        assert_eq!(ratios.sum(|r| numerator / r.denominator), expected);
        assert_eq!(ratios.sum(q!(|r| numerator / r.denominator)), expected);
        assert_eq!(ratios.sum(|r| r.numerator / denominator), expected);
        assert_eq!(ratios.sum(q!(|r| r.numerator / denominator)), expected);
    }
}

#[test]
fn checked_integer_division_is_evaluated_even_at_a_trivial_comparison_bound() {
    let inputs = vec![(1_i64, 0_i64)];
    assert_eq!(
        inputs.query(|p| p.0 / p.1 > i64::MAX).count(),
        Err(EvalError::DivisionByZero)
    );
    assert_eq!(
        inputs.query(q!(|p| 1 / p.1 <= i64::MAX)).count(),
        Err(EvalError::DivisionByZero)
    );
}

#[test]
fn explicit_query_translates_decimal_division_with_a_field_divisor() {
    let ratios = vec![DecimalRatio {
        numerator: Decimal::new(21, 0),
        denominator: Decimal::new(14, 0),
    }];
    let one_and_a_half = Decimal::new(15, 1);
    assert_eq!(
        ratios
            .query(q!(|r| r.numerator / r.denominator == one_and_a_half))
            .sum(q!(|r| r.numerator / r.denominator)),
        Ok(one_and_a_half),
    );
}

#[test]
fn joined_streams_feed_group_by_aggregate_distinct_watch_paging_and_zero_copy_pairs() {
    let accounts = vec![
        LedgerAccount {
            id: 1,
            tenant_id: 10,
            region: "NA".into(),
            label: "Core Revenue".into(),
        },
        LedgerAccount {
            id: 2,
            tenant_id: 10,
            region: "EU".into(),
            label: "Cloud Ops".into(),
        },
        LedgerAccount {
            id: 3,
            tenant_id: 20,
            region: "NA".into(),
            label: "Other Tenant Revenue".into(),
        },
    ];
    let entries = vec![
        LedgerEntry {
            id: 101,
            account_id: 1,
            tenant_id: 10,
            memo: "annual renewal [VIP]".into(),
            unit_price: Decimal::new(12550, 2), // 125.50
            quantity: Decimal::from(2),         // -> 251.00
            fee: Some(Decimal::new(150, 2)),    // - 1.50 = 249.50
        },
        LedgerEntry {
            id: 102,
            account_id: 1,
            tenant_id: 10,
            memo: "seat expansion [VIP]".into(),
            unit_price: Decimal::new(5025, 2), // 50.25
            quantity: Decimal::from(4),        // -> 201.00
            fee: None,                         // - 0 = 201.00
        },
        LedgerEntry {
            id: 103,
            account_id: 2,
            tenant_id: 10,
            memo: "eu storage [STD]".into(),
            unit_price: Decimal::new(1000, 2), // 10.00
            quantity: Decimal::new(25, 1),     // 2.5 -> 25.00
            fee: Some(Decimal::new(50, 2)),    // - 0.50 = 24.50
        },
        LedgerEntry {
            id: 104,
            account_id: 3,
            tenant_id: 20,
            memo: "other tenant [VIP]".into(),
            unit_price: Decimal::from(999),
            quantity: Decimal::from(1),
            fee: None,
        },
    ];

    // 1. `.contains(..)` in both frontends + `.distinct()`:
    let vip_count_c = entries.query(|e| e.memo.contains("[VIP]")).count().unwrap();
    let vip_count_q = entries
        .query(q!(|e| e.memo.contains("[VIP]")))
        .count()
        .unwrap();
    assert_eq!((vip_count_c, vip_count_q), (3, 3));

    let distinct_regions: Vec<String> = accounts
        .select(|a| a.region)
        .distinct()
        .order_by(|r| *r)
        .all()
        .unwrap();
    assert_eq!(distinct_regions, vec!["EU".to_owned(), "NA".to_owned()]);

    // 2. Zero-copy `.pairs()` on non-Clone entities with sealed `Scoped` handles:
    let t10_accounts = (&accounts[..]).scoped(|a| a.tenant_id == 10);
    let t10_entries = (&entries[..]).scoped(q!(|e| e.tenant_id == 10));
    let zero_copy_pairs = t10_accounts
        .clone()
        .join(t10_entries.clone().on(|a, e| a.id == e.account_id))
        .query(|_, e| e.memo.contains("[VIP]"))
        .pairs()
        .unwrap();
    assert_eq!(zero_copy_pairs.len(), 2);
    assert!(std::ptr::eq(zero_copy_pairs[0].0, &accounts[0]));
    assert!(std::ptr::eq(zero_copy_pairs[0].1, &entries[0]));
    assert!(std::ptr::eq(zero_copy_pairs[1].1, &entries[1]));

    // 3. Join -> `.select(..)` -> `.group_by(..)` -> `RegionRollupProj` -> `.order_by(..)`!
    let rollups: Vec<RegionRollup> = t10_accounts
        .clone()
        .join(t10_entries.clone().on(|a, e| a.id == e.account_id))
        .select(|a, e| {
            (
                a.region,
                e.unit_price * e.quantity - e.fee.unwrap_or(Decimal::ZERO),
            )
        })
        .group_by(|r| r.0)
        .select(|g| RegionRollupProj {
            region: g.key(),
            entries: g.count(),
            net_total: g.1.sum(),
        })
        .order_by(|r| r.region)
        .all()
        .unwrap();

    assert_eq!(
        rollups,
        vec![
            RegionRollup {
                region: "EU".into(),
                entries: 1,
                net_total: Decimal::new(245, 1), // 24.5
            },
            RegionRollup {
                region: "NA".into(),
                entries: 2,
                net_total: Decimal::new(4505, 1), // 249.50 + 201.00 = 450.5
            },
        ]
    );

    // 4. Join -> `.select(..)` -> `.aggregate(..)` + `.paging()` + `BTreeMap`:
    let summary = t10_accounts
        .clone()
        .join(t10_entries.clone().on(|a, e| a.id == e.account_id))
        .select(|_, e| e.unit_price * e.quantity)
        .aggregate(|g| (g.count(), g.sum(), g.min(), g.max()))
        .unwrap();
    assert_eq!(
        summary,
        (
            3,
            Decimal::from(477), // 251 + 201 + 25
            Some(Decimal::from(25)),
            Some(Decimal::from(251)),
        )
    );

    let map: BTreeMap<String, Decimal> = t10_accounts
        .join(t10_entries.on(|a, e| a.id == e.account_id))
        .select(|a, e| (a.region, e.unit_price * e.quantity))
        .group_by(|r| r.0)
        .select(|g| (g.key(), g.1.sum()))
        .collect()
        .unwrap();
    assert_eq!(
        map,
        BTreeMap::from([
            ("EU".to_owned(), Decimal::from(25)),
            ("NA".to_owned(), Decimal::from(452)),
        ])
    );
}

#[cfg(feature = "rust_decimal")]
#[test]
fn rust_decimal_feature_round_trips_and_sums_checked() {
    use rust_decimal::Decimal as Rd;

    #[derive(Queryable)]
    struct Invoice {
        id: u64,
        subtotal: Rd,
        tax: Rd,
    }

    let rows = vec![
        Invoice {
            id: 1,
            subtotal: Rd::new(10025, 2),
            tax: Rd::new(825, 2),
        },
        Invoice {
            id: 2,
            subtotal: Rd::new(5000, 2),
            tax: Rd::new(400, 2),
        },
    ];

    let total = rows
        .query(q!(|i| i.subtotal >= Rd::new(5000, 2)))
        .sum(|i| i.subtotal + i.tax)
        .unwrap();
    assert_eq!(total, Rd::new(16250, 2));
}
