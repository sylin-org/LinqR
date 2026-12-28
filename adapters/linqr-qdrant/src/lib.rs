//! Pure-Rust [Qdrant](https://qdrant.tech/) vector database adapter for [LinqR](https://github.com/sylin-org/LinqR).
//!
//! `linqr-qdrant` uses [`linqr_store::vector`] to push infallible metadata pre-filters and
//! Top-K `l2_distance`, `cosine_distance`, and `inner_product` rankings directly to Qdrant's
//! REST API (`/points/query`), while supporting exact fallback scrolling for general relational,
//! grouped, and joined queries so the full LinqR query surface works seamlessly.

#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod codec;
mod filter;
mod http;

use codec::{
    collection_create_body, decode_field, encode_point, is_zero_vector, map_input_err,
    payload_selector, vector_slot_name, zero_flag_key,
};
use filter::compile_qdrant_filter;
use http::{HttpClient, Operation, collection_path};
use std::time::Duration;

use linqr::entity::{Queryable, Schema};
use linqr::ir::{EvalError, Scalar, VectorMetric};
use linqr_store::vector::{
    RelationVectorPlan, SearchExactness, SearchMode, VectorPlan, VectorSearchOp, collection_name,
    compile_cached_vector,
};
use linqr_store::{
    Collection, Db, DriverBase, ExecutionPlan, FieldId, FieldValue, InputDriver, InputRow,
    InputRows, PhysicalRequest, PhysicalTemplate, PhysicalWindow, PlanStep, StepKind, StorageError,
    TerminalDemand,
};

use serde_json::{Map, Value, json};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use linqr_store::vector::{SearchExactness as QdrantExactness, SearchMode as QdrantSearchMode};
pub use linqr_store::{Dataset, StorageError as QdrantError};
/// A database connected to a Qdrant server.
pub type QdrantDb = Db<'static, QdrantDriver>;

type Rows = InputRows<Point>;

// A request borrows its query vector. No bindings enter the cached plan.
struct Search<'a> {
    metric: VectorMetric,
    column: &'static linqr::entity::ColumnDef,
    vector: &'a linqr::VectorData,
    skip: usize,
    limit: Option<usize>,
}

impl Search<'_> {
    // Only a successful native search may discharge this exact window.
    // The evaluator still owns ordering, projection and terminal demand.
    fn consume_window(
        &self,
        template: &mut PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<(), StorageError> {
        let mismatch = || StorageError::engine("Qdrant search does not match the requested window");
        let [block] = template.blocks.as_mut_slice() else {
            return Err(mismatch());
        };
        let bounds = block.window.resolve(params);
        let limit = bounds
            .take
            .or_else(|| matches!(template.demand, TerminalDemand::First(_)).then_some(1));
        if template.join.is_some()
            || !template.groups.is_empty()
            || !block.semi_joins.is_empty()
            || block.group_window.is_some()
            || bounds.skip != self.skip as u64
            || limit != self.limit.map(|n| n as u64)
        {
            return Err(mismatch());
        }
        block.window = PhysicalWindow::Unbounded;
        Ok(())
    }
}

struct Point {
    plan: Arc<VectorPlan>,
    slot: usize,
    value: Value,
}

impl InputRow for Point {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
        decode_field(
            &self.plan.relations[self.slot],
            &self.value,
            usize::from(field.0),
        )
    }
}

/// Reason `linqr-qdrant` declined an operation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QdrantRefusal {
    /// Two collections in one join or semi-join belong to different [`QdrantDriver`] instances or scope policies.
    CrossDatabaseJoin,
    /// A required predicate cannot be enforced exactly by Qdrant.
    UnpushableScope,
}

impl fmt::Display for QdrantRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnpushableScope => {
                f.write_str("Qdrant cannot enforce the entire mandatory scope remotely")
            }
            Self::CrossDatabaseJoin => {
                f.write_str("all collections in a Qdrant join must share a client and scope policy")
            }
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
    stats: Mutex<QdrantScanStats>,
    instance_id: u64,
}

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Entrypoint for constructing [`Db`] handles connected to a Qdrant server.
pub struct Qdrant;

impl Qdrant {
    /// Connects to a Qdrant REST endpoint (e.g. `"http://127.0.0.1:6333"`) in
    /// [`SearchMode::Exact`] mode.
    pub fn connect(base_url: impl Into<String>) -> QdrantDb {
        Self::connect_with_mode(base_url, SearchMode::Exact)
    }

    /// Connects to a Qdrant REST endpoint with an explicit [`SearchMode`].
    pub fn connect_with_mode(base_url: impl Into<String>, mode: SearchMode) -> QdrantDb {
        Self::connect_with_api_key(base_url, None, mode)
    }

