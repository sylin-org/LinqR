use super::*;

/// Element column type carried inside a [`ColType::Array`] column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArrayElemType {
    /// Unsigned 64-bit integer element.
    U64,
    /// Signed 64-bit integer element (also shared by narrower signed integers).
    I64,
    /// Boolean element.
    Bool,
    /// UTF-8 text element (also shared by `char`).
    Text,
    /// Unit enum element.
    Sym,
    /// 64-bit float element (also shared by `f32`).
    F64,
    /// UTC microsecond timestamp element.
    Timestamp,
    /// Signed microsecond duration element.
    Duration,
    /// Calendar date element.
    Date,
    /// 128-bit UUID element.
    Uuid,
    /// Exact base-10 fixed-point decimal element.
    Decimal,
}

impl ArrayElemType {
    /// Returns the corresponding scalar [`ColType`] for elements of this kind.
    pub const fn col_type(self) -> ColType {
        match self {
            Self::U64 => ColType::U64,
            Self::I64 => ColType::I64,
            Self::Bool => ColType::Bool,
            Self::Text => ColType::Text,
            Self::Sym => ColType::Sym,
            Self::F64 => ColType::F64,
            Self::Timestamp => ColType::Timestamp,
            Self::Duration => ColType::Duration,
            Self::Date => ColType::Date,
            Self::Uuid => ColType::Uuid,
            Self::Decimal => ColType::Decimal,
        }
    }
}

/// The kind of value a column holds. Several Rust types share one where they compare alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColType {
    /// Unsigned 64-bit integer.
    U64,
    /// Signed 64-bit integer (also shared by narrower integer types).
    I64,
    /// Boolean flag.
    Bool,
    /// UTF-8 text string (also shared by `char`).
    Text,
    /// A unit enum.
    Sym,
    /// A byte string.
    Bytes,
    /// A 64-bit float.
    F64,
    /// An instant: microseconds since the Unix epoch, UTC.
    Timestamp,
    /// A signed span of time: microseconds.
    Duration,
    /// A calendar day: days since 1970-01-01.
    Date,
    /// A UUID: 16 bytes.
    Uuid,
    /// Exact base-10 fixed-point decimal (96-bit signed mantissa, scale 0..=28).
    Decimal,
    /// Fixed-dimension `f32` embedding vector (`1..=65535`).
    Vector(u16),
    /// Homogeneous array (`Vec<T>`) of non-null scalar elements.
    Array(ArrayElemType),
}

/// A note attached to an entity or to one of its fields, for the adapter named in `owner`. The
/// core carries notes and never reads them: what a key means is defined by its owner, which also
/// supplies the attribute that writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    /// Adapter or subsystem name that defines the meaning of this note.
    pub owner: &'static str,
    /// Note key within `owner`'s namespace.
    pub key: &'static str,
    /// Note value associated with `key`.
    pub value: &'static str,
}

fn find_note(notes: &[Note], owner: &str, key: &str) -> Option<&'static str> {
    notes
        .iter()
        .find(|n| n.owner == owner && n.key == key)
        .map(|n| n.value)
}

/// Exact non-null value domain of a leaf column's Rust type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ScalarDomain {
    /// Boolean value (`true` or `false`).
    Bool,
    /// Signed integer bounded inclusively by `min..=max`.
    Signed {
        /// Minimum representable signed value.
        min: i64,
        /// Maximum representable signed value.
        max: i64,
    },
    /// Unsigned integer bounded inclusively by `min..=max`.
    Unsigned {
        /// Minimum representable unsigned value.
        min: u64,
        /// Maximum representable unsigned value.
        max: u64,
    },
    /// Finite 32-bit IEEE 754 float representable without precision loss.
    F32,
    /// Finite 64-bit IEEE 754 float.
    F64,
    /// Exact base-10 fixed-point [`Decimal`](crate::Decimal).
    Decimal,
    /// Single Unicode scalar value (`char`).
    Char,
    /// Arbitrary UTF-8 string.
    Text,
    /// Arbitrary byte string.
    Bytes,
    /// Calendar date bounded inclusively by day offsets `min..=max` from 1970-01-01.
    Date {
        /// Minimum representable day offset.
        min: i32,
        /// Maximum representable day offset.
        max: i32,
    },
    /// UTC timestamp bounded inclusively by microsecond offsets `min..=max` from the Unix epoch.
    Timestamp {
        /// Minimum representable microsecond offset.
        min: i64,
        /// Maximum representable microsecond offset.
        max: i64,
    },
    /// Signed duration bounded inclusively by `min..=max` microseconds.
    Duration {
        /// Minimum representable microsecond duration.
        min: i64,
        /// Maximum representable microsecond duration.
        max: i64,
    },
    /// 128-bit UUID.
    Uuid,
    /// Unit enum whose declared variant names match the slice.
    Enum(&'static [&'static str]),
    /// Fixed-dimension `f32` vector with finite coordinates (`1..=65535`).
    Vector(u16),
    /// Homogeneous array of non-null scalar elements.
    Array(ArrayElemType),
    /// A custom [`ColumnType`] whose Rust domain is validated by `try_from_scalar` / `try_to_scalar`.
    Custom,
}

