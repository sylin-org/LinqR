use super::*;
use crate::collections::prepared::{ColumnVisitor, Key, RowSelection};
use crate::entity::{ColType, ColumnType};
use std::borrow::Cow;

// ============================================================================
// Expression evaluator and the reference meaning of a plan
// ============================================================================

pub fn eval_expr<R: Queryable>(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    row: &R,
) -> Result<Scalar, EvalError> {
    eval_fields(nodes, params, id, &|field| FieldValue::read(row, field))
}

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
    Text(Cow<'a, str>),
    Bytes(Cow<'a, [u8]>),
    #[non_exhaustive]
    Cell(Cow<'a, Scalar>),
}

impl<'a> FieldValue<'a> {
    pub fn read<T: Queryable>(row: &'a T, field: FieldId) -> Self {
        T::visit_column(field, Read(row))
    }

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

    pub fn checked(self) -> Result<Self, EvalError> {
        if let Self::Cell(value) = &self {
            value.validate()?;
        }
        Ok(self)
    }

    pub fn into_owned(self) -> Scalar {
        match self {
            Self::Text(s) => Scalar::Str(s.into_owned()),
            Self::Bytes(b) => Scalar::Bytes(b.into_owned()),
            Self::Cell(v) => v.into_owned(),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Cell(v) if **v == Scalar::Null)
    }
}

struct Read<'a, T>(&'a T);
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

fn eval_row<'a, E: From<EvalError>>(
    nodes: &[TypedNode],
    params: &'a [Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Result<FieldValue<'a>, E>,
    group: Option<(u16, &'a [Scalar])>,
) -> Result<FieldValue<'a>, E> {
    let rec = |child| eval_row(nodes, params, child, row, group);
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
        ExprNode::Param(pid) => return Ok(FieldValue::borrowed(param(*pid)?)),
        ExprNode::Not(x) => match rec(*x)?.scalar() {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) | ExprNode::Or(items) => {
            let stop = matches!(op, ExprNode::Or(_));
            for &c in items {
                if *rec(c)?.scalar() == Scalar::Bool(stop) {
                    return Ok(FieldValue::owned(Scalar::Bool(stop)));
                }
            }
            Scalar::Bool(!stop)
        }
        ExprNode::Cmp(op, l, r) => {
            let lv = rec(*l)?;
            let rv = rec(*r)?;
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
            let lv = rec(*l)?;
            let rv = rec(*r)?;
            match (lv.scalar(), rv.scalar()) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::I64(a), Scalar::I64(b)) => Scalar::I64(op.checked(*a, *b)?),
                (Scalar::U64(a), Scalar::U64(b)) => Scalar::U64(op.checked_u64(*a, *b)?),
                (Scalar::F64(a), Scalar::F64(b)) => Scalar::F64(Real(op.checked_f64(a.0, b.0)?)),
                (Scalar::Decimal(a), Scalar::Decimal(b)) => {
                    Scalar::Decimal(op.checked_decimal(*a, *b)?)
                }
                _ => unreachable!(),
            }
        }
        ExprNode::IsNull(x) => Scalar::Bool(rec(*x)?.is_null()),
        ExprNode::IsNotNull(x) => Scalar::Bool(!rec(*x)?.is_null()),
        ExprNode::EqNullable(l, r) => Scalar::Bool(rec(*l)? == rec(*r)?),
        ExprNode::NeNullable(l, r) => Scalar::Bool(rec(*l)? != rec(*r)?),
        ExprNode::Coalesce(l, r) => {
            let v = rec(*l)?;
            return if v.is_null() { rec(*r) } else { Ok(v) };
        }
        ExprNode::Trim(x) => {
            return Ok(match rec(*x)? {
                FieldValue::Text(Cow::Borrowed(text)) => FieldValue::Text(Cow::Borrowed(text.trim())),
                FieldValue::Text(Cow::Owned(mut text)) => {
                    text.truncate(text.trim_end().len());
                    text.drain(..text.len() - text.trim_start().len());
                    FieldValue::Text(Cow::Owned(text))
                }
                null => null,
            });
        }
        ExprNode::Lower(x) | ExprNode::Upper(x) | ExprNode::ByteLen(x) | ExprNode::CharCount(x) => {
            let FieldValue::Text(s) = rec(*x)? else {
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
            Scalar::Bool(match (rec(*t)?, pattern) {
                (FieldValue::Text(s), Scalar::Str(p)) => op.matches_text(&s, p),
                _ => false,
            })
        }
        ExprNode::InSet(value, pid) => {
            let actual = rec(*value)?;
            let Scalar::List(items) = param(*pid)? else {
                unreachable!()
            };
            Scalar::Bool(items.iter().any(|item| actual == FieldValue::borrowed(item)))
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                if *rec(c)?.scalar() == Scalar::Bool(true) {
                    return rec(v);
                }
            }
            return rec(*else_expr);
        }
        ExprNode::VectorDistance { metric, lhs, rhs } => {
            let lv = rec(*lhs)?;
            let rv = rec(*rhs)?;
            match (lv.scalar(), rv.scalar()) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::Vector(a), Scalar::Vector(b)) => {
                    let dist = crate::value::vector_distance(*metric, a, b)?;
                    Scalar::F64(Real(if dist == 0.0 { 0.0 } else { dist }))
                }
                _ => unreachable!("vector distance expects equal-dimension Vector scalars"),
            }
        }
    }))
}

/// The characters accepted by Rust's Unicode whitespace predicate. Native
/// implementations with configurable trim sets use this same alphabet.
pub const TRIM_WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";

