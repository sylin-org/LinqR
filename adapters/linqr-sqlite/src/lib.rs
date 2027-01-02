//! Run LinqR queries on managed SQLite databases with bundled `rusqlite`.
//!
//! Open a database with [`Sqlite::in_memory`], [`Sqlite::open`], or [`Sqlite::from_connection`] to
//! get a [`Db<'static, SqliteDriver>`](linqr_store::Db), then create and query [`Table`] handles
//! on a worker thread. For queries on the current thread call `db.blocking()`
//! before obtaining a table. Both handles share the same connection.
//!
//! [`SqliteCompiler`] lowers a [`PhysicalTemplate`] into SQL and a
//! binding recipe. Managed connections register `_linqr_*` scalar and aggregate UDFs for checked
//! arithmetic and full-Unicode case folding; headless SQL compilation ([`compile_sqlite`],
//! [`SqliteStatement::predicate`]) refuses expressions that require those functions.
//!
//! # Example
//!
//! ```
//! use linqr::prelude::*;
//! use linqr_sqlite::Sqlite;
//!
//! #[derive(Queryable)]
//! struct Ticket {
//!     id: i64,
//!     open: bool,
//!     assignee: Option<String>,
//!     points: i64,
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let db = Sqlite::in_memory()?.blocking();
//!     let tickets = db.create_table::<Ticket>()?;
//!     db.insert(&[
//!         Ticket { id: 41, open: true, assignee: None, points: 3 },
//!         Ticket { id: 42, open: true, assignee: Some("Jo".into()), points: 8 },
//!         Ticket { id: 43, open: true, assignee: None, points: 13 },
//!     ])?;
//!
//!     let unassigned = Ticket::value(|t| t.open && t.assignee.is_none());
//!     let ids = tickets.query(&unassigned).order_by(|t| t.id).select(|t| t.id).all()?;
//!     let points = tickets.query(&unassigned).sum(|t| t.points)?;
//!
//!     assert_eq!((ids, points), (vec![41, 43], 16));
//!     Ok(())
//! }
//! ```

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod catalog;
mod driver;
mod emission;
mod history;
pub use history::{HistoryRetention, HistorySchemaPolicy, HistoryTable};
mod udf;

pub use driver::{SqliteCursor, SqliteDriver};
pub use emission::{SqliteStatement, compile_sqlite, sqlite_emission_cache_stats};

pub use linqr_store::sql::{
    BindRecipe, ChunkList, PlaceholderStyle, RelationalDialect, RelationalShapeRefusal,
    RelationalValue, RelationalValueIssue, bind_relational_params, column_name, compile_relational,
    compile_relational_where, quote_ident, relational, sql, table_name,
};
pub use linqr_store::{Db, Table};

use driver::map_relational_issue;
use linqr_store::{
    ArtifactCache, ArtifactCacheStats, PhysicalTemplate, PlanCompiler, Scalar, StorageError,
    ValueType,
};
use rusqlite::{Connection, types::Value as SqlValue};
use std::path::Path;
use std::sync::Arc;
use udf::engine;

/// Entry point for opening or attaching managed SQLite databases.
pub struct Sqlite;

impl Sqlite {
    /// Opens a fresh, isolated in-memory SQLite database with all checked LinqR UDFs registered.
    pub fn in_memory() -> Result<Db<'static, SqliteDriver>, StorageError> {
        let conn = Connection::open_in_memory().map_err(engine)?;
        Self::from_connection(conn)
    }

    /// Opens or creates a SQLite database file at `path` with all checked LinqR UDFs registered.
    pub fn open(path: impl AsRef<Path>) -> Result<Db<'static, SqliteDriver>, StorageError> {
        let conn = Connection::open(path.as_ref()).map_err(engine)?;
        Self::from_connection(conn)
    }

    /// Wraps an existing [`rusqlite::Connection`], registering all checked LinqR UDFs on it.
    pub fn from_connection(conn: Connection) -> Result<Db<'static, SqliteDriver>, StorageError> {
        Ok(Db::new(SqliteDriver::from_connection(conn)?))
    }
}

