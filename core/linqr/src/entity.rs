//! The entity contract: everything a query needs to know about a row type.
//!
//! The arena, the tracer and the evaluator are generic over these traits.
//! `#[derive(Queryable)]` (on structs and on unit enums) and `#[derive(Projection)]` (in
//! `linqr-macros`) are the intended way to implement them; the workspace contains no
//! hand-written implementation.
//!
//! A `FieldId` is the index of a leaf column. A nested `1:1` value struct contributes its leaves
//! inline, each with a path (`["meta", "priority"]`).
//!
//! Nothing here says where or how an entity is stored. A schema names the type and the paths of
//! its fields; table and collection names, column names and stored types belong to an adapter.
//! An adapter that wants something written beside the type attaches a [`Note`].

use crate::collections::prepared::NativeRead;
use crate::ir::{ExprNode, FieldId, PlanArena, Scalar};

/// The kind of value a column holds. Several Rust types share one where they compare alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColType {
    U64,
    I64,
    Bool,
    Text,
    /// A unit enum.
    Sym,
    /// A byte string.
    Bytes,
    /// A 64-bit float.
    F64,
    /// An instant: microseconds since the Unix epoch, UTC.
    Timestamp,
    /// A calendar day: days since 1970-01-01.
    Date,
    /// A UUID: 16 bytes.
    Uuid,
    /// Exact base-10 fixed-point decimal (96-bit signed mantissa, scale 0..=28).
    Decimal,
    /// Fixed-dimension `f32` embedding vector (`1..=65535`).
    Vector(u16),
}

/// A note attached to an entity or to one of its fields, for the adapter named in `owner`. The
/// core carries notes and never reads them: what a key means is defined by its owner, which also
/// supplies the attribute that writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    pub owner: &'static str,
    pub key: &'static str,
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
    Bool,
    Signed {
        min: i64,
        max: i64,
    },
    Unsigned {
        min: u64,
        max: u64,
    },
    F32,
    F64,
    Decimal,
    Char,
    Text,
    Bytes,
    Date {
        min: i32,
        max: i32,
    },
    Timestamp {
        min: i64,
        max: i64,
    },
    Uuid,
    Enum(&'static [&'static str]),
    /// Fixed-dimension `f32` vector with finite coordinates (`1..=65535`).
    Vector(u16),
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
            (Self::Uuid, Scalar::Uuid(_)) => true,
            (Self::Enum(variants), Scalar::Sym(sym)) => {
                (std::ptr::eq(sym.variants, variants) || sym.variants == variants)
                    && (sym.ord as usize) < variants.len()
            }
            (Self::Vector(dim), Scalar::Vector(v)) => {
                v.len() == usize::from(dim) && v.iter().all(|c| c.is_finite())
            }
            (Self::Custom, other) => {
                !matches!(other, Scalar::Null | Scalar::Invalid(_) | Scalar::List(_))
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    /// Path from the root entity (`["meta", "priority"]`).
    pub path: Vec<&'static str>,
    pub ty: ColType,
    pub domain: ScalarDomain,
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

    pub fn note(&self, owner: &str, key: &str) -> Option<&'static str> {
        find_note(self.notes, owner, key)
    }
    /// The column's static type, as expression nodes carry it.
    pub fn value_type(&self) -> crate::ir::ValueType {
        crate::ir::ValueType::of(self.ty.kind(self.variants), self.nullable)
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
            ColType::Date => ValueKind::Date,
            ColType::Uuid => ValueKind::Uuid,
            ColType::Decimal => ValueKind::Decimal,
            ColType::Vector(dim) => ValueKind::Vector(dim),
        }
    }
}

/// Value-free description of an entity: its type name, leaf columns in `FieldId` order, and the
/// unique key.
#[derive(Debug)]
pub struct Schema {
    /// The Rust type's name (`SupportTicket`). An adapter derives a storage name from it.
    pub entity: &'static str,
    pub columns: Vec<ColumnDef>,
    pub key: &'static [FieldId],
    /// Notes for adapters. See [`Note`].
    pub notes: &'static [Note],
}

impl Schema {
    pub fn note(&self, owner: &str, key: &str) -> Option<&'static str> {
        find_note(self.notes, owner, key)
    }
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
    pub ord: u16,
    pub variants: &'static [&'static str],
}
impl SymVal {
    pub fn name(&self) -> &'static str {
        self.variants[self.ord as usize]
    }
}

/// A Rust value could not be represented in its [`Scalar`] domain without losing precision or meaning.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EncodeError(pub String);

