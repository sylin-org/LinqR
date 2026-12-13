//! Universal [`MongoDriver`] (`AsyncAdapter`) and [`MongoSyncDriver`] (`SyncAdapter`) over
//! [`linqr_store::Db`] and [`linqr_store::Collection`].

use crate::inspect::{explain_async, explain_sync};
use crate::{
    compile_cached_counted_mongo, decode_aggregate_docs, decode_columns, decode_count_docs,
    document_values_by_schema, engine, mongo_error, off_runtime, prepare_pipeline,
    simple_collation, to_document, MongoArtifact, MongoEntity, MongoRefusal,
};
use linqr::{AsyncAdapter, BoxFuture, Queryable, SyncAdapter};
use linqr_store::doc::{
    collection_name, DocumentResult, COUNTED_ROW_FIELD, COUNTED_TOTAL_FIELD,
};
use linqr_store::{
    AsyncCursor, AsyncDriver, Collection, Db, DriverBase, ExecutionPlan, ExplainFuture,
    PhysicalRequest, PhysicalTemplate, RunFacts, Scalar, Schema, StorageError, SyncCursor,
    SyncDriver,
};
use mongodb::bson::{doc, Bson, Document};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::Arc;

// ============================================================================
// Entrypoints: `Mongo` (async) and `MongoSync` (sync)
// ============================================================================

/// Entrypoint for native asynchronous MongoDB [`Db`] handles.
pub struct Mongo;

impl Mongo {
    /// Borrows an existing [`mongodb::Database`] for lifetime `'a`.
    pub fn db<'a>(db: &'a mongodb::Database) -> Db<'a, MongoDriver<'a>> {
        Db::new(MongoDriver {
            db: db.clone(),
            identity: Arc::new(()),
            _lt: PhantomData,
        })
    }

    /// Takes ownership of a [`mongodb::Database`] (`'static`).
    pub fn from_db(db: mongodb::Database) -> Db<'static, MongoDriver<'static>> {
        Db::new(MongoDriver {
            db,
            identity: Arc::new(()),
            _lt: PhantomData,
        })
    }

    /// Connects to `uri` and returns an owned [`Db`] handle to `db_name`.
    pub async fn connect(
        uri: &str,
        db_name: &str,
    ) -> Result<Db<'static, MongoDriver<'static>>, StorageError> {
        let client = mongodb::Client::with_uri_str(uri).await.map_err(engine)?;
        Ok(Self::from_db(client.database(db_name)))
    }
}

/// Entrypoint for synchronous MongoDB [`Db`] handles (safe to invoke inside or outside Tokio).
pub struct MongoSync;

impl MongoSync {
    /// Borrows an existing [`mongodb::sync::Database`] for lifetime `'a`.
    pub fn db<'a>(db: &'a mongodb::sync::Database) -> Db<'a, MongoSyncDriver<'a>> {
        Db::new(MongoSyncDriver {
            db: db.clone(),
            identity: Arc::new(()),
            _lt: PhantomData,
        })
    }

    /// Takes ownership of a [`mongodb::sync::Database`] (`'static`).
    pub fn from_db(db: mongodb::sync::Database) -> Db<'static, MongoSyncDriver<'static>> {
        Db::new(MongoSyncDriver {
            db,
            identity: Arc::new(()),
            _lt: PhantomData,
        })
    }

    /// Connects to `uri` on a scoped helper thread and returns an owned [`Db`] handle to `db_name`.
    pub fn connect(
        uri: &str,
        db_name: &str,
    ) -> Result<Db<'static, MongoSyncDriver<'static>>, StorageError> {
        let uri = uri.to_owned();
        let db_name = db_name.to_owned();
        let db = off_runtime(move || {
            let client = mongodb::sync::Client::with_uri_str(&uri).map_err(engine)?;
            Ok::<_, StorageError>(client.database(&db_name))
        })?;
        Ok(Self::from_db(db))
    }
}

// ============================================================================
// Decoding helpers shared by async and sync drivers
// ============================================================================

fn decode_row_doc(
    schema: &'static Schema,
    art: &MongoArtifact,
    doc: &Document,
) -> Result<Vec<Scalar>, StorageError> {
    match art.projected() {
        Some(_) => decode_columns(art, doc),
        None => document_values_by_schema(schema, doc),
    }
}

fn decode_pipeline_docs(
    schema: &'static Schema,
    art: &MongoArtifact,
    docs: &[Document],
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    match &art.doc_pipeline().result {
        DocumentResult::Aggregate(_) => Ok(vec![decode_aggregate_docs(art, docs)?]),
        DocumentResult::Documents | DocumentResult::Projected => {
            docs.iter().map(|d| decode_row_doc(schema, art, d)).collect()
        }
        DocumentResult::Count => Ok(vec![vec![Scalar::U64(decode_count_docs(docs)? as u64)]]),
        DocumentResult::Exists => Ok(vec![vec![Scalar::Bool(!docs.is_empty())]]),
    }
}

