//! Bind field operations and current parameters to composable block predicates.
use super::block::{MatchRows, Prefix};
use super::Rows;
use crate::entity::{ColumnType, Queryable};
use crate::ir::{CmpOp, ExprId, ExprNode, FieldId, KnownFilter, PlanArena, Scalar};

/// Value-free predicate primitives returned by the derive. Every consumer uses the same masks.
pub enum Field<T> {
    Flag(fn(Rows<'_, T>) -> u64),
    Signed(fn(Rows<'_, T>, CmpOp, i64) -> u64),
    Unsigned(fn(Rows<'_, T>, CmpOp, u64) -> u64),
}
impl<T> Copy for Field<T> {}
impl<T> Clone for Field<T> {
    fn clone(&self) -> Self {
        *self
    }
}

/// The field id and declared Rust column type are constants in each generated loop.
/// This also serves scalar and tuple rows, including aliases of the built-in integer types.
#[doc(hidden)]
pub fn scalar_field<T: Queryable, C: ColumnType, const ID: u16>() -> Option<Field<T>> {
    scalar_field_by_col::<T, ID>(C::COL, C::NULLABLE)
}

#[doc(hidden)]
pub fn scalar_field_by_col<T: Queryable, const ID: u16>(
    col: crate::entity::ColType,
    nullable: bool,
) -> Option<Field<T>> {
    use crate::entity::ColType;
    if nullable {
        return None;
    }
    match col {
        ColType::Bool => Some(Field::Flag(|rows| {
            field_mask::<T, ID>(rows, Comparison::Flag)
        })),
        ColType::I64 => Some(Field::Signed(|rows, op, rhs| {
            field_mask::<T, ID>(rows, Comparison::Signed(op, rhs))
        })),
        ColType::U64 => Some(Field::Unsigned(|rows, op, rhs| {
            field_mask::<T, ID>(rows, Comparison::Unsigned(op, rhs))
        })),
        _ => None,
    }
}

/// Resolves a direct column once, outside the loop. Custom and nested fields may use field_scalar.
pub trait ColumnVisitor<T: Queryable> {
    type Out;
    fn column<C: ColumnType>(self, read: impl Fn(&T) -> &C) -> Self::Out;
    fn indirect(self, field: FieldId) -> Self::Out;
}

/// Native readers preserve the Rust column type, including aliases.
pub enum NativeRead<C> {
    Flag(fn(&C) -> bool),
    Signed(fn(&C) -> i64),
    Unsigned(fn(&C) -> u64),
}

#[derive(Clone, Copy)]
enum Comparison {
    Flag,
    Signed(CmpOp, i64),
    Unsigned(CmpOp, u64),
}

struct TestColumn<R> {
    rows: R,
    comparison: Comparison,
}

impl<T: Queryable, R: MatchRows<T>> ColumnVisitor<T> for TestColumn<R> {
    type Out = Option<R::Output>;

    #[inline]
    fn column<C: ColumnType>(self, read: impl Fn(&T) -> &C) -> Self::Out {
        match (self.comparison, C::SCAN_READ?) {
            (Comparison::Flag, NativeRead::Flag(key)) => Some(self.rows.matching(|r| key(read(r)))),
            (Comparison::Signed(op, n), NativeRead::Signed(key)) => {
                Some(self.rows.compare(op, n, |r| key(read(r))))
            }
            (Comparison::Unsigned(op, n), NativeRead::Unsigned(key)) => {
                Some(self.rows.compare(op, n, |r| key(read(r))))
            }
            _ => None,
        }
    }

    fn indirect(self, _: FieldId) -> Self::Out {
        None
    }
}

#[inline]
fn field_mask<T: Queryable, const ID: u16>(rows: Rows<'_, T>, comparison: Comparison) -> u64 {
    let field = FieldId(ID);
    if let Some(mask) = T::visit_column(field, TestColumn { rows, comparison }) {
        return mask;
    }
    // A custom column or hand-written entity may only provide scalar access.
    match comparison {
        Comparison::Flag => rows.mask(|r| r.field_scalar(field) == Scalar::Bool(true)),
        Comparison::Signed(op, rhs) => rows.compare(op, rhs, |r| match r.field_scalar(field) {
            Scalar::I64(n) => n,
            _ => unreachable!("signed column"),
        }),
        Comparison::Unsigned(op, rhs) => rows.compare(op, rhs, |r| match r.field_scalar(field) {
            Scalar::U64(n) => n,
            _ => unreachable!("unsigned column"),
        }),
    }
}

pub(super) enum Predicate<T> {
    Const(bool),
    Flag(FieldId, fn(Rows<'_, T>) -> u64),
    Signed(FieldId, fn(Rows<'_, T>, CmpOp, i64) -> u64, CmpOp, i64),
    Unsigned(FieldId, fn(Rows<'_, T>, CmpOp, u64) -> u64, CmpOp, u64),
    Not(Box<Self>),
    And(Vec<Self>),
    Or(Vec<Self>),
}

impl<T: Queryable> Predicate<T> {
    /// Resolve the field once using the same readers as an arena-backed predicate.
    pub(super) fn from_known(filter: KnownFilter) -> Option<Self> {
        Some(match filter {
            KnownFilter::Flag(id) => match T::scan_field(id)? {
                Field::Flag(mask) => Self::Flag(id, mask),
                _ => return None,
            },
            KnownFilter::Signed(id, op, n) => match T::scan_field(id)? {
                Field::Signed(mask) => Self::Signed(id, mask, op, n),
                _ => return None,
            },
            KnownFilter::Unsigned(id, op, n) => match T::scan_field(id)? {
                Field::Unsigned(mask) => Self::Unsigned(id, mask, op, n),
                _ => return None,
            },
        })
    }

    pub(super) fn bind(arena: &PlanArena, id: ExprId) -> Option<Self> {
        let children = |ids: &[ExprId]| {
            ids.iter()
                .map(|id| Self::bind(arena, *id))
                .collect::<Option<Vec<_>>>()
        };
        Some(match arena.node(id) {
            ExprNode::ConstBool(v) => Self::Const(*v),
            ExprNode::Field(id) => return Self::from_known(KnownFilter::Flag(*id)),
            ExprNode::Not(e) => Self::Not(Box::new(Self::bind(arena, *e)?)),
            ExprNode::And(es) => Self::And(children(es)?),
            ExprNode::Or(es) => Self::Or(children(es)?),
            ExprNode::Cmp(op, l, r) => {
                let (id, slot, op) = match (arena.node(*l), arena.node(*r)) {
                    (ExprNode::Field(id), ExprNode::Param(slot)) => (*id, *slot, *op),
                    (ExprNode::Param(slot), ExprNode::Field(id)) => (*id, *slot, reverse(*op)),
                    _ => return None,
                };
                return Self::from_known(match &arena.params[slot.0 as usize] {
                    Scalar::I64(n) => KnownFilter::Signed(id, op, *n),
                    Scalar::U64(n) => KnownFilter::Unsigned(id, op, *n),
                    _ => return None,
                });
            }
            _ => return None,
        })
    }

    pub(super) fn seek(&self, rows: Rows<'_, T>) -> Option<usize> {
        let (field, comparison) = match self {
            Self::Flag(id, _) => (*id, Comparison::Flag),
            Self::Signed(id, _, op, n) => (*id, Comparison::Signed(*op, *n)),
            Self::Unsigned(id, _, op, n) => (*id, Comparison::Unsigned(*op, *n)),
            _ => return None,
        };
        T::visit_column(
            field,
            TestColumn {
                rows: Prefix(rows),
                comparison,
            },
        )
    }

    pub(super) fn select(&self, rows: Rows<'_, T>, active: u64) -> u64 {
        if active == 0 {
            return 0;
        }
        match self {
            Self::Const(true) => active,
            Self::Const(false) => 0,
            Self::Flag(_, f) => active & f(rows),
            Self::Signed(_, f, op, n) => active & f(rows, *op, *n),
            Self::Unsigned(_, f, op, n) => active & f(rows, *op, *n),
            Self::Not(e) => active ^ e.select(rows, active),
            Self::And(es) => es.iter().fold(active, |mask, e| e.select(rows, mask)),
            Self::Or(es) => es
                .iter()
                .fold(0, |mask, e| mask | e.select(rows, active ^ mask)),
        }
    }
}

fn reverse(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq | CmpOp::Ne => op,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct Points(i64);

    impl ColumnType for Points {
        const COL: crate::entity::ColType = crate::entity::ColType::I64;
        fn to_scalar(&self) -> Scalar {
            Scalar::I64(self.0)
        }
        fn from_scalar(s: Scalar) -> Self {
            Self(i64::from_scalar(s))
        }
        fn dup(&self) -> Self {
            *self
        }
    }

    #[test]
    fn custom_integer_columns_can_supply_only_scalar_access() {
        type Row = (Points, bool);
        let rows = [(Points(-4), true), (Points(5), false), (Points(-1), true)];
        let Some(Field::Signed(mask)) = Row::scan_field(FieldId(0)) else {
            panic!("expected a signed field");
        };
        let predicate = Predicate::Signed(FieldId(0), mask, CmpOp::Lt, 0);
        assert_eq!(predicate.seek(Rows::Values(&rows)), None);
        assert_eq!(predicate.select(Rows::Values(&rows), 0b111), 0b101);
    }
}
