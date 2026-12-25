use linqr::prelude::*;

#[derive(Queryable, PartialEq)]
enum Status {
    Paid,
    Pending,
}

#[derive(Queryable)]
struct Order {
    id: i64,
    status: Status,
}

#[derive(Queryable)]
struct Item {
    order_id: i64,
    item_value: i64,
    item_count: i64,
}

#[derive(Queryable)]
struct Product {
    id: i64,
    available: bool,
}

#[test]
fn paid_sum_and_ordinary_chaining() -> Result<(), EvalError> {
    let orders = vec![
        Order {
            id: 1,
            status: Status::Paid,
        },
        Order {
            id: 2,
            status: Status::Pending,
        },
        Order {
            id: 3,
            status: Status::Paid,
        },
    ];
    let mut items = vec![
        Item {
            order_id: 1,
            item_value: 10,
            item_count: 2,
        },
        Item {
            order_id: 1,
            item_value: 5,
            item_count: 3,
        },
        Item {
            order_id: 2,
            item_value: 100,
            item_count: 1,
        },
    ];
    let products = vec![
        Product {
            id: 10,
            available: true,
        },
        Product {
            id: 5,
            available: false,
        },
    ];
    let total = |items: &Vec<Item>| {
        orders
            .query(|o| o.status == Status::Paid)
            .join(items.on(|o, i| o.id == i.order_id))
            .sum(|_, i| i.item_value * i.item_count)
    };
    assert_eq!(total(&items)?, 35);
    items.push(items[0].duplicate());
    assert_eq!(total(&items)?, 55);
    assert_eq!(total(&vec![])?, 0);

    let chained = orders
        .join(
            items
                .query(|i| i.item_count >= 2)
                .on(|o, i| o.id == i.order_id),
        )
        .join(products.on(|_, i, p| i.item_value == p.id))
        .join(orders.on(|o, _, _, copy| o.id == copy.id))
        .query(|o, _, p, copy| o.status == Status::Paid && p.available && copy.id == o.id)
        .sum(|_, i, p, _| p.id * i.item_count)?;
    assert_eq!(chained, 40);
    Ok(())
}

#[test]
fn checked_sum_follows_left_then_right_order() {
    let orders = vec![Order {
        id: 1,
        status: Status::Paid,
    }];
    let total = |values: [i64; 3]| {
        let items: Vec<_> = values
            .into_iter()
            .map(|v| Item {
                order_id: 1,
                item_value: v,
                item_count: 1,
            })
            .collect();
        orders
            .join(items.on(|o, i| o.id == i.order_id))
            .sum(|_, i| i.item_value * i.item_count)
    };
    assert_eq!(total([i64::MAX, 1, -1]), Ok(i64::MAX));
    assert_eq!(total([i64::MAX, -1, 1]), Ok(i64::MAX));
    assert_eq!(total([i64::MAX, 1, 1]), Err(EvalError::ArithmeticOverflow));
    // Non-equijoin theta predicate (`o.id < r.id`) evaluates cleanly across pairs.
    let multi = vec![
        Order {
            id: 1,
            status: Status::Paid,
        },
        Order {
            id: 2,
            status: Status::Paid,
        },
        Order {
            id: 3,
            status: Status::Paid,
        },
    ];
    assert_eq!(
        multi.join(multi.on(|o, r| o.id < r.id)).sum(|o, _| o.id),
        Ok(4)
    );
}

#[test]
fn joined_sum_reads_only_the_selected_measure() -> Result<(), EvalError> {
    #[derive(Queryable)]
    struct Reading {
        order_id: i64,
        amount: i64,
        reading: f64,
    }

    let orders = vec![Order {
        id: 1,
        status: Status::Paid,
    }];
    let readings = vec![Reading {
        order_id: 1,
        amount: 7,
        reading: f64::NAN,
    }];
    let joined = || orders.join(readings.on(|order, reading| order.id == reading.order_id));
    assert_eq!(joined().sum(|_, reading| reading.amount)?, 7);
    assert_eq!(
        joined().sum(|_, reading| reading.reading),
        Err(EvalError::NonFiniteFloat)
    );
    Ok(())
}

