use super::*;
use super::futures::*;

// ============================================================================
// 1. `InMemory` implementations (`MemSource`)
// ============================================================================

impl<S, Mode, Mon> QuestionSync<S, Mon, InMemory> for AllOp<S::Entity, Mode>
where
    S: MemSource<Family = InMemory>,
    Mode: WholeRowMode,
{
    type Item = S::Item;
    type Output = Vec<S::Item>;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Vec<S::Item>, RunReport), EvalError>
    where
        Mon: Observe<S::Item>,
    {
        collections::exec_mem_whole_all(source, question.plan(), monitor)
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for AllOp<Out, Projected>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = Out;
    type Output = Vec<Out>;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Vec<Out>, RunReport), EvalError>
    where
        Mon: Observe<Out>,
    {
        collections::exec_mem_projected_all(source, question.plan(), monitor)
    }
}

impl<S, Mode, Mon> QuestionSync<S, Mon, InMemory> for FirstOp<S::Entity, Mode>
where
    S: MemSource<Family = InMemory>,
    Mode: WholeRowMode,
{
    type Item = S::Item;
    type Output = Option<S::Item>;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Option<S::Item>, RunReport), EvalError>
    where
        Mon: Observe<S::Item>,
    {
        collections::exec_mem_whole_one(source, question.plan(), monitor)
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for FirstOp<Out, Projected>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = Out;
    type Output = Option<Out>;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Option<Out>, RunReport), EvalError>
    where
        Mon: Observe<Out>,
    {
        collections::exec_mem_projected_one(source, question.plan(), monitor)
    }
}

impl<S, Out, Dest, Mode, Mon> QuestionSync<S, Mon, InMemory> for CollectOp<Out, Dest, Mode>
where
    S: MemSource<Family = InMemory>,
    Dest: MemCollect<S, Out, Mode>,
{
    type Item = Dest::Item;
    type Output = Dest;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Dest, RunReport), EvalError>
    where
        Mon: Observe<Dest::Item>,
    {
        Dest::collect_mem(source, question.plan().clone(), monitor)
    }
}

impl<S, Mon, C: CountAnswer> QuestionSync<S, Mon, InMemory> for C
where
    S: MemSource<Family = InMemory>,
{
    type Item = C::Value;
    type Output = C::Value;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(C::Value, RunReport), EvalError>
    where
        Mon: Observe<C::Value>,
    {
        run_sync_scalar(monitor, || {
            collections::mem_count(source, question.plan()).map(|n| question.terminal().finish(n))
        })
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for Measures<Out>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = Out;
    type Output = Out;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Out, RunReport), EvalError>
    where
        Mon: Observe<Out>,
    {
        run_sync_scalar(monitor, || crate::group::eval_mem_aggregate(source, question))
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for SeekOp<Out>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error = SeekError<EvalError>;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(SeekPage<Out>, RunReport), SeekError<EvalError>>
    where
        Mon: Observe<SeekPage<Out>>,
    {
        run_sync_scalar(monitor, || {
            let layout = question.layout()?;
            let (rows, _) =
                collections::exec_mem_projected_all::<S, ScalarRow, ()>(source, question.plan(), ())
                    .map_err(SeekError::Source)?;
            layout
                .finish(rows.into_iter().map(ScalarRow::into_vec))
                .map_err(|e| SeekError::Source(EvalError::Decode(e)))
        })
    }
}

#[cfg(feature = "policy")]
impl<S, Mon> QuestionSync<S, Mon, InMemory> for AuditOp<S::Entity>
where
    S: MemSource<Family = InMemory>,
    S::Entity: FromRow,
{
    type Item = (S::Entity, Vec<crate::policy::Violation>);
    type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
    type Error = EvalError;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), EvalError>
    where
        Mon: Observe<Self::Item>,
    {
        let policy = &question.terminal().policy;
        run_sync_rows(
            monitor,
            || {
                let (rows, _) =
                    collections::exec_mem_projected_all::<S, S::Entity, ()>(source, question.plan(), ())?;
                Ok(rows
                    .into_iter()
                    .map(|row| {
                        let violations = policy.explain(&row);
                        (row, violations)
                    })
                    .collect())
            },
            Ok,
        )
    }
}

