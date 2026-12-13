use linqr::ir::EvalError;
use linqr::prelude::*;
use std::str::FromStr;

// ============================================================================
// Shared domain types for Step 3 tests
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct Order {
    tenant: u64,
    id: u64,
    paid: bool,
    total: i64,
}

#[derive(Queryable, Debug, PartialEq)]
struct Line {
    tenant: u64,
    order_id: u64,
    qty: i64,
    price: i64,
}

#[derive(Queryable, Debug, PartialEq)]
struct Refund {
    tenant: u64,
    order_id: u64,
    cents: i64,
}

#[rules]
#[allow(dead_code)]
impl Order {
    pub fn is_settled(&self) -> bool {
        self.paid && self.total > 0
    }
}

#[rules]
#[allow(dead_code)]
impl Line {
    pub fn subtotal(&self) -> i64 {
        self.qty * self.price
    }
}

const ORDER_LINES: Rel<Order, Line> =
    Rel::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);

impl RelatedTo<Refund> for Order {
    const REL: Rel<Self, Refund> = Rel::new(|o, r| o.tenant == r.tenant && o.id == r.order_id);
}

fn sample_orders() -> Vec<Order> {
    vec![
        Order { tenant: 1, id: 10, paid: true, total: 500 },
        Order { tenant: 1, id: 20, paid: false, total: 120 },
        Order { tenant: 1, id: 30, paid: true, total: 0 },
        Order { tenant: 2, id: 10, paid: true, total: 900 },
    ]
}

fn sample_lines() -> Vec<Line> {
    vec![
        Line { tenant: 1, order_id: 10, qty: 2, price: 30 },  // sub 60
        Line { tenant: 1, order_id: 10, qty: 5, price: 20 },  // sub 100
        Line { tenant: 1, order_id: 20, qty: 1, price: 40 },  // sub 40
        Line { tenant: 2, order_id: 10, qty: 3, price: 25 },  // sub 75 (tenant 2!)
    ]
}

fn sample_refunds() -> Vec<Refund> {
    vec![
        Refund { tenant: 1, order_id: 10, cents: 50 },
        Refund { tenant: 2, order_id: 10, cents: 250 },
    ]
}

// ============================================================================
// 1. Associative i128 / u128 integer .sum() (A4)
// ============================================================================

#[derive(Queryable, Debug)]
struct SignedEntry {
    seq: i64,
    bucket: u64,
    amount: i64,
}

#[derive(Queryable, Debug)]
struct UnsignedEntry {
    amount: u64,
}

#[derive(Queryable, Debug)]
struct SumBucket {
    id: u64,
}

