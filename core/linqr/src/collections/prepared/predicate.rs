//! Bind field operations and current parameters to composable block predicates.
use super::block::{MatchRows, Prefix};
use super::Rows;
use crate::entity::{ColumnType, Queryable};
use crate::ir::{CmpOp, ExprId, ExprNode, FieldId, KnownExpr, PlanArena, Scalar};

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
    if nullable || !T::visit_column(FieldId(ID), HasNativeRead(col)) {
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
    Text(fn(&C) -> &str),
    Nullable(fn(&C) -> Option<Key<'_>>),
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

struct HasNativeRead(crate::entity::ColType);

impl<T: Queryable> ColumnVisitor<T> for HasNativeRead {
    type Out = bool;

    fn column<C: ColumnType>(self, _read: impl Fn(&T) -> &C) -> bool {
        use crate::entity::ColType;
        matches!(
            (self.0, C::SCAN_READ),
            (ColType::Bool, Some(NativeRead::Flag(_)))
                | (ColType::I64, Some(NativeRead::Signed(_)))
                | (ColType::U64, Some(NativeRead::Unsigned(_)))
        )
    }

    fn indirect(self, _: FieldId) -> bool {
        false
    }
}

#[inline]
fn field_mask<T: Queryable, const ID: u16>(rows: Rows<'_, T>, comparison: Comparison) -> u64 {
    T::visit_column(FieldId(ID), TestColumn { rows, comparison })
        .expect("the field was bound only after finding its matching native reader")
}

/// Borrow text from the entity. Only infallible direct readers can be bound.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key<'a> {
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Text(&'a str),
}

impl<C> NativeRead<C> {
    #[inline]
    pub(crate) fn key<'a>(&self, value: &'a C) -> Option<Key<'a>> {
        Some(match self {
            Self::Flag(f) => Key::Bool(f(value)),
            Self::Signed(f) => Key::Signed(f(value)),
            Self::Unsigned(f) => Key::Unsigned(f(value)),
            Self::Text(f) => Key::Text(f(value)),
            Self::Nullable(f) => return f(value),
        })
    }
}

struct Readable;
impl<T: Queryable> ColumnVisitor<T> for Readable {
    type Out = bool;
    fn indirect(self, _: FieldId) -> bool {
        false
    }
    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> bool {
        C::SCAN_READ.is_some()
    }
}

pub(super) enum TextMatch {
    StartsWith,
    EndsWith,
    Contains,
}

pub(super) enum Test {
    Pair(CmpOp, FieldId, bool),
    Null(bool),
    Text(String, TextMatch),
}

struct Inspect<'a, R>(R, &'a Test);
impl<T: Queryable, R: MatchRows<T>> ColumnVisitor<T> for Inspect<'_, R> {
    type Out = R::Output;
    fn indirect(self, _: FieldId) -> Self::Out {
        unreachable!("bound native field")
    }
    fn column<C: ColumnType>(self, read: impl Fn(&T) -> &C) -> Self::Out {
        let key = C::SCAN_READ.unwrap();
        match self.1 {
            Test::Null(is_null) => self.0.matching(|r| key.key(read(r)).is_none() == *is_null),
            Test::Text(pattern, kind) => self.0.matching(|r| match key.key(read(r)) {
                Some(Key::Text(text)) => match kind {
                    TextMatch::StartsWith => text.starts_with(pattern.as_str()),
                    TextMatch::EndsWith => text.ends_with(pattern.as_str()),
                    TextMatch::Contains => text.contains(pattern.as_str()),
                },
                _ => false,
            }),
            Test::Pair(op, other, nullable) => {
                // Erase one reader before resolving the other. A wide entity
                // requires linear code size instead of one loop per field pair.
                let compare = |left| T::visit_column(*other, Compare(self.0, left, *op, *nullable));
                match key {
                    NativeRead::Signed(f) => compare(Left::Signed(&|r| f(read(r)))),
                    NativeRead::Unsigned(f) => compare(Left::Unsigned(&|r| f(read(r)))),
                    _ => compare(Left::Other(&|r| key.key(read(r)))),
                }
            }
        }
    }
}

