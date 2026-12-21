//! Pure-Rust [Qdrant](https://qdrant.tech/) vector database adapter for [LinqR](https://github.com/sylin-org/LinqR).
//!
//! `linqr-qdrant` uses [`linqr_store::vector`] to push infallible metadata pre-filters and
//! Top-K `l2_distance`, `cosine_distance`, and `inner_product` rankings directly to Qdrant's
//! REST API (`/points/query`), while supporting exact fallback scrolling for general relational,
//! grouped, and joined queries so the full LinqR query surface works seamlessly.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod codec;
mod filter;
mod http;

use codec::{
    collection_create_body, decode_point_payload, encode_point, is_zero_vector, map_input_err,
    map_runtime_err, vector_slot_name, zero_flag_key,
};
use filter::compile_qdrant_filter;
use http::HttpClient;

use linqr::entity::{Queryable, Schema};
use linqr::ir::{EvalError, Scalar, VectorMetric};
use linqr_store::vector::{
    collection_name, compile_cached_vector, SearchExactness, SearchMode, VectorSearchOp,
};
use linqr_store::{
    align_enum_params, eval_fused_multi_aggregate, eval_fused_multi_count, eval_fused_multi_exists,
    eval_fused_multi_projected, restore_output_enums, Collection, Db, DriverBase, ExecutionPlan,
    PhysicalRequest, PhysicalTemplate, PhysicalWindow, PlanStep, RunFacts, StepKind, StorageError,
    SyncCursor, SyncDriver, TerminalDemand,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use linqr_store::vector::{SearchExactness as QdrantExactness, SearchMode as QdrantSearchMode};
pub use linqr_store::{Dataset, Db as QdrantDb, StorageError as QdrantError};

/// Reason `linqr-qdrant` declined an operation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QdrantRefusal {
    /// Two collections in one join or semi-join belong to different [`QdrantDriver`] instances.
    CrossDatabaseJoin,
}

impl fmt::Display for QdrantRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CrossDatabaseJoin => f.write_str(
                "all collections in a Qdrant join must belong to the same client; use .seam() to join across sources",
            ),
        }
    }
}

impl std::error::Error for QdrantRefusal {}

/// Execution statistics observed on a [`QdrantDriver`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QdrantScanStats {
    /// Number of native `/points/query` vector similarity searches issued.
    pub vector_searches: usize,
    /// Number of `/points/scroll` scans issued.
    pub scrolls: usize,
    /// Total number of points fetched from Qdrant across searches and scrolls.
    pub points_fetched: usize,
    /// Accuracy mode used by the most recent query execution.
    pub last_exactness: Option<SearchExactness>,
}

struct QdrantInner {
    http: HttpClient,
    next_ids: Mutex<HashMap<String, u64>>,
    stats: Mutex<QdrantScanStats>,
    instance_id: u64,
}

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Entrypoint for constructing [`Db`] handles connected to a Qdrant server.
pub struct Qdrant;

impl Qdrant {
    /// Connects to a Qdrant REST endpoint (e.g. `"http://127.0.0.1:6333"`) in
    /// [`SearchMode::Exact`] mode.
    pub fn connect(base_url: impl Into<String>) -> Db<'static, QdrantDriver> {
        Self::connect_with_mode(base_url, SearchMode::Exact)
    }

    /// Connects to a Qdrant REST endpoint with an explicit [`SearchMode`].
    pub fn connect_with_mode(
        base_url: impl Into<String>,
        mode: SearchMode,
    ) -> Db<'static, QdrantDriver> {
        Self::connect_with_api_key(base_url, None, mode)
    }

    /// Connects to a Qdrant REST endpoint with an optional `api-key` header and [`SearchMode`].
    pub fn connect_with_api_key(
        base_url: impl Into<String>,
        api_key: Option<String>,
        mode: SearchMode,
    ) -> Db<'static, QdrantDriver> {
        Db::new(QdrantDriver {
            inner: Arc::new(QdrantInner {
                http: HttpClient::new(base_url, api_key),
                next_ids: Mutex::new(HashMap::new()),
                stats: Mutex::new(QdrantScanStats::default()),
                instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            }),
            mode,
        })
    }
}

