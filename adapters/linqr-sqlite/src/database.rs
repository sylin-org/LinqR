//! Multi-table SQLite database supporting `.with(..)`, `.without(..)`, and projected `.join(..)`
//! through `linqr-storage`'s `StorageRelation` and `ArtifactCache`.

use crate::watch::{open_statement, run_statement, SqlitePager, SqliteWatch, Statement};
use crate::{
    compile_cached_sqlite, compile_sqlite_where, create_and_seed_table, decode_row, engine,
    open_connection, read_scalars, run_sqlite_async, table_name, validate_and_bind_params,
    PlaceholderStyle, SqliteArtifact, SqliteRefusal,
};
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::{AggregateSource, SumTotal};
use linqr::paging::{AsyncPager, PagingSource};
use linqr::query::IntoFilter;
use linqr::watch::{WatchSource, Watcher};
use linqr::{LinqSource, Plan, Queryable};
use linqr_storage::*;
use rusqlite::Connection;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct SqliteDatabaseInner {
    db_id: u64,
    uri: String,
    conn: Mutex<Connection>,
}

/// A multi-table in-memory SQLite database whose tables can be filtered, joined, grouped,
/// summarized, watched, and paged together.
#[derive(Clone)]
pub struct SqliteDatabase {
    inner: Arc<SqliteDatabaseInner>,
}

impl SqliteDatabase {
    /// Opens a fresh, isolated multi-table in-memory SQLite database with checked arithmetic and
    /// decimal UDFs registered.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        static NEXT_DB: AtomicU64 = AtomicU64::new(0);
        let db_id = NEXT_DB.fetch_add(1, Ordering::Relaxed);
        let uri = format!("file:linqr_sqlite_db_{db_id}?mode=memory&cache=shared");
        let conn = open_connection(&uri)?;
        Ok(Self {
            inner: Arc::new(SqliteDatabaseInner {
                db_id,
                uri,
                conn: Mutex::new(conn),
            }),
        })
    }

    /// Creates and seeds the default table (`table_name(T::schema())`) for entity `T`, returning a
    /// queryable handle to it.
    pub fn create_table<T: Queryable>(&self, seed: &[T]) -> Result<SqliteTable<T>, StorageError> {
        let name = table_name(T::schema());
        self.create_table_named(name, seed)
    }

    /// Creates and seeds a table named `name` for entity `T`, returning a queryable handle to it.
    pub fn create_table_named<T: Queryable>(
        &self,
        name: impl Into<String>,
        seed: &[T],
    ) -> Result<SqliteTable<T>, StorageError> {
        let name = name.into();
        {
            let conn = self.inner.conn.lock().unwrap();
            create_and_seed_table(&conn, &name, seed)?;
        }
        Ok(self.table_named(name))
    }

    /// Returns a handle to the default table (`table_name(T::schema())`) for entity `T`.
    pub fn table<T: Queryable>(&self) -> SqliteTable<T> {
        self.table_named(table_name(T::schema()))
    }

    /// Returns a handle to an explicitly named table for entity `T`.
    pub fn table_named<T: Queryable>(&self, name: impl Into<String>) -> SqliteTable<T> {
        SqliteTable {
            db: self.clone(),
            name: name.into(),
            exact_output_total: false,
            _entity: PhantomData,
        }
    }

    fn exec_scalar_rows(
        &self,
        artifact: &SqliteArtifact,
        tables: &[String],
        params: &[Scalar],
        width: usize,
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let sql = artifact
            .chunks
            .render_with_tables(PlaceholderStyle::QuestionNumbered, tables);
        let sql_params = validate_and_bind_params(&artifact.binds, params)?;
        let guard = self.inner.conn.lock().unwrap();
        let mut stmt = guard.prepare(&sql).map_err(engine)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(sql_params), |row| {
                read_scalars(row, width)
            })
            .map_err(engine)?;
        rows.map(|r| decode_row(r.map_err(engine)?, &artifact.outputs))
            .collect()
    }

    fn exec_scalar_u64(
        &self,
        artifact: &SqliteArtifact,
        tables: &[String],
        params: &[Scalar],
    ) -> Result<u64, StorageError> {
        let sql = artifact
            .chunks
            .render_with_tables(PlaceholderStyle::QuestionNumbered, tables);
        let sql_params = validate_and_bind_params(&artifact.binds, params)?;
        let guard = self.inner.conn.lock().unwrap();
        let mut stmt = guard.prepare(&sql).map_err(engine)?;
        let count: i64 = stmt
            .query_row(rusqlite::params_from_iter(sql_params), |row| row.get(0))
            .map_err(engine)?;
        Ok(count as u64)
    }

    /// Executes a compiled value-free template against runtime table names indexed by `RelationSlot`.
    pub fn exec_template_projected(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (art, _) = compile_cached_sqlite(tpl).map_err(StorageError::unsupported)?;
        self.exec_scalar_rows(&art, tables, params, art.outputs.len())
    }

    /// Executes a whole-query aggregate template against runtime table names.
    pub fn exec_template_aggregate(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Scalar>, StorageError> {
        let (art, _) = compile_cached_sqlite(tpl).map_err(StorageError::unsupported)?;
        let mut rows = self.exec_scalar_rows(&art, tables, params, art.outputs.len())?;
        rows.pop()
            .ok_or_else(|| StorageError::engine("aggregate query returned zero rows"))
    }
}