impl ScalarDomain {
    /// Returns `true` when `s` is a valid non-null scalar in this domain.
    pub fn contains(&self, s: &Scalar) -> bool {
        match (*self, s) {
            (Self::Bool, Scalar::Bool(_)) => true,
            (Self::Signed { min, max }, Scalar::I64(v)) => *v >= min && *v <= max,
            (Self::Unsigned { min, max }, Scalar::U64(v)) => *v >= min && *v <= max,
            (Self::F32, Scalar::F64(v)) => {
                v.0.is_finite() && (v.0 as f32).is_finite() && f64::from(v.0 as f32) == v.0
            }
            (Self::F64, Scalar::F64(v)) => v.0.is_finite(),
            (Self::Decimal, Scalar::Decimal(_)) => true,
            (Self::Char, Scalar::Str(v)) => {
                let mut chars = v.chars();
                chars.next().is_some() && chars.next().is_none()
            }
            (Self::Text, Scalar::Str(_)) => true,
            (Self::Bytes, Scalar::Bytes(_)) => true,
            (Self::Date { min, max }, Scalar::Date(d)) => *d >= min && *d <= max,
            (Self::Timestamp { min, max }, Scalar::Timestamp(us)) => *us >= min && *us <= max,
            (Self::Duration { min, max }, Scalar::Duration(us)) => *us >= min && *us <= max,
            (Self::Uuid, Scalar::Uuid(_)) => true,
            (Self::Enum(variants), Scalar::Sym(sym)) => {
                (std::ptr::eq(sym.variants, variants) || sym.variants == variants)
                    && (sym.ord as usize) < variants.len()
            }
            (Self::Vector(dim), Scalar::Vector(v)) => {
                v.len() == usize::from(dim) && v.iter().all(|c| c.is_finite())
            }
            (Self::Array(elem), Scalar::Array(items)) => {
                items.iter().all(|item| match (elem, item) {
                    (ArrayElemType::U64, Scalar::U64(_))
                    | (ArrayElemType::I64, Scalar::I64(_))
                    | (ArrayElemType::Bool, Scalar::Bool(_))
                    | (ArrayElemType::Text, Scalar::Str(_))
                    | (ArrayElemType::Sym, Scalar::Sym(_))
                    | (ArrayElemType::Timestamp, Scalar::Timestamp(_))
                    | (ArrayElemType::Duration, Scalar::Duration(_))
                    | (ArrayElemType::Date, Scalar::Date(_))
                    | (ArrayElemType::Uuid, Scalar::Uuid(_))
                    | (ArrayElemType::Decimal, Scalar::Decimal(_)) => true,
                    (ArrayElemType::F64, Scalar::F64(r)) => r.is_finite(),
                    _ => false,
                })
            }
            (Self::Custom, other) => {
                !matches!(other, Scalar::Null | Scalar::Invalid(_) | Scalar::List(_))
            }
            _ => false,
        }
    }
}

/// Schema metadata for a single flattened leaf column of an entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    /// Path from the root entity (`["meta", "priority"]`).
    pub path: Vec<&'static str>,
    /// Logical column type.
    pub ty: ColType,
    /// Exact non-null value domain for the leaf's Rust type.
    pub domain: ScalarDomain,
    pub(crate) element_domain: Option<ScalarDomain>,
    /// Whether this column may hold null values.
    pub nullable: bool,
    /// Path depth of the nearest optional object in which this leaf is required.
    /// An independently optional scalar has no such requirement.
    pub(crate) required_in: Option<usize>,
    /// Reading a value from its Rust representation can fail validation.
    pub validates: bool,
    /// For an enum column: its variants in declaration order.
    pub variants: Option<&'static [&'static str]>,
    /// Notes for adapters. See [`Note`].
    pub notes: &'static [Note],
}

impl ColumnDef {
    /// Depth of the nearest optional parent whose presence requires this field.
    pub fn required_in(&self) -> Option<usize> {
        self.required_in
    }

    /// Flatten an optional object without discarding which of its children
    /// must exist together. Inner optional objects keep their own boundary.
    #[doc(hidden)]
    pub fn optional_object(columns: &mut [Self], depth: usize) {
        for col in columns {
            if !col.nullable {
                col.required_in = Some(depth);
                col.nullable = true;
            }
        }
    }