impl EncodeError {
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

/// A Rust type that can be a column.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a LinqR column type",
    note = "use a supported primitive, `Option<T>`, `Decimal`, `Date`, `Timestamp`, `Uuid`, `Vector<N>`, `#[derive(Queryable)]` enum/struct, enable an external type feature (`uuid`, `chrono`, `time`, `jiff`, `rust_decimal`), or annotate non-column fields with `#[linqr(skip)]`"
)]
pub trait ColumnType: Sized + 'static {
    /// Optional direct reader with the same value and kind as `to_scalar`.
    #[doc(hidden)]
    const SCAN_READ: Option<NativeRead<Self>> = None;
    /// True unless every Rust value encodes as a valid scalar. Custom columns
    /// are conservative by default, including when their storage kind is numeric.
    const VALIDATES: bool = true;
    const COL: ColType;
    const DOMAIN: ScalarDomain = ScalarDomain::Custom;
    const NULLABLE: bool = false;
    const VARIANTS: Option<&'static [&'static str]> = None;
    fn to_scalar(&self) -> Scalar;
    /// Fallible conversion into a [`Scalar`], returning [`EncodeError`] when `self` cannot be
    /// represented in the column's domain (such as a sub-microsecond timestamp).
    fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
        match self.to_scalar() {
            Scalar::Invalid(e) => Err(e),
            ok => Ok(ok),
        }
    }
    /// Fallible conversion from a [`Scalar`], returning [`DecodeError`] when the scalar's kind or
    /// value lies outside `Self`'s domain.
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError>;
    /// An equal value. Entities are not required to be `Clone`; this is what copies a column.
    fn dup(&self) -> Self;

    /// Direct native block-predicate scan for primitive `bool` and integer columns.
    #[doc(hidden)]
    #[inline]
    fn scan_match<T, R: crate::collections::prepared::MatchRows<T>>(
        _rows: R,
        _cmp: crate::collections::prepared::Comparison,
        _read: impl Fn(&T) -> &Self,
    ) -> Option<R::Output> {
        None
    }

    /// Direct native block sum for primitive signed integer columns (`i8..=i64`, `u8..=u32`).
    #[doc(hidden)]
    #[inline]
    fn sum_signed_block<T>(
        _rows: crate::collections::prepared::Rows<'_, T>,
        _mask: u64,
        _read: impl Fn(&T) -> &Self,
    ) -> Option<i128> {
        None
    }

    /// Direct native block sum for primitive `u64` columns.
    #[doc(hidden)]
    #[inline]
    fn sum_unsigned_block<T>(
        _rows: crate::collections::prepared::Rows<'_, T>,
        _mask: u64,
        _read: impl Fn(&T) -> &Self,
    ) -> Option<u128> {
        None
    }
}

/// Only these Rust types use the built-in integer proxy comparisons. A custom column can
/// store an integer while giving its comparison operators different units or semantics.
pub(crate) fn is_primitive_integer<C: ColumnType>() -> bool {
    use std::any::TypeId;
    let ty = TypeId::of::<C>();
    ty == TypeId::of::<i64>()
        || ty == TypeId::of::<u64>()
        || ty == TypeId::of::<i32>()
        || ty == TypeId::of::<u32>()
        || ty == TypeId::of::<i16>()
        || ty == TypeId::of::<u16>()
        || ty == TypeId::of::<i8>()
        || ty == TypeId::of::<u8>()
}

impl ColumnType for u64 {
    const SCAN_READ: Option<NativeRead<Self>> = Some(NativeRead::Unsigned(|v| *v));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::U64;
    const DOMAIN: ScalarDomain = ScalarDomain::Unsigned {
        min: 0,
        max: u64::MAX,
    };
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::U64(*self)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::U64(v) => Ok(v),
            other => Err(DecodeError(format!(
                "expected u64 scalar, got {:?}",
                other.kind()
            ))),
        }
    }
    #[inline]
    fn scan_match<T, R: crate::collections::prepared::MatchRows<T>>(
        rows: R,
        cmp: crate::collections::prepared::Comparison,
        read: impl Fn(&T) -> &Self,
    ) -> Option<R::Output> {
        match cmp {
            crate::collections::prepared::Comparison::Unsigned(op, n) => {
                Some(rows.compare(op, n, |r| *read(r)))
            }
            _ => None,
        }
    }
    #[inline]
    fn sum_unsigned_block<T>(
        rows: crate::collections::prepared::Rows<'_, T>,
        mask: u64,
        read: impl Fn(&T) -> &Self,
    ) -> Option<u128> {
        Some(rows.integer_sum(mask, |row, keep| {
            u128::from(*read(row) & u64::from(keep).wrapping_neg())
        }))
    }
}
impl ColumnType for usize {
    const SCAN_READ: Option<NativeRead<Self>> = Some(NativeRead::Unsigned(|v| *v as u64));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::U64;
    const DOMAIN: ScalarDomain = ScalarDomain::Unsigned {
        min: 0,
        max: usize::MAX as u64,
    };
    fn to_scalar(&self) -> Scalar {
        Scalar::U64(*self as u64)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        let wide = u64::try_from_scalar(s)?;
        Self::try_from(wide).map_err(|_| DecodeError(format!("{wide} is out of range for usize")))
    }
    #[inline]
    fn scan_match<T, R: crate::collections::prepared::MatchRows<T>>(
        rows: R,
        cmp: crate::collections::prepared::Comparison,
        read: impl Fn(&T) -> &Self,
    ) -> Option<R::Output> {
        match cmp {
            crate::collections::prepared::Comparison::Unsigned(op, n) => {
                Some(rows.compare(op, n, |r| *read(r) as u64))
            }
            _ => None,
        }
    }
}
impl ColumnType for i64 {
    const SCAN_READ: Option<NativeRead<Self>> = Some(NativeRead::Signed(|v| *v));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::I64;
    const DOMAIN: ScalarDomain = ScalarDomain::Signed {
        min: i64::MIN,
        max: i64::MAX,
    };
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::I64(*self)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::I64(v) => Ok(v),
            other => Err(DecodeError(format!(
                "expected i64 scalar, got {:?}",
                other.kind()
            ))),
        }
    }
    #[inline]
    fn scan_match<T, R: crate::collections::prepared::MatchRows<T>>(
        rows: R,
        cmp: crate::collections::prepared::Comparison,
        read: impl Fn(&T) -> &Self,
    ) -> Option<R::Output> {
        match cmp {
            crate::collections::prepared::Comparison::Signed(op, n) => {
                Some(rows.compare(op, n, |r| *read(r)))
            }
            _ => None,
        }
    }
    #[inline]
    fn sum_signed_block<T>(
        rows: crate::collections::prepared::Rows<'_, T>,
        mask: u64,
        read: impl Fn(&T) -> &Self,
    ) -> Option<i128> {
        Some(rows.integer_sum(mask, |row, keep| {
            i128::from(*read(row) & i64::from(keep).wrapping_neg())
        }))
    }
}
// Narrower integers share the `I64` kind. A stored value outside the Rust type's range
// is not a value of that type; decoding it is refused.
macro_rules! narrow_int_column {
    ($($t:ty),+) => {$(
        impl ColumnType for $t {
            const SCAN_READ: Option<NativeRead<Self>> =
                Some(NativeRead::Signed(|v| i64::from(*v)));
            const VALIDATES: bool = false;
            const COL: ColType = ColType::I64;
            const DOMAIN: ScalarDomain = ScalarDomain::Signed {
                min: <$t>::MIN as i64,
                max: <$t>::MAX as i64,
            };
            #[inline]
            fn to_scalar(&self) -> Scalar { Scalar::I64(*self as i64) }
            fn dup(&self) -> Self { *self }
            fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
                let wide = match s {
                    Scalar::I64(v) => v,
                    other => return Err(DecodeError(format!(concat!("expected ", stringify!($t), " scalar, got {:?}"), other.kind()))),
                };
                <$t>::try_from(wide).map_err(|_| DecodeError(format!(concat!("{} is out of range for ", stringify!($t)), wide)))
            }
            #[inline]
            fn scan_match<T, R: crate::collections::prepared::MatchRows<T>>(
                rows: R,
                cmp: crate::collections::prepared::Comparison,
                read: impl Fn(&T) -> &Self,
            ) -> Option<R::Output> {
                match cmp {
                    crate::collections::prepared::Comparison::Signed(op, n) => {
                        Some(rows.compare(op, n, |r| i64::from(*read(r))))
                    }
                    _ => None,
                }
            }
            #[inline]
            fn sum_signed_block<T>(
                rows: crate::collections::prepared::Rows<'_, T>,
                mask: u64,
                read: impl Fn(&T) -> &Self,
            ) -> Option<i128> {
                Some(rows.integer_sum(mask, |row, keep| {
                    i128::from(i64::from(*read(row)) & i64::from(keep).wrapping_neg())
                }))
            }
        }
    )+};
}
narrow_int_column!(i8, i16, i32, u8, u16, u32);

