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
    let urgent = Ticket::filter(|t| t.points >= 8);
    let open = q!(Ticket => |t| t.open);
    assert_eq!(tickets.query(&open).apply(&urgent).count().run()?, 1);

    let search = Ticket::plan()
        .query(|t| t.open && t.title.contains_at_least(["Fix", "login"], 2))
        .order_by(|t| (t.points.desc(), t.id))
        .take(20);
    let workload = search.clone().sum(|t| t.points);
    let total = tickets.exec(&workload).run()?;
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
    use std::sync::Mutex;

    let sqlite = Sqlite::in_memory()?;
    let db = sqlite.create_table::<Ticket>()?;
    sqlite.insert(tickets)?;
    let ranked = (&db).apply(search);
    println!("{}", ranked.explain()?);
    assert_eq!((&db).exec(workload).await?, expected);
    let delivered = Mutex::new(Vec::new());
    let ids = (&db)
        .apply(search)
        .select(|t| t.id)
        .all()
        .monitor(
            Monitor::new()
                .on_item(|id: &i64, _| delivered.lock().unwrap().push(*id))
                .on_finish(|r| {
                    println!("Rows delivered = {} in {:?}", r.progress.yielded, r.elapsed)
                }),
        )
        .await?;
    assert_eq!(ids, [1]);
    assert_eq!(ids, delivered.into_inner().unwrap());
    Ok(())
}