/// Integer inputs are summed before any conversion to floating point. For real
/// inputs keep a running mean in case even a finite mean has an infinite sum.
#[derive(Clone, Debug, Default)]
pub struct Mean {
    count: u64,
    // A selector has one numeric domain. Integer inputs never enter the real sum.
    integers: i128,
    sum: f64,
    running: f64,
}

impl Mean {
    pub(crate) fn push(&mut self, value: Scalar) -> Result<(), EvalError> {
        self.push_repeated(value, 1)
    }

    fn push_repeated(&mut self, value: Scalar, copies: u64) -> Result<(), EvalError> {
        let add = match value {
            Scalar::Null => return Ok(()),
            Scalar::I64(n) => i128::from(n),
            Scalar::U64(n) => i128::from(n),
            Scalar::F64(Real(v)) => return self.push_real(v, copies),
            Scalar::Decimal(d) => return self.push_real(d.to_f64_lossy(), copies),
            other => panic!("expected numeric scalar, got {:?}", other.kind()),
        };
        self.integers = add_copies(self.integers, add, copies)?;
        self.count = self
            .count
            .checked_add(copies)
            .ok_or(EvalError::ArithmeticOverflow)?;
        Ok(())
    }

    fn push_real(&mut self, v: f64, copies: u64) -> Result<(), EvalError> {
        if !v.is_finite() {
            return Err(EvalError::NonFiniteFloat);
        }
        for _ in 0..copies {
            self.count = self
                .count
                .checked_add(1)
                .ok_or(EvalError::ArithmeticOverflow)?;
            let n = self.count as f64;
            self.sum += v;
            self.running += v / n - self.running / n;
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Option<f64> {
        (self.count != 0).then(|| {
            if self.sum.is_finite() {
                (self.integers as f64 + self.sum) / self.count as f64
            } else {
                self.running
            }
        })
    }
}

fn add_copies(total: i128, value: i128, copies: u64) -> Result<i128, EvalError> {
    value
        .checked_mul(i128::from(copies))
        .and_then(|delta| total.checked_add(delta))
        .ok_or(EvalError::ArithmeticOverflow)
}

/// Shared reference accumulator for [`AggregateOp`] across collections, streams, and reference evaluators.
#[derive(Clone, Debug)]
pub enum AggregateAcc {
    Invalid(EvalError),
    Count(u64),
    SumI64(i128),
    SumU64(u128),
    SumF64(f64),
    SumDecimal(crate::value::Decimal),
    Min(Option<Scalar>),
    Max(Option<Scalar>),
    Avg(Mean),
}

impl AggregateAcc {
    /// Consume a single selected row in output order, then step the measures.
    #[doc(hidden)]
    pub fn step_row<E: From<EvalError>>(
        accs: &mut [Self],
        ops: &[AggregateOp],
        checks: impl Iterator<Item = ExprId>,
        read: impl Fn(ExprId) -> Result<Scalar, E>,
    ) -> Result<(), E> {
        Self::step_run(accs, ops, checks, 1, read)
    }

    /// Consume consecutive rows with identical checks and operands. Every
    /// expression on the first row precedes overflow on any later copy.
    #[doc(hidden)]
    pub fn step_run<E: From<EvalError>>(
        accs: &mut [Self],
        ops: &[AggregateOp],
        checks: impl Iterator<Item = ExprId>,
        copies: u64,
        read: impl Fn(ExprId) -> Result<Scalar, E>,
    ) -> Result<(), E> {
        if copies == 0 {
            return Ok(());
        }
        for id in checks {
            read(id)?;
        }
        // Only a repeated, multi-measure row needs to hold numeric operands
        // while the remaining first-row expressions are checked.
        let mut rest = Vec::new();
        for (acc, op) in accs.iter_mut().zip(ops) {
            let value = match op.expr() {
                Some(id) => read(id)?,
                None => Scalar::Null,
            };
            if copies == 1 || ops.len() == 1 || matches!(acc, Self::Min(_) | Self::Max(_)) {
                acc.step_copies(value, copies)?;
            } else {
                acc.step_scalar(value.clone())?;
                rest.push((acc, value));
            }
        }
        for (acc, value) in rest {
            acc.step_copies(value, copies - 1)?;
        }
        Ok(())
    }

    pub fn from_op(op: AggregateOp) -> Self {
        match op {
            AggregateOp::Count => Self::Count(0),
            AggregateOp::Sum { total: ValueKind::I64, .. } => Self::SumI64(0),
            AggregateOp::Sum { total: ValueKind::U64, .. } => Self::SumU64(0),
            AggregateOp::Sum { total: ValueKind::F64, .. } => Self::SumF64(0.0),
            AggregateOp::Sum { total: ValueKind::Decimal, .. } => {
                Self::SumDecimal(crate::value::Decimal::ZERO)
            }
            AggregateOp::Sum { total, .. } => Self::Invalid(EvalError::InvalidValue(
                crate::entity::EncodeError::new(format!("unsupported sum total kind: {total:?}")),
            )),
            AggregateOp::Min { .. } => Self::Min(None),
            AggregateOp::Max { .. } => Self::Max(None),
            AggregateOp::Avg { .. } => Self::Avg(Mean::default()),
        }
    }

    #[inline]
    pub fn step_scalar(&mut self, value: Scalar) -> Result<(), EvalError> {
        self.step_copies(value, 1)
    }

    #[inline]
    fn step_copies(&mut self, value: Scalar, copies: u64) -> Result<(), EvalError> {
        if let Self::Count(n) = self {
            *n = n.checked_add(copies).ok_or(EvalError::ArithmeticOverflow)?;
            return Ok(());
        }
        value.validate()?;
        if value == Scalar::Null {
            return Ok(());
        }
        match self {
            Self::Invalid(err) => return Err(err.clone()),
            Self::Count(_) => unreachable!(),
            Self::SumI64(acc) => {
                let addend = match value {
                    Scalar::I64(v) => i128::from(v),
                    Scalar::U64(v) => i128::from(v),
                    other => panic!("expected integer scalar, got {:?}", other.kind()),
                };
                *acc = add_copies(*acc, addend, copies)?;
            }
            Self::SumU64(acc) => {
                let addend = match value {
                    Scalar::U64(v) => u128::from(v),
                    Scalar::I64(v) => {
                        u128::try_from(v).map_err(|_| EvalError::ArithmeticOverflow)?
                    }
                    other => panic!("expected unsigned integer scalar, got {:?}", other.kind()),
                };
                *acc = acc
                    .checked_add(addend * u128::from(copies))
                    .ok_or(EvalError::ArithmeticOverflow)?;
            }
            Self::SumF64(acc) => {
                let Scalar::F64(v) = value else {
                    panic!("expected float scalar, got {:?}", value.kind());
                };
                for _ in 0..copies {
                    let next = *acc + v.0;
                    if !next.is_finite() {
                        return Err(EvalError::ArithmeticOverflow);
                    }
                    *acc = next;
                }
            }
            Self::SumDecimal(acc) => {
                let Scalar::Decimal(v) = value else {
                    panic!("expected decimal scalar, got {:?}", value.kind());
                };
                for _ in 0..copies {
                    *acc = acc.checked_add(v).ok_or(EvalError::ArithmeticOverflow)?;
                }
            }
            Self::Min(best) => {
                if best.as_ref().is_none_or(|b| value < *b) {
                    *best = Some(value);
                }
            }
            Self::Max(best) => {
                if best.as_ref().is_none_or(|b| value > *b) {
                    *best = Some(value);
                }
            }
            Self::Avg(mean) => mean.push_repeated(value, copies)?,
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Scalar, EvalError> {
        Ok(match self {
            Self::Invalid(err) => return Err(err),
            Self::Count(n) => Scalar::U64(n),
            Self::SumI64(n) => {
                Scalar::I64(i64::try_from(n).map_err(|_| EvalError::ArithmeticOverflow)?)
            }
            Self::SumU64(n) => {
                Scalar::U64(u64::try_from(n).map_err(|_| EvalError::ArithmeticOverflow)?)
            }
            Self::SumF64(v) => Scalar::F64(Real(v)),
            Self::SumDecimal(d) => Scalar::Decimal(d),
            Self::Min(best) | Self::Max(best) => best.unwrap_or(Scalar::Null),
            Self::Avg(mean) => mean.finish().map_or(Scalar::Null, |v| Scalar::F64(Real(v))),
        })
    }
}

/// Encounter-order partitioner and accumulator for [`GroupSpec`].
pub struct GroupFold<'a> {
    nodes: &'a [TypedNode],
    params: &'a [Scalar],
    spec: &'a GroupSpec,
    agg_ops: Vec<AggregateOp>,
    key: Vec<Scalar>,
    index: HashMap<Vec<Scalar>, usize>,
    groups: Vec<Vec<AggregateAcc>>,
}

impl<'a> GroupFold<'a> {
    pub fn new(nodes: &'a [TypedNode], params: &'a [Scalar], spec: &'a GroupSpec) -> Self {
        let agg_ops = spec.aggregates().collect();
        Self {
            nodes,
            params,
            spec,
            agg_ops,
            key: Vec::with_capacity(spec.keys.len()),
            index: HashMap::new(),
            groups: Vec::new(),
        }
    }

    pub fn observe_entity<R: Queryable>(&mut self, row: &R) -> Result<(), EvalError> {
        let (nodes, params) = (self.nodes, self.params);
        self.observe_by(|id| eval_expr(nodes, params, id, row))
    }

    /// Evaluate keys and measures against the same input as the surrounding scan.
    pub fn observe_by<E: From<EvalError>>(
        &mut self,
        eval: impl Fn(ExprId) -> Result<Scalar, E>,
    ) -> Result<(), E> {
        self.observe_run(1, eval)
    }

    /// Consecutive members with identical keys and measure operands.
    #[doc(hidden)]
    pub fn observe_run<E: From<EvalError>>(
        &mut self,
        copies: u64,
        eval: impl Fn(ExprId) -> Result<Scalar, E>,
    ) -> Result<(), E> {
        if copies == 0 {
            return Ok(());
        }
        // Only a new group takes ownership of the lookup buffer.
        let key = &mut self.key;
        key.clear();
        for &k_id in &self.spec.keys {
            key.push(eval(k_id)?);
        }
        let at = match self.index.get(key.as_slice()) {
            Some(&at) => at,
            None => {
                let accs = self
                    .agg_ops
                    .iter()
                    .copied()
                    .map(AggregateAcc::from_op)
                    .collect();
                let idx = self.groups.len();
                self.index.insert(std::mem::take(key), idx);
                self.groups.push(accs);
                idx
            }
        };
        AggregateAcc::step_run(
            &mut self.groups[at],
            &self.agg_ops,
            std::iter::empty(),
            copies,
            eval,
        )
    }

    pub fn finish(self) -> Result<Vec<Vec<Scalar>>, EvalError> {
        // The index owns each key once. Its insertion position is also the
        // output position, including when finishing an aggregate can fail.
        let mut rows = vec![Vec::new(); self.groups.len()];
        for (key, at) in self.index {
            rows[at] = key;
        }
        let slots = &self.spec.slots;
        let key = |slot: GroupSlot| match slot {
            GroupSlot::Key(i) => Some(i),
            GroupSlot::Aggregate(_) => None,
        };
        let mut output = RowOutput::default();
        for (row, accs) in rows.iter_mut().zip(self.groups) {
            let mut accs = accs.into_iter();
            output.assemble(row, slots, key, |_, _| {
                accs.next().expect("matching aggregate slot").finish()
            })?;
        }
        Ok(rows)
    }
}

pub(crate) fn scalar_value(
    arena: &PlanArena,
    generation: Option<u16>,
    row: &[Scalar],
    id: ExprId,
) -> Result<Scalar, EvalError> {
    eval_scalar_row(&arena.nodes, &arena.params, generation, row, id)
}

fn eval_scalar_row(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: Option<u16>,
    row: &[Scalar],
    id: ExprId,
) -> Result<Scalar, EvalError> {
    match generation {
        Some(g) => eval_group_row(nodes, params, id, g, row),
        None => eval_fields(nodes, params, id, &|f| {
            FieldValue::borrowed(&row[usize::from(f.0)])
        }),
    }
}

impl RowSelection<ExprId> {
    pub(crate) fn for_stages(stages: &[LogicalStage]) -> Self {
        let mut selection = Self::default();
        for stage in stages {
            match stage {
                LogicalStage::Filter(id) => selection.filter(*id),
                LogicalStage::Skip(n) => selection.skip(*n),
                LogicalStage::Take(n) => selection.take(*n),
                _ => unreachable!("a selection ends before a sort or group"),
            }
        }
        selection
    }
}

/// Joined fields and completed groups differ only in how their slots are read.
pub(crate) fn select_scalar_rows(
    arena: &PlanArena,
    mut stages: &[LogicalStage],
    mut generation: Option<u16>,
    mut rows: Vec<Vec<Scalar>>,
    limit: usize,
) -> Result<(Option<u16>, Vec<Vec<Scalar>>), EvalError> {
    loop {
        let end = stages
            .iter()
            .position(LogicalStage::is_barrier)
            .unwrap_or(stages.len());
        let mut selection = RowSelection::for_stages(&stages[..end]);
        if end == stages.len() && limit != usize::MAX {
            selection.take(limit);
        }
        let value = |id, row: &Vec<Scalar>| scalar_value(arena, generation, row, id);
        selection.retain(&mut rows, |id, row| {
            value(*id, row).map(|v| v == Scalar::Bool(true))
        })?;
        let Some(stage) = stages.get(end) else {
            return Ok((generation, rows));
        };
        match stage {
            LogicalStage::Sort(keys) => sort_by_keys(&mut rows, keys, value)?,
            LogicalStage::Group(spec) => {
                let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
                for row in rows {
                    fold.observe_by(|id| value(id, &row))?;
                }
                rows = fold.finish()?;
                generation = Some(spec.generation);
            }
            _ => unreachable!(),
        }
        stages = &stages[end + 1..];
    }
}

impl LogicalStage {
    pub(crate) fn is_barrier(&self) -> bool {
        matches!(self, Self::Sort(_) | Self::Group(_))
    }
}

// Every expression sees the original row, even when an earlier output
// returns one of its operands. Reuse the emptied input for the next result.
#[derive(Default)]
struct RowOutput {
    last: Vec<usize>,
    values: Vec<Scalar>,
}

impl RowOutput {
    fn assemble<K: Copy>(
        &mut self,
        row: &mut Vec<Scalar>,
        slots: &[K],
        source: impl Fn(K) -> Option<usize>,
        mut compute: impl FnMut(K, &[Scalar]) -> Result<Scalar, EvalError>,
    ) -> Result<(), EvalError> {
        let width = row.len();
        // A prefix or the existing keys followed by measures already has its final order.
        if slots
            .iter()
            .enumerate()
            .all(|(i, &k)| source(k) == (i < width).then_some(i))
        {
            for v in row.iter().take(slots.len()) {
                v.validate()?;
            }
            row.truncate(slots.len());
            for &k in slots.iter().skip(width) {
                row.push(compute(k, &row[..width])?);
            }
            return Ok(());
        }

        let Self { last, values: out } = self;
        last.resize(width, 0);
        out.clear();
        out.reserve_exact(slots.len());
        for (i, &k) in slots.iter().enumerate() {
            if let Some(from) = source(k) {
                row[from].validate()?;
                last[from] = i;
                out.push(Scalar::Null);
            } else {
                out.push(compute(k, row)?);
            }
        }
        for (i, &k) in slots.iter().enumerate() {
            if let Some(from) = source(k) {
                out[i] = if last[from] == i {
                    std::mem::replace(&mut row[from], Scalar::Null)
                } else {
                    row[from].clone()
                };
            }
        }
        std::mem::swap(row, out);
        Ok(())
    }
}

/// The same slot layout serves a whole batch. All expressions still run per row.
pub(crate) fn projector<'a>(
    nodes: &'a [TypedNode],
    params: &'a [Scalar],
    generation: Option<u16>,
    ids: &'a [ExprId],
) -> impl FnMut(&mut Vec<Scalar>) -> Result<(), EvalError> + 'a {
    let mut output = RowOutput::default();
    let source = move |id: ExprId| match nodes[usize::from(id.0)].op {
        ExprNode::Field(f) if generation.is_none() => Some(usize::from(f.0)),
        ExprNode::GroupSlot {
            generation: g,
            slot,
            ..
        } if Some(g) == generation => Some(usize::from(slot)),
        _ => None,
    };
    move |row| {
        output.assemble(row, ids, source, |id, row| {
            eval_scalar_row(nodes, params, generation, row, id)
        })
    }
}

pub fn project_group_rows(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    mut rows: Vec<Vec<Scalar>>,
    projections: &[ExprId],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    if !projections.is_empty() {
        rows.iter_mut()
            .try_for_each(projector(nodes, params, Some(generation), projections))?;
    }
    Ok(rows)
}

fn cmp_non_null(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::I64(x), Scalar::I64(y)) => x.partial_cmp(y),
        (Scalar::U64(x), Scalar::U64(y)) => x.partial_cmp(y),
        (Scalar::Str(x), Scalar::Str(y)) => x.partial_cmp(y),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.partial_cmp(y),
        (Scalar::Sym(x), Scalar::Sym(y)) => x.ord.partial_cmp(&y.ord),
        (Scalar::Bytes(x), Scalar::Bytes(y)) => x.partial_cmp(y),
        (Scalar::F64(x), Scalar::F64(y)) => x.partial_cmp(y),
        (Scalar::Timestamp(x), Scalar::Timestamp(y)) => x.partial_cmp(y),
        (Scalar::Date(x), Scalar::Date(y)) => x.partial_cmp(y),
        (Scalar::Uuid(x), Scalar::Uuid(y)) => x.partial_cmp(y),
        (Scalar::Decimal(x), Scalar::Decimal(y)) => x.partial_cmp(y),
        _ => None,
    }
}