fn extract_counted_doc<'a>(
    envelope: &'a Document,
) -> Result<(u64, &'a Document), StorageError> {
    let total = match envelope.get(COUNTED_TOTAL_FIELD) {
        Some(Bson::Int32(n)) => u64::try_from(*n).map_err(engine)?,
        Some(Bson::Int64(n)) => u64::try_from(*n).map_err(engine)?,
        other => {
            return Err(engine(format!(
                "missing counted total field `{COUNTED_TOTAL_FIELD}`: {other:?}"
            )))
        }
    };
    let row = envelope
        .get_document(COUNTED_ROW_FIELD)
        .map_err(engine)?;
    Ok((total, row))
}

fn base_collection_name(relations: &[String], schema: &'static Schema) -> String {
    relations
        .first()
        .cloned()
        .unwrap_or_else(|| collection_name(schema))
}

// ============================================================================
// Asynchronous Driver: `MongoDriver<'a>`
// ============================================================================

#[derive(Clone, Debug)]
pub struct MongoDriver<'a> {
    db: mongodb::Database,
    identity: Arc<()>,
    _lt: PhantomData<&'a ()>,
}

impl<'a> MongoDriver<'a> {
    pub fn database(&self) -> &mongodb::Database {
        &self.db
    }

    pub fn raw_collection(&self, name: &str) -> mongodb::Collection<Document> {
        self.db.collection(name)
    }

    /// Appends `rows` into the default collection for `T`, numbering `_id` sequentially so source
    /// order matches insertion order.
    pub async fn insert_ordered<T: MongoEntity>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = collection_name(T::schema());
        self.insert_ordered_named(&name, rows).await
    }

    /// Appends `rows` into collection `name`, numbering `_id` sequentially from the current count.
    pub async fn insert_ordered_named<T: MongoEntity>(
        &self,
        name: &str,
        rows: &[T],
    ) -> Result<(), StorageError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            docs.push(to_document(row)?);
        }
        let coll = self.db.collection::<Document>(name);
        let base = coll.count_documents(Document::new()).await.map_err(engine)? as i64;
        for (i, d) in docs.iter_mut().enumerate() {
            d.insert("_id", base + i as i64);
        }
        coll.insert_many(docs).await.map(|_| ()).map_err(engine)
    }

    /// Replaces all documents in the default collection for `T` with `rows` (reusing the collection).
    pub async fn replace_ordered<T: MongoEntity>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = collection_name(T::schema());
        self.replace_ordered_named(&name, rows).await
    }

    /// Replaces all documents in collection `name` with `rows` without dropping the collection.
    pub async fn replace_ordered_named<T: MongoEntity>(
        &self,
        name: &str,
        rows: &[T],
    ) -> Result<(), StorageError> {
        let mut docs = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let mut d = to_document(row)?;
            d.insert("_id", i as i64);
            docs.push(d);
        }
        let coll = self.db.collection::<Document>(name);
        coll.delete_many(doc! {}).await.map_err(engine)?;
        if !docs.is_empty() {
            coll.insert_many(docs).await.map_err(engine)?;
        }
        Ok(())
    }

    pub async fn clear<T: Queryable>(&self) -> Result<(), StorageError> {
        let name = collection_name(T::schema());
        self.clear_named(&name).await
    }

    pub async fn clear_named(&self, name: &str) -> Result<(), StorageError> {
        self.db
            .collection::<Document>(name)
            .delete_many(doc! {})
            .await
            .map(|_| ())
            .map_err(engine)
    }
}

/// Asynchronous pull cursor backed by a live [`mongodb::Cursor<Document>`].
pub struct MongoCursor {
    schema: &'static Schema,
    art: Arc<MongoArtifact>,
    counted: bool,
    total: Option<u64>,
    peeked: Option<Vec<Scalar>>,
    cursor: mongodb::Cursor<Document>,
    exhausted: bool,
}

impl AsyncCursor for MongoCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;
    type NextFuture<'c>
        = BoxFuture<'c, Result<Option<Vec<Scalar>>, StorageError>>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        Box::pin(async move {
            if let Some(first) = self.peeked.take() {
                return Ok(Some(first));
            }
            if self.exhausted {
                return Ok(None);
            }
            match self.cursor.advance().await.map_err(mongo_error)? {
                false => {
                    self.exhausted = true;
                    Ok(None)
                }
                true => {
                    let doc = self.cursor.deserialize_current().map_err(mongo_error)?;
                    if self.counted {
                        let (_, inner) = extract_counted_doc(&doc)?;
                        Ok(Some(decode_row_doc(self.schema, &self.art, inner)?))
                    } else {
                        Ok(Some(decode_row_doc(self.schema, &self.art, &doc)?))
                    }
                }
            }
        })
    }
}

