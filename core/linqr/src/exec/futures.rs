use super::*;

// ============================================================================
// Zero-allocation futures & lifecycle helpers
// ============================================================================

/// The only asynchronous start boundary for both plain and reporting executions.
/// The binding stays dormant until the first poll. Only the running handle is polled.
/// Spell out Fut so auto traits depend on the stored values without having to
/// resolve an associated type for every lifetime of a borrowed source.
#[doc(hidden)]
pub enum Dispatch<S, K, Mon = (), Fut = <K as ExecAsync<S, Mon>>::Fut> {
    #[non_exhaustive]
    Waiting(Option<(S, K, Mon)>),
    #[non_exhaustive]
    Running(Fut),
}

impl<S, K: ExecAsync<S, Mon>, Mon> Dispatch<S, K, Mon> {
    pub fn new(source: S, question: K, monitor: Mon) -> Self {
        Self::Waiting(Some((source, question, monitor)))
    }
}

// Only the future handle needs to support polling after a move. Bindings,
// observers and completed values are ordinary data, never pinned fields.
impl<S, K, Mon, Fut: Unpin> Unpin for Dispatch<S, K, Mon, Fut> {}

impl<S, K: ExecAsync<S, Mon>, Mon: Delivery + Observe<K::Item>> Future
    for Dispatch<S, K, Mon, K::Fut>
{
    type Output = Result<Mon::Value<K::Output>, K::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Self::Waiting(slot) = this {
            let (source, op, monitor) = slot.take().expect("dispatch re-entered");
            *this = Self::Running(op.exec_async(source, monitor));
        }
        let Self::Running(fut) = this else {
            unreachable!()
        };
        Pin::new(fut).poll(cx).map_ok(Mon::finish)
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
    input: InputCounter,
}

impl<Fut, Out, Mon: Observe<Out>> ObserveScalarFuture<Fut, Out, Mon> {
    pub(crate) fn with_input(mut self, input: InputCounter) -> Self {
        self.input = input;
        self
    }

    /// Wraps a scalar future with execution monitoring and run facts.
    pub fn new(fut: Fut, monitor: Mon, dispatch_start: Instant, facts: RunFacts) -> Self {
        let run = Mon::ACTIVE.then(|| ActiveRun::begin(monitor, dispatch_start, facts));
        Self {
            fut,
            run,
            input: InputCounter::default(),
        }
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
        let result = Pin::new(&mut this.fut).poll(cx);
        this.input.flush(&mut this.run);
        let result = std::task::ready!(result);
        Poll::Ready(finish_scalar(this.run.take(), result))
    }
}

/// Drives [`ActiveRun`] around a native asynchronous row-fetch future, mapping `Vec<Out> -> Dest`.
pub struct ObserveRowsFuture<Fut, Out, Dest, Mon: Observe<Out>, Map> {
    fut: Fut,
    run: Option<ActiveRun<Out, Mon>>,
    input: InputCounter,
    map: Option<Map>,
    _dest: PhantomData<fn() -> Dest>,
}

impl<Fut, Out, Dest, Mon: Observe<Out>, Map> ObserveRowsFuture<Fut, Out, Dest, Mon, Map> {
    pub(crate) fn with_input(mut self, input: InputCounter) -> Self {
        self.input = input;
        self
    }

    /// Wraps a row-fetching future with execution monitoring and a final mapping step.
    pub fn new(fut: Fut, monitor: Mon, dispatch_start: Instant, facts: RunFacts, map: Map) -> Self {
        let run = Mon::ACTIVE.then(|| ActiveRun::begin(monitor, dispatch_start, facts));
        Self {
            fut,
            run,
            input: InputCounter::default(),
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
        let result = Pin::new(&mut this.fut).poll(cx);
        this.input.flush(&mut this.run);
        let result = std::task::ready!(result);
        let map = this
            .map
            .take()
            .expect("ObserveRowsFuture polled after completion");
        Poll::Ready(finish_rows(this.run.take(), result, map))
    }
}

// Dispatch owns start and cancellation. Once a result exists, synchronous and
// asynchronous execution report the same items and exactly one terminal event.
#[inline]
fn finish<Item, Out, Err: Display, Mon: Observe<Item>>(
    run: Option<ActiveRun<Item, Mon>>,
    result: Result<Out, Err>,
    yielded: u64,
) -> Result<(Out, RunReport), Err> {
    match (run, result) {
        (Some(run), Ok(value)) => Ok((value, run.complete())),
        (Some(run), Err(err)) => {
            run.fail(&err);
            Err(err)
        }
        (None, result) => {
            result.map(|v| (v, unmonitored_report(RunFacts::output(yielded), yielded)))
        }
    }
}

#[inline]
fn finish_scalar<Out, Err: Display, Mon: Observe<Out>>(
    mut run: Option<ActiveRun<Out, Mon>>,
    result: Result<Out, Err>,
) -> Result<(Out, RunReport), Err> {
    if let (Some(run), Ok(value)) = (&mut run, &result) {
        run.observe_item(value);
    }
    finish(run, result, 1)
}

#[inline]
fn finish_rows<Out, Dest, Err: Display, Mon: Observe<Out>>(
    mut run: Option<ActiveRun<Out, Mon>>,
    rows: Result<Vec<Out>, Err>,
    map: impl FnOnce(Vec<Out>) -> Result<Dest, Err>,
) -> Result<(Dest, RunReport), Err> {
    let len = rows.as_ref().map_or(0, |rows| rows.len() as u64);
    if let (Some(run), Ok(rows)) = (&mut run, &rows) {
        run.report_output_total(len);
        for row in rows {
            run.observe_item(row);
        }
    }
    finish(run, rows.and_then(map), len)
}

#[inline]
pub(crate) fn run_sync_scalar<Out, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    f: impl FnOnce() -> Result<Out, Err>,
) -> Result<(Out, RunReport), Err> {
    scalar_with_input(monitor, InputCounter::default(), |_| f())
}