pub(crate) fn cmp_for_sort(a: &Scalar, b: &Scalar) -> Ordering {
    match (a, b) {
        (Scalar::Null, Scalar::Null) => Ordering::Equal,
        (Scalar::Null, _) => Ordering::Less,
        (_, Scalar::Null) => Ordering::Greater,
        _ => cmp_non_null(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Stable sort of `rows` by `keys`, as the reference evaluator orders them.
pub fn sort_rows_by_keys<R: Queryable, I: std::borrow::Borrow<R>>(
    rows: &mut [I],
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    sort_by_keys(rows, keys, |id, row| eval_expr(nodes, params, id, row.borrow()))
}

/// Evaluate keys in encounter order, then sort input positions stably.
/// Only the final permutation moves rows. A failed key leaves the input intact.
#[doc(hidden)]
pub fn sort_by_keys<I, E>(
    rows: &mut [I],
    keys: &[SortSpec],
    eval: impl Fn(ExprId, &I) -> Result<Scalar, E>,
) -> Result<(), E> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut values = Vec::with_capacity(rows.len() * keys.len());
    for row in rows.iter() {
        for key in keys {
            values.push(eval(key.expr, row)?);
        }
    }
    let mut order: Vec<_> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        for (i, key) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&values[a * keys.len() + i], &values[b * keys.len() + i]);
            if ord != Ordering::Equal {
                return match key.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    // Each cycle rotates once. A position set to itself is already final.
    for start in 0..order.len() {
        let mut at = start;
        while order[at] != start {
            let next = std::mem::replace(&mut order[at], at);
            rows.swap(at, next);
            at = next;
        }
        order[at] = at;
    }
    Ok(())
}

/// The reference meaning of a whole-row plan: each `LogicalStage` applied in sequence, with no fusion.
/// Clones every surviving row; see `eval_unfused_items` for the form that does not.
pub fn eval_unfused_rows<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let kept = eval_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>())?;
    Ok(kept.into_iter().map(T::duplicate).collect())
}