impl ColumnType for f64 {
    const COL: ColType = ColType::F64;
    const DOMAIN: ScalarDomain = ScalarDomain::F64;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::F64(crate::ir::Real(*self))
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::F64(v) if v.0.is_finite() => Ok(v.0),
            Scalar::F64(_) => Err(DecodeError(
                "a float that is NaN or infinite is not a value".into(),
            )),
            other => Err(DecodeError(format!(
                "expected f64 scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
/// Stored as `f64`: every `f32` widens to one exactly and narrows back to itself.
impl ColumnType for f32 {
    const COL: ColType = ColType::F64;
    const DOMAIN: ScalarDomain = ScalarDomain::F32;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::F64(crate::ir::Real(f64::from(*self)))
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        if !Self::DOMAIN.contains(&s) {
            return Err(DecodeError(format!(
                "{s:?} is not exactly representable as f32"
            )));
        }
        f64::try_from_scalar(s).map(|v| v as f32)
    }
}

/// One Unicode scalar value, stored as a one-character string.
impl ColumnType for char {
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Text;
    const DOMAIN: ScalarDomain = ScalarDomain::Char;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::Str(self.to_string())
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Str(v) => {
                let mut chars = v.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Ok(c),
                    _ => Err(DecodeError(format!(
                        "expected one character, got a string of {} bytes",
                        v.len()
                    ))),
                }
            }
            other => Err(DecodeError(format!(
                "expected char scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
impl ColumnType for Vec<u8> {
    const SCAN_READ: Option<NativeRead<Self>> = Some(NativeRead::Bytes(Vec::as_slice));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Bytes;
    const DOMAIN: ScalarDomain = ScalarDomain::Bytes;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::Bytes(self.clone())
    }
    fn dup(&self) -> Self {
        self.clone()
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Bytes(v) => Ok(v),
            other => Err(DecodeError(format!(
                "expected bytes scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
impl ColumnType for bool {
    const SCAN_READ: Option<NativeRead<Self>> = Some(NativeRead::Flag(|v| *v));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Bool;
    const DOMAIN: ScalarDomain = ScalarDomain::Bool;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::Bool(*self)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Bool(v) => Ok(v),
            other => Err(DecodeError(format!(
                "expected bool scalar, got {:?}",
                other.kind()
            ))),
        }
    }
    #[inline]
    fn scan_match<T, R: crate::collections::prepared::MatchRows<T>>(
        rows: R,
        cmp: crate::collections::prepared::Comparison,
        read: impl Fn(&T) -> &Self,
    ) -> Option<R::Output> {
        match cmp {
            crate::collections::prepared::Comparison::Flag => Some(rows.matching(|r| *read(r))),
            _ => None,
        }
    }
}
impl ColumnType for String {
    const SCAN_READ: Option<NativeRead<Self>> = Some(NativeRead::Text(String::as_str));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Text;
    const DOMAIN: ScalarDomain = ScalarDomain::Text;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        Scalar::Str(self.clone())
    }
    fn dup(&self) -> Self {
        self.clone()
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Str(v) => Ok(v),
            other => Err(DecodeError(format!(
                "expected String scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
impl<T: ColumnType> ColumnType for Option<T> {
    const SCAN_READ: Option<NativeRead<Self>> = match T::SCAN_READ {
        Some(_) => Some(NativeRead::Nullable(|v| {
            v.as_ref().and_then(|v| T::SCAN_READ?.key(v))
        })),
        None => None,
    };
    const VALIDATES: bool = T::VALIDATES;
    const COL: ColType = T::COL;
    const DOMAIN: ScalarDomain = T::DOMAIN;
    const NULLABLE: bool = true;
    const VARIANTS: Option<&'static [&'static str]> = T::VARIANTS;
    #[inline]
    fn to_scalar(&self) -> Scalar {
        self.as_ref().map_or(Scalar::Null, T::to_scalar)
    }
    fn dup(&self) -> Self {
        self.as_ref().map(T::dup)
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Null => Ok(None),
            other => T::try_from_scalar(other).map(Some),
        }
    }
}

/// A unit-only enum usable as a column. Implemented by `#[derive(Queryable)]` on an enum.
/// Nothing else is required of the type: not `Copy`, not `Eq`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a query value",
    label = "expected a proxy field, a column expression, or a `#[derive(Queryable)]` enum",
    note = "sort keys, group keys, and projections take up to eight values; for more, use a `#[derive(Projection)]` struct"
)]
pub trait QueryableEnum: Sized + 'static {
    /// Variant names in declaration order; the stored representation.
    const VARIANTS: &'static [&'static str];
    /// Every variant, in declaration order.
    const ALL: &'static [Self];
    fn index(&self) -> usize;
    fn from_index(i: usize) -> Self;
    fn try_from_index(i: usize) -> Result<Self, DecodeError> {
        if i < Self::VARIANTS.len() {
            Ok(Self::from_index(i))
        } else {
            Err(DecodeError(format!(
                "enum variant index {i} is out of range"
            )))
        }
    }
    fn as_str(&self) -> &'static str {
        Self::VARIANTS[self.index()]
    }
    fn to_sym(&self) -> SymVal {
        SymVal {
            ord: self.index() as u16,
            variants: Self::VARIANTS,
        }
    }
    fn try_from_name(name: &str) -> Result<Self, DecodeError> {
        match Self::VARIANTS.iter().position(|v| *v == name) {
            Some(i) => Self::try_from_index(i),
            None => Err(DecodeError(format!("unknown enum variant: {name}"))),
        }
    }
}

/// What `Field::Fields` is for a field that is not a nested struct.
#[derive(Clone, Copy)]
pub struct NotNested;
/// What `Field::Leaf` is for a nested struct: it has columns, but is not one.
pub struct NotAColumn;

/// A field contributes one column or the inlined leaves of a nested row.
/// The Rust type determines its proxy and how each frontend addresses its leaves.
pub trait Field: Sized + 'static {
    /// Native Boolean reads are decisions even when the field uses a type alias.
    #[doc(hidden)]
    const NATIVE_FLAG: bool = false;
    /// Index of the first guaranteed non-nullable leaf within this field, if one exists.
    #[doc(hidden)]
    const FIRST_NON_NULL_LEAF: Option<usize> = Some(0);
    /// False only for `Option<Nested>` when `Nested` contains exclusively nullable columns.
    #[doc(hidden)]
    const VALID_FIELD: bool = true;
    type Proxy;
    /// `q!` navigation into a nested struct.
    type Fields: Copy;
    /// `q!` column handle, or `NotAColumn` for nested rows.
    type Leaf;
    type NullableProxy;
    type NullableFields: Copy;
    type NullableLeaf;
    const LEAVES: usize;
    #[doc(hidden)]
    fn direct_field(_path: &[&str]) -> Option<FieldId> {
        None
    }
    fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>);
    fn make_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::Proxy;
    fn fields_at(base: u16) -> Self::Fields;
    fn leaf_at(arena: &mut PlanArena, base: u16) -> Self::Leaf;
    fn make_nullable_proxy_at(probe: crate::capture::Probe, field_base: u16)
    -> Self::NullableProxy;
    fn nullable_fields_at(base: u16) -> Self::NullableFields;
    fn nullable_leaf_at(arena: &mut PlanArena, base: u16) -> Self::NullableLeaf;
    /// The value of this field's `i`-th leaf.
    fn scalar_at(&self, i: usize) -> Scalar;
    fn duplicate(&self) -> Self;
    fn try_field_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError>;
    #[doc(hidden)]
    fn scan_leaf<Root: Queryable, const BASE: u16>(
        _offset: usize,
    ) -> Option<crate::collections::prepared::Field<Root>> {
        None
    }
    #[doc(hidden)]
    fn visit_leaf<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
        offset: usize,
        base: u16,
        visitor: V,
        _read: impl Fn(&Root) -> &Self,
    ) -> V::Out {
        visitor.indirect(FieldId(base + offset as u16))
    }
}

impl Field for bool {
    const NATIVE_FLAG: bool = true;
    type Proxy = bool;
    type Fields = NotNested;
    type Leaf = crate::explicit::Ex<bool>;
    type NullableProxy = crate::capture::Val<Option<Self>>;
    type NullableFields = NotNested;
    type NullableLeaf = crate::explicit::Ex<Option<Self>>;
    const LEAVES: usize = 1;
    fn direct_field(path: &[&str]) -> Option<FieldId> {
        path.is_empty().then_some(FieldId(0))
    }
    fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>) {
        out.push(leaf_column::<bool>(prefix, name));
    }
    fn make_proxy_at(probe: crate::capture::Probe, field: u16) -> bool {
        probe.value(FieldId(field))
    }
    fn fields_at(_: u16) -> NotNested {
        NotNested
    }
    fn leaf_at(a: &mut PlanArena, base: u16) -> crate::explicit::Ex<bool> {
        crate::explicit::Ex::new(a.intern(ExprNode::Field(FieldId(base))))
    }
    fn make_nullable_proxy_at(_: crate::capture::Probe, field_base: u16) -> Self::NullableProxy {
        crate::capture::Val::field(FieldId(field_base))
    }
    fn nullable_fields_at(_: u16) -> Self::NullableFields {
        NotNested
    }
    fn nullable_leaf_at(a: &mut PlanArena, base: u16) -> Self::NullableLeaf {
        crate::explicit::Ex::new(a.intern(ExprNode::Field(FieldId(base))))
    }
    fn scalar_at(&self, _: usize) -> Scalar {
        self.to_scalar()
    }
    fn duplicate(&self) -> Self {
        *self
    }
    fn try_field_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        <Self as FromRow>::try_from_row(it)
    }
    fn scan_leaf<Root: Queryable, const BASE: u16>(
        offset: usize,
    ) -> Option<crate::collections::prepared::Field<Root>> {
        (offset == 0)
            .then(|| crate::collections::prepared::scalar_field::<Root, Self, BASE>())
            .flatten()
    }
    #[inline]
    fn visit_leaf<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
        offset: usize,
        base: u16,
        visitor: V,
        read: impl Fn(&Root) -> &Self,
    ) -> V::Out {
        if offset == 0 {
            visitor.column(read)
        } else {
            visitor.indirect(FieldId(base + offset as u16))
        }
    }
}

