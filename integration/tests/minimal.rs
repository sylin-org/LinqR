//! Entities declared with `#[derive(Queryable)]` and nothing else, on every provider: no
//! `Clone`, no `serde`, no attribute for the nested struct or the table name.

use linqr::prelude::*;
use linqr::rows::{AsyncCursor, RowSource};
use linqr_jsondoc::JsonDoc;
use linqr_live::mongo as live;
use linqr_mongodb::{Mongo};
use linqr_sqlite::Sqlite;
use std::convert::Infallible;
use std::future::{Future, Ready};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

#[derive(Queryable)]
enum Stage {
    Draft,
    Review,
    Published,
}

#[derive(Queryable)]
struct Byline {
    author: String,
    editor: Option<String>,
}

#[derive(Queryable)]
struct NewsArticle {
    id: u64,
    title: String,
    pinned: bool,
    words: i64,
    stage: Stage,
    byline: Byline,
}

fn articles() -> Vec<NewsArticle> {
    let mk = |id, title: &str, pinned, words, stage, author: &str, editor: Option<&str>| NewsArticle {
        id,
        title: title.into(),
        pinned,
        words,
        stage,
        byline: Byline {
            author: author.into(),
            editor: editor.map(str::to_owned),
        },
    };
    vec![
        mk(1, "Tides", false, 900, Stage::Published, "ana", Some("li")),
        mk(2, "Rust 2.0", true, 1500, Stage::Review, "bo", None),
        mk(3, "Maps", false, 300, Stage::Draft, "ana", None),
        mk(4, "Bees", true, 1200, Stage::Published, "cy", Some("li")),
    ]
}

fn ids(rows: &[NewsArticle]) -> Vec<u64> {
    rows.iter().map(|a| a.id).collect()
}

#[tokio::test]
async fn one_monitored_plan_runs_on_vec_live_channel_and_databases() -> anyhow::Result<()> {
    let plan = NewsArticle::plan().query(|a| a.pinned).select(|a| a.id);
    let data = articles();
    let local_ids = Mutex::new(Vec::new());
    let (_, local_report) = data
        .apply(&plan)
        .all()
        .monitor(Monitor::new().on_item(|id: &u64, _| local_ids.lock().unwrap().push(*id)))
        .report()
        .run()?;
    let local_ids = local_ids.into_inner().unwrap();
    assert_eq!(local_ids, [2, 4]);
    assert_eq!(local_report.progress.facts, RunFacts::input(4));

    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let feed = linqr_stream::Feed::new(futures_util::stream::unfold(receiver, |mut rx| async {
        rx.recv().await.map(|row| (row, rx))
    }));
    let live_ids = Mutex::new(Vec::new());
    let rows_cursor = feed.apply(&plan).rows().monitor(
        Monitor::new()
            .on_item(|id: &u64, _| live_ids.lock().unwrap().push(*id))
            .on_percent(|_| panic!("an open channel has no output total")),
    );
    let publish = async move {
        for row in articles() {
            sender.send(row).await.unwrap();
        }
    };
    let (streamed, ()) = tokio::join!(
        rows_cursor.try_for_each::<linqr_stream::FeedError, _>(async |_| Ok(())),
        publish
    );
    let streamed = streamed?;
    assert_eq!(live_ids.into_inner().unwrap(), local_ids);
    assert_eq!(
        (
            streamed.progress.seen,
            streamed.progress.yielded,
            streamed.progress.output_percent()
        ),
        (Some(4), 2, None)
    );

    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_table = sqlite_db.create_table::<NewsArticle>()?;
    sqlite_db.insert(&data)?;
    let cursor_ids = Mutex::new(Vec::new());
    let percent = Mutex::new(Vec::new());
    let sqlite_report = (&sqlite_table)
        .apply(&plan)
        .rows()
        .monitor(
            Monitor::new()
                .on_item(|id: &u64, _| cursor_ids.lock().unwrap().push(*id))
                .on_percent(|p| percent.lock().unwrap().push(p)),
        )
        .try_for_each::<linqr_store::StorageError, _>(async |_| Ok(()))
        .await?;
    assert_eq!(cursor_ids.into_inner().unwrap(), local_ids);
    assert_eq!(sqlite_report.progress.facts, RunFacts::output(2));
    assert_eq!(percent.into_inner().unwrap(), [0, 50, 100]);

    if let Some(db) = live::database() {
        let scratch = live::Scratch::seeded(db, &data)?;
        let uri = live::discover_uri().expect("scratch database is available");
        let mongo_db = Mongo::connect(&uri, db.name()).await?;
        let source = mongo_db.collection_named::<NewsArticle>(scratch.0.name());
        let cursor_ids = Mutex::new(Vec::new());
        let percent = Mutex::new(Vec::new());
        let remote = (&source)
            .apply(&plan)
            .rows()
            .monitor(
                Monitor::new()
                    .on_item(|id: &u64, _| cursor_ids.lock().unwrap().push(*id))
                    .on_percent(|p| percent.lock().unwrap().push(p)),
            )
            .try_for_each::<linqr_store::StorageError, _>(async |_| Ok(()))
            .await?;
        assert_eq!(cursor_ids.into_inner().unwrap(), local_ids);
        assert_eq!(remote.progress.facts, RunFacts::output(2));
        assert_eq!(percent.into_inner().unwrap(), [0, 50, 100]);
    }
    Ok(())
}