/// The reference meaning of any `LogicalPlan` (including `Group` stages and projections),
/// returning one `Vec<Scalar>` per output row.
pub fn eval_unfused_projected<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let arena = plan.arena();
    if let Some(group_pos) = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
    {
        let mut prefix = Plan::<T>::new();
        {
            let p = prefix.logical.data_mut();
            p.arena = arena.clone();
            p.stages = plan.stages()[..group_pos].to_vec();
        }
        let items = eval_unfused_items(mandatory_scope, &prefix, dataset.iter().collect::<Vec<&T>>())?;
        let LogicalStage::Group(spec) = &plan.stages()[group_pos] else {
            unreachable!()
        };
        let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
        for item in items {
            fold.observe_entity(item)?;
        }
        let (generation, grouped) = select_scalar_rows(
            arena,
            &plan.stages()[group_pos + 1..],
            Some(spec.generation),
            fold.finish()?,
            usize::MAX,
        )?;
        project_group_rows(&arena.nodes, &arena.params, generation.expect("grouped input"), grouped, plan.projections())
    } else {
        let mut rows = Vec::new();
        visit_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>(), |row| {
            let values = if plan.projections().is_empty() {
                row.leaf_scalars().into_iter().map(Scalar::checked).collect::<Result<_, _>>()?
            } else {
                plan.projections().iter()
                    .map(|&p| eval_expr(&arena.nodes, &arena.params, p, row))
                    .collect::<Result<_, _>>()?
            };
            rows.push(values);
            Ok(())
        })?;
        Ok(rows)
    }
}