/// [`linqr_store::SyncDriver`] backed by a live Qdrant server over REST JSON.
#[derive(Clone)]
pub struct QdrantDriver {
    inner: Arc<QdrantInner>,
    mode: SearchMode,
}

impl fmt::Debug for QdrantDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QdrantDriver")
            .field("base_url", &self.inner.http.base_url())
            .field("mode", &self.mode)
            .finish()
    }
}

impl QdrantDriver {
    /// Returns a [`Db`] handle sharing this client configured with `mode`.
    pub fn with_search_mode(&self, mode: SearchMode) -> Db<'static, QdrantDriver> {
        Db::new(Self {
            inner: Arc::clone(&self.inner),
            mode,
        })
    }

    /// Returns the active [`SearchMode`].
    pub fn search_mode(&self) -> SearchMode {
        self.mode
    }

    /// Returns cumulative scan and search statistics recorded on this client.
    pub fn scan_stats(&self) -> QdrantScanStats {
        *self.inner.stats.lock().expect("stats lock")
    }

    /// Resets scan and search statistics to zero.
    pub fn reset_scan_stats(&self) {
        *self.inner.stats.lock().expect("stats lock") = QdrantScanStats::default();
    }

    /// Verifies that the Qdrant server responds cleanly to `/readyz`.
    pub fn health_check(&self) -> Result<(), StorageError> {
        let status = self.inner.http.get_status("/readyz")?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(StorageError::engine(format!(
                "qdrant /readyz returned HTTP {status}"
            )))
        }
    }

    /// Creates the default Qdrant collection for `T` (dropping any existing collection with the
    /// same name) and returns its [`Collection`] handle.
    pub fn create_collection<T: Queryable>(
        &self,
    ) -> Result<Collection<'static, Self, T>, StorageError> {
        let name = collection_name(T::schema());
        self.create_collection_named(name)
    }

    /// Creates a named Qdrant collection for `T` (recreating it if it already exists).
    pub fn create_collection_named<T: Queryable>(
        &self,
        name: impl Into<String>,
    ) -> Result<Collection<'static, Self, T>, StorageError> {
        let name = name.into();
        let _ = self.drop_collection(&name);
        let body = collection_create_body(T::schema());
        self.inner
            .http
            .put_json(&format!("/collections/{name}"), &body)?;
        self.inner
            .next_ids
            .lock()
            .expect("next_ids lock")
            .insert(name.clone(), 1);
        Ok(Collection::named(self.clone(), name))
    }

    /// Drops a Qdrant collection if it exists.
    pub fn drop_collection(&self, name: &str) -> Result<(), StorageError> {
        let (status, json) = self.inner.http.delete(&format!("/collections/{name}"))?;
        if (200..300).contains(&status) || status == 404 {
            self.inner
                .next_ids
                .lock()
                .expect("next_ids lock")
                .remove(name);
            Ok(())
        } else {
            Err(StorageError::engine(format!(
                "qdrant DELETE /collections/{name} failed with HTTP {status}: {json}"
            )))
        }
    }

    /// Ensures the collection exists with `T`'s vector schema without recreating it if present.
    pub fn ensure_collection_named<T: Queryable>(&self, name: &str) -> Result<(), StorageError> {
        let (status, _) = self.inner.http.get(&format!("/collections/{name}"))?;
        if status == 404 {
            let body = collection_create_body(T::schema());
            self.inner
                .http
                .put_json(&format!("/collections/{name}"), &body)?;
        } else if !(200..300).contains(&status) {
            return Err(StorageError::engine(format!(
                "qdrant GET /collections/{name} returned HTTP {status}"
            )));
        }
        Ok(())
    }

    /// Appends `rows` into the default collection for `T`.
    pub fn insert<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.insert_named(&collection_name(T::schema()), rows)
    }

    /// Appends `rows` into collection `name`.
    pub fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        let mut points = Vec::with_capacity(rows.len());
        let start_id = {
            let mut guard = self.inner.next_ids.lock().expect("next_ids lock");
            let entry = guard.entry(name.to_owned()).or_insert(1);
            let start = *entry;
            *entry = start.saturating_add(rows.len() as u64);
            start
        };
        for (i, row) in rows.iter().enumerate() {
            points.push(encode_point(row, start_id + i as u64)?);
        }
        self.ensure_collection_named::<T>(name)?;
        if points.is_empty() {
            return Ok(());
        }
        for chunk in points.chunks(256) {
            self.inner.http.put_json(
                &format!("/collections/{name}/points?wait=true"),
                &json!({ "points": chunk }),
            )?;
        }
        Ok(())
    }

    /// Replaces all rows in the default collection for `T` without dropping and recreating the
    /// collection when it already exists.
    pub fn replace<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.replace_named(&collection_name(T::schema()), rows)
    }

    /// Replaces all rows in collection `name`, reusing the existing collection when present.
    pub fn replace_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        let mut points = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            points.push(encode_point(row, (i as u64) + 1)?);
        }
        self.ensure_collection_named::<T>(name)?;
        self.clear_named(name)?;
        self.inner
            .next_ids
            .lock()
            .expect("next_ids lock")
            .insert(name.to_owned(), (points.len() as u64) + 1);
        for chunk in points.chunks(256) {
            self.inner.http.put_json(
                &format!("/collections/{name}/points?wait=true"),
                &json!({ "points": chunk }),
            )?;
        }
        Ok(())
    }

    /// Removes all points from the default collection for `T`.
    pub fn clear<T: Queryable>(&self) -> Result<(), StorageError> {
        self.clear_named(&collection_name(T::schema()))
    }

    /// Removes all points from collection `name` while keeping its schema intact.
    pub fn clear_named(&self, name: &str) -> Result<(), StorageError> {
        self.inner.http.post_json(
            &format!("/collections/{name}/points/delete?wait=true"),
            &json!({ "filter": {} }),
        )?;
        Ok(())
    }

    fn count_matching(&self, name: &str, filter: Option<Value>) -> Result<u64, StorageError> {
        let mut body = Map::new();
        body.insert("exact".to_owned(), Value::Bool(true));
        if let Some(f) = filter {
            body.insert("filter".to_owned(), f);
        }
        let resp = self
            .inner
            .http
            .post_json(&format!("/collections/{name}/points/count"), &Value::Object(body))?;
        resp.pointer("/result/count")
            .and_then(Value::as_u64)
            .ok_or_else(|| StorageError::engine(format!("unexpected Qdrant count response: {resp}")))
    }

    fn scroll_relation(
        &self,
        name: &str,
        schema: &Schema,
        qfilter: Option<Value>,
        enum_variants: &[Option<&'static [&'static str]>],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let mut rows = Vec::new();
        let mut offset: Option<Value> = None;

        loop {
            let mut body = Map::new();
            body.insert("limit".to_owned(), json!(256));
            body.insert("with_payload".to_owned(), Value::Bool(true));
            body.insert("with_vector".to_owned(), Value::Bool(false));
            if let Some(ref f) = qfilter {
                body.insert("filter".to_owned(), f.clone());
            }
            if let Some(ref off) = offset {
                body.insert("offset".to_owned(), off.clone());
            }

            let resp = self.inner.http.post_json(
                &format!("/collections/{name}/points/scroll"),
                &Value::Object(body),
            )?;
            let points = resp
                .pointer("/result/points")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    StorageError::engine(format!("unexpected Qdrant scroll response: {resp}"))
                })?;

            {
                let mut stats = self.inner.stats.lock().expect("stats lock");
                stats.scrolls += 1;
                stats.points_fetched += points.len();
                stats.last_exactness = Some(SearchExactness::Exact);
            }

            for pt in points {
                let payload = pt
                    .get("payload")
                    .and_then(Value::as_object)
                    .ok_or_else(|| StorageError::engine("Qdrant point missing payload object"))?;
                rows.push(decode_point_payload(schema, payload, enum_variants)?);
            }

            match resp.pointer("/result/next_page_offset") {
                Some(Value::Null) | None => break,
                Some(next) => offset = Some(next.clone()),
            }
        }
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_vector_query(
        &self,
        name: &str,
        schema: &'static Schema,
        template: &PhysicalTemplate,
        params: &[Scalar],
        op: &VectorSearchOp,
        qfilter: Option<Value>,
        exact_filter: bool,
        enum_variants: &[Option<&'static [&'static str]>],
    ) -> Result<Option<Vec<Vec<Scalar>>>, StorageError> {
        let col = schema.col(op.field);
        if col.nullable {
            return Ok(None);
        }

        let Some((skip, maybe_limit)) = op.resolve_window(params) else {
            return Ok(None);
        };
        let is_approx = matches!(self.mode, SearchMode::Approximate { .. });

        // In Exact mode, push directly to `/points/query` only when there are no tie-breakers,
        // no residual predicates, and no unpushed distance threshold (so Top-K results are 100%
        // exact). In Approximate mode, always execute native ANN `/points/query`.
        if !is_approx && (op.has_tie_breakers || op.has_residual_filter || !exact_filter || op.threshold.is_some()) {
            return Ok(None);
        }

        let Some(Scalar::Vector(qvec)) = params.get(op.query_param.0 as usize) else {
            return Ok(None);
        };

        // Determine the Qdrant `limit`. For unbounded exact vector ranking (no `take`), count
        // matching points first so we request the full ranked set cleanly.
        let limit = match maybe_limit {
            Some(0) => {
                // Still check zero-norm cosine error on matching rows in Exact mode if needed.
                if !is_approx && op.metric == VectorMetric::Cosine {
                    self.check_cosine_zero_norm(name, col, qvec, qfilter.as_ref())?;
                }
                return Ok(Some(Vec::new()));
            }
            Some(n) => n,
            None => {
                let total = self.count_matching(name, qfilter.clone())?;
                if total == 0 {
                    return Ok(Some(Vec::new()));
                }
                usize::try_from(total).unwrap_or(10_000)
            }
        };

        if !is_approx && op.metric == VectorMetric::Cosine {
            self.check_cosine_zero_norm(name, col, qvec, qfilter.as_ref())?;
        }

        let query_arr: Vec<Value> = qvec
            .iter()
            .map(|&c| {
                let canon = if c == 0.0 { 0.0f32 } else { c };
                json!(f64::from(canon))
            })
            .collect();

        let mut search_params = Map::new();
        match self.mode {
            SearchMode::Exact => {
                search_params.insert("exact".to_owned(), Value::Bool(true));
            }
            SearchMode::Approximate { hnsw_ef } => {
                search_params.insert("exact".to_owned(), Value::Bool(false));
                if let Some(ef) = hnsw_ef {
                    search_params.insert("hnsw_ef".to_owned(), json!(ef));
                }
            }
        }

        let mut body = Map::new();
        body.insert("query".to_owned(), Value::Array(query_arr));
        body.insert(
            "using".to_owned(),
            Value::String(vector_slot_name(col, op.metric)),
        );
        body.insert("limit".to_owned(), json!(limit));
        if skip > 0 {
            body.insert("offset".to_owned(), json!(skip));
        }
        body.insert("with_payload".to_owned(), Value::Bool(true));
        body.insert("with_vector".to_owned(), Value::Bool(false));
        body.insert("params".to_owned(), Value::Object(search_params));
        if let Some(f) = qfilter {
            body.insert("filter".to_owned(), f);
        }

        let resp = self.inner.http.post_json(
            &format!("/collections/{name}/points/query"),
            &Value::Object(body),
        )?;
        let points = resp
            .pointer("/result/points")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                StorageError::engine(format!("unexpected Qdrant query response: {resp}"))
            })?;

        {
            let mut stats = self.inner.stats.lock().expect("stats lock");
            stats.vector_searches += 1;
            stats.points_fetched += points.len();
            stats.last_exactness = Some(if is_approx {
                SearchExactness::Approximate
            } else {
                SearchExactness::Exact
            });
        }

        let mut decoded = Vec::with_capacity(points.len());
        for pt in points {
            let payload = pt
                .get("payload")
                .and_then(Value::as_object)
                .ok_or_else(|| StorageError::engine("Qdrant point missing payload object"))?;
            decoded.push(decode_point_payload(schema, payload, enum_variants)?);
        }

        // Evaluate exact projections and final ordering on only the K returned points without
        // re-applying the already-pushed `skip`/`take` window.
        let mut post_tpl = template.clone();
        post_tpl.blocks[0].window = PhysicalWindow::Unbounded;
        let mut out = eval_fused_multi_projected(&post_tpl, params, &[decoded])
            .map_err(map_runtime_err)?;
        restore_output_enums(&post_tpl, &mut out);
        Ok(Some(out))
    }

    fn check_cosine_zero_norm(
        &self,
        name: &str,
        col: &linqr::entity::ColumnDef,
        query: &linqr::VectorData,
        qfilter: Option<&Value>,
    ) -> Result<(), StorageError> {
        if is_zero_vector(query) {
            if self.count_matching(name, qfilter.cloned())? > 0 {
                return Err(StorageError::Eval(EvalError::NonFiniteFloat));
            }
            return Ok(());
        }
        let zero_cond = json!({
            "key": zero_flag_key(col),
            "match": { "value": true }
        });
        let combined = match qfilter {
            Some(f) => json!({ "must": [f.clone(), zero_cond] }),
            None => json!({ "must": [zero_cond] }),
        };
        if self.count_matching(name, Some(combined))? > 0 {
            return Err(StorageError::Eval(EvalError::NonFiniteFloat));
        }
        Ok(())
    }

    fn validate_params(params: &[Scalar]) -> Result<(), StorageError> {
        for p in params {
            p.validate().map_err(map_input_err)?;
        }
        Ok(())
    }

    fn load_relations(
        &self,
        plan: &linqr_store::vector::VectorPlan,
        relations: &[String],
        params: &[Scalar],
    ) -> Result<Vec<Vec<Vec<Scalar>>>, StorageError> {
        let mut loaded = Vec::with_capacity(plan.relations.len());
        for (idx, rel_plan) in plan.relations.iter().enumerate() {
            let name = relations
                .get(idx)
                .map(String::as_str)
                .ok_or_else(|| StorageError::engine(format!("missing relation slot {idx}")))?;
            let qf = compile_qdrant_filter(rel_plan.schema, rel_plan.pre_filter.as_ref(), params);
            let rows = self.scroll_relation(name, rel_plan.schema, qf.filter, &rel_plan.enum_variants)?;
            loaded.push(rows);
        }
        Ok(loaded)
    }
}

