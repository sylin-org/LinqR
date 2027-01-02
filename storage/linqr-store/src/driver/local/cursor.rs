use super::*;
use crate::{AggregateAcc, FieldValue, FusedCursor, InputRow, InputRows, StreamingInput};
use linqr::seam::Budget;

type Row = Vec<Scalar>;
type Pull = Result<Option<Row>, StorageError>;

struct Candidate {
    fields: Arc<[usize]>,
    values: Row,
}

impl InputRow for Candidate {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
        let index = self
            .fields
            .binary_search(&usize::from(field.0))
            .map_err(|_| StorageError::engine("missing residual input"))?;
        Ok(FieldValue::borrowed(&self.values[index]))
    }
}

struct Completion {
    limit: usize,
    budget: Budget,
    seen: u64,
    input: linqr::monitor::InputCounter,
    fields: Arc<[usize]>,
    decode: Option<Arc<Decode>>,
    opaque: Arc<[FieldId]>,
    stream: Option<StreamingInput>,
    buffer: Vec<Candidate>,
    accs: Vec<AggregateAcc>,
    count: usize,
    exact: bool,
    output: Vec<Row>,
    ready: Option<FusedCursor>,
    total: Option<u64>,
}

fn classify(error: EvalError) -> StorageError {
    match error {
        EvalError::InvalidValue(e) => StorageError::value(e),
        other => StorageError::Eval(other),
    }
}

impl Completion {
    fn accept(&mut self, mut values: Row) -> Pull {
        self.seen += 1;
        self.input.report(self.seen as usize);
        self.budget.admit(1).map_err(|_| {
            StorageError::unsupported(CandidateLimit {
                max_candidates: self.limit,
            })
        })?;
        if values.len() != self.fields.len().max(1) {
            return Err(StorageError::engine("unexpected prefix projection width"));
        }
        let stream = self.stream.as_mut().expect("active selection");
        if let Some(decode) = &self.decode {
            for (&index, cell) in self.fields.iter().zip(&mut values) {
                let field = FieldId(index as u16);
                if self.opaque.contains(&field) {
                    *cell = decode(field, std::mem::replace(cell, Scalar::Null))?;
                    cell.validate().map_err(StorageError::value)?;
                    let column = stream.schema().col(field);
                    if !(column.nullable && *cell == Scalar::Null || column.domain.contains(cell)) {
                        return Err(StorageError::value("decoded value outside column domain"));
                    }
                }
            }
        }
        let candidate = Candidate {
            fields: self.fields.clone(),
            values,
        };
        let Some(candidate) = stream.next(&mut std::iter::once(Ok(candidate)))? else {
            return Ok(None);
        };
        if stream.buffered {
            self.buffer.push(candidate);
        } else {
            match stream.demand() {
                TerminalDemand::Count | TerminalDemand::Exists => {
                    stream.step(&candidate, &mut [])?;
                    self.count += 1;
                }
                TerminalDemand::Aggregate(_) => stream.step(&candidate, &mut self.accs)?,
                _ => {
                    let out = stream.project(&candidate)?;
                    if !self.exact {
                        return Ok(Some(out));
                    }
                    self.output.push(out);
                }
            }
        }
        Ok(None)
    }

    fn complete(&mut self) -> Result<(), StorageError> {
        let stream = self.stream.take().expect("complete once");
        if stream.buffered {
            let mut req = stream.remaining();
            let rows: InputRows<_> = Box::new(std::mem::take(&mut self.buffer).into_iter().map(Ok));
            if matches!(
                req.template.demand,
                TerminalDemand::Count | TerminalDemand::Exists
            ) {
                self.count = req.count_inputs(vec![rows], classify)?;
                return Ok(());
            }
            req.exact_output_total = self.exact;
            let (_, cursor) = req.open_inputs(vec![rows], classify)?;
            self.total = cursor.output_total();
            self.ready = Some(cursor);
        } else {
            if matches!(stream.demand(), TerminalDemand::Aggregate(_)) {
                self.output.push(
                    self.accs
                        .drain(..)
                        .map(AggregateAcc::finish)
                        .collect::<Result<_, _>>()?,
                );
            }
            self.total = self.exact.then_some(self.output.len() as u64);
            self.ready =
                Some(FusedCursor::buffered(std::mem::take(&mut self.output), self.exact).1);
        }
        Ok(())
    }

