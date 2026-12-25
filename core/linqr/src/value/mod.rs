//! Value types the standard library has no portable form for: a point in time, a calendar date
//! and a UUID. Each is a plain value with a total encoding, so `linqr` defines its meaning
//! without depending on a date or UUID crate.
//!
//! * [`Timestamp`]: an instant, as microseconds since 1970-01-01T00:00:00Z. No time zone.
//! * [`Date`]: a day of the proleptic Gregorian calendar, as days since 1970-01-01.
//! * [`Uuid`]: 128 bits, ordered as its 16 bytes are (the order of its canonical text).
//! * [`Decimal`]: exact base-10 fixed-point decimal (96-bit signed mantissa, scale `0..=28`),
//!   normalized so trailing fractional zeros and `-0` collapse to one value.
//!
//! All four have equality, `<` and a sort order in both frontends; [`Decimal`] also supports
//! checked `+`, `-`, `*`, `/`, `sum`, `min`, `max`, and `avg`.

use crate::entity::{ColType, ColumnType, DecodeError, ScalarDomain};
use crate::expression::NumSem;
use crate::ir::{EvalError, Scalar};
use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, Div, Mul, Neg, Sub};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

mod decimal;
mod temporal;
mod vector;

pub use decimal::*;
pub use temporal::*;
pub use vector::*;

macro_rules! impl_value_type {
    ($($t:ty => $placeholder:expr => $elem_col:expr),+ $(,)?) => {$(
        impl crate::entity::ArrayElem for $t {
            const ELEM_COL: crate::entity::ArrayElemType = $elem_col;
        }
        #[diagnostic::do_not_recommend]
        impl crate::entity::Field for $t {
            type Proxy = crate::capture::Val<$t>;
            fn direct_field(path: &[&str]) -> Option<crate::ir::FieldId> {
                path.is_empty().then_some(crate::ir::FieldId(0))
            }
            type Fields = crate::entity::NotNested;
            type Leaf = crate::explicit::Ex<$t>;
            type NullableProxy = crate::capture::Val<Option<Self>>;
            type NullableFields = crate::entity::NotNested;
            type NullableLeaf = crate::explicit::Ex<Option<Self>>;
            const LEAVES: usize = 1;
            fn push_columns(
                prefix: &[&'static str],
                name: &'static str,
                out: &mut Vec<crate::entity::ColumnDef>,
            ) {
                out.push(crate::entity::leaf_column::<Self>(prefix, name));
            }
            fn make_proxy_at(
                _: crate::capture::Probe,
                field_base: u16,
            ) -> crate::capture::Val<$t> {
                crate::capture::Val::field(crate::ir::FieldId(field_base))
            }
            fn fields_at(_: u16) -> crate::entity::NotNested {
                crate::entity::NotNested
            }
            fn leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> crate::explicit::Ex<$t> {
                crate::explicit::Ex::new(
                    a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))),
                )
            }
            fn make_nullable_proxy_at(
                _: crate::capture::Probe,
                field_base: u16,
            ) -> Self::NullableProxy {
                crate::capture::Val::field(crate::ir::FieldId(field_base))
            }
            fn nullable_fields_at(_: u16) -> Self::NullableFields {
                crate::entity::NotNested
            }
            fn nullable_leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> Self::NullableLeaf {
                crate::explicit::Ex::new(
                    a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))),
                )
            }
            #[inline]
            fn scalar_at(&self, _: usize) -> crate::ir::Scalar {
                crate::entity::ColumnType::to_scalar(self)
            }
            fn duplicate(&self) -> Self {
                *self
            }
            fn try_field_from_row(
                it: &mut dyn Iterator<Item = crate::ir::Scalar>,
            ) -> Result<Self, crate::entity::DecodeError> {
                <Self as crate::entity::FromRow>::try_from_row(it)
            }
            #[inline]
            fn scan_leaf<Root: crate::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> Option<crate::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| crate::collections::prepared::scalar_field::<Root, Self, BASE>())
                    .flatten()
            }
            #[inline]
            fn visit_leaf<
                Root: crate::entity::Queryable,
                V: crate::collections::prepared::ColumnVisitor<Root>,
            >(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl Fn(&Root) -> &Self,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(crate::ir::FieldId(base + offset as u16))
                }
            }
        }
        impl crate::capture::RuleOutput for $t {
            type Proxy = crate::capture::Val<$t>;
            fn from_expr(id: crate::ir::ExprId) -> crate::capture::Val<$t> {
                crate::capture::Val::new(id)
            }
        }
        impl crate::group::Measure for $t {
            type Base = $t;
        }
        impl crate::capture::IntoScalar for $t {
            fn into_scalar(self) -> crate::ir::Scalar {
                crate::entity::ColumnType::to_scalar(&self)
            }
        }
        impl crate::expression::Argument for $t {
            fn placeholder() -> crate::ir::Scalar {
                $placeholder
            }
        }
        #[diagnostic::do_not_recommend]
        impl crate::expression::OrdSem for $t {}
        crate::capture::reversed_comparison!($t);
        crate::entity::leaf_optional_field!($t);
        impl crate::collections::VecElement for $t {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self {
                self
            }
            fn as_rows(items: &[Self]) -> Option<crate::collections::prepared::Rows<'_, Self>> {
                Some(crate::collections::prepared::Rows::Values(items))
            }
        }
    )+};
}
#[allow(unused_imports)]
pub(crate) use impl_value_type;

impl_value_type!(
    Timestamp => Scalar::Timestamp(0) => crate::entity::ArrayElemType::Timestamp,
    Duration => Scalar::Duration(0) => crate::entity::ArrayElemType::Duration,
    Date => Scalar::Date(0) => crate::entity::ArrayElemType::Date,
    Uuid => Scalar::Uuid(0) => crate::entity::ArrayElemType::Uuid,
    Decimal => Scalar::Decimal(Decimal::ZERO) => crate::entity::ArrayElemType::Decimal,
);

impl NumSem for Decimal {}