    /// Connects to a Qdrant REST endpoint with an optional `api-key` header and [`SearchMode`].
    pub fn connect_with_api_key(
        base_url: impl Into<String>,
        api_key: Option<String>,
        mode: SearchMode,
    ) -> QdrantDb {
        Self::connect_with_timeout(base_url, api_key, mode, Duration::from_secs(30))
    }

    /// Set the timeout per HTTP attempt. Only reads retry, at most twice.
    pub fn connect_with_timeout(
        base_url: impl Into<String>,
        api_key: Option<String>,
        mode: SearchMode,
        timeout: Duration,
    ) -> QdrantDb {
        Db::new(QdrantDriver {
            scope_policy: ScopePolicy::RemoteOnly,
            inner: Arc::new(QdrantInner {
                http: HttpClient::new(base_url, api_key, timeout),
                stats: Mutex::new(QdrantScanStats::default()),
                instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            }),
            mode,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopePolicy {
    RemoteOnly,
    TrustedHost,
}

/// [`linqr_store::SyncDriver`] backed by a live Qdrant server over REST JSON.
#[derive(Clone)]
pub struct QdrantDriver {
    scope_policy: ScopePolicy,
    inner: Arc<QdrantInner>,
    mode: SearchMode,
}

impl fmt::Debug for QdrantDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QdrantDriver")
            .field("base_url", &self.inner.http.base_url())
            .field("mode", &self.mode)
            .field("scope_policy", &self.scope_policy)
            .finish()
    }
}

impl QdrantDriver {
    /// Returns a [`Db`] handle sharing this client configured with `mode`.
    pub fn with_search_mode(&self, mode: SearchMode) -> QdrantDb {
        Db::new(Self {
            mode,
            ..self.clone()
        })
    }

    /// Trust the host to evaluate mandatory predicates that cannot run remotely.
    /// This can transfer out-of-scope candidate rows to the host before filtering.
    /// Only use this for internal work on a host authorized for every candidate
    /// from every input. Keep externally exposed queries on the default policy.
    /// All collections in a native join must use the same policy. A local
    /// mandatory predicate forces a scroll even in approximate mode.
    pub fn allow_host_scope_filtering(&self) -> QdrantDb {
        Db::new(Self {
            scope_policy: ScopePolicy::TrustedHost,
            ..self.clone()
        })
    }

    /// Returns the active [`SearchMode`].
    pub fn search_mode(&self) -> SearchMode {
        self.mode
    }

    /// Returns cumulative scan and search statistics recorded on this client.
    pub fn scan_stats(&self) -> QdrantScanStats {
        *self
            .inner
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Resets scan and search statistics to zero.
    pub fn reset_scan_stats(&self) {
        *self
            .inner
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = QdrantScanStats::default();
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

    /// Creates the default collection for `T`, failing if it already exists.
    pub fn create_collection<T: Queryable>(
        &self,
    ) -> Result<Collection<'static, Self, T>, StorageError> {
        let name = collection_name(T::schema());
        self.create_collection_named(name)
    }

    /// Creates a named Qdrant collection for `T` (failing if it already exists).
    pub fn create_collection_named<T: Queryable>(
        &self,
        name: impl Into<String>,
    ) -> Result<Collection<'static, Self, T>, StorageError> {
        let name = name.into();
        let body = collection_create_body(T::schema());
        self.inner
            .http
            .put_json(&collection_path(&name, ""), &body)?;
        Ok(Collection::named(self.clone(), name))
    }

    /// Drops a Qdrant collection if it exists.
    pub fn drop_collection(&self, name: &str) -> Result<(), StorageError> {
        let (status, json) = self.inner.http.delete(&collection_path(name, ""))?;
        if (200..300).contains(&status) || status == 404 {
            Ok(())
        } else {
            Err(StorageError::engine(format!(
                "qdrant DELETE /collections/{name} failed with HTTP {status}: {json}"
            )))
        }
    }

    /// Ensures the collection exists with `T`'s vector schema without recreating it if present.
    pub fn ensure_collection_named<T: Queryable>(&self, name: &str) -> Result<(), StorageError> {
        let (status, _) = self.inner.http.get(&collection_path(name, ""))?;
        if status == 404 {
            let body = collection_create_body(T::schema());
            self.inner
                .http
                .put_json(&collection_path(name, ""), &body)?;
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
        self.write_named(name, rows, false)
    }

    /// Replaces all rows in the default collection for `T` without dropping and recreating the
    /// collection when it already exists.
    /// This seeding helper deletes then writes batches. Readers can see partial results.
    /// For atomic replacement, stage a collection and switch its alias.
    pub fn replace<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.replace_named(&collection_name(T::schema()), rows)
    }

    /// Replaces all rows in collection `name`, reusing the existing collection when present.
    /// This seeding helper deletes then writes batches. Readers can see partial results.
    /// For atomic replacement, stage a collection and switch its alias.
    pub fn replace_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_named(name, rows, true)
    }

    fn write_named<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
        replace: bool,
    ) -> Result<(), StorageError> {
        // Validate the entire batch before changing the collection. Time-ordered
        // UUIDs keep append order in this process without a per-client counter.
        let points = rows
            .iter()
            .map(encode_point)
            .collect::<Result<Vec<_>, _>>()?;
        self.ensure_collection_named::<T>(name)?;
        if replace {
            self.clear_named(name)?;
        }
        for chunk in points.chunks(256) {
            self.inner.http.put_json(
                &collection_path(name, "/points?wait=true"),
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
            Operation::Mutation,
            &collection_path(name, "/points/delete?wait=true"),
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
        let resp = self.inner.http.post_json(
            Operation::Read,
            &collection_path(name, "/points/count"),
            &Value::Object(body),
        )?;
        resp.pointer("/result/count")
            .and_then(Value::as_u64)
            .ok_or_else(|| StorageError::engine("unexpected Qdrant count response"))
    }

    fn scroll_relation(
        &self,
        name: &str,
        plan: Arc<VectorPlan>,
        idx: usize,
        filter: Option<Value>,
    ) -> Rows {
        let driver = self.clone();
        let path = collection_path(name, "/points/scroll");
        let mut body = json!({
            "limit": 256, "with_vector": false,
            "with_payload": payload_selector(&plan.relations[idx]),
        });
        if let Some(filter) = filter {
            body["filter"] = filter;
        }
        let mut points = Vec::<Value>::new().into_iter();
        let mut done = false;
        let mut seen_offsets = std::collections::HashSet::new();
        let mut empty_pages = 0;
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
                // An error is terminal. Only an explicit next offset reopens this scan.
                done = true;
                let mut resp = match driver.inner.http.post_json(Operation::Read, &path, &body) {
                    Ok(resp) => resp,
                    Err(e) => return Some(Err(e)),
                };
                let Some(Value::Array(page)) = resp.pointer_mut("/result/points").map(Value::take)
                else {
                    return Some(Err(StorageError::engine(
                        "unexpected Qdrant scroll response",
                    )));
                };
                let mut stats = driver
                    .inner
                    .stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                stats.scrolls += 1;
                stats.points_fetched += page.len();
                stats.last_exactness = Some(SearchExactness::Exact);
                drop(stats);
                empty_pages = if page.is_empty() { empty_pages + 1 } else { 0 };

                if let Some(next) = resp
                    .pointer("/result/next_page_offset")
                    .filter(|v| !v.is_null())
                {
                    if !seen_offsets.insert(next.to_string()) {
                        return Some(Err(StorageError::engine(
                            "Qdrant scroll repeated page offset; aborting cyclic pagination",
                        )));
                    }
                    if empty_pages > 64 {
                        return Some(Err(StorageError::engine(
                            "Qdrant scroll exceeded empty-page limit",
                        )));
                    }
                    body["offset"] = next.clone();
                    done = false;
                }
                points = page.into_iter();
            }
        }))
    }

    // Admit every input before any I/O. Native search consumes the window,
    // so it is safe only after Qdrant can enforce the entire mandatory scope.
    fn check_scopes<'a>(
        &self,
        plan: &'a VectorPlan,
        params: &[Scalar],
    ) -> Result<Option<&'a VectorSearchOp>, StorageError> {
        let remote = plan.relations.iter().all(|rel| {
            rel.access.mandatory_scope_pushed
                && rel
                    .access
                    .mandatory_filters
                    .iter()
                    .all(|filter| compile_qdrant_filter(rel.schema, Some(filter), params).exact)
        });
        if remote {
            Ok(plan.search.as_ref())
        } else if self.scope_policy == ScopePolicy::TrustedHost {
            Ok(None)
        } else {
            Err(StorageError::unsupported(QdrantRefusal::UnpushableScope))
        }
    }

    fn access<'a>(
        &self,
        input: &RelationVectorPlan,
        op: Option<&VectorSearchOp>,
        params: &'a [Scalar],
    ) -> (Option<Value>, Option<Search<'a>>) {
        let filter = compile_qdrant_filter(input.schema, input.access.pre_filter.as_ref(), params);
        let search = op.and_then(|op| {
            let column = input.schema.col(op.field);
            let exact_filter = filter.exact && input.access.fully_pushed_filter;
            if column.nullable
                || (matches!(self.mode, SearchMode::Exact)
                    && (op.has_tie_breakers || !exact_filter))
            {
                return None;
            }
            let (skip, limit) = op.resolve_window(params)?;
            let Scalar::Vector(vector) = params.get(usize::from(op.query_param.0))? else {
                return None;
            };
            Some(Search {
                metric: op.metric,
                column,
                vector,
                skip,
                limit,
            })
        });
        (filter.filter, search)
    }

    fn vector_query(
        &self,
        name: &str,
        input: &RelationVectorPlan,
        search: &Search<'_>,
        qfilter: Option<Value>,
    ) -> Result<Vec<Value>, StorageError> {
        let Search {
            metric,
            column: col,
            vector: qvec,
            skip,
            limit: maybe_limit,
        } = *search;
        let is_approx = matches!(self.mode, SearchMode::Approximate { .. });

        // Determine the Qdrant `limit`. For unbounded exact vector ranking (no `take`), count
        // matching points first so we request the full ranked set cleanly.
        let limit = match maybe_limit {
            Some(0) => {
                // Still check zero-norm cosine error on matching rows in Exact mode if needed.
                if !is_approx && metric == VectorMetric::Cosine {
                    self.check_cosine_zero_norm(name, col, qvec, qfilter.as_ref())?;
                }
                return Ok(Vec::new());
            }
            Some(n) => n,
            None => {
                let total = self.count_matching(name, qfilter.clone())?;
                if total == 0 {
                    return Ok(Vec::new());
                }
                usize::try_from(total).unwrap_or(10_000)
            }
        };

        if !is_approx && metric == VectorMetric::Cosine {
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
            Value::String(vector_slot_name(col, metric)),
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
            Operation::Read,
            &collection_path(name, "/points/query"),
            &Value::Object(body),
        )?;
        let Some(Value::Array(points)) = resp.pointer_mut("/result/points").map(Value::take) else {
            return Err(StorageError::engine("unexpected Qdrant query response"));
        };

        {
            let mut stats = self
                .inner
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.vector_searches += 1;
            stats.points_fetched += points.len();
            stats.last_exactness = Some(if is_approx {
                SearchExactness::Approximate
            } else {
                SearchExactness::Exact
            });
        }

        Ok(points)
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
}

