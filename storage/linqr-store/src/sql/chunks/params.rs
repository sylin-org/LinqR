use super::{BindRecipe, DialectCapabilities, RelationalDialect};
use linqr::entity::ColType;
use linqr::ir::{EncodeError, Scalar};
use std::fmt::Write as _;

// ============================================================================
// Engine-neutral relational driver values and parameter validation
// ============================================================================

/// Driver-neutral bound relational parameter value.
#[derive(Clone, Debug, PartialEq)]
pub enum RelationalValue {
    /// SQL `NULL`.
    Null,
    /// Native SQL boolean value.
    Bool(bool),
    /// Signed 64-bit integer value.
    I64(i64),
    /// Finite 64-bit floating-point value.
    F64(f64),
    /// UTF-8 text value.
    Text(String),
    /// Raw binary blob value.
    Bytes(Vec<u8>),
    /// Days since 1970-01-01.
    Date(i32),
    /// Microseconds since 1970-01-01T00:00:00Z.
    Timestamp(i64),
    /// 128-bit UUID value.
    Uuid(u128),
    /// Native typed array parameter carrying element column type and items.
    Array(ColType, Vec<Scalar>),
}

/// Reason a runtime [`Scalar`] cannot be bound into a signed-64-bit relational parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelationalValueIssue {
    /// Scalar carried an upstream encoding error.
    InvalidScalar(EncodeError),
    /// String or enum parameter contained an embedded NUL byte (`'\0'`).
    EmbeddedNul {
        /// Zero-based index of the offending runtime parameter.
        param_index: usize,
    },
    /// Floating-point parameter was `NaN` or infinite.
    NonFiniteFloat,
    /// Unsigned 64-bit parameter exceeded `i64::MAX`.
    UnsignedOverflow {
        /// Out-of-range unsigned integer value.
        value: u64,
    },
    /// List scalar appeared where a single scalar value was expected.
    UnexpectedList,
    /// Binding recipe referenced a parameter slot out of bounds.
    InvalidBindSlot {
        /// Out-of-bounds parameter index.
        param_index: usize,
    },
    /// Array or JSON-array binding recipe received a non-list parameter.
    ExpectedList {
        /// Parameter index where a list scalar was expected.
        param_index: usize,
    },
}

/// Validates a runtime [`Scalar`] against relational 64-bit signed integer, finite float, and NUL-free text domains.
pub fn check_relational_scalar(
    value: &Scalar,
    param_index: usize,
) -> Result<(), RelationalValueIssue> {
    if let Some(err) = value.invalid_reason() {
        return Err(RelationalValueIssue::InvalidScalar(err.clone()));
    }
    if crate::contains_nul(value) {
        return Err(RelationalValueIssue::EmbeddedNul { param_index });
    }
    if value.non_finite() {
        return Err(RelationalValueIssue::NonFiniteFloat);
    }
    let unsigned_overflow = |v: &Scalar| match v {
        Scalar::U64(n) if *n > i64::MAX as u64 => Some(*n),
        _ => None,
    };
    let overflow = match value {
        Scalar::List(items) | Scalar::Array(items) => items.iter().find_map(unsigned_overflow),
        v => unsigned_overflow(v),
    };
    if let Some(value) = overflow {
        return Err(RelationalValueIssue::UnsignedOverflow { value });
    }
    Ok(())
}

/// Adapter-owned parameter encoding hook for relational SQL dialects.
pub trait RelationalValueEncoder {
    /// Error returned when validation or encoding fails.
    type Error;

    /// Validates a runtime parameter before binding.
    fn validate_scalar(&self, value: &Scalar, param_index: usize) -> Result<(), Self::Error>;
    /// Encodes a single scalar parameter into a [`RelationalValue`].
    fn encode_scalar(&self, value: &Scalar) -> Result<RelationalValue, Self::Error>;
    /// Encodes a list of scalars into a JSON array string.
    fn encode_json_array(&self, items: &[Scalar]) -> Result<String, Self::Error>;
    /// Builds an error for an out-of-bounds parameter slot.
    fn invalid_bind_slot(&self, param_index: usize) -> Self::Error;
    /// Builds an error when a non-list parameter is passed to a list binding recipe.
    fn expected_list(&self, param_index: usize) -> Self::Error;
}

impl RelationalValueEncoder for DialectCapabilities {
    type Error = RelationalValueIssue;

    fn validate_scalar(&self, value: &Scalar, param_index: usize) -> Result<(), Self::Error> {
        check_relational_scalar(value, param_index)
    }

    fn encode_scalar(&self, value: &Scalar) -> Result<RelationalValue, Self::Error> {
        scalar_to_relational(value, *self)
    }

