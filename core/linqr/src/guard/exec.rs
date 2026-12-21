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
        match source.split_restricted(|cols| cols.check_question(question.plan(), question.terminal())) {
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
        let split = source.split_restricted(|cols| cols.check_question(q.plan(), q.terminal()));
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

impl<'g, S, Out, Mode> RowSource<Out, Mode> for Restricted<'g, S>
where
    S: OneShotSource + RowSource<Out, Mode>,
{
    type Item = S::Item;
    type Error = GuardedError<S::Error>;
    type Cursor<'a>
        = GuardedCursor<S::Cursor<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = GuardedOpenFuture<S::OpenFuture<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn initial_facts(&self, plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        self.source.initial_facts(plan)
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_with_options(plan, true)
    }

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        if let Err(denied) = self.columns.check_access(&plan, true) {
            return GuardedOpenFuture::Denied(Some(denied));
        }
        GuardedOpenFuture::Opening(
            self.source.open_rows_with_options(plan, exact_output_total),
        )
    }
}

impl<'g, S, Out, Mode> SyncRowSource<Out, Mode> for Restricted<'g, S>
where
    S: OneShotSource + SyncRowSource<Out, Mode>,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_sync_with_options(plan, true)
    }

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.columns.check_access(&plan, true)?;
        let (facts, cursor) = self
            .source
            .open_rows_sync_with_options(plan, exact_output_total)
            .map_err(GuardedError::Source)?;
        Ok((facts, GuardedCursor(cursor)))
    }

    fn next_row_sync<'a>(
        cursor: &mut Self::Cursor<'a>,
    ) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        S::next_row_sync(&mut cursor.0).map_err(GuardedError::Source)
    }
}

impl<'r, 'g, S, Out, Mode> RowSource<Out, Mode> for &'r Restricted<'g, S>
where
    S: ReusableScope,
    S::Borrowed<'r>: RowSource<Out, Mode>,
{
    type Item = <S::Borrowed<'r> as RowSource<Out, Mode>>::Item;
    type Error = GuardedError<<S::Borrowed<'r> as RowSource<Out, Mode>>::Error>;
    type Cursor<'a>
        = GuardedCursor<<S::Borrowed<'r> as RowSource<Out, Mode>>::Cursor<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = GuardedOpenFuture<<S::Borrowed<'r> as RowSource<Out, Mode>>::OpenFuture<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn initial_facts(&self, plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        self.source.borrow_source().initial_facts(plan)
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_with_options(plan, true)
    }

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        if let Err(denied) = self.columns.check_access(&plan, true) {
            return GuardedOpenFuture::Denied(Some(denied));
        }
        GuardedOpenFuture::Opening(
            self.source
                .borrow_source()
                .open_rows_with_options(plan, exact_output_total),
        )
    }
}

impl<'r, 'g, S, Out, Mode> SyncRowSource<Out, Mode> for &'r Restricted<'g, S>
where
    S: ReusableScope,
    S::Borrowed<'r>: SyncRowSource<Out, Mode>,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_sync_with_options(plan, true)
    }

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.columns.check_access(&plan, true)?;
        let (facts, cursor) = self
            .source
            .borrow_source()
            .open_rows_sync_with_options(plan, exact_output_total)
            .map_err(GuardedError::Source)?;
        Ok((facts, GuardedCursor(cursor)))
    }

    fn next_row_sync<'a>(
        cursor: &mut Self::Cursor<'a>,
    ) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        <S::Borrowed<'r> as SyncRowSource<Out, Mode>>::next_row_sync(&mut cursor.0)
            .map_err(GuardedError::Source)
    }
}

impl<'g, S, Out, Mode> RowSource<Out, Mode> for OwnedRestricted<'g, S>
where
    S: NarrowScope,
    S::OwnedSource: RowSource<Out, Mode>,
{
    type Item = <S::OwnedSource as RowSource<Out, Mode>>::Item;
    type Error = GuardedError<<S::OwnedSource as RowSource<Out, Mode>>::Error>;
    type Cursor<'a>
        = GuardedCursor<<S::OwnedSource as RowSource<Out, Mode>>::Cursor<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = GuardedOpenFuture<<S::OwnedSource as RowSource<Out, Mode>>::OpenFuture<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn initial_facts(&self, _plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        RunFacts::unknown()
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_with_options(plan, true)
    }

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        if let Err(denied) = self.0.columns.check_access(&plan, true) {
            return GuardedOpenFuture::Denied(Some(denied));
        }
        GuardedOpenFuture::Opening(
            self.0
                .source
                .into_owned_source()
                .open_rows_with_options(plan, exact_output_total),
        )
    }
}

impl<'g, S, Out, Mode> SyncRowSource<Out, Mode> for OwnedRestricted<'g, S>
where
    S: NarrowScope,
    S::OwnedSource: SyncRowSource<Out, Mode>,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_sync_with_options(plan, true)
    }

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.0.columns.check_access(&plan, true)?;
        let (facts, cursor) = self
            .0
            .source
            .into_owned_source()
            .open_rows_sync_with_options(plan, exact_output_total)
            .map_err(GuardedError::Source)?;
        Ok((facts, GuardedCursor(cursor)))
    }

    fn next_row_sync<'a>(
        cursor: &mut Self::Cursor<'a>,
    ) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        <S::OwnedSource as SyncRowSource<Out, Mode>>::next_row_sync(&mut cursor.0)
            .map_err(GuardedError::Source)
    }
}

