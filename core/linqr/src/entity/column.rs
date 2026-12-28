use super::*;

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
    /// Logical column type shared by Rust types that compare alike.
    const COL: ColType;
    /// Exact non-null value domain for this Rust type.
    const DOMAIN: ScalarDomain = ScalarDomain::Custom;
    /// Exact element domain when the column is a homogeneous array.
    const ELEMENT_DOMAIN: Option<ScalarDomain> = None;
    /// Whether this column permits `None` / null values.
    const NULLABLE: bool = false;
    /// Variant names in declaration order for unit-enum columns, or `None` otherwise.
    const VARIANTS: Option<&'static [&'static str]> = None;
    /// Encodes `self` into a [`Scalar`], returning [`Scalar::Invalid`] if out of domain.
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
    const ELEMENT_DOMAIN: Option<ScalarDomain> = T::ELEMENT_DOMAIN;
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

/// A non-null scalar column type that can appear as the element of an array column (`Vec<T>`).
///
/// Implemented for scalar primitives (`bool`, `i8..=i64`, `u16..=u64`, `usize`, `f32`, `f64`,
/// `char`, `String`), value types (`Date`, `Timestamp`, `Uuid`, `Decimal`, and enabled external
/// crates), unit enums deriving `Queryable`, and `#[linqr(transparent)]` newtypes wrapping an
/// `ArrayElem`. Intentionally **not** implemented for `u8`, so `Vec<u8>` remains a binary
/// [`ColType::Bytes`] column.
pub trait ArrayElem: ColumnType {
    /// Logical element category stored in [`ColType::Array`].
    const ELEM_COL: ArrayElemType;
}

macro_rules! impl_array_elem {
    ($($t:ty => $elem:expr),+ $(,)?) => {$(
        impl ArrayElem for $t {
            const ELEM_COL: ArrayElemType = $elem;
        }
    )+};
}

impl_array_elem!(
    bool => ArrayElemType::Bool,
    i8 => ArrayElemType::I64,
    i16 => ArrayElemType::I64,
    i32 => ArrayElemType::I64,
    i64 => ArrayElemType::I64,
    u16 => ArrayElemType::I64,
    u32 => ArrayElemType::I64,
    u64 => ArrayElemType::U64,
    usize => ArrayElemType::U64,
    f32 => ArrayElemType::F64,
    f64 => ArrayElemType::F64,
    char => ArrayElemType::Text,
    String => ArrayElemType::Text,
);

impl<T: ArrayElem> ColumnType for Vec<T> {
    const VALIDATES: bool = T::VALIDATES;
    const COL: ColType = ColType::Array(T::ELEM_COL);
    const DOMAIN: ScalarDomain = ScalarDomain::Array(T::ELEM_COL);
    const ELEMENT_DOMAIN: Option<ScalarDomain> = Some(T::DOMAIN);
    const VARIANTS: Option<&'static [&'static str]> = T::VARIANTS;

    #[inline]
    fn to_scalar(&self) -> Scalar {
        let mut out = Vec::with_capacity(self.len());
        for item in self {
            let s = item.to_scalar();
            if let Scalar::Invalid(err) = s {
                return Scalar::Invalid(err);
            }
            out.push(s);
        }
        Scalar::Array(out)
    }

    fn dup(&self) -> Self {
        self.iter().map(T::dup).collect()
    }

    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Array(items) => items.into_iter().map(T::try_from_scalar).collect(),
            other => Err(DecodeError(format!(
                "expected array scalar, got {:?}",
                other.kind()
            ))),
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
    /// Zero-based declaration index of this variant.
    fn index(&self) -> usize;
    /// Constructs the variant at declaration index `i`, panicking if out of range.
    fn from_index(i: usize) -> Self;
    /// Fallibly constructs the variant at declaration index `i`.
    fn try_from_index(i: usize) -> Result<Self, DecodeError> {
        if i < Self::VARIANTS.len() {
            Ok(Self::from_index(i))
        } else {
            Err(DecodeError(format!(
                "enum variant index {i} is out of range"
            )))
        }
    }
    /// Returns the declared name of this variant.
    fn as_str(&self) -> &'static str {
        Self::VARIANTS[self.index()]
    }
    /// Converts this variant into its [`SymVal`] representation.
    fn to_sym(&self) -> SymVal {
        SymVal {
            ord: self.index() as u16,
            variants: Self::VARIANTS,
        }
    }
    /// Fallibly looks up a variant by its declared name.
    fn try_from_name(name: &str) -> Result<Self, DecodeError> {
        match Self::VARIANTS.iter().position(|v| *v == name) {
            Some(i) => Self::try_from_index(i),
            None => Err(DecodeError(format!("unknown enum variant: {name}"))),
        }
    }
}
