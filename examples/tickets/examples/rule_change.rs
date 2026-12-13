//! Generate a ticket whose eligibility changed and run the same question three ways.
use futures_util::{stream, TryStreamExt};
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use linqr_stream::Feed;

#[derive(Debug, Clone, Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let before = Ticket::filter(|t| t.open && t.assignee.is_none());
    let after = Ticket::filter(|t| t.open && (t.assignee.is_none() || t.points >= 8));

    let change = before.compare(&after);
    assert_eq!(change.removed, Satisfiability::Unsatisfiable);
    let example = change
        .added
        .materialize::<Ticket>()?
        .expect("a newly eligible ticket");
    assert!(!before.matches(&example)? && after.matches(&example)?);
    println!("Newly eligible {example:?}");

    // The generated ticket is the first arrival. Include an unchanged ticket,
    // an assigned ticket below threshold, another qualifying one and a closed one.
    let tickets = vec![
        example,
        Ticket {
            id: 1,
            open: true,
            assignee: None,
            points: 5,
        },
        Ticket {
            id: 2,
            open: true,
            assignee: Some("Kim".into()),
            points: 7,
        },
        Ticket {
            id: 3,
            open: true,
            assignee: Some("Jo".into()),
            points: 13,
        },
        Ticket {
            id: 4,
            open: false,
            assignee: None,
            points: 21,
        },
    ];
    // Independent Rust oracle. Any valid witness can satisfy the rule.
    let mut expected = Vec::new();
    let mut points = 0;
    for ticket in &tickets {
        if ticket.open && (ticket.assignee.is_none() || ticket.points >= 8) {
            points += ticket.points;
            expected.push(points);
        }
    }
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&tickets)?;

    // How many real tickets would the new rule admit?
    let added = after.except(&before);
    let impact = added.count();
    let local_count = tickets.exec(&impact).run()?;
    let stored_count = (&table).exec(&impact).await?;
    let arrivals: Vec<_> = Feed::new(stream::iter(tickets.clone()))
        .changes(&impact)
        .try_collect()
        .await?;
    assert_eq!((local_count, stored_count), (2, 2));
    assert_eq!(arrivals, [1, 2]);
    println!(
        "Newly accepted {local_count} in memory, {stored_count} in SQLite, {arrivals:?} on feed"
    );

    let workload = after.sum(|t| t.points);
    let local = tickets.exec(&workload).run()?;
    let stored = (&table).exec(&workload).await?;
    let updates: Vec<i64> = Feed::new(stream::iter(tickets))
        .changes(&workload)
        .try_collect()
        .await?;
    assert_eq!((local, stored), (points, points));
    assert_eq!(updates, expected);
    println!("Vec {local}, SQLite {stored}, feed {updates:?}");
    Ok(())
}
