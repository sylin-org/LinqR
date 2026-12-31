//! Twenty requests from an order desk. Each answer is checked against the business data.
use futures_util::{StreamExt, TryStreamExt, stream};
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use linqr_stream::{Feed, Follow};

#[derive(Queryable)]
struct Invoice {
    id: i64,
    customer: i64,
    days: i64,
    paid: bool,
    balance: i64,
}

#[derive(Projection, Debug, PartialEq)]
struct Balance {
    customer: i64,
    total: i64,
}

fn bills() -> Vec<Invoice> {
    [
        (1, 7, 31, false, 50),
        (2, 7, 40, false, 60),
        (3, 3, 30, false, 90),
        (4, 4, 90, true, 0),
        (5, 1, 32, false, 100),
        (6, 2, 10, false, 30),
        (7, 5, 20, false, 20),
        (8, 6, 5, false, 10),
    ]
    .map(|(id, customer, days, paid, balance)| Invoice {
        id,
        customer,
        days,
        paid,
        balance,
    })
    .into()
}

#[test]
fn collecting_overdue_invoices() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Customer {
        id: i64,
    }
    let customers = [1, 2, 3, 4, 5, 6, 7, 8].map(|id| Customer { id });
    let invoices = bills();

    // Who has an unpaid invoice more than 30 days old?
    let unpaid = Invoice::rule(|i| !i.paid);
    let overdue = unpaid.and(|i| i.days > 30);
    let debtors = customers
        .with(overdue.on(&invoices).on(|c, i| c.id == i.customer))
        .select(|c| c.id)
        .all()?;
    assert_eq!(debtors, [1, 7]);

    // Is this one overdue? What is the overdue balance?
    assert!(!overdue.matches(&invoices[2])?);
    assert_eq!(overdue.on(&invoices).sum(|i| i.balance)?, 210);

    // How many overdue invoices can this manager see?
    let access = Invoice::rule(|i| i.customer == 7);
    assert_eq!(overdue.on(&invoices.under(&access)).count()?, 2);

    // Who owes the most? Rank customers by their combined debt.
    let largest = unpaid
        .on(&invoices)
        .group_by(|i| i.customer)
        .select(|g| Balance(g.key(), g.balance.sum()))
        .top(5, |b| b.total)?;
    assert_eq!(
        largest,
        [(7, 110), (1, 100), (3, 90), (2, 30), (5, 20)]
            .map(|(customer, total)| Balance { customer, total })
    );

    // Who has never been billed? Paid invoices still count.
    let new = customers
        .without(invoices.on(|c, i| c.id == i.customer))
        .select(|c| c.id)
        .all()?;
    assert_eq!(new, [8]);

    // Would starting reminders on day 30 reach anyone new?
    let proposed = unpaid.and(|i| i.days >= 30);
    let added = proposed.except(&overdue);
    assert_eq!(added.on(&invoices).select(|i| i.id).all()?, [3]);
    // Could the manager ever see a new reminder, even though none qualify today?
    assert!(!added.on(&invoices.under(&access)).exists()?);
    let possible = (&access & &added).is_satisfiable().materialize()?.unwrap();
    assert!(access.matches(&possible)?);
    assert!(proposed.matches(&possible)? && !overdue.matches(&possible)?);

    // How many invoices and how much outstanding?
    assert_eq!(
        invoices.aggregate(|i| (i.count(), i.balance.sum()))?,
        (8, 360)
    );

    // Apply one definition to two month-end snapshots.
    let march = invoices;
    let mut april = bills();
    april[0].paid = true;
    april[0].balance = 0;
    let exposure = overdue.sum(|i| i.balance);
    assert_eq!((march.ask(&exposure)?, april.ask(&exposure)?), (210, 160));
    Ok(())
}

