use super::*;
use crate::udf::{engine, wide_unsigned};
use linqr_store::sql::{RelationalValueIssue, check_relational_scalar};
use linqr_store::{DecodeError, FromRow, RowAccess, decode_from_access};
use rusqlite::Connection;
use rusqlite::types::{Type, Value as SqlValue, ValueRef};

// ============================================================================
// Physical execution, row encoding & decoding helpers
// ============================================================================

/// Stack-allocated [`RowAccess`] streaming directly from a `rusqlite::Row` with zero
/// intermediate `Vec<Scalar>`, `String` (for enums/wide u64), or `Vec<u8>` (for UUID/Decimal).
struct SqliteRowAccess<'r, 'o> {
    row: &'r rusqlite::Row<'r>,
    outputs: &'o [ValueType],
    col: usize,
    storage_err: Option<StorageError>,
}

impl<'r, 'o> SqliteRowAccess<'r, 'o> {
    fn new(row: &'r rusqlite::Row<'r>, outputs: &'o [ValueType]) -> Self {
        Self {
            row,
            outputs,
            col: 0,
            storage_err: None,
        }
    }
}

impl RowAccess for SqliteRowAccess<'_, '_> {
    #[inline]
    fn next_scalar(&mut self) -> Result<Option<Scalar>, DecodeError> {
        let Some(&ty) = self.outputs.get(self.col) else {
            return Ok(None);
        };
        let idx = self.col;
        self.col += 1;
        match decode_cell_ref(self.row, idx, ty) {
            Ok(scalar) => Ok(Some(scalar)),
            Err(err) => {
                self.storage_err = Some(err);
                Err(DecodeError("SQLite cell decode failed".into()))
            }
        }
    }
}

pub(super) fn exec_decoded_rows_on_conn<Out: FromRow>(
    conn: &Connection,
    artifact: &SqliteArtifact,
    relations: &[String],
    params: &[Scalar],
) -> Result<Vec<Out>, StorageError> {
    let sql = artifact.sql_for_relations(relations)?;
    let sql_params = validate_and_bind_params(&artifact.binds, params)?;
    let mut stmt = conn.prepare_cached(&sql).map_err(engine)?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(sql_params))
        .map_err(engine)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(engine)? {
        let mut access = SqliteRowAccess::new(row, &artifact.outputs);
        match decode_from_access::<Out, _>(&mut access) {
            Ok(item) => out.push(item),
            Err(decode_err) => {
                return Err(access
                    .storage_err
                    .unwrap_or_else(|| StorageError::engine(decode_err)));
            }
        }
    }
    Ok(out)
}

pub(super) fn exec_scalar_rows_on_conn(
    conn: &Connection,
    artifact: &SqliteArtifact,
    relations: &[String],
    params: &[Scalar],
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    let sql = artifact.sql_for_relations(relations)?;
    let sql_params = validate_and_bind_params(&artifact.binds, params)?;
    let mut stmt = conn.prepare_cached(&sql).map_err(engine)?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(sql_params))
        .map_err(engine)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(engine)? {
        out.push(read_decoded_scalars(row, &artifact.outputs)?);
    }
    Ok(out)
}

pub(super) fn exec_scalar_u64_on_conn(
    conn: &Connection,
    artifact: &SqliteArtifact,
    relations: &[String],
    params: &[Scalar],
) -> Result<u64, StorageError> {
    let sql = artifact.sql_for_relations(relations)?;
    let sql_params = validate_and_bind_params(&artifact.binds, params)?;
    let mut stmt = conn.prepare_cached(&sql).map_err(engine)?;
    let count: i64 = stmt
        .query_row(rusqlite::params_from_iter(sql_params), |row| row.get(0))
        .map_err(engine)?;
    u64::try_from(count).map_err(|_| StorageError::engine("negative SQLite scalar count"))
}

