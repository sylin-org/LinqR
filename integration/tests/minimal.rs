//! Entities declared with `#[derive(Queryable)]` and nothing else, on every provider: no
//! `Clone`, no `serde`, no attribute for the nested struct or the table name.

use linqr::prelude::*;
use linqr_jsondoc::{AsyncJsonDocDb, JsonDocStore};
use linqr_mongodb::live;
use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
use std::sync::Arc;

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
        byline: Byline { author: author.into(), editor: editor.map(str::to_owned) },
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
async fn one_watched_plan_runs_on_vec_live_channel_and_databases() -> anyhow::Result<()> {
    let plan = NewsArticle::plan().query(|a| a.pinned).select(|a| a.id);
    let data = articles();
    let mut local_ids = Vec::new();
    let local = data.apply(&plan).on_each(|id| local_ids.push(id)).run()?;
    assert_eq!(local_ids, [2, 4]);
    assert_eq!(local.facts, RunFacts::input(4));

    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let feed = linqr_stream::Feed::new(futures_util::stream::unfold(receiver, |mut rx| async {
        rx.recv().await.map(|row| (row, rx))
    }));
    let mut live_ids = Vec::new();
    let watch = feed.apply(&plan).on_each(|id| live_ids.push(id))
        .on_percent(|_| panic!("an open channel has no total"));
    let publish = async move {
        for row in articles() {
            sender.send(row).await.unwrap();
        }
    };
    let (streamed, ()) = tokio::join!(watch.run(), publish);
    let streamed = streamed?;
    assert_eq!(live_ids, local_ids);
    assert_eq!((streamed.seen, streamed.yielded, streamed.percent()), (Some(4), 2, None));

    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?))
        .with_exact_output_total();
    let mut cursor_ids = Vec::new();
    let mut percent = Vec::new();
    let remote = sqlite.apply(&plan).on_each(|id| cursor_ids.push(id))
        .on_percent(|p| percent.push(p)).await?;
    assert_eq!(cursor_ids, local_ids);
    assert_eq!(remote.facts, RunFacts::output(2));
    assert_eq!(percent, [0, 50, 100]);

    if let Some(db) = live::database() {
        let scratch = live::Scratch::seeded(db, &data)?;
        let uri = live::discover_uri().expect("scratch database is available");
        let source = linqr_mongodb::AsyncMongoCollection::<NewsArticle>::connect(
            &uri, db.name(), scratch.0.collection().name(),
        ).await?.with_exact_output_total();
        let mut cursor_ids = Vec::new();
        let mut percent = Vec::new();
        let remote = source.apply(&plan).on_each(|id| cursor_ids.push(id))
            .on_percent(|p| percent.push(p)).await?;
        assert_eq!(cursor_ids, local_ids);
        assert_eq!(remote.facts, RunFacts::output(2));
        assert_eq!(percent, [0, 50, 100]);
    }
    Ok(())
}

#[tokio::test]
async fn one_ordered_plan_pulls_the_same_pages_from_vec_and_databases() -> anyhow::Result<()> {
    let plan = NewsArticle::plan().order_by(|a| (a.pinned.desc(), a.id))
        .skip(1).take(3).select(|a| a.id);
    let data = articles();
    let mut local = data.apply(&plan).paging();
    let first = local.pull(1)?;
    let rest = local.pull(4)?;
    assert_eq!((first.as_deref(), rest.as_deref()), (Some(&[4][..]), Some(&[1, 3][..])));
    assert_eq!((local.position(), local.total(), local.percent()), (3, Some(3), Some(100)));

    let sql = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));
    for counted in [false, true] {
        let sql = if counted { sql.clone().with_exact_output_total() } else { sql.clone() };
        let mut cursor = sql.apply(&plan).paging();
        assert_eq!((cursor.position(), cursor.total()), (0, None));
        assert_eq!(cursor.pull(1).await?, first);
        assert_eq!((cursor.position(), cursor.total(), cursor.percent()), (1, counted.then_some(3), counted.then_some(33)));
        assert_eq!(cursor.pull(4).await?, rest);
        assert_eq!(cursor.pull(1).await?, None);
        assert_eq!((cursor.position(), cursor.total(), cursor.percent()), (3, counted.then_some(3), counted.then_some(100)));
    }
    if let Some(db) = live::database() {
        let scratch = live::Scratch::seeded(db, &data)?;
        let uri = live::discover_uri().expect("scratch database is available");
        let mongo = linqr_mongodb::AsyncMongoCollection::<NewsArticle>::connect(
            &uri, db.name(), scratch.0.collection().name(),
        ).await?.with_exact_output_total();
        let mut cursor = mongo.apply(&plan).paging();
        assert_eq!(cursor.pull(1).await?, first);
        assert_eq!(cursor.pull(4).await?, rest);
        assert_eq!(cursor.pull(1).await?, None);
        assert_eq!((cursor.position(), cursor.total(), cursor.percent()), (3, Some(3), Some(100)));
    }
    Ok(())
}

