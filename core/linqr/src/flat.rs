//! Scalar and tuple query rows. Their columns are their values, in tuple order.
use crate::capture::Val;
use crate::entity::*;
use crate::explicit::Ex;
use crate::ir::{ExprNode, FieldId, PlanArena, Scalar};
use std::any::TypeId;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::{Mutex, OnceLock};

/// Generic statics are shared across instantiations. Keep exactly one schema per concrete row type.
pub(crate) fn schema<T: Queryable>() -> &'static Schema {
    static SCHEMAS: OnceLock<Mutex<HashMap<TypeId, &'static Schema>>> = OnceLock::new();
    let mut schemas = SCHEMAS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    schemas.entry(TypeId::of::<T>()).or_insert_with(|| {
        let mut columns = Vec::new();
        T::push_columns(&[], &mut columns);
        Box::leak(Box::new(Schema {
            entity: T::NAME,
            columns,
            key: &[],
            notes: &[],
        }))
    })
}

pub struct Column<C>(u16, PhantomData<fn() -> C>);
impl<C> Copy for Column<C> {}
impl<C> Clone for Column<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C> Column<C> {
    pub fn expr(self, arena: &mut PlanArena) -> Ex<C> {
        Ex::new(arena.intern(ExprNode::Field(FieldId(self.0))))
    }
}
macro_rules! flat_metadata {
    ($name:expr, $width:expr) => {
        const NAME: &'static str = $name;
        const LEAVES: usize = $width;
        const KEY: &'static [FieldId] = &[];
        fn schema() -> &'static Schema {
            schema::<Self>()
        }
    };
}
impl<C: ColumnType> QProxy for Val<C> {
    type Fields = Column<C>;
    fn direct_field(path: &[&str]) -> Option<FieldId> {
        path.is_empty().then_some(FieldId(0))
    }
    fn fields_at(base: u16) -> Self::Fields {
        Column(base, PhantomData)
    }
    fn checked_base(&self) -> Result<u16, crate::ir::CaptureError> {
        self.field_base()
    }
}
impl<C: ColumnType> Queryable for C {
    type Proxy = Val<C>;
    flat_metadata!("Value", 1);
    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        out.push(leaf_column::<C>(prefix, "value"));
    }
    fn make_proxy_at(_: crate::capture::Probe, base: u16) -> Self::Proxy {
        Val::field(FieldId(base))
    }
    fn scan_field(field: FieldId) -> Option<crate::collections::prepared::Field<Self>> {
        if field.0 == 0 {
            crate::collections::prepared::scalar_field::<Self, C, 0>()
        } else {
            None
        }
    }
    fn visit_column<V: crate::collections::prepared::ColumnVisitor<Self>>(
        field: FieldId,
        visitor: V,
    ) -> V::Out {
        if field.0 == 0 {
            visitor.column(|v| v)
        } else {
            visitor.indirect(field)
        }
    }
    fn field_scalar(&self, f: FieldId) -> Scalar {
        assert_eq!(f.0, 0);
        self.to_scalar()
    }
    fn duplicate(&self) -> Self {
        self.dup()
    }
}
pub trait FlatProxy: QProxy {
    const WIDTH: u16;
}
impl<C: ColumnType> FlatProxy for Val<C> {
    const WIDTH: u16 = 1;
}

pub trait FlatRow: FromRow {
    type Proxy: FlatProxy;
    type Selection;
    fn select_at(arena: &mut PlanArena, base: u16) -> Self::Selection;
    fn push_columns_at(
        prefix: &[&'static str],
        name: Option<&'static str>,
        out: &mut Vec<ColumnDef>,
    );
    fn leaf_col(offset: usize) -> (ColType, bool);
    fn make_proxy_at(base: u16) -> Self::Proxy;
    fn visit_at<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
        offset: usize,
        visitor: V,
        read: impl Fn(&Root) -> &Self,
    ) -> V::Out;
    fn scalar_at(&self, offset: usize) -> Scalar;
    fn dup_flat(&self) -> Self;
}

