//! Repeated observations with an independent insertion sequence.
use crate::catalog::Access;
use crate::{SqliteDriver, SqliteRefusal, Table, column_name, quote_ident, udf::engine};
use linqr::Queryable;
use linqr_store::{ColType, DriverBase, Schema, StorageError};
use rusqlite::Connection;
use std::marker::PhantomData;

/// Retention applies on writable open and on every nonempty append through this handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryRetention {
    /// Keep the most recent positive number of observations.
    MaxRows(usize),
    /// Retain every observation.
    Unbounded,
}

/// Which changes a writable open may make to an existing history table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HistorySchemaPolicy {
    /// Require an exact match, as in [`SqliteDriver::open_history`].
    #[default]
    Strict,
    /// Append only trailing nullable columns. Existing rows read them as `None`.
    AdditiveNullable,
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
fn columns(schema: &Schema) -> Result<Vec<Column>, StorageError> {
    schema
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

// Return only the suffix that may be added, after checking the entire stored schema.
fn verify<'a>(
    conn: &Connection,
    quoted: &str,
    columns: &'a [Column],
    policy: HistorySchemaPolicy,
) -> Result<&'a [Column], StorageError> {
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
    let mut expected = std::iter::once(&seq).chain(columns).enumerate();
    while let Some(row) = rows.next().map_err(engine)? {
        let Some((index, col)) = expected.next() else {
            return Err(refusal("unexpected history column"));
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
    let missing = match expected.next() {
        None => &[][..],
        Some((0, _)) => return Err(refusal("history table or sequence is missing")),
        Some((index, _)) => &columns[index - 1..],
    };
    if !missing.is_empty() && policy == HistorySchemaPolicy::Strict {
        return Err(refusal("history column is missing"));
    }
    if missing.iter().any(|c| c.required) {
        return Err(refusal("new history columns must be nullable"));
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
    Ok(missing)
}

pub(crate) fn verify_existing(
    conn: &Connection,
    name: &str,
    schema: &Schema,
) -> Result<(), StorageError> {
    verify(
        conn,
        &quote_ident(name),
        &columns(schema)?,
        HistorySchemaPolicy::Strict,
    )?;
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
        self.open_history_with_policy(name, retention, HistorySchemaPolicy::Strict)
    }

    /// Create a history table or check it against `T` using the given schema policy.
    /// Column additions and retention share one savepoint. Any failure rolls back both.
    pub fn open_history_with_policy<T: Queryable>(
        &self,
        name: impl Into<String>,
        retention: HistoryRetention,
        policy: HistorySchemaPolicy,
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
        self.history(name.into(), cap, Some(policy))
    }

    /// Verify an existing table without creating or evicting any observations.
    pub fn open_history_readonly<T: Queryable>(
        &self,
        name: impl Into<String>,
    ) -> Result<HistoryTable<F, T>, StorageError> {
        self.history(name.into(), None, None)
    }

    fn history<T: Queryable>(
        &self,
        name: String,
        cap: Option<i64>,
        writable: Option<HistorySchemaPolicy>,
    ) -> Result<HistoryTable<F, T>, StorageError> {
        if name.is_empty() || name.contains('\0') {
            return Err(refusal("invalid history table name"));
        }
        let cols = columns(T::schema())?;
        let table = quote_ident(&name);
        self.history_transaction(|conn| {
            if writable.is_some() && conn.is_readonly(rusqlite::MAIN_DB).map_err(engine)? {
                return Err(refusal(
                    "cannot open writable history on a read-only database",
                ));
            }
            if !crate::catalog::exists(conn, &name)? {
                if writable.is_none() {
                    return Err(refusal("history table is missing"));
                }
                let mut defs = vec![format!("{SEQ} INTEGER PRIMARY KEY AUTOINCREMENT")];
                defs.extend(cols.iter().map(|c| {
                    format!(
                        "{} {} {}",
                        quote_ident(&c.name),
                        c.ty,
                        if c.required { "NOT NULL" } else { "NULL" }
                    )
                }));
                defs.push("CONSTRAINT _linqr_managed_v1 CHECK(1)".to_owned());
                conn.execute_batch(&format!("CREATE TABLE {table} ({})", defs.join(", ")))
                    .map_err(engine)?;
                crate::catalog::record(conn, &name, T::schema(), true)?;
            }
            let missing = verify(conn, &table, &cols, writable.unwrap_or_default())?;
            if missing.is_empty() {
                crate::catalog::check(conn, &name, Access::History(T::schema()))?;
            } else {
                // Compare the persisted prefix including the entire key before any DDL.
                let schema = T::schema();
                let (existing, added) = schema.columns.split_at(cols.len() - missing.len());
                // A NULL backfill is invalid for a required leaf if its optional
                // parent can already be present in a stored observation.
                for col in added {
                    if let Some(depth) = col.required_in()
                        && existing
                            .iter()
                            .any(|old| old.path.starts_with(&col.path[..depth]))
                    {
                        return Err(refusal(
                            "new history column required in an existing optional group",
                        ));
                    }
                }
                let prefix = Schema {
                    columns: existing.to_vec(),
                    entity: schema.entity,
                    key: schema.key,
                    notes: schema.notes,
                };
                crate::catalog::check(conn, &name, Access::History(&prefix))?;
                for col in missing {
                    let column = quote_ident(&col.name);
                    conn.execute(
                        &format!("ALTER TABLE {table} ADD COLUMN {column} {}", col.ty),
                        [],
                    )
                    .map_err(engine)?;
                }
                crate::catalog::record(conn, &name, schema, true)?;
            }
            trim(conn, &name, cap)
        })?;
        Ok(HistoryTable {
            driver: self.clone(),
            name,
            cap,
            readonly: writable.is_none(),
            entity: PhantomData,
        })
    }
}

impl<F: 'static, T: Queryable> HistoryTable<F, T>
where
    SqliteDriver<F>: DriverBase,
{
    /// Query entity columns using the driver's ordinary execution family.
    /// Observations may repeat an entity key. Secondary sort terms matter and keyset paging is refused.
    pub fn table(&self) -> Table<'static, SqliteDriver<F>, T> {
        Table::named(self.driver.clone(), self.name.clone()).without_unique_keys()
    }
    /// Append a batch and evict older rows atomically. Returns the input count.
    pub fn append(&self, rows: &[T]) -> Result<usize, StorageError> {
        if self.readonly {
            return Err(refusal("cannot append through a read-only history handle"));
        }
        self.driver.append_history(&self.name, rows, self.cap)?;
        Ok(rows.len())
    }
    /// Number of retained observations.
    pub fn count(&self) -> Result<u64, StorageError> {
        let sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&self.name));
        self.driver.history_transaction(|conn| {
            crate::catalog::check(conn, &self.name, Access::History(T::schema()))?;
            conn.query_row(&sql, [], |r| Ok(r.get::<_, i64>(0)? as u64))
                .map_err(engine)
        })
    }
    /// Largest retained insertion sequence, or `None` for an empty table.
    pub fn latest_sequence(&self) -> Result<Option<i64>, StorageError> {
        let sql = format!("SELECT MAX({SEQ}) FROM {}", quote_ident(&self.name));
        self.driver.history_transaction(|conn| {
            crate::catalog::check(conn, &self.name, Access::History(T::schema()))?;
            conn.query_row(&sql, [], |r| r.get(0)).map_err(engine)
        })
    }
}
