use linqr::ir::EvalError;
use linqr::prelude::*;
use std::str::FromStr;

// ============================================================================
// Shared domain types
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

fn sample_orders() -> Vec<Order> {
    vec![
        Order {
            tenant: 1,
            id: 10,
            paid: true,
            total: 500,
        },
        Order {
            tenant: 1,
            id: 20,
            paid: false,
            total: 120,
        },
        Order {
            tenant: 1,
            id: 30,
            paid: true,
            total: 0,
        },
        Order {
            tenant: 2,
            id: 10,
            paid: true,
            total: 900,
        },
    ]
}

fn sample_lines() -> Vec<Line> {
    vec![
        Line {
            tenant: 1,
            order_id: 10,
            qty: 2,
            price: 30,
        }, // sub 60
        Line {
            tenant: 1,
            order_id: 10,
            qty: 5,
            price: 20,
        }, // sub 100
        Line {
            tenant: 1,
            order_id: 20,
            qty: 1,
            price: 40,
        }, // sub 40
        Line {
            tenant: 2,
            order_id: 10,
            qty: 3,
            price: 25,
        }, // sub 75 (tenant 2!)
    ]
}

fn sample_refunds() -> Vec<Refund> {
    vec![
        Refund {
            tenant: 1,
            order_id: 10,
            cents: 50,
        },
        Refund {
            tenant: 2,
            order_id: 10,
            cents: 250,
        },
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
        SignedEntry {
            seq: 1,
            bucket: 1,
            amount: i64::MAX,
        },
        SignedEntry {
            seq: 2,
            bucket: 1,
            amount: 1,
        },
        SignedEntry {
            seq: 3,
            bucket: 1,
            amount: -1,
        },
    ];
    let buckets = vec![SumBucket { id: 1 }];

    // `[i64::MAX, 1, -1]` sums to `Ok(i64::MAX)` in both Asc and Desc orders.
    assert_eq!(entries.order_by(|r| r.seq).sum(|r| r.amount), Ok(i64::MAX));
    assert_eq!(
        entries.order_by(|r| r.seq.desc()).sum(|r| r.amount),
        Ok(i64::MAX)
    );

    assert_eq!(
        entries
            .order_by(|r| r.seq)
            .aggregate(|g| (g.count(), g.amount.sum())),
        Ok((3, i64::MAX))
    );
    assert_eq!(
        entries
            .order_by(|r| r.seq.desc())
            .aggregate(|g| (g.count(), g.amount.sum())),
        Ok((3, i64::MAX))
    );

    assert_eq!(
        entries
            .order_by(|r| r.seq)
            .group_by(|r| r.bucket)
            .select(|g| (g.key(), g.amount.sum()))
            .all(),
        Ok(vec![(1, i64::MAX)])
    );
    assert_eq!(
        entries
            .order_by(|r| r.seq.desc())
            .group_by(|r| r.bucket)
            .select(|g| (g.key(), g.amount.sum()))
            .all(),
        Ok(vec![(1, i64::MAX)])
    );

    assert_eq!(
        buckets
            .join(entries.order_by(|r| r.seq).on(|b, r| b.id == r.bucket))
            .sum(|_, r| r.amount),
        Ok(i64::MAX)
    );
    assert_eq!(
        buckets
            .join(
                entries
                    .order_by(|r| r.seq.desc())
                    .on(|b, r| b.id == r.bucket)
            )
            .sum(|_, r| r.amount),
        Ok(i64::MAX)
    );

    // Final sum exceeding i64::MAX or u64::MAX fails with ArithmeticOverflow.
    let signed_overflow = vec![
        SignedEntry {
            seq: 1,
            bucket: 1,
            amount: i64::MAX,
        },
        SignedEntry {
            seq: 2,
            bucket: 1,
            amount: 1,
        },
    ];
    assert_eq!(
        signed_overflow.sum(|r| r.amount),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        signed_overflow.aggregate(|g| (g.count(), g.amount.sum())),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        signed_overflow
            .group_by(|r| r.bucket)
            .select(|g| (g.key(), g.amount.sum()))
            .all(),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        buckets
            .join(signed_overflow.on(|b, r| b.id == r.bucket))
            .sum(|_, r| r.amount),
        Err(EvalError::ArithmeticOverflow)
    );

    let unsigned_overflow = vec![
        UnsignedEntry { amount: u64::MAX },
        UnsignedEntry { amount: 1 },
    ];
    assert_eq!(
        unsigned_overflow.sum(|r| r.amount),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        unsigned_overflow.aggregate(|g| (g.count(), g.amount.sum())),
        Err(EvalError::ArithmeticOverflow)
    );
}

