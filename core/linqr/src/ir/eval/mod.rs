use super::*;
use crate::collections::prepared::{ColumnVisitor, Key, RowSelection};
use crate::entity::{ColType, ColumnType};
use std::borrow::Cow;

mod aggregate;
mod pipeline;

pub use aggregate::*;
pub use pipeline::*;

// ============================================================================
// Expression evaluator and the reference meaning of a plan
// ============================================================================

/// Evaluates expression `id` against a [`Queryable`] entity `row`.
pub fn eval_expr<R: Queryable>(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    row: &R,
) -> Result<Scalar, EvalError> {
    eval_fields(nodes, params, id, &|field| FieldValue::read(row, field))
}

/// Evaluates expression `id` using an infallible field reader closure.
pub fn eval_fields<'a>(
    nodes: &[TypedNode],
    params: &'a [Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> FieldValue<'a>,
) -> Result<Scalar, EvalError> {
    try_eval_fields(nodes, params, id, &|f| Ok(row(f)))
}

/// Resolve a field only when reached. A decoder can return a new value or
/// lend a cell that already exists. Only the final result must be owned.
pub fn try_eval_fields<'a, E: From<EvalError>>(
    nodes: &[TypedNode],
    params: &'a [Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Result<FieldValue<'a>, E>,
) -> Result<Scalar, E> {
    eval_row(nodes, params, id, row, None).map(FieldValue::into_owned)
}

/// Evaluates a post-grouping expression `id` against group `slots` of `generation`.
pub fn eval_group_row(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    generation: u16,
    slots: &[Scalar],
) -> Result<Scalar, EvalError> {
    eval_row(
        nodes,
        params,
        id,
        &|_| unreachable!("base field after grouping"),
        Some((generation, slots)),
    )
    .map(FieldValue::into_owned)
}

impl ExprNode {
    pub(crate) fn matches_text(&self, text: &str, pattern: &str) -> bool {
        match self {
            Self::StartsWith(..) => text.starts_with(pattern),
            Self::EndsWith(..) => text.ends_with(pattern),
            Self::Contains(..) => text.contains(pattern),
            Self::Matches(_, _, separator) => crate::pattern::matches(text, pattern, *separator),
            _ => unreachable!(),
        }
    }
}