impl<C: ColumnType> FlatRow for C {
    type Proxy = Val<C>;
    type Selection = Ex<C>;
    fn select_at(arena: &mut PlanArena, base: u16) -> Self::Selection {
        Column(base, PhantomData).expr(arena)
    }
    fn push_columns_at(
        prefix: &[&'static str],
        name: Option<&'static str>,
        out: &mut Vec<ColumnDef>,
    ) {
        out.push(leaf_column::<C>(prefix, name.unwrap_or("value")));
    }
    fn leaf_col(offset: usize) -> (ColType, bool) {
        debug_assert_eq!(offset, 0);
        (C::COL, C::NULLABLE)
    }
    fn make_proxy_at(base: u16) -> Self::Proxy {
        Val::field(FieldId(base))
    }
    #[inline]
    fn visit_at<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
        offset: usize,
        visitor: V,
        read: impl Fn(&Root) -> &Self,
    ) -> V::Out {
        debug_assert_eq!(offset, 0);
        visitor.column(read)
    }
    #[inline]
    fn scalar_at(&self, offset: usize) -> Scalar {
        debug_assert_eq!(offset, 0);
        self.to_scalar()
    }
    fn dup_flat(&self) -> Self {
        self.dup()
    }
}

fn scan_flat_field<T: Queryable + FlatRow>(
    field: FieldId,
) -> Option<crate::collections::prepared::Field<T>> {
    use crate::collections::prepared::scalar_field_by_col;
    let idx = usize::from(field.0);
    if idx >= T::WIDTH {
        return None;
    }
    let (col, nullable) = T::leaf_col(idx);
    macro_rules! dispatch {
        ($($id:literal),+) => {
            match field.0 {
                $($id => scalar_field_by_col::<T, $id>(col, nullable),)+
                _ => None,
            }
        };
    }
    dispatch!(
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47,
        48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63
    )
}

