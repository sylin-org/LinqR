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

    let in_memory: Vec<&NewsArticle> = data.apply(&plan).into();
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
        let from_mongo: Vec<NewsArticle> = mongo.0.apply(&plan).await?;
        assert_eq!(ids(&from_mongo), [1, 4, 2]);
        assert_eq!(from_mongo[2].byline.editor, None);
        assert!(matches!(from_mongo[0].stage, Stage::Published));
        assert_eq!(mongo.0.scoped(|a| a.byline.author == "ana").query(|_| true).count().await?, 2);
    }
    Ok(())
}