pub(crate) fn map_relational_issue(issue: RelationalValueIssue) -> StorageError {
    match issue {
        RelationalValueIssue::InvalidScalar(err) => StorageError::value(err),
        RelationalValueIssue::EmbeddedNul { param_index } => {
            StorageError::value(SqliteRefusal::EmbeddedNul { param_index })
        }
        RelationalValueIssue::NonFiniteFloat => StorageError::value(SqliteRefusal::NonFiniteFloat),
        RelationalValueIssue::UnsignedOverflow { value } => {
            StorageError::value(SqliteRefusal::UnsignedOverflow { value })
        }
        RelationalValueIssue::UnexpectedList => {
            StorageError::value("list parameter requires an array bind recipe")
        }
        RelationalValueIssue::InvalidBindSlot { param_index } => {
            StorageError::value(format!("missing parameter at bind slot {param_index}"))
        }
        RelationalValueIssue::ExpectedList { param_index } => StorageError::value(format!(
            "expected list parameter at bind slot {param_index}"
        )),
    }
}

pub(super) fn encode_rows<T: Queryable>(rows: &[T]) -> Result<Vec<Vec<SqlValue>>, StorageError> {
    rows.iter()
        .enumerate()
        .map(|(idx, row)| encode_row(row, idx))
        .collect()
}

pub(super) fn encode_row<T: Queryable>(
    row: &T,
    index: usize,
) -> Result<Vec<SqlValue>, StorageError> {
    (0..T::schema().columns.len())
        .map(|field| {
            let value = row.field_scalar(FieldId(field as u16));
            check_relational_scalar(&value, index).map_err(map_relational_issue)?;
            scalar_to_sql(value)
        })
        .collect()
}

fn scalar_to_sql(s: Scalar) -> Result<SqlValue, StorageError> {
    Ok(match s {
        Scalar::Null => SqlValue::Null,
        Scalar::Bool(b) => SqlValue::Integer(i64::from(b)),
        Scalar::I64(n) => SqlValue::Integer(n),
        Scalar::U64(u) => SqlValue::Integer(u as i64),
        Scalar::Str(t) => SqlValue::Text(t),
        Scalar::Sym(t) => SqlValue::Text(t.name().to_owned()),
        Scalar::Bytes(b) => SqlValue::Blob(b),
        Scalar::F64(v) => SqlValue::Real(if v.0 == 0.0 { 0.0 } else { v.0 }),
        // Microseconds and days as integers; a UUID as its 16 bytes, which `memcmp` orders as
        // the query does.
        Scalar::Timestamp(micros) | Scalar::Duration(micros) => SqlValue::Integer(micros),
        Scalar::Date(days) => SqlValue::Integer(i64::from(days)),
        Scalar::Uuid(v) => SqlValue::Blob(v.to_be_bytes().to_vec()),
        Scalar::Decimal(d) => SqlValue::Blob(d.to_ordered_bytes().to_vec()),
        Scalar::Vector(v) => {
            let mut bytes = Vec::with_capacity(v.len() * 4);
            for &c in v.iter() {
                if !c.is_finite() {
                    return Err(StorageError::value(SqliteRefusal::NonFiniteFloat));
                }
                let f = if c == 0.0 { 0.0f32 } else { c };
                bytes.extend_from_slice(&f.to_le_bytes());
            }
            SqlValue::Blob(bytes)
        }
        Scalar::Array(items) => {
            let json = linqr_store::sql::format_json_array(
                &items,
                linqr_store::sql::RelationalDialect::SqliteChecked.capabilities(),
            )
            .map_err(map_relational_issue)?;
            SqlValue::Text(json)
        }
        Scalar::List(_) => unreachable!("a column value is never a list"),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before SQL conversion"),
        #[allow(unreachable_patterns)]
        other => {
            return Err(StorageError::value(SqliteRefusal::UnsupportedValue(
                format!("{:?}", other.kind()),
            )));
        }
    })
}