macro_rules! val_column_field {
    ($($t:ty),+) => { $(val_column_field!(@body [] $t);)+ };
    (@body [$($generics:tt)*] $t:ty) => {
        impl $($generics)* Field for $t {
            type Proxy = crate::capture::Val<$t>;
            type Fields = NotNested;
            type Leaf = crate::explicit::Ex<$t>;
            type NullableProxy = crate::capture::Val<Option<Self>>;
            type NullableFields = NotNested;
            type NullableLeaf = crate::explicit::Ex<Option<Self>>;
            const LEAVES: usize = 1;
            fn direct_field(path: &[&str]) -> Option<FieldId> {
                path.is_empty().then_some(FieldId(0))
            }
            fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>) {
                out.push(leaf_column::<Self>(prefix, name));
            }
            fn make_proxy_at(_: crate::capture::Probe, field_base: u16) -> crate::capture::Val<$t> {
                crate::capture::Val::field(FieldId(field_base))
            }
            fn fields_at(_: u16) -> NotNested {
                NotNested
            }
            fn leaf_at(a: &mut PlanArena, base: u16) -> crate::explicit::Ex<$t> {
                crate::explicit::Ex::new(a.intern(ExprNode::Field(FieldId(base))))
            }
            fn make_nullable_proxy_at(
                _: crate::capture::Probe,
                field_base: u16,
            ) -> Self::NullableProxy {
                crate::capture::Val::field(FieldId(field_base))
            }
            fn nullable_fields_at(_: u16) -> Self::NullableFields {
                NotNested
            }
            fn nullable_leaf_at(a: &mut PlanArena, base: u16) -> Self::NullableLeaf {
                crate::explicit::Ex::new(a.intern(ExprNode::Field(FieldId(base))))
            }
            #[inline]
            fn scalar_at(&self, _: usize) -> Scalar {
                self.to_scalar()
            }
            fn duplicate(&self) -> Self {
                self.dup()
            }
            fn try_field_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
                <Self as FromRow>::try_from_row(it)
            }
            #[inline]
            fn scan_leaf<Root: Queryable, const BASE: u16>(
                offset: usize,
            ) -> Option<crate::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| crate::collections::prepared::scalar_field::<Root, Self, BASE>())
                    .flatten()
            }
            #[inline]
            fn visit_leaf<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl Fn(&Root) -> &Self,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(FieldId(base + offset as u16))
                }
            }
        }
    };
}
val_column_field!(
    u64,
    usize,
    i64,
    i8,
    i16,
    i32,
    u8,
    u16,
    u32,
    f64,
    f32,
    char,
    String,
    Vec<u8>
);
val_column_field!(@body [<E: QueryableEnum + ColumnType>] E);