#[tokio::test]
async fn one_ordered_plan_pulls_the_same_pages_from_vec_and_databases() -> anyhow::Result<()> {
    let plan = NewsArticle::plan()
        .order_by(|a| (a.pinned.desc(), a.id))
        .skip(1)
        .take(3)
        .select(|a| a.id);
    let data = articles();
    let mut local = data.apply(&plan).rows();
    let first = local.pull_sync(1)?;
    let rest = local.pull_sync(4)?;
    assert_eq!(
        (first.as_deref(), rest.as_deref()),
        (Some(&[4][..]), Some(&[1, 3][..]))
    );
    assert_eq!(
        (local.position(), local.total(), local.percent()),
        (3, Some(3), Some(100))
    );

    let sqlite_db = Sqlite::in_memory()?;
    let sql = sqlite_db.create_table::<NewsArticle>()?;
    sqlite_db.insert(&data)?;
    let mut cursor = (&sql).apply(&plan).rows();
    assert_eq!((cursor.position(), cursor.total()), (0, None));
    assert_eq!(cursor.pull(1).await?, first);
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (1, Some(3), Some(33))
    );
    assert_eq!(cursor.pull(4).await?, rest);
    assert_eq!(cursor.pull(1).await?, None);
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (3, Some(3), Some(100))
    );

    if let Some(db) = live::database() {
        let scratch = live::Scratch::seeded(db, &data)?;
        let uri = live::discover_uri().expect("scratch database is available");
        let mongo_db = Mongo::connect(&uri, db.name()).await?;
        let mongo = mongo_db.collection_named::<NewsArticle>(scratch.0.name());
        let mut cursor = (&mongo).apply(&plan).rows();
        assert_eq!(cursor.pull(1).await?, first);
        assert_eq!(cursor.pull(4).await?, rest);
        assert_eq!(cursor.pull(1).await?, None);
        assert_eq!(
            (cursor.position(), cursor.total(), cursor.percent()),
            (3, Some(3), Some(100))
        );
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_pull_preserves_buffer_and_drop_releases_the_cursor() {
    struct HangingCursor {
        first: Option<u64>,
        dropped: Arc<AtomicBool>,
    }

    struct MaybePending(Option<u64>);

    impl Future for MaybePending {
        type Output = Result<Option<u64>, Infallible>;
        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            match self.0.take() {
                Some(v) => Poll::Ready(Ok(Some(v))),
                None => Poll::Pending,
            }
        }
    }

    impl AsyncCursor for HangingCursor {
        type Item = u64;
        type Error = Infallible;
        type NextFuture<'c> = MaybePending;

        fn next_item(&mut self) -> Self::NextFuture<'_> {
            MaybePending(self.first.take())
        }
    }

    impl Drop for HangingCursor {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    struct HangingSource(Arc<AtomicBool>);

    impl LinqSource for HangingSource {
        type Entity = NewsArticle;
        type Family = linqr::AsyncAdapter;
    }

    impl RowSource<u64, Projected> for HangingSource {
        type Item = u64;
        type Error = Infallible;
        type Cursor<'a> = HangingCursor;
        type OpenFuture<'a> = Ready<Result<(RunFacts, HangingCursor), Infallible>>;

        fn initial_facts(&self, _: &linqr::ir::LogicalPlan<NewsArticle>) -> RunFacts {
            RunFacts::output(2)
        }

        fn open_rows<'a>(self, _: Plan<NewsArticle, u64, Projected>) -> Self::OpenFuture<'a> {
            std::future::ready(Ok((
                RunFacts::output(2),
                HangingCursor {
                    first: Some(1),
                    dropped: self.0,
                },
            )))
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let plan = NewsArticle::plan().select(|a| a.id);
    let mut rows = Rows::new(HangingSource(dropped.clone()), plan);
    let mut pull = Box::pin(rows.pull(2));
    assert_eq!(futures_util::poll!(&mut pull), Poll::Pending);
    drop(pull);
    assert!(!dropped.load(Ordering::Relaxed));
    assert_eq!(
        (rows.position(), rows.total(), rows.percent()),
        (0, Some(2), Some(0))
    );
    assert_eq!(rows.pull(1).await, Ok(Some(vec![1])));
    assert_eq!(rows.position(), 1);
    drop(rows);
    assert!(dropped.load(Ordering::Relaxed));
}

#[tokio::test]
async fn bare_entities_run_on_every_provider() -> Result<(), Box<dyn std::error::Error>> {
    let data = articles();
    let schema = NewsArticle::schema();
    assert_eq!(schema.entity, "NewsArticle");
    assert_eq!(schema.columns[5].path, ["byline", "author"]);
    assert_eq!(
        linqr_sqlite::table_name(schema),
        "news_articles",
        "snake case, plural"
    );
    let columns: Vec<String> = schema
        .columns
        .iter()
        .map(linqr_sqlite::column_name)
        .collect();
    assert_eq!(
        columns,
        [
            "id",
            "title",
            "pinned",
            "words",
            "stage",
            "byline_author",
            "byline_editor"
        ]
    );

    let plan = NewsArticle::plan()
        .query(|a| a.stage != Stage::Draft && (a.pinned || a.byline.editor.is_some()))
        .query(q!(|a| a.stage >= Stage::Review && a.words > 500))
        .order_by(q!(|a| ((a.stage, SortDir::Desc), a.id)));

    let in_memory: Vec<&NewsArticle> = data.apply(&plan).all().run()?;
    assert_eq!(
        in_memory.iter().map(|a| a.id).collect::<Vec<_>>(),
        [1, 4, 2]
    );

    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_table = sqlite_db.create_table::<NewsArticle>()?;
    sqlite_db.insert(&data)?;
    let from_sqlite: Vec<NewsArticle> = (&sqlite_table).apply(&plan).all().await?;
    assert_eq!(ids(&from_sqlite), [1, 4, 2]);

    let json_db = JsonDoc::new();
    json_db.replace(&data)?;
    let docs = json_db.collection::<NewsArticle>();
    let from_docs: Vec<NewsArticle> = (&docs).apply(&plan).all().run()?;
    assert_eq!(ids(&from_docs), [1, 4, 2]);

    for rows in [&from_sqlite, &from_docs] {
        let bo = &rows[2];
        assert_eq!(
            (
                bo.title.as_str(),
                bo.byline.author.as_str(),
                bo.byline.editor.as_deref()
            ),
            ("Rust 2.0", "bo", None)
        );
        assert!(matches!(bo.stage, Stage::Review) && bo.pinned);
    }
    let authors: Vec<(u64, String)> = (&docs)
        .query(|a| a.byline.editor == None::<&str>)
        .order_by(|a| a.id)
        .select(|a| (a.id, a.byline.author))
        .all()
        .run()?;
    assert_eq!(authors, [(2, "bo".to_string()), (3, "ana".to_string())]);

    if let Some(db) = live::database() {
        let mongo = live::Scratch::seeded(db, &data)?;
        let from_mongo: Vec<NewsArticle> = (&mongo.0).apply(&plan).all().run()?;
        assert_eq!(ids(&from_mongo), [1, 4, 2]);
        assert_eq!(from_mongo[2].byline.editor, None);
        assert!(matches!(from_mongo[0].stage, Stage::Published));
        assert_eq!(
            (&mongo.0.scoped(|a| a.byline.author == "ana"))
                .query(|_| true)
                .count()
                .run()?,
            2
        );
    }
    Ok(())
}
