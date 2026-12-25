//! SQLite through SQLx on a separate, unmodified reader connection.

use linqr_conformance::{AsyncStoreFixture, CapabilityTag, TckEntity, certify_async};
use linqr_sqlite::{Sqlite, SqliteDriver};
use linqr_sqlx::{Db, SqlxSqlite, SqlxSqliteDriver, StorageError};
use std::cell::RefCell;
use std::collections::HashSet;

struct Headless<'a> {
    rt: &'a tokio::runtime::Runtime,
    writer: Db<'static, SqliteDriver>,
    reader: Db<'static, SqlxSqliteDriver<'static>>,
    tables: RefCell<HashSet<String>>,
}

impl AsyncStoreFixture for Headless<'_> {
    type Driver = SqlxSqliteDriver<'static>;
    const NAME: &'static str = "linqr-sqlx (SQLite)";
    const SIGNED_STORAGE: bool = true;

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        seed: &[T],
    ) -> Result<linqr_store::Dataset<'static, Self::Driver, T>, StorageError> {
        let name = format!("{}_{}", T::schema().entity, slot);
        if self.tables.borrow_mut().insert(name.clone()) {
            self.writer.create_table_named::<T>(&name)?;
        }
        self.writer.replace_rows_named(&name, seed)?;
        Ok(self.reader.dataset_named(name))
    }
}

#[test]
fn sqlx_sqlite_certifies_the_headless_subset() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let writer = Sqlite::open(file.path())?;
    let pool = rt.block_on(async {
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(file.path())
                    .read_only(true),
            )
            .await
    })?;
    let fixture = Headless {
        rt: &rt,
        writer,
        reader: SqlxSqlite::from_pool(pool),
        tables: RefCell::default(),
    };
    let report = certify_async(&fixture).unwrap_or_else(|e| panic!("{e}"));
    assert!(report.is_compliant(), "{:?}", report.outcomes);
    use CapabilityTag::*;
    let expected = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|tag| {
            !matches!(
                tag,
                CheckedProjection
                    | ArrayColumn
                    | CaseFold
                    | CheckedSum
                    | CountAndCheckedSum
                    | DecimalColumnAndArith
                    | DistinctStage
                    | ExactDecimalDivision
                    | GroupByAggregate
                    | InnerJoinProjectAndGroup
                    | MultiBlockStageBarrier
                    | TextPattern
                    | UnsignedAndFloatArith
                    | VectorDistance
                    | WholeQueryExtremesAndAvg
                    | NonEquiOuterJoin
                    | DurationColumn
                    | AnalyticWindow
            )
        })
        .collect();
    assert_eq!(report.verified_capabilities, expected);
    Ok(())
}