pub(crate) fn scalar_with_input<Out, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    input: InputCounter,
    f: impl FnOnce(InputCounter) -> Result<Out, Err>,
) -> Result<(Out, RunReport), Err> {
    let mut run =
        Mon::ACTIVE.then(|| ActiveRun::begin(monitor, Instant::now(), RunFacts::output(1)));
    let result = f(input.clone());
    input.flush(&mut run);
    finish_scalar(run, result)
}

#[inline]
#[cfg(any(feature = "policy", test))]
pub(crate) fn run_sync_rows<Out, Dest, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    fetch: impl FnOnce() -> Result<Vec<Out>, Err>,
    map: impl FnOnce(Vec<Out>) -> Result<Dest, Err>,
) -> Result<(Dest, RunReport), Err> {
    rows_with_input(monitor, InputCounter::default(), |_| fetch(), map)
}

pub(crate) fn rows_with_input<Out, Dest, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    input: InputCounter,
    fetch: impl FnOnce(InputCounter) -> Result<Vec<Out>, Err>,
    map: impl FnOnce(Vec<Out>) -> Result<Dest, Err>,
) -> Result<(Dest, RunReport), Err> {
    let mut run =
        Mon::ACTIVE.then(|| ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown()));
    let result = fetch(input.clone());
    input.flush(&mut run);
    finish_rows(run, result, map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::Progress;
    use std::future::{pending, ready};
    use std::task::Waker;

    #[derive(Default)]
    struct Log(Vec<&'static str>);

    impl Observe<u32> for Log {
        fn on_start(&mut self, _: RunFacts) {
            self.0.push("start");
        }
        fn on_item(&mut self, _: &u32, _: Progress) {
            self.0.push("row");
        }
        fn on_finish(&mut self, _: RunReport) {
            self.0.push("finish");
        }
        fn on_error(&mut self, _: &dyn Display, _: Progress) {
            self.0.push("error");
        }
        fn on_cancel(&mut self, _: Progress) {
            self.0.push("cancel");
        }
    }

    #[test]
    fn sync_and_async_row_observation_agree_even_when_the_terminal_map_fails() {
        let mut cx = Context::from_waker(Waker::noop());
        for input in [Err("fetch"), Ok(vec![1, 2])] {
            let mut sync = Log::default();
            let mut native = Log::default();
            let reject = |_: Vec<u32>| Err::<(), _>("map");
            let expected = run_sync_rows(&mut sync, || input.clone(), reject).unwrap_err();
            let mut fut = ObserveRowsFuture::new(
                ready(input),
                &mut native,
                Instant::now(),
                RunFacts::unknown(),
                reject,
            );
            let Poll::Ready(Err(actual)) = Pin::new(&mut fut).poll(&mut cx) else {
                panic!("expected terminal error");
            };
            drop(fut);
            assert_eq!(actual, expected);
            assert_eq!(native.0, sync.0);
            if expected == "fetch" {
                assert_eq!(sync.0, ["start", "error"]);
            } else {
                assert_eq!(sync.0, ["start", "row", "row", "error"]);
            }
        }
    }

    #[test]
    fn pending_observation_cancels_once_without_mapping_or_finishing() {
        let mut log = Log::default();
        let mut fut = ObserveRowsFuture::new(
            pending::<Result<Vec<u32>, &str>>(),
            &mut log,
            Instant::now(),
            RunFacts::unknown(),
            |_: Vec<u32>| -> Result<(), &str> { panic!("unexpected map") },
        );
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut fut).poll(&mut cx).is_pending());
        drop(fut);
        assert_eq!(log.0, ["start", "cancel"]);
    }
}