/// A single expression input. A reader may lend a native slice, lend
/// a scalar or transfer a decoded value. All three compare and hash alike.
/// The catch-all variant is closed to construction outside this crate so
/// text and bytes cannot bypass normalization.
///
/// ```compile_fail
/// use linqr::ir::{FieldValue, Scalar};
/// let value = FieldValue::Cell(std::borrow::Cow::Owned(Scalar::Str("x".into())));
/// ```
#[derive(Debug, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum FieldValue<'a> {
    /// Borrowed or owned UTF-8 text value.
    Text(Cow<'a, str>),
    /// Borrowed or owned raw byte-string value.
    Bytes(Cow<'a, [u8]>),
    /// Any non-text, non-bytes [`Scalar`] value (including `Null`).
    #[non_exhaustive]
    Cell(Cow<'a, Scalar>),
}

impl<'a> FieldValue<'a> {
    /// Reads `field` from `row`, borrowing native text or byte slices when possible.
    pub fn read<T: Queryable>(row: &'a T, field: FieldId) -> Self {
        T::visit_column(field, Read(row))
    }

    /// Wraps a borrowed [`Scalar`] as a normalized [`FieldValue`].
    pub fn borrowed(value: &'a Scalar) -> Self {
        Self::cell(Cow::Borrowed(value))
    }

    fn cell(value: Cow<'a, Scalar>) -> Self {
        match value {
            Cow::Borrowed(Scalar::Str(s)) => Self::Text(Cow::Borrowed(s)),
            Cow::Owned(Scalar::Str(s)) => Self::Text(Cow::Owned(s)),
            Cow::Borrowed(Scalar::Bytes(b)) => Self::Bytes(Cow::Borrowed(b)),
            Cow::Owned(Scalar::Bytes(b)) => Self::Bytes(Cow::Owned(b)),
            other => Self::Cell(other),
        }
    }

    /// Wraps an owned [`Scalar`] as a normalized [`FieldValue`].
    pub fn owned(value: Scalar) -> Self {
        Self::cell(Cow::Owned(value))
    }

    // Boolean, arithmetic and vector operators have non-text operands.
    fn scalar(&self) -> &Scalar {
        match self {
            Self::Cell(v) => v,
            _ => unreachable!("slice in arithmetic, Boolean or vector operation"),
        }
    }

    /// Validates that `self` is a legal value (rejecting non-finite floats and invalid scalars).
    pub fn checked(self) -> Result<Self, EvalError> {
        if let Self::Cell(value) = &self {
            value.validate()?;
        }
        Ok(self)
    }

    /// Converts `self` into an owned [`Scalar`].
    pub fn into_owned(self) -> Scalar {
        match self {
            Self::Text(s) => Scalar::Str(s.into_owned()),
            Self::Bytes(b) => Scalar::Bytes(b.into_owned()),
            Self::Cell(v) => v.into_owned(),
        }
    }

    /// Returns `true` if `self` represents [`Scalar::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Cell(v) if **v == Scalar::Null)
    }
}

pub(super) struct Read<'a, T>(&'a T);
impl<'a, T: Queryable> ColumnVisitor<T> for Read<'a, T> {
    type Out = FieldValue<'a>;
    fn indirect(self, field: FieldId) -> Self::Out {
        FieldValue::owned(self.0.field_scalar(field))
    }
    fn column<C: ColumnType>(self, read: impl Fn(&T) -> &C) -> Self::Out {
        let value = read(self.0);
        if matches!(C::COL, ColType::Text | ColType::Bytes)
            && !C::VALIDATES
            && let Some(reader) = C::SCAN_READ
        {
            match reader.key(value) {
                Some(Key::Text(text)) => return FieldValue::Text(Cow::Borrowed(text)),
                Some(Key::Bytes(bytes)) => return FieldValue::Bytes(Cow::Borrowed(bytes)),
                None => return FieldValue::owned(Scalar::Null),
                _ => {}
            }
        }
        FieldValue::owned(value.to_scalar())
    }
}

pub(super) fn eval_row<'a, E: From<EvalError>>(
    nodes: &[TypedNode],
    params: &'a [Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Result<FieldValue<'a>, E>,
    group: Option<(u16, &'a [Scalar])>,
) -> Result<FieldValue<'a>, E> {
    let mut elem_stack = Vec::new();
    eval_row_with_elems(nodes, params, id, row, group, &mut elem_stack)
}