/// Decodes a single cell directly from a borrowed `rusqlite::Row` `ValueRef` into `Scalar`,
/// avoiding intermediate `String` / `Vec<u8>` allocations for enums, wide `u64`, UUIDs, and Decimals.
pub(super) fn decode_cell_ref(
    row: &rusqlite::Row<'_>,
    idx: usize,
    ty: ValueType,
) -> Result<Scalar, StorageError> {
    let vref = row.get_ref(idx).map_err(engine)?;
    Ok(match (ty.kind, vref) {
        (_, ValueRef::Null) => Scalar::Null,
        (ValueKind::Bool, ValueRef::Integer(v)) => Scalar::Bool(v != 0),
        (ValueKind::I64, ValueRef::Integer(v)) => Scalar::I64(v),
        (ValueKind::U64, ValueRef::Integer(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, ValueRef::Text(bytes)) => {
            let text = std::str::from_utf8(bytes).map_err(|e| {
                engine(rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    Type::Text,
                    Box::new(e),
                ))
            })?;
            wide_unsigned(bytes).map(Scalar::U64).map_err(|_| {
                StorageError::engine(format!("`{text}` is not an unsigned 64-bit integer"))
            })?
        }
        (ValueKind::Str, ValueRef::Text(bytes)) => {
            let text = std::str::from_utf8(bytes).map_err(|e| {
                engine(rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    Type::Text,
                    Box::new(e),
                ))
            })?;
            Scalar::Str(text.to_owned())
        }
        (ValueKind::Bytes, ValueRef::Blob(bytes)) => Scalar::Bytes(bytes.to_vec()),
        (ValueKind::F64, ValueRef::Real(v)) => canonical_finite_f64(v)
            .map(Scalar::F64)
            .ok_or_else(|| StorageError::value(SqliteRefusal::NonFiniteFloat))?,
        (ValueKind::F64, ValueRef::Integer(v)) => exact_int_to_f64(v)?,
        (ValueKind::Timestamp, ValueRef::Integer(v)) => Scalar::Timestamp(v),
        (ValueKind::Duration, ValueRef::Integer(v)) => Scalar::Duration(v),
        (ValueKind::Date, ValueRef::Integer(v)) if i32::try_from(v).is_ok() => {
            Scalar::Date(v as i32)
        }
        (ValueKind::Uuid, ValueRef::Blob(bytes)) if bytes.len() == 16 => {
            Scalar::Uuid(u128::from_be_bytes(bytes.try_into().expect("16 bytes")))
        }
        (ValueKind::Decimal, ValueRef::Blob(bytes)) if bytes.len() == 24 => {
            let arr: [u8; 24] = bytes.try_into().expect("24 bytes");
            linqr::Decimal::from_ordered_bytes(arr)
                .map(Scalar::Decimal)
                .ok_or_else(|| StorageError::engine("invalid 24-byte decimal blob"))?
        }
        (ValueKind::Vector(dim), ValueRef::Blob(bytes)) => {
            let expected = usize::from(dim) * 4;
            if bytes.len() != expected {
                return Err(StorageError::engine(format!(
                    "expected {expected}-byte vector blob for Vector<{dim}>, got {} bytes",
                    bytes.len()
                )));
            }
            let mut coords = Vec::with_capacity(usize::from(dim));
            for chunk in bytes.as_chunks::<4>().0 {
                let f = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if !f.is_finite() {
                    return Err(StorageError::value(SqliteRefusal::NonFiniteFloat));
                }
                coords.push(if f == 0.0 { 0.0 } else { f });
            }
            Scalar::Vector(linqr::VectorData::from_slice(&coords))
        }
        (ValueKind::Enum(meta), ValueRef::Text(bytes)) => {
            let name = std::str::from_utf8(bytes).map_err(|e| {
                engine(rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    Type::Text,
                    Box::new(e),
                ))
            })?;
            match enum_value(meta, name) {
                Some(value) => value,
                None => {
                    return Err(StorageError::engine(format!(
                        "`{name}` is not a variant of the stored enum"
                    )));
                }
            }
        }
        (ValueKind::Array(elem_kind), ValueRef::Text(bytes)) => {
            let text = std::str::from_utf8(bytes).map_err(|e| {
                engine(rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    Type::Text,
                    Box::new(e),
                ))
            })?;
            decode_sqlite_json_array(text, elem_kind)?
        }
        (kind, other) => {
            let stored = match other {
                ValueRef::Null => "Null",
                ValueRef::Integer(_) => "I64",
                ValueRef::Real(_) => "F64",
                ValueRef::Text(_) => "Str",
                ValueRef::Blob(_) => "Bytes",
            };
            return Err(StorageError::engine(format!(
                "a stored {stored} is not a value of type {kind:?}"
            )));
        }
    })
}

/// Reads and decodes one row directly from `rusqlite::Row` into a single `Vec<Scalar>`.
pub(super) fn read_decoded_scalars(
    row: &rusqlite::Row<'_>,
    outputs: &[ValueType],
) -> Result<Vec<Scalar>, StorageError> {
    let mut out = Vec::with_capacity(outputs.len());
    for (idx, &ty) in outputs.iter().enumerate() {
        out.push(decode_cell_ref(row, idx, ty)?);
    }
    Ok(out)
}

