//! Repeated observations with an independent insertion sequence.
use crate::{SqliteDriver, SqliteRefusal, Table, column_name, quote_ident, udf::engine};
use linqr::Queryable;
use linqr_store::{ColType, DriverBase, StorageError};
use rusqlite::Connection;
use std::marker::PhantomData;

/// Retention applies on writable open and on every append through this handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryRetention {
    /// Keep the most recent positive number of observations.
    MaxRows(usize),
    /// Retain every observation.
    Unbounded,
}

/// A managed append handle. Entity keys may repeat, so they do not uniquely
/// identify observations for cursor pagination or keyed reconciliation.
pub struct HistoryTable<F, T> {
    driver: SqliteDriver<F>,
    name: String,
    cap: Option<i64>,
    readonly: bool,
    entity: PhantomData<fn() -> T>,
}

fn refusal(msg: &'static str) -> StorageError {
    StorageError::unsupported(SqliteRefusal::History(msg))
}
const SEQ: &str = "_linqr_seq";

struct Column {
    name: String,
    ty: &'static str,
    required: bool,
}
fn columns<T: Queryable>() -> Result<Vec<Column>, StorageError> {
    T::schema()
        .columns
        .iter()
        .map(|c| {
            let ty = match c.ty {
                ColType::U64
                | ColType::I64
                | ColType::Bool
                | ColType::Timestamp
                | ColType::Duration
                | ColType::Date => "INTEGER",
                ColType::Text | ColType::Sym | ColType::Array(_) => "TEXT",
                ColType::Bytes | ColType::Uuid | ColType::Decimal | ColType::Vector(_) => "BLOB",
                ColType::F64 => "REAL",
                #[allow(unreachable_patterns)]
                other => {
                    return Err(StorageError::unsupported(
                        SqliteRefusal::UnsupportedColumnType(format!("{other:?}")),
                    ));
                }
            };
            let name = column_name(c);
            if name.eq_ignore_ascii_case(SEQ) {
                return Err(refusal("history sequence column name is reserved"));
            }
            Ok(Column {
                name,
                ty,
                required: !c.nullable,
            })
        })
        .collect()
}

fn verify(conn: &Connection, quoted: &str, columns: &[Column]) -> Result<(), StorageError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_xinfo({quoted})"))
        .map_err(engine)?;
    let mut rows = stmt.query([]).map_err(engine)?;
    // INTEGER PRIMARY KEY aliases rowid. SQLite reports notnull=0 for this implicit constraint.
    let seq = Column {
        name: SEQ.into(),
        ty: "INTEGER",
        required: false,
    };
    for (index, col) in std::iter::once(&seq).chain(columns).enumerate() {
        let Some(row) = rows.next().map_err(engine)? else {
            return Err(refusal("history table or required column is missing"));
        };
        if row.get::<_, String>(1).map_err(engine)? != col.name
            || row.get::<_, String>(2).map_err(engine)? != col.ty
            || row.get::<_, bool>(3).map_err(engine)? != col.required
            || row.get::<_, i64>(5).map_err(engine)? != i64::from(index == 0)
            || row.get::<_, i64>(6).map_err(engine)? != 0
        {
            return Err(refusal(
                "history column, type, nullability or primary key mismatch",
            ));
        }
    }
    if rows.next().map_err(engine)?.is_some() {
        return Err(refusal("unexpected history column"));
    }
    // A unique index would silently restore live-entity uniqueness. A separate
    // primary-key index also indicates the sequence is not a rowid alias.
    let mut stmt = conn
        .prepare(&format!("PRAGMA index_list({quoted})"))
        .map_err(engine)?;
    let mut indexes = stmt.query([]).map_err(engine)?;
    while let Some(row) = indexes.next().map_err(engine)? {
        if row.get::<_, bool>(2).map_err(engine)? {
            return Err(refusal("history cannot have unique indexes"));
        }
    }
    Ok(())
}