fn eval_row_with_elems<'a, E: From<EvalError>>(
    nodes: &[TypedNode],
    params: &'a [Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Result<FieldValue<'a>, E>,
    group: Option<(u16, &'a [Scalar])>,
    elem_stack: &mut Vec<Scalar>,
) -> Result<FieldValue<'a>, E> {
    macro_rules! rec {
        ($child:expr) => {
            eval_row_with_elems(nodes, params, $child, row, group, elem_stack)
        };
    }
    let param = |pid: ParamId| {
        let value = &params[usize::from(pid.0)];
        value.validate()?;
        Ok::<_, EvalError>(value)
    };
    let op = &nodes[usize::from(id.0)].op;
    Ok(FieldValue::owned(match op {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => return Ok(row(*fid)?.checked()?),
        ExprNode::GroupSlot {
            generation, slot, ..
        } => {
            let (g, slots) = group.expect("group slot before grouping");
            debug_assert_eq!(g, *generation);
            return Ok(FieldValue::borrowed(&slots[usize::from(*slot)]).checked()?);
        }
        ExprNode::ArrayElem { depth, .. } => {
            let val = elem_stack
                .get(usize::from(*depth))
                .expect("array element referenced outside quantifier")
                .clone();
            val.validate()?;
            val
        }
        ExprNode::Param(pid) => return Ok(FieldValue::borrowed(param(*pid)?)),
        ExprNode::Not(x) => match rec!(*x)?.scalar() {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) | ExprNode::Or(items) => {
            let stop = matches!(op, ExprNode::Or(_));
            for &c in items {
                if *rec!(c)?.scalar() == Scalar::Bool(stop) {
                    return Ok(FieldValue::owned(Scalar::Bool(stop)));
                }
            }
            Scalar::Bool(!stop)
        }
        ExprNode::Cmp(op, l, r) => {
            let lv = rec!(*l)?;
            let rv = rec!(*r)?;
            if lv.is_null() || rv.is_null() {
                return Ok(FieldValue::owned(Scalar::Bool(false)));
            }
            let ord = || match (&lv, &rv) {
                (FieldValue::Text(l), FieldValue::Text(r)) => Some(l.cmp(r)),
                (FieldValue::Bytes(l), FieldValue::Bytes(r)) => Some(l.cmp(r)),
                (FieldValue::Cell(l), FieldValue::Cell(r)) => cmp_non_null(l, r),
                _ => None,
            };
            let res = match op {
                CmpOp::Eq => lv == rv,
                CmpOp::Ne => lv != rv,
                CmpOp::Lt => ord() == Some(Ordering::Less),
                CmpOp::Le => matches!(ord(), Some(Ordering::Less | Ordering::Equal)),
                CmpOp::Gt => ord() == Some(Ordering::Greater),
                CmpOp::Ge => matches!(ord(), Some(Ordering::Greater | Ordering::Equal)),
            };
            Scalar::Bool(res)
        }
        ExprNode::Arith(op, l, r) => {
            let lv = rec!(*l)?;
            let rv = rec!(*r)?;
            match (lv.scalar(), rv.scalar()) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::I64(a), Scalar::I64(b)) => Scalar::I64(op.checked(*a, *b)?),
                (Scalar::U64(a), Scalar::U64(b)) => Scalar::U64(op.checked_u64(*a, *b)?),
                (Scalar::F64(a), Scalar::F64(b)) => Scalar::F64(Real(op.checked_f64(a.0, b.0)?)),
                (Scalar::Decimal(a), Scalar::Decimal(b)) => {
                    Scalar::Decimal(op.checked_decimal(*a, *b)?)
                }
                (Scalar::Duration(a), Scalar::Duration(b)) => Scalar::Duration(op.checked(*a, *b)?),
                (Scalar::Timestamp(a), Scalar::Duration(b)) => {
                    Scalar::Timestamp(op.checked(*a, *b)?)
                }
                (Scalar::Duration(a), Scalar::Timestamp(b)) => {
                    Scalar::Timestamp(op.checked(*a, *b)?)
                }
                (Scalar::Timestamp(a), Scalar::Timestamp(b)) => {
                    Scalar::Duration(op.checked(*a, *b)?)
                }
                _ => unreachable!(),
            }
        }
        ExprNode::IsNull(x) => Scalar::Bool(rec!(*x)?.is_null()),
        ExprNode::IsNotNull(x) => Scalar::Bool(!rec!(*x)?.is_null()),
        ExprNode::EqNullable(l, r) => Scalar::Bool(rec!(*l)? == rec!(*r)?),
        ExprNode::NeNullable(l, r) => Scalar::Bool(rec!(*l)? != rec!(*r)?),
        ExprNode::Coalesce(l, r) => {
            let v = rec!(*l)?;
            return if v.is_null() { rec!(*r) } else { Ok(v) };
        }
        ExprNode::Trim(x) => {
            return Ok(match rec!(*x)? {
                FieldValue::Text(Cow::Borrowed(text)) => {
                    FieldValue::Text(Cow::Borrowed(text.trim()))
                }
                FieldValue::Text(Cow::Owned(mut text)) => {
                    text.truncate(text.trim_end().len());
                    text.drain(..text.len() - text.trim_start().len());
                    FieldValue::Text(Cow::Owned(text))
                }
                null => null,
            });
        }
        ExprNode::Lower(x) | ExprNode::Upper(x) | ExprNode::ByteLen(x) | ExprNode::CharCount(x) => {
            let FieldValue::Text(s) = rec!(*x)? else {
                return Ok(FieldValue::owned(Scalar::Null));
            };
            match op {
                ExprNode::Lower(_) => Scalar::Str(s.to_lowercase()),
                ExprNode::Upper(_) => Scalar::Str(s.to_uppercase()),
                ExprNode::ByteLen(_) => Scalar::U64(s.len() as u64),
                ExprNode::CharCount(_) => Scalar::U64(s.chars().count() as u64),
                _ => unreachable!(),
            }
        }
        ExprNode::StartsWith(t, pid)
        | ExprNode::EndsWith(t, pid)
        | ExprNode::Contains(t, pid)
        | ExprNode::Matches(t, pid, _) => {
            let pattern = param(*pid)?;
            Scalar::Bool(match (rec!(*t)?, pattern) {
                (FieldValue::Text(s), Scalar::Str(p)) => op.matches_text(&s, p),
                _ => false,
            })
        }
        ExprNode::InSet(value, pid) => {
            let actual = rec!(*value)?;
            let Scalar::List(items) = param(*pid)? else {
                unreachable!()
            };
            Scalar::Bool(
                items
                    .iter()
                    .any(|item| actual == FieldValue::borrowed(item)),
            )
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                if *rec!(c)?.scalar() == Scalar::Bool(true) {
                    return rec!(v);
                }
            }
            return rec!(*else_expr);
        }
        ExprNode::VectorDistance { metric, lhs, rhs } => {
            let lv = rec!(*lhs)?;
            let rv = rec!(*rhs)?;
            match (lv.scalar(), rv.scalar()) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::Vector(a), Scalar::Vector(b)) => {
                    let dist = crate::value::vector_distance(*metric, a, b)?;
                    Scalar::F64(Real(if dist == 0.0 { 0.0 } else { dist }))
                }
                _ => unreachable!("vector distance expects equal-dimension Vector scalars"),
            }
        }
        ExprNode::ArrayLen(arr) => match rec!(*arr)?.scalar() {
            Scalar::Null => Scalar::Null,
            Scalar::Array(items) => Scalar::U64(items.len() as u64),
            _ => unreachable!("array_len expects an Array scalar"),
        },
        ExprNode::ArrayContains(arr, target) => {
            let av = rec!(*arr)?;
            let tv = rec!(*target)?;
            match av.scalar() {
                Scalar::Null => Scalar::Bool(false),
                Scalar::Array(items) => {
                    if tv.is_null() {
                        Scalar::Bool(false)
                    } else {
                        Scalar::Bool(items.iter().any(|item| tv == FieldValue::borrowed(item)))
                    }
                }
                _ => unreachable!("array_contains expects an Array scalar"),
            }
        }
        ExprNode::ArrayAny { array, pred, .. } => {
            let av = rec!(*array)?;
            match av.into_owned() {
                Scalar::Null => Scalar::Bool(false),
                Scalar::Array(items) => {
                    let mut found = false;
                    for item in items {
                        elem_stack.push(item);
                        let res = eval_row_with_elems(nodes, params, *pred, row, group, elem_stack);
                        elem_stack.pop();
                        if *res?.scalar() == Scalar::Bool(true) {
                            found = true;
                            break;
                        }
                    }
                    Scalar::Bool(found)
                }
                _ => unreachable!("array_any expects an Array scalar"),
            }
        }
        ExprNode::ArrayAll { array, pred, .. } => {
            let av = rec!(*array)?;
            match av.into_owned() {
                Scalar::Null => Scalar::Bool(false),
                Scalar::Array(items) => {
                    let mut all_ok = true;
                    for item in items {
                        elem_stack.push(item);
                        let res = eval_row_with_elems(nodes, params, *pred, row, group, elem_stack);
                        elem_stack.pop();
                        if *res?.scalar() != Scalar::Bool(true) {
                            all_ok = false;
                            break;
                        }
                    }
                    Scalar::Bool(all_ok)
                }
                _ => unreachable!("array_all expects an Array scalar"),
            }
        }
    }))
}
