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
