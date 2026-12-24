use super::*;

fn fail_monitor<Item: ?Sized, Mon: Observe<Item>, Err: Display>(monitor: Mon, err: &Err) {
    if Mon::ACTIVE {
        ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown()).fail(err);
    }
}

// The source already owns every mandatory predicate. Check only the caller's question.
impl<R, S, Mon, F, Op> QuestionSync<R, Mon, GuardedFamily<F>> for Op
where
    R: LinqSource<Entity = S::Entity, Family = GuardedFamily<F>>
        + AsRestricted<Entity = S::Entity, Inner = S>,
    S: LinqSource<Family = F>,
    Op: QuestionSync<S, Mon, F> + Terminal,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = GuardedError<Op::Error>;

    fn answer_sync(
        question: &Question<R::Entity, Self>,
        source: R,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        match source.split_restricted(|cols| cols.check_question(question, true)) {
            Ok(inner) => Op::answer_sync(question, inner, monitor).map_err(GuardedError::Source),
            Err(denied) => {
                let err = GuardedError::Denied(denied);
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                Err(err)
            }
        }
    }
}

impl<R, S, Mon, F, Op, Q> QuestionAsync<R, Mon, GuardedFamily<F>, Q> for Op
where
    R: LinqSource<Entity = S::Entity, Family = GuardedFamily<F>>
        + AsRestricted<Entity = S::Entity, Inner = S>,
    S: LinqSource<Family = F>,
    Q: Binding<Entity = S::Entity, Op = Op>,
    Op: QuestionAsync<S, Mon, F, Q> + Terminal,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = GuardedError<Op::Error>;
    type Fut = PrecheckedFuture<Op::Fut, Self::Error, Op::Error>;

    fn answer_async(binding: Q, source: R, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let q = binding.question();
        let split = source.split_restricted(|cols| cols.check_question(q, true));
        match split {
            Ok(inner) => PrecheckedFuture::Running(
                Op::answer_async(binding, inner, monitor),
                GuardedError::Source,
            ),
            Err(denied) => {
                fail_monitor::<Self::Item, _, _>(monitor, &denied);
                PrecheckedFuture::Failed(Some(GuardedError::Denied(denied)))
            }
        }
    }
}

#[doc(hidden)]
pub struct GuardedNextFuture<Fut>(Fut);

impl<Fut, Item, Err> Future for GuardedNextFuture<Fut>
where
    Fut: Future<Output = Result<Option<Item>, Err>> + Unpin,
{
    type Output = Result<Option<Item>, GuardedError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().0)
            .poll(cx)
            .map_err(GuardedError::Source)
    }
}

#[doc(hidden)]
pub struct GuardedCursor<C>(C);

impl<C: AsyncCursor> AsyncCursor for GuardedCursor<C> {
    type Item = C::Item;
    type Error = GuardedError<C::Error>;
    type NextFuture<'c>
        = GuardedNextFuture<C::NextFuture<'c>>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        self.0.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.0.take_seen_input()
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        GuardedNextFuture(self.0.next_item())
    }
}

#[doc(hidden)]
pub enum GuardedOpenFuture<Fut> {
    Denied(Option<Denied>),
    Opening(Fut),
}

impl<Fut, C, Err> Future for GuardedOpenFuture<Fut>
where
    Fut: Future<Output = Result<(RunFacts, C), Err>> + Unpin,
{
    type Output = Result<(RunFacts, GuardedCursor<C>), GuardedError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this {
            Self::Denied(slot) => Poll::Ready(Err(GuardedError::Denied(
                slot.take().expect("GuardedOpenFuture polled after completion"),
            ))),
            Self::Opening(fut) => Pin::new(fut).poll(cx).map(|res| {
                res.map(|(facts, cursor)| (facts, GuardedCursor(cursor)))
                    .map_err(GuardedError::Source)
            }),
        }
    }
}

// Only the receiver changes. Use the same restricted split as other questions,
// so no cursor can be opened until every column demand has been accepted.
macro_rules! guarded_rows {
    ([$($lt:lifetime),+] $receiver:ty, $scope:ident, $source:ty, |$this:ident, $plan:ident| $facts:expr) => {
        impl<$($lt,)+ S: $scope, O, M> RowSource<O, M> for $receiver
        where
            $source: RowSource<O, M>,
        {
            type Item = <$source as RowSource<O, M>>::Item;
            type Error = GuardedError<<$source as RowSource<O, M>>::Error>;
            type Cursor<'a> = GuardedCursor<<$source as RowSource<O, M>>::Cursor<'a>>
            where Self: 'a, O: 'a, M: 'a;
            type OpenFuture<'a> = GuardedOpenFuture<<$source as RowSource<O, M>>::OpenFuture<'a>>
            where Self: 'a, O: 'a, M: 'a;

            fn initial_facts(&$this, $plan: &LogicalPlan<Self::Entity>) -> RunFacts {
                $facts
            }

            fn open_rows<'a>(self, plan: Plan<Self::Entity, O, M>, total: bool) -> Self::OpenFuture<'a>
            where Self: 'a, O: 'a, M: 'a {
                match self.split_restricted(|cols| cols.check_access(&plan, true)) {
                    Ok(source) => GuardedOpenFuture::Opening(source.open_rows(plan, total)),
                    Err(denied) => GuardedOpenFuture::Denied(Some(denied)),
                }
            }
        }

        impl<$($lt,)+ S: $scope, O, M> SyncRowSource<O, M> for $receiver
        where
            $source: SyncRowSource<O, M>,
        {
            fn open_rows_sync<'a>(self, plan: Plan<Self::Entity, O, M>, total: bool)
                -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
            where Self: 'a, O: 'a, M: 'a {
                let source = self.split_restricted(|cols| cols.check_access(&plan, true))?;
                let (facts, cursor) = source.open_rows_sync(plan, total).map_err(GuardedError::Source)?;
                Ok((facts, GuardedCursor(cursor)))
            }

            fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Self::Item>, Self::Error>
            where Self: 'a, O: 'a, M: 'a {
                <$source as SyncRowSource<O, M>>::next_row_sync(&mut cursor.0)
                    .map_err(GuardedError::Source)
            }
        }
    };
}

guarded_rows!(['g] Restricted<'g, S>, OneShotSource, S,
    |self, plan| self.source.initial_facts(plan));
guarded_rows!(['r, 'g] &'r Restricted<'g, S>, ReusableScope, S::Borrowed<'r>,
    |self, plan| self.source.borrow_source().initial_facts(plan));
guarded_rows!(['g] OwnedRestricted<'g, S>, NarrowScope, S::OwnedSource,
    |self, _plan| RunFacts::unknown());
