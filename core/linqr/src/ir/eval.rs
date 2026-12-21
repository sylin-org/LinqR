use super::*;

// ============================================================================
// Expression evaluator and the reference meaning of a plan
// ============================================================================

pub fn eval_expr<R: Queryable>(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &R) -> Result<Scalar, EvalError> {
    eval_fields(nodes, params, id, &|field| row.field_scalar(field))
}

pub fn eval_fields(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &(impl Fn(FieldId) -> Scalar + ?Sized)) -> Result<Scalar, EvalError> {
    eval_row(nodes, params, id, &|f| row(f), &|_, _| unreachable!("group slot evaluated against base entity row"))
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

pub(crate) fn eval_row(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    row: &dyn Fn(FieldId) -> Scalar,
    group_slot: &dyn Fn(u16, u16) -> Scalar,
) -> Result<Scalar, EvalError> {
    let rec = |child| eval_row(nodes, params, child, row, group_slot);
    // A comparison reads a parameter in place. Copying one for every row would cost the
    // parameter's whole length each time, whatever the row holds.
    let operand = |child: ExprId| -> Result<std::borrow::Cow<'_, Scalar>, EvalError> {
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
        ExprNode::Field(fid) => row(*fid).checked()?,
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
        let add = match value {
            Scalar::Null => return Ok(()),
            Scalar::I64(n) => i128::from(n),
            Scalar::U64(n) => i128::from(n),
            Scalar::F64(Real(v)) => return self.push_real(v),
            Scalar::Decimal(d) => return self.push_real(d.to_f64_lossy()),
            other => panic!("expected numeric scalar, got {:?}", other.kind()),
        };
        self.integers = self.integers.checked_add(add).ok_or(EvalError::ArithmeticOverflow)?;
        self.count += 1;
        Ok(())
    }

    fn push_real(&mut self, v: f64) -> Result<(), EvalError> {
        if !v.is_finite() {
            return Err(EvalError::NonFiniteFloat);
        }
        self.count += 1;
        let n = self.count as f64;
        self.sum += v;
        self.running += v / n - self.running / n;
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
    pub fn step_row(
        accs: &mut [Self], ops: &[AggregateOp], checks: impl Iterator<Item = ExprId>,
        read: impl Fn(ExprId) -> Result<Scalar, EvalError>,
    ) -> Result<(), EvalError> {
        for id in checks { read(id)?; }
        for (acc, op) in accs.iter_mut().zip(ops) {
            acc.step_scalar(match op.expr() { Some(id) => read(id)?, None => Scalar::Null })?;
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
        if matches!(self, Self::Count(_)) {
            if let Self::Count(n) = self {
                *n += 1;
            }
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
                *acc = acc.checked_add(addend).ok_or(EvalError::ArithmeticOverflow)?;
            }
            Self::SumU64(acc) => {
                let addend = match value {
                    Scalar::U64(v) => u128::from(v),
                    Scalar::I64(v) => u128::try_from(v).map_err(|_| EvalError::ArithmeticOverflow)?,
                    other => panic!("expected unsigned integer scalar, got {:?}", other.kind()),
                };
                *acc = acc.checked_add(addend).ok_or(EvalError::ArithmeticOverflow)?;
            }
            Self::SumF64(acc) => {
                let Scalar::F64(v) = value else {
                    panic!("expected float scalar, got {:?}", value.kind());
                };
                let next = *acc + v.0;
                if !next.is_finite() {
                    return Err(EvalError::ArithmeticOverflow);
                }
                *acc = next;
            }
            Self::SumDecimal(acc) => {
                let Scalar::Decimal(v) = value else {
                    panic!("expected decimal scalar, got {:?}", value.kind());
                };
                *acc = acc.checked_add(v).ok_or(EvalError::ArithmeticOverflow)?;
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
            Self::Avg(mean) => mean.push(value)?,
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
    index: HashMap<Vec<Scalar>, usize>,
    groups: Vec<(Vec<Scalar>, Vec<AggregateAcc>)>,
}

impl<'a> GroupFold<'a> {
    pub fn new(nodes: &'a [TypedNode], params: &'a [Scalar], spec: &'a GroupSpec) -> Self {
        let agg_ops = spec.aggregates().collect();
        Self {
            nodes,
            params,
            spec,
            agg_ops,
            index: HashMap::new(),
            groups: Vec::new(),
        }
    }

    pub fn observe_entity<R: Queryable>(&mut self, row: &R) -> Result<(), EvalError> {
        self.observe_with(
            &|fid| row.field_scalar(fid),
            &|_, _| unreachable!("group slot evaluated against base entity"),
        )
    }

    pub fn observe_field_row(&mut self, row: &[Scalar]) -> Result<(), EvalError> {
        self.observe_with(
            &|fid| row[fid.0 as usize].clone(),
            &|_, _| unreachable!("group slot evaluated against base field row"),
        )
    }

    pub fn observe_group_row(&mut self, generation: u16, row: &[Scalar]) -> Result<(), EvalError> {
        self.observe_with(
            &|_| unreachable!("base field evaluated against grouped row"),
            &|g, s| {
                debug_assert_eq!(g, generation);
                row[s as usize].clone()
            },
        )
    }

    fn observe_with(
        &mut self,
        field: &dyn Fn(FieldId) -> Scalar,
        group_slot: &dyn Fn(u16, u16) -> Scalar,
    ) -> Result<(), EvalError> {
        let mut key = Vec::with_capacity(self.spec.keys.len());
        for &k_id in &self.spec.keys {
            key.push(eval_row(self.nodes, self.params, k_id, field, group_slot)?);
        }
        let at = match self.index.get(&key) {
            Some(&at) => at,
            None => {
                let accs = self.agg_ops.iter().copied().map(AggregateAcc::from_op).collect();
                let idx = self.groups.len();
                self.index.insert(key.clone(), idx);
                self.groups.push((key, accs));
                idx
            }
        };
        let accs = &mut self.groups[at].1;
        for (acc, &op) in accs.iter_mut().zip(&self.agg_ops) {
            match op.expr() {
                None => acc.step_scalar(Scalar::Null)?,
                Some(expr) => {
                    let val = eval_row(self.nodes, self.params, expr, field, group_slot)?;
                    acc.step_scalar(val)?;
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<Vec<Scalar>>, EvalError> {
        let slots = &self.spec.slots;
        self.groups
            .into_iter()
            .map(|(key, accs)| {
                let mut acc_iter = accs.into_iter();
                let mut out = Vec::with_capacity(slots.len());
                for slot in slots {
                    match slot {
                        GroupSlot::Key(idx) => out.push(key[*idx].clone()),
                        GroupSlot::Aggregate(_) => {
                            out.push(acc_iter.next().expect("matching aggregate slot").finish()?);
                        }
                    }
                }
                Ok(out)
            })
            .collect()
    }
}

pub fn sort_field_rows_by_keys(
    rows: &mut Vec<Vec<Scalar>>,
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, Vec<Scalar>)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_fields(nodes, params, k.expr, &|fid| r[fid.0 as usize].clone())?);
        }
        keyed.push((vals, r));
    }
    keyed.sort_by(|(va, _), (vb, _)| {
        for (i, k) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&va[i], &vb[i]);
            if ord != Ordering::Equal {
                return match k.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    *rows = keyed.into_iter().map(|(_, r)| r).collect();
    Ok(())
}

pub fn sort_scalar_rows_by_keys(
    rows: &mut Vec<Vec<Scalar>>,
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, Vec<Scalar>)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_group_row(nodes, params, k.expr, generation, &r)?);
        }
        keyed.push((vals, r));
    }
    keyed.sort_by(|(va, _), (vb, _)| {
        for (i, k) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&va[i], &vb[i]);
            if ord != Ordering::Equal {
                return match k.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    *rows = keyed.into_iter().map(|(_, r)| r).collect();
    Ok(())
}

/// Evaluates post-group stages (`Filter`, `Sort`, `Skip`, `Take`, or chained `Group`) and optional
/// final `projections` over grouped scalar tuples. Returns `(active_generation, rows)`.
pub fn eval_post_group_stages(
    nodes: &[TypedNode],
    params: &[Scalar],
    stages: &[LogicalStage],
    mut generation: u16,
    mut rows: Vec<Vec<Scalar>>,
    limit: usize,
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    let mut selection = crate::collections::prepared::RowSelection::default();
    let check = |generation| move |id: &ExprId, row: &Vec<Scalar>| {
        eval_group_row(nodes, params, *id, generation, row).map(|v| v == Scalar::Bool(true))
    };
    for stage in stages {
        match stage {
            LogicalStage::Filter(id) => selection.filter(*id),
            LogicalStage::Skip(n) => selection.skip(*n),
            LogicalStage::Take(n) => selection.take(*n),
            LogicalStage::Sort(keys) => {
                rows = std::mem::take(&mut selection).apply(rows, check(generation))?;
                sort_scalar_rows_by_keys(&mut rows, nodes, params, generation, keys)?;
            }
            LogicalStage::Group(spec) => {
                let mut fold = GroupFold::new(nodes, params, spec);
                for row in std::mem::take(&mut selection).apply(rows, check(generation))? {
                    fold.observe_group_row(generation, &row)?;
                }
                rows = fold.finish()?;
                generation = spec.generation;
            }
        }
    }
    if limit != usize::MAX { selection.take(limit); }
    Ok((generation, selection.apply(rows, check(generation))?))
}

pub fn project_group_rows(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    rows: Vec<Vec<Scalar>>,
    projections: &[ExprId],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    if projections.is_empty() {
        return Ok(rows);
    }
    let is_identity = rows.first().is_none_or(|r| r.len() == projections.len())
        && projections.iter().enumerate().all(|(i, &id)| {
            matches!(
                nodes[id.0 as usize].op,
                ExprNode::GroupSlot { generation: g, slot: s, .. }
                    if g == generation && usize::from(s) == i
            )
        });
    if is_identity {
        return Ok(rows);
    }
    rows.into_iter()
        .map(|r| {
            projections
                .iter()
                .map(|&p| eval_group_row(nodes, params, p, generation, &r))
                .collect()
        })
        .collect()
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
    rows: &mut Vec<I>,
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, I)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_expr(nodes, params, k.expr, r.borrow())?);
        }
        keyed.push((vals, r));
    }
    keyed.sort_by(|(va, _), (vb, _)| {
        for (i, k) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&va[i], &vb[i]);
            if ord != Ordering::Equal {
                return match k.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    *rows = keyed.into_iter().map(|(_, r)| r).collect();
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
        let (generation, grouped) = eval_post_group_stages(
            &arena.nodes,
            &arena.params,
            &plan.stages()[group_pos + 1..],
            spec.generation,
            fold.finish()?,
            usize::MAX,
        )?;
        project_group_rows(&arena.nodes, &arena.params, generation, grouped, plan.projections())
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
        let (generation, grouped) = eval_post_group_stages(
            &arena.nodes,
            &arena.params,
            &plan.stages()[group_pos + 1..],
            spec.generation,
            fold.finish()?,
            usize::MAX,
        )?;
        for row in &grouped {
            AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                eval_group_row(&arena.nodes, &arena.params, id, generation, row)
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