pub(super) fn create_table_on_conn<T: Queryable>(
    conn: &Connection,
    table: &str,
) -> Result<(), StorageError> {
    let schema = T::schema();
    // SQLite assigns a rowid to NULL in an INTEGER PRIMARY KEY, changing the input.
    if schema.key.iter().any(|&key| schema.col(key).nullable) {
        return Err(StorageError::unsupported(SqliteRefusal::NullableKey));
    }
    let names: Vec<_> = schema
        .columns
        .iter()
        .map(|c| quote_ident(&column_name(c)))
        .collect();
    let mut cols: Vec<String> = schema
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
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
            let fid = FieldId(i as u16);
            let constraint = if schema.key == [fid] {
                "PRIMARY KEY NOT NULL"
            } else if c.nullable {
                "NULL"
            } else {
                "NOT NULL"
            };
            Ok(format!("{} {ty} {constraint}", names[i]))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if schema.key.len() > 1 {
        let pk_cols: Vec<&str> = schema
            .key
            .iter()
            .map(|&k| names[usize::from(k.0)].as_str())
            .collect();
        cols.push(format!("PRIMARY KEY ({})", pk_cols.join(", ")));
    }

    cols.push("CONSTRAINT _linqr_managed_v1 CHECK(1)".to_owned());
    let quoted = quote_ident(table);
    conn.execute_batch(&format!("CREATE TABLE {quoted} ({});", cols.join(", ")))
        .map_err(engine)
}

pub(super) fn replace_encoded_on_conn<T: Queryable>(
    conn: &mut Session,
    table: &str,
    rows: Vec<Vec<SqlValue>>,
) -> Result<(), StorageError> {
    let quoted = quote_ident(table);
    with_savepoint(conn, "_linqr_replace", |conn| {
        crate::catalog::check(conn, table, Access::LiveWrite(T::schema()))?;
        conn.execute(&format!("DELETE FROM {quoted}"), [])
            .map_err(engine)?;
        if !rows.is_empty() {
            write_encoded_rows::<T>(conn, table, rows)?;
        }
        Ok(())
    })
}

pub(super) fn write_encoded_rows<T: Queryable>(
    conn: &Connection,
    table: &str,
    rows: Vec<Vec<SqlValue>>,
) -> Result<(), StorageError> {
    let schema = T::schema();
    let n = schema.columns.len();
    let names: Vec<_> = schema
        .columns
        .iter()
        .map(|c| quote_ident(&column_name(c)))
        .collect();
    let holes: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    let quoted = quote_ident(table);
    let mut stmt = conn
        .prepare_cached(&format!(
            "INSERT INTO {quoted} ({}) VALUES ({})",
            names.join(", "),
            holes.join(", ")
        ))
        .map_err(engine)?;
    for vals in rows {
        stmt.execute(rusqlite::params_from_iter(vals))
            .map_err(engine)?;
    }
    Ok(())
}

fn parse_hex_bytes<const N: usize>(hex: &str) -> Result<[u8; N], StorageError> {
    if hex.len() != N * 2 {
        return Err(StorageError::engine(format!(
            "expected {} hex chars, got {}",
            N * 2,
            hex.len()
        )));
    }
    let mut out = [0u8; N];
    let bytes = hex.as_bytes();
    for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let hi = char::from(pair[0])
            .to_digit(16)
            .ok_or_else(|| StorageError::engine("invalid hex digit in JSON array"))?;
        let lo = char::from(pair[1])
            .to_digit(16)
            .ok_or_else(|| StorageError::engine("invalid hex digit in JSON array"))?;
        *slot = ((hi << 4) | lo) as u8;
    }
    Ok(out)
}