/// A field type that can be wrapped in `Option<Self>`: both leaf column types and
/// `#[derive(Queryable)]` structs.
pub trait OptionalField: Sized + 'static {
    type OptProxy;
    type OptFields: Copy;
    type OptLeaf;
    const LEAVES: usize;
    /// Guaranteed non-nullable leaf index inside `Self` distinguishing `Some(Self)` from `None`.
    #[doc(hidden)]
    const WITNESS_LEAF: Option<usize> = Some(0);
    fn opt_direct_field(_path: &[&str]) -> Option<FieldId> {
        None
    }
    fn push_opt_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>);
    fn make_opt_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::OptProxy;
    fn opt_fields_at(base: u16) -> Self::OptFields;
    fn opt_leaf_at(arena: &mut PlanArena, base: u16) -> Self::OptLeaf;
    fn opt_scalar_at(val: &Option<Self>, i: usize) -> Scalar;
    fn opt_duplicate(val: &Option<Self>) -> Option<Self>;
    fn opt_try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Option<Self>, DecodeError>;
    #[doc(hidden)]
    fn opt_scan_leaf<Root: Queryable, const BASE: u16>(
        _offset: usize,
    ) -> Option<crate::collections::prepared::Field<Root>> {
        None
    }
    #[doc(hidden)]
    fn opt_visit_leaf<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
        offset: usize,
        base: u16,
        visitor: V,
        _read: impl Fn(&Root) -> &Option<Self>,
    ) -> V::Out {
        visitor.indirect(FieldId(base + offset as u16))
    }
}

