//! Arrow `RecordBatch` and Apache Parquet encoding and decoding for LinqR schemas.

use crate::ParquetRefusal;
use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, DurationMicrosecondBuilder,
    FixedSizeBinaryBuilder, FixedSizeListBuilder, Float32Builder, Float64Builder, Int64Builder,
    ListBuilder, StringBuilder, TimestampMicrosecondBuilder, UInt64Builder,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array,
    DurationMicrosecondArray, FixedSizeBinaryArray, FixedSizeListArray, Float32Array, Float64Array,
    Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeListArray,
    LargeStringArray, ListArray, RecordBatch, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field as ArrowField, Schema as ArrowSchema, TimeUnit};
use bytes::Bytes;
use linqr::ir::{ColType, ColumnDef, FieldId};
use linqr::{Decimal, DecodeError, Queryable};
use linqr_store::{FieldValue, Real, Scalar, Schema, StorageError, enum_value};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use std::sync::Arc;

/// Maps a [`ColumnDef`] to its canonical column name in Parquet (`"a.b"` dotted leaf path, or
/// `#[columnar(column = "...")]` / `#[relational(column = "...")]` override if present).
pub fn parquet_column_name(col: &ColumnDef) -> String {
    if let Some(name) = col.note("columnar", "column") {
        return name.to_owned();
    }
    if let Some(name) = col.note("parquet", "column") {
        return name.to_owned();
    }
    if col.path.len() == 1
        && let Some(name) = col.note("relational", "column")
    {
        return name.to_owned();
    }
    col.path.join(".")
}

/// Maps a [`ColType`] to its canonical Arrow [`DataType`].
pub fn arrow_type_for(ty: ColType) -> Result<DataType, StorageError> {
    Ok(match ty {
        ColType::Bool => DataType::Boolean,
        ColType::I64 => DataType::Int64,
        ColType::U64 => DataType::UInt64,
        ColType::F64 => DataType::Float64,
        // 24-byte byte-lexicographically order-preserving encoding (`Decimal::to_ordered_bytes`),
        // enabling exact multi-scale storage AND exact Parquet min/max statistics pruning.
        ColType::Decimal => DataType::FixedSizeBinary(24),
        ColType::Text | ColType::Sym => DataType::Utf8,
        ColType::Bytes => DataType::Binary,
        ColType::Timestamp => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        ColType::Duration => DataType::Duration(TimeUnit::Microsecond),
        ColType::Date => DataType::Date32,
        ColType::Uuid => DataType::FixedSizeBinary(16),
        ColType::Vector(dim) if dim != 0 => DataType::FixedSizeList(
            Arc::new(ArrowField::new("item", DataType::Float32, false)),
            i32::from(dim),
        ),
        ColType::Array(elem) => DataType::List(Arc::new(ArrowField::new(
            "item",
            arrow_type_for(elem.col_type())?,
            false,
        ))),
        other => {
            return Err(StorageError::unsupported(ParquetRefusal::UnsupportedType(
                format!("unsupported Arrow column type {other:?}"),
            )));
        }
    })
}

pub(crate) const FINGERPRINT: &str = "linqr.schema";
pub(crate) fn descriptor(schema: &Schema) -> Result<String, StorageError> {
    linqr_store::schema_fingerprint(schema, "parquet/arrow/1", parquet_column_name)
}

/// Builds the canonical [`ArrowSchema`] for a LinqR [`Schema`].
pub fn arrow_schema_for(schema: &'static Schema) -> Result<Arc<ArrowSchema>, StorageError> {
    let fields: Vec<ArrowField> = schema
        .columns
        .iter()
        .map(|col| {
            Ok(ArrowField::new(
                parquet_column_name(col),
                arrow_type_for(col.ty)?,
                col.nullable,
            ))
        })
        .collect::<Result<_, StorageError>>()?;
    Ok(Arc::new(ArrowSchema::new_with_metadata(
        fields,
        [(FINGERPRINT.to_owned(), descriptor(schema)?)],
    )))
}