// Returning a tagged nullable value through a dynamic call is expensive.
// Direct integer readers can pass the native value in a register.
enum Left<'a, T> {
    Signed(&'a dyn Fn(&T) -> i64),
    Unsigned(&'a dyn Fn(&T) -> u64),
    Other(&'a dyn Fn(&T) -> Option<Key<'_>>),
}
struct Compare<'a, T, R>(R, Left<'a, T>, CmpOp, bool);
impl<T: Queryable, R: MatchRows<T>> ColumnVisitor<T> for Compare<'_, T, R> {
    type Out = R::Output;
    fn indirect(self, _: FieldId) -> Self::Out {
        unreachable!("bound native field")
    }
    fn column<C: ColumnType>(self, read: impl Fn(&T) -> &C) -> Self::Out {
        let key = C::SCAN_READ.unwrap();
        match (&self.1, &key) {
            (Left::Signed(a), NativeRead::Signed(b)) => {
                return self.0.compare_by(self.2, *a, |r| b(read(r)))
            }
            (Left::Unsigned(a), NativeRead::Unsigned(b)) => {
                return self.0.compare_by(self.2, *a, |r| b(read(r)))
            }
            _ => (),
        }
        self.0.matching(|r| {
            let a = match self.1 {
                Left::Signed(f) => Some(Key::Signed(f(r))),
                Left::Unsigned(f) => Some(Key::Unsigned(f(r))),
                Left::Other(f) => f(r),
            };
            let b = key.key(read(r));
            if !self.3 && (a.is_none() || b.is_none()) {
                return false;
            }
            match self.2 {
                CmpOp::Eq => a == b,
                CmpOp::Ne => a != b,
                CmpOp::Lt => a < b,
                CmpOp::Le => a <= b,
                CmpOp::Gt => a > b,
                CmpOp::Ge => a >= b,
            }
        })
    }
}

pub(super) enum Predicate<T> {
    Inspect(FieldId, Box<Test>),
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
    pub(super) fn from_known(filter: KnownExpr) -> Option<Self> {
        Some(match filter {
            KnownExpr::Field(id) => match T::scan_field(id)? {
                Field::Flag(mask) => Self::Flag(id, mask),
                _ => return None,
            },
            KnownExpr::Signed(id, op, n) => match T::scan_field(id)? {
                Field::Signed(mask) => Self::Signed(id, mask, op, n),
                _ => return None,
            },
            KnownExpr::Unsigned(id, op, n) => match T::scan_field(id)? {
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
            ExprNode::Field(id) => return Self::from_known(KnownExpr::Field(*id)),
            ExprNode::Not(e) => Self::Not(Box::new(Self::bind(arena, *e)?)),
            ExprNode::And(es) => Self::And(children(es)?),
            ExprNode::Or(es) => Self::Or(children(es)?),
            ExprNode::IsNull(x) | ExprNode::IsNotNull(x) => {
                let ExprNode::Field(f) = arena.node(*x) else {
                    return None;
                };
                if !T::visit_column(*f, Readable) {
                    return None;
                }
                Self::Inspect(
                    *f,
                    Box::new(Test::Null(matches!(arena.node(id), ExprNode::IsNull(_)))),
                )
            }
            ExprNode::StartsWith(x, slot)
            | ExprNode::EndsWith(x, slot)
            | ExprNode::Contains(x, slot) => {
                let ExprNode::Field(f) = arena.node(*x) else {
                    return None;
                };
                let Scalar::Str(s) = &arena.params[slot.0 as usize] else {
                    return None;
                };
                if !T::visit_column(*f, Readable) {
                    return None;
                }
                let kind = match arena.node(id) {
                    ExprNode::StartsWith(..) => TextMatch::StartsWith,
                    ExprNode::EndsWith(..) => TextMatch::EndsWith,
                    ExprNode::Contains(..) => TextMatch::Contains,
                    _ => unreachable!(),
                };
                Self::Inspect(*f, Box::new(Test::Text(s.clone(), kind)))
            }
            ExprNode::Cmp(_, l, r) | ExprNode::EqNullable(l, r) | ExprNode::NeNullable(l, r)
                if matches!(
                    (arena.node(*l), arena.node(*r)),
                    (ExprNode::Field(_), ExprNode::Field(_))
                ) =>
            {
                let (ExprNode::Field(a), ExprNode::Field(b)) = (arena.node(*l), arena.node(*r))
                else {
                    unreachable!()
                };
                if !T::visit_column(*a, Readable) || !T::visit_column(*b, Readable) {
                    return None;
                }
                let (op, nullable) = match arena.node(id) {
                    ExprNode::Cmp(op, ..) => (*op, false),
                    ExprNode::EqNullable(..) => (CmpOp::Eq, true),
                    _ => (CmpOp::Ne, true),
                };
                Self::Inspect(*a, Box::new(Test::Pair(op, *b, nullable)))
            }
            ExprNode::Cmp(op, l, r) => {
                let (id, slot, op) = match (arena.node(*l), arena.node(*r)) {
                    (ExprNode::Field(id), ExprNode::Param(slot)) => (*id, *slot, *op),
                    (ExprNode::Param(slot), ExprNode::Field(id)) => (*id, *slot, reverse(*op)),
                    _ => return None,
                };
                return Self::from_known(KnownExpr::integer(id, op, arena.param(slot))?);
            }
            _ => return None,
        })
    }

    pub(super) fn seek(&self, rows: Rows<'_, T>) -> Option<usize> {
        let (field, comparison) = match self {
            Self::Inspect(id, test) => {
                return Some(T::visit_column(*id, Inspect(Prefix(rows), test)))
            }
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
            Self::Inspect(id, test) => active & T::visit_column(*id, Inspect(rows, test)),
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
