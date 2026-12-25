use linqr::prelude::*;

#[derive(Queryable)]
struct Order {
    id: i64,
}

#[derive(Queryable)]
struct Invoice {
    order_id: i64,
}

#[test]
fn relationship_filters_preserve_left_order_occurrences_and_identity() {
    let orders = vec![Order { id: 2 }, Order { id: 1 }, Order { id: 3 }];
    let repeated = vec![&orders[0], &orders[1], &orders[0], &orders[2]];
    let invoices = vec![
        Invoice { order_id: 1 },
        Invoice { order_id: 1 },
        Invoice { order_id: 1 },
        Invoice { order_id: 2 },
    ];
    let present = repeated
        .with(invoices.on(|o, i| o.id == i.order_id))
        .all()
        .unwrap();
    assert_eq!(present.len(), 3);
    for (row, original) in present.into_iter().zip(&repeated) {
        assert!(std::ptr::eq(row, *original));
    }
    let absent = repeated
        .without(invoices.on(|o, i| o.id == i.order_id))
        .all()
        .unwrap();
    assert_eq!(absent.len(), 1);
    assert!(std::ptr::eq(absent[0], &orders[2]));

    let pairs = orders
        .join(invoices.on(|o, i| o.id == i.order_id))
        .sum(|_, _| Val::lit(1_i64))
        .unwrap();
    assert_eq!(pairs, 4);
}

#[test]
fn both_input_windows_precede_the_relationship_and_later_stages_follow_it() {
    let orders = vec![Order { id: 2 }, Order { id: 1 }, Order { id: 3 }];
    let invoices = vec![Invoice { order_id: 1 }, Invoice { order_id: 2 }];

    let selected = orders
        .take(2)
        .with(invoices.take(1).on(|o, i| o.id == i.order_id))
        .take(1)
        .select(q!(|o| o.id))
        .all()
        .unwrap();
    assert_eq!(selected, [1]);
    assert!(
        orders
            .take(1)
            .with(invoices.take(1).on(|o, i| o.id == i.order_id))
            .all()
            .unwrap()
            .is_empty()
    );

    let selected = orders
        .without(orders.skip(1).take(1).on(|o, other| o.id == other.id))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(selected, [2, 3]);
}

#[test]
fn indexed_input_reuses_each_key_and_keeps_windows_separate() {
    use linqr::collections::MemSource;
    use std::cell::Cell;

    #[derive(Queryable)]
    struct Keys {
        active: i64,
        archived: i64,
    }

    #[derive(Clone, Copy)]
    struct Counted<'a>(&'a [Keys], &'a Cell<u32>);

    impl LinqSource for Counted<'_> {
        type Entity = Keys;
        type Family = linqr::InMemory;
    }

    impl<'a> MemSource for Counted<'a> {
        type Item = &'a Keys;
        const ORDER: OrderState = OrderState::TotalOrder;

        fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
            self.1.set(self.1.get() + 1);
            Ok(self.0.iter().collect())
        }
    }

    let rows = [
        Keys {
            active: 1,
            archived: 3,
        },
        Keys {
            active: 2,
            archived: 3,
        },
    ];
    let scans = Cell::new(0);
    let index = Counted(&rows, &scans).indexed();
    let mut orders = vec![Order { id: 1 }, Order { id: 2 }, Order { id: 3 }];
    assert_eq!(scans.get(), 0);
    assert_eq!(
        orders
            .with(index.on(|o, k| o.id == k.active))
            .count()
            .unwrap(),
        2
    );
    assert_eq!(scans.get(), 1);
    assert_eq!(
        orders
            .without(index.on(|o, k| o.id == k.active))
            .count()
            .unwrap(),
        1
    );
    assert_eq!(scans.get(), 1);

    orders.push(Order { id: 1 });
    assert_eq!(
        orders
            .with(index.on(|o, k| o.id == k.active))
            .count()
            .unwrap(),
        3
    );
    assert_eq!(
        orders
            .with(index.on(|o, k| o.id == k.archived))
            .count()
            .unwrap(),
        1
    );
    assert_eq!(scans.get(), 2);
    assert_eq!(
        orders
            .with(index.take(1).on(|o, k| o.id == k.active))
            .count()
            .unwrap(),
        2
    );
    assert_eq!(scans.get(), 3);
    assert_eq!(
        orders
            .with(index.on(|o, k| o.id == k.active))
            .count()
            .unwrap(),
        3
    );
    assert_eq!(scans.get(), 3);
}

#[cfg(feature = "chrono")]
#[test]
fn joins_and_relationship_filters_fail_on_invalid_key_encodings() {
    #[derive(Queryable)]
    struct Event {
        id: i64,
        at: chrono::DateTime<chrono::Utc>,
    }
    let left = vec![Event {
        id: 1,
        at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
    }];
    let right = vec![Event {
        id: 2,
        at: chrono::DateTime::from_timestamp(0, 1).unwrap(),
    }];
    assert!(matches!(
        left.with(right.on(|l, r| l.at == r.at)).exists(),
        Err(EvalError::InvalidValue(_))
    ));
    assert!(matches!(
        left.join(right.on(|l, r| l.at == r.at)).pairs(),
        Err(EvalError::InvalidValue(_))
    ));
}