impl DriverBase for QdrantDriver {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        collection_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        self.inner.instance_id == other.inner.instance_id && self.scope_policy == other.scope_policy
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(QdrantRefusal::CrossDatabaseJoin)
    }

    fn explain_request(
        &self,
        mut req: PhysicalRequest<'_>,
        description: String,
    ) -> Self::Explanation {
        let (plan, hit) = compile_cached_vector(req.prepare_inputs::<Self>()?);
        let admitted_search = self.check_scopes(&plan, &req.params)?;
        let mut steps = Vec::new();
        for rel in &plan.relations {
            let (filter, search) = self.access(rel, admitted_search, &req.params);
            let filtered = filter.is_some();
            steps.push(match search {
                Some(search) => {
                    let mode = match self.mode {
                        SearchMode::Exact => "exact",
                        SearchMode::Approximate { .. } => "approximate (HNSW)",
                    };
                    let scope = if filtered {
                        "pre-filtered"
                    } else {
                        "unfiltered"
                    };
                    PlanStep::new(
                        format!(
                            "Qdrant vector search ({:?}, {mode}, {scope})",
                            search.metric
                        ),
                        StepKind::Index,
                    )
                }
                None if filtered => PlanStep::new("Qdrant pre-filtered scroll", StepKind::Scan),
                None => PlanStep::new("Qdrant full scroll", StepKind::Scan),
            });
        }
        Ok(req.explain_inputs("Qdrant", description, hit, steps))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl InputDriver for QdrantDriver {
    fn invalid_parameter(error: EvalError) -> StorageError {
        map_input_err(error)
    }

    fn runtime_error(error: EvalError) -> StorageError {
        match error {
            EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
            other => StorageError::Eval(other),
        }
    }

    fn inputs(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Vec<InputRows<impl InputRow + 'static>>, StorageError> {
        let (plan, _) = compile_cached_vector(&req.template);
        let admitted_search = self.check_scopes(&plan, &req.params)?;
        if let ([rel], [name]) = (plan.relations.as_slice(), req.relations) {
            let (filter, search) = self.access(rel, admitted_search, &req.params);
            let Some(search) = search else {
                return Ok(vec![self.scroll_relation(name, plan, 0, filter)]);
            };
            let rows = self.vector_query(name, rel, &search, filter)?;
            search.consume_window(&mut req.template, &req.params)?;
            let rows: Rows = Box::new(rows.into_iter().map(move |value| {
                Ok(Point {
                    plan: plan.clone(),
                    slot: 0,
                    value,
                })
            }));
            return Ok(vec![rows]);
        }

        // Scrolling supplies candidates only. Leave every local stage intact.
        Ok(plan
            .relations
            .iter()
            .zip(req.relations)
            .map(|(rel, name)| {
                let (filter, _) = self.access(rel, None, &req.params);
                self.scroll_relation(name, plan.clone(), usize::from(rel.slot.0), filter)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests;
