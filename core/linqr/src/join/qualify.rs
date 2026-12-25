//! Membership tests reuse the right branch. No per-parent executor is needed.
use super::*;
use crate::group::{Measure, TotalOf, append_slots};
use crate::query::{IntoFilter, IntoSelect};

#[doc(hidden)]
pub enum Test<T: Queryable> {
    Exists,
    Every(Rule<T>),
    EveryPair(Result<JoinExpression, EvalError>),
    Compare(LogicalPlan<T>, CmpOp, Scalar),
}

impl<T: Queryable> From<()> for Test<T> {
    fn from((): ()) -> Self {
        Self::Exists
    }
}

/// A per-parent sum waiting for its threshold.
pub struct RelatedSum<I: JoinInput, P, F, V, Tag = ()> {
    edge: Relationship<I, P, F, (), Tag>,
    measure: LogicalPlan<I::Row>,
    output: PhantomData<fn() -> V>,
}

impl<I: JoinInput, P, F, Tag> Relationship<I, P, F, (), Tag> {
    fn require(self, criterion: Test<I::Row>) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        Relationship {
            input: self.input,
            key: self.key,
            criterion,
            proxy: PhantomData,
            left: PhantomData,
        }
    }

    /// Require at least `n` matching children. Zero admits every parent.
    pub fn at_least(self, n: usize) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        let (plan, _) = I::Row::plan().aggregate(|g| g.count()).into_parts();
        self.require(Test::Compare(plan, CmpOp::Ge, Scalar::U64(n as u64)))
    }

    /// Require at most `n` matching children (including zero).
    pub fn at_most(self, n: usize) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        let (plan, _) = I::Row::plan().aggregate(|g| g.count()).into_parts();
        self.require(Test::Compare(plan, CmpOp::Le, Scalar::U64(n as u64)))
    }

    /// Require exactly `n` matching children. Zero matches parents with no matching children.
    pub fn exactly(self, n: usize) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        let (plan, _) = I::Row::plan().aggregate(|g| g.count()).into_parts();
        self.require(Test::Compare(plan, CmpOp::Eq, Scalar::U64(n as u64)))
    }

    /// No matching child may fail the rule. This includes parents without children.
    pub fn every<R: IntoFilter<I::Row>>(
        self,
        f: impl Fn(&<I::Row as Queryable>::Proxy) -> R,
    ) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        self.require(Test::Every(Rule::empty().unless(f)))
    }

    /// Selects a numeric expression on matching child rows to sum and compare per parent.
    pub fn sum<M: IntoSelect<I::Row>>(
        self,
        f: impl Fn(&<I::Row as Queryable>::Proxy) -> M,
    ) -> RelatedSum<I, P, F, TotalOf<M::Out>, Tag>
    where
        M::Out: Measure,
        <M::Out as Measure>::Base: Summable,
    {
        let (plan, _) = I::Row::plan().sum(f).into_parts();
        RelatedSum {
            edge: self,
            measure: plan,
            output: PhantomData,
        }
    }
}

impl<I: JoinInput, P, F, V: SumTotal, Tag> RelatedSum<I, P, F, V, Tag> {
    /// Compare the sum of each parent's matching rows (`sum > threshold`), including zero for no rows.
    pub fn above(self, threshold: V) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        self.edge.require(Test::Compare(
            self.measure,
            CmpOp::Gt,
            threshold.to_scalar(),
        ))
    }

    /// Compare the sum of each parent's matching rows (`sum >= threshold`), including zero for no rows.
    pub fn at_least(self, threshold: V) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        self.edge.require(Test::Compare(
            self.measure,
            CmpOp::Ge,
            threshold.to_scalar(),
        ))
    }

    /// Compare the sum of each parent's matching rows (`sum < threshold`), including zero for no rows.
    pub fn below(self, threshold: V) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        self.edge.require(Test::Compare(
            self.measure,
            CmpOp::Lt,
            threshold.to_scalar(),
        ))
    }

    /// Compare the sum of each parent's matching rows (`sum <= threshold`), including zero for no rows.
    pub fn at_most(self, threshold: V) -> Relationship<I, P, F, Test<I::Row>, Tag> {
        self.edge.require(Test::Compare(
            self.measure,
            CmpOp::Le,
            threshold.to_scalar(),
        ))
    }
}

impl<I: JoinInput, P, F, L: Queryable> Relationship<I, P, F, (), L> {
    /// No matching `(parent, child)` pair may fail the correlated predicate.
    /// Parents without matching children qualify vacuously.
    pub fn every_with<O: IntoFilter<Pair<L, I::Row>>>(
        self,
        f: impl Fn(&L::Proxy, &<I::Row as Queryable>::Proxy) -> O,
    ) -> Relationship<I, P, F, Test<I::Row>, L> {
        self.require(Test::EveryPair(predicate::<Pair<L, I::Row>, O>(|p| {
            f(&p.0, &p.1)
        })))
    }
}

impl<L: Queryable, R: Queryable, A, B> RelatedPlan<Branch<L, A>, Branch<R, B>> {
    pub(super) fn new(
        left: Branch<L, A>,
        mut right: Branch<R, B>,
        on: Result<JoinExpression, EvalError>,
        test: Test<R>,
        mut presence: bool,
    ) -> Self {
        let on = match test {
            Test::Exists => on,
            Test::Every(failures) => {
                presence = !presence;
                right.plan = Plan::<R>::from_logical(right.plan).append_logical(&failures);
                on
            }
            Test::EveryPair(pred) => {
                presence = !presence;
                on.and_then(|on| {
                    let pred = pred?;
                    if let Some(error) = on.arena.capture_error() {
                        return Err(EvalError::Capture(error));
                    }
                    if let Some(error) = pred.arena.capture_error() {
                        return Err(EvalError::Capture(error));
                    }
                    let mut arena = PlanArena::for_schema(on.schema);
                    let on_id = arena.import_expr(&on.arena, on.root);
                    let pred_id = arena.import_expr(&pred.arena, pred.root);
                    let not_pred = arena.mk_negated(pred_id);
                    let combined = arena.mk_and(on_id, not_pred);
                    if let Some(error) = arena.capture_error() {
                        return Err(EvalError::Capture(error));
                    }
                    Ok(JoinExpression {
                        schema: on.schema,
                        arena: Arc::new(arena),
                        root: combined,
                    })
                })
            }
            Test::Compare(src, mut cmp, threshold) => on.and_then(|on| {
                if let Some(error) = src.capture_error() {
                    return Err(EvalError::Capture(error));
                }
                let pairs = on.equality_key_pairs(L::LEAVES)?;
                let op = src.measures()[0];
                // A missing key has no group. If the empty aggregate passes,
                // exclude the groups that fail instead.
                if cmp.test(&op.empty_scalar()?, &threshold) {
                    presence = !presence;
                    cmp = cmp.complement_non_null();
                }
                let plan = &mut right.plan;
                let keys: Vec<_> = pairs.into_iter().map(|(_, k)| plan.field_expr(k)).collect();
                let measure = op.import_into(&mut plan.data_mut().arena, src.arena());
                let mut slots: Vec<_> = (0..keys.len()).map(GroupSlot::Key).collect();
                slots.push(GroupSlot::Aggregate(measure));
                append_slots(plan, keys, slots, false);
                let data = plan.data_mut();
                let output = data.projections.pop().expect("measure slot");
                let condition = data.arena.compare_literal(cmp, output, threshold);
                data.stages.push(LogicalStage::Filter(condition));
                plan.validate()?;
                Ok(on)
            }),
        };
        Self {
            left,
            right,
            on,
            presence,
        }
    }
}
