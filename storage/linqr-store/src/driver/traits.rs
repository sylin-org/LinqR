use super::*;

// ============================================================================
// Driver contracts
// ============================================================================

/// Value-free physical template paired with runtime parameter values and relation bindings.
#[derive(Clone, Debug)]
pub struct PhysicalRequest<'a> {
    /// Value-free physical query template.
    pub template: PhysicalTemplate,
    /// Runtime parameter values corresponding to template parameter slots.
    pub params: Vec<Scalar>,
    /// Relation names bound to each relation slot in the template.
    pub relations: &'a [String],
    /// Whether the caller requests an exact total output row count on cursors when available.
    pub exact_output_total: bool,
}

/// Base contract implemented by every storage driver plugged into [`Db`].
pub trait DriverBase: Clone {
    /// Execution family marker (`SyncAdapter` or `AsyncAdapter`).
    type Family;
    /// Native explanation returned by [`ExplainSource`].
    type Explanation;

    /// Default table/collection name for `schema` when not overridden via `.named(..)`.
    fn default_relation_name(&self, schema: &'static Schema) -> String;

    /// May lowering discard tie breakers after the declared entity key?
    /// Disable this if a name can bind to a source with repeated observations.
    const ASSUME_UNIQUE_KEYS: bool = true;

    /// Enable a counter only for materialized answers that request observation.
    const COUNTS_INPUT: bool = false;

    /// Attach a fresh counter to this execution's driver clone.
    fn track_input(&mut self, _input: linqr::monitor::InputCounter) {}

    /// Record a keyset requirement on the execution handle for this request.
    /// Drivers that defer key evidence must check it in the read snapshot.
    fn require_unique_key(
        &mut self,
        _slot: usize,
        _schema: &'static Schema,
    ) -> Result<(), StorageError> {
        if Self::ASSUME_UNIQUE_KEYS {
            Ok(())
        } else {
            Err(StorageError::unsupported(
                "page requires a verified unique key",
            ))
        }
    }

    /// True when `self` and `other` target the same underlying database instance
    /// (so multi-relation joins between their datasets are valid).
    fn same_database(&self, other: &Self) -> bool;

    /// Error returned when a join combines handles from two different database instances.
    fn cross_database_error() -> StorageError {
        StorageError::unsupported("cannot join datasets across different database instances")
    }

    /// Renders or executes the driver's native explanation for `req`.
    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation;

    /// Converts a pre-execution lowering or cross-database error into `Self::Explanation`.
    fn explain_error(error: StorageError) -> Self::Explanation;
}

/// Check the mapped relation against its entity using the driver's native timing.
pub trait VerifySchema: DriverBase {
    /// Return type of [`verify_schema`](Self::verify_schema) (direct `Result` or future).
    type Verification;
    /// Verifies that the live relation matches `schema`.
    fn verify_schema(self, schema: &'static Schema, relation: String) -> Self::Verification;
}

/// Synchronous physical execution contract.
pub trait SyncDriver: DriverBase<Family = SyncAdapter> {
    /// Pull-based row cursor yielded by [`open_cursor_sync`](Self::open_cursor_sync).
    type Cursor<'a>: SyncCursor<Item = Vec<Scalar>, Error = StorageError>
    where
        Self: 'a;

    /// Collect a pull cursor unless the driver already has a native batch path.
    fn query_rows_sync(
        &self,
        mut req: PhysicalRequest<'_>,
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        req.exact_output_total = false;
        let (_, mut cursor) = self.clone().open_cursor_sync(req)?;
        std::iter::from_fn(|| cursor.next_item().transpose()).collect()
    }
    /// Decodes rows directly into `Out` without materializing per-row `Vec<Scalar>` buffers.
    /// Drivers can override this to stream typed cells directly from their native row handle.
    fn query_decoded_sync<Out: FromRow>(
        &self,
        req: PhysicalRequest<'_>,
    ) -> Result<Vec<Out>, StorageError> {
        decode_rows(self.query_rows_sync(req)?)
    }
    /// Executes a count query synchronously and returns the matching row count.
    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError>;
    /// Executes an existence check synchronously.
    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        self.query_count_sync(req).map(|count| count != 0)
    }

    /// Opens a synchronous pull-based row cursor along with its execution [`RunFacts`].
    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a;
}

/// Asynchronous physical execution contract for `AsyncAdapter` drivers.
pub trait AsyncDriver<'a>: DriverBase<Family = AsyncAdapter> + Send + Sync {
    /// Asynchronous row cursor yielded by [`open_cursor_async`](Self::open_cursor_async).
    type Cursor<'c>: AsyncCursor<Item = Vec<Scalar>, Error = StorageError> + Send
    where
        Self: 'c;

    /// Executes a row query asynchronously and collects all resulting rows.
    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>>;

    /// Decodes rows directly into `Out` without materializing per-row `Vec<Scalar>` buffers.
    /// Drivers can override this to stream typed cells directly from their native row handle.
    fn query_decoded_async<Out: FromRow + Send>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Out>, StorageError>>
    where
        Self: Sized + 'a,
    {
        let fut = self.query_rows_async(template, params, relations, exact_output_total);
        Box::pin(async move { decode_rows(fut.await?) })
    }