#[test]
fn associative_integer_sum_is_order_independent_and_checks_final_bounds() {
    let entries = vec![
        SignedEntry { seq: 1, bucket: 1, amount: i64::MAX },
        SignedEntry { seq: 2, bucket: 1, amount: 1 },
        SignedEntry { seq: 3, bucket: 1, amount: -1 },
    ];
    let buckets = vec![SumBucket { id: 1 }];

    // `[i64::MAX, 1, -1]` sums to `Ok(i64::MAX)` in both Asc and Desc orders.
    assert_eq!(entries.order_by(|r| r.seq).sum(|r| r.amount).run(), Ok(i64::MAX));
    assert_eq!(entries.order_by(|r| r.seq.desc()).sum(|r| r.amount).run(), Ok(i64::MAX));

    assert_eq!(
        entries.order_by(|r| r.seq).summarize(|g| (g.count(), g.sum(|r| r.amount))).run(),
        Ok((3, i64::MAX))
    );
    assert_eq!(
        entries
            .order_by(|r| r.seq.desc())
            .summarize(|g| (g.count(), g.sum(|r| r.amount)))
            .run(),
        Ok((3, i64::MAX))
    );

    assert_eq!(
        entries
            .order_by(|r| r.seq)
            .group_by(|r| r.bucket)
            .select(|g| (g.key, g.sum(|r| r.amount)))
            .all()
            .run(),
        Ok(vec![(1, i64::MAX)])
    );
    assert_eq!(
        entries
            .order_by(|r| r.seq.desc())
            .group_by(|r| r.bucket)
            .select(|g| (g.key, g.sum(|r| r.amount)))
            .all()
            .run(),
        Ok(vec![(1, i64::MAX)])
    );

    assert_eq!(
        buckets
            .join(entries.order_by(|r| r.seq).on(|b, r| b.id == r.bucket))
            .sum(|_, r| r.amount)
            .run(),
        Ok(i64::MAX)
    );
    assert_eq!(
        buckets
            .join(entries.order_by(|r| r.seq.desc()).on(|b, r| b.id == r.bucket))
            .sum(|_, r| r.amount)
            .run(),
        Ok(i64::MAX)
    );

    // Final sum exceeding i64::MAX or u64::MAX fails with ArithmeticOverflow.
    let signed_overflow = vec![
        SignedEntry { seq: 1, bucket: 1, amount: i64::MAX },
        SignedEntry { seq: 2, bucket: 1, amount: 1 },
    ];
    assert_eq!(signed_overflow.sum(|r| r.amount).run(), Err(EvalError::ArithmeticOverflow));
    assert_eq!(
        signed_overflow.summarize(|g| (g.count(), g.sum(|r| r.amount))).run(),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        signed_overflow
            .group_by(|r| r.bucket)
            .select(|g| (g.key, g.sum(|r| r.amount)))
            .all()
            .run(),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        buckets
            .join(signed_overflow.on(|b, r| b.id == r.bucket))
            .sum(|_, r| r.amount)
            .run(),
        Err(EvalError::ArithmeticOverflow)
    );

    let unsigned_overflow = vec![
        UnsignedEntry { amount: u64::MAX },
        UnsignedEntry { amount: 1 },
    ];
    assert_eq!(unsigned_overflow.sum(|r| r.amount).run(), Err(EvalError::ArithmeticOverflow));
    assert_eq!(
        unsigned_overflow.summarize(|g| (g.count(), g.sum(|r| r.amount))).run(),
        Err(EvalError::ArithmeticOverflow)
    );
}

// ============================================================================
// 2. Composite join keys & Flat inner_join, has, lacks (A5, DX3)
// ============================================================================

#[test]
fn composite_join_keys_isolate_tenants_across_inner_join_has_lacks_and_qualified_with() {
    let orders = sample_orders();
    let lines = sample_lines();

    let joined = orders
        .inner_join(&lines, |o, l| o.tenant == l.tenant && o.id == l.order_id)
        .select(|o, l| (o.tenant, o.id, l.qty))
        .all()
        .run()
        .unwrap();
    assert_eq!(joined, vec![(1, 10, 2), (1, 10, 5), (1, 20, 1), (2, 10, 3)]);

    // Order (1, 30) has no lines; Order (2, 10) must NOT match tenant 1's lines.
    let with_lines = orders
        .has(&lines, |o, l| o.tenant == l.tenant && o.id == l.order_id)
        .select(|o| (o.tenant, o.id))
        .all()
        .run()
        .unwrap();
    assert_eq!(with_lines, vec![(1, 10), (1, 20), (2, 10)]);

    let without_lines = orders
        .lacks(&lines, |o, l| o.tenant == l.tenant && o.id == l.order_id)
        .select(|o| (o.tenant, o.id))
        .all()
        .run()
        .unwrap();
    assert_eq!(without_lines, vec![(1, 30)]);

    // Only tenant 1 order 10 has at least 2 lines in its own tenant.
    let multi_line = orders
        .with(
            lines
                .having(|m| m.at_least(2))
                .on(|o, l| o.tenant == l.tenant && o.id == l.order_id),
        )
        .select(|o| (o.tenant, o.id))
        .all()
        .run()
        .unwrap();
    assert_eq!(multi_line, vec![(1, 10)]);
}

// ============================================================================
// 3. Null-safe left_join (A5)
// ============================================================================

