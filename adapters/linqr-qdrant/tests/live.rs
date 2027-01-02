//! Live Qdrant certification, pre-filtered Top-K vector search pushdown,
//! exact vs approximate mode verification, and cross-engine `locally` tests.
//!
//! Discovers Qdrant via `LINQR_TEST_QDRANT_URI`.
//! Without a server, normal `cargo test` skips cleanly; run with `--include-ignored` to enforce
//! that a live Qdrant server is reachable.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::Vector;
use linqr::prelude::*;
use linqr_conformance::fixture::EmbeddingDoc;
use linqr_conformance::*;
use linqr_live::{qdrant_uri as discover_qdrant_uri, unique_name as next_collection_name};
use linqr_qdrant::{Qdrant, QdrantDriver, QdrantExactness, QdrantSearchMode};
use linqr_sqlite::Sqlite;
use linqr_store::{Db, StepKind, StorageError, SyncDriver};
use std::cell::RefCell;
use std::collections::HashMap;

/// Reuses one Qdrant collection per `(slot, entity)` across all conformance cases and mutants,
/// dropping all created collections on teardown.
struct QdrantFixture {
    db: Db<'static, QdrantDriver>,
    collections: RefCell<HashMap<(usize, &'static str), String>>,
}

impl QdrantFixture {
    fn new(uri: &str) -> Self {
        Self {
            db: Qdrant::connect(uri),
            collections: RefCell::new(HashMap::new()),
        }
    }

