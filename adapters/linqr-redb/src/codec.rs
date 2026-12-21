//! Compact, zero-serde binary row encoding and decoding for `linqr-redb`.

use crate::RedbRefusal;
use linqr::ir::{ColType, ColumnDef, FieldId};
use linqr::{Decimal, DecodeError, Queryable};
use linqr_store::{enum_value, Real, Scalar, Schema, StorageError};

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

/// Validates bound query parameters for non-finite floats or invalid scalars before execution.
pub fn validate_params(params: &[Scalar]) -> Result<(), StorageError> {
    fn check_one(s: &Scalar) -> Result<(), StorageError> {
        match s {
            Scalar::F64(r) if !r.is_finite() => {
                Err(StorageError::value(RedbRefusal::NonFiniteFloat))
            }
            Scalar::Invalid(e) => Err(StorageError::value(e.clone())),
            Scalar::List(items) => {
                for item in items {
                    check_one(item)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    for p in params {
        check_one(p)?;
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
        let scalar = row.field_scalar(fid);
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
                    StorageError::value(RedbRefusal::UnsupportedType("string exceeds u32 length".into()))
                })?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Scalar::Sym(sym) => {
                out.push(TAG_SYM);
                let bytes = sym.name().as_bytes();
                let len = u32::try_from(bytes.len()).map_err(|_| {
                    StorageError::value(RedbRefusal::UnsupportedType("symbol exceeds u32 length".into()))
                })?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Scalar::Bytes(b) => {
                out.push(TAG_BYTES);
                let len = u32::try_from(b.len()).map_err(|_| {
                    StorageError::value(RedbRefusal::UnsupportedType("bytes exceed u32 length".into()))
                })?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&b);
            }
            Scalar::Timestamp(us) => {
                out.push(TAG_TIMESTAMP);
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
            Scalar::Invalid(e) => return Err(StorageError::value(e)),
            Scalar::List(_) => {
                return Err(StorageError::value(RedbRefusal::UnsupportedType(format!(
                    "unexpected list scalar for column `{}`",
                    col.path.join(".")
                ))));
            }
        }
    }
    Ok(out)
}

/// Decodes a stored binary row into `Vec<Scalar>` matching `schema.columns`, validating
/// nullability, finite floats, and enum variant names (ranked via `variants_for`).
pub fn decode_row(
    schema: &'static Schema,
    bytes: &[u8],
    variants_for: &dyn Fn(usize) -> &'static [&'static str],
) -> Result<Vec<Scalar>, StorageError> {
    let mut cursor = Cursor::new(bytes);
    let count = usize::from(cursor.read_u16()?);
    if count != schema.columns.len() {
        return Err(StorageError::engine(DecodeError(format!(
            "redb row has {count} columns, expected {}",
            schema.columns.len()
        ))));
    }

    let mut row = Vec::with_capacity(count);
    for (col_idx, col) in schema.columns.iter().enumerate() {
        let tag = cursor.read_u8()?;
        if tag == TAG_NULL {
            if !col.nullable {
                return Err(StorageError::engine(DecodeError(format!(
                    "NULL stored in non-nullable redb column `{}`",
                    col.path.join(".")
                ))));
            }
            row.push(Scalar::Null);
            continue;
        }
        let val = decode_cell(col, col_idx, tag, variants_for, &mut cursor)?;
        row.push(val);
    }
    Ok(row)
}

fn decode_cell(
    col: &ColumnDef,
    col_idx: usize,
    tag: u8,
    variants_for: &dyn Fn(usize) -> &'static [&'static str],
    cursor: &mut Cursor<'_>,
) -> Result<Scalar, StorageError> {
    match (col.ty, tag) {
        (ColType::Bool, TAG_BOOL) => Ok(Scalar::Bool(cursor.read_u8()? != 0)),
        (ColType::I64, TAG_I64) => Ok(Scalar::I64(i64::from_le_bytes(cursor.read_array::<8>()?))),
        (ColType::U64, TAG_U64) => Ok(Scalar::U64(u64::from_le_bytes(cursor.read_array::<8>()?))),
        (ColType::F64, TAG_F64) => {
            let v = f64::from_le_bytes(cursor.read_array::<8>()?);
            if !v.is_finite() {
                return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
            }
            Ok(Scalar::F64(Real(if v == 0.0 { 0.0 } else { v })))
        }
        (ColType::Decimal, TAG_DECIMAL) => {
            let arr = cursor.read_array::<24>()?;
            let dec = Decimal::from_ordered_bytes(arr)
                .ok_or_else(|| StorageError::engine(DecodeError("corrupt redb Decimal".into())))?;
            Ok(Scalar::Decimal(dec))
        }
        (ColType::Text, TAG_STR) => {
            let len = cursor.read_u32()? as usize;
            let raw = cursor.read_slice(len)?;
            let s = std::str::from_utf8(raw)
                .map_err(|e| StorageError::engine(DecodeError(format!("invalid UTF-8: {e}"))))?;
            Ok(Scalar::Str(s.to_owned()))
        }
        (ColType::Sym, TAG_SYM) => {
            let len = cursor.read_u32()? as usize;
            let raw = cursor.read_slice(len)?;
            let name = std::str::from_utf8(raw)
                .map_err(|e| StorageError::engine(DecodeError(format!("invalid UTF-8: {e}"))))?;
            let variants = variants_for(col_idx);
            enum_value(linqr::ir::EnumMeta { variants }, name).ok_or_else(|| {
                StorageError::engine(DecodeError(format!(
                    "unknown enum variant `{name}` in redb column `{}`",
                    col.path.join(".")
                )))
            })
        }
        (ColType::Bytes, TAG_BYTES) => {
            let len = cursor.read_u32()? as usize;
            Ok(Scalar::Bytes(cursor.read_slice(len)?.to_vec()))
        }
        (ColType::Timestamp, TAG_TIMESTAMP) => {
            Ok(Scalar::Timestamp(i64::from_le_bytes(cursor.read_array::<8>()?)))
        }
        (ColType::Date, TAG_DATE) => {
            Ok(Scalar::Date(i32::from_le_bytes(cursor.read_array::<4>()?)))
        }
        (ColType::Uuid, TAG_UUID) => {
            Ok(Scalar::Uuid(u128::from_le_bytes(cursor.read_array::<16>()?)))
        }
        (ColType::Vector(dim), TAG_VECTOR) => {
            let len = cursor.read_u32()? as usize;
            if len != usize::from(dim) {
                return Err(StorageError::engine(DecodeError(format!(
                    "expected Vector<{dim}>, got length {len}"
                ))));
            }
            let mut coords = Vec::with_capacity(len);
            for _ in 0..len {
                let f = f32::from_le_bytes(cursor.read_array::<4>()?);
                if !f.is_finite() {
                    return Err(StorageError::value(RedbRefusal::NonFiniteFloat));
                }
                coords.push(if f == 0.0 { 0.0 } else { f });
            }
            Ok(Scalar::Vector(linqr::VectorData::from_slice(&coords)))
        }
        _ => Err(StorageError::engine(DecodeError(format!(
            "redb column `{}` tag {tag} does not match {:?}",
            col.path.join("."),
            col.ty
        )))),
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], StorageError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.bytes.len())
            .ok_or_else(|| {
                StorageError::engine(RedbRefusal::CorruptValue("unexpected EOF decoding row".into()))
            })?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, StorageError> {
        Ok(self.read_slice(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, StorageError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, StorageError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], StorageError> {
        let slice = self.read_slice(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }
}
