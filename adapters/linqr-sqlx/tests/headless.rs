//! SQLite through SQLx on a separate, unmodified reader connection.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr_conformance::{AsyncStoreFixture, CapabilityTag, TckEntity, certify_async};
use linqr_sqlite::{Sqlite, SqliteDriver};
use linqr_sqlx::{Db, SqlxSqlite, SqlxSqliteDriver, StorageError};
use std::cell::RefCell;
use std::collections::HashSet;

struct Headless<'a> {
    rt: &'a tokio::runtime::Runtime,
    writer: Db<'static, SqliteDriver>,
    reader: Db<'static, SqlxSqliteDriver<'static>>,
    tables: RefCell<HashSet<String>>,
    fail: bool,
}

impl AsyncStoreFixture for Headless<'_> {
    type Driver = SqlxSqliteDriver<'static>;
    const NAME: &'static str = "linqr-sqlx (SQLite)";
    const SIGNED_STORAGE: bool = true;

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        seed: &[T],
    ) -> Result<linqr_store::Dataset<'static, Self::Driver, T>, StorageError> {
        if self.fail && !self.tables.borrow().is_empty() {
            return Err(StorageError::engine("injected seed failure"));
        }
        let name = format!("{}_{}", T::schema().entity, slot);
        if self.tables.borrow_mut().insert(name.clone()) {
            self.writer.create_table_named::<T>(&name)?;
        }
        self.writer.replace_rows_named(&name, seed)?;
        Ok(self.reader.dataset_named(name))
    }
}

#[test]
fn sqlx_sqlite_certifies_the_headless_subset() -> anyhow::Result<()> {
    const CHILD: &str = "LINQR_HEADLESS_CHILD";
    if let Ok(mode) = std::env::var(CHILD) {
        certify(mode == "failure")?;
        println!("completed certification case {mode}");
        return Ok(());
    }
    for mode in ["success", "failure"] {
        let scratch = tempfile::tempdir()?;
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args([
            "--exact",
            "sqlx_sqlite_certifies_the_headless_subset",
            "--nocapture",
        ])
        .env(CHILD, mode);
        for var in ["TEMP", "TMP", "TMPDIR"] {
            cmd.env(var, scratch.path());
        }
        let output = cmd.output()?;
        let leftovers = std::fs::read_dir(scratch.path())?.collect::<Result<Vec<_>, _>>()?;
        assert!(
            leftovers.is_empty(),
            "{mode}: leaked {leftovers:?}, {output:?}"
        );
        assert!(output.status.success(), "{mode}: {output:?}");
        assert!(
            String::from_utf8(output.stdout)?
                .contains(&format!("completed certification case {mode}"))
        );
        scratch.close()?;
    }
    Ok(())
}

fn certify(fail: bool) -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let writer = Sqlite::open(file.path())?;
    let pool = rt.block_on(async {
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(file.path())
                    .read_only(true),
            )
            .await
    })?;
    let fixture = Headless {
        rt: &rt,
        writer,
        reader: SqlxSqlite::from_pool(pool),
        tables: RefCell::default(),
        fail,
    };
    let report = certify_async(&fixture);
    if !fail {
        let local = linqr_conformance::certify_local_async(&fixture, 256)
            .unwrap_or_else(|why| panic!("{why}"));
        for cap in [
            CapabilityTag::CaseFold,
            CapabilityTag::CheckedSum,
            CapabilityTag::GroupByAggregate,
            CapabilityTag::GroupedSeek,
            CapabilityTag::TextPattern,
        ] {
            assert!(local.verified_capabilities.contains(&cap), "{cap:?}");
        }
    }
    // Dropping the pool can leave its SQLite worker holding the file on
    // Windows. Wait for release while the runtime can still drive cleanup.
    rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture.reader.pool().unwrap().close(),
        )
        .await
    })?;
    let path = file.path().to_owned();
    drop(fixture.reader);
    drop(fixture.writer);
    drop(rt);
    file.close()?;
    assert!(!path.try_exists()?);
    if fail {
        assert!(report.is_err_and(|why| why.contains("injected seed failure")));
        return Ok(());
    }
    let report = report.unwrap_or_else(|e| panic!("{e}"));
    matrix::check(&report);
    assert!(report.is_compliant(), "{:?}", report.outcomes);
    use CapabilityTag::*;
    let expected = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|tag| {
            !matches!(
                tag,
                CheckedProjection
                    | ArrayColumn
                    | CaseFold
                    | CheckedSum
                    | CountAndCheckedSum
                    | DecimalColumnAndArith
                    | DistinctStage
                    | ExactDecimalDivision
                    | GroupByAggregate
                    | InnerJoinProjectAndGroup
                    | MultiBlockStageBarrier
                    | TextPattern
                    | UnsignedAndFloatArith
                    | VectorDistance
                    | WholeQueryExtremesAndAvg
                    | NonEquiOuterJoin
                    | DurationColumn
                    | AnalyticWindow
            )
        })
        .collect();
    assert_eq!(report.verified_capabilities, expected);
    Ok(())
}