    fn drive<C>(
        &mut self,
        source: &mut Option<C>,
        mut pull: impl FnMut(&mut C) -> Poll<Pull>,
        mut cx: Option<&mut Context<'_>>,
    ) -> Poll<Pull> {
        let mut batch = self.budget.pull_size();
        while let Some(stream) = &self.stream {
            if !stream.exhausted() {
                if batch == 0
                    && let Some(cx) = &mut cx
                {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                if let Some(row) = std::task::ready!(pull(source.as_mut().expect("open cursor")))? {
                    batch = batch.saturating_sub(1);
                    if let Some(output) = self.accept(row)? {
                        return Poll::Ready(Ok(Some(output)));
                    }
                    continue;
                }
            }
            // Async delivery can still be refused after the native input ends.
            // Keep its cursor through buffered output and the last partial batch.
            if cx.is_none() {
                *source = None;
            }
            self.complete()?;
        }
        Poll::Ready(match &mut self.ready {
            Some(rows) => rows.next_item(),
            None => Ok(None),
        })
    }
}

/// A native cursor, optionally followed by the shared physical input selection.
#[doc(hidden)]
pub struct LocalCursor<C> {
    source: Option<C>,
    completion: Option<Box<Completion>>,
}

impl<C> LocalCursor<C> {
    fn open(
        (facts, cursor): (RunFacts, C),
        completion: Option<Box<Completion>>,
    ) -> (RunFacts, Self) {
        let facts = if completion.is_some() {
            RunFacts::stream()
        } else {
            facts
        };
        (
            facts,
            Self {
                source: Some(cursor),
                completion,
            },
        )
    }

    fn drive(
        &mut self,
        pull: impl FnMut(&mut C) -> Poll<Pull>,
        cx: Option<&mut Context<'_>>,
    ) -> Poll<Pull> {
        let completion = self.completion.as_mut().expect("split cursor");
        let result = completion.drive(&mut self.source, pull, cx);
        if matches!(result, Poll::Ready(Err(_))) {
            self.source = None;
            completion.stream = None;
        }
        result
    }

    fn count_result(&self) -> usize {
        self.completion.as_ref().expect("local count").count
    }
}

macro_rules! cursor_facts {
    ($trait:ident) => {
        type Item = Row;
        type Error = StorageError;
        fn output_total(&self) -> Option<u64> {
            match &self.completion {
                Some(c) => c.total,
                None => self.source.as_ref().and_then($trait::output_total),
            }
        }
        fn take_seen_input(&mut self) -> u64 {
            match &mut self.completion {
                Some(c) => std::mem::take(&mut c.seen),
                None => self.source.as_mut().map_or(0, $trait::take_seen_input),
            }
        }
    };
}

impl<C: SyncCursor<Item = Row, Error = StorageError>> SyncCursor for LocalCursor<C> {
    cursor_facts!(SyncCursor);
    fn next_item(&mut self) -> Pull {
        if self.completion.is_none() {
            return self.source.as_mut().unwrap().next_item();
        }
        match self.drive(|c| Poll::Ready(c.next_item()), None) {
            Poll::Ready(result) => result,
            Poll::Pending => unreachable!("synchronous pull"),
        }
    }
}
impl<C: AsyncCursor<Item = Row, Error = StorageError>> AsyncCursor for LocalCursor<C> {
    cursor_facts!(AsyncCursor);
    fn check_delivery(&self) -> Result<(), Self::Error> {
        self.source
            .as_ref()
            .ok_or_else(|| StorageError::engine("local cursor is closed"))?
            .check_delivery()
    }