/// A queryable handle to one table inside a [`SqliteDatabase`].
pub struct SqliteTable<T: Queryable> {
    db: SqliteDatabase,
    name: String,
    exact_output_total: bool,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for SqliteTable<T> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            name: self.name.clone(),
            exact_output_total: self.exact_output_total,
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> SqliteTable<T> {
    pub fn table_name(&self) -> &str {
        &self.name
    }

    /// Computes the exact result count in the same statement as watched/paged rows.
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }

    /// Seals a mandatory row scope ahead of all caller-supplied stages, joins, and semi-joins.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedSqliteTable<T> {
        ScopedSqliteTable {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: Plan::new().query(f),
            exact_output_total: self.exact_output_total,
        }
    }

    pub fn scoped_plan(&self, plan: &Plan<T>) -> Result<ScopedSqliteTable<T>, StorageError> {
        if !plan.is_filter_only() {
            return Err(StorageError::unsupported(SqliteRefusal::ScopePlanShape));
        }
        compile_sqlite_where(plan)?;
        Ok(ScopedSqliteTable {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: plan.clone(),
            exact_output_total: self.exact_output_total,
        })
    }

    pub fn scoped_filter(
        &self,
        filter: &linqr::Filter<T>,
    ) -> Result<ScopedSqliteTable<T>, StorageError> {
        let plan = filter.clone().into_plan();
        compile_sqlite_where(&plan)?;
        Ok(ScopedSqliteTable {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: plan,
            exact_output_total: self.exact_output_total,
        })
    }
}

/// A row-scoped table handle inside a [`SqliteDatabase`]. `mandatory_scope` stays strictly private.
pub struct ScopedSqliteTable<T: Queryable> {
    db: SqliteDatabase,
    name: String,
    mandatory_scope: Plan<T>,
    exact_output_total: bool,
}

impl<T: Queryable> Clone for ScopedSqliteTable<T> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
            exact_output_total: self.exact_output_total,
        }
    }
}

impl<T: Queryable> ScopedSqliteTable<T> {
    pub fn table_name(&self) -> &str {
        &self.name
    }

    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }
}

/// Deferred join / relationship backend for tables inside one [`SqliteDatabase`].
#[derive(Clone)]
pub struct SqliteJoin {
    db: SqliteDatabase,
    relation: StorageRelation<String>,
}

/// A left-preserving semi-join (`.with(..)` / `.without(..)`) query source over a [`SqliteDatabase`].
pub struct SqliteRelated<T: Queryable> {
    db: SqliteDatabase,
    relation: StorageRelation<String>,
    exact_output_total: bool,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for SqliteRelated<T> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            relation: self.relation.clone(),
            exact_output_total: self.exact_output_total,
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> SqliteRelated<T> {
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }
}