impl<'a> DriverBase for MongoDriver<'a> {
    type Family = AsyncAdapter;
    type Explanation = ExplainFuture<'a>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        collection_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(MongoRefusal::Operator(
            "cannot join collections from different database bindings",
        ))
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let prepared = match prepare_pipeline(&req.template, &req.params, req.relations) {
            Ok(p) => p,
            Err(err) => return Box::pin(std::future::ready(Err(err))),
        };
        let db = self.db.clone();
        let coll_name = base_collection_name(req.relations, req.template.schema);
        Box::pin(async move { explain_async(&db, &coll_name, prepared, description).await })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Box::pin(std::future::ready(Err(error)))
    }
}

impl<'a> AsyncDriver<'a> for MongoDriver<'a> {
    type Cursor<'c>
        = MongoCursor
    where
        Self: 'c;

    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        _exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> {
        Box::pin(async move {
            let prepared = prepare_pipeline(&template, &params, &relations)?;
            let coll_name = base_collection_name(&relations, template.schema);
            let coll = self.db.collection::<Document>(&coll_name);
            let mut cursor = coll
                .aggregate(prepared.pipeline)
                .collation(simple_collation())
                .await
                .map_err(mongo_error)?;
            let mut docs = Vec::new();
            while cursor.advance().await.map_err(mongo_error)? {
                docs.push(cursor.deserialize_current().map_err(mongo_error)?);
            }
            decode_pipeline_docs(template.schema, &prepared.artifact, &docs)
        })
    }

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>> {
        Box::pin(async move {
            let prepared = prepare_pipeline(&template, &params, &relations)?;
            let coll_name = base_collection_name(&relations, template.schema);
            let coll = self.db.collection::<Document>(&coll_name);
            let mut cursor = coll
                .aggregate(prepared.pipeline)
                .collation(simple_collation())
                .await
                .map_err(mongo_error)?;
            let mut docs = Vec::new();
            while cursor.advance().await.map_err(mongo_error)? {
                docs.push(cursor.deserialize_current().map_err(mongo_error)?);
            }
            decode_count_docs(&docs)
        })
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>> {
        Box::pin(async move {
            let prepared = prepare_pipeline(&template, &params, &relations)?;
            let coll_name = base_collection_name(&relations, template.schema);
            let coll = self.db.collection::<Document>(&coll_name);
            let mut cursor = coll
                .aggregate(prepared.pipeline)
                .collation(simple_collation())
                .await
                .map_err(mongo_error)?;
            cursor.advance().await.map_err(mongo_error)
        })
    }

    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c,
    {
        Box::pin(async move {
            let (art, pipeline) = if exact_output_total {
                let (art, _) = compile_cached_counted_mongo(&template)
                    .map_err(StorageError::unsupported)?;
                let pipe = art.bind_with_relations(&params, &relations)?;
                (art, pipe)
            } else {
                let prepared = prepare_pipeline(&template, &params, &relations)?;
                (prepared.artifact, prepared.pipeline)
            };
            let coll_name = base_collection_name(&relations, template.schema);
            let coll = self.db.collection::<Document>(&coll_name);
            let mut cursor = coll
                .aggregate(pipeline)
                .collation(simple_collation())
                .await
                .map_err(mongo_error)?;

            let mut total = None;
            let mut peeked = None;
            let mut exhausted = false;
            if exact_output_total {
                if cursor.advance().await.map_err(mongo_error)? {
                    let doc = cursor.deserialize_current().map_err(mongo_error)?;
                    let (t, inner) = extract_counted_doc(&doc)?;
                    total = Some(t);
                    peeked = Some(decode_row_doc(template.schema, &art, inner)?);
                } else {
                    total = Some(0);
                    exhausted = true;
                }
            }
            let facts = match total {
                Some(t) => RunFacts::output(t),
                None => RunFacts::unknown(),
            };
            Ok((
                facts,
                MongoCursor {
                    schema: template.schema,
                    art,
                    counted: exact_output_total,
                    total,
                    peeked,
                    cursor,
                    exhausted,
                },
            ))
        })
    }
}

// ============================================================================
// Synchronous Driver: `MongoSyncDriver<'a>`
// ============================================================================

#[derive(Clone, Debug)]
pub struct MongoSyncDriver<'a> {
    db: mongodb::sync::Database,
    identity: Arc<()>,
    _lt: PhantomData<&'a ()>,
}

impl<'a> MongoSyncDriver<'a> {
    pub fn database(&self) -> &mongodb::sync::Database {
        &self.db
    }

    pub fn raw_collection(&self, name: &str) -> mongodb::sync::Collection<Document> {
        self.db.collection(name)
    }

