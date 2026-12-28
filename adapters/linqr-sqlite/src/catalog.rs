//! Persistent logical bindings for the managed SQLite driver.
use crate::{SqliteRefusal, column_name, udf::engine};
use linqr_store::{PhysicalTemplate, Schema, StorageError, schema_fingerprint};
use rusqlite::Connection;

const CATALOG: &str = "_linqr_schemas";
const TABLE: &str = "sqlite/table/1";
const HISTORY: &str = "sqlite/history/seq/1";

fn refusal() -> StorageError {
    StorageError::unsupported(SqliteRefusal::History(
        "missing or incompatible logical SQLite schema",
    ))
}

pub(crate) fn check_name(name: &str) -> Result<(), StorageError> {
    if name.eq_ignore_ascii_case(CATALOG) {
        return Err(refusal());
    }
    Ok(())
}

// Only the expected descriptor is immutable. Never cache the table name,
// the actual descriptor or the outcome of a check.
#[derive(Default)]
pub(crate) struct Expected(Option<(&'static Schema, bool, String)>);

impl Expected {
    fn descriptor(&mut self, schema: &'static Schema, history: bool) -> Result<&str, StorageError> {
        let current = self
            .0
            .as_ref()
            .is_some_and(|(cached, kind, _)| std::ptr::eq(*cached, schema) && *kind == history);
        if !current {
            let value =
                schema_fingerprint(schema, if history { HISTORY } else { TABLE }, column_name)?;
            self.0 = Some((schema, history, value));
        }
        Ok(&self.0.as_ref().unwrap().2)
    }
}

pub(crate) enum Access<'a> {
    Read(&'static Schema, &'a mut Expected),
    LiveWrite(&'a Schema),
    ClearLive,
    History(&'a Schema),
}

pub(crate) enum Binding {
    External,
    Live,
    History,
}

pub(crate) fn exists(conn: &Connection, name: &str) -> Result<bool, StorageError> {
    check_name(name)?;
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name=?1 COLLATE NOCASE AND type='table')")
        .and_then(|mut stmt| stmt.query_row([name], |row| row.get(0))).map_err(engine)
}

pub(crate) fn record(
    conn: &Connection,
    name: &str,
    schema: &Schema,
    history: bool,
) -> Result<(), StorageError> {
    check_name(name)?;
    let descriptor =
        schema_fingerprint(schema, if history { HISTORY } else { TABLE }, column_name)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS main._linqr_schemas (
        dataset TEXT PRIMARY KEY COLLATE NOCASE, history INTEGER NOT NULL, descriptor TEXT NOT NULL
    ) WITHOUT ROWID",
    )
    .map_err(engine)?;
    conn.execute("INSERT INTO main._linqr_schemas VALUES (?1,?2,?3)
        ON CONFLICT(dataset) DO UPDATE SET history=excluded.history, descriptor=excluded.descriptor",
        rusqlite::params![name,history,descriptor]).map_err(engine)?;
    Ok(())
}

// A typed mapping to a caller-owned table remains explicit. A managed history
// open must always find a descriptor, including on physical read-only connections.
pub(crate) fn check(
    conn: &Connection,
    name: &str,
    access: Access<'_>,
) -> Result<Binding, StorageError> {
    check_name(name)?;
    let mut lookup = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='_linqr_schemas' COLLATE NOCASE),
         EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name=?1 COLLATE NOCASE AND type='table' AND instr(sql,'CONSTRAINT _linqr_managed_v1 CHECK(1)')>0),
         EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE name=?1 COLLATE NOCASE AND type IN ('table','view'))")
        .map_err(engine)?;
    let (catalog, managed, shadowed): (bool, bool, bool) = lookup
        .query_row([name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(engine)?;
    let absent = || {
        if matches!(access, Access::History(_)) || managed {
            Err(refusal())
        } else {
            Ok(Binding::External)
        }
    };
    if !catalog {
        return absent();
    }
    let mut stmt = conn
        .prepare_cached("SELECT history,descriptor FROM main._linqr_schemas WHERE dataset=?1")
        .map_err(engine)?;
    let mut rows = stmt.query([name]).map_err(engine)?;
    let Some(row) = rows.next().map_err(engine)? else {
        return absent();
    };
    if !managed || shadowed {
        return Err(refusal());
    }
    let history: bool = row.get(0).map_err(engine)?;
    let descriptor = row
        .get_ref(1)
        .map_err(engine)?
        .as_str()
        .map_err(StorageError::engine)?;
    let matches = match access {
        Access::Read(schema, expected) => descriptor == expected.descriptor(schema, history)?,
        Access::LiveWrite(schema) if !history => {
            descriptor == schema_fingerprint(schema, TABLE, column_name)?
        }
        Access::ClearLive if !history => true,
        Access::History(schema) if history => {
            descriptor == schema_fingerprint(schema, HISTORY, column_name)?
        }
        _ => false,
    };
    if !matches {
        return Err(refusal());
    }
    Ok(if history {
        Binding::History
    } else {
        Binding::Live
    })
}

pub(crate) fn check_inputs(
    conn: &Connection,
    expected: &mut Expected,
    template: &PhysicalTemplate,
    relations: &[String],
    seek_slots: &[usize],
) -> Result<(), StorageError> {
    let mut verify = |index, schema: &'static Schema| {
        let name: &String = relations.get(index).ok_or_else(refusal)?;
        let binding = check(conn, name, Access::Read(schema, expected))?;
        if seek_slots.contains(&index) {
            if matches!(binding, Binding::History) {
                return Err(StorageError::unsupported(SqliteRefusal::History(
                    "seek_after requires unique keys and history can repeat them",
                )));
            }
            crate::driver::verify_physical(conn, schema, name)?;
        }
        Ok(())
    };
    if !template.is_multi_relation() {
        return verify(0, template.schema);
    }
    for input in template.map_inputs(|_, _, _| ()) {
        verify(usize::from(input.slot.0), input.schema)?;
    }
    Ok(())
}
