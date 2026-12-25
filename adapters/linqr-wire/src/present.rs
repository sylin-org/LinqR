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
pub(crate) fn scalar_to_json(scalar: &Scalar) -> Value {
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
        Scalar::Duration(us) => Value::String(linqr::Duration::from_micros(*us).to_string()),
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
        Scalar::List(items) | Scalar::Array(items) => {
            Value::Array(items.iter().map(scalar_to_json).collect())
        }
        Scalar::Invalid(_) => Value::Null,
    }
}

/// Projected cells always pass through the effective presenter's veil.
pub(crate) fn present_row(
    columns: &[&ColumnDef],
    row: &ScalarRow,
    veil: &dyn ScalarPresenter,
    nested: bool,
) -> Value {
    let mut root = Map::with_capacity(columns.len());
    for (&col, scalar) in columns.iter().zip(row.as_slice()) {
        let value = match veil.replacement(Some(col), scalar) {
            Some(text) => Value::String(text),
            None => scalar_to_json(scalar),
        };
        if !nested {
            root.insert(field_name(col), value);
            continue;
        }
        let Some((last, parents)) = col.path.split_last() else {
            continue;
        };
        let mut cursor = &mut root;
        for seg in parents {
            let child = cursor
                .entry(*seg)
                .or_insert_with(|| Value::Object(Map::new()));
            if !child.is_object() {
                *child = Value::Object(Map::new());
            }
            cursor = child.as_object_mut().expect("object initialized above");
        }
        cursor.insert((*last).to_owned(), value);
    }
    Value::Object(root)
}
