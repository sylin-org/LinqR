use super::*;

// ============================================================================
// Zero-allocation futures & lifecycle helpers
// ============================================================================

/// The only asynchronous start boundary for both plain and reporting executions.
/// The binding stays dormant until the first poll. Only the running handle is polled.
/// Spell out Fut so auto traits depend on the stored values without having to
/// resolve an associated type for every lifetime of a borrowed source.
#[doc(hidden)]
pub enum Dispatch<S, K, Mon, Fut> {
    Waiting(Option<Exec<S, K, Mon>>),
    Running(Fut),
}

// Only the future handle needs to support polling after a move. Bindings,
// observers and completed values are ordinary data, never pinned fields.
impl<S, K, Mon, Fut: Unpin> Unpin for Dispatch<S, K, Mon, Fut> {}

impl<S, K: ExecAsync<S, Mon>, Mon: Observe<K::Item>> Future for Dispatch<S, K, Mon, K::Fut> {
    type Output = Result<(K::Output, RunReport), K::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Self::Waiting(slot) = this {
            let Exec {
                op,
                source,
                monitor,
            } = slot.take().expect("dispatch re-entered");
            *this = Self::Running(op.exec_async(source, monitor));
        }
        let Self::Running(fut) = this else {
            unreachable!()
        };
        Pin::new(fut).poll(cx)
    }
}

/// Strips [`RunReport`] from an `ExecAsync` future without heap allocation.
pub struct StripReportFuture<Fut> {
    pub(super) fut: Fut,
}

impl<Fut, Out, Err> Future for StripReportFuture<Fut>
where
    Fut: Future<Output = Result<(Out, RunReport), Err>> + Unpin,
{
    type Output = Result<Out, Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().fut)
            .poll(cx)
            .map_ok(|(out, _)| out)
    }
}

/// A refused request has no inner future. Adapters may wrap the running error.
#[doc(hidden)]
pub enum PrecheckedFuture<Fut, Err, Source = Err> {
    Failed(Option<Err>),
    Running(Fut, fn(Source) -> Err),
}

impl<Fut: Unpin, Err, Source> Unpin for PrecheckedFuture<Fut, Err, Source> {}

impl<Fut, Out, Err, Source> Future for PrecheckedFuture<Fut, Err, Source>
where
    Fut: Future<Output = Result<Out, Source>> + Unpin,
{
    type Output = Result<Out, Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Failed(slot) => Poll::Ready(Err(slot.take().expect("polled after completion"))),
            Self::Running(fut, wrap) => Pin::new(fut).poll(cx).map_err(*wrap),
        }
    }
}

/// Drives [`ActiveRun`] around a native asynchronous scalar future (`count`, `exists`, `aggregate`).
/// Dropping the future before completion invokes `Monitor::on_cancel`.
pub struct ObserveScalarFuture<Fut, Out, Mon: Observe<Out>> {
    fut: Fut,
    run: Option<ActiveRun<Out, Mon>>,
}

impl<Fut, Out, Mon: Observe<Out>> ObserveScalarFuture<Fut, Out, Mon> {
    pub fn new(fut: Fut, monitor: Mon, dispatch_start: Instant, facts: RunFacts) -> Self {
        let run = Mon::ACTIVE.then(|| ActiveRun::begin(monitor, dispatch_start, facts));
        Self { fut, run }
    }
}

impl<Fut: Unpin, Out, Mon: Observe<Out>> Unpin for ObserveScalarFuture<Fut, Out, Mon> {}

impl<Fut, Out, Err, Mon> Future for ObserveScalarFuture<Fut, Out, Mon>
where
    Fut: Future<Output = Result<Out, Err>> + Unpin,
    Err: Display,
    Mon: Observe<Out>,
{
    type Output = Result<(Out, RunReport), Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.fut).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(val)) => {
                let report = match this.run.take() {
                    Some(mut run) => {
                        run.observe_item(&val);
                        run.complete()
                    }
                    None => unmonitored_report(RunFacts::output(1), 1),
                };
                Poll::Ready(Ok((val, report)))
            }
            Poll::Ready(Err(err)) => {
                if let Some(run) = this.run.take() {
                    run.fail(&err);
                }
                Poll::Ready(Err(err))
            }
        }
    }
}