fn extract_join_tree_db(
    tree: &JoinTree<SqliteJoin>,
) -> Result<(SqliteDatabase, JoinTree<StorageRelation<String>>), StorageError> {
    fn walk(
        tree: &JoinTree<SqliteJoin>,
        db_slot: &mut Option<SqliteDatabase>,
    ) -> Result<JoinTree<StorageRelation<String>>, StorageError> {
        match tree {
            JoinTree::Invalid(err) => Ok(JoinTree::Invalid(err.clone())),
            JoinTree::Source(leaf) => {
                if let Some(existing) = db_slot {
                    if existing.inner.db_id != leaf.db.inner.db_id {
                        return Err(StorageError::unsupported(SqliteRefusal::CrossDatabaseJoin));
                    }
                } else {
                    *db_slot = Some(leaf.db.clone());
                }
                Ok(JoinTree::Source(leaf.relation.clone()))
            }
            JoinTree::Filter(inner, expr) => Ok(JoinTree::Filter(
                Box::new(walk(inner, db_slot)?),
                expr.clone(),
            )),
            JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            } => {
                let left_mapped = walk(left, db_slot)?;
                if let Some(existing) = db_slot {
                    if existing.inner.db_id != right.db.inner.db_id {
                        return Err(StorageError::unsupported(SqliteRefusal::CrossDatabaseJoin));
                    }
                } else {
                    *db_slot = Some(right.db.clone());
                }
                Ok(JoinTree::Inner {
                    left: Box::new(left_mapped),
                    right: right.relation.clone(),
                    on: on.clone(),
                    left_width: *left_width,
                })
            }
        }
    }

    let mut db = None;
    let mapped = walk(tree, &mut db)?;
    match db {
        Some(db) => Ok((db, mapped)),
        None => match mapped {
            JoinTree::Invalid(err) => Err(err.into()),
            _ => Err(StorageError::unsupported(SqliteRefusal::CrossDatabaseJoin)),
        },
    }
}

impl JoinBackend for SqliteJoin {
    type Error = StorageError;
    type Source<Shape: Queryable> = SqliteJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        SqliteJoined::new(tree)
    }

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, Self::Error> {
        let (db, mapped) = extract_join_tree_db(&tree)?;
        let (tpl, params, tables) = lower_join_sum_to_physical(&mapped, &measure, V::KIND)?;
        let mut scalars = db.exec_template_aggregate(&tpl, &params, &tables)?;
        let scalar = scalars
            .pop()
            .ok_or_else(|| StorageError::engine("join sum returned zero columns"))?;
        V::try_from_scalar(scalar).map_err(StorageError::engine)
    }
}

impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for SqliteJoin {
    type Filtered = SqliteRelated<S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        let on = if left_leaf.db.inner.db_id != right.db.inner.db_id {
            Err(EvalError::UnsupportedJoin(
                "all tables in a SQLite semi-join must belong to the same SqliteDatabase",
            ))
        } else {
            on
        };
        SqliteRelated {
            db: left_leaf.db,
            relation: left_leaf.relation.with_semi_join(right.relation, on, presence),
            exact_output_total: false,
            _entity: PhantomData,
        }
    }
}

// ============================================================================
// Source trait implementations for `&SqliteTable<T>` and `&ScopedSqliteTable<T>`
// ============================================================================