    fn encode_json_array(&self, items: &[Scalar]) -> Result<String, Self::Error> {
        format_json_array(items, *self)
    }

    fn invalid_bind_slot(&self, param_index: usize) -> Self::Error {
        RelationalValueIssue::InvalidBindSlot { param_index }
    }

    fn expected_list(&self, param_index: usize) -> Self::Error {
        RelationalValueIssue::ExpectedList { param_index }
    }
}

/// Formats a validated [`linqr::VectorData`] as a PostgreSQL `pgvector` text literal (`"[1,2,3]"`).
pub fn format_pg_vector(v: &linqr::VectorData) -> Result<String, RelationalValueIssue> {
    let mut out = String::with_capacity(2 + v.len() * 8);
    out.push('[');
    for (idx, &c) in v.iter().enumerate() {
        if !c.is_finite() {
            return Err(RelationalValueIssue::NonFiniteFloat);
        }
        if idx > 0 {
            out.push(',');
        }
        let f = if c == 0.0 { 0.0f32 } else { c };
        write!(out, "{f}").unwrap();
    }
    out.push(']');
    Ok(out)
}

/// Converts a single validated column [`Scalar`] into a [`RelationalValue`] according to `caps`.
pub fn scalar_to_relational(
    value: &Scalar,
    caps: DialectCapabilities,
) -> Result<RelationalValue, RelationalValueIssue> {
    Ok(match value {
        Scalar::Null => RelationalValue::Null,
        Scalar::Bool(b) => {
            if caps.bool_as_integer {
                RelationalValue::I64(i64::from(*b))
            } else {
                RelationalValue::Bool(*b)
            }
        }
        Scalar::I64(n) | Scalar::Duration(n) => RelationalValue::I64(*n),
        Scalar::U64(u) => RelationalValue::I64(*u as i64),
        Scalar::Str(s) => RelationalValue::Text(s.clone()),
        Scalar::Sym(t) => RelationalValue::Text(t.name().to_owned()),
        Scalar::Bytes(b) => RelationalValue::Bytes(b.clone()),
        Scalar::F64(v) => RelationalValue::F64(if v.0 == 0.0 { 0.0 } else { v.0 }),
        Scalar::Timestamp(micros) if caps.temporal_as_integer => RelationalValue::I64(*micros),
        Scalar::Date(days) if caps.temporal_as_integer => RelationalValue::I64(i64::from(*days)),
        Scalar::Uuid(v) if caps.uuid_as_bytes => RelationalValue::Bytes(v.to_be_bytes().to_vec()),
        Scalar::Timestamp(micros) => RelationalValue::Timestamp(*micros),
        Scalar::Date(days) => RelationalValue::Date(*days),
        Scalar::Uuid(v) => RelationalValue::Uuid(*v),
        Scalar::Decimal(d) => {
            if caps.decimal_as_ordered_blob {
                RelationalValue::Bytes(d.to_ordered_bytes().to_vec())
            } else {
                RelationalValue::Text(d.to_string())
            }
        }
        Scalar::Vector(v) => {
            if caps.vector_as_text {
                RelationalValue::Text(format_pg_vector(v)?)
            } else {
                let mut bytes = Vec::with_capacity(v.len() * 4);
                for &c in v.iter() {
                    if !c.is_finite() {
                        return Err(RelationalValueIssue::NonFiniteFloat);
                    }
                    let f = if c == 0.0 { 0.0f32 } else { c };
                    bytes.extend_from_slice(&f.to_le_bytes());
                }
                RelationalValue::Bytes(bytes)
            }
        }
        Scalar::Array(items) => RelationalValue::Text(format_json_array(items, caps)?),
        Scalar::List(_) => return Err(RelationalValueIssue::UnexpectedList),
        Scalar::Invalid(err) => return Err(RelationalValueIssue::InvalidScalar(err.clone())),
    })
}