/// Drives [`ActiveRun`] around a native asynchronous row-fetch future, mapping `Vec<Out> -> Dest`.
pub struct ObserveRowsFuture<Fut, Out, Dest, Mon: Observe<Out>, Map> {
    fut: Fut,
    run: Option<ActiveRun<Out, Mon>>,
    map: Option<Map>,
    _dest: PhantomData<fn() -> Dest>,
}

impl<Fut, Out, Dest, Mon: Observe<Out>, Map> ObserveRowsFuture<Fut, Out, Dest, Mon, Map> {
    pub fn new(fut: Fut, monitor: Mon, dispatch_start: Instant, facts: RunFacts, map: Map) -> Self {
        let run = Mon::ACTIVE.then(|| ActiveRun::begin(monitor, dispatch_start, facts));
        Self {
            fut,
            run,
            map: Some(map),
            _dest: PhantomData,
        }
    }
}

impl<Fut: Unpin, Out, Dest, Mon: Observe<Out>, Map> Unpin
    for ObserveRowsFuture<Fut, Out, Dest, Mon, Map>
{
}

impl<Fut, Out, Dest, Err, Mon, Map> Future for ObserveRowsFuture<Fut, Out, Dest, Mon, Map>
where
    Fut: Future<Output = Result<Vec<Out>, Err>> + Unpin,
    Err: Display,
    Mon: Observe<Out>,
    Map: FnOnce(Vec<Out>) -> Result<Dest, Err>,
{
    type Output = Result<(Dest, RunReport), Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.fut).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(rows)) => {
                let map = this.map.take().expect("ObserveRowsFuture polled after completion");
                let len = rows.len() as u64;
                if let Some(run) = this.run.as_mut() {
                    run.report_output_total(len);
                    for row in &rows {
                        run.observe_item(row);
                    }
                }
                match map(rows) {
                    Ok(dest) => {
                        let report = match this.run.take() {
                            Some(run) => run.complete(),
                            None => unmonitored_report(RunFacts::output(len), len),
                        };
                        Poll::Ready(Ok((dest, report)))
                    }
                    Err(err) => {
                        if let Some(run) = this.run.take() {
                            run.fail(&err);
                        }
                        Poll::Ready(Err(err))
                    }
                }
            }
            Poll::Ready(Err(err)) => {
                this.map = None;
                if let Some(run) = this.run.take() {
                    run.fail(&err);
                }
                Poll::Ready(Err(err))
            }
        }
    }
}

#[inline]
pub(crate) fn run_sync_scalar<Out, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    f: impl FnOnce() -> Result<Out, Err>,
) -> Result<(Out, RunReport), Err> {
    if !Mon::ACTIVE {
        let val = f()?;
        return Ok((val, unmonitored_report(RunFacts::output(1), 1)));
    }
    let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::output(1));
    match f() {
        Ok(val) => {
            run.observe_item(&val);
            let report = run.complete();
            Ok((val, report))
        }
        Err(err) => {
            run.fail(&err);
            Err(err)
        }
    }
}

#[inline]
pub(crate) fn run_sync_rows<Out, Dest, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    fetch: impl FnOnce() -> Result<Vec<Out>, Err>,
    map: impl FnOnce(Vec<Out>) -> Result<Dest, Err>,
) -> Result<(Dest, RunReport), Err> {
    if !Mon::ACTIVE {
        let rows = fetch()?;
        let len = rows.len() as u64;
        let dest = map(rows)?;
        return Ok((dest, unmonitored_report(RunFacts::output(len), len)));
    }
    let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown());
    match fetch() {
        Ok(rows) => {
            run.report_output_total(rows.len() as u64);
            for row in &rows {
                run.observe_item(row);
            }
            match map(rows) {
                Ok(dest) => {
                    let report = run.complete();
                    Ok((dest, report))
                }
                Err(err) => {
                    run.fail(&err);
                    Err(err)
                }
            }
        }
        Err(err) => {
            run.fail(&err);
            Err(err)
        }
    }
}

