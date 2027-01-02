use linqr::prelude::*;
use linqr_sqlite::Sqlite;

#[derive(Queryable, Debug, PartialEq)]
struct Row {
    id: i64,
}

#[tokio::test]
async fn await_uses_the_same_terminal_on_base_restricted_and_joined_inputs() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Row>()?;
    let query = (&table).order_by(|r| r.id);
    let pending = query.clone().into_future();
    let rows = vec![Row { id: 1 }, Row { id: 2 }];
    db.insert(&rows)?;
    assert_eq!(pending.await?, rows);
    assert_eq!(query.clone().await?, query.clone().all().await?);
    let (ids, report) = query.select(q!(|r| r.id)).measure().await?;
    assert_eq!(ids, [1, 2]);
    assert_eq!(report.progress.yielded, 2);

    let permit = Permit::from(Row::rule(|row| row.id > 1));
    let restricted = (&table).under(&permit);
    let page = restricted.order_by(|r| r.id).take(1);
    assert_eq!(page.clone().await?, [Row { id: 2 }]);
    assert_eq!(page.select(|r| r.id).await?, [2]);

    let joined = (&table)
        .join((&table).on(|a, b| a.id == b.id))
        .select(|a, b| (a.id, b.id))
        .order_by(|p| p.0);
    assert_eq!(joined.await?, [(1, 1), (2, 2)]);
    let borrowed: Vec<&Row> = rows.take(1).all()?;
    assert_eq!(borrowed, rows.as_slice().take(1).all()?);
    Ok(())
}
