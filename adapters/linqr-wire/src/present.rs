use super::*;

// ============================================================================
// ScalarRow JSON Serialization (Applying Permit Veils)
// ============================================================================

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Converts a [`Scalar`] into a JSON [`Value`].
pub fn scalar_to_json(scalar: &Scalar) -> Value {
    match scalar {
        Scalar::Null => Value::Null,
        Scalar::Bool(b) => Value::Bool(*b),
        Scalar::I64(n) => Value::Number((*n).into()),
        Scalar::U64(n) => Value::Number((*n).into()),
        Scalar::F64(r) => serde_json::Number::from_f64(r.0)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Scalar::Str(s) => Value::String(s.clone()),
        Scalar::Sym(sym) => Value::String(sym.name().to_owned()),
        Scalar::Bytes(b) => Value::String(bytes_to_hex(b)),
        Scalar::Timestamp(us) => Value::String(Timestamp::from_micros(*us).to_string()),
        Scalar::Date(days) => Value::String(Date::from_days(*days).to_string()),
        Scalar::Uuid(u) => Value::String(Uuid::from_u128(*u).to_string()),
        Scalar::Decimal(d) => Value::String(d.to_string()),
        Scalar::Vector(v) => Value::Array(
            v.iter()
                .map(|&c| {
                    serde_json::Number::from_f64(f64::from(if c == 0.0 { 0.0 } else { c }))
                        .map(Value::Number)
                        .unwrap_or(Value::Null)
                })
                .collect(),
        ),
        Scalar::List(items) => Value::Array(items.iter().map(scalar_to_json).collect()),
        Scalar::Invalid(_) => Value::Null,
    }
}

fn present_scalar_to_json(
    col: &ColumnDef,
    scalar: &Scalar,
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Value {
    match permit.and_then(|p| p.replacement(Some(col), scalar)) {
        Some(text) => Value::String(text),
        None => scalar_to_json(scalar),
    }
}

/// Serializes a single projected [`ScalarRow`] into a JSON object keyed by
/// `col.path.join(".")`, applying `permit`'s veil/redaction presenter when active.
pub fn scalar_row_to_json(
    cols: &[&ColumnDef],
    row: &ScalarRow,
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Value {
    let mut map = Map::with_capacity(cols.len());
    for (col, val) in cols.iter().zip(row.as_slice().iter()) {
        map.insert(field_name(col), present_scalar_to_json(col, val, permit));
    }
    Value::Object(map)
}

/// Serializes a single projected [`ScalarRow`] into a nested JSON object tree
/// following each column's `path`, applying `permit`'s veil/redaction presenter when active.
pub fn scalar_row_to_nested_json(
    cols: &[&ColumnDef],
    row: &ScalarRow,
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Value {
    let mut root = Value::Object(Map::new());
    for (col, val) in cols.iter().zip(row.as_slice().iter()) {
        let Some((last, parents)) = col.path.split_last() else {
            continue;
        };
        let mut cursor = &mut root;
        for seg in parents {
            if !cursor.is_object() {
                *cursor = Value::Object(Map::new());
            }
            cursor = cursor
                .as_object_mut()
                .expect("object initialized above")
                .entry(*seg)
                .or_insert_with(|| Value::Object(Map::new()));
        }
        if !cursor.is_object() {
            *cursor = Value::Object(Map::new());
        }
        cursor
            .as_object_mut()
            .expect("object initialized above")
            .insert((*last).to_owned(), present_scalar_to_json(col, val, permit));
    }
    root
}

/// Serializes a slice of projected [`ScalarRow`]s into JSON objects keyed by
/// `col.path.join(".")`, applying `permit`'s veil/redaction presenter when active.
pub fn rows_to_json(
    cols: &[&ColumnDef],
    rows: &[ScalarRow],
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Vec<Value> {
    rows.iter()
        .map(|row| scalar_row_to_json(cols, row, permit))
        .collect()
}