/// Converts typed entities `rows` into an Arrow [`RecordBatch`], validating every cell.
pub fn entities_to_record_batch<T: Queryable>(rows: &[T]) -> Result<RecordBatch, StorageError> {
    let schema = T::schema();
    let arrow_schema = arrow_schema_for(schema)?;
    let num_rows = rows.len();
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(schema.columns.len());

    for (col_idx, col) in schema.columns.iter().enumerate() {
        let fid = FieldId(col_idx as u16);
        let arr: ArrayRef = match col.ty {
            ColType::Bool => {
                let mut b = BooleanBuilder::with_capacity(num_rows);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Bool(v) => b.append_value(v),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::I64 => {
                let mut b = Int64Builder::with_capacity(num_rows);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::I64(v) => b.append_value(v),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::U64 => {
                let mut b = UInt64Builder::with_capacity(num_rows);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::U64(v) => b.append_value(v),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::F64 => {
                let mut b = Float64Builder::with_capacity(num_rows);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::F64(r) => {
                            if !r.0.is_finite() {
                                return Err(StorageError::value(ParquetRefusal::NonFiniteFloat));
                            }
                            b.append_value(if r.0 == 0.0 { 0.0 } else { r.0 });
                        }
                        Scalar::Invalid(e) => return Err(StorageError::value(e)),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Decimal => {
                let mut b = FixedSizeBinaryBuilder::with_capacity(num_rows, 24);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Decimal(d) => {
                            b.append_value(d.to_ordered_bytes()).map_err(|e| {
                                StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                            })?;
                        }
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Text => {
                let mut b = StringBuilder::with_capacity(num_rows, num_rows * 16);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Str(s) => b.append_value(&s),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Sym => {
                let mut b = StringBuilder::with_capacity(num_rows, num_rows * 8);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Sym(s) => b.append_value(s.name()),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Bytes => {
                let mut b = BinaryBuilder::with_capacity(num_rows, num_rows * 16);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Bytes(bytes) => b.append_value(&bytes),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Timestamp => {
                let mut b =
                    TimestampMicrosecondBuilder::with_capacity(num_rows).with_timezone("UTC");
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Timestamp(us) => b.append_value(us),
                        Scalar::Invalid(e) => return Err(StorageError::value(e)),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Duration => {
                let mut b = DurationMicrosecondBuilder::with_capacity(num_rows);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Duration(us) => b.append_value(us),
                        Scalar::Invalid(e) => return Err(StorageError::value(e)),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Date => {
                let mut b = Date32Builder::with_capacity(num_rows);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Date(days) => b.append_value(days),
                        Scalar::Invalid(e) => return Err(StorageError::value(e)),
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Uuid => {
                let mut b = FixedSizeBinaryBuilder::with_capacity(num_rows, 16);
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => b.append_null(),
                        Scalar::Uuid(u) => {
                            b.append_value(u.to_be_bytes()).map_err(|e| {
                                StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                            })?;
                        }
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Vector(dim) => {
                let dim_usize = usize::from(dim);
                let mut b = FixedSizeListBuilder::with_capacity(
                    Float32Builder::with_capacity(num_rows * dim_usize),
                    i32::from(dim),
                    num_rows,
                )
                .with_field(ArrowField::new("item", DataType::Float32, false));
                for row in rows {
                    match row.field_scalar(fid) {
                        Scalar::Null => {
                            for _ in 0..dim_usize {
                                b.values().append_value(0.0);
                            }
                            b.append(false);
                        }
                        Scalar::Vector(v) => {
                            if v.len() != dim_usize {
                                return Err(StorageError::value(ParquetRefusal::UnsupportedType(
                                    format!("expected Vector<{dim}>, got length {}", v.len()),
                                )));
                            }
                            for &c in v.iter() {
                                if !c.is_finite() {
                                    return Err(StorageError::value(
                                        ParquetRefusal::NonFiniteFloat,
                                    ));
                                }
                                b.values().append_value(if c == 0.0 { 0.0 } else { c });
                            }
                            b.append(true);
                        }
                        other => return Err(unexpected_scalar(col, &other)),
                    }
                }
                Arc::new(b.finish())
            }
            ColType::Array(elem_ty) => encode_list_column(rows, fid, col, elem_ty)?,
            #[allow(unreachable_patterns)]
            other => {
                return Err(StorageError::unsupported(ParquetRefusal::UnsupportedType(
                    format!("{other:?}"),
                )));
            }
        };
        columns.push(arr);
    }

    RecordBatch::try_new(arrow_schema, columns)
        .map_err(|e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())))
}

fn unexpected_scalar(col: &ColumnDef, got: &Scalar) -> StorageError {
    match got {
        Scalar::Invalid(e) => StorageError::value(e.clone()),
        _ => StorageError::value(ParquetRefusal::UnsupportedType(format!(
            "unexpected scalar {:?} for column {}",
            got.kind(),
            col.path.join(".")
        ))),
    }
}

/// Encodes one or more [`RecordBatch`]es into Snappy-compressed Parquet bytes with page/chunk
/// column statistics enabled and `max_row_group_size` rows per row group.
pub fn batches_to_parquet_bytes(
    arrow_schema: Arc<ArrowSchema>,
    batches: &[RecordBatch],
    max_row_group_size: usize,
) -> Result<Bytes, StorageError> {
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_statistics_enabled(EnabledStatistics::Chunk)
        .set_max_row_group_row_count(Some(max_row_group_size.max(1)))
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, arrow_schema, Some(props))
        .map_err(|e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())))?;
    for batch in batches {
        writer
            .write(batch)
            .map_err(|e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())))?;
    }
    writer
        .close()
        .map_err(|e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())))?;
    Ok(Bytes::from(buf))
}

/// Validate only the cell reached by the scan, even within a single Arrow batch.
pub(crate) fn decode_cell<'a>(
    col_def: &ColumnDef,
    enum_variants: &'static [&'static str],
    arr: &'a dyn Array,
    i: usize,
) -> Result<FieldValue<'a>, StorageError> {
    if arr.is_null(i) {
        if col_def.nullable {
            return Ok(FieldValue::owned(Scalar::Null));
        }
        return Err(StorageError::engine(DecodeError(format!(
            "NULL stored in non-nullable Parquet column `{}`",
            col_def.path.join(".")
        ))));
    }

    Ok(FieldValue::owned(match col_def.ty {
        ColType::Bool => {
            let a = arr
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(|| type_mismatch_err(col_def, "Boolean", arr.data_type()))?;
            Scalar::Bool(a.value(i))
        }
        ColType::I64 => {
            if let Some(a) = arr.as_any().downcast_ref::<Int64Array>() {
                Scalar::I64(a.value(i))
            } else if let Some(a) = arr.as_any().downcast_ref::<Int32Array>() {
                Scalar::I64(i64::from(a.value(i)))
            } else if let Some(a) = arr.as_any().downcast_ref::<Int16Array>() {
                Scalar::I64(i64::from(a.value(i)))
            } else if let Some(a) = arr.as_any().downcast_ref::<Int8Array>() {
                Scalar::I64(i64::from(a.value(i)))
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "Int64/Int32/Int16/Int8",
                    arr.data_type(),
                ));
            }
        }
        ColType::U64 => {
            if let Some(a) = arr.as_any().downcast_ref::<UInt64Array>() {
                Scalar::U64(a.value(i))
            } else if let Some(a) = arr.as_any().downcast_ref::<UInt32Array>() {
                Scalar::U64(u64::from(a.value(i)))
            } else if let Some(a) = arr.as_any().downcast_ref::<UInt16Array>() {
                Scalar::U64(u64::from(a.value(i)))
            } else if let Some(a) = arr.as_any().downcast_ref::<UInt8Array>() {
                Scalar::U64(u64::from(a.value(i)))
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "UInt64/UInt32/UInt16/UInt8",
                    arr.data_type(),
                ));
            }
        }
        ColType::F64 => {
            if let Some(a) = arr.as_any().downcast_ref::<Float64Array>() {
                let v = a.value(i);
                if !v.is_finite() {
                    return Err(StorageError::value(ParquetRefusal::NonFiniteFloat));
                }
                Scalar::F64(Real(if v == 0.0 { 0.0 } else { v }))
            } else if let Some(a) = arr.as_any().downcast_ref::<Float32Array>() {
                let v = f64::from(a.value(i));
                if !v.is_finite() {
                    return Err(StorageError::value(ParquetRefusal::NonFiniteFloat));
                }
                Scalar::F64(Real(if v == 0.0 { 0.0 } else { v }))
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "Float64/Float32",
                    arr.data_type(),
                ));
            }
        }
        ColType::Decimal => {
            if let Some(a) = arr.as_any().downcast_ref::<FixedSizeBinaryArray>() {
                if a.value_length() != 24 {
                    return Err(type_mismatch_err(
                        col_def,
                        "FixedSizeBinary(24)",
                        arr.data_type(),
                    ));
                }
                let bytes: [u8; 24] = a.value(i).try_into().map_err(|_| {
                    StorageError::engine(DecodeError("invalid 24-byte decimal".into()))
                })?;
                let dec = Decimal::from_ordered_bytes(bytes).ok_or_else(|| {
                    StorageError::engine(DecodeError(
                        "corrupt ordered-bytes Decimal in Parquet".into(),
                    ))
                })?;
                Scalar::Decimal(dec)
            } else if let Some(a) = arr.as_any().downcast_ref::<Decimal128Array>() {
                let scale = a.scale();
                if !(0..=28).contains(&scale) {
                    return Err(StorageError::value(ParquetRefusal::UnsupportedType(
                        format!("Decimal128 scale {scale} outside 0..=28"),
                    )));
                }
                let scale_u8 = scale as u8;
                let raw = a.value(i);
                let dec = Decimal::try_new(raw, scale_u8).ok_or_else(|| {
                    StorageError::value(ParquetRefusal::UnsupportedType(format!(
                        "Decimal128 value {raw} exceeds 96-bit LinqR Decimal range"
                    )))
                })?;
                Scalar::Decimal(dec)
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "FixedSizeBinary(24)/Decimal128",
                    arr.data_type(),
                ));
            }
        }
        ColType::Text => {
            if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
                return Ok(FieldValue::Text(a.value(i).into()));
            } else if let Some(a) = arr.as_any().downcast_ref::<LargeStringArray>() {
                return Ok(FieldValue::Text(a.value(i).into()));
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "Utf8/LargeUtf8",
                    arr.data_type(),
                ));
            }
        }
        ColType::Sym => {
            let variants = if enum_variants.is_empty() {
                col_def.variants.unwrap_or(&[])
            } else {
                enum_variants
            };
            if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
                let name = a.value(i);
                enum_value(linqr::ir::EnumMeta { variants }, name).ok_or_else(|| {
                    StorageError::engine(DecodeError(format!(
                        "unknown enum variant `{name}` in column `{}`",
                        col_def.path.join(".")
                    )))
                })?
            } else {
                return Err(type_mismatch_err(col_def, "Utf8", arr.data_type()));
            }
        }
        ColType::Bytes => {
            if let Some(a) = arr.as_any().downcast_ref::<BinaryArray>() {
                return Ok(FieldValue::Bytes(a.value(i).into()));
            } else if let Some(a) = arr.as_any().downcast_ref::<LargeBinaryArray>() {
                return Ok(FieldValue::Bytes(a.value(i).into()));
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "Binary/LargeBinary",
                    arr.data_type(),
                ));
            }
        }
        ColType::Timestamp => {
            if let Some(a) = arr.as_any().downcast_ref::<TimestampMicrosecondArray>() {
                Scalar::Timestamp(a.value(i))
            } else if let Some(a) = arr.as_any().downcast_ref::<TimestampMillisecondArray>() {
                let ms = a.value(i);
                let us = ms.checked_mul(1_000).ok_or_else(|| {
                    StorageError::value(ParquetRefusal::UnsupportedType(
                        "timestamp millisecond overflow".into(),
                    ))
                })?;
                Scalar::Timestamp(us)
            } else if let Some(a) = arr.as_any().downcast_ref::<TimestampSecondArray>() {
                let s = a.value(i);
                let us = s.checked_mul(1_000_000).ok_or_else(|| {
                    StorageError::value(ParquetRefusal::UnsupportedType(
                        "timestamp second overflow".into(),
                    ))
                })?;
                Scalar::Timestamp(us)
            } else if let Some(a) = arr.as_any().downcast_ref::<TimestampNanosecondArray>() {
                let ns = a.value(i);
                if ns % 1_000 != 0 {
                    return Err(StorageError::value(ParquetRefusal::UnsupportedType(
                                "sub-microsecond nanosecond timestamp cannot be represented without truncation".into(),
                            )));
                }
                Scalar::Timestamp(ns / 1_000)
            } else {
                return Err(type_mismatch_err(col_def, "Timestamp", arr.data_type()));
            }
        }
        ColType::Duration => {
            if let Some(a) = arr.as_any().downcast_ref::<DurationMicrosecondArray>() {
                Scalar::Duration(a.value(i))
            } else if let Some(a) = arr.as_any().downcast_ref::<Int64Array>() {
                Scalar::Duration(a.value(i))
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "Duration(Microsecond)",
                    arr.data_type(),
                ));
            }
        }
        ColType::Date => {
            let a = arr
                .as_any()
                .downcast_ref::<Date32Array>()
                .ok_or_else(|| type_mismatch_err(col_def, "Date32", arr.data_type()))?;
            Scalar::Date(a.value(i))
        }
        ColType::Uuid => {
            let a = arr
                .as_any()
                .downcast_ref::<FixedSizeBinaryArray>()
                .filter(|a| a.value_length() == 16)
                .ok_or_else(|| {
                    type_mismatch_err(col_def, "FixedSizeBinary(16)", arr.data_type())
                })?;
            let bytes: [u8; 16] = a
                .value(i)
                .try_into()
                .map_err(|_| StorageError::engine(DecodeError("invalid 16-byte UUID".into())))?;
            Scalar::Uuid(u128::from_be_bytes(bytes))
        }
        ColType::Vector(dim) => {
            let a = arr
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .filter(|a| a.value_length() == i32::from(dim))
                .ok_or_else(|| {
                    type_mismatch_err(
                        col_def,
                        &format!("FixedSizeList<Float32>({dim})"),
                        arr.data_type(),
                    )
                })?;
            let values = a
                .values()
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(|| {
                    type_mismatch_err(
                        col_def,
                        &format!("FixedSizeList<Float32>({dim})"),
                        arr.data_type(),
                    )
                })?;
            let dim_usize = usize::from(dim);
            let start = i * dim_usize;
            let mut coords = Vec::with_capacity(dim_usize);
            for j in start..start + dim_usize {
                if values.is_null(j) {
                    return Err(StorageError::engine(DecodeError(
                        "NULL coordinate inside Parquet FixedSizeList vector".into(),
                    )));
                }
                let f = values.value(j);
                if !f.is_finite() {
                    return Err(StorageError::value(ParquetRefusal::NonFiniteFloat));
                }
                coords.push(if f == 0.0 { 0.0 } else { f });
            }
            Scalar::Vector(linqr::VectorData::from_slice(&coords))
        }
        ColType::Array(_) => {
            let child_arr: ArrayRef = if let Some(a) = arr.as_any().downcast_ref::<ListArray>() {
                a.value(i)
            } else if let Some(a) = arr.as_any().downcast_ref::<LargeListArray>() {
                a.value(i)
            } else {
                return Err(type_mismatch_err(
                    col_def,
                    "List/LargeList",
                    arr.data_type(),
                ));
            };
            let elem_col = col_def.array_element().expect("array column");
            let mut items = Vec::with_capacity(child_arr.len());
            for j in 0..child_arr.len() {
                let cell = decode_cell(&elem_col, enum_variants, child_arr.as_ref(), j)?;
                items.push(cell.into_owned());
            }
            Scalar::Array(items)
        }
        #[allow(unreachable_patterns)]
        other => {
            return Err(StorageError::unsupported(ParquetRefusal::UnsupportedType(
                format!("{other:?}"),
            )));
        }
    }))
}

