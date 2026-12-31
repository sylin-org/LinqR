//! Live PostgreSQL + `pgvector` conformance and HNSW index verification suite.
//!
//! Discovers a `pgvector`-enabled PostgreSQL server via `LINQR_TEST_PGVECTOR_URI`.
//! Without a reachable server, normal `cargo test` skips cleanly; run with
//! `--include-ignored` to enforce live certification.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::Vector;
use linqr::prelude::*;
use linqr_conformance::fixture::EmbeddingDoc;
use linqr_conformance::*;
use linqr_live::pgvector_uri as discover_pgvector_uri;
use linqr_live::postgres::Fixture;
use linqr_live::unique_name as next_table_name;
use linqr_sqlx::{Postgres, PostgresDriver, StorageError};
use linqr_store::SchemaDrift;
use linqr_store::sql::IndexDialect;
use sqlx::PgPool;

struct PgVectorFixture<'a> {
    rt: &'a tokio::runtime::Runtime,
    fixture: Fixture<'a>,
}

async fn ensure_pgvector_extension(pool: &PgPool) -> Result<(), sqlx::Error> {
    let installed: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'vector'")
            .fetch_optional(pool)
            .await?;
    if installed.is_some() {
        return Ok(());
    }
    match sqlx::query("CREATE EXTENSION IF NOT EXISTS vector SCHEMA public")
        .execute(pool)
        .await
    {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(ref db_err)) if db_err.code().as_deref() == Some("23505") => {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

impl<'a> PgVectorFixture<'a> {
    fn connect(rt: &'a tokio::runtime::Runtime, uri: &str) -> Result<Self, StorageError> {
        let fixture = Fixture::connect(rt, uri)?;
        rt.block_on(ensure_pgvector_extension(fixture.pool()))
            .map_err(StorageError::engine)?;
        Ok(Self {
            rt,
            fixture: fixture.with_pgvector(),
        })
    }
}

impl AsyncStoreFixture for PgVectorFixture<'_> {
    type Driver = PostgresDriver<'static>;
    const NAME: &'static str = "linqr-sqlx (PostgreSQL + pgvector)";
    const SIGNED_STORAGE: bool = true;

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        seed: &[T],
    ) -> Result<linqr_store::Dataset<'static, Self::Driver, T>, StorageError> {
        self.fixture.load(slot, seed)
    }
}

#[test]
#[ignore = "checks pgvector reachability when LINQR_TEST_PGVECTOR_URI or LINQR_REQUIRE_PGVECTOR is set"]
fn a_pgvector_server_is_reachable() {
    let Some(uri) = discover_pgvector_uri() else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    PgVectorFixture::connect(&rt, &uri).unwrap_or_else(|why| panic!("pgvector unusable: {why}"));
}

#[test]
fn pgvector_is_certified_across_vector_distance_and_every_mutant_is_caught() {
    let Some(uri) = discover_pgvector_uri() else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = PgVectorFixture::connect(&rt, &uri).unwrap();
    let report = certify_async(&fixture).unwrap_or_else(|why| panic!("{why}"));
    matrix::check(&report);
    let local =
        linqr_conformance::certify_local_async(&fixture, 256).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(local.local_budget, Some(256));
    assert!(
        local
            .verified_capabilities
            .contains(&CapabilityTag::TextPattern)
    );
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|capability| *capability != CapabilityTag::TextPattern)
        .collect();
    assert_eq!(
        report
            .verified_capabilities
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        expected,
        "{:#?}",
        report.outcomes
    );
}

#[tokio::test(flavor = "current_thread")]
async fn pgvector_verify_schema_and_hnsw_advised_indexes_execute_live() -> anyhow::Result<()> {
    let Some(uri) = discover_pgvector_uri() else {
        return Ok(());
    };
    let pool = PgPool::connect(&uri).await?;
    ensure_pgvector_extension(&pool).await?;
    let db = Postgres::pool(&pool).with_pgvector();
    let table_name = next_table_name("hnsw_docs");
    let seed = vec![
        EmbeddingDoc {
            id: 1,
            tenant_id: 42,
            embedding: Vector::new([1.0, 0.0, 0.0]),
            backup: Some(Vector::new([0.0, 1.0, 0.0])),
        },
        EmbeddingDoc {
            id: 2,
            tenant_id: 42,
            embedding: Vector::new([0.0, 1.0, 0.0]),
            backup: None,
        },
        EmbeddingDoc {
            id: 3,
            tenant_id: 42,
            embedding: Vector::new([0.8, 0.6, 0.0]),
            backup: Some(Vector::new([1.0, 0.0, 0.0])),
        },
        EmbeddingDoc {
            id: 4,
            tenant_id: 99,
            embedding: Vector::new([0.0, 0.0, 0.0]),
            backup: None,
        },
    ];
    let table = db.create_table_named(&table_name, &seed).await?;

    // 1. Live schema verification passes for matching `vector(3)` and detects wrong dimension `vector(4)`.
    table.verify().await?;

    #[derive(Queryable)]
    struct WrongDimDoc {
        #[linqr(key)]
        id: u64,
        tenant_id: u64,
        embedding: Vector<4>,
        backup: Option<Vector<3>>,
    }
    let drift_err = db
        .table_named::<WrongDimDoc>(&table_name)
        .verify()
        .await
        .unwrap_err();
    assert!(
        matches!(
            drift_err.reason::<SchemaDrift>(),
            Some(SchemaDrift::TypeMismatch { column, expected, actual, .. })
                if column == "embedding" && expected == "vector(4)" && actual == "vector(3)"
        ),
        "expected vector dimension drift, got: {drift_err:?}"
    );

    // 2. Apply advised HNSW DDL directly against the live table and query with pre-filter + explain.
    let probe = Vector::new([1.0, 0.0, 0.0]);
    let l2_plan = EmbeddingDoc::plan()
        .query(|d| d.tenant_id == 42)
        .order_by(|d| (d.embedding.l2_distance(&probe), d.id))
        .take(2)
        .select(|d| (d.id, d.embedding.l2_distance(&probe)));
    let advice = IndexDialect::Postgres.advise_indexes([&l2_plan]);
    let hnsw_ddl = advice
        .indexes
        .iter()
        .find(|i| i.ddl.contains("USING hnsw"))
        .expect("expected HNSW recommendation")
        .ddl
        .replace("\"embedding_docs\"", &format!("\"{table_name}\""));
    sqlx::query(sqlx::AssertSqlSafe(hnsw_ddl))
        .execute(&pool)
        .await?;

    let top2 = l2_plan.on(&table).all().await?;
    assert_eq!(top2.len(), 2);
    assert_eq!(top2[0].0, 1);
    assert_eq!(top2[1].0, 3);

    let explained = l2_plan.on(&table).explain().await?;
    assert_eq!(explained.engine, "PostgreSQL");

    db.drop_table(&table_name).await?;
    Ok(())
}