#[test]
fn orders_and_shipping() -> anyhow::Result<()> {
    #[derive(Queryable, Debug)]
    struct Order {
        id: i64,
        open: bool,
        team: i64,
        region: i64,
        quarter: i64,
        total: i64,
    }
    #[derive(Queryable)]
    struct Line {
        order: i64,
        units: i64,
        price: i64,
    }
    #[derive(Queryable)]
    struct Shipment {
        date: i64,
        insured: bool,
    }
    let orders = [
        (1, true, 2, 8, 3, 40),
        (2, false, 1, 9, 3, 60),
        (3, true, 1, 8, 3, 30),
        (4, true, 1, 8, 4, 10),
    ]
    .map(|(id, open, team, region, quarter, total)| Order {
        id,
        open,
        team,
        region,
        quarter,
        total,
    });

    // How many orders are open? Which teams have them?
    assert_eq!(orders.query(|o| o.open).count()?, 3);
    let teams = orders
        .query(|o| o.open)
        .select(|o| o.team)
        .distinct()
        .order_by(|id| *id)
        .all()?;
    assert_eq!(teams, [1, 2]);

    // What did the order lines sell for? Ignore an unrelated line.
    let lines = [
        (1, 2, 20),
        (2, 3, 20),
        (3, 1, 10),
        (3, 2, 10),
        (4, 1, 10),
        (99, 1, 50),
    ]
    .map(|(order, units, price)| Line {
        order,
        units,
        price,
    });
    let sales = orders
        .join(lines.on(|o, l| o.id == l.order))
        .sum(|_, l| l.units * l.price)?;
    assert_eq!(sales, 140);

    // What did each region earn last quarter?
    #[derive(Projection, Debug, PartialEq)]
    struct Revenue {
        region: i64,
        total: i64,
    }
    let last_quarter = Order::rule(|o| o.quarter == 3);
    let revenue = last_quarter
        .on(&orders)
        .group_by(|o| o.region)
        .select(|g| Revenue(g.key(), g.total.sum()))
        .order_by(|r| r.region)
        .all()?;
    assert_eq!(
        revenue,
        [
            Revenue {
                region: 8,
                total: 70
            },
            Revenue {
                region: 9,
                total: 60
            }
        ]
    );

    // What shipped last? Is every shipment insured?
    let shipments = [
        Shipment {
            date: 12,
            insured: true,
        },
        Shipment {
            date: 9,
            insured: false,
        },
    ];
    let latest = shipments.order_by(|s| s.date.desc()).first()?;
    assert_eq!(latest.unwrap().date, 12);
    assert!(!shipments.every(|s| s.insured)?);

    // Which order can my team dispatch next?
    let access = Order::rule(|o| o.team == 1);
    let ready = Order::rule(|o| o.open);
    let next = ready
        .on(&orders.under(&access))
        .order_by(|o| o.id)
        .first()?;
    assert_eq!(next.unwrap().id, 3);

    // Can we release this order?
    let release = Policy::<Order>::new().must("open", "Order already closed", ready.test())?;
    assert!(release.validate(&orders[1]).is_err());
    assert!(release.validate(&orders[2]).is_ok());
    Ok(())
}

#[tokio::test]
async fn inventory() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Item {
        id: i64,
        units: i64,
    }
    let db = Sqlite::in_memory()?;
    let stock = db.create_table::<Item>()?;
    let out_of_stock = Item::rule(|i| i.units == 0);
    let empty = || Item { id: 7, units: 0 };
    db.insert(&[empty()])?;
    let signals = stream::iter([0, 5]).map(|units| {
        db.driver().replace_rows(&[Item { id: 7, units }]).unwrap();
    });

    // Show the stockout count whenever it changes.
    let mut updates = out_of_stock.on(stock.follow(signals)).count();
    assert_eq!(updates.try_next().await?, Some(1));
    assert_eq!(updates.try_next().await?, Some(0));
    assert_eq!(updates.try_next().await?, None);

    // Count incoming stockout reports, even repeated reports for the same item.
    let arrivals = Feed::replay([empty(), empty(), Item { id: 7, units: 5 }]);
    let counts = out_of_stock.on(arrivals.running()).count();
    assert_eq!(counts.await?, [1, 2]);
    Ok(())
}
