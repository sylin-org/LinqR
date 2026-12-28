//! Persistent logical bindings for the managed SQLite driver.
use crate::{SqliteRefusal, column_name, udf::engine};
use linqr_store::{PhysicalTemplate, Schema, StorageError, schema_fingerprint};
use rusqlite::{Connection, OptionalExtension};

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

pub(crate) enum Access<'a> {
    Read(&'a Schema),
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
    let stored: Option<(bool, String)> = if catalog {
        conn.prepare_cached("SELECT history,descriptor FROM main._linqr_schemas WHERE dataset=?1")
            .and_then(|mut stmt| {
                stmt.query_row([name], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()
            })
            .map_err(engine)?
    } else {
        None
    };
    let Some((history, descriptor)) = stored else {
        return if matches!(access, Access::History(_)) || managed {
            Err(refusal())
        } else {
            Ok(Binding::External)
        };
    };
    if !managed || shadowed {
        return Err(refusal());
    }
    let schema = match access {
        Access::Read(schema) => schema,
        Access::LiveWrite(schema) if !history => schema,
        Access::ClearLive if !history => return Ok(Binding::Live),
        Access::History(schema) if history => schema,
        _ => return Err(refusal()),
    };
    if descriptor != schema_fingerprint(schema, if history { HISTORY } else { TABLE }, column_name)?
    {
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
    template: &PhysicalTemplate,
    relations: &[String],
    seek_slots: &[usize],
) -> Result<(), StorageError> {
    let verify = |index, schema: &'static Schema| {
        let name: &String = relations.get(index).ok_or_else(refusal)?;
        let binding = check(conn, name, Access::Read(schema))?;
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
