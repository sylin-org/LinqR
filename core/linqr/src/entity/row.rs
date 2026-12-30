use super::*;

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
    /// Number of scalar columns consumed when decoding one value of `Self`.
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
    /// Typed column-accessor value used by the `q!` macro.
    type Fields: Copy;
    #[doc(hidden)]
    fn direct_field(_path: &[&str]) -> Option<FieldId> {
        None
    }
    /// Constructs `Self::Fields` rooted at flattened column index `base`.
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
    /// Generated proxy type passed to query closures.
    type Proxy: QProxy;
    /// The type's name.
    const NAME: &'static str;
    /// Leaf columns, nested structs included.
    const LEAVES: usize;
    /// Primary key column indices, or empty if no key is declared.
    const KEY: &'static [FieldId];

    /// Appends this entity's flattened leaf column definitions under `prefix`.
    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>);
    /// Returns the static value-free [`Schema`] describing this entity.
    fn schema() -> &'static Schema;

    /// Resolve a flattened leaf to its original input. Joined rows dispatch
    /// to the corresponding side. Nested paths stay relative to the root.
    fn source_leaf(field: FieldId) -> (&'static Schema, FieldId) {
        (Self::schema(), field)
    }

    /// Both frontends use this layout. Only ordinary closures supply probe decisions.
    fn make_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::Proxy;
    /// Constructs a capture proxy starting at column `0`.
    fn make_proxy(probe: crate::capture::Probe) -> Self::Proxy {
        Self::make_proxy_at(probe, 0)
    }
    /// Reads leaf column `f` from `self` as a [`Scalar`].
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

    /// Starts an empty logical [`Plan`](crate::ir::Plan) over `Self`.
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

    /// Encodes all leaf columns of `self` in [`FieldId`] order.
    fn leaf_scalars(&self) -> Vec<Scalar> {
        (0..Self::LEAVES)
            .map(|i| self.field_scalar(FieldId(i as u16)))
            .collect()
    }
    /// Fallibly reads leaf column `f`, returning [`EncodeError`] if out of domain.
    fn try_field_scalar(&self, f: FieldId) -> Result<Scalar, EncodeError> {
        match self.field_scalar(f) {
            Scalar::Invalid(e) => Err(e),
            ok => Ok(ok),
        }
    }
    /// Fallibly encodes all leaf columns of `self` in [`FieldId`] order.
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
    /// Rust type of the primary key (a single column or tuple of key columns).
    type Key: PrimaryKey;
    /// Column indices making up the primary key, in key order.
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
        element_domain: C::ELEMENT_DOMAIN,
        nullable: C::NULLABLE,
        required_in: None,
        validates: C::VALIDATES,
        variants: C::VARIANTS,
        notes: &[],
    }
}
