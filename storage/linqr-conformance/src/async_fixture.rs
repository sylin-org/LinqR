use super::*;
use std::future::Future;

/// Reuses two independent datasets. The fixture owns its runtime and decides
/// how to drive each call. Call `certify_async` outside that runtime.
pub trait AsyncStoreFixture {
    const NAME: &'static str;
    const SIGNED_STORAGE: bool = false;
    type Driver: AsyncDriver<'static, Explanation = ExplainFuture<'static>> + 'static;

    fn block_on<F: Future>(&self, future: F) -> F::Output;

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<Dataset<'static, Self::Driver, T>, StorageError>;
}

/// Runs the same certification and mutation checks as [`certify`].
pub fn certify_async<F: AsyncStoreFixture>(fixture: &F) -> Result<TckReport, String> {
    certify(&AsyncTarget(fixture))
}

/// Reuse the same datasets, capability cases and sabotage checks with an
/// explicit candidate allowance. Keep this report separate from native evidence.
pub fn certify_local_async<F: AsyncStoreFixture>(
    fixture: &F,
    max_candidates: usize,
) -> Result<TckReport, String>
where
    F::Driver: SplitDriver,
{
    let contract = fixture
        .seed(0, &local::products())
        .and_then(|source| fixture.block_on(local::check_async(source)));
    let budgeted = local::Budgeted(fixture, max_candidates);
    local::certify_budgeted(contract, &AsyncTarget(&budgeted), max_candidates)
}

impl<F: AsyncStoreFixture> AsyncStoreFixture for local::Budgeted<'_, F>
where
    F::Driver: SplitDriver,
{
    const NAME: &'static str = F::NAME;
    const SIGNED_STORAGE: bool = F::SIGNED_STORAGE;
    type Driver = Local<F::Driver>;
    fn block_on<G: Future>(&self, future: G) -> G::Output {
        self.0.block_on(future)
    }
    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<Dataset<'static, Self::Driver, T>, StorageError> {
        Ok(self.0.seed(slot, rows)?.locally(self.1))
    }
}

struct AsyncTarget<'a, F>(&'a F);

impl<F: AsyncStoreFixture> ConformanceTarget for AsyncTarget<'_, F> {
    const NAME: &'static str = F::NAME;
    const SIGNED_STORAGE: bool = F::SIGNED_STORAGE;

    fn store_contract(&self) -> Result<Option<ExecutionPlan>, StorageError> {
        let source = self.0.seed(0, &tck_seed_dataset())?;
        self.0.block_on(async { store_contract!(source, await) })
    }

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        plan: &Plan<T>,
    ) -> Result<Vec<T>, StorageError> {
        let source = self.0.seed(0, seed)?;
        // Exercise the bound query's direct await against every row oracle.
        self.0.block_on(plan.on(&source).into_future())
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let source = self.0.seed(0, seed)?;
        self.0.block_on(source.driver().clone().query_count_async(
            tpl.clone(),
            params.to_vec(),
            vec![source.name().to_owned()],
        ))
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let source = self.0.seed(0, seed)?;
        self.0.block_on(source.driver().clone().query_exists_async(
            tpl.clone(),
            params.to_vec(),
            vec![source.name().to_owned()],
        ))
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
        let source = self.0.seed(0, seed)?;
        self.0.block_on(source.driver().clone().query_rows_async(
            tpl.clone(),
            params.to_vec(),
            vec![source.name().to_owned()],
            false,
        ))
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left: &[L],
        right: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let source = self.0.seed(0, left)?;
        let mut names = vec![source.name().to_owned()];
        if tpl.relation_slots() > 1 {
            let rhs = self.0.seed(1, right)?;
            names.resize(tpl.relation_slots(), rhs.name().to_owned());
        }
        self.0.block_on(source.driver().clone().query_rows_async(
            tpl.clone(),
            params.to_vec(),
            names,
            false,
        ))
    }
}
