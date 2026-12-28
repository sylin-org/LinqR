//! Stable logical descriptors for managed datasets.
use crate::StorageError;
use linqr::entity::{ColType, ColumnDef, ScalarDomain, Schema};
use std::fmt::Write;

/// Encode the ordered schema and adapter mapping as a versioned, lossless fingerprint.
/// The adapter supplies a versioned codec ID, including its key semantics. Entity
/// and dataset names are deliberately independent of the logical row layout.
/// Length-prefixed UTF-8 segments keep arbitrary field names unambiguous.
pub fn schema_fingerprint(
    schema: &Schema,
    codec: &str,
    mapped_name: impl Fn(&ColumnDef) -> String,
) -> Result<String, StorageError> {
    let mut out = String::from("linqr/1/");
    text(&mut out, codec);
    write!(out, "k{}/", schema.key.len()).unwrap();
    for key in schema.key {
        write!(out, "{}/", key.0).unwrap();
    }
    write!(out, "c{}/", schema.columns.len()).unwrap();
    for col in &schema.columns {
        names(&mut out, &col.path);
        text(&mut out, &mapped_name(col));
        kind(&mut out, col.ty)?;
        domain(&mut out, col.domain)?;
        if let Some(element) = col.array_element() {
            domain(&mut out, element.domain)?;
        }
        names(&mut out, col.variants.unwrap_or_default());
        write!(
            out,
            "n{}v{}p",
            u8::from(col.nullable),
            u8::from(col.validates)
        )
        .unwrap();
        if let Some(depth) = col.required_in() {
            write!(out, "{depth}").unwrap();
        }
        out.push('/');
    }
    Ok(out)
}

fn text(out: &mut String, value: &str) {
    write!(out, "{}:{value}", value.len()).unwrap();
}
fn names(out: &mut String, values: &[&str]) {
    write!(out, "{}/", values.len()).unwrap();
    for name in values {
        text(out, name);
    }
}

fn kind(out: &mut String, ty: ColType) -> Result<(), StorageError> {
    use ColType::*;
    match ty {
        Array(elem) => {
            out.push_str("array/");
            kind(out, elem.col_type())?;
        }
        Vector(dim) => write!(out, "vector-f32/{dim}/").unwrap(),
        other => out.push_str(match other {
            U64 => "u64/",
            I64 => "i64/",
            Bool => "bool/",
            Text => "utf8/",
            Sym => "enum/",
            Bytes => "bytes/",
            F64 => "f64/",
            Timestamp => "utc-us/",
            Duration => "span-us/",
            Date => "epoch-days/",
            Uuid => "uuid/",
            Decimal => "decimal96-28/",
            _ => return Err(StorageError::unsupported("unknown logical column kind")),
        }),
    }
    Ok(())
}
fn domain(out: &mut String, d: ScalarDomain) -> Result<(), StorageError> {
    use ScalarDomain::*;
    match d {
        Signed { min, max } => write!(out, "signed/{min}/{max}/").unwrap(),
        Unsigned { min, max } => write!(out, "unsigned/{min}/{max}/").unwrap(),
        Date { min, max } => write!(out, "date/{min}/{max}/").unwrap(),
        Timestamp { min, max } => write!(out, "timestamp/{min}/{max}/").unwrap(),
        Duration { min, max } => write!(out, "duration/{min}/{max}/").unwrap(),
        Enum(variants) => {
            out.push_str("enum/");
            names(out, variants);
        }
        Vector(dim) => write!(out, "vector/{dim}/").unwrap(),
        Array(elem) => {
            out.push_str("array/");
            kind(out, elem.col_type())?;
        }
        other => out.push_str(match other {
            F32 => "f32/",
            F64 => "f64/",
            Decimal => "decimal/",
            Char => "char/",
            Text => "text/",
            Bytes => "bytes/",
            Bool => "bool/",
            Uuid => "uuid/",
            _ => {
                return Err(StorageError::unsupported(
                    "logical column domain needs an explicit stable description",
                ));
            }
        }),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::Queryable;

    #[derive(Queryable)]
    struct Reading {
        value: bool,
    }

    #[test]
    fn descriptor_format_is_stable_and_mapping_and_codec_are_significant() {
        let fingerprint = |codec, name: &str| {
            schema_fingerprint(Reading::schema(), codec, |_| name.to_owned()).unwrap()
        };
        let v1 = fingerprint("v1", "flag");
        assert_eq!(v1, "linqr/1/2:v1k0/c1/1/5:value4:flagbool/bool/0/n0v0p/");
        assert_ne!(v1, fingerprint("v2", "flag"));
        assert_ne!(v1, fingerprint("v1", "flag/"));
    }

    #[test]
    fn optional_object_presence_and_scalar_units_are_part_of_the_descriptor() {
        #[derive(Queryable)]
        struct Optional {
            value: Option<bool>,
        }
        #[derive(Queryable)]
        struct Nested {
            child: Option<Reading>,
        }
        #[derive(Queryable)]
        struct Flat {
            child: Optional,
        }
        #[derive(Queryable)]
        struct Instant {
            value: linqr::Timestamp,
        }
        #[derive(Queryable)]
        struct Span {
            value: linqr::Duration,
        }
        let fingerprint =
            |schema: &Schema| schema_fingerprint(schema, "v1", |c| c.path.join("_")).unwrap();
        assert_ne!(fingerprint(Nested::schema()), fingerprint(Flat::schema()));
        assert_ne!(fingerprint(Instant::schema()), fingerprint(Span::schema()));
    }
}