#[test]
fn left_join_returns_option_pairs_and_matches_null_safe_predicates_in_both_frontends() {
    let orders = sample_orders();
    let refunds = sample_refunds();

    let pairs: Vec<(&Order, Option<&Refund>)> = orders
        .left_join(&refunds, |o, r| o.tenant == r.tenant && o.id == r.order_id)
        .pairs()
        .run()
        .unwrap();
    assert_eq!(
        pairs,
        vec![
            (&orders[0], Some(&refunds[0])),
            (&orders[1], None),
            (&orders[2], None),
            (&orders[3], Some(&refunds[1])),
        ]
    );

    let plain = orders
        .left_join(&refunds, |o, r| o.tenant == r.tenant && o.id == r.order_id)
        .query(|_, r| r.is_none() || r.cents < Some(100))
        .select(|o, r| (o.id, r.cents))
        .all()
        .run()
        .unwrap();
    let explicit = orders
        .left_join(&refunds, q!(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .query(q!(|_, r| r.is_none() || r.cents < Some(100)))
        .select(q!(|o, r| (o.id, r.cents)))
        .all()
        .run()
        .unwrap();

    assert_eq!(plain, explicit);
    assert_eq!(plain, vec![(10, Some(50)), (20, None), (30, None)]);
}

// ============================================================================
// 4. Multi-binding q!(|a, b| ...) with #[rules] on both bindings (A5)
// ============================================================================

#[test]
fn multi_binding_q_and_unadorned_closures_share_rules_on_both_join_sides() {
    let orders = sample_orders();
    let lines = sample_lines();
    let min_sub = 70_i64;

    let via_q = orders
        .inner_join(&lines, q!(|o, l| o.tenant == l.tenant && o.id == l.order_id))
        .query(q!(|o, l| o.is_settled() && l.subtotal() >= min_sub))
        .select(q!(|o, l| (o.id, l.subtotal())))
        .all()
        .run()
        .unwrap();

    let via_plain = orders
        .inner_join(&lines, |o, l| o.tenant == l.tenant && o.id == l.order_id)
        .query(|o, l| o.is_settled() && l.subtotal() >= min_sub)
        .select(|o, l| (o.id, l.subtotal()))
        .all()
        .run()
        .unwrap();

    assert_eq!(via_q, via_plain);
    assert_eq!(via_q, vec![(10, 100), (10, 75)]);
}

// ============================================================================
// 5. Declared Rel<A, B> & RelatedTo<B> (DX3)
// ============================================================================

#[test]
fn declared_rel_and_related_to_compose_joins_and_semi_joins() {
    let orders = sample_orders();
    let lines = sample_lines();
    let refunds = sample_refunds();

    let via_rel = orders
        .join(lines.via(ORDER_LINES))
        .select(|o, l| (o.tenant, o.id, l.qty))
        .all()
        .run()
        .unwrap();
    assert_eq!(via_rel, vec![(1, 10, 2), (1, 10, 5), (1, 20, 1), (2, 10, 3)]);

    let refunded = orders
        .has_rel(&refunds)
        .select(|o| (o.tenant, o.id))
        .all()
        .run()
        .unwrap();
    assert_eq!(refunded, vec![(1, 10), (2, 10)]);

    let unrefunded = orders
        .lacks_rel(&refunds)
        .select(|o| (o.tenant, o.id))
        .all()
        .run()
        .unwrap();
    assert_eq!(unrefunded, vec![(1, 20), (1, 30)]);
}

// ============================================================================
// 6. Dynamic ScalarRow projection & needed_fields column pruning (S2, A5)
// ============================================================================

#[test]
fn dynamic_scalar_row_projection_prunes_unused_columns() {
    let orders = sample_orders();
    let dyn_plan = Order::plan()
        .query(|o| o.paid)
        .select_fields(&[Order::F_ID, Order::F_TOTAL])
        .unwrap();

    assert_eq!(
        dyn_plan.needed_fields(true),
        vec![Order::F_ID, Order::F_PAID, Order::F_TOTAL]
    );
    assert!(!dyn_plan.needed_fields(true).contains(&Order::F_TENANT));

    let rows_out: Vec<ScalarRow> = orders.apply(&dyn_plan).all().run().unwrap();
    assert_eq!(rows_out.len(), 3);
    for row in &rows_out {
        assert_eq!(row.len(), 2);
    }
    assert_eq!(rows_out[0][0], Scalar::U64(10));
    assert_eq!(rows_out[0][1], Scalar::I64(500));
    assert_eq!(rows_out[1][0], Scalar::U64(30));
    assert_eq!(rows_out[1][1], Scalar::I64(0));
    assert_eq!(rows_out[2][0], Scalar::U64(10));
    assert_eq!(rows_out[2][1], Scalar::I64(900));
}

// ============================================================================
// 7. Stateless keyset pagination .seek_after(cursor, limit) (S1)
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct RankedItem {
    #[linqr(key)]
    id: u64,
    score: Option<i64>,
}

#[test]
fn stateless_keyset_seek_after_handles_nullable_ties_projections_and_tampered_cursors() {
    // Deliberately unsorted input with non-unique nullable scores and distinct ids.
    let rows = vec![
        RankedItem { id: 10, score: None },
        RankedItem { id: 5, score: Some(20) },
        RankedItem { id: 2, score: Some(20) },
        RankedItem { id: 8, score: Some(20) },
        RankedItem { id: 3, score: Some(15) },
        RankedItem { id: 9, score: Some(10) },
        RankedItem { id: 1, score: Some(10) },
        RankedItem { id: 7, score: Some(5) },
        RankedItem { id: 4, score: None },
        RankedItem { id: 6, score: Some(1) },
    ];

    // Expected order for `.order_by(|r| r.score.desc())` with tie-break on `id` asc and None last:
    let expected_desc = vec![
        (2, Some(20)),
        (5, Some(20)),
        (8, Some(20)),
        (3, Some(15)),
        (1, Some(10)),
        (9, Some(10)),
        (7, Some(5)),
        (6, Some(1)),
        (4, None),
        (10, None),
    ];

    let mut cursor: Option<Cursor> = None;
    let mut page_sizes = Vec::new();
    let mut visited = Vec::new();
    loop {
        let page: SeekPage<RankedItem> = rows
            .as_slice()
            .order_by(|r| r.score.desc())
            .seek_after(cursor.as_ref(), 3)
            .run()
            .unwrap();
        page_sizes.push(page.items.len());
        visited.extend(page.items.iter().map(|r| (r.id, r.score)));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(page_sizes, vec![3, 3, 3, 1]);
    assert_eq!(visited, expected_desc);

    // Ascending order places `None` first, still tie-breaking on `id` asc.
    let asc_page = rows
        .as_slice()
        .order_by(|r| r.score)
        .seek_after(None, 10)
        .run()
        .unwrap();
    let asc_pairs: Vec<(u64, Option<i64>)> = asc_page.items.iter().map(|r| (r.id, r.score)).collect();
    assert_eq!(
        asc_pairs,
        vec![
            (4, None),
            (10, None),
            (6, Some(1)),
            (7, Some(5)),
            (1, Some(10)),
            (9, Some(10)),
            (3, Some(15)),
            (2, Some(20)),
            (5, Some(20)),
            (8, Some(20)),
        ]
    );
    assert!(asc_page.next_cursor.is_none());

    // Projected seek where `score` is NOT in the projected output.
    let mut proj_cursor: Option<Cursor> = None;
    let mut proj_ids = Vec::new();
    loop {
        let page: SeekPage<u64> = rows
            .as_slice()
            .order_by(|r| r.score.desc())
            .select(|r| r.id)
            .seek_after(proj_cursor.as_ref(), 4)
            .run()
            .unwrap();
        proj_ids.extend(page.items);
        match page.next_cursor {
            Some(next) => proj_cursor = Some(next),
            None => break,
        }
    }
    let expected_ids: Vec<u64> = expected_desc.iter().map(|(id, _)| *id).collect();
    assert_eq!(proj_ids, expected_ids);

    // Tampered cursor token is rejected with SeekError::InvalidCursor.
    let tampered = Cursor::from_str("not-valid-cursor").unwrap();
    let err = rows
        .as_slice()
        .order_by(|r| r.score.desc())
        .seek_after(Some(&tampered), 3)
        .run()
        .unwrap_err();
    assert!(matches!(err, SeekError::InvalidCursor(_)));
}

#[derive(Clone, Debug, PartialEq, Eq, Queryable)]
struct DeptTicket {
    id: u64,
    department: String,
    priority: i64,
    points: i64,
    open: bool,
}

#[test]
fn seek_after_preserves_inherited_sort_keys_and_directions_across_intervening_filters() {
    let tickets = vec![
        DeptTicket { id: 1, department: "ops".into(), priority: 10, points: 5, open: true },
        DeptTicket { id: 2, department: "eng".into(), priority: 20, points: 5, open: true },
        DeptTicket { id: 3, department: "sec".into(), priority: 30, points: 5, open: true },
        DeptTicket { id: 4, department: "fin".into(), priority: 10, points: 9, open: false },
    ];

    // 1. P0.3 grouped reproducer: `order_by(key)` -> `query(count > 0)` -> `order_by(count)`.
    // All 3 open departments tie on `count == 1`; inherited `r.0` tie-breaker must keep all 3 pages!
    let grouped_q = || {
        tickets
            .as_slice()
            .query(|t| t.open)
            .group_by(|t| t.department.clone())
            .select(|g| (g.key, g.count()))
            .order_by(|r| r.0.clone())
            .query(|r| r.1 > 0)
            .order_by(|r| r.1)
    };
    let expected_grouped = grouped_q().all().run().unwrap();
    assert_eq!(
        expected_grouped,
        vec![
            ("eng".to_string(), 1),
            ("ops".to_string(), 1),
            ("sec".to_string(), 1),
        ]
    );

    let mut cur = None;
    let mut paged_grouped = Vec::new();
    loop {
        let page = grouped_q().seek_after(cur.as_ref(), 1).run().unwrap();
        paged_grouped.extend(page.items);
        match page.next_cursor {
            Some(c) => cur = Some(c),
            None => break,
        }
    }
    assert_eq!(paged_grouped, expected_grouped);

    // Grouped query WITHOUT unique group-key sort must be explicitly refused:
    let non_unique_grouped = tickets
        .as_slice()
        .group_by(|t| t.department.clone())
        .select(|g| (g.key, g.count()))
        .order_by(|r| r.1)
        .seek_after(None, 1)
        .run();
    assert!(matches!(
        non_unique_grouped,
        Err(SeekError::RequiresUniqueSortKey)
    ));

    // 2. H1 ungrouped reproducer A: `order_by(id.desc())` -> `query(open)` -> `order_by(points)`.
    // Tied `points == 5` rows must keep `id DESC` (3, 2, 1), never overwritten with `id ASC`!
    let desc_tie_q = || {
        tickets
            .as_slice()
            .order_by(|t| t.id.desc())
            .query(|t| t.open)
            .order_by(|t| t.points)
    };
    let expected_desc_tie: Vec<DeptTicket> =
        desc_tie_q().all().run().unwrap().into_iter().cloned().collect();
    assert_eq!(
        expected_desc_tie.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    let mut cur = None;
    let mut paged_desc_tie = Vec::new();
    loop {
        let page = desc_tie_q().seek_after(cur.as_ref(), 1).run().unwrap();
        paged_desc_tie.extend(page.items);
        match page.next_cursor {
            Some(c) => cur = Some(c),
            None => break,
        }
    }
    assert_eq!(paged_desc_tie, expected_desc_tie);

    // 3. H1 ungrouped reproducer B: `order_by(priority.desc())` -> `query(open)` -> `order_by(points)`.
    // Intermediate `priority DESC` sort before filter must survive into cursor + tie-break on `id ASC`.
    let multi_sort_q = || {
        tickets
            .as_slice()
            .order_by(|t| t.priority.desc())
            .query(|t| t.open)
            .order_by(|t| t.points)
    };
    let expected_multi: Vec<DeptTicket> =
        multi_sort_q().all().run().unwrap().into_iter().cloned().collect();
    assert_eq!(
        expected_multi.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    let mut cur = None;
    let mut paged_multi = Vec::new();
    loop {
        let page = multi_sort_q().seek_after(cur.as_ref(), 2).run().unwrap();
        paged_multi.extend(page.items);
        match page.next_cursor {
            Some(c) => cur = Some(c),
            None => break,
        }
    }
    assert_eq!(paged_multi, expected_multi);
}
