use linqr::prelude::*;
use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
use std::sync::Arc;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
}

fn tickets(count: i64) -> anyhow::Result<AsyncSqliteDb<Ticket>> {
    let rows: Vec<_> = (1..=count)
        .map(|id| Ticket {
            id,
            open: id % 2 == 0,
        })
        .collect();
    Ok(AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(
        &rows,
    )?)))
}

#[tokio::test(flavor = "current_thread")]
async fn exact_count_respects_scope_windows_and_projection() -> anyhow::Result<()> {
    let db = tickets(100)?.with_exact_output_total().scoped(|t| t.id > 4);
    let plan = Ticket::plan()
        .order_by(|t| t.id)
        .take(7)
        .query(|t| t.open)
        .skip(1)
        .select(q!(|t| t.id * 2));
    let mut facts = None;
    let mut ids = Vec::new();
    let mut percentages = Vec::new();
    let progress = db
        .apply(&plan)
        .on_start(|start| facts = Some(start))
        .on_each(|id| ids.push(id))
        .on_percent(|percent| percentages.push(percent))
        .await?;
    assert_eq!(ids, [16, 20]);
    assert_eq!(facts, Some(RunFacts::output(2)));
    assert_eq!((progress.seen, progress.yielded), (None, 2));
    assert_eq!(percentages, [0, 50, 100]);

    percentages.clear();
    let empty = db
        .query(|t| t.id < 1)
        .on_each(|_| panic!("the result is empty"))
        .on_percent(|p| percentages.push(p))
        .await?;
    assert_eq!(empty.facts, RunFacts::output(0));
    assert_eq!(percentages, [0, 100]);
    let windowed = db.order_by(|t| t.id).skip(1).take(2).watch().await?;
    assert_eq!(
        (windowed.facts.output_total, windowed.yielded),
        (Some(2), 2)
    );
    let beyond_end = db.order_by(|t| t.id).skip(101).watch().await?;
    assert_eq!(
        (beyond_end.facts.output_total, beyond_end.yielded),
        (Some(0), 0)
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_watch_yields_across_the_buffer_with_no_total() -> anyhow::Result<()> {
    let db = tickets(100)?;
    let mut ids = Vec::new();
    let progress = db
        .query(|t| t.open)
        .order_by(|t| t.id)
        .on_each(|ticket| {
            if ids.is_empty() {
                // A separate watch reader lets the callback query the same store while the
                // worker is paused on the bounded queue.
                assert!(db
                    .query(|t| t.id == ticket.id)
                    .first()
                    .unwrap()
                    .is_some());
            }
            ids.push(ticket.id);
        })
        .on_percent(|_| panic!("an ordinary watch has no exact total"))
        .await?;
    assert_eq!(ids, (2..=100).step_by(2).collect::<Vec<_>>());
    assert_eq!(progress.facts, RunFacts::unknown());
    assert_eq!(progress.yielded, 50);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_a_watch_leaves_the_store_available() -> anyhow::Result<()> {
    let db = tickets(1_000)?;
    let first = tokio::sync::Notify::new();
    let mut watch = Box::pin(db.order_by(|t| t.id).on_each(|_| first.notify_one()).run());
    tokio::select! {
        biased;
        _ = first.notified() => {}
        result = &mut watch => panic!("watch completed before cancellation: {result:?}"),
    }
    drop(watch);

    let progress = db.with_exact_output_total().take(2).watch().await?;
    assert_eq!(progress.facts, RunFacts::output(2));
    assert_eq!(progress.yielded, 2);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn scoped_pager_opens_one_selected_result_and_releases_it_on_drop() -> anyhow::Result<()> {
    let db = tickets(100)?;
    let source = db.scoped(|t| t.open).with_exact_output_total();
    let plan = Ticket::plan()
        .order_by(|t| t.id)
        .skip(1)
        .take(40)
        .select(|t| t.id);
    let mut pages = source.apply(&plan).paging();
    assert_eq!(pages.pull(1).await?, Some(vec![4]));
    assert_eq!(
        (pages.position(), pages.total(), pages.percent()),
        (1, Some(40), Some(2))
    );
    drop(pages);

    let mut another = source.apply(&plan).paging();
    assert_eq!(another.pull(2).await?, Some(vec![4, 6]));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn async_sqlite_tapped_materialization_collects_rows_and_percents() -> anyhow::Result<()> {
    let db = tickets(8)?.with_exact_output_total();
    let mut percents = Vec::new();
    let mut tapped = Vec::new();
    let rows: Vec<i64> = db
        .query(|t| t.open)
        .order_by(|t| t.id)
        .select(|t| t.id)
        .on_percent(|p| percents.push(p))
        .on_tap(|id| tapped.push(*id))
        .all()
        .await?;
    assert_eq!(rows, vec![2, 4, 6, 8]);
    assert_eq!(tapped, vec![2, 4, 6, 8]);
    assert_eq!(percents, vec![0, 25, 50, 75, 100]);

    let first: Option<i64> = db
        .query(|t| t.open)
        .order_by(|t| t.id)
        .select(|t| t.id)
        .on_tap(|_| {})
        .one()
        .await?;
    assert_eq!(first, Some(2));
    Ok(())
}

#[tokio::test]
async fn inspect_preserves_scope_values_query_and_run_observers() -> anyhow::Result<()> {
    let db = tickets(20)?.scoped(|t| t.id > 4);
    let ranked = db.query(|t| t.open && t.id < 9876543)
        .order_by(|t| t.id).take(2).select(|t| t.id);
    let evidence = ranked.explain().await?;
    assert_eq!(evidence.engine, "SQLite");
    assert!(evidence.scans_table() || evidence.uses_index());
    assert!(!format!("{evidence:?}").contains("9876543"));
    assert!(ranked.explain().await?.cache_hit);
    let mut report = None;
    let ids = ranked.on_finish(|r| report = Some(r)).all().await?;
    assert_eq!(ids, [6, 8]);
    let report = report.unwrap();
    assert_eq!(report.progress.yielded, 2);
    assert_eq!(report.progress.facts.output_total, None);
    assert!(report.first_row_after.unwrap() <= report.elapsed);
    Ok(())
}
