use super::*;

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

pub(super) fn add_copies(total: i128, value: i128, copies: u64) -> Result<i128, EvalError> {
    value
        .checked_mul(i128::from(copies))
        .and_then(|delta| total.checked_add(delta))
        .ok_or(EvalError::ArithmeticOverflow)
}

/// Shared reference accumulator for [`AggregateOp`] across collections, streams, and reference evaluators.
#[derive(Clone, Debug)]
pub enum AggregateAcc {
    /// Failed accumulator carrying an upfront configuration error.
    Invalid(EvalError),
    /// Row-count accumulator.
    Count(u64),
    /// Associative signed-integer sum accumulator, range-checked into `i64` on finish.
    SumI64(i128),
    /// Associative unsigned-integer sum accumulator, range-checked into `u64` on finish.
    SumU64(u128),
    /// Checked `f64` sum accumulator.
    SumF64(f64),
    /// Checked exact [`Decimal`](crate::value::Decimal) sum accumulator.
    SumDecimal(crate::value::Decimal),
    /// Associative signed-microsecond [`Duration`](crate::value::Duration) sum accumulator.
    SumDuration(i128),
    /// Minimum non-null scalar seen so far.
    Min(Option<Scalar>),
    /// Maximum non-null scalar seen so far.
    Max(Option<Scalar>),
    /// Arithmetic mean accumulator.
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
        let operand = |op: &AggregateOp| match op.expr() {
            Some(id) => read(id),
            None => Ok(Scalar::Null),
        };
        // Keep a single measure allocation-free, including repeated rows.
        if let ([acc], [op]) = (&mut *accs, ops) {
            let value = operand(op)?;
            let mut next = acc.clone();
            next.step_copies(value, copies)?;
            *acc = next;
            return Ok(());
        }
        // Defer reporting an operand error until earlier measures have been
        // checked for first-row overflow, in declaration order.
        let mut values = Vec::with_capacity(ops.len());
        let mut failure = None;
        for op in ops {
            match operand(op) {
                Ok(value) => values.push(value),
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }
        let mut staged = accs.to_vec();
        for (acc, value) in staged.iter_mut().zip(&values) {
            acc.step_scalar(value.clone())?;
        }
        if let Some(err) = failure {
            return Err(err);
        }
        if copies > 1 {
            for (acc, value) in staged.iter_mut().zip(values) {
                if !matches!(acc, Self::Min(_) | Self::Max(_)) {
                    acc.step_copies(value, copies - 1)?;
                }
            }
        }
        accs.swap_with_slice(&mut staged);
        Ok(())
    }

    /// Initializes an empty accumulator for `op`.
    pub fn from_op(op: AggregateOp) -> Self {
        match op {
            AggregateOp::Count => Self::Count(0),
            AggregateOp::Sum {
                total: ValueKind::I64,
                ..
            } => Self::SumI64(0),
            AggregateOp::Sum {
                total: ValueKind::U64,
                ..
            } => Self::SumU64(0),
            AggregateOp::Sum {
                total: ValueKind::F64,
                ..
            } => Self::SumF64(0.0),
            AggregateOp::Sum {
                total: ValueKind::Decimal,
                ..
            } => Self::SumDecimal(crate::value::Decimal::ZERO),
            AggregateOp::Sum {
                total: ValueKind::Duration,
                ..
            } => Self::SumDuration(0),
            AggregateOp::Sum { total, .. } => Self::Invalid(EvalError::InvalidValue(
                crate::entity::EncodeError::new(format!("unsupported sum total kind: {total:?}")),
            )),
            AggregateOp::Min { .. } => Self::Min(None),
            AggregateOp::Max { .. } => Self::Max(None),
            AggregateOp::Avg { .. } => Self::Avg(Mean::default()),
        }
    }

