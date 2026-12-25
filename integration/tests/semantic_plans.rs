//! The original data and handles need not live as long as the query.
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;

#[derive(Debug, Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    team: i64,
}

#[derive(Debug, Queryable)]
struct Work {
    ticket: i64,
    points: i64,
}

fn tickets() -> Vec<Ticket> {
    vec![
        Ticket {
            id: 1,
            open: true,
            team: 7,
        },
        Ticket {
            id: 2,
            open: true,
            team: 7,
        },
        Ticket {
            id: 3,
            open: false,
            team: 9,
        },
    ]
}

fn work() -> Vec<Work> {
    vec![
        Work {
            ticket: 1,
            points: 16,
        },
        Work {
            ticket: 1,
            points: 4,
        },
        Work {
            ticket: 2,
            points: 0,
        },
        Work {
            ticket: 3,
            points: 11,
        },
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn without_keeps_both_inputs_and_rebinds_across_engines() -> anyhow::Result<()> {
    let saved = {
        let tickets = tickets();
        let work = work();
        let ceiling = 987654321i64;
        let query = tickets
            .query(|t| t.open && t.id < ceiling)
            .without(work.query(|w| w.points > 0).on(|t, w| t.id == w.ticket));
        let saved = query.plan();
        let result = query.all()?;
        assert_eq!(result.len(), 1);
        assert!(std::ptr::eq(result[0], &tickets[1]));
        saved
    };
    let description = saved.describe();
    for part in [
        "Ticket",
        "open",
        "without",
        "Work",
        "points",
        "left.id",
        "right.ticket",
        "[REDACTED]",
    ] {
        assert!(
            description.contains(part),
            "missing {part} in {description}"
        );
    }
    assert!(!description.contains("987654321"));
    let tickets = tickets();
    let work = work();
    assert_eq!(saved.on((&tickets, &work)).count()?, 1);
    assert_eq!(saved.on((&tickets, &Vec::<Work>::new())).count()?, 2);
    assert_eq!(saved.on((&tickets, &work)).first()?.unwrap().id, 2);

    let db = Sqlite::in_memory()?;
    let t = db.create_table_named::<Ticket>("tickets")?;
    db.insert_named("tickets", &tickets)?;
    let w = db.create_table_named::<Work>("work")?;
    db.insert_named("work", &work)?;
    let found: Vec<Ticket> = saved.on((&t, &w)).all().await?;
    assert_eq!(found.iter().map(|t| t.id).collect::<Vec<_>>(), [2]);
    let scoped = t.scoped(|t| t.id == 1);
    assert!(!saved.on((&scoped, &w)).exists().await?);
    assert_eq!(saved.on((&scoped, &w)).plan().describe(), description);

    let docs = JsonDoc::new();
    docs.replace_named("tickets", &tickets)?;
    docs.replace_named("work", &work)?;
    let dt = docs.collection_named::<Ticket>("tickets");
    let dw = docs.collection_named::<Work>("work");
    assert_eq!(saved.on((&dt, &dw)).all()?[0].id, 2);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_join_is_reusable_before_and_after_projection_grouping_and_windowing()
-> anyhow::Result<()> {
    let tickets = tickets();
    let work = work();
    let joined = tickets
        .query(|t| t.open)
        .join(
            work.order_by(|w| w.ticket)
                .take(3)
                .on(|t, w| t.id == w.ticket),
        )
        .query(|_, w| w.points > 0);
    let raw = joined.plan();
    let saved = joined
        .select(|t, w| (t.team, w.points))
        .group_by(|r| r.0)
        .select(|g| (g.key(), g.count(), g.1.sum()))
        .order_by(|r| r.0)
        .take(1)
        .plan();
    let description = saved.describe();
    for part in [
        "Ticket", "Work", "join", "filter", "group", "sort", "take 3", "take 1",
    ] {
        assert!(
            description.contains(part),
            "missing {part} in {description}"
        );
    }
    assert_eq!(raw.on((&tickets, &work)).sum(|_, w| w.points)?, 20);
    let expected = [(7, 2, 20)];
    let totals = saved.all();
    assert_eq!((&tickets, &work).ask(&totals)?, expected);

    let db = Sqlite::in_memory()?;
    let t = db.create_table_named::<Ticket>("tickets")?;
    db.insert_named("tickets", &tickets)?;
    let w = db.create_table_named::<Work>("work")?;
    db.insert_named("work", &work)?;
    assert_eq!(raw.on((&t, &w)).sum(|_, w| w.points).await?, 20);
    assert_eq!((&t, &w).ask(&totals).await?, expected);
    let joined = saved.on((&t, &w));
    let evidence = joined.explain().await?;
    assert_eq!(evidence.logical, description);
    assert!(!evidence.steps.is_empty());
    let found = joined.all().await?;
    assert_eq!(found, expected);

    let docs = JsonDoc::new();
    docs.replace_named("tickets", &tickets)?;
    docs.replace_named("work", &work)?;
    let dt = docs.collection_named::<Ticket>("tickets");
    let dw = docs.collection_named::<Work>("work");
    assert_eq!((&dt, &dw).ask(&totals)?, expected);
    Ok(())
}

#[test]
fn repeated_types_bind_by_occurrence_and_nested_relationships_keep_their_inputs()
-> anyhow::Result<()> {
    let tickets = tickets();
    let work = work();
    let second = vec![Ticket {
        id: 1,
        open: false,
        team: 4,
    }];
    let saved = tickets
        .query(|t| t.open)
        .with(work.on(|t, w| t.id == w.ticket))
        .without(second.on(|t, s| t.id == s.id))
        .select(|t| t.id)
        .plan();
    assert_eq!(saved.on(((&tickets, &work), &second)).all()?, [2]);
    assert_eq!(saved.on(((&second, &work), &tickets)).count()?, 0);
    let joined = tickets
        .join(work.on(|t, w| t.id == w.ticket))
        .join(second.on(|t, _, s| t.id == s.id))
        .join(work.on(|_, _, s, w| s.id == w.ticket))
        .query(|_, w, _, other| w.points > other.points);
    let plan = joined.plan();
    let scores = joined
        .select(|_, w, _, other| (w.points, other.points))
        .plan()
        .all();
    assert_eq!((&tickets, &work, &second, &work).ask(&scores)?, [(16, 4)]);
    let pairs = plan.on((&tickets, &work, &second, &work)).tuples()?;
    assert_eq!(pairs.len(), 1);
    assert!(std::ptr::eq(pairs[0].0, &tickets[0]));
    assert!(std::ptr::eq(pairs[0].2, &second[0]));
    assert_eq!((pairs[0].1.points, pairs[0].3.points), (16, 4));
    Ok(())
}