fn run_table_rows<T: Queryable, Out: FromRow>(
    db: &SqliteDatabase,
    table: &str,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<Vec<Out>, StorageError> {
    let (tpl, params) = lower_to_physical(scope, plan, demand);
    let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
    let tables = [table.to_owned()];
    let rows = db.exec_scalar_rows(&art, &tables, &params, Out::WIDTH)?;
    rows.into_iter()
        .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
        .collect()
}

fn run_table_scalar<T: Queryable>(
    db: &SqliteDatabase,
    table: &str,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<u64, StorageError> {
    let (tpl, params) = lower_to_physical(scope, plan, demand);
    let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
    let tables = [table.to_owned()];
    db.exec_scalar_u64(&art, &tables, &params)
}

fn run_table_cardinality<T: Queryable>(
    db: &SqliteDatabase,
    table: &str,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    question: Cardinality,
) -> Result<bool, StorageError> {
    let bound = question.bound();
    if let Some(answer) = question.decisive(0) {
        return Ok(answer);
    }
    let (template, params) = if i64::try_from(bound).is_ok() {
        lower_bounded_count(scope, plan, bound)
    } else {
        lower_to_physical(scope, plan, TerminalDemand::Count)
    };
    let (artifact, _) = compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
    let tables = [table.to_owned()];
    let selected = db.exec_scalar_u64(&artifact, &tables, &params)?;
    Ok(question.finish(usize::try_from(selected).unwrap_or(usize::MAX)))
}

macro_rules! sqlite_table_source {
    ($handle:ident, |$this:ident| $scope:expr) => {
        impl<T: Queryable> LinqSource for &$handle<T> {
            type Entity = T;
        }

        impl<T: Queryable> JoinSource for &$handle<T> {
            type Backend = SqliteJoin;

            fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
                let $this = self;
                let rel = StorageRelation::from_table::<T>($this.name.clone(), $scope)
                    .with_plan(&plan);
                SqliteJoin {
                    db: $this.db.clone(),
                    relation: rel,
                }
            }
        }

        impl<T: Queryable> JoinStart for &$handle<T> {}

        impl<T: Queryable> Executor for &$handle<T> {
            type Error = StorageError;

            fn fetch<Out: FromRow>(
                &self,
                plan: &LogicalPlan<T>,
                fetch: Fetch,
            ) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                run_table_rows(&$this.db, &$this.name, $scope, plan, fetch.into())
            }

            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                run_table_scalar(&$this.db, &$this.name, $scope, plan, TerminalDemand::Count)
                    .map(|n| n as usize)
            }

            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                run_table_scalar(&$this.db, &$this.name, $scope, plan, TerminalDemand::Exists)
                    .map(|n| n != 0)
            }
        }

        impl<'a, T: Queryable> AsyncExecutor for &'a $handle<T> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>>,
                fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
            >;

            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let width = Out::WIDTH;
                let fut: BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> =
                    Box::pin(async move {
                        run_sqlite_async(move || {
                            let (tpl, params) =
                                lower_to_physical(scope.as_ref(), &plan, fetch.into());
                            let (art, _) =
                                compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                            db.exec_scalar_rows(&art, &[name], &params, width)
                        })
                        .await
                    });
                TryMapFuture::new(fut, |rows| {
                    rows.into_iter()
                        .map(|r| {
                            Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine)
                        })
                        .collect()
                })
            }
        }

        impl<'a, T: Queryable> CardinalitySource for &'a $handle<T> {
            type Decision = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: Cardinality,
            ) -> Self::Decision {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    run_sqlite_async(move || {
                        run_table_cardinality(&db, &name, scope.as_ref(), &plan, question)
                    })
                    .await
                })
            }
        }

        impl<'a, T: Queryable> Terminals for &'a $handle<T> {
            type Count = BoxFuture<'a, Result<usize, StorageError>>;
            type Exists = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    run_sqlite_async(move || {
                        run_table_scalar(&db, &name, scope.as_ref(), &plan, TerminalDemand::Count)
                            .map(|n| n as usize)
                    })
                    .await
                })
            }

            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    run_sqlite_async(move || {
                        run_table_scalar(&db, &name, scope.as_ref(), &plan, TerminalDemand::Exists)
                            .map(|n| n != 0)
                    })
                    .await
                })
            }
        }

        impl<'a, T: Queryable> AggregateSource for &'a $handle<T> {
            type AggregateResult<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<Vec<Scalar>, StorageError>>,
                fn(Vec<Scalar>) -> Result<Out, StorageError>,
            >;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let fut: BoxFuture<'a, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
                    run_sqlite_async(move || {
                        let (tpl, params) = lower_to_physical(
                            scope.as_ref(),
                            &plan,
                            TerminalDemand::Aggregate(ops),
                        );
                        db.exec_template_aggregate(&tpl, &params, &[name])
                    })
                    .await
                });
                TryMapFuture::new(fut, |scalars| {
                    Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
                })
            }
        }

        impl<T: Queryable, Out: FromRow, M> PagingSource<Out, M> for &$handle<T> {
            type Pager<'a>
                = SqlitePager<'a, Out>
            where
                Self: 'a,
                M: 'a;

            fn open_pager<'a>(self, plan: Plan<T, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let exact = $this.exact_output_total;
                AsyncPager::new(Box::pin(async move {
                    let (tpl, params) = lower_to_physical(
                        scope.as_ref(),
                        &plan,
                        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
                    );
                    let tables = [name];
                    let sel = Statement::from_template(&tpl, &params, Some(&tables), exact)?;
                    open_statement(
                        db.inner.uri.clone(),
                        Arc::clone(&db.inner) as Arc<dyn std::any::Any + Send + Sync>,
                        sel,
                    )
                    .await
                }))
            }
        }

        impl<T: Queryable, Out: FromRow, M> WatchSource<Out, M> for &$handle<T> {
            type Item = Out;
            type Error = StorageError;
            type Run<'a>
                = SqliteWatch<'a>
            where
                Self: 'a,
                M: 'a;

            fn run_watch<'a>(
                self,
                plan: Plan<T, Out, M>,
                watcher: Watcher<'a, Out>,
            ) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let exact = $this.exact_output_total;
                Box::pin(async move {
                    let (tpl, params) = lower_to_physical(
                        scope.as_ref(),
                        &plan,
                        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
                    );
                    let tables = [name];
                    let sel = Statement::from_template(&tpl, &params, Some(&tables), exact)?;
                    run_statement(
                        db.inner.uri.clone(),
                        Arc::clone(&db.inner) as Arc<dyn std::any::Any + Send + Sync>,
                        sel,
                        watcher,
                    )
                    .await
                })
            }
        }
    };
}