    /// Looks up an adapter [`Note`] attached to this column by `owner` and `key`.
    pub fn note(&self, owner: &str, key: &str) -> Option<&'static str> {
        find_note(self.notes, owner, key)
    }
    /// The column's static type, as expression nodes carry it.
    pub fn value_type(&self) -> crate::ir::ValueType {
        crate::ir::ValueType::of(self.ty.kind(self.variants), self.nullable)
    }
    /// Returns a synthetic non-nullable [`ColumnDef`] describing the element of an array column,
    /// or `None` if this column is not [`ColType::Array`].
    pub fn array_element(&self) -> Option<Self> {
        let ColType::Array(elem_ty) = self.ty else {
            return None;
        };
        let domain = match elem_ty {
            ArrayElemType::Bool => ScalarDomain::Bool,
            ArrayElemType::I64 => ScalarDomain::Signed {
                min: i64::MIN,
                max: i64::MAX,
            },
            ArrayElemType::U64 => ScalarDomain::Unsigned {
                min: 0,
                max: u64::MAX,
            },
            ArrayElemType::F64 => ScalarDomain::F64,
            ArrayElemType::Text => ScalarDomain::Text,
            ArrayElemType::Sym => ScalarDomain::Enum(self.variants.unwrap_or(&[])),
            ArrayElemType::Date => ScalarDomain::Date {
                min: i32::MIN,
                max: i32::MAX,
            },
            ArrayElemType::Timestamp => ScalarDomain::Timestamp {
                min: i64::MIN,
                max: i64::MAX,
            },
            ArrayElemType::Duration => ScalarDomain::Duration {
                min: i64::MIN,
                max: i64::MAX,
            },
            ArrayElemType::Uuid => ScalarDomain::Uuid,
            ArrayElemType::Decimal => ScalarDomain::Decimal,
        };
        Some(Self {
            path: self.path.clone(),
            ty: elem_ty.col_type(),
            domain: self.element_domain.unwrap_or(domain),
            element_domain: None,
            nullable: false,
            required_in: None,
            validates: self.validates,
            variants: self.variants,
            notes: self.notes,
        })
    }
}

impl ColType {
    pub(crate) fn kind(self, variants: Option<&'static [&'static str]>) -> crate::ir::ValueKind {
        use crate::ir::{EnumMeta, ValueKind};
        match self {
            ColType::U64 => ValueKind::U64,
            ColType::I64 => ValueKind::I64,
            ColType::Bool => ValueKind::Bool,
            ColType::Text => ValueKind::Str,
            ColType::Sym => ValueKind::Enum(EnumMeta {
                variants: variants.unwrap_or(&[]),
            }),
            ColType::Bytes => ValueKind::Bytes,
            ColType::F64 => ValueKind::F64,
            ColType::Timestamp => ValueKind::Timestamp,
            ColType::Duration => ValueKind::Duration,
            ColType::Date => ValueKind::Date,
            ColType::Uuid => ValueKind::Uuid,
            ColType::Decimal => ValueKind::Decimal,
            ColType::Vector(dim) => ValueKind::Vector(dim),
            ColType::Array(elem) => {
                ValueKind::Array(crate::ir::ArrayElemKind::from_col(elem, variants))
            }
        }
    }
}

/// Value-free description of an entity: its type name, leaf columns in `FieldId` order, and the
/// unique key.
#[derive(Debug)]
pub struct Schema {
    /// The Rust type's name (`SupportTicket`). An adapter derives a storage name from it.
    pub entity: &'static str,
    /// Flattened leaf column definitions in [`FieldId`] order.
    pub columns: Vec<ColumnDef>,
    /// Primary key column indices, or empty if no key is declared.
    pub key: &'static [FieldId],
    /// Notes for adapters. See [`Note`].
    pub notes: &'static [Note],
}

impl Schema {
    /// Looks up an entity-level adapter [`Note`] by `owner` and `key`.
    pub fn note(&self, owner: &str, key: &str) -> Option<&'static str> {
        find_note(self.notes, owner, key)
    }
    /// Returns the [`ColumnDef`] for leaf column `f`.
    pub fn col(&self, f: FieldId) -> &ColumnDef {
        &self.columns[f.0 as usize]
    }
}
// One schema value exists per entity type (a `OnceLock` static), so identity is the address.
impl PartialEq for Schema {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for Schema {}
impl PartialOrd for Schema {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Schema {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.entity, self as *const Schema as usize)
            .cmp(&(other.entity, other as *const Schema as usize))
    }
}
impl std::hash::Hash for Schema {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self as *const Schema as usize).hash(state)
    }
}

/// A unit-enum value: its position in declaration order plus the variant table.
/// Ordering is by `ord`, so it matches the Rust enum's derived `Ord`, not the stored text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SymVal {
    /// Zero-based declaration index of the enum variant.
    pub ord: u16,
    /// Variant names in declaration order.
    pub variants: &'static [&'static str],
}
impl SymVal {
    /// Returns the declared name of this enum variant.
    pub fn name(&self) -> &'static str {
        self.variants[self.ord as usize]
    }
}

/// A Rust value could not be represented in its [`Scalar`] domain without losing precision or meaning.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EncodeError(pub String);

impl EncodeError {
    /// Creates an [`EncodeError`] with the given diagnostic message.
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EncodeError {}

/// A [`Scalar`] did not match the Rust type or domain of the column or row being constructed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError(pub String);

impl DecodeError {
    /// Creates a [`DecodeError`] with the given diagnostic message.
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DecodeError {}