#[test]
fn native_vector_join_keeps_its_normal_spelling() {
    let words = [String::from("orders"), String::from("items")];
    assert_eq!(words.join("/"), "orders/items");
    assert_eq!(["orders", "items"].join("/"), "orders/items");
}

#[derive(Queryable, Debug, PartialEq)]
struct TenantOrder {
    tenant: i64,
    id: i64,
    paid: bool,
    total: i64,
}

#[derive(Queryable, Debug, PartialEq)]
struct TenantLine {
    tenant: i64,
    order_id: i64,
    qty: i64,
    price: i64,
}

#[derive(Queryable, Debug, PartialEq)]
struct TenantRefund {
    tenant: i64,
    order_id: i64,
    cents: i64,
}

#[derive(Projection, Debug, PartialEq)]
struct LineSummary {
    order_id: i64,
    subtotal: i64,
}

#[rules]
#[allow(dead_code)]
impl TenantOrder {
    pub fn is_active(&self) -> bool {
        self.paid && self.total > 0
    }
}

#[rules]
#[allow(dead_code)]
impl TenantLine {
    pub fn subtotal(&self) -> i64 {
        self.qty * self.price
    }
}

#[test]
fn composite_keys_preserve_pairs_membership_and_group_thresholds() -> Result<(), EvalError> {
    let orders = vec![
        TenantOrder {
            tenant: 1,
            id: 10,
            paid: true,
            total: 500,
        },
        TenantOrder {
            tenant: 1,
            id: 20,
            paid: false,
            total: 100,
        },
        TenantOrder {
            tenant: 2,
            id: 10,
            paid: true,
            total: 800,
        },
    ];
    let lines = vec![
        TenantLine {
            tenant: 1,
            order_id: 10,
            qty: 2,
            price: 30,
        },
        TenantLine {
            tenant: 1,
            order_id: 10,
            qty: 4,
            price: 25,
        },
        TenantLine {
            tenant: 2,
            order_id: 10,
            qty: 3,
            price: 20,
        },
    ];

    let items =
        Rel::<TenantOrder, TenantLine>::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);
    let inner = orders
        .join(items.on(&lines))
        .select(|o, l| (o.tenant, o.id, l.qty))
        .all()?;
    assert_eq!(inner, vec![(1, 10, 2), (1, 10, 4), (2, 10, 3)]);

    let with_lines = orders
        .with(items.on(&lines))
        .select(|o| (o.tenant, o.id))
        .all()?;
    assert_eq!(with_lines, vec![(1, 10), (2, 10)]);

    let without_lines = orders
        .without(items.on(&lines))
        .select(|o| (o.tenant, o.id))
        .all()?;
    assert_eq!(without_lines, vec![(1, 20)]);

    let multi_line = orders
        .with(items.on(&lines).at_least(2))
        .select(|o| (o.tenant, o.id))
        .all()?;
    assert_eq!(multi_line, vec![(1, 10)]);

    let one_or_fewer = orders
        .without(items.on(&lines).at_least(2))
        .select(|o| (o.tenant, o.id))
        .all()?;
    assert_eq!(one_or_fewer, vec![(1, 20), (2, 10)]);

    Ok(())
}

#[test]
fn composite_f64_keys_keep_neg_zero_eq_and_reject_nan() {
    #[derive(Queryable)]
    struct LeftF {
        bucket: i64,
        k: f64,
    }
    #[derive(Queryable)]
    struct RightF {
        bucket: i64,
        k: f64,
        v: i64,
    }

    let left = vec![LeftF { bucket: 1, k: -0.0 }];
    let right = vec![RightF {
        bucket: 1,
        k: 0.0,
        v: 42,
    }];
    assert_eq!(
        left.left_join(right.on(|l, r| l.bucket == r.bucket && l.k == r.k))
            .select(|_, r| r.v)
            .all(),
        Ok(vec![Some(42)])
    );

    let nan_right = vec![RightF {
        bucket: 1,
        k: f64::NAN,
        v: 1,
    }];
    assert_eq!(
        left.join(nan_right.on(|l, r| l.bucket == r.bucket && l.k == r.k))
            .count(),
        Err(EvalError::NonFiniteFloat)
    );
}