#[tokio::test]
async fn cancelling_a_partial_pull_closes_the_cursor_without_delivering_rows() {
    use linqr::paging::{AsyncPager, AsyncRows, PageError};
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Poll;

    struct Rows {
        first: Option<u32>,
        dropped: Arc<AtomicBool>,
    }

    impl AsyncRows for Rows {
        type Row = u32;
        type Error = Infallible;

        async fn next(&mut self) -> Result<Option<u32>, Infallible> {
            match self.first.take() {
                Some(row) => Ok(Some(row)),
                None => std::future::pending().await,
            }
        }
    }

    impl Drop for Rows {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let rows = Rows { first: Some(1), dropped: dropped.clone() };
    let mut pages = AsyncPager::new(std::future::ready(Ok((RunFacts::output(2), rows))));
    let mut pull = Box::pin(pages.pull(2));
    assert_eq!(futures_util::poll!(&mut pull), Poll::Pending);
    drop(pull);
    assert!(dropped.load(Ordering::Relaxed));
    assert_eq!((pages.position(), pages.total(), pages.percent()), (0, Some(2), Some(0)));
    assert_eq!(pages.pull(1).await, Err(PageError::Closed));
}

#[tokio::test]
async fn bare_entities_run_on_every_provider() -> Result<(), Box<dyn std::error::Error>> {
    let data = articles();
    // The entity says what it is; the SQLite adapter decides what it is called in storage.
    let schema = NewsArticle::schema();
    assert_eq!(schema.entity, "NewsArticle");
    assert_eq!(schema.columns[5].path, ["byline", "author"]);
    assert_eq!(linqr_sqlite::table_name(schema), "news_articles", "snake case, plural");
    let columns: Vec<String> = schema.columns.iter().map(linqr_sqlite::column_name).collect();
    assert_eq!(columns, ["id", "title", "pinned", "words", "stage", "byline_author", "byline_editor"]);

    // One detached plan: both frontends, an enum ordered by declaration, a nested nullable path.
    let plan = NewsArticle::plan()
        .query(|a| !matches!(a.stage, Stage::Draft) && (a.pinned || a.byline.editor.is_some()))
        .query(q!(|a| a.stage >= Stage::Review && a.words > 500))
        .order_by(q!(|a| ((a.stage, SortDir::Desc), a.id)));

    let in_memory: Vec<&NewsArticle> = data.apply(&plan).collect_into().unwrap();
    assert_eq!(in_memory.iter().map(|a| a.id).collect::<Vec<_>>(), [1, 4, 2]);

    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));
    let from_sqlite: Vec<NewsArticle> = sqlite.apply(&plan).await?;
    assert_eq!(ids(&from_sqlite), [1, 4, 2]);

    let docs = AsyncJsonDocDb::new(Arc::new(JsonDocStore::new(&data)?));
    let from_docs: Vec<NewsArticle> = docs.apply(&plan).await?;
    assert_eq!(ids(&from_docs), [1, 4, 2]);

    // Rows come back whole: nested struct, enum and `None` included.
    for rows in [&from_sqlite, &from_docs] {
        let bo = &rows[2];
        assert_eq!((bo.title.as_str(), bo.byline.author.as_str(), bo.byline.editor.as_deref()), ("Rust 2.0", "bo", None));
        assert!(matches!(bo.stage, Stage::Review) && bo.pinned);
    }
    let authors: Vec<(u64, String)> = docs.query(|a| a.byline.editor == None::<&str>).order_by(|a| a.id).select(|a| (a.id, a.byline.author)).await?;
    assert_eq!(authors, [(2, "bo".to_string()), (3, "ana".to_string())]);

    if let Some(db) = live::database() {
        let mongo = live::Scratch::seeded(db, &data)?;
        let from_mongo: Vec<NewsArticle> = mongo.0.apply(&plan).to_vec()?;
        assert_eq!(ids(&from_mongo), [1, 4, 2]);
        assert_eq!(from_mongo[2].byline.editor, None);
        assert!(matches!(from_mongo[0].stage, Stage::Published));
        assert_eq!(mongo.0.scoped(|a| a.byline.author == "ana").query(|_| true).count()?, 2);
    }
    Ok(())
}