fn encode_list_column<T: Queryable>(
    rows: &[T],
    fid: FieldId,
    col: &ColumnDef,
    elem_ty: linqr::entity::ArrayElemType,
) -> Result<ArrayRef, StorageError> {
    use linqr::entity::ArrayElemType as E;
    let num_rows = rows.len();
    let item_field = Arc::new(ArrowField::new(
        "item",
        arrow_type_for(elem_ty.col_type())?,
        false,
    ));
    macro_rules! build_list {
        ($builder:expr, |$vals:ident, $item:ident| $push:expr) => {{
            let mut b = ListBuilder::with_capacity($builder, num_rows).with_field(item_field);
            for row in rows {
                match row.field_scalar(fid) {
                    Scalar::Null => b.append(false),
                    Scalar::Array(items) => {
                        for $item in items {
                            let $vals = b.values();
                            $push;
                        }
                        b.append(true);
                    }
                    other => return Err(unexpected_scalar(col, &other)),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match elem_ty {
        E::Bool => build_list!(BooleanBuilder::new(), |vals, item| match item {
            Scalar::Bool(v) => vals.append_value(v),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::I64 => build_list!(Int64Builder::new(), |vals, item| match item {
            Scalar::I64(v) => vals.append_value(v),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::U64 => build_list!(UInt64Builder::new(), |vals, item| match item {
            Scalar::U64(v) => vals.append_value(v),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::F64 => build_list!(Float64Builder::new(), |vals, item| match item {
            Scalar::F64(r) => {
                if !r.0.is_finite() {
                    return Err(StorageError::value(ParquetRefusal::NonFiniteFloat));
                }
                vals.append_value(if r.0 == 0.0 { 0.0 } else { r.0 });
            }
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::Decimal => build_list!(FixedSizeBinaryBuilder::new(24), |vals, item| match item {
            Scalar::Decimal(d) => vals.append_value(d.to_ordered_bytes()).map_err(|e| {
                StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
            })?,
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::Text => build_list!(StringBuilder::new(), |vals, item| match item {
            Scalar::Str(s) => vals.append_value(&s),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::Sym => build_list!(StringBuilder::new(), |vals, item| match item {
            Scalar::Sym(s) => vals.append_value(s.name()),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::Timestamp => build_list!(
            TimestampMicrosecondBuilder::new().with_timezone("UTC"),
            |vals, item| match item {
                Scalar::Timestamp(us) => vals.append_value(us),
                other => return Err(unexpected_scalar(col, &other)),
            }
        ),
        E::Duration => build_list!(DurationMicrosecondBuilder::new(), |vals, item| match item {
            Scalar::Duration(us) => vals.append_value(us),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::Date => build_list!(Date32Builder::new(), |vals, item| match item {
            Scalar::Date(d) => vals.append_value(d),
            other => return Err(unexpected_scalar(col, &other)),
        }),
        E::Uuid => build_list!(FixedSizeBinaryBuilder::new(16), |vals, item| match item {
            Scalar::Uuid(u) => vals.append_value(u.to_be_bytes()).map_err(|e| {
                StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
            })?,
            other => return Err(unexpected_scalar(col, &other)),
        }),
        other => Err(StorageError::unsupported(ParquetRefusal::UnsupportedType(
            format!("unsupported Arrow array element type {other:?}"),
        ))),
    }
}

fn type_mismatch_err(col_def: &ColumnDef, expected: &str, actual: &DataType) -> StorageError {
    StorageError::engine(DecodeError(format!(
        "Parquet column `{}` has Arrow type {actual:?}, expected {expected}",
        col_def.path.join(".")
    )))
}

#[test]
fn arrow_lends_slices_until_output_and_checks_nullability() {
    use std::borrow::Cow;
    let text = &String::schema().columns[0];
    let data = &Vec::<u8>::schema().columns[0];
    let strings = StringArray::from(vec![Some("hello"), None]);
    let bytes = LargeBinaryArray::from(vec![b"abc".as_slice()]);
    assert!(decode_cell(text, &[], &strings, 1).is_err());
    let FieldValue::Text(Cow::Borrowed(s)) = decode_cell(text, &[], &strings, 0).unwrap() else {
        panic!()
    };
    assert!(std::ptr::eq(s, strings.value(0)));
    let FieldValue::Bytes(Cow::Borrowed(b)) = decode_cell(data, &[], &bytes, 0).unwrap() else {
        panic!()
    };
    assert!(std::ptr::eq(b, bytes.value(0)));
    let owned = decode_cell(text, &[], &strings, 0).unwrap().into_owned();
    drop(strings);
    assert_eq!(owned, Scalar::Str("hello".into()));
}

#[test]
fn arrow_mapping_rejects_invalid_vector_dimensions() {
    let result: Result<DataType, StorageError> = arrow_type_for(ColType::Vector(0));
    assert!(matches!(result, Err(StorageError::Unsupported(_))));
}
