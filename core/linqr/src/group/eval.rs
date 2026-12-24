use super::*;
use super::shapes::*;

// ============================================================================
// Whole-query measures & in-memory aggregate evaluation
// ============================================================================

/// The widened accumulator type for a numeric column or an optional numeric column.
pub type TotalOf<C> = <<C as Measure>::Base as Summable>::Total;

/// Measures available to a whole-query `aggregate` closure.
pub struct Summary<'a, T: Queryable, O = T, M = WholeRow> {
    owner: BuilderId,
    plan: RefCell<&'a mut Plan<T, O, M>>,
}

impl<T: Queryable, O: Queryable, M> Summary<'_, T, O, M> {
    fn lower_one<P: IntoSelect<O>, F: Fn(&O::Proxy) -> P>(&self, f: F) -> ExprId {
        let mut plan = self.plan.borrow_mut();
        match plan.measure(f) {
            MeasureExpr::SourceField(fid) => plan.logical.field_expr(fid),
            MeasureExpr::Expression(expr) => expr,
        }
    }

    /// Counts every selected row, including those with null measure values.
    pub fn count(&self) -> Count {
        Count { owner: self.owner }
    }

    /// Adds the non-null values of the selector with checked arithmetic.
    pub fn sum<P, F>(&self, f: F) -> Sum<TotalOf<P::Out>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        Sum {
            owner: self.owner,
            measure: self.plan.borrow_mut().measure(f),
            _value: PhantomData,
        }
    }

    /// The mean of non-null numeric values as `Option<f64>`.
    pub fn avg<P, F>(&self, f: F) -> Avg
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        Avg {
            owner: self.owner,
            expr: self.lower_one(f),
        }
    }

    /// The smallest non-null value, or `None`.
    pub fn min<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        Extreme {
            owner: self.owner,
            expr: self.lower_one(f),
            largest: false,
            _value: PhantomData,
        }
    }

    /// The largest non-null value, or `None`.
    pub fn max<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        Extreme {
            owner: self.owner,
            expr: self.lower_one(f),
            largest: true,
            _value: PhantomData,
        }
    }
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    pub fn sum<P, F>(&self, f: F) -> Question<T, Measures<TotalOf<P::Out>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        self.aggregate(|g| g.sum(f))
    }

    pub fn avg<P, F>(&self, f: F) -> Question<T, Measures<Option<f64>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        self.aggregate(|g| g.avg(f))
    }

    pub fn min<P, F>(&self, f: F) -> Question<T, Measures<Option<<P::Out as Measure>::Base>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        self.aggregate(|g| g.min(f))
    }

    pub fn max<P, F>(&self, f: F) -> Question<T, Measures<Option<<P::Out as Measure>::Base>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        self.aggregate(|g| g.max(f))
    }

    /// Ask for measures together, for example `open.aggregate(|g| (g.count(), g.sum(|t| t.points)))`.
    /// The question can be reused under different source scopes.
    pub fn aggregate<Sh: SummaryShape>(
        &self,
        build: impl FnOnce(&Summary<'_, T, O, M>) -> Sh,
    ) -> Question<T, Measures<Sh::Out>> {
        self.clone().reduce(build)
    }

    pub(crate) fn reduce<Sh: SummaryShape>(
        mut self,
        build: impl FnOnce(&Summary<'_, T, O, M>) -> Sh,
    ) -> Question<T, Measures<Sh::Out>> {
        let owner = BuilderId::new();
        let shape = build(&Summary { owner, plan: RefCell::new(&mut self) });
        let ops = crate::question::Operations::build(|emit| {
            if shape.belongs_to(owner) {
                shape.push_ops(&mut |fid| self.logical.field_expr(fid), emit);
            } else {
                self.logical.data_mut().arena.refuse(CaptureError::ForeignCapture);
            }
        });
        Question::reduce(self.logical, ops)
    }
}

// ============================================================================
// In-memory aggregate evaluation
// ============================================================================

/// A synchronous fold borrows its plan. A running feed owns it.
#[doc(hidden)]
pub struct MeasureFold<'a, T: Queryable, Out> {
    plan: Cow<'a, LogicalPlan<T>>,
    accs: Vec<AggregateAcc>,
    output: PhantomData<fn() -> Out>,
}

impl<'a, T: Queryable, Out: FromRow> MeasureFold<'a, T, Out> {
    pub fn new(question: &'a Question<T, Measures<Out>>) -> Self {
        Self::start(Cow::Borrowed(question.plan()))
    }

    pub fn owned(question: Question<T, Measures<Out>>) -> Self {
        Self::start(Cow::Owned(question.into_parts().0))
    }

    fn start(plan: Cow<'a, LogicalPlan<T>>) -> Self {
        let accs = plan.measures().iter().copied().map(AggregateAcc::from_op).collect();
        Self { plan, accs, output: PhantomData }
    }

    fn step(&mut self, read: impl Fn(&PlanArena, ExprId) -> Result<Scalar, EvalError>) -> Result<(), EvalError> {
        let plan = &self.plan;
        AggregateAcc::step_row(&mut self.accs, plan.measures(), plan.projection_checks(), |id| read(plan.arena(), id))
    }