fn decode_sqlite_json_array(
    text: &str,
    elem_kind: linqr::ir::ArrayElemKind,
) -> Result<Scalar, StorageError> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    let skip_ws = |p: &mut usize| {
        while *p < bytes.len() && matches!(bytes[*p], b' ' | b'\t' | b'\r' | b'\n') {
            *p += 1;
        }
    };
    let parse_str = |p: &mut usize| -> Result<String, StorageError> {
        if bytes.get(*p) != Some(&b'"') {
            return Err(StorageError::engine("expected JSON string in array"));
        }
        *p += 1;
        let mut out = String::new();
        while *p < bytes.len() {
            let b = bytes[*p];
            if b == b'"' {
                *p += 1;
                return Ok(out);
            }
            if b == b'\\' {
                *p += 1;
                let esc = *bytes
                    .get(*p)
                    .ok_or_else(|| StorageError::engine("truncated escape in JSON string"))?;
                *p += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(
                            bytes
                                .get(*p..*p + 4)
                                .ok_or_else(|| StorageError::engine("truncated \\u escape"))?,
                        )
                        .map_err(|_| StorageError::engine("invalid \\u escape"))?;
                        let code = u16::from_str_radix(hex, 16)
                            .map_err(|_| StorageError::engine("invalid \\u hex"))?;
                        *p += 4;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if bytes.get(*p..*p + 2) != Some(b"\\u") {
                                return Err(StorageError::engine("unpaired UTF-16 surrogate"));
                            }
                            *p += 2;
                            let low_hex = std::str::from_utf8(
                                bytes
                                    .get(*p..*p + 4)
                                    .ok_or_else(|| StorageError::engine("truncated surrogate"))?,
                            )
                            .map_err(|_| StorageError::engine("invalid surrogate"))?;
                            let low = u16::from_str_radix(low_hex, 16)
                                .map_err(|_| StorageError::engine("invalid surrogate hex"))?;
                            *p += 4;
                            let cp = 0x10000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| StorageError::engine("invalid Unicode scalar"))?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(u32::from(code))
                                .ok_or_else(|| StorageError::engine("invalid Unicode scalar"))?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(StorageError::engine("unknown JSON string escape")),
                }
            } else {
                let rest = std::str::from_utf8(&bytes[*p..])
                    .map_err(|_| StorageError::engine("invalid UTF-8 in JSON string"))?;
                let ch = rest.chars().next().expect("non-empty");
                out.push(ch);
                *p += ch.len_utf8();
            }
        }
        Err(StorageError::engine("unterminated JSON string in array"))
    };
    let parse_token = |p: &mut usize| -> Result<&str, StorageError> {
        let start = *p;
        while *p < bytes.len() && !matches!(bytes[*p], b',' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
            *p += 1;
        }
        if *p == start {
            return Err(StorageError::engine("expected JSON token in array"));
        }
        std::str::from_utf8(&bytes[start..*p])
            .map_err(|_| StorageError::engine("invalid UTF-8 in JSON token"))
    };

    skip_ws(&mut pos);
    if bytes.get(pos) != Some(&b'[') {
        return Err(StorageError::engine("expected JSON array '['"));
    }
    pos += 1;
    skip_ws(&mut pos);
    let mut items = Vec::new();
    if bytes.get(pos) == Some(&b']') {
        pos += 1;
        skip_ws(&mut pos);
        if pos != bytes.len() {
            return Err(StorageError::engine("trailing bytes after JSON array"));
        }
        return Ok(Scalar::Array(items));
    }

    loop {
        skip_ws(&mut pos);
        let scalar = match elem_kind {
            linqr::ir::ArrayElemKind::Str => Scalar::Str(parse_str(&mut pos)?),
            linqr::ir::ArrayElemKind::Enum(meta) => {
                let name = parse_str(&mut pos)?;
                enum_value(meta, &name).ok_or_else(|| {
                    StorageError::engine(format!("`{name}` is not a variant of the stored enum"))
                })?
            }
            linqr::ir::ArrayElemKind::Uuid => {
                let hex = parse_str(&mut pos)?;
                let raw = parse_hex_bytes::<16>(&hex)?;
                Scalar::Uuid(u128::from_be_bytes(raw))
            }
            linqr::ir::ArrayElemKind::Decimal => {
                let hex = parse_str(&mut pos)?;
                let raw = parse_hex_bytes::<24>(&hex)?;
                linqr::Decimal::from_ordered_bytes(raw)
                    .map(Scalar::Decimal)
                    .ok_or_else(|| StorageError::engine("invalid 24-byte decimal in JSON array"))?
            }
            linqr::ir::ArrayElemKind::Bool => match parse_token(&mut pos)? {
                "0" | "false" => Scalar::Bool(false),
                "1" | "true" => Scalar::Bool(true),
                other => {
                    return Err(StorageError::engine(format!(
                        "invalid boolean `{other}` in JSON array"
                    )));
                }
            },
            linqr::ir::ArrayElemKind::I64 => {
                let tok = parse_token(&mut pos)?;
                Scalar::I64(tok.parse::<i64>().map_err(|_| {
                    StorageError::engine(format!("invalid i64 `{tok}` in JSON array"))
                })?)
            }
            linqr::ir::ArrayElemKind::U64 => {
                let tok = parse_token(&mut pos)?;
                Scalar::U64(tok.parse::<u64>().map_err(|_| {
                    StorageError::engine(format!("invalid u64 `{tok}` in JSON array"))
                })?)
            }
            linqr::ir::ArrayElemKind::Date => {
                let tok = parse_token(&mut pos)?;
                Scalar::Date(tok.parse::<i32>().map_err(|_| {
                    StorageError::engine(format!("invalid date `{tok}` in JSON array"))
                })?)
            }
            linqr::ir::ArrayElemKind::Timestamp => {
                let tok = parse_token(&mut pos)?;
                Scalar::Timestamp(tok.parse::<i64>().map_err(|_| {
                    StorageError::engine(format!("invalid timestamp `{tok}` in JSON array"))
                })?)
            }
            linqr::ir::ArrayElemKind::Duration => {
                let tok = parse_token(&mut pos)?;
                Scalar::Duration(tok.parse::<i64>().map_err(|_| {
                    StorageError::engine(format!("invalid duration `{tok}` in JSON array"))
                })?)
            }
            linqr::ir::ArrayElemKind::F64 => {
                let tok = parse_token(&mut pos)?;
                let bits = tok.parse::<i64>().map_err(|_| {
                    StorageError::engine(format!("invalid f64 bits `{tok}` in JSON array"))
                })?;
                let f = f64::from_bits(bits as u64);
                canonical_finite_f64(f)
                    .map(Scalar::F64)
                    .ok_or_else(|| StorageError::value(SqliteRefusal::NonFiniteFloat))?
            }
            linqr::ir::ArrayElemKind::Empty => {
                return Err(StorageError::engine(
                    "non-empty JSON array with empty element kind",
                ));
            }
            _ => {
                return Err(StorageError::engine(
                    "unsupported SQLite JSON array element kind",
                ));
            }
        };
        items.push(scalar);
        skip_ws(&mut pos);
        match bytes.get(pos) {
            Some(&b',') => pos += 1,
            Some(&b']') => {
                pos += 1;
                skip_ws(&mut pos);
                if pos != bytes.len() {
                    return Err(StorageError::engine("trailing bytes after JSON array"));
                }
                return Ok(Scalar::Array(items));
            }
            _ => return Err(StorageError::engine("expected ',' or ']' in JSON array")),
        }
    }
}