#[test]
fn left_join_pairs_filter_select_sum_and_empty_right() -> Result<(), EvalError> {
    let orders = vec![
        TenantOrder {
            tenant: 1,
            id: 10,
            paid: true,
            total: 500,
        },
        TenantOrder {
            tenant: 1,
            id: 20,
            paid: false,
            total: 100,
        },
        TenantOrder {
            tenant: 2,
            id: 10,
            paid: true,
            total: 800,
        },
    ];
    let refunds = vec![
        TenantRefund {
            tenant: 1,
            order_id: 10,
            cents: 50,
        },
        TenantRefund {
            tenant: 2,
            order_id: 10,
            cents: 250,
        },
    ];

    let pairs = orders
        .left_join(refunds.on(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .pairs()?;
    assert_eq!(
        pairs,
        vec![
            (&orders[0], Some(&refunds[0])),
            (&orders[1], None),
            (&orders[2], Some(&refunds[1])),
        ]
    );

    let plain = orders
        .left_join(refunds.on(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .query(|_, r| r.is_none() || r.cents < Some(100))
        .select(|o, r| (o.id, r.cents))
        .all()?;
    let explicit = orders
        .left_join(refunds.on(q!(|o, r| o.tenant == r.tenant && o.id == r.order_id)))
        .query(q!(|_, r| r.is_none() || r.cents < Some(100)))
        .select(q!(|o, r| (o.id, r.cents)))
        .all()?;
    assert_eq!(plain, explicit);
    assert_eq!(plain, vec![(10, Some(50)), (20, None)]);

    let refund_sum = orders
        .left_join(refunds.on(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .sum(|_, r| r.cents)?;
    assert_eq!(refund_sum, 300);

    let empty: Vec<TenantRefund> = Vec::new();
    let all_none = orders
        .left_join(empty.on(|o, r| o.tenant == r.tenant && o.id == r.order_id))
        .pairs()?;
    assert_eq!(
        all_none,
        vec![(&orders[0], None), (&orders[1], None), (&orders[2], None)]
    );
    Ok(())
}

#[test]
fn multi_binding_q_and_rules_on_two_and_three_bindings() -> Result<(), EvalError> {
    let orders = vec![
        TenantOrder {
            tenant: 1,
            id: 10,
            paid: true,
            total: 500,
        },
        TenantOrder {
            tenant: 1,
            id: 20,
            paid: false,
            total: 100,
        },
        TenantOrder {
            tenant: 2,
            id: 10,
            paid: true,
            total: 800,
        },
    ];
    let lines = vec![
        TenantLine {
            tenant: 1,
            order_id: 10,
            qty: 2,
            price: 30,
        },
        TenantLine {
            tenant: 1,
            order_id: 10,
            qty: 5,
            price: 20,
        },
        TenantLine {
            tenant: 2,
            order_id: 10,
            qty: 3,
            price: 25,
        },
    ];
    let refunds = vec![TenantRefund {
        tenant: 1,
        order_id: 10,
        cents: 50,
    }];
    let min_sub = 70_i64;

    let via_q = orders
        .join(lines.on(q!(|o, l| o.tenant == l.tenant && o.id == l.order_id)))
        .query(q!(|o, l| o.is_active() && l.subtotal() >= min_sub))
        .select(q!(|o, l| LineSummary {
            order_id: o.id,
            subtotal: l.subtotal(),
        }))
        .all()?;
    assert_eq!(
        via_q,
        vec![
            LineSummary {
                order_id: 10,
                subtotal: 100
            },
            LineSummary {
                order_id: 10,
                subtotal: 75
            },
        ]
    );

    let sum_3way_q = orders
        .join(lines.on(q!(|o, l| o.tenant == l.tenant && o.id == l.order_id)))
        .left_join(refunds.on(q!(|o, _, r| o.tenant == r.tenant && o.id == r.order_id)))
        .query(q!(|o, l, r| o.is_active()
            && l.subtotal() >= min_sub
            && r.is_some()))
        .sum(q!(|_, l, _| l.subtotal()))?;
    assert_eq!(sum_3way_q, 100);
    Ok(())
}

#[test]
fn named_relationships_compose_with_captured_filters() -> Result<(), EvalError> {
    let orders = vec![
        TenantOrder {
            tenant: 1,
            id: 10,
            paid: true,
            total: 500,
        },
        TenantOrder {
            tenant: 1,
            id: 20,
            paid: false,
            total: 100,
        },
    ];
    let lines = vec![
        TenantLine {
            tenant: 1,
            order_id: 10,
            qty: 2,
            price: 30,
        },
        TenantLine {
            tenant: 1,
            order_id: 20,
            qty: 1,
            price: 40,
        },
    ];
    let refunds = vec![TenantRefund {
        tenant: 1,
        order_id: 10,
        cents: 50,
    }];

    let order_lines =
        Rel::<TenantOrder, TenantLine>::new(|o, l| o.tenant == l.tenant && o.id == l.order_id);
    let refunded_by =
        Rel::<TenantOrder, TenantRefund>::new(|o, r| o.tenant == r.tenant && o.id == r.order_id);
    let via_rel = orders
        .join(order_lines.on(&lines))
        .select(|o, l| (o.id, l.subtotal()))
        .all()?;
    assert_eq!(via_rel, vec![(10, 60), (20, 40)]);

    let with_refund = orders
        .with(refunded_by.on(&refunds))
        .select(|o| o.id)
        .all()?;
    assert_eq!(with_refund, vec![10]);

    let no_refund = orders
        .without(refunded_by.on(&refunds))
        .select(|o| o.id)
        .all()?;
    assert_eq!(no_refund, vec![20]);

    let min_qty = 2_i64;
    let filtered = orders
        .join(order_lines.on(lines.query(|l| l.qty >= min_qty)))
        .select(|o, l| (o.id, l.qty))
        .all()?;
    assert_eq!(filtered, vec![(10, 2)]);
    Ok(())
}

#[test]
fn join_tree_needed_branch_fields_prunes_unused_columns() {
    use linqr::join::JoinedTreeSource;

    let orders = vec![TenantOrder {
        tenant: 1,
        id: 10,
        paid: true,
        total: 500,
    }];
    let lines = vec![TenantLine {
        tenant: 1,
        order_id: 10,
        qty: 2,
        price: 30,
    }];
    let refunds = vec![TenantRefund {
        tenant: 1,
        order_id: 10,
        cents: 50,
    }];

    let q = orders
        .join(lines.on(|o, l| o.tenant == l.tenant && o.id == l.order_id))
        .left_join(refunds.on(|o, _, r| o.tenant == r.tenant && o.id == r.order_id))
        .query(|o, _, _| o.paid)
        .select(|_, l, r| (l.qty, r.cents));

    let (source, plan) = q.into_parts();
    let tree = source.join_tree().expect("join tree");
    let needed = tree.needed_branch_fields(
        &[
            TenantOrder::LEAVES,
            TenantLine::LEAVES,
            TenantRefund::LEAVES,
        ],
        |f| plan.mentions(f),
    );
    assert_eq!(
        needed,
        vec![
            vec![
                TenantOrder::F_TENANT,
                TenantOrder::F_ID,
                TenantOrder::F_PAID
            ],
            vec![
                TenantLine::F_TENANT,
                TenantLine::F_ORDER_ID,
                TenantLine::F_QTY
            ],
            vec![
                TenantRefund::F_TENANT,
                TenantRefund::F_ORDER_ID,
                TenantRefund::F_CENTS
            ],
        ]
    );
}