sqlite_table_source!(SqliteTable, |t| None);
sqlite_table_source!(ScopedSqliteTable, |t| Some(&t.mandatory_scope));

// ============================================================================
// Source trait implementations for `SqliteRelated<T>` (`.with`/`.without`)
// ============================================================================

impl<T: Queryable> LinqSource for SqliteRelated<T> {
    type Entity = T;
}

impl<T: Queryable> JoinSource for SqliteRelated<T> {
    type Backend = SqliteJoin;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        SqliteJoin {
            db: self.db,
            relation: self.relation.with_plan(&plan),
        }
    }
}

impl<T: Queryable> JoinStart for SqliteRelated<T> {}

impl<T: Queryable> Executor for SqliteRelated<T> {
    type Error = StorageError;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, StorageError> {
        let (tpl, params, tables) = lower_relation_to_physical(&self.relation, plan, fetch.into())?;
        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
        let rows = self.db.exec_scalar_rows(&art, &tables, &params, Out::WIDTH)?;
        rows.into_iter()
            .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
            .collect()
    }

    fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        let (tpl, params, tables) =
            lower_relation_to_physical(&self.relation, plan, TerminalDemand::Count)?;
        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
        Ok(self.db.exec_scalar_u64(&art, &tables, &params)? as usize)
    }

    fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        let (tpl, params, tables) =
            lower_relation_to_physical(&self.relation, plan, TerminalDemand::Exists)?;
        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
        Ok(self.db.exec_scalar_u64(&art, &tables, &params)? != 0)
    }
}

impl<T: Queryable> AsyncExecutor for SqliteRelated<T> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>>,
        fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
    >;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        let width = Out::WIDTH;
        let fut: BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>> =
            Box::pin(async move {
                run_sqlite_async(move || {
                    let (tpl, params, tables) =
                        lower_relation_to_physical(&self.relation, &plan, fetch.into())?;
                    let (art, _) =
                        compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                    self.db.exec_scalar_rows(&art, &tables, &params, width)
                })
                .await
            });
        TryMapFuture::new(fut, |rows| {
            rows.into_iter()
                .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
                .collect()
        })
    }
}

impl<T: Queryable> Terminals for SqliteRelated<T> {
    type Count = BoxFuture<'static, Result<usize, StorageError>>;
    type Exists = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        Box::pin(async move {
            run_sqlite_async(move || {
                let (tpl, params, tables) =
                    lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Count)?;
                let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                Ok(self.db.exec_scalar_u64(&art, &tables, &params)? as usize)
            })
            .await
        })
    }

    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        Box::pin(async move {
            run_sqlite_async(move || {
                let (tpl, params, tables) =
                    lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Exists)?;
                let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                Ok(self.db.exec_scalar_u64(&art, &tables, &params)? != 0)
            })
            .await
        })
    }
}

impl<T: Queryable> CardinalitySource for SqliteRelated<T> {
    type Decision = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
        Box::pin(async move {
            run_sqlite_async(move || {
                let bound = question.bound();
                if let Some(answer) = question.decisive(0) {
                    return Ok(answer);
                }
                let (tpl, params, tables) = if i64::try_from(bound).is_ok() {
                    lower_relation_bounded_count(&self.relation, &plan, bound)?
                } else {
                    lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Count)?
                };
                let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                let selected = self.db.exec_scalar_u64(&art, &tables, &params)?;
                Ok(question.finish(usize::try_from(selected).unwrap_or(usize::MAX)))
            })
            .await
        })
    }
}

impl<T: Queryable> AggregateSource for SqliteRelated<T> {
    type AggregateResult<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Scalar>, StorageError>>,
        fn(Vec<Scalar>) -> Result<Out, StorageError>,
    >;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let fut: BoxFuture<'static, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
            run_sqlite_async(move || {
                let (tpl, params, tables) =
                    lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Aggregate(ops))?;
                self.db.exec_template_aggregate(&tpl, &params, &tables)
            })
            .await
        });
        TryMapFuture::new(fut, |scalars| {
            Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
        })
    }
}

