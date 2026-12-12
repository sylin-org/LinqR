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
    assert_eq!(total([i64::MAX, 1, -1]), Err(EvalError::ArithmeticOverflow));
    assert_eq!(total([i64::MAX, -1, 1]), Ok(i64::MAX));
    assert!(matches!(
        orders.join(orders.on(|o, r| o.id < r.id)).sum(|o, _| o.id),
        Err(EvalError::UnsupportedJoin(_))
    ));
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
    let words = vec![String::from("orders"), String::from("items")];
    assert_eq!(words.join("/"), "orders/items");
    assert_eq!(["orders", "items"].join("/"), "orders/items");
}
