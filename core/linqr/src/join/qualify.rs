//! Membership tests reuse the right branch. No per-parent executor is needed.
use super::*;
use crate::group::{append_slots, Measure, TotalOf};
use crate::query::{IntoFilter, IntoSelect};

#[doc(hidden)]
pub enum Test<T: Queryable> {
    Exists,
    Every(Rule<T>),
    Compare(LogicalPlan<T>, CmpOp, Scalar),
}

impl<T: Queryable> From<()> for Test<T> {
    fn from(_: ()) -> Self { Self::Exists }
}

/// A per-parent sum waiting for its threshold.
pub struct RelatedSum<I: JoinInput, P, F, V> {
    edge: Relationship<I, P, F>,
    measure: LogicalPlan<I::Row>,
    output: PhantomData<fn() -> V>,
}

impl<I: JoinInput, P, F> Relationship<I, P, F> {
    /// Limit related rows, preserving every input role for later rebinding.
    pub fn query<R: IntoFilter<I::Row>>(
        self, f: impl Fn(&<I::Row as Queryable>::Proxy) -> R,
    ) -> Relationship<Query<I::Source, I::Row, WholeRow, Bound<I::Spec, I::Handles>>, P, F> {
        let (branch, handles) = self.input.into_branch();
        let input = Query::from_input(
            Bound { spec: branch.input, handles },
            Plan::<I::Row>::from_logical(branch.plan).query(f),
        );
        Relationship { input, key: self.key, criterion: (), proxy: PhantomData }
    }

    fn require(self, criterion: Test<I::Row>) -> Relationship<I, P, F, Test<I::Row>> {
        Relationship { input: self.input, key: self.key, criterion, proxy: PhantomData }
    }

    /// Require at least `n` matching children. Zero admits every parent.
    pub fn at_least(self, n: usize) -> Relationship<I, P, F, Test<I::Row>> {
        let (plan, _) = I::Row::plan().aggregate(|g| g.count()).into_parts();
        self.require(Test::Compare(plan, CmpOp::Ge, Scalar::U64(n as u64)))
    }

    /// No matching child may fail the rule. This includes parents without children.
    pub fn every<R: IntoFilter<I::Row>>(
        self, f: impl Fn(&<I::Row as Queryable>::Proxy) -> R,
    ) -> Relationship<I, P, F, Test<I::Row>> {
        self.require(Test::Every(Rule::empty().unless(f)))
    }

    pub fn sum<M: IntoSelect<I::Row>>(
        self, f: impl Fn(&<I::Row as Queryable>::Proxy) -> M,
    ) -> RelatedSum<I, P, F, TotalOf<M::Out>>
    where
        M::Out: Measure,
        <M::Out as Measure>::Base: Summable,
    {
        let (plan, _) = I::Row::plan().sum(f).into_parts();
        RelatedSum { edge: self, measure: plan, output: PhantomData }
    }
}

impl<I: JoinInput, P, F, V: SumTotal> RelatedSum<I, P, F, V> {
    /// Compare the sum of each parent's matching rows, including zero for no rows.
    pub fn above(self, threshold: V) -> Relationship<I, P, F, Test<I::Row>> {
        self.edge.require(Test::Compare(self.measure, CmpOp::Gt, threshold.to_scalar()))
    }
}

impl<L: Queryable, R: Queryable, A, B> RelatedPlan<Branch<L, A>, Branch<R, B>> {
    pub(super) fn new(
        left: Branch<L, A>, mut right: Branch<R, B>, on: Result<JoinExpression, EvalError>,
        test: Test<R>, mut presence: bool,
    ) -> Self {
        let on = match test {
            Test::Exists => on,
            Test::Every(failures) => {
                presence = !presence;
                right.plan = Plan::<R>::from_logical(right.plan).append_logical(&failures);
                on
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
        Self { left, right, on, presence }
    }
}