macro_rules! tuple_row {
    ($($t:ident.$i:tt),+) => {
        impl<$($t: FlatProxy),+> QProxy for ($($t,)+) {
            type Fields = ($($t::Fields,)+);
            fn direct_field(path: &[&str]) -> Option<FieldId> {
                let (head, rest) = path.split_first()?;
                let mut cur = 0u16;
                $(
                    if *head == stringify!($i) {
                        return $t::direct_field(rest).map(|f| FieldId(cur + f.0));
                    }
                    cur += $t::WIDTH;
                )+
                let _ = cur;
                None
            }
            fn fields_at(base: u16) -> Self::Fields {
                let mut cur = base;
                ($({
                    let f = $t::fields_at(cur);
                    cur += $t::WIDTH;
                    let _ = cur;
                    f
                },)+)
            }
            fn checked_base(&self) -> Result<u16, crate::ir::CaptureError> {
                // A tuple is copyable. A helper can reassemble it from unrelated columns.
                let columns = [$((self.$i.checked_base()?, $t::WIDTH)),+];
                let base = columns[0].0;
                let mut next = base;
                for (column, width) in columns {
                    if column != next { return Err(crate::ir::CaptureError::InvalidReference); }
                    next = next.checked_add(width).ok_or(crate::ir::CaptureError::InvalidReference)?;
                }
                Ok(base)
            }
        }
        impl<$($t: FlatProxy),+> FlatProxy for ($($t,)+) {
            const WIDTH: u16 = 0 $(+ $t::WIDTH)+;
        }
        impl<$($t: FlatRow),+> FlatRow for ($($t,)+) {
            type Proxy = ($($t::Proxy,)+);
            type Selection = ($($t::Selection,)+);
            fn select_at(arena: &mut PlanArena, base: u16) -> Self::Selection {
                let mut cur = base;
                ($({
                    let expr = $t::select_at(arena, cur);
                    cur += $t::WIDTH as u16;
                    let _ = cur;
                    expr
                },)+)
            }
            fn push_columns_at(
                prefix: &[&'static str],
                name: Option<&'static str>,
                out: &mut Vec<ColumnDef>,
            ) {
                let mut sub;
                let sub_prefix = match name {
                    Some(n) => {
                        sub = prefix.to_vec();
                        sub.push(n);
                        sub.as_slice()
                    }
                    None => prefix,
                };
                $($t::push_columns_at(sub_prefix, Some(concat!("item", stringify!($i))), out);)+
            }
            fn leaf_col(mut offset: usize) -> (ColType, bool) {
                $(
                    if offset < $t::WIDTH {
                        return $t::leaf_col(offset);
                    }
                    offset -= $t::WIDTH;
                )+
                let _ = offset;
                unreachable!("invalid tuple column")
            }
            fn make_proxy_at(base: u16) -> Self::Proxy {
                let mut cur = base;
                ($({
                    let p = $t::make_proxy_at(cur);
                    cur += <$t::Proxy as FlatProxy>::WIDTH;
                    let _ = cur;
                    p
                },)+)
            }
            #[inline]
            fn visit_at<Root: Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
                mut offset: usize,
                visitor: V,
                read: impl Fn(&Root) -> &Self,
            ) -> V::Out {
                $(
                    if offset < $t::WIDTH {
                        return $t::visit_at(offset, visitor, |root| &read(root).$i);
                    }
                    offset -= $t::WIDTH;
                )+
                let _ = offset;
                unreachable!("invalid tuple column")
            }
            #[inline]
            fn scalar_at(&self, mut offset: usize) -> Scalar {
                $(
                    if offset < $t::WIDTH {
                        return self.$i.scalar_at(offset);
                    }
                    offset -= $t::WIDTH;
                )+
                let _ = offset;
                unreachable!("invalid tuple column")
            }
            fn dup_flat(&self) -> Self {
                ($(self.$i.dup_flat(),)+)
            }
        }
        impl<$($t: FlatRow),+> crate::collections::VecElement for ($($t,)+) {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self { self }
            fn as_rows(items: &[Self]) -> Option<crate::collections::prepared::Rows<'_, Self>> {
                Some(crate::collections::prepared::Rows::Values(items))
            }
        }
        impl<$($t: FlatRow),+> Queryable for ($($t,)+) {
            type Proxy = ($($t::Proxy,)+);
            flat_metadata!("Tuple", <Self as FromRow>::WIDTH);
            fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
                <Self as FlatRow>::push_columns_at(prefix, None, out);
            }
            fn make_proxy_at(_: crate::capture::Probe, base: u16) -> Self::Proxy {
                <Self as FlatRow>::make_proxy_at(base)
            }
            fn scan_field(field: FieldId) -> Option<crate::collections::prepared::Field<Self>> {
                scan_flat_field::<Self>(field)
            }
            fn visit_column<V: crate::collections::prepared::ColumnVisitor<Self>>(field: FieldId, visitor: V) -> V::Out {
                let idx = usize::from(field.0);
                if idx < <Self as FromRow>::WIDTH {
                    <Self as FlatRow>::visit_at(idx, visitor, |row| row)
                } else {
                    visitor.indirect(field)
                }
            }
            fn field_scalar(&self, f: FieldId) -> Scalar {
                <Self as FlatRow>::scalar_at(self, usize::from(f.0))
            }
            fn duplicate(&self) -> Self {
                <Self as FlatRow>::dup_flat(self)
            }
        }
    };
}
tuple_row!(A.0, B.1);
tuple_row!(A.0, B.1, C.2);
tuple_row!(A.0, B.1, C.2, D.3);
tuple_row!(A.0, B.1, C.2, D.3, E.4);
tuple_row!(A.0, B.1, C.2, D.3, E.4, F.5);
tuple_row!(A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_row!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);