struct SavepointGuard<'a> {
    session: &'a mut Session,
    name: &'a str,
    active: bool,
}

impl SavepointGuard<'_> {
    fn rollback(&mut self) {
        self.active = false;
        let name = self.name;
        if self
            .session
            .execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name};"
            ))
            .is_err()
        {
            self.session.mark_tainted();
        }
    }
}

impl Drop for SavepointGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.rollback();
        }
    }
}

pub(super) fn with_savepoint<R>(
    session: &mut Session,
    name: &str,
    f: impl FnOnce(&mut Session) -> Result<R, StorageError>,
) -> Result<R, StorageError> {
    session
        .execute_batch(&format!("SAVEPOINT {name};"))
        .map_err(engine)?;
    let mut guard = SavepointGuard {
        session,
        name,
        active: true,
    };
    let result = f(guard.session).and_then(|value| {
        guard
            .session
            .execute_batch(&format!("RELEASE SAVEPOINT {name};"))
            .map_err(engine)?;
        Ok(value)
    });
    if result.is_ok() {
        guard.active = false;
    } else {
        guard.rollback();
    }
    result
}

#[test]
fn savepoint_unwind_restores_autocommit() {
    let mut session = Session::new(Connection::open_in_memory().unwrap());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_savepoint::<()>(&mut session, "test", |conn| {
            conn.execute_batch("CREATE TABLE lost(id);").unwrap();
            panic!("abort write")
        })
    }));
    assert!(result.is_err());
    assert!(session.is_autocommit());
    assert!(session.prepare("SELECT * FROM lost").is_err());
    session.check_healthy().unwrap();
}
