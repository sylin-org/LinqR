use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    title: String,
    points: i64,
    open: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = vec![
        Ticket {
            id: 1,
            title: "Fix login".into(),
            points: 8,
            open: true,
        },
        Ticket {
            id: 2,
            title: "Fix logout".into(),
            points: 5,
            open: true,
        },
        Ticket {
            id: 3,
            title: "Fix login errors".into(),
            points: 13,
            open: false,
        },
    ];
    let open = Ticket::rule(|t| t.open);
    let urgent = open.and(|t| t.points >= 8);
    assert_eq!(tickets.query(urgent.test()).count()?, 1);

    let search = open
        .and(|t| t.title.contains_at_least(["Fix", "login"], 2))
        .order_by(|t| (t.points.desc(), t.id))
        .take(20);
    let workload = search.sum(|t| t.points);
    let total = tickets.ask(&workload)?;
    let expected: i64 = tickets
        .iter()
        .filter(|t| t.open && t.title.contains("Fix") && t.title.contains("login"))
        .map(|t| t.points)
        .sum();
    assert_eq!(total, expected);
    assert_eq!(total, 8);
    println!("Open ticket points = {total}");

    #[cfg(feature = "sqlite")]
    inspect(&tickets, &search, &workload, total)?;
    Ok(())
}

#[cfg(feature = "sqlite")]
#[tokio::main(flavor = "current_thread")]
async fn inspect(
    tickets: &[Ticket],
    search: &Plan<Ticket>,
    workload: &linqr::question::Question<Ticket, linqr::question::Measures<i64>>,
    expected: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    use linqr_sqlite::Sqlite;

    let sqlite = Sqlite::in_memory()?;
    let db = sqlite.create_table::<Ticket>()?;
    sqlite.insert(tickets)?;
    let ranked = search.on(&db);
    println!("{}", ranked.explain().await?);
    assert_eq!(db.ask(workload).await?, expected);
    let mut delivered = Vec::new();
    let ids = search
        .on(&db)
        .select(|t| t.id)
        .observe(
            Monitor::new()
                .on_item(|id: &i64, _| delivered.push(*id))
                .on_finish(|r| {
                    println!("Rows delivered = {} in {:?}", r.progress.yielded, r.elapsed)
                }),
        )
        .all()
        .await?
        .0;
    assert_eq!(ids, [1]);
    assert_eq!(ids, delivered);
    Ok(())
}