    pub fn push_row(&mut self, row: &T) -> Result<(), EvalError> {
        self.step(|arena, id| value(arena, id, row))
    }

    fn decode(accs: impl Iterator<Item = AggregateAcc>) -> Result<Out, EvalError> {
        let mut scalars = accs.map(AggregateAcc::finish).collect::<Result<Vec<_>, _>>()?;
        Ok(Out::take_row(&mut scalars)?)
    }

    pub fn snapshot(&self) -> Result<Out, EvalError> {
        Self::decode(self.accs.iter().cloned())
    }

    pub fn finish(self) -> Result<Out, EvalError> {
        Self::decode(self.accs.into_iter())
    }
}

pub(crate) fn eval_mem_aggregate<S: MemSource, Out: FromRow>(
    source: S,
    question: &Question<S::Entity, Measures<Out>>,
) -> Result<Out, EvalError> {
    let plan = question.plan();
    if plan.has_group() {
        let (generation, rows) = crate::collections::grouped_population(source, plan, usize::MAX, None)?;
        let mut fold = MeasureFold::new(question);
        for row in &rows {
            fold.step(|a, id| eval_group_row(&a.nodes, &a.params, id, generation, row))?;
        }
        return fold.finish();
    }
    // A direct reader can skip the general fold only when there are no
    // preceding output checks to interleave with the measure.
    let ops = if plan.projection_checks().next().is_none() { plan.measures() } else { &[] };
    // A saved sum and a count/sum pair share the immediate checked fold.
    let single = match ops {
        [AggregateOp::Sum { expr, total }] => Some((*expr, *total, false)),
        [AggregateOp::Count, AggregateOp::Sum { expr, total }] => Some((*expr, *total, true)),
        _ => None,
    };
    if let Some((expr, total, count_rows)) = single {
        let (n, sum) = fold_sum_scalar(source, plan, expr, total, count_rows)?;
        let mut iter = count_rows
            .then_some(Scalar::U64(n))
            .into_iter()
            .chain(std::iter::once(sum));
        return Ok(Out::try_from_row(&mut iter)?);
    }
    // Fast path for single-measure `min` / `max` / `avg` via `FoldColumn` direct field visitor.
    if let [op] = ops {
        if let Some(expr) = op.expr() {
            let mut acc = AggregateAcc::from_op(*op);
            let (source, selection) = prepare(source, plan)?;
            let consumer = FoldColumn {
                source,
                selection,
                count_rows: false,
                observe: &mut |val| acc.step_scalar(val),
            };
            consumer.measure(plan, expr)?;
            let out_scalar = acc.finish()?;
            return Ok(Out::try_from_row(&mut std::iter::once(out_scalar))?);
        }
    }
    // General single-pass multi-measure fold over 64-row selection blocks.
    let (source, mut selection) = prepare(source, plan)?;
    let mut fold = MeasureFold::new(question);
    selection.blocks(source, |rows, mask| {
        rows.visit(mask, |row| fold.push_row(row))?;
        Ok(true)
    })?;
    fold.finish()
}

struct FoldColumn<'a, 'f, S: MemSource> {
    source: S,
    selection: Selection<'a, S::Entity>,
    count_rows: bool,
    observe: &'f mut dyn FnMut(Scalar) -> Result<(), EvalError>,
}

impl<S: MemSource> FoldColumn<'_, '_, S> {
    #[inline(never)]
    fn measure(self, plan: &LogicalPlan<S::Entity>, expr: ExprId) -> Result<u64, EvalError> {
        let arena = plan.arena();
        match arena.node(expr) {
            ExprNode::Field(field) => S::Entity::visit_column(*field, self),
            ExprNode::Arith(op, left, right) => {
                let binding = match (arena.node(*left), arena.node(*right)) {
                    (ExprNode::Field(field), ExprNode::Param(param)) => {
                        Some((*field, *param, true))
                    }
                    (ExprNode::Param(param), ExprNode::Field(field)) => {
                        Some((*field, *param, false))
                    }
                    _ => None,
                };
                if let Some((field, parameter, field_on_left)) = binding {
                    if let Scalar::I64(argument) = arena.params[parameter.0 as usize] {
                        let FoldColumn {
                            source,
                            selection,
                            count_rows,
                            observe,
                        } = self;
                        let mut adapted = |value: Scalar| {
                            observe(match value {
                                Scalar::I64(n) if field_on_left => {
                                    Scalar::I64(op.checked(n, argument)?)
                                }
                                Scalar::I64(n) => Scalar::I64(op.checked(argument, n)?),
                                Scalar::Null => Scalar::Null,
                                _ => unreachable!("checked arithmetic has an integer operand"),
                            })
                        };
                        return S::Entity::visit_column(
                            field,
                            FoldColumn {
                                source,
                                selection,
                                count_rows,
                                observe: &mut adapted,
                            },
                        );
                    }
                }
                self.run(|row| value(arena, expr, row))
            }
            _ => self.run(|row| value(arena, expr, row)),
        }
    }

