use super::*;

/// What `Field::Fields` is for a field that is not a nested struct.
#[derive(Clone, Copy)]
pub struct NotNested;
/// What `Field::Leaf` is for a nested struct: it has columns, but is not one.
pub struct NotAColumn;

/// A field contributes one column or the inlined leaves of a nested row.
/// The Rust type determines its proxy and how each frontend addresses its leaves.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a LinqR field type",
    label = "this field type cannot be queried as a column or nested struct",
    note = "add `#[derive(Queryable)]` to nested structs, unit enums, or `#[linqr(transparent)]` newtypes, or annotate non-column fields with `#[linqr(skip)]`"
)]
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
    /// Closure-capture proxy type for this field.
    type Proxy;
    /// `q!` navigation into a nested struct.
    type Fields: Copy;
    /// `q!` column handle, or [`NotAColumn`] for nested rows.
    type Leaf;
    /// Closure-capture proxy type when this field is inside an optional parent.
    type NullableProxy;
    /// `q!` navigation type when this field is inside an optional parent.
    type NullableFields: Copy;
    /// `q!` column handle when this field is inside an optional parent.
    type NullableLeaf;
    /// Number of flattened leaf columns contributed by this field.
    const LEAVES: usize;
    #[doc(hidden)]
    fn direct_field(_path: &[&str]) -> Option<FieldId> {
        None
    }
    /// Appends this field's leaf [`ColumnDef`] entries under `prefix` and `name`.
    fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>);
    /// Constructs a capture proxy starting at flattened column index `field_base`.
    fn make_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::Proxy;
    /// Constructs the `q!` nested-field accessor starting at column index `base`.
    fn fields_at(base: u16) -> Self::Fields;
    /// Constructs the `q!` leaf handle in `arena` at column index `base`.
    fn leaf_at(arena: &mut PlanArena, base: u16) -> Self::Leaf;
    /// Constructs a nullable capture proxy starting at column index `field_base`.
    fn make_nullable_proxy_at(probe: crate::capture::Probe, field_base: u16)
    -> Self::NullableProxy;
    /// Constructs the nullable `q!` nested-field accessor starting at column index `base`.
    fn nullable_fields_at(base: u16) -> Self::NullableFields;
    /// Constructs the nullable `q!` leaf handle in `arena` at column index `base`.
    fn nullable_leaf_at(arena: &mut PlanArena, base: u16) -> Self::NullableLeaf;
    /// The value of this field's `i`-th leaf.
    fn scalar_at(&self, i: usize) -> Scalar;
    /// Returns an equal copy of this field without requiring `Clone`.
    fn duplicate(&self) -> Self;
    /// Decodes this field from the next `Self::LEAVES` scalars of `it`.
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
val_column_field!(@body [<T: ArrayElem>] Vec<T>);

/// A field type that can be wrapped in `Option<Self>`: both leaf column types and
/// `#[derive(Queryable)]` structs.
pub trait OptionalField: Sized + 'static {
    /// Closure-capture proxy type for `Option<Self>`.
    type OptProxy;
    /// `q!` navigation type for `Option<Self>`.
    type OptFields: Copy;
    /// `q!` leaf handle for `Option<Self>`.
    type OptLeaf;
    /// Number of flattened leaf columns contributed by `Option<Self>`.
    const LEAVES: usize;
    /// Guaranteed non-nullable leaf index inside `Self` distinguishing `Some(Self)` from `None`.
    #[doc(hidden)]
    const WITNESS_LEAF: Option<usize> = Some(0);
    /// Resolves a relative field path to its leaf [`FieldId`] inside `Option<Self>`.
    fn opt_direct_field(_path: &[&str]) -> Option<FieldId> {
        None
    }
    /// Appends nullable leaf [`ColumnDef`] entries for `Option<Self>`.
    fn push_opt_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>);
    /// Constructs a capture proxy for `Option<Self>` starting at column index `field_base`.
    fn make_opt_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::OptProxy;
    /// Constructs the `q!` nested-field accessor for `Option<Self>` starting at `base`.
    fn opt_fields_at(base: u16) -> Self::OptFields;
    /// Constructs the `q!` leaf handle for `Option<Self>` in `arena` at `base`.
    fn opt_leaf_at(arena: &mut PlanArena, base: u16) -> Self::OptLeaf;
    /// Returns the `i`-th leaf scalar of `val`, or [`Scalar::Null`] when `val` is `None`.
    fn opt_scalar_at(val: &Option<Self>, i: usize) -> Scalar;
    /// Duplicates `val` without requiring `Clone`.
    fn opt_duplicate(val: &Option<Self>) -> Option<Self>;
    /// Decodes `Option<Self>` from the next `Self::LEAVES` scalars of `it`.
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
leaf_optional_field!(@body [<T: ArrayElem>] Vec<T>);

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