impl DriverBase for QdrantDriver {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        collection_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        self.inner.instance_id == other.inner.instance_id
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(QdrantRefusal::CrossDatabaseJoin)
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let (plan, cache_hit) = compile_cached_vector(&req.template);
        let mut steps = Vec::new();
        if let Some(op) = &plan.search {
            let mode_label = match self.mode {
                SearchMode::Exact => "exact",
                SearchMode::Approximate { .. } => "approximate (HNSW)",
            };
            steps.push(PlanStep::new(
                format!(
                    "Qdrant vector search ({:?}, {}, {})",
                    op.metric,
                    mode_label,
                    if plan.relations[0].pre_filter.is_some() {
                        "pre-filtered"
                    } else {
                        "unfiltered"
                    }
                ),
                StepKind::Index,
            ));
        } else {
            steps.push(PlanStep::new(
                if plan.relations.iter().any(|r| r.pre_filter.is_some()) {
                    "Qdrant pre-filtered scroll"
                } else {
                    "Qdrant full scroll"
                },
                StepKind::Scan,
            ));
        }
        Ok(ExecutionPlan {
            engine: "Qdrant",
            logical: description,
            cache_hit,
            steps,
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

/// Pull-based synchronous cursor returned by [`QdrantDriver`].
pub struct QdrantCursor {
    rows: std::vec::IntoIter<Vec<Scalar>>,
    total: Option<u64>,
}

impl SyncCursor for QdrantCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self.rows.next())
    }