macro_rules! leaf_optional_field {
    ($($t:ty),+ $(,)?) => { $(crate::entity::leaf_optional_field!(@body [] $t);)+ };
    (@body [$($generics:tt)*] $t:ty) => {
        impl $($generics)* crate::entity::OptionalField for $t {
            type OptProxy = crate::capture::Val<Option<Self>>;
            type OptFields = crate::entity::NotNested;
            type OptLeaf = crate::explicit::Ex<Option<Self>>;
            const LEAVES: usize = 1;
            fn opt_direct_field(path: &[&str]) -> Option<crate::ir::FieldId> {
                path.is_empty().then_some(crate::ir::FieldId(0))
            }
            fn push_opt_columns(
                prefix: &[&'static str],
                name: &'static str,
                out: &mut Vec<crate::entity::ColumnDef>,
            ) {
                out.push(crate::entity::leaf_column::<Option<Self>>(prefix, name));
            }
            fn make_opt_proxy_at(
                _: crate::capture::Probe,
                field_base: u16,
            ) -> Self::OptProxy {
                crate::capture::Val::field(crate::ir::FieldId(field_base))
            }
            fn opt_fields_at(_: u16) -> Self::OptFields {
                crate::entity::NotNested
            }
            fn opt_leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> Self::OptLeaf {
                crate::explicit::Ex::new(
                    a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))),
                )
            }
            #[inline]
            fn opt_scalar_at(val: &Option<Self>, _: usize) -> crate::ir::Scalar {
                crate::entity::ColumnType::to_scalar(val)
            }
            fn opt_duplicate(val: &Option<Self>) -> Option<Self> {
                crate::entity::ColumnType::dup(val)
            }
            fn opt_try_from_row(
                it: &mut dyn Iterator<Item = crate::ir::Scalar>,
            ) -> Result<Option<Self>, crate::entity::DecodeError> {
                <Option<Self> as crate::entity::FromRow>::try_from_row(it)
            }
            #[inline]
            fn opt_scan_leaf<Root: crate::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> Option<crate::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| crate::collections::prepared::scalar_field::<Root, Option<Self>, BASE>())
                    .flatten()
            }
            #[inline]
            fn opt_visit_leaf<
                Root: crate::entity::Queryable,
                V: crate::collections::prepared::ColumnVisitor<Root>,
            >(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl Fn(&Root) -> &Option<Self>,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(crate::ir::FieldId(base + offset as u16))
                }
            }
        }
    };
}
pub(crate) use leaf_optional_field;

leaf_optional_field!(
    bool,
    u64,
    usize,
    i64,
    i8,
    i16,
    i32,
    u8,
    u16,
    u32,
    f64,
    f32,
    char,
    String,
    Vec<u8>
);
leaf_optional_field!(@body [<E: QueryableEnum + ColumnType>] E);

#[doc(hidden)]
#[inline(always)]
pub const fn require_optional_witness<T: OptionalField>() -> usize {
    match T::WITNESS_LEAF {
        Some(idx) => idx,
        None => panic!(
            "Option<Nested> requires the nested Queryable struct to contain at least one non-nullable column so None and Some(..) remain distinct"
        ),
    }
}

#[doc(hidden)]
#[inline(always)]
pub const fn require_left_join_witness<T: OptionalField>() -> usize {
    match T::WITNESS_LEAF {
        Some(idx) => idx,
        None => panic!(
            "left_join requires the right-hand Queryable entity to contain at least one non-nullable column"
        ),
    }
}