/// Why this adapter declines a query or a value. These are facts about this engine. One travels
/// inside a [`StorageError`] as its source: `error.reason::<SqliteRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SqliteRefusal {
    CheckedSum,
    SummaryShape,
    /// SQLite's text functions stop at a NUL character.
    EmbeddedNul {
        param_index: usize,
    },
    /// SQLite stores NaN as NULL.
    NonFiniteFloat,
    /// SQLite integers are signed 64-bit.
    UnsignedOverflow {
        value: u64,
    },
    /// Headless SQLite cannot evaluate checked decimal arithmetic or averages without UDFs.
    DecimalArithmetic,
    /// SQLite's native pattern operators have different wildcard rules.
    TextPattern,
    /// Headless SQLite cannot evaluate checked integer arithmetic without UDFs.
    IntegerArithmetic,
    FloatMembership,
    NullableKey,
    /// Invalid managed history configuration, schema, or write mode.
    History(&'static str),
    /// Multi-table joins and semi-joins require all input tables to belong to the same database.
    CrossDatabaseJoin,
    /// Unhandled relational expression operator.
    UnsupportedOperator(&'static str),
    /// Unhandled core column type.
    UnsupportedColumnType(String),
    /// Unhandled core scalar value.
    UnsupportedValue(String),
}

impl std::fmt::Display for SqliteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CheckedSum => f.write_str("standalone checked sum is not supported by SQLite"),
            Self::SummaryShape => f.write_str("SQLite summaries require a signed integer total, an accessible rowid, and infallible expressions"),
            Self::EmbeddedNul { param_index } => write!(f, "value {param_index} is text with a NUL character, which SQLite's text functions stop at"),
            Self::NonFiniteFloat => f.write_str("SQLite stores NaN as NULL, and LinqR has no infinite floats"),
            Self::UnsignedOverflow { value } => write!(f, "{value} does not fit SQLite's signed 64-bit integer"),
            Self::DecimalArithmetic => f.write_str("headless SQLite cannot evaluate decimal arithmetic or averages"),
            Self::TextPattern => f.write_str("wildcard text predicates are unsupported"),
            Self::FloatMembership => f.write_str("headless SQLite cannot decode exact floating-point membership sets"),
            Self::History(reason) => f.write_str(reason),
            Self::NullableKey => f.write_str("managed SQLite tables require a non-null key"),
            Self::IntegerArithmetic => f.write_str("headless SQLite cannot evaluate checked integer arithmetic"),
            Self::CrossDatabaseJoin => f.write_str("all tables in a SQLite join must belong to the same database; use locally((left, right), max_rows) to execute across database boundaries"),
            Self::UnsupportedOperator(op) => write!(f, "SQLite does not support operator `{op}`"),
            Self::UnsupportedColumnType(ty) => write!(f, "SQLite does not support column type `{ty}`"),
            Self::UnsupportedValue(val) => write!(f, "SQLite does not support scalar value `{val}`"),
        }
    }
}
impl std::error::Error for SqliteRefusal {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteArtifact {
    pub sql: String,
    pub chunks: ChunkList,
    pub binds: Vec<BindRecipe>,
    /// The type of each selected value, to decode what SQLite returns.
    pub outputs: Vec<ValueType>,
}

impl SqliteArtifact {
    /// Returns the pre-rendered SQL string without allocating when all relation slots
    /// match their default schema table names, or renders with the custom `relations`.
    pub(crate) fn sql_for_relations<'a>(
        &'a self,
        relations: &[String],
    ) -> Result<std::borrow::Cow<'a, str>, StorageError> {
        if self.chunks.matches_default_tables(relations) {
            Ok(std::borrow::Cow::Borrowed(self.sql.as_str()))
        } else {
            self.chunks
                .render_with_tables(PlaceholderStyle::QuestionNumbered, relations)
                .map(std::borrow::Cow::Owned)
        }
    }
}

pub struct SqliteCompiler;

impl PlanCompiler for SqliteCompiler {
    type Artifact = SqliteArtifact;
    type Refusal = SqliteRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, SqliteRefusal> {
        Self::compile_for_dialect(tpl, RelationalDialect::SqliteChecked, false)
    }
}

impl From<RelationalShapeRefusal> for SqliteRefusal {
    fn from(reason: RelationalShapeRefusal) -> Self {
        match reason {
            RelationalShapeRefusal::UncheckedStandaloneSum => SqliteRefusal::CheckedSum,
            RelationalShapeRefusal::SummaryShape => SqliteRefusal::SummaryShape,
            RelationalShapeRefusal::TextPattern => SqliteRefusal::TextPattern,
            RelationalShapeRefusal::FloatMembership => SqliteRefusal::FloatMembership,
            RelationalShapeRefusal::UncheckedIntegerArithmetic => SqliteRefusal::IntegerArithmetic,
            RelationalShapeRefusal::UncheckedDecimalArithmetic => SqliteRefusal::DecimalArithmetic,
            RelationalShapeRefusal::UnsupportedOperator(op) => {
                SqliteRefusal::UnsupportedOperator(op)
            }
            _ => SqliteRefusal::UnsupportedOperator("unsupported relational query shape"),
        }
    }
}