#[tokio::test]
async fn sqlite_verifiers_require_complete_unique_indexes() -> anyhow::Result<()> {
    use linqr::prelude::*;
    use linqr_store::SchemaDrift;

    #[derive(Queryable)]
    struct Item {
        #[linqr(key)]
        id: i64,
        value: i64,
    }
    let file = tempfile::NamedTempFile::new()?;
    let db = Sqlite::open(file.path())?.blocking();
    db.execute_batch(
        "CREATE TABLE mixed(id INTEGER NOT NULL, value INTEGER NOT NULL);
         CREATE UNIQUE INDEX expr ON mixed(id, abs(value));
         CREATE UNIQUE INDEX subset ON mixed(id) WHERE value > 0;
         INSERT INTO mixed VALUES (1, 1), (1, -2);
         CREATE TABLE plain(id INTEGER NOT NULL UNIQUE, value INTEGER NOT NULL);
         CREATE UNIQUE INDEX other ON plain(abs(value), id);
         CREATE TABLE pair(id INTEGER NOT NULL, value INTEGER NOT NULL, UNIQUE(value,id));",
    )?;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(file.path())
                .read_only(true),
        )
        .await?;
    let reader = SqlxSqlite::pool(&pool);
    for name in ["plain", "pair", "mixed"] {
        for result in [
            db.table_named::<Item>(name).verify(),
            reader.table_named::<Item>(name).verify().await,
        ] {
            if name == "plain" {
                result?;
            } else {
                assert!(matches!(result.unwrap_err().reason::<SchemaDrift>(),
                    Some(SchemaDrift::MissingUniqueKey { columns, .. }) if columns == &["id"]));
            }
        }
    }
    pool.close().await;
    drop(db);
    file.close()?;
    Ok(())
}

#[tokio::test]
async fn sqlite_verifiers_require_non_null_key_evidence() -> anyhow::Result<()> {
    use linqr::prelude::*;
    use linqr_store::SchemaDrift;

    #[derive(Queryable)]
    struct Label {
        #[linqr(key)]
        id: String,
    }
    #[derive(Queryable)]
    struct Number {
        #[linqr(key)]
        id: i64,
    }
    #[derive(Queryable)]
    struct Pair {
        #[linqr(key)]
        id: i64,
        #[linqr(key)]
        part: i64,
    }

    let file = tempfile::NamedTempFile::new()?;
    let db = Sqlite::open(file.path())?.blocking();
    db.execute_batch(
        "CREATE TABLE nullable(id TEXT PRIMARY KEY);
         INSERT INTO nullable VALUES (NULL), (NULL);
         CREATE TABLE descending(id INTEGER PRIMARY KEY DESC);
         CREATE TABLE ordinary(id INT PRIMARY KEY);
         CREATE TABLE composite(id INTEGER, part INTEGER NOT NULL, PRIMARY KEY(id,part));
         CREATE TABLE alias(id INTEGER PRIMARY KEY);
         CREATE TABLE strict_key(id TEXT PRIMARY KEY) STRICT;
         CREATE TABLE without_rowid(id TEXT PRIMARY KEY) WITHOUT ROWID;
         CREATE TABLE complete(id INTEGER NOT NULL, part INTEGER NOT NULL, UNIQUE(part,id));",
    )?;
    db.create_table_named::<Label>("managed")?;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(file.path())
                .read_only(true),
        )
        .await?;
    let reader = SqlxSqlite::pool(&pool);
    macro_rules! verify {
        ($ty:ty, $name:expr, $nullable:expr) => {
            for result in [
                db.table_named::<$ty>($name).verify(),
                reader.table_named::<$ty>($name).verify().await,
            ] {
                if $nullable {
                    assert!(matches!(result.unwrap_err().reason::<SchemaDrift>(),
                        Some(SchemaDrift::NullabilityMismatch { column, .. }) if column == "id"), "{}", $name);
                } else {
                    result?;
                }
            }
        };
    }
    verify!(Label, "nullable", true);
    verify!(Number, "descending", true);
    verify!(Number, "ordinary", true);
    verify!(Pair, "composite", true);
    verify!(Number, "alias", false);
    verify!(Pair, "complete", false);
    for name in ["strict_key", "without_rowid", "managed"] {
        verify!(Label, name, false);
    }
    pool.close().await;
    drop(db);
    file.close()?;
    Ok(())
}