/// The reference meaning of the global measures on `plan` (including after a `Group` stage).
pub fn eval_unfused_aggregate<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<Scalar>, EvalError> {
    let arena = plan.arena();
    let ops = plan.measures();
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    if let Some(group_pos) = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
    {
        let mut prefix = Plan::<T>::new();
        {
            let p = prefix.logical.data_mut();
            p.arena = arena.clone();
            p.stages = plan.stages()[..group_pos].to_vec();
        }
        let items = eval_unfused_items(mandatory_scope, &prefix, dataset.iter().collect::<Vec<&T>>())?;
        let LogicalStage::Group(spec) = &plan.stages()[group_pos] else {
            unreachable!()
        };
        let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
        for item in items {
            fold.observe_entity(item)?;
        }
        let (generation, grouped) = select_scalar_rows(
            arena,
            &plan.stages()[group_pos + 1..],
            Some(spec.generation),
            fold.finish()?,
            usize::MAX,
        )?;
        for row in &grouped {
            AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                scalar_value(arena, generation, row, id)
            })?;
        }
    } else {
        visit_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>(), |row| {
            AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                eval_expr(&arena.nodes, &arena.params, id, row)
            })
        })?;
    }
    accs.into_iter().map(AggregateAcc::finish).collect()
}

/// `eval_unfused_rows` over items that are, or borrow, the entity: `&T` for a borrowed collection,
/// `T` for an owned one. Items are filtered, reordered and windowed by move; none is cloned.
pub fn eval_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
) -> Result<Vec<I>, EvalError> {
    let mut out = Vec::new();
    visit_unfused_items(mandatory_scope, plan, items, |row| { out.push(row); Ok(()) })?;
    Ok(out)
}