impl<T: Queryable, Out: FromRow, M> PagingSource<Out, M> for SqliteRelated<T> {
    type Pager<'a>
        = SqlitePager<'a, Out>
    where
        Self: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<T, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        AsyncPager::new(Box::pin(async move {
            let (tpl, params, tables) = lower_relation_to_physical(
                &self.relation,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let sel =
                Statement::from_template(&tpl, &params, Some(&tables), self.exact_output_total)?;
            open_statement(
                self.db.inner.uri.clone(),
                Arc::clone(&self.db.inner) as Arc<dyn std::any::Any + Send + Sync>,
                sel,
            )
            .await
        }))
    }
}

impl<T: Queryable, Out: FromRow, M> WatchSource<Out, M> for SqliteRelated<T> {
    type Item = Out;
    type Error = StorageError;
    type Run<'a>
        = SqliteWatch<'a>
    where
        Self: 'a,
        M: 'a;

    fn run_watch<'a>(self, plan: Plan<T, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        Box::pin(async move {
            let (tpl, params, tables) = lower_relation_to_physical(
                &self.relation,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let sel =
                Statement::from_template(&tpl, &params, Some(&tables), self.exact_output_total)?;
            run_statement(
                self.db.inner.uri.clone(),
                Arc::clone(&self.db.inner) as Arc<dyn std::any::Any + Send + Sync>,
                sel,
                watcher,
            )
            .await
        })
    }
}

// ============================================================================
// Source trait implementations for `SqliteJoined<Shape>`
// ============================================================================

/// Joined multi-relation query source over a [`SqliteDatabase`].
pub struct SqliteJoined<Shape: Queryable> {
    tree: JoinTree<SqliteJoin>,
    _shape: PhantomData<fn() -> Shape>,
}

impl<Shape: Queryable> Clone for SqliteJoined<Shape> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            _shape: PhantomData,
        }
    }
}

impl<Shape: Queryable> SqliteJoined<Shape> {
    pub fn new(tree: JoinTree<SqliteJoin>) -> Self {
        Self {
            tree,
            _shape: PhantomData,
        }
    }
}

impl<Shape: Queryable> LinqSource for SqliteJoined<Shape> {
    type Entity = Shape;
}

impl<Shape: Queryable> linqr::join::JoinedTreeSource for SqliteJoined<Shape> {
    type Backend = SqliteJoin;

    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

impl<Shape: Queryable> Executor for SqliteJoined<Shape> {
    type Error = StorageError;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, StorageError> {
        let (db, mapped) = extract_join_tree_db(&self.tree)?;
        let (tpl, params, tables) = lower_join_to_physical(&mapped, plan, fetch.into())?;
        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
        let rows = db.exec_scalar_rows(&art, &tables, &params, Out::WIDTH)?;
        rows.into_iter()
            .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
            .collect()
    }

    fn count(&self, plan: &LogicalPlan<Shape>) -> Result<usize, StorageError> {
        let (db, mapped) = extract_join_tree_db(&self.tree)?;
        let (tpl, params, tables) = lower_join_to_physical(&mapped, plan, TerminalDemand::Count)?;
        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
        Ok(db.exec_scalar_u64(&art, &tables, &params)? as usize)
    }

    fn exists(&self, plan: &LogicalPlan<Shape>) -> Result<bool, StorageError> {
        let (db, mapped) = extract_join_tree_db(&self.tree)?;
        let (tpl, params, tables) = lower_join_to_physical(&mapped, plan, TerminalDemand::Exists)?;
        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
        Ok(db.exec_scalar_u64(&art, &tables, &params)? != 0)
    }
}

impl<Shape: Queryable> AsyncExecutor for SqliteJoined<Shape> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>>,
        fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
    >;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        let width = Out::WIDTH;
        let tree = self.tree;
        let fut: BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>> =
            Box::pin(async move {
                run_sqlite_async(move || {
                    let (db, mapped) = extract_join_tree_db(&tree)?;
                    let (tpl, params, tables) =
                        lower_join_to_physical(&mapped, &plan, fetch.into())?;
                    let (art, _) =
                        compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                    db.exec_scalar_rows(&art, &tables, &params, width)
                })
                .await
            });
        TryMapFuture::new(fut, |rows| {
            rows.into_iter()
                .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
                .collect()
        })
    }
}