pub(crate) fn trim(conn: &Connection, name: &str, cap: Option<i64>) -> Result<(), StorageError> {
    if let Some(cap) = cap {
        let table = quote_ident(name);
        // Seek to the first excess observation. Sequence gaps are harmless.
        conn.execute(&format!("DELETE FROM {table} WHERE {SEQ} <= (SELECT {SEQ} FROM {table} ORDER BY {SEQ} DESC LIMIT 1 OFFSET ?1)"),[cap]).map_err(engine)?;
    }
    Ok(())
}

impl<F: 'static> SqliteDriver<F>
where
    Self: DriverBase,
{
    /// Create or verify a history table, applying its retention atomically.
    pub fn open_history<T: Queryable>(
        &self,
        name: impl Into<String>,
        retention: HistoryRetention,
    ) -> Result<HistoryTable<F, T>, StorageError> {
        let cap = match retention {
            HistoryRetention::Unbounded => None,
            HistoryRetention::MaxRows(n) => Some(
                i64::try_from(n)
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| refusal("history capacity must be in 1..=i64::MAX"))?,
            ),
        };
        self.history(name.into(), cap, false)
    }

    /// Verify an existing table without creating or evicting any observations.
    pub fn open_history_readonly<T: Queryable>(
        &self,
        name: impl Into<String>,
    ) -> Result<HistoryTable<F, T>, StorageError> {
        self.history(name.into(), None, true)
    }

    fn history<T: Queryable>(
        &self,
        name: String,
        cap: Option<i64>,
        readonly: bool,
    ) -> Result<HistoryTable<F, T>, StorageError> {
        if name.is_empty() || name.contains('\0') {
            return Err(refusal("invalid history table name"));
        }
        let cols = columns::<T>()?;
        let table = quote_ident(&name);
        self.with_connection(|conn| {
            if readonly {
                return verify(conn, &table, &cols);
            }
            let tx = conn.savepoint().map_err(engine)?;
            let mut defs = vec![format!("{SEQ} INTEGER PRIMARY KEY AUTOINCREMENT")];
            defs.extend(cols.iter().map(|c| {
                format!(
                    "{} {} {}",
                    quote_ident(&c.name),
                    c.ty,
                    if c.required { "NOT NULL" } else { "NULL" }
                )
            }));
            tx.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {table} ({})",
                defs.join(", ")
            ))
            .map_err(engine)?;
            verify(&tx, &table, &cols)?;
            trim(&tx, &name, cap)?;
            tx.commit().map_err(engine)
        })??;
        Ok(HistoryTable {
            driver: self.clone(),
            name,
            cap,
            readonly,
            entity: PhantomData,
        })
    }
}

impl<F: 'static, T: Queryable> HistoryTable<F, T>
where
    SqliteDriver<F>: DriverBase,
{
    /// Query entity columns using the driver's ordinary execution family.
    pub fn table(&self) -> Table<'static, SqliteDriver<F>, T> {
        Table::named(self.driver.clone(), self.name.clone())
    }
    /// Append a batch and evict older rows atomically. Returns the input count.
    pub fn append(&self, rows: &[T]) -> Result<usize, StorageError> {
        if self.readonly {
            return Err(refusal("cannot append through a read-only history handle"));
        }
        if !rows.is_empty() {
            self.driver.append_history(&self.name, rows, self.cap)?;
        }
        Ok(rows.len())
    }
    /// Number of retained observations.
    pub fn count(&self) -> Result<u64, StorageError> {
        let sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&self.name));
        self.driver.with_connection(|conn| {
            conn.query_row(&sql, [], |r| Ok(r.get::<_, i64>(0)? as u64))
                .map_err(engine)
        })?
    }
    /// Largest retained insertion sequence, or `None` for an empty table.
    pub fn latest_sequence(&self) -> Result<Option<i64>, StorageError> {
        let sql = format!("SELECT MAX({SEQ}) FROM {}", quote_ident(&self.name));
        self.driver
            .with_connection(|conn| conn.query_row(&sql, [], |r| r.get(0)).map_err(engine))?
    }
}