impl<T: OptionalField> Field for Option<T> {
    const FIRST_NON_NULL_LEAF: Option<usize> = None;
    const VALID_FIELD: bool = T::WITNESS_LEAF.is_some();
    type Proxy = T::OptProxy;
    type Fields = T::OptFields;
    type Leaf = T::OptLeaf;
    type NullableProxy = T::OptProxy;
    type NullableFields = T::OptFields;
    type NullableLeaf = T::OptLeaf;
    const LEAVES: usize = T::LEAVES;
    fn direct_field(path: &[&str]) -> Option<FieldId> {
        T::opt_direct_field(path)
    }
    fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>) {
        let _ = const { require_optional_witness::<T>() };
        T::push_opt_columns(prefix, name, out);
    }
    fn make_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::Proxy {
        let _ = const { require_optional_witness::<T>() };
        T::make_opt_proxy_at(probe, field_base)
    }
    fn fields_at(base: u16) -> Self::Fields {
        let _ = const { require_optional_witness::<T>() };
        T::opt_fields_at(base)
    }
    fn leaf_at(arena: &mut PlanArena, base: u16) -> Self::Leaf {
        let _ = const { require_optional_witness::<T>() };
        T::opt_leaf_at(arena, base)
    }
    fn make_nullable_proxy_at(
        probe: crate::capture::Probe,
        field_base: u16,
    ) -> Self::NullableProxy {
        let _ = const { require_optional_witness::<T>() };
        T::make_opt_proxy_at(probe, field_base)
    }
    fn nullable_fields_at(base: u16) -> Self::NullableFields {
        let _ = const { require_optional_witness::<T>() };
        T::opt_fields_at(base)
    }
    fn nullable_leaf_at(arena: &mut PlanArena, base: u16) -> Self::NullableLeaf {
        let _ = const { require_optional_witness::<T>() };
        T::opt_leaf_at(arena, base)
    }
    #[inline]
    fn scalar_at(&self, i: usize) -> Scalar {
        let _ = const { require_optional_witness::<T>() };
        T::opt_scalar_at(self, i)
    }
    fn duplicate(&self) -> Self {
        let _ = const { require_optional_witness::<T>() };
        T::opt_duplicate(self)
    }
    fn try_field_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        let _ = const { require_optional_witness::<T>() };
        T::opt_try_from_row(it)
    }
    #[inline]
    fn scan_leaf<Root: Queryable, const BASE: u16>(
        offset: usize,
    ) -> Option<crate::collections::prepared::Field<Root>> {
        T::opt_scan_leaf::<Root, BASE>(offset)
    }
    #[inline]
    fn visit_leaf<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
        offset: usize,
        base: u16,
        visitor: V,
        read: impl Fn(&Root) -> &Self,
    ) -> V::Out {
        T::opt_visit_leaf(offset, base, visitor, read)
    }
}

/// Streaming cell-by-cell row reader allowing database drivers to decode [`FromRow`] values
/// directly from native engine rows without allocating an intermediate `Vec<Scalar>` per row.
pub trait RowAccess {
    /// Pulls the next column value in declaration / projection order, or `Ok(None)` at end of row.
    fn next_scalar(&mut self) -> Result<Option<Scalar>, DecodeError>;
}

/// Adapts a [`RowAccess`] stream into an `Iterator<Item = Scalar>`, capturing the first error.
struct AccessIter<'a> {
    access: &'a mut dyn RowAccess,
    err: Option<DecodeError>,
}

impl Iterator for AccessIter<'_> {
    type Item = Scalar;

    #[inline]
    fn next(&mut self) -> Option<Scalar> {
        if self.err.is_some() {
            return None;
        }
        match self.access.next_scalar() {
            Ok(Some(scalar)) => Some(scalar),
            Ok(None) => None,
            Err(err) => {
                self.err = Some(err);
                None
            }
        }
    }
}

/// Decodes `Out` directly from a streaming [`RowAccess`] without intermediate `Vec<Scalar>` allocation.
#[inline]
pub fn decode_from_access<Out: FromRow, R: RowAccess>(access: &mut R) -> Result<Out, DecodeError> {
    Out::try_from_access(access)
}

/// A value a query can yield per row: an entity, one column value, a tuple of up to eight column
/// values, or a `#[derive(Projection)]` struct. Decoded from the row's scalars, left to right.
pub trait FromRow: Sized + 'static {
    const WIDTH: usize;
    /// Fallible row decoding, returning [`DecodeError`] when a scalar is missing or out of domain.
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError>;
    /// Consume one complete row. Typed results leave the buffer empty for reuse.
    /// A dynamic row can take ownership of the buffer itself.
    #[doc(hidden)]
    fn take_row(values: &mut Vec<Scalar>) -> Result<Self, DecodeError> {
        Self::try_from_row(&mut values.drain(..))
    }
    /// Streaming cell-by-cell row decoding directly from a [`RowAccess`] reader.
    fn try_from_access(access: &mut dyn RowAccess) -> Result<Self, DecodeError> {
        let mut iter = AccessIter { access, err: None };
        let res = Self::try_from_row(&mut iter);
        if let Some(err) = iter.err {
            return Err(err);
        }
        res
    }
    /// `Some(copy)` when `row` already is a `Self` (an un-projected query over the entity), so
    /// in-memory results skip the scalar round trip. Overridden by `#[derive(Queryable)]`.
    fn from_entity(_row: &dyn std::any::Any) -> Option<Self> {
        None
    }
}
impl<C: ColumnType> FromRow for C {
    const WIDTH: usize = 1;
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        let s = it
            .next()
            .ok_or_else(|| DecodeError("row is missing a value".into()))?;
        C::try_from_scalar(s)
    }
}
macro_rules! tuple_from_row {
    ($($t:ident),+) => {
        impl<$($t: FromRow),+> FromRow for ($($t,)+) {
            const WIDTH: usize = 0 $(+ $t::WIDTH)+;
            fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
                Ok(($($t::try_from_row(it)?,)+))
            }
        }
    };
}
tuple_from_row!(A);
tuple_from_row!(A, B);
tuple_from_row!(A, B, C);
tuple_from_row!(A, B, C, D);
tuple_from_row!(A, B, C, D, E);
tuple_from_row!(A, B, C, D, E, F);
tuple_from_row!(A, B, C, D, E, F, G);
tuple_from_row!(A, B, C, D, E, F, G, H);

/// Position of a derived row in the current capture's flattened schema.
#[doc(hidden)]
pub struct ProxyCtx {
    owner: crate::capture::Owner,
    field_base: u16,
}

impl ProxyCtx {
    pub fn with_field_base(field_base: u16) -> Self {
        Self {
            owner: crate::capture::Owner::current(),
            field_base,
        }
    }
    pub fn checked_base(&self) -> Result<u16, crate::ir::CaptureError> {
        self.owner.check()?;
        Ok(self.field_base)
    }
}

