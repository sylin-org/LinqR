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
    collection_create_body, decode_field, encode_point, is_zero_vector, map_input_err,
    map_runtime_err, payload_selector, vector_slot_name, zero_flag_key,
};
use filter::compile_qdrant_filter;
use http::HttpClient;

use linqr::entity::{Queryable, Schema};
use linqr::ir::{EvalError, Scalar, VectorMetric};
use linqr_store::vector::{
    collection_name, compile_cached_vector, RelationVectorPlan, SearchExactness, SearchMode, VectorPlan, VectorSearchOp,
};
use linqr_store::{
    FieldId, FusedCursor, InputRow, InputRows,
    Collection, Db, DriverBase, ExecutionPlan,
    PhysicalRequest, PhysicalWindow, PlanStep, RunFacts, StepKind, StorageError,
    SyncDriver,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use linqr_store::vector::{SearchExactness as QdrantExactness, SearchMode as QdrantSearchMode};
pub use linqr_store::{Dataset, Db as QdrantDb, StorageError as QdrantError};

type Rows = InputRows<Point>;

struct Point {
    plan: Arc<VectorPlan>,
    slot: usize,
    value: Value,
}

impl InputRow for Point {
    fn read(&self, field: FieldId) -> Result<std::borrow::Cow<'_, Scalar>, StorageError> {
        decode_field(
            &self.plan.relations[self.slot],
            &self.value,
            usize::from(field.0),
        )
        .map(std::borrow::Cow::Owned)
    }
}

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
        plan: Arc<VectorPlan>,
        idx: usize,
        filter: Option<Value>,
    ) -> Rows {
        let driver = self.clone();
        let path = format!("/collections/{name}/points/scroll");
        let mut body = json!({
            "limit": 256, "with_vector": false,
            "with_payload": payload_selector(&plan.relations[idx]),
        });
        if let Some(filter) = filter {
            body["filter"] = filter;
        }
        let mut points = Vec::<Value>::new().into_iter();
        let mut done = false;
        Box::new(std::iter::from_fn(move || {
            loop {
                if let Some(point) = points.next() {
                    return Some(Ok(Point {
                        plan: plan.clone(),
                        slot: idx,
                        value: point,
                    }));
                }
                if done {
                    return None;
                }
                let mut resp = match driver.inner.http.post_json(&path, &body) {
                    Ok(resp) => resp,
                    Err(e) => return Some(Err(e)),
                };
                let Some(Value::Array(page)) = resp.pointer_mut("/result/points").map(Value::take)
                else {
                    return Some(Err(StorageError::engine(format!(
                        "unexpected Qdrant scroll response: {resp}"
                    ))));
                };
                let mut stats = driver.inner.stats.lock().expect("stats lock");
                stats.scrolls += 1;
                stats.points_fetched += page.len();
                stats.last_exactness = Some(SearchExactness::Exact);
                points = page.into_iter();
                match resp.pointer("/result/next_page_offset") {
                    Some(Value::Null) | None => done = true,
                    Some(next) => body["offset"] = next.clone(),
                }
            }
        }))
    }

    fn try_vector_query(
        &self,
        name: &str,
        input: &RelationVectorPlan,
        params: &[Scalar],
        op: &VectorSearchOp,
        qfilter: Option<Value>,
        exact_filter: bool,
    ) -> Result<Option<Vec<Value>>, StorageError> {
        let col = input.schema.col(op.field);
        if col.nullable {
            return Ok(None);
        }

        let Some((skip, maybe_limit)) = op.resolve_window(params) else {
            return Ok(None);
        };
        let is_approx = matches!(self.mode, SearchMode::Approximate { .. });

        // Exact ranking requires a complete filter and no secondary ordering.
        if !is_approx && (op.has_tie_breakers || !exact_filter) {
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
        body.insert("with_payload".to_owned(), payload_selector(input));
        body.insert("with_vector".to_owned(), Value::Bool(false));
        body.insert("params".to_owned(), Value::Object(search_params));
        if let Some(f) = qfilter {
            body.insert("filter".to_owned(), f);
        }

        let mut resp = self.inner.http.post_json(
            &format!("/collections/{name}/points/query"),
            &Value::Object(body),
        )?;
        let Some(Value::Array(points)) = resp.pointer_mut("/result/points").map(Value::take) else {
            return Err(StorageError::engine(format!(
                "unexpected Qdrant query response: {resp}"
            )));
        };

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

        Ok(Some(points))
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

    fn inputs(
        &self,
        plan: &Arc<VectorPlan>,
        relations: &[String],
        params: &[Scalar],
    ) -> Result<Vec<Rows>, StorageError> {
        plan.relations
            .iter()
            .enumerate()
            .map(|(idx, rel_plan)| {
                let name = relations
                    .get(idx)
                    .map(String::as_str)
                    .ok_or_else(|| StorageError::engine(format!("missing relation slot {idx}")))?;
                let qf =
                    compile_qdrant_filter(rel_plan.schema, rel_plan.access.pre_filter.as_ref(), params);
                Ok(self.scroll_relation(name, plan.clone(), idx, qf.filter))
            })
            .collect()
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
                    if plan.relations[0].access.pre_filter.is_some() {
                        "pre-filtered"
                    } else {
                        "unfiltered"
                    }
                ),
                StepKind::Index,
            ));
        } else {
            steps.push(PlanStep::new(
                if plan.relations.iter().any(|r| r.access.pre_filter.is_some()) {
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

impl SyncDriver for QdrantDriver {
    type Cursor<'a> = FusedCursor;

    fn query_decoded_sync<Out: linqr_store::FromRow>(
        &self,
        req: PhysicalRequest<'_>,
    ) -> Result<Vec<Out>, StorageError> {
        self.clone().open_cursor_sync(req)?.1.decode()
    }

    fn query_count_sync(&self, mut req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        Self::validate_params(&req.params)?;
        req.align_enums();
        let (plan, _) = compile_cached_vector(&req.template);
        let inputs = self.inputs(&plan, req.relations, &req.params)?;
        req.count_inputs(inputs, map_runtime_err)
    }

    fn open_cursor_sync<'a>(
        self,
        mut req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        Self::validate_params(&req.params)?;
        req.align_enums();
        let (plan, _) = compile_cached_vector(&req.template);
        if let Some(op) = &plan.search {
            let rel_plan = &plan.relations[0];
            let name = req
                .relations
                .first()
                .map(String::as_str)
                .ok_or_else(|| StorageError::engine("missing primary Qdrant collection"))?;
            let qf = compile_qdrant_filter(rel_plan.schema, rel_plan.access.pre_filter.as_ref(), &req.params);
            if let Some(rows) = self.try_vector_query(
                name,
                rel_plan,
                &req.params,
                op,
                qf.filter,
                qf.exact && rel_plan.access.fully_pushed_filter,
            )? {
                // The server applied the window. Recheck and project the returned
                // candidates through the same field reader as a scroll.
                req.template.blocks[0].window = PhysicalWindow::Unbounded;
                let points = rows.into_iter().map(move |value| Ok(Point {
                    plan: plan.clone(),
                    slot: 0,
                    value,
                }));
                return req.open_inputs(vec![Box::new(points)], map_runtime_err);
            }
        }

        let inputs = self.inputs(&plan, req.relations, &req.params)?;
        req.open_inputs(inputs, map_runtime_err)
    }
}
