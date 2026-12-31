use super::*;

/// A reusable pair of fixtures on the same synchronous store. Replace the
/// contents of the requested slot and return its mapped dataset. Distinct
/// slots must stay independent even when both sides use the same schema.
pub trait StoreFixture {
    const NAME: &'static str;
    /// Signed-only stores must report an out-of-range value, never truncate it.
    const SIGNED_STORAGE: bool = false;
    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        Dataset<'_, impl SyncDriver<Explanation = Result<ExecutionPlan, StorageError>>, T>,
        StorageError,
    >;
}

/// A synchronous fixture whose driver can split a query. Implement this
/// instead of [`StoreFixture`] to run both native and budgeted certification.
pub trait SplitStoreFixture {
    const NAME: &'static str;
    const SIGNED_STORAGE: bool = false;
    /// Replace the rows in one independent slot, as in [`StoreFixture::seed`].
    fn seed_split<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        Dataset<
            '_,
            impl SyncDriver<Explanation = Result<ExecutionPlan, StorageError>> + SplitDriver,
            T,
        >,
        StorageError,
    >;
}

impl<F: SplitStoreFixture> StoreFixture for F {
    const NAME: &'static str = F::NAME;
    const SIGNED_STORAGE: bool = F::SIGNED_STORAGE;
    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        Dataset<'_, impl SyncDriver<Explanation = Result<ExecutionPlan, StorageError>>, T>,
        StorageError,
    > {
        self.seed_split(slot, rows)
    }
}

impl<F: SplitStoreFixture> StoreFixture for local::Budgeted<'_, F> {
    const NAME: &'static str = F::NAME;
    const SIGNED_STORAGE: bool = F::SIGNED_STORAGE;
    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        Dataset<'_, impl SyncDriver<Explanation = Result<ExecutionPlan, StorageError>>, T>,
        StorageError,
    > {
        Ok(self.0.seed_split(slot, rows)?.locally(self.1))
    }
}

/// Check the local execution boundaries and repeat the capability and mutant
/// suite with an explicit allowance. Call [`certify`] for the native report.
pub fn certify_local<F: SplitStoreFixture>(
    fixture: &F,
    max_candidates: usize,
) -> Result<TckReport, String> {
    let contract = fixture
        .seed_split(0, &local::products())
        .and_then(local::check_sync);
    local::certify_budgeted(
        contract,
        &local::Budgeted(fixture, max_candidates),
        max_candidates,
    )
}

fn request<'a>(
    tpl: &PhysicalTemplate,
    params: &[Scalar],
    relations: &'a [String],
) -> PhysicalRequest<'a> {
    PhysicalRequest {
        template: tpl.clone(),
        params: params.to_vec(),
        relations,
        exact_output_total: false,
    }
}

impl<F: StoreFixture> ConformanceTarget for F {
    const NAME: &'static str = F::NAME;
    const SIGNED_STORAGE: bool = F::SIGNED_STORAGE;

    fn store_contract(&self) -> Result<Option<ExecutionPlan>, StorageError> {
        let rows = tck_seed_dataset();
        store_contract!(self.seed(0, &rows)?)
    }

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        plan: &Plan<T>,
    ) -> Result<Vec<T>, StorageError> {
        let source = self.seed(0, seed)?;
        plan.on(&source).all()
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let source = self.seed(0, seed)?;
        source
            .driver()
            .query_count_sync(request(tpl, params, &[source.name().to_owned()]))
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let source = self.seed(0, seed)?;
        source
            .driver()
            .query_exists_sync(request(tpl, params, &[source.name().to_owned()]))
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let mut rows = self.execute_projected(seed, tpl, params)?;
        if rows.len() != 1 {
            return Err(StorageError::engine("expected one aggregate row"));
        }
        Ok(rows.pop().unwrap())
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let source = self.seed(0, seed)?;
        source
            .driver()
            .query_rows_sync(request(tpl, params, &[source.name().to_owned()]))
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let left = self.seed(0, left_seed)?;
        let mut names = vec![left.name().to_owned()];
        if tpl.relation_slots() > 1 {
            let right = self.seed(1, right_seed)?;
            names.resize(tpl.relation_slots(), right.name().to_owned());
        }
        left.driver().query_rows_sync(request(tpl, params, &names))
    }
}