    fn run(
        mut self,
        read: impl Fn(&S::Entity) -> Result<Scalar, EvalError>,
    ) -> Result<u64, EvalError> {
        let mut count = 0;
        let count_rows = self.count_rows;
        let observe = self.observe;
        self.selection.blocks(self.source, |rows, mask| {
            if count_rows {
                count += u64::from(mask.count_ones());
            }
            rows.visit(mask, |row| observe(read(row)?))?;
            Ok(true)
        })?;
        Ok(count)
    }
}

impl<S: MemSource> ColumnVisitor<S::Entity> for FoldColumn<'_, '_, S> {
    type Out = Result<u64, EvalError>;
    fn column<C: ColumnType>(self, read: impl Fn(&S::Entity) -> &C) -> Self::Out {
        self.run(|row| read(row).to_scalar().finite())
    }
    fn indirect(self, field: crate::ir::FieldId) -> Self::Out {
        self.run(|row| row.field_scalar(field).finite())
    }
}

struct FoldIntSum<'a, S: MemSource> {
    source: S,
    selection: Selection<'a, S::Entity>,
    total: ValueKind,
    count_rows: bool,
}

impl<S: MemSource> FoldIntSum<'_, S> {
    fn run_scalar(
        mut self,
        read: impl Fn(&S::Entity) -> Result<Scalar, EvalError>,
    ) -> Result<(u64, Scalar), EvalError> {
        let mut count = 0;
        let count_rows = self.count_rows;
        let mut acc = AggregateAcc::from_op(AggregateOp::Sum {
            expr: ExprId(0),
            total: self.total,
        });
        self.selection.blocks(self.source, |rows, mask| {
            if count_rows {
                count += u64::from(mask.count_ones());
            }
            rows.visit(mask, |row| acc.step_scalar(read(row)?))?;
            Ok(true)
        })?;
        Ok((count, acc.finish()?))
    }
}

impl<S: MemSource> ColumnVisitor<S::Entity> for FoldIntSum<'_, S> {
    type Out = Result<(u64, Scalar), EvalError>;
    fn column<C: ColumnType>(mut self, read: impl Fn(&S::Entity) -> &C) -> Self::Out {
        if crate::entity::is_primitive_integer::<C>() {
            match (self.total, C::COL) {
                (ValueKind::I64, crate::entity::ColType::I64) => {
                    let mut count = 0;
                    let count_rows = self.count_rows;
                    let mut sum: i128 = 0;
                    self.selection.blocks(self.source, |rows, mask| {
                        if count_rows {
                            count += u64::from(mask.count_ones());
                        }
                        let block = C::sum_signed_block(rows, mask, &read)
                            .expect("primitive signed integer supplies sum_signed_block");
                        sum = sum
                            .checked_add(block)
                            .ok_or(EvalError::ArithmeticOverflow)?;
                        Ok(true)
                    })?;
                    let value = i64::try_from(sum).map_err(|_| EvalError::ArithmeticOverflow)?;
                    return Ok((count, Scalar::I64(value)));
                }
                (ValueKind::U64, crate::entity::ColType::U64) => {
                    let mut count = 0;
                    let count_rows = self.count_rows;
                    let mut sum: u128 = 0;
                    self.selection.blocks(self.source, |rows, mask| {
                        if count_rows {
                            count += u64::from(mask.count_ones());
                        }
                        let block = C::sum_unsigned_block(rows, mask, &read)
                            .expect("primitive u64 supplies sum_unsigned_block");
                        sum = sum
                            .checked_add(block)
                            .ok_or(EvalError::ArithmeticOverflow)?;
                        Ok(true)
                    })?;
                    let value = u64::try_from(sum).map_err(|_| EvalError::ArithmeticOverflow)?;
                    return Ok((count, Scalar::U64(value)));
                }
                _ => {}
            }
        }
        self.run_scalar(|row| read(row).to_scalar().finite())
    }

    fn indirect(self, field: crate::ir::FieldId) -> Self::Out {
        self.run_scalar(|row| row.field_scalar(field).finite())
    }
}

#[inline(never)]
fn fold_sum_scalar<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    expr: ExprId,
    total: ValueKind,
    count_rows: bool,
) -> Result<(u64, Scalar), EvalError> {
    let (source, selection) = prepare(source, plan)?;
    if matches!(total, ValueKind::I64 | ValueKind::U64) {
        if let ExprNode::Field(field) = plan.arena().node(expr) {
            return S::Entity::visit_column(
                *field,
                FoldIntSum {
                    source,
                    selection,
                    total,
                    count_rows,
                },
            );
        }
    }
    let mut acc = AggregateAcc::from_op(AggregateOp::Sum { expr, total });
    let count = FoldColumn {
        source,
        selection,
        count_rows,
        observe: &mut |val| acc.step_scalar(val),
    }
    .measure(plan, expr)?;
    Ok((count, acc.finish()?))
}

