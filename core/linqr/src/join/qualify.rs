//! Qualify a relationship by grouping its existing right branch on the join key.
//! The left side still uses an ordinary semi-join, preserving its multiplicity.
use super::*;
use crate::group::{append_slots, Measure, TotalOf};
use crate::query::{IntoFilter, IntoSelect};

pub struct Qualified<T>(pub(super) Option<Criterion>, PhantomData<fn() -> T>);

impl<T> From<()> for Qualified<T> {
    fn from(_: ()) -> Self {
        Self(None, PhantomData)
    }
}

pub struct RelatedSum<T, V> {
    measure: (PlanArena, AggregateOp),
    output: PhantomData<fn() -> (T, V)>,
}

pub(super) struct Criterion {
    measure: (PlanArena, AggregateOp),
    comparison: CmpOp,
    threshold: Scalar,
}

impl Criterion {
    pub(super) fn apply<T: Queryable>(
        self,
        plan: &mut LogicalPlan<T>,
        keys: &[FieldId],
    ) -> Result<(), EvalError> {
        let (src, op) = self.measure;
        if let Some(e) = src.capture_error() {
            return Err(EvalError::Capture(e));
        }
        let key_exprs: Vec<ExprId> = keys.iter().map(|&k| plan.field_expr(k)).collect();
        let measure = op.import_into(&mut plan.data_mut().arena, &src);
        let mut slots: Vec<GroupSlot> = (0..key_exprs.len())
            .map(GroupSlot::Key)
            .collect();
        slots.push(GroupSlot::Aggregate(measure));
        append_slots(plan, key_exprs, slots, false);
        let data = plan.data_mut();
        let output = data.projections.pop().expect("measure slot");
        let condition = data
            .arena
            .compare_literal(self.comparison, output, self.threshold);
        data.stages.push(LogicalStage::Filter(condition));
        data.refresh_mask();
        plan.validate()
    }
}

pub struct Matches<T>(pub(super) PhantomData<fn() -> T>);

pub struct Having<I: JoinInput>(pub(super) I, pub(super) Qualified<I::Row>);
impl<I: JoinInput> Having<I> {
    pub fn on<F>(
        self,
        predicate: F,
    ) -> Relationship<I, <I::Row as Queryable>::Proxy, F, Qualified<I::Row>> {
        Relationship {
            input: self.0,
            predicate,
            proxy: PhantomData,
            criterion: self.1,
        }
    }

    pub fn via<A: Queryable>(
        self,
        rel: Rel<A, I::Row>,
    ) -> Relationship<
        I,
        <I::Row as Queryable>::Proxy,
        fn(&A::Proxy, &<I::Row as Queryable>::Proxy) -> bool,
        Qualified<I::Row>,
    > {
        Relationship {
            input: self.0,
            predicate: rel.0,
            proxy: PhantomData,
            criterion: self.1,
        }
    }
}

impl<T: Queryable> Matches<T> {
    /// Match a nonempty group containing at least n related rows.
    pub fn at_least(self, n: usize) -> Qualified<T> {
        Qualified(
            Some(Criterion {
                measure: (PlanArena::default(), AggregateOp::Count),
                comparison: CmpOp::Ge,
                threshold: Scalar::U64(n as u64),
            }),
            PhantomData,
        )
    }

    /// Require a match and that every related row satisfies the predicate.
    pub fn every<R: IntoFilter<T>>(
        self,
        f: impl Fn(&<T as Queryable>::Proxy) -> R,
    ) -> Qualified<T> {
        let mut arena = PlanArena::for_schema(T::schema());
        let predicate = R::lower(&mut arena, f);
        let yes = arena.bind_param(Scalar::I64(1));
        let no = arena.bind_param(Scalar::I64(0));
        let expr = arena.intern(ExprNode::CaseWhen {
            arms: vec![(predicate, yes)],
            else_expr: no,
        });
        Qualified(
            Some(Criterion {
                measure: (arena, AggregateOp::Min { expr }),
                comparison: CmpOp::Eq,
                threshold: Scalar::I64(1),
            }),
            PhantomData,
        )
    }

    pub fn sum<M: IntoSelect<T>>(
        self,
        f: impl Fn(&<T as Queryable>::Proxy) -> M,
    ) -> RelatedSum<T, TotalOf<M::Out>>
    where
        M::Out: Measure,
        <M::Out as Measure>::Base: Summable,
    {
        let (plan, ops) = T::plan().sum(f).into_parts();
        RelatedSum {
            measure: (plan.arena().clone(), ops.ops()[0]),
            output: PhantomData,
        }
    }
}

impl<T, V: SumTotal> RelatedSum<T, V> {
    pub fn above(self, threshold: V) -> Qualified<T> {
        Qualified(
            Some(Criterion {
                measure: self.measure,
                comparison: CmpOp::Gt,
                threshold: threshold.to_scalar(),
            }),
            PhantomData,
        )
    }
}