impl SqliteCompiler {
    pub(crate) fn compile_for_dialect(
        tpl: &PhysicalTemplate,
        dialect: RelationalDialect,
        count_output: bool,
    ) -> Result<SqliteArtifact, SqliteRefusal> {
        let compiled = compile_relational(tpl, dialect, count_output)?;
        Ok(SqliteArtifact {
            sql: compiled.render_sql(PlaceholderStyle::QuestionNumbered),
            chunks: compiled.chunks,
            binds: compiled.binds,
            outputs: compiled.outputs,
        })
    }
}

// ============================================================================
// Artifact cache, keyed on the value-free `PhysicalTemplate`
// ============================================================================

pub struct CountedSqliteCompiler;

impl PlanCompiler for CountedSqliteCompiler {
    type Artifact = SqliteArtifact;
    type Refusal = SqliteRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, SqliteRefusal> {
        SqliteCompiler::compile_for_dialect(tpl, RelationalDialect::SqliteChecked, true)
    }
}

static ARTIFACT_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();
static COUNTED_ARTIFACT_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();

/// Cache activity for ordinary managed SQLite artifacts.
pub fn sqlite_cache_stats() -> ArtifactCacheStats {
    ARTIFACT_CACHE.stats()
}

/// Returns the compiled artifact and whether it was a cache hit.
pub fn compile_cached_sqlite(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<SqliteArtifact>, bool), SqliteRefusal> {
    ARTIFACT_CACHE.get_or_compile::<SqliteCompiler>(tpl)
}

/// Returns the compiled counted cursor artifact (`COUNT(*) OVER ()`) and whether it was a cache hit.
pub fn compile_cached_counted_sqlite(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<SqliteArtifact>, bool), SqliteRefusal> {
    COUNTED_ARTIFACT_CACHE.get_or_compile::<CountedSqliteCompiler>(tpl)
}

fn relational_to_sql(val: RelationalValue) -> SqlValue {
    match val {
        RelationalValue::Null => SqlValue::Null,
        RelationalValue::Bool(b) => SqlValue::Integer(i64::from(b)),
        RelationalValue::I64(n) => SqlValue::Integer(n),
        RelationalValue::F64(v) => SqlValue::Real(v),
        RelationalValue::Text(s) => SqlValue::Text(s),
        RelationalValue::Bytes(b) => SqlValue::Blob(b),
        RelationalValue::Date(_)
        | RelationalValue::Timestamp(_)
        | RelationalValue::Uuid(_)
        | RelationalValue::Array(..) => {
            unreachable!("SQLite uses integer, blob, and JSON bindings")
        }
    }
}