/// Reference evaluation with a fallible consumer. Only a sort buffers a
/// segment. A consumer failure ends the run before the next row is examined.
#[doc(hidden)]
pub fn visit_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
    mut visit: impl FnMut(I) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    plan.validate()?;
    if let Some(scope) = mandatory_scope { scope.validate()?; }
    let mut rows = items;
    // Reference interpreter. Pull through the written stages one row at a time.
    // A sort ends a segment and consumes all rows offered by its predecessor.
    let mut stages = plan.stages();
    let mut scope = mandatory_scope;
    loop {
        let end = stages.iter().position(|s| matches!(s, LogicalStage::Sort(_))).unwrap_or(stages.len());
        let mut segment = stages[..end].to_vec();
        let mut kept = Vec::new();
        'input: for row in rows {
            if segment.iter().any(|s| matches!(s, LogicalStage::Take(0))) { break; }
            if let Some(scope) = scope {
                for stage in scope.stages() {
                    if let LogicalStage::Filter(id) = stage {
                        if eval_expr(&scope.arena().nodes, &scope.arena().params, *id, row.borrow())? != Scalar::Bool(true) {
                            continue 'input;
                        }
                    }
                }
            }
            for stage in &mut segment {
                match stage {
                    LogicalStage::Filter(id) => {
                        if eval_expr(&plan.arena().nodes, &plan.arena().params, *id, row.borrow())? != Scalar::Bool(true) {
                            continue 'input;
                        }
                    }
                    LogicalStage::Skip(n) if *n > 0 => { *n -= 1; continue 'input; }
                    LogicalStage::Skip(_) => {}
                    LogicalStage::Take(n) => *n -= 1,
                    _ => unreachable!("expected ungrouped row stages"),
                }
            }
            if end == stages.len() { visit(row)?; } else { kept.push(row); }
        }
        rows = kept;
        let Some(LogicalStage::Sort(keys)) = stages.get(end) else { break; };
        sort_rows_by_keys(&mut rows, &plan.arena().nodes, &plan.arena().params, keys)?;
        stages = &stages[end + 1..];
        scope = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Decimal;

    #[test]
    fn join_keys_ignore_ownership_and_preserve_slice_types() {
        let text = Scalar::Str("abc".into());
        let bytes = Scalar::Bytes(b"abc".to_vec());
        let keys = std::collections::HashSet::from([
            FieldValue::Text("abc".into()),
            FieldValue::Bytes(b"abc".as_slice().into()),
        ]);
        assert_eq!(keys.len(), 2);
        let data = Some(b"abc".to_vec());
        assert!(keys.contains(&FieldValue::read(&data, FieldId(0))));
        assert!(FieldValue::read(&None::<Vec<u8>>, FieldId(0)).is_null());
        for cell in [text, bytes] {
            assert!(keys.contains(&FieldValue::borrowed(&cell)));
            assert!(keys.contains(&FieldValue::owned(cell)));
        }
        assert!(!keys.contains(&FieldValue::owned(Scalar::Null)));
    }

    #[test]
    fn branches_lend_the_selected_substring_and_skip_unreached_reads() {
        let mut a = PlanArena::for_schema(<(Option<String>, String)>::schema());
        let field = a.intern(ExprNode::Field(FieldId(0)));
        let skipped = a.intern(ExprNode::Field(FieldId(1)));
        let fallback = a.bind_param(Scalar::Str("  default ".into()));
        let first = a.intern(ExprNode::Coalesce(field, fallback));
        let yes = a.intern(ExprNode::ConstBool(true));
        let case = a.intern(ExprNode::CaseWhen {
            arms: vec![(yes, first)],
            else_expr: skipped,
        });
        let trimmed = a.intern(ExprNode::Trim(case));
        let cell = Scalar::Str("  Δelta  ".into());
        let Scalar::Str(text) = &cell else {
            unreachable!()
        };
        let Scalar::Str(default) = &a.params[0] else {
            unreachable!()
        };
        for (input, expected) in [(&cell, text.trim()), (&Scalar::Null, default.trim())] {
            let result = eval_row(
                &a.nodes,
                &a.params,
                trimmed,
                &|f| {
                    assert_eq!(f, FieldId(0));
                    Ok::<_, EvalError>(FieldValue::borrowed(input))
                },
                None,
            )
            .unwrap();
            let FieldValue::Text(Cow::Borrowed(actual)) = result else {
                panic!("copied branch")
            };
            assert_eq!(actual, expected);
            assert_eq!(actual.as_ptr(), expected.as_ptr());
        }

        let original = text.clone();
        let ptr = original.as_ptr();
        let input = std::cell::Cell::new(Some(original));
        let result = eval_fields(&a.nodes, &a.params, trimmed, &|_| {
            FieldValue::owned(Scalar::Str(input.take().unwrap()))
        })
        .unwrap();
        let Scalar::Str(actual) = result else {
            panic!()
        };
        assert_eq!(actual, "Δelta");
        assert_eq!(actual.as_ptr(), ptr);
    }

    #[test]
    fn borrowed_groups_validate_on_demand_and_keep_byte_buffers() {
        let mut a = PlanArena::for_schema(Vec::<u8>::schema());
        let slot = a.intern_checked(ExprNode::GroupSlot {
            generation: 1,
            slot: 0,
            ty: ValueType::of(ValueKind::Bytes, false),
        });
        let slots = [Scalar::Bytes(vec![42; 4096])];
        let result = eval_row::<EvalError>(&a.nodes, &[], slot, &|_| unreachable!(), Some((1, &slots))).unwrap();
        let Scalar::Bytes(data) = &slots[0] else { unreachable!() };
        assert!(matches!(result, FieldValue::Bytes(Cow::Borrowed(v)) if v.as_ptr() == data.as_ptr()));
        let checked = a.intern(ExprNode::IsNull(slot));
        assert_eq!(
            eval_group_row(&a.nodes, &[], checked, 1, &[Scalar::F64(Real(f64::NAN))]),
            Err(EvalError::NonFiniteFloat)
        );
    }

    #[test]
    fn text_pattern_checks_its_parameter_first_but_membership_reads_its_input_first() {
        let mut a = PlanArena::for_schema(String::schema());
        let field = a.intern(ExprNode::Field(FieldId(0)));
        let pattern = a.push_binding(Scalar::Str("x".into())).unwrap();
        let list = a
            .push_binding(Scalar::List(vec![Scalar::Str("x".into())]))
            .unwrap();
        let contains = a.intern(ExprNode::Contains(field, pattern));
        let member = a.intern(ExprNode::InSet(field, list));
        let invalid = Scalar::F64(Real(f64::NAN));
        let params = [invalid.clone(), Scalar::List(vec![invalid])];
        let read = |_| Err(EvalError::DivisionByZero);
        assert_eq!(
            try_eval_fields(&a.nodes, &params, contains, &read),
            Err(EvalError::NonFiniteFloat)
        );
        assert_eq!(
            try_eval_fields(&a.nodes, &params, member, &read),
            Err(EvalError::DivisionByZero)
        );
    }

    #[test]
    fn group_key_moves_to_its_last_slot_and_the_complete_row_can_be_taken() {
        let spec = GroupSpec {
            generation: 0,
            keys: vec![ExprId(0)],
            slots: vec![
                GroupSlot::Key(0),
                GroupSlot::Aggregate(AggregateOp::Count),
                GroupSlot::Key(0),
            ],
            distinct: false,
        };
        let text = String::from("Ada");
        let original = text.as_ptr();
        let key = std::cell::Cell::new(Some(text));
        let mut fold = GroupFold::new(&[], &[], &spec);
        fold.observe_by(|_| Ok::<_, EvalError>(Scalar::Str(key.take().unwrap())))
            .unwrap();
        let mut row = fold.finish().unwrap().pop().unwrap();
        let allocation = row.as_ptr();
        let taken = ScalarRow::take_row(&mut row).unwrap();
        assert!(row.is_empty());
        assert_eq!(taken.as_slice().as_ptr(), allocation);
        let [Scalar::Str(copy), Scalar::U64(1), Scalar::Str(moved)] = taken.as_slice() else {
            panic!()
        };
        assert_eq!(moved, "Ada");
        assert_eq!(copy, moved);
        assert_ne!(copy.as_ptr(), original);
        assert_eq!(moved.as_ptr(), original);
    }

    #[test]
    fn mixed_projection_moves_payloads_after_checks_and_reuses_the_previous_row() {
        let mut arena = PlanArena::for_schema(<(String, Vec<u8>)>::schema());
        let name = arena.intern(ExprNode::Field(FieldId(0)));
        let bytes = arena.intern(ExprNode::Field(FieldId(1)));
        let length = arena.intern(ExprNode::ByteLen(name));
        let ids = [bytes, name, length, name];
        let mut project = projector(&arena.nodes, &arena.params, None, &ids);
        let mut previous = None;
        for text in ["Ada", "Δ"] {
            let mut row = Vec::with_capacity(4);
            let name = text.to_owned();
            let data = vec![7u8; 12];
            let (name_ptr, data_ptr) = (name.as_ptr(), data.as_ptr());
            row.extend([Scalar::Str(name), Scalar::Bytes(data)]);
            let buffer = row.as_ptr();
            project(&mut row).unwrap();
            if let Some(ptr) = previous {
                assert_eq!(row.as_ptr(), ptr);
            }
            previous = Some(buffer);
            let (data, copy, len, moved) =
                <(Vec<u8>, String, u64, String)>::take_row(&mut row).unwrap();
            assert_eq!(data.as_ptr(), data_ptr);
            assert_eq!(len, text.len() as u64);
            assert_eq!(copy, text);
            assert_eq!(moved, text);
            assert_eq!(moved.as_ptr(), name_ptr);
            assert_ne!(copy.as_ptr(), name_ptr);
        }
    }

    #[test]
    fn direct_outputs_validate_in_expression_order_and_skip_unused_cells() {
        let mut arena = PlanArena::for_schema(<(u64, f64)>::schema());
        let n = arena.intern(ExprNode::Field(FieldId(0)));
        let bad = arena.intern(ExprNode::Field(FieldId(1)));
        let div = arena.intern(ExprNode::Arith(ArithOp::Div, n, n));
        let run = |ids: &[ExprId]| {
            let mut row = vec![Scalar::U64(0), Scalar::F64(Real(f64::NAN))];
            let ptr = row.as_ptr();
            projector(&arena.nodes, &arena.params, None, ids)(&mut row)?;
            assert_eq!(ptr, row.as_ptr());
            Ok::<_, EvalError>(row)
        };
        assert_eq!(run(&[n]), Ok(vec![Scalar::U64(0)]));
        assert_eq!(run(&[n, bad]), Err(EvalError::NonFiniteFloat));
        assert_eq!(run(&[div, bad]), Err(EvalError::DivisionByZero));
        assert_eq!(run(&[bad, div]), Err(EvalError::NonFiniteFloat));
    }

    #[test]
    fn sort_preserves_ties_and_leaves_rows_intact_on_a_failed_key() {
        let keys = [
            SortSpec {
                expr: ExprId(0),
                dir: SortDir::Asc,
            },
            SortSpec {
                expr: ExprId(1),
                dir: SortDir::Desc,
            },
        ];
        // Exhaust every permutation of six identities, including ties on both keys.
        for mut n in 0..720 {
            let mut rows = [0u64, 1, 2, 3, 4, 5];
            for end in (1..rows.len()).rev() {
                rows.swap(end, n % (end + 1));
                n /= end + 1;
            }
            let mut expected = rows;
            expected.sort_by_key(|&i| (i % 2, std::cmp::Reverse(i / 3)));
            sort_by_keys(&mut rows, &keys, |id, &i| {
                Ok::<_, ()>(Scalar::U64(if id == ExprId(0) { i % 2 } else { i / 3 }))
            })
            .unwrap();
            assert_eq!(rows, expected);
        }

        let mut rows = [3, 0, 2, 1];
        let calls = std::cell::Cell::new(0);
        let result = sort_by_keys(&mut rows, &keys, |id, &i| {
            calls.set(calls.get() + 1);
            if i == 0 && id == ExprId(1) {
                Err(i)
            } else {
                Ok(Scalar::U64(i))
            }
        });
        assert_eq!(result, Err(0));
        assert_eq!(calls.get(), 4);
        assert_eq!(rows, [3, 0, 2, 1]);
    }

    #[test]
    fn repeated_operands_match_individual_steps() {
        let expr = ExprId(0);
        let sum = |total| AggregateOp::Sum { expr, total };
        let avg = AggregateOp::Avg { expr };
        let real = |v| Scalar::F64(Real(v));
        let decimal = |v| Scalar::Decimal(Decimal::from(v));
        let check = |ops: &[AggregateOp], runs: &[(Scalar, u64)]| {
            let fold = |batch: bool| -> Result<Vec<Scalar>, EvalError> {
                let mut accs = ops
                    .iter()
                    .copied()
                    .map(AggregateAcc::from_op)
                    .collect::<Vec<_>>();
                for (v, n) in runs {
                    if batch {
                        AggregateAcc::step_run(&mut accs, ops, std::iter::empty(), *n, |_| {
                            Ok::<_, EvalError>(v.clone())
                        })?;
                    } else {
                        for _ in 0..*n {
                            for (acc, op) in accs.iter_mut().zip(ops) {
                                acc.step_scalar(if op.expr().is_none() {
                                    Scalar::Null
                                } else {
                                    v.clone()
                                })?;
                            }
                        }
                    }
                }
                accs.into_iter().map(AggregateAcc::finish).collect()
            };
            assert_eq!(fold(true), fold(false), "{runs:?}");
        };
        let i = Scalar::I64;
        check(
            &[
                AggregateOp::Count,
                sum(ValueKind::I64),
                avg,
                AggregateOp::Min { expr },
                AggregateOp::Max { expr },
            ],
            &[
                (Scalar::Null, 5),
                (i(i64::MAX), 2),
                (i(-1), 1),
                (i(-i64::MAX), 2),
            ],
        );
        check(&[sum(ValueKind::U64)], &[(Scalar::U64(u64::MAX), 2)]);
        check(
            &[sum(ValueKind::F64), avg],
            &[(real(0.1), 10), (real(-1.0), 1)],
        );
        check(&[avg], &[(real(f64::MAX), 4)]);
        check(&[sum(ValueKind::F64)], &[(real(f64::MAX), 2)]);
        check(
            &[sum(ValueKind::Decimal), avg],
            &[(decimal(3i64), 7), (Scalar::Null, 2)],
        );
        check(
            &[sum(ValueKind::Decimal)],
            &[(Scalar::Decimal(Decimal::MAX), 2)],
        );
        check(
            &[AggregateOp::Min { expr }],
            &[(real(f64::NAN), 0), (real(3.0), 5)],
        );
    }

    #[test]
    fn first_row_failure_precedes_overflow_on_a_later_copy() {
        let ops = [AggregateOp::Count, AggregateOp::Max { expr: ExprId(0) }];
        let run = |start, value: Result<Scalar, EvalError>| {
            let mut accs = [AggregateAcc::Count(start), AggregateAcc::Max(None)];
            AggregateAcc::step_run(&mut accs, &ops, std::iter::empty(), 2, |_| value.clone())
        };
        assert_eq!(
            run(u64::MAX - 1, Err(EvalError::DivisionByZero)),
            Err(EvalError::DivisionByZero)
        );
        assert_eq!(
            run(u64::MAX, Err(EvalError::DivisionByZero)),
            Err(EvalError::ArithmeticOverflow)
        );
        assert_eq!(
            run(u64::MAX - 1, Ok(Scalar::Null)),
            Err(EvalError::ArithmeticOverflow)
        );
    }
}