    /// Executes a count query asynchronously and returns the matching row count.
    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>>;

    /// Executes an existence check asynchronously.
    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>>;

    /// Opens an asynchronous row cursor along with its execution [`RunFacts`].
    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c;
}

// ============================================================================
// Row cursor dispatch for synchronous and native async drivers
// ============================================================================

/// Internal bridge unifying cursor opening across ready and native async drivers
/// without overlapping trait implementations.
#[doc(hidden)]
pub trait FamilyRowDriver<'d, F>: DriverBase {
    type RowCursor<'c>: AsyncCursor<Item = Vec<Scalar>, Error = StorageError>
    where
        Self: 'c;
    type OpenRowFuture<'c>: Future<Output = Result<(RunFacts, Self::RowCursor<'c>), StorageError>>
        + Unpin
    where
        Self: 'c;

    fn open_row_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> Self::OpenRowFuture<'c>
    where
        Self: 'c;
}

impl<'d, D> FamilyRowDriver<'d, SyncAdapter> for D
where
    D: SyncDriver,
{
    type RowCursor<'c>
        = ReadyCursor<D::Cursor<'c>>
    where
        Self: 'c;
    type OpenRowFuture<'c>
        = Ready<Result<(RunFacts, Self::RowCursor<'c>), StorageError>>
    where
        Self: 'c;

    fn open_row_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> Self::OpenRowFuture<'c>
    where
        Self: 'c,
    {
        let req = PhysicalRequest {
            template,
            params,
            relations: &relations,
            exact_output_total,
        };
        ready(
            self.open_cursor_sync(req)
                .map(|(facts, cursor)| (facts, ReadyCursor(cursor))),
        )
    }
}

impl<'d, D> FamilyRowDriver<'d, AsyncAdapter> for D
where
    D: AsyncDriver<'d>,
{
    type RowCursor<'c>
        = <D as AsyncDriver<'d>>::Cursor<'c>
    where
        Self: 'c;
    type OpenRowFuture<'c>
        = BoxFuture<'c, Result<(RunFacts, Self::RowCursor<'c>), StorageError>>
    where
        Self: 'c;

    fn open_row_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> Self::OpenRowFuture<'c>
    where
        Self: 'c,
    {
        self.open_cursor_async(template, params, relations, exact_output_total)
    }
}

// A native async source gains synchronous pulls when its cursor supports
// them too. Mixing sync and async pulls does not change the cursor type.
// ============================================================================
// Decoded cursor & async adapter futures (avoiding `Out: 'd` on `AsyncExecutor`)
// ============================================================================

/// Cursor adapter decoding `Vec<Scalar>` rows into `Out: FromRow`.
#[doc(hidden)]
pub struct DecodedCursor<C, Out> {
    pub(super) inner: C,
    pub(super) _out: PhantomData<fn() -> Out>,
}

impl<C, Out> AsyncCursor for DecodedCursor<C, Out>
where
    C: AsyncCursor<Item = Vec<Scalar>, Error = StorageError>,
    Out: FromRow,
{
    type Item = Out;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.inner.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.inner.take_seen_input()
    }

    fn check_delivery(&self) -> Result<(), Self::Error> {
        self.inner.check_delivery()
    }

    fn poll_next_item(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, Self::Error>> {
        self.inner
            .poll_next_item(cx)
            .map(|row| row?.map(decode_row::<Out>).transpose())
    }
}

/// Future returned by [`RowSource::open_rows`] on [`Dataset`], [`RelatedDataset`], and [`JoinedSource`].
#[doc(hidden)]
pub enum OpenDecodedFuture<Fut, Out> {
    Failed(Option<StorageError>),
    Opening {
        fut: Fut,
        _out: PhantomData<fn() -> Out>,
    },
}

impl<Fut, C, Out> Future for OpenDecodedFuture<Fut, Out>
where
    Fut: Future<Output = Result<(RunFacts, C), StorageError>> + Unpin,
{
    type Output = Result<(RunFacts, DecodedCursor<C, Out>), StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this {
            Self::Failed(slot) => Poll::Ready(Err(slot
                .take()
                .expect("OpenDecodedFuture polled after completion"))),
            Self::Opening { fut, .. } => Pin::new(fut).poll(cx).map(|res| {
                res.map(|(facts, cursor)| {
                    (
                        facts,
                        DecodedCursor {
                            inner: cursor,
                            _out: PhantomData,
                        },
                    )
                })
            }),
        }
    }
}

pub(super) fn aggregate_row<Out>(mut rows: Vec<Out>) -> Result<Out, StorageError> {
    if rows.len() != 1 {
        return Err(StorageError::engine(format!(
            "expected 1 aggregate row, got {}",
            rows.len()
        )));
    }
    Ok(rows.pop().expect("checked single aggregate row"))
}