pub(crate) fn validate_and_bind_params(
    binds: &[BindRecipe],
    params: &[Scalar],
) -> Result<Vec<SqlValue>, StorageError> {
    let rel_vals = bind_relational_params(binds, params, RelationalDialect::SqliteHeadless)
        .map_err(map_relational_issue)?;
    Ok(rel_vals.into_iter().map(relational_to_sql).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;
    use std::future::{Future, IntoFuture};
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread;
    use std::time::{Duration, Instant};

    #[derive(Queryable, Debug, PartialEq)]
    struct Sensor {
        id: i64,
        tiny: i8,
        grade: char,
    }

    #[derive(Queryable, Debug, PartialEq)]
    struct Bucket {
        id: i64,
        val: i64,
        uval: u64,
        fval: f64,
        label: String,
    }

    struct WakeThread(thread::Thread);

    impl Wake for WakeThread {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on_waker<F: IntoFuture>(fut: F) -> F::Output {
        let caller = thread::current();
        let waker = Waker::from(Arc::new(WakeThread(caller)));
        let mut cx = Context::from_waker(&waker);
        let mut pinned = std::pin::pin!(fut.into_future());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(out) => return out,
                Poll::Pending => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "SQLite worker did not complete");
                    thread::park_timeout(remaining);
                }
            }
        }
    }

    #[test]
    fn out_of_range_stored_values_return_engine_error_instead_of_panicking() -> anyhow::Result<()> {
        let db = Sqlite::in_memory()?;
        let sensors_tbl = db.blocking().create_table::<Sensor>()?;
        let sensors = &sensors_tbl;
        db.insert_one(&Sensor {
            id: 1,
            tiny: 10,
            grade: 'A',
        })?;
        db.execute_batch("UPDATE sensors SET tiny = 300 WHERE id = 1;")?;

        let err = sensors.query(|s| s.id == 1).all().unwrap_err();
        assert!(matches!(err, StorageError::Engine(_)), "{err:?}");
        assert!(err.reason::<linqr::DecodeError>().is_some(), "{err:?}");

        let mut rows = sensors.query(|s| s.id == 1).stream();
        let linqr::PageError::Source(row_err) = rows.next().unwrap_err() else {
            panic!("expected a source error")
        };
        assert!(matches!(row_err, StorageError::Engine(_)), "{row_err:?}");
        assert!(
            row_err.reason::<linqr::DecodeError>().is_some(),
            "{row_err:?}"
        );

        db.execute_batch("UPDATE sensors SET tiny = 10, grade = 'AB' WHERE id = 1;")?;
        let char_err = block_on_waker(db.table::<Sensor>().select(|s| s.grade).all()).unwrap_err();
        assert!(matches!(char_err, StorageError::Engine(_)), "{char_err:?}");
        assert!(
            char_err.reason::<linqr::DecodeError>().is_some(),
            "{char_err:?}"
        );
        Ok(())
    }

    #[test]
    fn sqlite_async_dispatch_uses_worker_without_tokio_and_joins_on_drop() -> anyhow::Result<()> {
        let db = Sqlite::in_memory()?;
        let buckets = db.create_table::<Bucket>()?;
        db.insert(&[
            Bucket {
                id: 1,
                val: i64::MAX,
                uval: 10,
                fval: 1.5,
                label: "Straße".into(),
            },
            Bucket {
                id: 2,
                val: 1,
                uval: 2,
                fval: 2.5,
                label: "CAFÉ".into(),
            },
            Bucket {
                id: 3,
                val: -1,
                uval: 0,
                fval: 0.0,
                label: "alpha".into(),
            },
        ])?;

        // Associative i128 sum handles [i64::MAX, 1, -1] without intermediate overflow.
        let total = block_on_waker((&buckets).sum(|b| b.val))?;
        assert_eq!(total, i64::MAX);

        // Full-Unicode case folding via _linqr_lower / _linqr_upper.
        let folded: Vec<(String, String)> = block_on_waker(
            (&buckets)
                .order_by(|b| b.id)
                .select(|b| (b.label.to_lowercase(), b.label.to_uppercase()))
                .all(),
        )?;
        assert_eq!(
            folded,
            vec![
                ("straße".into(), "STRASSE".into()),
                ("café".into(), "CAFÉ".into()),
                ("alpha".into(), "ALPHA".into()),
            ]
        );

        // Drop `buckets` and `db` cleanly joins the worker thread.
        drop(buckets);
        drop(db);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn locked_connection_leaves_tokio_runtime_free() -> anyhow::Result<()> {
        let db = Sqlite::in_memory()?;
        let buckets = db.create_table::<Bucket>()?;
        db.insert_one(&Bucket {
            id: 1,
            val: 7,
            uval: 7,
            fval: 1.0,
            label: "x".into(),
        })?;

        let (locked, ready) = std::sync::mpsc::channel();
        let (release, unlock) = std::sync::mpsc::channel();
        let db_bg = db.clone();
        let holder = thread::spawn(move || {
            db_bg
                .with_connection(|_| {
                    locked.send(()).unwrap();
                    unlock
                        .recv_timeout(Duration::from_secs(5))
                        .expect("unlock signal")
                })
                .unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5))?;

        let probe = tokio::spawn(async move {
            tokio::task::yield_now().await;
            release.send(())
        });

        let (count, sum) = (&buckets).aggregate(|g| (g.count(), g.val.sum())).await?;
        assert!(probe.await?.is_ok());
        holder.join().unwrap();
        assert_eq!((count, sum), (1, 7));

        let mut rows = (&buckets).query(|b| b.val > 0).with_total().stream();
        assert_eq!(rows.next().await?.unwrap().id, 1);
        assert_eq!(rows.next().await?, None);
        assert_eq!(rows.total(), Some(1));
        Ok(())
    }
}