    fn output_total(&self) -> Option<u64> {
        self.total
    }
}

impl SyncDriver for QdrantDriver {
    type Cursor<'a> = QdrantCursor;

    fn query_rows_sync(
        &self,
        req: PhysicalRequest<'_>,
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        Self::validate_params(&req.params)?;
        let (plan, _) = compile_cached_vector(&req.template);
        let (aligned, _) = align_enum_params(&req.template, &req.params);

        if let Some(op) = &plan.search {
            let rel_plan = &plan.relations[0];
            let name = req
                .relations
                .first()
                .map(String::as_str)
                .ok_or_else(|| StorageError::engine("missing primary Qdrant collection"))?;
            let qf = compile_qdrant_filter(rel_plan.schema, rel_plan.pre_filter.as_ref(), &aligned);
            if let Some(rows) = self.try_vector_query(
                name,
                rel_plan.schema,
                &req.template,
                &aligned,
                op,
                qf.filter,
                qf.exact && rel_plan.fully_pushed_filter,
                &rel_plan.enum_variants,
            )? {
                return Ok(rows);
            }
        }

        let rel_rows = self.load_relations(&plan, req.relations, &aligned)?;
        match &req.template.demand {
            TerminalDemand::Aggregate(_) => {
                let row = eval_fused_multi_aggregate(&req.template, &aligned, &rel_rows)?;
                let mut rows = vec![row];
                restore_output_enums(&req.template, &mut rows);
                Ok(rows)
            }
            _ => {
                let mut out = eval_fused_multi_projected(&req.template, &aligned, &rel_rows)
                    .map_err(map_runtime_err)?;
                restore_output_enums(&req.template, &mut out);
                Ok(out)
            }
        }
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        Self::validate_params(&req.params)?;
        let (plan, _) = compile_cached_vector(&req.template);
        let (aligned, _) = align_enum_params(&req.template, &req.params);
        let rel_rows = self.load_relations(&plan, req.relations, &aligned)?;
        eval_fused_multi_count(&req.template, &aligned, &rel_rows).map_err(map_runtime_err)
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        Self::validate_params(&req.params)?;
        let (plan, _) = compile_cached_vector(&req.template);
        let (aligned, _) = align_enum_params(&req.template, &req.params);
        let rel_rows = self.load_relations(&plan, req.relations, &aligned)?;
        eval_fused_multi_exists(&req.template, &aligned, &rel_rows).map_err(map_runtime_err)
    }

    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        let exact_total = req.exact_output_total;
        let rows = self.query_rows_sync(req)?;
        let total = exact_total.then_some(rows.len() as u64);
        let facts = match total {
            Some(n) => RunFacts::output(n),
            None => RunFacts::unknown(),
        };
        Ok((
            facts,
            QdrantCursor {
                rows: rows.into_iter(),
                total,
            },
        ))
    }
}