// ============================================================================
// 2. Composite keys across pairs and membership
// ============================================================================

#[test]
fn a_joined_value_has_the_same_sum_before_and_after_projection() {
    let orders = sample_orders();
    let lines = sample_lines();
    let items = Rel::<Order, Line>::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);
    let matched = || orders.join(items.on(&lines)).query(|o, _| o.paid);
    assert_eq!(matched().sum(|_, l| l.qty * l.price), Ok(235));
    assert_eq!(matched().sum(q!(|o, l| l.qty * l.price)), Ok(235));
    assert_eq!(
        matched()
            .select(|_, l| l.qty * l.price)
            .aggregate(|n| (n.count(), n.sum())),
        Ok((3, 235))
    );

    let invalid = Err(EvalError::DivisionByZero);
    assert_eq!(matched().sum(|_, l| l.price / (l.qty - 3)), invalid);
    assert_eq!(
        matched()
            .select(|_, l| l.price / (l.qty - 3))
            .aggregate(|n| n.sum()),
        invalid
    );
}

#[test]
fn composite_keys_isolate_tenants_across_pairs_and_membership() {
    let orders = sample_orders();
    let lines = sample_lines();

    let items = Rel::<Order, Line>::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);
    let joined = orders
        .join(items.on(&lines))
        .select(|o, l| (o.tenant, o.id, l.qty))
        .all()
        .unwrap();
    assert_eq!(joined, vec![(1, 10, 2), (1, 10, 5), (1, 20, 1), (2, 10, 3)]);

    // Order (1, 30) has no lines; Order (2, 10) must NOT match tenant 1's lines.
    let with_lines = orders
        .with(items.on(&lines))
        .select(|o| (o.tenant, o.id))
        .all()
        .unwrap();
    assert_eq!(with_lines, vec![(1, 10), (1, 20), (2, 10)]);

    let without_lines = orders
        .without(items.on(&lines))
        .select(|o| (o.tenant, o.id))
        .all()
        .unwrap();
    assert_eq!(without_lines, vec![(1, 30)]);

    // Only tenant 1 order 10 has at least 2 lines in its own tenant.
    let multi_line = orders
        .with(items.on(&lines).at_least(2))
        .select(|o| (o.tenant, o.id))
        .all()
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
        .left_join(refunds.on(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .pairs()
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
        .left_join(refunds.on(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .query(|_, r| r.is_none() || r.cents < Some(100))
        .select(|o, r| (o.id, r.cents))
        .all()
        .unwrap();
    let explicit = orders
        .left_join(refunds.on(q!(|o, r| o.tenant == r.tenant && o.id == r.order_id)))
        .query(q!(|_, r| r.is_none() || r.cents < Some(100)))
        .select(q!(|o, r| (o.id, r.cents)))
        .all()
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
        .join(lines.on(q!(|o, l| o.tenant == l.tenant && o.id == l.order_id)))
        .query(q!(|o, l| o.is_settled() && l.subtotal() >= min_sub))
        .select(q!(|o, l| (o.id, l.subtotal())))
        .all()
        .unwrap();

    let via_plain = orders
        .join(lines.on(|o, l| o.tenant == l.tenant && o.id == l.order_id))
        .query(|o, l| o.is_settled() && l.subtotal() >= min_sub)
        .select(|o, l| (o.id, l.subtotal()))
        .all()
        .unwrap();

    assert_eq!(via_q, via_plain);
    assert_eq!(via_q, vec![(10, 100), (10, 75)]);
}

// ============================================================================
// 5. Named relationships
// ============================================================================

#[test]
fn one_relationship_selects_pairs_and_parents() {
    let orders = sample_orders();
    let lines = sample_lines();
    let refunds = sample_refunds();

    let order_lines = Rel::<Order, Line>::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);
    let refunded_by = Rel::<Order, Refund>::new(|o, r| o.tenant == r.tenant && o.id == r.order_id);
    let via_rel = orders
        .join(order_lines.on(&lines))
        .select(|o, l| (o.tenant, o.id, l.qty))
        .all()
        .unwrap();
    assert_eq!(
        via_rel,
        vec![(1, 10, 2), (1, 10, 5), (1, 20, 1), (2, 10, 3)]
    );

    let refunded = orders
        .with(refunded_by.on(&refunds))
        .select(|o| (o.tenant, o.id))
        .all()
        .unwrap();
    assert_eq!(refunded, vec![(1, 10), (2, 10)]);

    let unrefunded = orders
        .without(refunded_by.on(&refunds))
        .select(|o| (o.tenant, o.id))
        .all()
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

    let rows_out: Vec<ScalarRow> = dyn_plan.on(&orders).all().unwrap();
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
// 7. Stateless keyset pagination .page(limit).after(cursor) (S1)
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct RankedItem {
    #[linqr(key)]
    id: u64,
    score: Option<i64>,
}

#[test]
fn stateless_keyset_page_handles_nullable_ties_projections_and_tampered_cursors() {
    // Deliberately unsorted input with non-unique nullable scores and distinct ids.
    let rows = vec![
        RankedItem {
            id: 10,
            score: None,
        },
        RankedItem {
            id: 5,
            score: Some(20),
        },
        RankedItem {
            id: 2,
            score: Some(20),
        },
        RankedItem {
            id: 8,
            score: Some(20),
        },
        RankedItem {
            id: 3,
            score: Some(15),
        },
        RankedItem {
            id: 9,
            score: Some(10),
        },
        RankedItem {
            id: 1,
            score: Some(10),
        },
        RankedItem {
            id: 7,
            score: Some(5),
        },
        RankedItem { id: 4, score: None },
        RankedItem {
            id: 6,
            score: Some(1),
        },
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
            .page(3)
            .after(cursor.as_ref())
            .run()
            .unwrap();
        page_sizes.push(page.items.len());
        visited.extend(page.items.iter().map(|r| (r.id, r.score)));
        match page.next {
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
        .page(10)
        .run()
        .unwrap();
    let asc_pairs: Vec<(u64, Option<i64>)> =
        asc_page.items.iter().map(|r| (r.id, r.score)).collect();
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
    assert!(asc_page.next.is_none());

    // Projected seek where `score` is NOT in the projected output.
    let mut proj_cursor: Option<Cursor> = None;
    let mut proj_ids = Vec::new();
    loop {
        let page: SeekPage<u64> = rows
            .as_slice()
            .order_by(|r| r.score.desc())
            .select(|r| r.id)
            .page(4)
            .after(proj_cursor.as_ref())
            .run()
            .unwrap();
        proj_ids.extend(page.items);
        match page.next {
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
        .page(3)
        .after(&tampered)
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
fn prepared_cursors_distinguish_hidden_entity_keys_from_group_keys() {
    #[derive(Queryable)]
    struct Reading {
        #[linqr(key)]
        site: i64,
        #[linqr(key)]
        sensor: i64,
        value: i64,
    }

    let raw = Reading::plan()
        .order_by(|r| (r.value.desc(), r.site))
        .select(|r| r.value)
        .prepare_seek(None, 1)
        .unwrap();
    // The hidden sensor completes the entity key.
    assert!(raw.logical_plan().cursor_requires_entity_key());
    assert_eq!(raw.logical_plan().cursor_keys().len(), 3);

    let report = Reading::plan()
        .group_by(q!(|r| (r.site, r.sensor)))
        .select(|g| (g.key(), g.count()))
        .order_by(q!(|r| r.0.1))
        .query(q!(|r| r.1 > 0))
        .order_by(q!(|r| (r.1.desc(), r.0.0)))
        .select(q!(|r| r.1))
        .prepare_seek(None, 1)
        .unwrap();
    assert!(!report.logical_plan().cursor_requires_entity_key());
    assert_eq!(report.logical_plan().cursor_keys().len(), 3);
}

#[test]
fn page_preserves_inherited_sort_keys_and_directions_across_intervening_filters() {
    let tickets = vec![
        DeptTicket {
            id: 1,
            department: "ops".into(),
            priority: 10,
            points: 5,
            open: true,
        },
        DeptTicket {
            id: 2,
            department: "eng".into(),
            priority: 20,
            points: 5,
            open: true,
        },
        DeptTicket {
            id: 3,
            department: "sec".into(),
            priority: 30,
            points: 5,
            open: true,
        },
        DeptTicket {
            id: 4,
            department: "fin".into(),
            priority: 10,
            points: 9,
            open: false,
        },
    ];

    // 1. P0.3 grouped reproducer: `order_by(key)` -> `query(count > 0)` -> `order_by(count)`.
    // All 3 open departments tie on `count == 1`; inherited `r.0` tie-breaker must keep all 3 pages!
    let grouped_q = || {
        tickets
            .as_slice()
            .query(|t| t.open)
            .group_by(|t| t.department)
            .select(|g| (g.key(), g.count()))
            .order_by(|r| r.0)
            .query(|r| r.1 > 0)
            .order_by(|r| r.1)
    };
    let expected_grouped = grouped_q().all().unwrap();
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
        let page = grouped_q().page(1).after(cur.as_ref()).run().unwrap();
        paged_grouped.extend(page.items);
        match page.next {
            Some(c) => cur = Some(c),
            None => break,
        }
    }
    assert_eq!(paged_grouped, expected_grouped);

    // Grouped query WITHOUT unique group-key sort must be explicitly refused:
    let non_unique_grouped = tickets
        .as_slice()
        .group_by(|t| t.department)
        .select(|g| (g.key(), g.count()))
        .order_by(|r| r.1)
        .page(1)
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
        desc_tie_q().all().unwrap().into_iter().cloned().collect();
    assert_eq!(
        expected_desc_tie.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    let mut cur = None;
    let mut paged_desc_tie = Vec::new();
    loop {
        let page = desc_tie_q().page(1).after(cur.as_ref()).run().unwrap();
        paged_desc_tie.extend(page.items);
        match page.next {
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
        multi_sort_q().all().unwrap().into_iter().cloned().collect();
    assert_eq!(
        expected_multi.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    let mut cur = None;
    let mut paged_multi = Vec::new();
    loop {
        let page = multi_sort_q().page(2).after(cur.as_ref()).run().unwrap();
        paged_multi.extend(page.items);
        match page.next {
            Some(c) => cur = Some(c),
            None => break,
        }
    }
    assert_eq!(paged_multi, expected_multi);
}

#[test]
fn related_queries_keep_their_inputs_across_filters_and_terminals() {
    let orders = sample_orders();
    let lines = sample_lines();
    let items = Rel::<Order, Line>::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);
    let chosen = orders
        .with(items.on(lines.query(|l| l.qty > 1).query(|l| l.qty < 5)))
        .plan();
    let sources = (&orders, &lines);
    let empty = orders
        .with(items.on(lines.query(|l| l.qty > 1).query(|l| l.qty < 2)))
        .plan();
    assert!(!sources.ask(&empty.exists()).unwrap());
    assert_eq!(sources.ask(&chosen.count()).unwrap(), 2);
    assert_eq!(
        sources
            .ask(&chosen.skip(None).take(Some(1)).count())
            .unwrap(),
        1
    );
    assert_eq!(
        sources
            .ask(&chosen.skip(Some(1)).take(None).count())
            .unwrap(),
        1
    );
    let page = chosen
        .query(|o| o.id == 10)
        .order_by(|o| o.tenant)
        .skip(1)
        .take(1);
    assert_eq!(
        sources.ask(&page.select(|o| o.tenant).first()).unwrap(),
        Some(2)
    );
    assert_eq!(sources.ask(&chosen.sum(|o| o.id)).unwrap(), 20);
    assert_eq!(
        sources
            .ask(&chosen.aggregate(|g| (g.count(), g.id.sum())))
            .unwrap(),
        (2, 20)
    );
}
