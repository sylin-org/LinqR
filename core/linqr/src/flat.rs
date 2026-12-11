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
    let mut schemas = SCHEMAS.get_or_init(Default::default).lock().unwrap();
    schemas.entry(TypeId::of::<T>()).or_insert_with(|| {
        let mut columns = Vec::new();
        T::push_columns(&[], &mut columns);
        Box::leak(Box::new(Schema {
            entity: T::NAME,
            columns,
            key: None,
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
        const DIMS: usize = 0;
        const STATIC_STATES: usize = 1;
        const KEY: Option<FieldId> = None;
        fn schema() -> &'static Schema {
            schema::<Self>()
        }
        fn static_dims() -> &'static [StaticDim] {
            &[]
        }
        fn push_static_dims(_: u16, _: &mut Vec<StaticDim>) {}
    };
}
macro_rules! flat_context {
    () => {
        const FLAT: bool = true;
        fn with_ctx<R>(&self, f: impl FnOnce(&ProxyCtx) -> R) -> R {
            crate::explicit::flat_ctx(f)
        }
    };
}
impl<C: ColumnType> QProxy for Val<C> {
    type Fields = Column<C>;
    fn direct_field(path: &[&str]) -> Option<FieldId> { path.is_empty().then_some(FieldId(0)) }
    fn direct_integer_field(path: &[&str]) -> Option<FieldId> {
        (path.is_empty() && is_primitive_integer::<C>()).then_some(FieldId(0))
    }
    fn fields_at(base: u16) -> Self::Fields {
        Column(base, PhantomData)
    }
    flat_context!();
}
impl<C: ColumnType> ConcolicBudgetCheck for C {
    type Tag = WithinBudget<true>;
}
impl<C: ColumnType> Queryable for C {
    type Proxy = Val<C>;
    flat_metadata!("Value", 1);
    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        out.push(leaf_column::<C>(prefix, "value"));
    }
    fn make_proxy_at(a: &mut PlanArena, _: &[usize], base: u16, _: usize) -> Self::Proxy {
        Val::new(a.intern(ExprNode::Field(FieldId(base))))
    }
    fn inert_proxy(_: PlanArena) -> Self::Proxy {
        Val::new(INERT_EXPR)
    }
    fn scan_field(field: FieldId) -> Option<crate::collections::prepared::Field<Self>> {
        if field.0 == 0 { crate::collections::prepared::scalar_field::<Self, C, 0>() } else { None }
    }
    fn visit_column<V: crate::collections::prepared::ColumnVisitor<Self>>(field: FieldId, visitor: V) -> V::Out {
        if field.0 == 0 { visitor.column(|v| v) } else { visitor.indirect(field) }
    }
    fn field_scalar(&self, f: FieldId) -> Scalar {
        assert_eq!(f.0, 0);
        self.to_scalar()
    }
    fn duplicate(&self) -> Self {
        self.dup()
    }
}
macro_rules! tuple_row {
    ($n:literal; $($t:ident.$i:tt),+) => {
        impl<$($t: ColumnType),+> QProxy for ($(Val<$t>,)+) {
            type Fields = ($(Column<$t>,)+);
            fn direct_field(path: &[&str]) -> Option<FieldId> {
                match path { $([stringify!($i)] => Some(FieldId($i)),)+ _ => None }
            }
            fn direct_integer_field(path: &[&str]) -> Option<FieldId> {
                match path { $([stringify!($i)] if is_primitive_integer::<$t>() => Some(FieldId($i)),)+ _ => None }
            }
            fn fields_at(base: u16) -> Self::Fields { ($(Column::<$t>(base + $i, PhantomData),)+) }
            flat_context!();
        }
        impl<$($t: ColumnType),+> crate::collections::VecElement for ($($t,)+) {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self { self }
            fn as_rows(items: &[Self]) -> Option<crate::collections::prepared::Rows<'_, Self>> {
                Some(crate::collections::prepared::Rows::Values(items))
            }
        }
        impl<$($t: ColumnType),+> ConcolicBudgetCheck for ($($t,)+) {
            type Tag = WithinBudget<true>;
        }
        impl<$($t: ColumnType),+> Queryable for ($($t,)+) {
            type Proxy = ($(Val<$t>,)+);
            flat_metadata!("Tuple", $n);
            fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
                $(out.push(leaf_column::<$t>(prefix, concat!("item", stringify!($i))));)+
            }
            fn make_proxy_at(a: &mut PlanArena, _: &[usize], base: u16, _: usize) -> Self::Proxy {
                ($(Val::<$t>::new(a.intern(ExprNode::Field(FieldId(base + $i)))),)+)
            }
            fn inert_proxy(_: PlanArena) -> Self::Proxy { ($(Val::<$t>::new(INERT_EXPR),)+) }
            fn scan_field(field: FieldId) -> Option<crate::collections::prepared::Field<Self>> {
                match field.0 { $($i => crate::collections::prepared::scalar_field::<Self, $t, $i>(),)+ _ => None }
            }
            fn visit_column<V: crate::collections::prepared::ColumnVisitor<Self>>(field: FieldId, visitor: V) -> V::Out {
                match field.0 { $($i => visitor.column(|row| &row.$i),)+ _ => visitor.indirect(field) }
            }
            fn field_scalar(&self, f: FieldId) -> Scalar {
                match f.0 { $($i => self.$i.to_scalar(),)+ _ => unreachable!("invalid tuple column") }
            }
            fn duplicate(&self) -> Self { ($(self.$i.dup(),)+) }
        }
    };
}
tuple_row!(2; A.0,B.1);
tuple_row!(3; A.0,B.1,C.2);
tuple_row!(4; A.0,B.1,C.2,D.3);
tuple_row!(5; A.0,B.1,C.2,D.3,E.4);
tuple_row!(6; A.0,B.1,C.2,D.3,E.4,F.5);