impl<Shape: Queryable> Terminals for SqliteJoined<Shape> {
    type Count = BoxFuture<'static, Result<usize, StorageError>>;
    type Exists = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<Shape>) -> Self::Count {
        let tree = self.tree;
        Box::pin(async move {
            run_sqlite_async(move || {
                let (db, mapped) = extract_join_tree_db(&tree)?;
                let (tpl, params, tables) =
                    lower_join_to_physical(&mapped, &plan, TerminalDemand::Count)?;
                let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                Ok(db.exec_scalar_u64(&art, &tables, &params)? as usize)
            })
            .await
        })
    }

    fn run_exists(self, plan: LogicalPlan<Shape>) -> Self::Exists {
        let tree = self.tree;
        Box::pin(async move {
            run_sqlite_async(move || {
                let (db, mapped) = extract_join_tree_db(&tree)?;
                let (tpl, params, tables) =
                    lower_join_to_physical(&mapped, &plan, TerminalDemand::Exists)?;
                let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                Ok(db.exec_scalar_u64(&art, &tables, &params)? != 0)
            })
            .await
        })
    }
}

impl<Shape: Queryable> CardinalitySource for SqliteJoined<Shape> {
    type Decision = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_cardinality(self, plan: LogicalPlan<Shape>, question: Cardinality) -> Self::Decision {
        let tree = self.tree;
        Box::pin(async move {
            run_sqlite_async(move || {
                let bound = question.bound();
                if let Some(answer) = question.decisive(0) {
                    return Ok(answer);
                }
                let (db, mapped) = extract_join_tree_db(&tree)?;
                let (tpl, params, tables) = if i64::try_from(bound).is_ok() {
                    lower_join_bounded_count(&mapped, &plan, bound)?
                } else {
                    lower_join_to_physical(&mapped, &plan, TerminalDemand::Count)?
                };
                let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                let selected = db.exec_scalar_u64(&art, &tables, &params)?;
                Ok(question.finish(usize::try_from(selected).unwrap_or(usize::MAX)))
            })
            .await
        })
    }
}

impl<Shape: Queryable> AggregateSource for SqliteJoined<Shape> {
    type AggregateResult<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Scalar>, StorageError>>,
        fn(Vec<Scalar>) -> Result<Out, StorageError>,
    >;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let tree = self.tree;
        let fut: BoxFuture<'static, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
            run_sqlite_async(move || {
                let (db, mapped) = extract_join_tree_db(&tree)?;
                let (tpl, params, tables) =
                    lower_join_to_physical(&mapped, &plan, TerminalDemand::Aggregate(ops))?;
                db.exec_template_aggregate(&tpl, &params, &tables)
            })
            .await
        });
        TryMapFuture::new(fut, |scalars| {
            Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
        })
    }
}

impl<Shape: Queryable, Out: FromRow, M> PagingSource<Out, M> for SqliteJoined<Shape> {
    type Pager<'a>
        = SqlitePager<'a, Out>
    where
        Self: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<Shape, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        let tree = self.tree;
        AsyncPager::new(Box::pin(async move {
            let (db, mapped) = extract_join_tree_db(&tree)?;
            let (tpl, params, tables) = lower_join_to_physical(
                &mapped,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let sel = Statement::from_template(&tpl, &params, Some(&tables), false)?;
            open_statement(
                db.inner.uri.clone(),
                Arc::clone(&db.inner) as Arc<dyn std::any::Any + Send + Sync>,
                sel,
            )
            .await
        }))
    }
}

impl<Shape: Queryable, Out: FromRow, M> WatchSource<Out, M> for SqliteJoined<Shape> {
    type Item = Out;
    type Error = StorageError;
    type Run<'a>
        = SqliteWatch<'a>
    where
        Self: 'a,
        M: 'a;

    fn run_watch<'a>(self, plan: Plan<Shape, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        let tree = self.tree;
        Box::pin(async move {
            let (db, mapped) = extract_join_tree_db(&tree)?;
            let (tpl, params, tables) = lower_join_to_physical(
                &mapped,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let sel = Statement::from_template(&tpl, &params, Some(&tables), false)?;
            run_statement(
                db.inner.uri.clone(),
                Arc::clone(&db.inner) as Arc<dyn std::any::Any + Send + Sync>,
                sel,
                watcher,
            )
            .await
        })
    }
}
