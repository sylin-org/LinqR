//! Compact, zero-serde binary row encoding and decoding for `linqr-redb`.

use crate::{KvPlan, RedbRefusal};
use linqr::ir::{ColType, ColumnDef, FieldId};
use linqr::{Decimal, DecodeError, Queryable};
use linqr_store::{FieldValue, InputRow, Real, Scalar, StorageError, enum_value};

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_I64: u8 = 2;
const TAG_U64: u8 = 3;
const TAG_F64: u8 = 4;
const TAG_DECIMAL: u8 = 5;
const TAG_STR: u8 = 6;
const TAG_SYM: u8 = 7;
const TAG_BYTES: u8 = 8;
const TAG_TIMESTAMP: u8 = 9;
const TAG_DATE: u8 = 10;
const TAG_UUID: u8 = 11;
const TAG_VECTOR: u8 = 12;
const TAG_ARRAY: u8 = 13;
const TAG_DURATION: u8 = 14;

fn encode_scalar_into(
    scalar: Scalar,
    col: &ColumnDef,
    out: &mut Vec<u8>,
) -> Result<(), StorageError> {
    match scalar {
        Scalar::Null => out.push(TAG_NULL),
        Scalar::Bool(v) => {
            out.push(TAG_BOOL);
            out.push(u8::from(v));
        }
        Scalar::I64(v) => {
            out.push(TAG_I64);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Scalar::U64(v) => {
            out.push(TAG_U64);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Scalar::F64(r) => {
            if !r.is_finite() {
                return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
            }
            out.push(TAG_F64);
            let v = if r.0 == 0.0 { 0.0 } else { r.0 };
            out.extend_from_slice(&v.to_le_bytes());
        }
        Scalar::Decimal(d) => {
            out.push(TAG_DECIMAL);
            out.extend_from_slice(&d.to_ordered_bytes());
        }
        Scalar::Str(s) => {
            out.push(TAG_STR);
            let bytes = s.as_bytes();
            let len = u32::try_from(bytes.len()).map_err(|_| {
                StorageError::value(RedbRefusal::UnsupportedType(
                    "string exceeds u32 length".into(),
                ))
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Scalar::Sym(sym) => {
            out.push(TAG_SYM);
            let bytes = sym.name().as_bytes();
            let len = u32::try_from(bytes.len()).map_err(|_| {
                StorageError::value(RedbRefusal::UnsupportedType(
                    "symbol exceeds u32 length".into(),
                ))
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Scalar::Bytes(b) => {
            out.push(TAG_BYTES);
            let len = u32::try_from(b.len()).map_err(|_| {
                StorageError::value(RedbRefusal::UnsupportedType(
                    "bytes exceed u32 length".into(),
                ))
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&b);
        }
        Scalar::Timestamp(us) => {
            out.push(TAG_TIMESTAMP);
            out.extend_from_slice(&us.to_le_bytes());
        }
        Scalar::Duration(us) => {
            out.push(TAG_DURATION);
            out.extend_from_slice(&us.to_le_bytes());
        }
        Scalar::Date(days) => {
            out.push(TAG_DATE);
            out.extend_from_slice(&days.to_le_bytes());
        }
        Scalar::Uuid(u) => {
            out.push(TAG_UUID);
            out.extend_from_slice(&u.to_le_bytes());
        }
        Scalar::Vector(v) => {
            out.push(TAG_VECTOR);
            let len = u32::try_from(v.len()).map_err(|_| {
                StorageError::value(RedbRefusal::UnsupportedType(
                    "vector exceeds u32 length".into(),
                ))
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            for &c in v.iter() {
                if !c.is_finite() {
                    return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
                }
                let f = if c == 0.0 { 0.0f32 } else { c };
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
        Scalar::Array(items) => {
            out.push(TAG_ARRAY);
            let mut body = Vec::new();
            let count = u32::try_from(items.len()).map_err(|_| {
                StorageError::value(RedbRefusal::UnsupportedType(
                    "array exceeds u32 length".into(),
                ))
            })?;
            body.extend_from_slice(&count.to_le_bytes());
            for item in items {
                encode_scalar_into(item, col, &mut body)?;
            }
            let byte_len = u32::try_from(body.len()).map_err(|_| {
                StorageError::value(RedbRefusal::UnsupportedType(
                    "array exceeds u32 byte length".into(),
                ))
            })?;
            out.extend_from_slice(&byte_len.to_le_bytes());
            out.extend_from_slice(&body);
        }
        Scalar::Invalid(e) => return Err(StorageError::value(e)),
        Scalar::List(_) => {
            return Err(StorageError::value(RedbRefusal::UnsupportedType(format!(
                "unexpected list scalar for column `{}`",
                col.path.join(".")
            ))));
        }
    }
    Ok(())
}

/// Encodes an entity's leaf columns into compact binary bytes, validating every cell.
pub fn encode_entity<T: Queryable>(row: &T) -> Result<Vec<u8>, StorageError> {
    let schema = T::schema();
    let mut out = Vec::with_capacity(schema.columns.len() * 12);
    out.extend_from_slice(&(schema.columns.len() as u16).to_le_bytes());

    for (col_idx, col) in schema.columns.iter().enumerate() {
        let fid = FieldId(col_idx as u16);
        encode_scalar_into(row.field_scalar(fid), col, &mut out)?;
    }
    Ok(out)
}

pub(super) struct Entry {
    pub plan: std::sync::Arc<KvPlan>,
    pub slot: usize,
    pub guard: redb::AccessGuard<'static, &'static [u8]>,
    // Ordinal and byte offset of the next frame. Rewind for out-of-order reads.
    pub next: std::cell::Cell<(usize, usize)>,
}

impl InputRow for Entry {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
        let plan = &self.plan.relations[self.slot];
        let value = self.guard.value();
        let idx = usize::from(field.0);
        let (mut next, offset) = self.next.get();
        let mut bytes = value;
        if next == 0 || idx < next {
            next = 0;
            let count = usize::from(u16::from_le_bytes(read(&mut bytes)?));
            if count != plan.schema.columns.len() {
                return Err(StorageError::engine(DecodeError(format!(
                    "redb row has {count} columns, expected {}",
                    plan.schema.columns.len()
                ))));
            }
        } else {
            bytes = &value[offset..];
        }
        for col in &plan.schema.columns[next..idx] {
            frame(&mut bytes, col)?;
        }
        let col = &plan.schema.columns[idx];
        let raw = frame(&mut bytes, col)?;
        self.next.set((idx + 1, value.len() - bytes.len()));
        let Some(raw) = raw else {
            return if col.nullable {
                Ok(FieldValue::owned(Scalar::Null))
            } else {
                Err(StorageError::engine(DecodeError(format!(
                    "NULL stored in non-nullable redb column '{}'",
                    col.path.join(".")
                ))))
            };
        };
        let mut raw = raw;
        Ok(FieldValue::owned(match col.ty {
            ColType::Bool => Scalar::Bool(raw[0] != 0),
            ColType::I64 => Scalar::I64(i64::from_le_bytes(read(&mut raw)?)),
            ColType::U64 => Scalar::U64(u64::from_le_bytes(read(&mut raw)?)),
            ColType::F64 => {
                let v = f64::from_le_bytes(read(&mut raw)?);
                if !v.is_finite() {
                    return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
                }
                Scalar::F64(Real(if v == 0.0 { 0.0 } else { v }))
            }
            ColType::Decimal => {
                Scalar::Decimal(Decimal::from_ordered_bytes(read(&mut raw)?).ok_or_else(|| {
                    StorageError::engine(DecodeError("corrupt redb Decimal".into()))
                })?)
            }
            ColType::Text | ColType::Sym => {
                let text = std::str::from_utf8(raw).map_err(|e| {
                    StorageError::engine(DecodeError(format!("invalid UTF-8: {e}")))
                })?;
                if col.ty == ColType::Text {
                    return Ok(FieldValue::Text(text.into()));
                } else {
                    enum_value(
                        linqr::ir::EnumMeta {
                            variants: plan.variants_for(idx),
                        },
                        text,
                    )
                    .ok_or_else(|| {
                        StorageError::engine(DecodeError(format!(
                            "unknown enum variant '{text}' in redb column '{}'",
                            col.path.join(".")
                        )))
                    })?
                }
            }
            ColType::Bytes => return Ok(FieldValue::Bytes(raw.into())),
            ColType::Timestamp => Scalar::Timestamp(i64::from_le_bytes(read(&mut raw)?)),
            ColType::Duration => Scalar::Duration(i64::from_le_bytes(read(&mut raw)?)),
            ColType::Date => Scalar::Date(i32::from_le_bytes(read(&mut raw)?)),
            ColType::Uuid => Scalar::Uuid(u128::from_le_bytes(read(&mut raw)?)),
            ColType::Vector(dim) => {
                let mut coords = Vec::with_capacity(usize::from(dim));
                while !raw.is_empty() {
                    let f = f32::from_le_bytes(read(&mut raw)?);
                    if !f.is_finite() {
                        return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
                    }
                    coords.push(if f == 0.0 { 0.0 } else { f });
                }
                Scalar::Vector(linqr::VectorData::from_slice(&coords))
            }
            ColType::Array(elem_ty) => {
                let elem_col = col.array_element().expect("array column");
                let count = u32::from_le_bytes(read(&mut raw)?) as usize;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    let elem_raw = frame(&mut raw, &elem_col)?.ok_or_else(|| {
                        StorageError::engine(DecodeError(
                            "unexpected NULL element in redb array".into(),
                        ))
                    })?;
                    items.push(decode_raw_scalar(
                        elem_ty.col_type(),
                        elem_raw,
                        col,
                        plan.variants_for(idx),
                    )?);
                }
                Scalar::Array(items)
            }
            _ => unreachable!("frame rejected unsupported types"),
        }))
    }
}

fn decode_raw_scalar(
    ty: ColType,
    mut raw: &[u8],
    col: &ColumnDef,
    variants: &'static [&'static str],
) -> Result<Scalar, StorageError> {
    Ok(match ty {
        ColType::Bool => Scalar::Bool(raw[0] != 0),
        ColType::I64 => Scalar::I64(i64::from_le_bytes(read(&mut raw)?)),
        ColType::U64 => Scalar::U64(u64::from_le_bytes(read(&mut raw)?)),
        ColType::F64 => {
            let v = f64::from_le_bytes(read(&mut raw)?);
            if !v.is_finite() {
                return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
            }
            Scalar::F64(Real(if v == 0.0 { 0.0 } else { v }))
        }
        ColType::Decimal => Scalar::Decimal(
            Decimal::from_ordered_bytes(read(&mut raw)?)
                .ok_or_else(|| StorageError::engine(DecodeError("corrupt redb Decimal".into())))?,
        ),
        ColType::Text => {
            let text = std::str::from_utf8(raw)
                .map_err(|e| StorageError::engine(DecodeError(format!("invalid UTF-8: {e}"))))?;
            Scalar::Str(text.to_owned())
        }
        ColType::Sym => {
            let text = std::str::from_utf8(raw)
                .map_err(|e| StorageError::engine(DecodeError(format!("invalid UTF-8: {e}"))))?;
            enum_value(linqr::ir::EnumMeta { variants }, text).ok_or_else(|| {
                StorageError::engine(DecodeError(format!(
                    "unknown enum variant '{text}' in redb column '{}'",
                    col.path.join(".")
                )))
            })?
        }
        ColType::Timestamp => Scalar::Timestamp(i64::from_le_bytes(read(&mut raw)?)),
        ColType::Duration => Scalar::Duration(i64::from_le_bytes(read(&mut raw)?)),
        ColType::Date => Scalar::Date(i32::from_le_bytes(read(&mut raw)?)),
        ColType::Uuid => Scalar::Uuid(u128::from_le_bytes(read(&mut raw)?)),
        _ => {
            return Err(StorageError::engine(DecodeError(format!(
                "unsupported redb array element type {ty:?}"
            ))));
        }
    })
}

fn eof() -> StorageError {
    StorageError::engine(RedbRefusal::CorruptValue(
        "unexpected EOF decoding row".into(),
    ))
}

fn read<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], StorageError> {
    let (head, tail) = bytes.split_first_chunk().ok_or_else(eof)?;
    *bytes = tail;
    Ok(*head)
}

/// The same bounds checks locate a skipped cell and delimit a demanded one.
fn frame<'a>(bytes: &mut &'a [u8], col: &ColumnDef) -> Result<Option<&'a [u8]>, StorageError> {
    let [tag] = read(bytes)?;
    let len = match (col.ty, tag) {
        (_, TAG_NULL) => return Ok(None),
        (ColType::Bool, TAG_BOOL) => 1,
        (ColType::I64, TAG_I64)
        | (ColType::U64, TAG_U64)
        | (ColType::F64, TAG_F64)
        | (ColType::Timestamp, TAG_TIMESTAMP)
        | (ColType::Duration, TAG_DURATION) => 8,
        (ColType::Date, TAG_DATE) => 4,
        (ColType::Uuid, TAG_UUID) => 16,
        (ColType::Decimal, TAG_DECIMAL) => 24,
        (ColType::Text, TAG_STR)
        | (ColType::Sym, TAG_SYM)
        | (ColType::Bytes, TAG_BYTES)
        | (ColType::Array(_), TAG_ARRAY) => u32::from_le_bytes(read(bytes)?) as usize,
        (ColType::Vector(dim), TAG_VECTOR) => {
            let n = u32::from_le_bytes(read(bytes)?);
            if n != u32::from(dim) {
                return Err(StorageError::engine(DecodeError(format!(
                    "expected Vector<{dim}>, got length {n}"
                ))));
            }
            usize::from(dim) * 4
        }
        _ => {
            return Err(StorageError::engine(DecodeError(format!(
                "redb column '{}' tag {tag} does not match {:?}",
                col.path.join("."),
                col.ty
            ))));
        }
    };
    let (raw, rest) = bytes.split_at_checked(len).ok_or_else(eof)?;
    *bytes = rest;
    Ok(Some(raw))
}