/// The proxy type handed to query closures. Generated; `Fields` is the typed column-accessor
/// value `q!` builds from.
pub trait QProxy {
    type Fields: Copy;
    #[doc(hidden)]
    fn direct_field(_path: &[&str]) -> Option<FieldId> {
        None
    }
    fn fields_at(base: u16) -> Self::Fields;
    /// The first column of this input, checked against the active capture.
    #[doc(hidden)]
    fn checked_base(&self) -> Result<u16, crate::ir::CaptureError>;
}

/// The proxy type of an entity, for signatures that take one: `fn helper(p: &ProxyOf<Product>) -> Pred`.
pub type ProxyOf<T> = <T as Queryable>::Proxy;

/// A row type queries can be captured over and evaluated in memory.
/// Implemented by `#[derive(Queryable)]`, for root entities and for nested value structs alike.
pub trait Queryable: FromRow + 'static {
    type Proxy: QProxy;
    /// The type's name.
    const NAME: &'static str;
    /// Leaf columns, nested structs included.
    const LEAVES: usize;
    const KEY: &'static [FieldId];

    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>);
    fn schema() -> &'static Schema;

    /// Both frontends use this layout. Only ordinary closures supply probe decisions.
    fn make_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::Proxy;
    fn make_proxy(probe: crate::capture::Probe) -> Self::Proxy {
        Self::make_proxy_at(probe, 0)
    }
    fn field_scalar(&self, f: FieldId) -> Scalar;
    /// Optional native selection primitive for this column.
    #[doc(hidden)]
    fn scan_field(_: FieldId) -> Option<crate::collections::prepared::Field<Self>> {
        None
    }
    #[doc(hidden)]
    fn visit_column<V: crate::collections::prepared::ColumnVisitor<Self>>(
        field: FieldId,
        visitor: V,
    ) -> V::Out {
        visitor.indirect(field)
    }
    /// An equal row, built column by column. Entities are not required to be `Clone`.
    fn duplicate(&self) -> Self;

    fn plan() -> crate::ir::Plan<Self> {
        crate::ir::Plan::new()
    }
    /// Capture a reusable condition over a single row.
    fn rule<R: crate::query::IntoFilter<Self>>(
        f: impl Fn(&Self::Proxy) -> R,
    ) -> crate::ir::Rule<Self> {
        R::start(f)
    }

    /// Check capture immediately, before sharing the rule.
    fn try_rule<R: crate::query::IntoFilter<Self>>(
        f: impl Fn(&Self::Proxy) -> R,
    ) -> Result<crate::ir::Rule<Self>, crate::ir::CaptureError> {
        Self::rule(f).checked()
    }

    /// Give a value calculation its row type so the closure can be reused
    /// wherever a projection or measure is written inline. For a reusable
    /// Boolean condition, prefer [`Self::rule`].
    fn value<P: crate::query::IntoSelect<Self>, F: Fn(&Self::Proxy) -> P>(f: F) -> F {
        f
    }

    fn leaf_scalars(&self) -> Vec<Scalar> {
        (0..Self::LEAVES)
            .map(|i| self.field_scalar(FieldId(i as u16)))
            .collect()
    }
    fn try_field_scalar(&self, f: FieldId) -> Result<Scalar, EncodeError> {
        match self.field_scalar(f) {
            Scalar::Invalid(e) => Err(e),
            ok => Ok(ok),
        }
    }
    fn try_leaf_scalars(&self) -> Result<Vec<Scalar>, EncodeError> {
        (0..Self::LEAVES)
            .map(|i| self.try_field_scalar(FieldId(i as u16)))
            .collect()
    }
}

/// Marker for valid primary key types: a single [`ColumnType`] or a composite tuple of 2..=8 columns.
pub trait PrimaryKey: Sized + 'static {}
impl<C: ColumnType> PrimaryKey for C {}
macro_rules! tuple_primary_key {
    ($($t:ident),+) => {
        impl<$($t: ColumnType),+> PrimaryKey for ($($t,)+) {}
    };
}
tuple_primary_key!(K1, K2);
tuple_primary_key!(K1, K2, K3);
tuple_primary_key!(K1, K2, K3, K4);
tuple_primary_key!(K1, K2, K3, K4, K5);
tuple_primary_key!(K1, K2, K3, K4, K5, K6);
tuple_primary_key!(K1, K2, K3, K4, K5, K6, K7);
tuple_primary_key!(K1, K2, K3, K4, K5, K6, K7, K8);

/// An entity with a declared primary key (`id` or one or more `#[linqr(key)]` columns), enabling `.find(key)`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not declare a primary key for `.find(key)`",
    note = "name a column `id` or annotate one or more key fields with `#[linqr(key)]`"
)]
pub trait HasKey: Queryable {
    type Key: PrimaryKey;
    const KEY_FIELDS: &'static [FieldId];

    /// The declared identity of this row, in key field order.
    fn key(&self) -> Self::Key;
}

/// Helpers the derive output calls.
pub fn leaf_column<C: ColumnType>(prefix: &[&'static str], name: &'static str) -> ColumnDef {
    let mut path = prefix.to_vec();
    path.push(name);
    ColumnDef {
        path,
        ty: C::COL,
        domain: C::DOMAIN,
        nullable: C::NULLABLE,
        required_in: None,
        validates: C::VALIDATES,
        variants: C::VARIANTS,
        notes: &[],
    }
}