    /// Incorporates a single evaluated [`Scalar`] into this accumulator.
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
            Self::SumDuration(acc) => {
                let Scalar::Duration(v) = value else {
                    panic!("expected duration scalar, got {:?}", value.kind());
                };
                *acc = add_copies(*acc, i128::from(v), copies)?;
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

    /// Finalizes this accumulator into its output [`Scalar`], checking range bounds.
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
            Self::SumDuration(n) => {
                Scalar::Duration(i64::try_from(n).map_err(|_| EvalError::ArithmeticOverflow)?)
            }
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
    /// Creates an empty [`GroupFold`] for `spec` evaluated against `nodes` and `params`.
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

    /// Evaluates group keys and measures for `row` and updates the matching group.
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

    /// Finalizes all groups in first-seen encounter order into slot rows.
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

pub(super) fn eval_scalar_row(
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
            LogicalStage::GroupWindow(spec) => {
                rows = window_by_group(rows, spec, value)?;
            }
            LogicalStage::Analytic(spec) => {
                rows = eval_analytic_by(rows, spec, value)?;
                generation = Some(spec.generation);
            }
            _ => unreachable!(),
        }
        stages = &stages[end + 1..];
    }
}

/// Evaluates an [`AnalyticSpec`] over arbitrary input rows `items` using `eval` to read expressions.
pub fn eval_analytic_by<I, E: From<EvalError>>(
    items: Vec<I>,
    spec: &AnalyticSpec,
    eval: impl Fn(ExprId, &I) -> Result<Scalar, E>,
) -> Result<Vec<Vec<Scalar>>, E> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut index: HashMap<Vec<Scalar>, usize> = HashMap::new();
    let mut buckets: Vec<Vec<I>> = Vec::new();
    if spec.partition_by.is_empty() {
        buckets.push(items);
    } else {
        for item in items {
            let mut key = Vec::with_capacity(spec.partition_by.len());
            for &k in &spec.partition_by {
                key.push(eval(k, &item)?.checked()?);
            }
            let slot = if let Some(&slot) = index.get(&key) {
                slot
            } else {
                let slot = buckets.len();
                index.insert(key, slot);
                buckets.push(Vec::new());
                slot
            };
            buckets[slot].push(item);
        }
    }

    let needs_rank = spec.slots.iter().any(|s| {
        matches!(
            s,
            AnalyticSlot::Window(WindowOp::Rank | WindowOp::DenseRank)
        )
    });

    let mut out = Vec::new();
    for mut bucket in buckets {
        if !spec.order_by.is_empty() {
            sort_by_keys(&mut bucket, &spec.order_by, &eval)?;
        }
        let len = bucket.len();

        let (ranks, dense_ranks) = if needs_rank {
            let mut keys: Vec<Vec<Scalar>> = Vec::with_capacity(len);
            for item in &bucket {
                let mut k = Vec::with_capacity(spec.order_by.len());
                for s in &spec.order_by {
                    k.push(eval(s.expr, item)?.checked()?);
                }
                keys.push(k);
            }
            let mut r = vec![1u64; len];
            let mut dr = vec![1u64; len];
            for i in 1..len {
                let tied = keys[i]
                    .iter()
                    .zip(&keys[i - 1])
                    .all(|(a, b)| cmp_for_sort(a, b) == Ordering::Equal);
                if tied {
                    r[i] = r[i - 1];
                    dr[i] = dr[i - 1];
                } else {
                    r[i] = (i + 1) as u64;
                    dr[i] = dr[i - 1] + 1;
                }
            }
            (r, dr)
        } else {
            (Vec::new(), Vec::new())
        };

        // Pre-evaluate every slot operand across the ordered partition once.
        let mut slot_inputs: Vec<Vec<Scalar>> = Vec::with_capacity(spec.slots.len());
        for slot in &spec.slots {
            if let Some(expr) = slot.expr() {
                let mut col = Vec::with_capacity(len);
                for item in &bucket {
                    col.push(eval(expr, item)?.checked()?);
                }
                slot_inputs.push(col);
            } else {
                slot_inputs.push(Vec::new());
            }
        }

        let mut part_rows: Vec<Vec<Scalar>> = (0..len)
            .map(|_| Vec::with_capacity(spec.slots.len()))
            .collect();

        for (slot_idx, slot) in spec.slots.iter().enumerate() {
            let col = &slot_inputs[slot_idx];
            match *slot {
                AnalyticSlot::Row(_) => {
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        row.push(col[i].clone());
                    }
                }
                AnalyticSlot::Window(WindowOp::RowNumber) => {
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        row.push(Scalar::U64((i + 1) as u64));
                    }
                }
                AnalyticSlot::Window(WindowOp::Rank) => {
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        row.push(Scalar::U64(ranks[i]));
                    }
                }
                AnalyticSlot::Window(WindowOp::DenseRank) => {
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        row.push(Scalar::U64(dense_ranks[i]));
                    }
                }
                AnalyticSlot::Window(WindowOp::Lag { offset, .. }) => {
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        let off = usize::try_from(offset).unwrap_or(usize::MAX);
                        let val = i
                            .checked_sub(off)
                            .and_then(|src| col.get(src))
                            .cloned()
                            .unwrap_or(Scalar::Null);
                        row.push(val);
                    }
                }
                AnalyticSlot::Window(WindowOp::Lead { offset, .. }) => {
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        let off = usize::try_from(offset).unwrap_or(usize::MAX);
                        let val = i
                            .checked_add(off)
                            .and_then(|src| col.get(src))
                            .cloned()
                            .unwrap_or(Scalar::Null);
                        row.push(val);
                    }
                }
                AnalyticSlot::Window(
                    op @ (WindowOp::Count(frame)
                    | WindowOp::Sum { frame, .. }
                    | WindowOp::Min { frame, .. }
                    | WindowOp::Max { frame, .. }
                    | WindowOp::Avg { frame, .. }),
                ) => {
                    let agg_op = match op {
                        WindowOp::Count(_) => AggregateOp::Count,
                        WindowOp::Sum { expr, total, .. } => AggregateOp::Sum { expr, total },
                        WindowOp::Min { expr, .. } => AggregateOp::Min { expr },
                        WindowOp::Max { expr, .. } => AggregateOp::Max { expr },
                        WindowOp::Avg { expr, .. } => AggregateOp::Avg { expr },
                        _ => unreachable!(),
                    };
                    for (i, row) in part_rows.iter_mut().enumerate() {
                        let mut acc = AggregateAcc::from_op(agg_op);
                        if let Some((lo, hi)) = frame_range(i, len, frame) {
                            if matches!(agg_op, AggregateOp::Count) {
                                for _ in lo..=hi {
                                    acc.step_scalar(Scalar::Null)?;
                                }
                            } else {
                                for item in &col[lo..=hi] {
                                    acc.step_scalar(item.clone())?;
                                }
                            }
                        }
                        row.push(acc.finish()?);
                    }
                }
            }
        }
        out.extend(part_rows);
    }
    Ok(out)
}

fn frame_range(i: usize, len: usize, frame: WindowFrame) -> Option<(usize, usize)> {
    let ii = i as i128;
    let max_i = (len as i128) - 1;
    let resolve = |bound: FrameBound| match bound {
        FrameBound::UnboundedPreceding => 0i128,
        FrameBound::Preceding(n) => ii - i128::from(n),
        FrameBound::CurrentRow => ii,
        FrameBound::Following(n) => ii + i128::from(n),
        FrameBound::UnboundedFollowing => max_i,
    };
    let lo = resolve(frame.start).max(0);
    let hi = resolve(frame.end).min(max_i);
    (lo <= hi).then_some((lo as usize, hi as usize))
}

impl LogicalStage {
    pub(crate) fn is_barrier(&self) -> bool {
        matches!(
            self,
            Self::Sort(_) | Self::Group(_) | Self::GroupWindow(_) | Self::Analytic(_)
        )
    }
}

// Every expression sees the original row, even when an earlier output
// returns one of its operands. Reuse the emptied input for the next result.
#[derive(Default)]
pub(super) struct RowOutput {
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

/// Projects finalized group slot `rows` through `projections` for `generation`.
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
