use super::*;
use crate::collections::prepared::RowSelection;

// ============================================================================
// Expression evaluator and the reference meaning of a plan
// ============================================================================

pub fn eval_expr<R: Queryable>(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &R) -> Result<Scalar, EvalError> {
    eval_fields(nodes, params, id, &|field| row.field_scalar(field))
}

pub fn eval_fields(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &(impl Fn(FieldId) -> Scalar + ?Sized)) -> Result<Scalar, EvalError> {
    try_eval_fields(nodes, params, id, &|f| Ok(row(f)))
}

/// Resolve a field only when its expression is reached, preserving the reader's errors.
pub fn try_eval_fields<E: From<EvalError>>(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Result<Scalar, E>,
) -> Result<Scalar, E> {
    eval_row(nodes, params, id, row, &|_, _| unreachable!("group slot evaluated against base entity row"))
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
        &|_| unreachable!("base entity field evaluated against post-group row"),
        &|g, s| {
            debug_assert_eq!(g, generation);
            slots[s as usize].clone()
        },
    )
}

fn eval_row<E: From<EvalError>>(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Result<Scalar, E>,
    group_slot: &dyn Fn(u16, u16) -> Scalar,
) -> Result<Scalar, E> {
    let rec = |child| eval_row(nodes, params, child, row, group_slot);
    // A comparison reads a parameter in place. Copying one for every row would cost the
    // parameter's whole length each time, whatever the row holds.
    let operand = |child: ExprId| -> Result<std::borrow::Cow<'_, Scalar>, E> {
        match &nodes[child.0 as usize].op {
            ExprNode::Param(pid) => {
                let param = &params[pid.0 as usize];
                param.validate()?;
                Ok(std::borrow::Cow::Borrowed(param))
            }
            _ => rec(child).map(std::borrow::Cow::Owned),
        }
    };
    Ok(match &nodes[id.0 as usize].op {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => row(*fid)?.checked()?,
        ExprNode::GroupSlot { generation, slot, .. } => group_slot(*generation, *slot).checked()?,
        ExprNode::Param(pid) => params[pid.0 as usize].clone().checked()?,
        ExprNode::Not(x) => match rec(*x)? {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) => {
            for &c in items {
                if rec(c)? == Scalar::Bool(false) {
                    return Ok(Scalar::Bool(false));
                }
            }
            Scalar::Bool(true)
        }
        ExprNode::Or(items) => {
            for &c in items {
                if rec(c)? == Scalar::Bool(true) {
                    return Ok(Scalar::Bool(true));
                }
            }
            Scalar::Bool(false)
        }
        ExprNode::Cmp(op, l, r) => {
            let lv = operand(*l)?;
            let rv = operand(*r)?;
            if *lv == Scalar::Null || *rv == Scalar::Null {
                return Ok(Scalar::Bool(false));
            }
            let ord = cmp_non_null(&lv, &rv);
            let res = match op {
                CmpOp::Eq => lv == rv,
                CmpOp::Ne => lv != rv,
                CmpOp::Lt => ord == Some(Ordering::Less),
                CmpOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                CmpOp::Gt => ord == Some(Ordering::Greater),
                CmpOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
            };
            Scalar::Bool(res)
        }
        ExprNode::Arith(op, l, r) => {
            let lv = rec(*l)?;
            let rv = rec(*r)?;
            match (lv, rv) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::I64(a), Scalar::I64(b)) => Scalar::I64(op.checked(a, b)?),
                (Scalar::U64(a), Scalar::U64(b)) => Scalar::U64(op.checked_u64(a, b)?),
                (Scalar::F64(a), Scalar::F64(b)) => Scalar::F64(Real(op.checked_f64(a.0, b.0)?)),
                (Scalar::Decimal(a), Scalar::Decimal(b)) => {
                    Scalar::Decimal(op.checked_decimal(a, b)?)
                }
                _ => unreachable!(),
            }
        }
        ExprNode::IsNull(x) => Scalar::Bool(rec(*x)? == Scalar::Null),
        ExprNode::IsNotNull(x) => Scalar::Bool(rec(*x)? != Scalar::Null),
        ExprNode::EqNullable(l, r) => Scalar::Bool(operand(*l)? == operand(*r)?),
        ExprNode::NeNullable(l, r) => Scalar::Bool(operand(*l)? != operand(*r)?),
        ExprNode::Coalesce(l, r) => {
            let v = rec(*l)?;
            if v == Scalar::Null { rec(*r)? } else { v }
        }
        ExprNode::Trim(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::Str(s.trim().to_owned()),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::Lower(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::Str(s.to_lowercase()),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::Upper(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::Str(s.to_uppercase()),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::ByteLen(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::U64(s.len() as u64),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::CharCount(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::U64(s.chars().count() as u64),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::StartsWith(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(prefix)) => Scalar::Bool(s.starts_with(prefix)),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::EndsWith(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(suffix)) => Scalar::Bool(s.ends_with(suffix.as_str())),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::Contains(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(needle)) => Scalar::Bool(s.contains(needle.as_str())),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::Matches(t, pid, separator) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(pattern)) =>
                    Scalar::Bool(crate::pattern::matches(&s, pattern, *separator)),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::InSet(value, pid) => {
            let actual = rec(*value)?;
            let list = &params[pid.0 as usize];
            list.validate()?;
            let Scalar::List(items) = list else { unreachable!() };
            Scalar::Bool(items.contains(&actual))
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                if rec(c)? == Scalar::Bool(true) {
                    return rec(v);
                }
            }
            rec(*else_expr)?
        }
        ExprNode::VectorDistance { metric, lhs, rhs } => {
            let lv = operand(*lhs)?;
            let rv = operand(*rhs)?;
            match (&*lv, &*rv) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::Vector(a), Scalar::Vector(b)) => {
                    let dist = crate::value::vector_distance(*metric, a, b)?;
                    Scalar::F64(Real(if dist == 0.0 { 0.0 } else { dist }))
                }
                _ => unreachable!("vector distance expects equal-dimension Vector scalars"),
            }
        }
    })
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
            AggregateOp::Sum { total, .. } => panic!("unsupported sum total kind: {total:?}"),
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
        if !self.spec.distinct {
            for (row, accs) in rows.iter_mut().zip(self.groups) {
                let mut accs = accs.into_iter();
                *row = self
                    .spec
                    .slots
                    .iter()
                    .map(|slot| match slot {
                        GroupSlot::Key(i) => Ok(row[*i].clone()),
                        GroupSlot::Aggregate(_) => {
                            accs.next().expect("matching aggregate slot").finish()
                        }
                    })
                    .collect::<Result<_, EvalError>>()?;
            }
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
    match generation {
        Some(g) => eval_group_row(&arena.nodes, &arena.params, id, g, row),
        None => eval_fields(&arena.nodes, &arena.params, id, &|f| {
            row[usize::from(f.0)].clone()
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

/// The projection returns the complete fold output in slot order.
#[doc(hidden)]
pub fn group_projection_is_identity(
    nodes: &[TypedNode],
    generation: u16,
    width: usize,
    projections: &[ExprId],
) -> bool {
    width == projections.len() && projections.iter().enumerate().all(|(i, &id)| {
        matches!(
            nodes[id.0 as usize].op,
            ExprNode::GroupSlot { generation: g, slot: s, .. }
                if g == generation && usize::from(s) == i
        )
    })
}

pub fn project_group_rows(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    mut rows: Vec<Vec<Scalar>>,
    projections: &[ExprId],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    if projections.is_empty()
        || rows
            .first()
            .is_none_or(|r| group_projection_is_identity(nodes, generation, r.len(), projections))
    {
        return Ok(rows);
    }
    for row in &mut rows {
        *row = projections
            .iter()
            .map(|&p| eval_group_row(nodes, params, p, generation, row))
            .collect::<Result<_, _>>()?;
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