    fn load<T: TckEntity>(&self, slot: usize, seed: &[T]) -> Result<String, StorageError> {
        let key = (slot, T::schema().entity);
        let name = if let Some(existing) = self.collections.borrow().get(&key) {
            existing.clone()
        } else {
            let created =
                next_collection_name(&format!("tck_{slot}_{}", T::schema().entity.to_lowercase()));
            self.db.create_collection_named::<T>(&created)?;
            self.collections.borrow_mut().insert(key, created.clone());
            created
        };
        self.db.replace_named(&name, seed)?;
        Ok(name)
    }
}

impl Drop for QdrantFixture {
    fn drop(&mut self) {
        let mut failures = Vec::new();
        for name in self.collections.borrow().values() {
            if let Err(error) = self.db.drop_collection(name) {
                failures.push(format!("{name}: {error}"));
            }
        }
        if !failures.is_empty() {
            linqr_live::check_cleanup(Err(failures.join(", ")));
        }
    }
}

impl StoreFixture for QdrantFixture {
    const NAME: &'static str = "linqr-qdrant";

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        linqr_store::Dataset<
            '_,
            impl SyncDriver<Explanation = Result<linqr_store::ExecutionPlan, StorageError>>,
            T,
        >,
        StorageError,
    > {
        Ok(self.db.dataset_named(self.load(slot, rows)?))
    }
}

#[test]
#[ignore = "fails when no Qdrant server is reachable; run with --include-ignored to enforce live certification"]
fn a_qdrant_server_is_reachable() {
    let uri = discover_qdrant_uri().expect("set LINQR_TEST_QDRANT_URI");
    let db = Qdrant::connect(uri);
    db.health_check()
        .unwrap_or_else(|why| panic!("Qdrant is unusable: {why}"));
}

#[test]
fn qdrant_is_certified_across_all_capabilities_and_every_mutant_is_caught() {
    let Some(uri) = discover_qdrant_uri() else {
        return;
    };
    let fixture = QdrantFixture::new(&uri);
    let report = certify(&fixture).unwrap_or_else(|why| panic!("{why}"));
    matrix::check(&report);
    assert!(report.is_compliant(), "{:#?}", report.outcomes);
    assert_eq!(
        report
            .verified_capabilities
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        CapabilityTag::ALL,
        "{:#?}",
        report.outcomes
    );
}

#[test]
fn default_scroll_resumes_at_the_page_boundary_without_prefetching() {
    let Some(uri) = discover_qdrant_uri() else {
        return;
    };
    let fixture = QdrantFixture::new(&uri);
    // Two full scroll pages and one point on a third page.
    let seed: Vec<_> = (1..=513)
        .map(|id| EmbeddingDoc {
            id,
            tenant_id: 42,
            embedding: Vector::new([1.0, 0.0, 0.0]),
            backup: None,
        })
        .collect();
    let name = fixture.load(0, &seed).unwrap();
    let docs = fixture.db.collection_named::<EmbeddingDoc>(&name);
    fixture.db.reset_scan_stats();

    // Unsigned IDs have a string sidecar for exact equality. A range on
    // this representation requires a trusted host.
    let refusal = docs.scoped(|d| d.id >= 2 && d.id <= 3).count().unwrap_err();
    assert!(refusal.is_refusal());
    assert_eq!(fixture.db.scan_stats().scrolls, 0);
    let trusted = fixture
        .db
        .allow_host_scope_filtering()
        .collection_named::<EmbeddingDoc>(&name);
    assert_eq!(
        trusted.scoped(|d| d.id >= 2 && d.id <= 3).count().unwrap(),
        2
    );
    fixture.db.reset_scan_stats();
    assert_eq!(docs.scoped(|d| d.id == 2 || d.id == 3).count().unwrap(), 2);
    assert_eq!(fixture.db.scan_stats().points_fetched, 2);
    fixture.db.reset_scan_stats();

    // Scrolls without payload still carry cardinality across pages.
    assert_eq!(docs.count().unwrap(), seed.len());
    assert_eq!(fixture.db.scan_stats().scrolls, 3);
    fixture.db.reset_scan_stats();

    let mut cursor = docs.select(|d| d.id).stream();
    for id in 1..=256 {
        assert_eq!(cursor.next().unwrap(), Some(id));
    }
    assert_eq!(fixture.db.scan_stats().scrolls, 1);
    assert_eq!(cursor.next().unwrap(), Some(257));
    drop(cursor);
    let stats = fixture.db.scan_stats();
    assert_eq!(stats.scrolls, 2);
    assert_eq!(stats.points_fetched, 512);
}

#[test]
fn qdrant_pushes_prefiltered_vector_search_exact_and_approximate_and_joins_via_seam() {
    let Some(uri) = discover_qdrant_uri() else {
        return;
    };
    let fixture = QdrantFixture::new(&uri);
    let db = &fixture.db;
    let seed = vec![
        EmbeddingDoc {
            id: 1,
            tenant_id: 42,
            embedding: Vector::new([1.0, 0.0, 0.0]),
            backup: None,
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
            backup: None,
        },
        EmbeddingDoc {
            id: 4,
            tenant_id: 99,
            embedding: Vector::new([1.0, 0.0, 0.0]),
            backup: None,
        },
    ];
    let coll_name = fixture.load(0, &seed).unwrap();
    let docs = db.collection_named::<EmbeddingDoc>(&coll_name);
    db.reset_scan_stats();

    let probe = Vector::new([1.0, 0.0, 0.0]);
    let plan = EmbeddingDoc::plan()
        .query(|d| d.tenant_id == 42)
        .order_by(|d| d.embedding.l2_distance(probe))
        .take(2)
        .select(|d| (d.id, d.embedding.l2_distance(probe)));

    // 1. Exact pre-filtered Top-2 uses native Qdrant `/points/query` (zero scrolls!).
    let top2 = plan.on(&docs).all().unwrap();
    assert_eq!(top2.len(), 2);
    assert_eq!(top2[0].0, 1);
    assert_eq!(top2[1].0, 3);

    let stats = db.scan_stats();
    assert_eq!(
        stats.vector_searches, 1,
        "expected native /points/query pushdown"
    );
    assert_eq!(stats.scrolls, 0, "expected zero fallback scrolls");
    assert_eq!(
        stats.points_fetched, 2,
        "expected only top-2 points fetched"
    );
    assert_eq!(stats.last_exactness, Some(QdrantExactness::Exact));

    let explained = plan.on(&docs).explain().unwrap();
    assert_eq!(explained.engine, "Qdrant");
    assert_eq!(explained.steps[0].kind, StepKind::Index);

    // A native offset is consumed once. A secondary key requires a local window.
    let visible = EmbeddingDoc::plan().query(|d| d.tenant_id == 42);
    let page = visible
        .order_by(|d| d.embedding.l2_distance(probe))
        .skip(1)
        .take(1)
        .select(|d| d.id);
    let tied = visible
        .order_by(|d| (d.embedding.l2_distance(probe), d.id))
        .skip(1)
        .take(1)
        .select(|d| d.id);
    db.reset_scan_stats();
    assert!(page.on(&docs).explain().unwrap().uses_index());
    let fallback = tied.on(&docs).explain().unwrap();
    assert!(fallback.scans_table() && fallback.sorts() && !fallback.uses_index());
    assert_eq!(db.scan_stats().points_fetched, 0);
    assert_eq!(page.on(&docs).all().unwrap(), [3]);
    assert_eq!(db.scan_stats().vector_searches, 1);
    assert_eq!(db.scan_stats().scrolls, 0);
    db.reset_scan_stats();
    assert_eq!(tied.on(&docs).all().unwrap(), [3]);
    assert_eq!(db.scan_stats().vector_searches, 0);
    assert!(db.scan_stats().scrolls > 0);

    // Neither a native page nor its scroll equivalent may reapply the offset.
    for (skip, take, expected) in [
        (1, 1, vec![3]),
        (2, 5, vec![2]),
        (3, 1, vec![]),
        (1, 0, vec![]),
    ] {
        let ranked = visible
            .order_by(|d| d.embedding.l2_distance(probe))
            .skip(skip)
            .take(take);
        let local = visible
            .order_by(|d| (d.embedding.l2_distance(probe), d.id))
            .skip(skip)
            .take(take);
        db.reset_scan_stats();
        assert_eq!(ranked.select(|d| d.id).on(&docs).all().unwrap(), expected);
        assert_eq!(db.scan_stats().points_fetched, expected.len());
        assert_eq!(local.select(|d| d.id).on(&docs).all().unwrap(), expected);
        assert_eq!(ranked.on(&docs).count().unwrap(), expected.len());
    }
    let after = visible.order_by(|d| d.embedding.l2_distance(probe)).skip(1);
    assert_eq!(after.select(|d| d.id).on(&docs).first().unwrap(), Some(3));
    // ID 2 is outside this page. Moving the predicate before the page or
    // forgetting the local limit would incorrectly let it through.
    let residual = after.take(1).query(|d| d.id != 3).select(|d| d.id);
    assert!(residual.on(&docs).all().unwrap().is_empty());

    // The disjunction needs a local field comparison. Its first candidate
    // fails, so pushing top-1 ahead of the residual would lose the result.
    let residual = EmbeddingDoc::plan()
        .query(|d| d.tenant_id == 42 && (d.id > 1 || d.id > d.tenant_id))
        .order_by(|d| d.embedding.l2_distance(probe))
        .take(1)
        .select(|d| d.id);
    db.reset_scan_stats();
    assert!(residual.on(&docs).explain().unwrap().scans_table());
    assert_eq!(residual.on(&docs).all().unwrap(), [3]);
    assert_eq!(db.scan_stats().vector_searches, 0);
    assert!(db.scan_stats().scrolls > 0);

    // 2. Opt-in Approximate (HNSW) mode reports `QdrantExactness::Approximate`.
    let approx_db = db.with_search_mode(QdrantSearchMode::Approximate { hnsw_ef: Some(64) });
    let approx_docs = approx_db.collection_named::<EmbeddingDoc>(&coll_name);
    approx_db.reset_scan_stats();
    // The second row falls outside the nearest one but evaluating its
    // secondary key must still report division by zero, even in ANN mode.
    let checked = (&approx_docs)
        .order_by(|d| (d.embedding.l2_distance(probe), 10 / (2 - d.id)))
        .take(1);
    assert!(matches!(
        checked.all(),
        Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
    ));
    assert_eq!(approx_db.scan_stats().vector_searches, 0);
    let approx_plan = plan.on(&approx_docs).explain().unwrap();
    assert!(approx_plan.uses_index());
    assert!(approx_plan.steps[0].operation.contains("approximate"));
    assert_eq!(approx_db.scan_stats().vector_searches, 0);
    let approx_top2 = plan.on(&approx_docs).all().unwrap();
    assert_eq!(approx_top2.len(), 2);
    assert_eq!(approx_top2[0].0, 1);
    let approx_stats = approx_db.scan_stats();
    assert_eq!(approx_stats.vector_searches, 1);
    assert_eq!(
        approx_stats.last_exactness,
        Some(QdrantExactness::Approximate)
    );

    // Both closest points are hidden. Approximation cannot spend the
    // window before a mandatory unsigned range has run on the host.
    let trusted = db
        .allow_host_scope_filtering()
        .with_search_mode(approx_db.search_mode())
        .collection_named::<EmbeddingDoc>(&coll_name);
    let visible = trusted.scoped(|d| d.id > 1 && d.id < 4);
    let nearest = || {
        visible
            .order_by(|d| d.embedding.l2_distance(probe))
            .take(1)
            .select(|d| d.id)
    };
    db.reset_scan_stats();
    assert_eq!(nearest().all().unwrap(), [3]);
    assert!(nearest().explain().unwrap().scans_table());
    assert_eq!(db.scan_stats().vector_searches, 0);
    assert_eq!(db.scan_stats().points_fetched, 4);

    // 3. Cross-engine `locally` join: Qdrant Top-2 vector hits enriched from SQLite metadata!
    #[derive(Queryable, Debug, PartialEq)]
    struct DocTitle {
        #[linqr(key)]
        id: u64,
        title: String,
    }
    let sqlite = Sqlite::in_memory().unwrap();
    let titles = sqlite.blocking().create_table::<DocTitle>().unwrap();
    sqlite
        .insert(&[
            DocTitle {
                id: 1,
                title: "Exact match".into(),
            },
            DocTitle {
                id: 2,
                title: "Orthogonal".into(),
            },
            DocTitle {
                id: 3,
                title: "Close neighbor".into(),
            },
            DocTitle {
                id: 4,
                title: "Other tenant".into(),
            },
        ])
        .unwrap();

    let nearest = docs
        .query(|d| d.tenant_id == 42)
        .order_by(|d| d.embedding.l2_distance(probe))
        .take(2);
    let (nearest, titles) = locally((nearest, &titles), 10);
    let enriched: Vec<(u64, String)> = nearest
        .join(titles.on(|d, t| d.id == t.id))
        .select(|d, t| (d.id, t.title))
        .all()
        .unwrap();
    assert_eq!(
        enriched,
        vec![
            (1, "Exact match".to_owned()),
            (3, "Close neighbor".to_owned()),
        ]
    );
}

#[path = "../src/tests/stub.rs"]
mod stub;

#[test]
fn failed_seed_cleans_its_own_collection_and_reports_failed_cleanup() {
    for status in [200, 400] {
        // Create succeeds, then replacement fails before the clear.
        let (uri, server) = stub::serve(&[200, 400, status, 200]);
        let fixture = QdrantFixture::new(&uri);
        assert!(fixture.load::<EmbeddingDoc>(0, &[]).is_err());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(fixture)));
        assert_eq!(result.is_err(), status == 400);
        Qdrant::connect(uri).health_check().unwrap();
        let paths = server.join().unwrap();
        assert!(paths[0].starts_with("PUT /collections/lr_"));
        assert_eq!(paths[2], paths[0].replacen("PUT", "DELETE", 1));
    }
}