    pub fn insert_ordered<T: MongoEntity>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = collection_name(T::schema());
        self.insert_ordered_named(&name, rows)
    }

    pub fn insert_ordered_named<T: MongoEntity>(
        &self,
        name: &str,
        rows: &[T],
    ) -> Result<(), StorageError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            docs.push(to_document(row)?);
        }
        let coll = self.db.collection::<Document>(name);
        off_runtime(move || {
            let base = coll.count_documents(Document::new()).run().map_err(engine)? as i64;
            for (i, d) in docs.iter_mut().enumerate() {
                d.insert("_id", base + i as i64);
            }
            coll.insert_many(docs).run().map(|_| ()).map_err(engine)
        })
    }

    pub fn replace_ordered<T: MongoEntity>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = collection_name(T::schema());
        self.replace_ordered_named(&name, rows)
    }

    pub fn replace_ordered_named<T: MongoEntity>(
        &self,
        name: &str,
        rows: &[T],
    ) -> Result<(), StorageError> {
        let mut docs = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let mut d = to_document(row)?;
            d.insert("_id", i as i64);
            docs.push(d);
        }
        let coll = self.db.collection::<Document>(name);
        off_runtime(move || {
            coll.delete_many(doc! {}).run().map_err(engine)?;
            if !docs.is_empty() {
                coll.insert_many(docs).run().map_err(engine)?;
            }
            Ok(())
        })
    }

    pub fn clear<T: Queryable>(&self) -> Result<(), StorageError> {
        let name = collection_name(T::schema());
        self.clear_named(&name)
    }

    pub fn clear_named(&self, name: &str) -> Result<(), StorageError> {
        let coll = self.db.collection::<Document>(name);
        off_runtime(move || coll.delete_many(doc! {}).run().map(|_| ()).map_err(engine))
    }

    fn run_pipeline(
        &self,
        coll_name: &str,
        pipeline: Vec<Document>,
    ) -> Result<Vec<Document>, StorageError> {
        let coll = self.db.collection::<Document>(coll_name);
        off_runtime(move || {
            let cursor = coll
                .aggregate(pipeline)
                .collation(simple_collation())
                .run()
                .map_err(mongo_error)?;
            cursor.map(|doc| doc.map_err(mongo_error)).collect()
        })
    }
}

pub struct MongoSyncCursor {
    rows: VecDeque<Vec<Scalar>>,
    total: Option<u64>,
}

impl SyncCursor for MongoSyncCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self.rows.pop_front())
    }
}

impl<'a> DriverBase for MongoSyncDriver<'a> {
    type Family = SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        collection_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(MongoRefusal::Operator(
            "cannot join collections from different database bindings",
        ))
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let prepared = prepare_pipeline(&req.template, &req.params, req.relations)?;
        let coll_name = base_collection_name(req.relations, req.template.schema);
        explain_sync(&self.db, &coll_name, prepared, description)
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl<'a> SyncDriver for MongoSyncDriver<'a> {
    type Cursor<'c>
        = MongoSyncCursor
    where
        Self: 'c;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let prepared = prepare_pipeline(&req.template, &req.params, req.relations)?;
        let coll_name = base_collection_name(req.relations, req.template.schema);
        let docs = self.run_pipeline(&coll_name, prepared.pipeline)?;
        decode_pipeline_docs(req.template.schema, &prepared.artifact, &docs)
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        let prepared = prepare_pipeline(&req.template, &req.params, req.relations)?;
        let coll_name = base_collection_name(req.relations, req.template.schema);
        let docs = self.run_pipeline(&coll_name, prepared.pipeline)?;
        decode_count_docs(&docs)
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        let prepared = prepare_pipeline(&req.template, &req.params, req.relations)?;
        let coll_name = base_collection_name(req.relations, req.template.schema);
        let docs = self.run_pipeline(&coll_name, prepared.pipeline)?;
        Ok(!docs.is_empty())
    }

    fn open_cursor_sync<'c>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'c>), StorageError>
    where
        Self: 'c,
    {
        let rows = self.query_rows_sync(PhysicalRequest {
            template: req.template,
            params: req.params,
            relations: req.relations,
            exact_output_total: false,
        })?;
        let total = req.exact_output_total.then_some(rows.len() as u64);
        let facts = match total {
            Some(t) => RunFacts::output(t),
            None => RunFacts::unknown(),
        };
        Ok((
            facts,
            MongoSyncCursor {
                rows: rows.into(),
                total,
            },
        ))
    }
}

/// Type alias for a synchronous MongoDB collection handle.
pub type SyncCollection<'a, T> = Collection<'a, MongoSyncDriver<'a>, T>;
/// Type alias for an asynchronous MongoDB collection handle.
pub type AsyncCollection<'a, T> = Collection<'a, MongoDriver<'a>, T>;
