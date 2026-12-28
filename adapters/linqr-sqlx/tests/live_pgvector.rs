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
use linqr_sqlx::{Db, Postgres, PostgresDriver, StorageError};
use linqr_store::SchemaDrift;
use linqr_store::sql::IndexDialect;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

const PGVECTOR_URI_ENV: &str = "LINQR_TEST_PGVECTOR_URI";

fn discover_pgvector_uri() -> Option<String> {
    std::env::var(PGVECTOR_URI_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn next_table_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "_linqr_pgv_{}_{}_{}",
        std::process::id(),
        tag,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct PgVectorFixture<'a> {
    rt: &'a tokio::runtime::Runtime,
    db: Db<'static, PostgresDriver<'static>>,
    tables: RefCell<HashMap<(usize, &'static str), String>>,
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
        let pool: PgPool = rt
            .block_on(async {
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .max_lifetime(None)
                    .idle_timeout(None)
                    .after_connect(|conn, _| {
                        Box::pin(async move {
                            sqlx::query("SET search_path TO pg_temp, public, pg_catalog")
                                .execute(conn)
                                .await?;
                            Ok(())
                        })
                    })
                    .connect(uri)
                    .await?;
                ensure_pgvector_extension(&pool).await?;
                Ok::<_, sqlx::Error>(pool)
            })
            .map_err(StorageError::engine)?;
        let db = Postgres::from_pool(pool).with_pgvector();
        Ok(Self {
            rt,
            db,
            tables: RefCell::new(HashMap::new()),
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
        let key = (slot, T::schema().entity);
        let name = if let Some(existing) = self.tables.borrow().get(&key) {
            let name = existing.clone();
            let sql = format!("DELETE FROM pg_temp.\"{}\"", name.replace('"', "\"\""));
            self.rt
                .block_on(
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .execute(self.db.pool().expect("pool fixture")),
                )
                .map_err(StorageError::engine)?;
            name
        } else {
            let created =
                next_table_name(&format!("tck_{slot}_{}", T::schema().entity.to_lowercase()));
            self.rt
                .block_on(self.db.create_temp_table_named::<T>(&created))?;
            self.tables.borrow_mut().insert(key, created.clone());
            created
        };
        self.rt.block_on(self.db.insert_named::<T>(&name, seed))?;
        Ok(self.db.dataset_named(name))
    }
}

#[test]
#[ignore = "checks pgvector reachability when LINQR_TEST_PGVECTOR_URI or LINQR_REQUIRE_PGVECTOR is set"]
fn a_pgvector_server_is_reachable() {
    let Some(uri) = discover_pgvector_uri() else {
        assert!(
            std::env::var_os("LINQR_REQUIRE_PGVECTOR").is_none(),
            "{PGVECTOR_URI_ENV} is required when LINQR_REQUIRE_PGVECTOR is set"
        );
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
        assert!(
            std::env::var("LINQR_REQUIRE_PGVECTOR").as_deref() != Ok("1"),
            "required certification service unavailable"
        );
        eprintln!("service unavailable, certification not run");

        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = PgVectorFixture::connect(&rt, &uri).unwrap();
    let report = certify_async(&fixture).unwrap_or_else(|why| panic!("{why}"));
    matrix::check(&report);
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|capability| {
            !matches!(
                capability,
                CapabilityTag::ExactDecimalDivision | CapabilityTag::TextPattern
            )
        })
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