#[tokio::test]
async fn sqlite_seeks_check_the_current_binding_on_pools_and_transactions() -> anyhow::Result<()> {
    use linqr::prelude::*;
    use linqr_sqlite::HistoryRetention::Unbounded;
    #[derive(Queryable, Debug)]
    struct Sample {
        #[linqr(key)]
        id: i64,
        value: i64,
    }
    let file = tempfile::NamedTempFile::new()?;
    let db = Sqlite::open(file.path())?.blocking();
    let rows = [Sample { id: 1, value: 2 }, Sample { id: 1, value: 1 }];
    db.open_history::<Sample>("history", Unbounded)?
        .append(&rows)?;
    db.create_table_named::<Sample>("live")?;
    db.insert_named(
        "live",
        &[Sample { id: 1, value: 1 }, Sample { id: 2, value: 2 }],
    )?;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(file.path()))
        .await?;
    let reader = SqlxSqlite::pool(&pool);
    let live = reader.table_named::<Sample>("live");
    let page = live.order_by(|r| r.id).seek_after(None, 1).await?;
    let history = reader.table_named::<Sample>("history");
    assert_eq!(
        history
            .order_by(|r| (r.id, r.value))
            .take(1)
            .select(|r| r.value)
            .all()
            .await?,
        [1]
    );
    for after in [None, page.next_cursor.as_ref()] {
        assert!(
            matches!(history.order_by(|r| r.id).seek_after(after, 1).await,
            Err(SeekError::Source(e)) if e.is_refusal())
        );
    }
    let report = Sample::plan()
        .group_by(|r| r.value)
        .select(|g| (g.key(), g.count()))
        .order_by(|r| r.0);
    let first = report.on(&history).seek_after(None, 1).await?;
    assert_eq!(first.items, [(1, 1)]);
    let mut tx = pool.begin().await?;
    let tx_db = SqlxSqlite::tx(&mut tx);
    let named = tx_db.table_named::<Sample>("history");
    let last = report
        .on(&named)
        .seek_after(first.next_cursor.as_ref(), 1)
        .await?;
    assert_eq!(last.items, [(2, 1)]);
    assert!(!last.has_more);
    assert!(matches!(named.order_by(|r| r.id).seek_after(None, 1).await,
        Err(SeekError::Source(e)) if e.is_refusal()));
    tx.rollback().await?;
    pool.close().await;
    drop(db);
    file.close()?;
    Ok(())
}

#[tokio::test]
async fn dropping_a_prefetched_cursor_returns_the_only_connection() -> anyhow::Result<()> {
    use linqr::prelude::*;
    use tokio::time::{Duration, timeout};

    #[derive(Queryable)]
    struct Job {
        id: i64,
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    // More rows than the sink can prefetch. Losing the connection also
    // loses this private database, so a successful recount proves reuse.
    sqlx::query(
        "CREATE TABLE jobs AS WITH RECURSIVE seq(id) AS (
        SELECT 1 UNION ALL SELECT id + 1 FROM seq WHERE id < 256
    ) SELECT id FROM seq",
    )
    .execute(&pool)
    .await?;
    let db = SqlxSqlite::pool(&pool);
    let jobs = db.table_named::<Job>("jobs");
    let deadline = Duration::from_secs(5);
    let mut pages = jobs
        .order_by(|r| r.id)
        .select(|r| r.id)
        .with_total()
        .chunks(2)?;
    assert_eq!(timeout(deadline, pages.next()).await??, Some(vec![1, 2]));
    assert_eq!(pages.total(), Some(256));
    assert!(pool.try_acquire().is_none());
    drop(pages);
    assert_eq!(timeout(deadline, jobs.count()).await??, 256);
    timeout(deadline, pool.close()).await?;
    Ok(())
}