    fn poll_next_item(&mut self, cx: &mut Context<'_>) -> Poll<Pull> {
        if self.completion.is_none() {
            return self.source.as_mut().unwrap().poll_next_item(cx);
        }
        let mut inner = Context::from_waker(cx.waker());
        self.drive(|c| c.poll_next_item(&mut inner), Some(cx))
    }
}

impl<D: SplitDriver> Local<D> {
    fn prepare(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Option<Box<Completion>>, StorageError> {
        let exact = req.exact_output_total;
        let Some(split) = self.plan(req)? else {
            return Ok(None);
        };
        self.input.report(0);
        let mut local = PhysicalRequest {
            params: req.params[..split.residual.param_kinds.len()].to_vec(),
            template: split.residual,
            relations: &[],
            exact_output_total: exact,
        };
        local.align_enums();
        let stream = StreamingInput::new(local.template, local.params)?;
        let accs = match stream.demand() {
            TerminalDemand::Aggregate(ops) if !stream.buffered => {
                ops.iter().copied().map(AggregateAcc::from_op).collect()
            }
            _ => Vec::new(),
        };
        Ok(Some(Box::new(Completion {
            limit: self.limit,
            budget: split.budget,
            seen: 0,
            input: self.input.clone(),
            fields: split.fields.into(),
            decode: self.decode.clone(),
            opaque: self.opaque.clone(),
            stream: Some(stream),
            accs,
            buffer: Vec::new(),
            count: 0,
            exact,
            output: Vec::new(),
            ready: None,
            total: None,
        })))
    }
}

impl<D: SplitDriver + SyncDriver> SyncDriver for Local<D>
where
    D::Explanation: AppendSteps,
{
    type Cursor<'a>
        = LocalCursor<D::Cursor<'a>>
    where
        Self: 'a;
    fn query_rows_sync(&self, mut req: PhysicalRequest<'_>) -> Result<Vec<Row>, StorageError> {
        let completion = self.prepare(&mut req)?;
        if completion.is_none() {
            return self.inner.query_rows_sync(req);
        }
        let (_, mut cursor) =
            LocalCursor::open(self.inner.clone().open_cursor_sync(req)?, completion);
        std::iter::from_fn(|| cursor.next_item().transpose()).collect()
    }
    fn query_count_sync(&self, mut req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        let completion = self.prepare(&mut req)?;
        if completion.is_none() {
            return if req.template.demand == TerminalDemand::Exists {
                self.inner.query_exists_sync(req).map(usize::from)
            } else {
                self.inner.query_count_sync(req)
            };
        }
        let (_, mut cursor) =
            LocalCursor::open(self.inner.clone().open_cursor_sync(req)?, completion);
        cursor.next_item()?;
        Ok(cursor.count_result())
    }

    fn open_cursor_sync<'a>(
        self,
        mut req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        let completion = self.prepare(&mut req)?;
        Ok(LocalCursor::open(
            self.inner.open_cursor_sync(req)?,
            completion,
        ))
    }
}

// Name the concrete cursor for materializations. Rust 1.89 otherwise
// requires the driver to outlive every possible cursor lifetime across await.
impl<D: SplitDriver> Local<D> {
    fn collect_async<'a, C>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact: bool,
    ) -> BoxFuture<'a, Result<Vec<Row>, StorageError>>
    where
        D: AsyncDriver<'a, Cursor<'a> = C> + 'a,
        C: AsyncCursor<Item = Row, Error = StorageError> + Send + 'a,
    {
        Box::pin(async move {
            let mut req = PhysicalRequest {
                template,
                params,
                relations: &relations,
                exact_output_total: exact,
            };
            let completion = self.prepare(&mut req)?;
            if completion.is_none() {
                return self
                    .inner
                    .query_rows_async(req.template, req.params, relations, exact)
                    .await;
            }
            let native: (RunFacts, C) = self
                .inner
                .open_cursor_async(req.template, req.params, relations, false)
                .await?;
            let (_, mut cursor) = LocalCursor::open(native, completion);
            let mut rows = Vec::new();
            while let Some(row) = cursor.next_item().await? {
                rows.push(row);
            }
            Ok(rows)
        })
    }

    fn count_async<'a, C>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>>
    where
        D: AsyncDriver<'a, Cursor<'a> = C> + 'a,
        C: AsyncCursor<Item = Row, Error = StorageError> + Send + 'a,
    {
        Box::pin(async move {
            let mut req = PhysicalRequest {
                template,
                params,
                relations: &relations,
                exact_output_total: false,
            };
            let completion = self.prepare(&mut req)?;
            if completion.is_none() {
                return if req.template.demand == TerminalDemand::Exists {
                    self.inner
                        .query_exists_async(req.template, req.params, relations)
                        .await
                        .map(usize::from)
                } else {
                    self.inner
                        .query_count_async(req.template, req.params, relations)
                        .await
                };
            }
            let native: (RunFacts, C) = self
                .inner
                .open_cursor_async(req.template, req.params, relations, false)
                .await?;
            let (_, mut cursor) = LocalCursor::open(native, completion);
            cursor.next_item().await?;
            Ok(cursor.count_result())
        })
    }
}
impl<'a, D: SplitDriver + AsyncDriver<'a> + 'a> AsyncDriver<'a> for Local<D>
where
    D::Explanation: AppendSteps,
{
    type Cursor<'c>
        = LocalCursor<D::Cursor<'c>>
    where
        Self: 'c;

    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact: bool,
    ) -> BoxFuture<'a, Result<Vec<Row>, StorageError>> {
        self.collect_async(template, params, relations, exact)
    }

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>> {
        self.count_async(template, params, relations)
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>> {
        Box::pin(async move {
            self.query_count_async(template, params, relations)
                .await
                .map(|n| n != 0)
        })
    }

    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c,
    {
        Box::pin(async move {
            let mut req = PhysicalRequest {
                template,
                params,
                relations: &relations,
                exact_output_total,
            };
            let completion = self.prepare(&mut req)?;
            let exact = req.exact_output_total;
            let native = self
                .inner
                .open_cursor_async(req.template, req.params, relations, exact)
                .await?;
            Ok(LocalCursor::open(native, completion))
        })
    }
}