/// Validates `params` and materializes `binds` into [`RelationalValue`]s using a custom encoder.
pub fn bind_relational_params_with<E: RelationalValueEncoder>(
    binds: &[BindRecipe],
    params: &[Scalar],
    encoder: &E,
) -> Result<Vec<RelationalValue>, E::Error> {
    for (idx, p) in params.iter().enumerate() {
        encoder.validate_scalar(p, idx)?;
    }
    let mut out = Vec::with_capacity(binds.len());
    for recipe in binds {
        let val = match recipe {
            BindRecipe::Direct(pid) => {
                let idx = pid.0 as usize;
                let param = params
                    .get(idx)
                    .ok_or_else(|| encoder.invalid_bind_slot(idx))?;
                encoder.encode_scalar(param)?
            }
            BindRecipe::JsonArray(pid) => {
                let idx = pid.0 as usize;
                let param = params
                    .get(idx)
                    .ok_or_else(|| encoder.invalid_bind_slot(idx))?;
                let Scalar::List(items) = param else {
                    return Err(encoder.expected_list(idx));
                };
                RelationalValue::Text(encoder.encode_json_array(items)?)
            }
            BindRecipe::Array(pid, ty) => {
                let idx = pid.0 as usize;
                let param = params
                    .get(idx)
                    .ok_or_else(|| encoder.invalid_bind_slot(idx))?;
                match param {
                    Scalar::Null => RelationalValue::Null,
                    Scalar::List(items) | Scalar::Array(items) => {
                        RelationalValue::Array(*ty, items.clone())
                    }
                    _ => return Err(encoder.expected_list(idx)),
                }
            }
        };
        out.push(val);
    }
    Ok(out)
}

/// Validates `params` and materializes `binds` into [`RelationalValue`]s.
pub fn bind_relational_params(
    binds: &[BindRecipe],
    params: &[Scalar],
    dialect: RelationalDialect,
) -> Result<Vec<RelationalValue>, RelationalValueIssue> {
    let caps = dialect.capabilities();
    bind_relational_params_with(binds, params, &caps)
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{:04x}", c as u32).unwrap();
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Formats a slice of validated column [`Scalar`]s as an RFC-8259 JSON array without external
/// dependencies.
pub fn format_json_array(
    items: &[Scalar],
    caps: DialectCapabilities,
) -> Result<String, RelationalValueIssue> {
    let mut out = String::with_capacity(2 + items.len() * 8);
    out.push('[');
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match item {
            Scalar::Bytes(bytes) => {
                out.push('"');
                for byte in bytes {
                    write!(out, "{byte:02X}").unwrap();
                }
                out.push('"');
            }
            Scalar::Uuid(value) => {
                write!(out, "\"{value:032X}\"").unwrap();
            }
            Scalar::Decimal(value) => {
                if caps.decimal_as_ordered_blob {
                    out.push('"');
                    for byte in value.to_ordered_bytes() {
                        write!(out, "{byte:02X}").unwrap();
                    }
                    out.push('"');
                } else {
                    write!(out, "\"{value}\"").unwrap();
                }
            }
            Scalar::Bool(value) => {
                if caps.bool_as_integer {
                    out.push(if *value { '1' } else { '0' });
                } else {
                    out.push_str(if *value { "true" } else { "false" });
                }
            }
            Scalar::Null => out.push_str("null"),
            Scalar::I64(value) | Scalar::Timestamp(value) | Scalar::Duration(value) => {
                write!(out, "{value}").unwrap();
            }
            Scalar::Date(value) => {
                write!(out, "{value}").unwrap();
            }
            Scalar::U64(value) => {
                write!(out, "{value}").unwrap();
            }
            // SQLite's JSON decimal parser can round a finite f64 to an adjacent
            // value. An i64 JSON token transports every bit through json_each.
            Scalar::F64(value) if caps.json_f64_as_i64_bits => {
                let f = if value.0 == 0.0 { 0.0 } else { value.0 };
                if !f.is_finite() {
                    return Err(RelationalValueIssue::NonFiniteFloat);
                }
                write!(out, "{}", f.to_bits() as i64).unwrap();
            }
            Scalar::F64(value) => {
                let f = if value.0 == 0.0 { 0.0 } else { value.0 };
                if !f.is_finite() {
                    return Err(RelationalValueIssue::NonFiniteFloat);
                }
                write!(out, "{f}").unwrap();
            }
            Scalar::Str(value) => push_json_str(&mut out, value),
            Scalar::Sym(value) => push_json_str(&mut out, value.name()),
            Scalar::Vector(v) => {
                if caps.vector_as_text {
                    let text = format_pg_vector(v)?;
                    push_json_str(&mut out, &text);
                } else {
                    out.push('"');
                    for &c in v.iter() {
                        if !c.is_finite() {
                            return Err(RelationalValueIssue::NonFiniteFloat);
                        }
                        let f = if c == 0.0 { 0.0f32 } else { c };
                        for byte in f.to_le_bytes() {
                            write!(out, "{byte:02X}").unwrap();
                        }
                    }
                    out.push('"');
                }
            }
            Scalar::Array(inner) => {
                let encoded = format_json_array(inner, caps)?;
                push_json_str(&mut out, &encoded);
            }
            Scalar::List(_) => return Err(RelationalValueIssue::UnexpectedList),
            Scalar::Invalid(err) => return Err(RelationalValueIssue::InvalidScalar(err.clone())),
        }
    }
    out.push(']');
    Ok(out)
}
