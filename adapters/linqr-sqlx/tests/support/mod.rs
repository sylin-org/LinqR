use linqr_conformance::{ConformanceTarget, TckEntity};
use linqr_store::{decode_rows, AsyncDriver, PhysicalTemplate, Scalar, StorageError};
use tokio::runtime::Runtime;

pub trait Load {
    type Driver: AsyncDriver<'static>;
    const NAME: &'static str;
    fn load<T: TckEntity>(
        &self,
        slot: usize,
        seed: &[T],
    ) -> Result<(Self::Driver, String), StorageError>;
}

#[cfg(feature = "postgres")]
impl Load for linqr_live::postgres::Fixture<'_> {
    type Driver = linqr_sqlx::PostgresDriver<'static>;
    const NAME: &'static str = "linqr-sqlx (postgres)";

    fn load<T: TckEntity>(
        &self,
        slot: usize,
        seed: &[T],
    ) -> Result<(Self::Driver, String), StorageError> {
        let table = self.load(slot, seed)?;
        Ok((table.driver().clone(), table.name().to_owned()))
    }
}

pub struct Target<'a, F> {
    pub rt: &'a Runtime,
    pub fixture: F,
}

impl<F: Load> ConformanceTarget for Target<'_, F> {
    const NAME: &'static str = F::NAME;

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        decode_rows(self.execute_projected(seed, tpl, params)?)
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let (driver, name) = self.fixture.load(0, seed)?;
        self.rt
            .block_on(driver.query_count_async(tpl.clone(), params.to_vec(), vec![name]))
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let (driver, name) = self.fixture.load(0, seed)?;
        self.rt
            .block_on(driver.query_exists_async(tpl.clone(), params.to_vec(), vec![name]))
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        self.execute_projected(seed, tpl, params)?
            .pop()
            .ok_or_else(|| StorageError::engine("missing aggregate"))
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (driver, name) = self.fixture.load(0, seed)?;
        self.rt
            .block_on(driver.query_rows_async(tpl.clone(), params.to_vec(), vec![name], false))
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left: &[L],
        right: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (driver, lhs) = self.fixture.load(0, left)?;
        let (_, rhs) = self.fixture.load(1, right)?;
        let mut tables = vec![rhs; tpl.relation_slots()];
        tables[0] = lhs;
        self.rt
            .block_on(driver.query_rows_async(tpl.clone(), params.to_vec(), tables, false))
    }
}
