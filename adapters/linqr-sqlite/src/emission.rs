use super::{
    compile_relational_where, validate_and_bind_params, BindRecipe, PlaceholderStyle,
    RelationalDialect, SqliteArtifact, SqliteCompiler, SqliteRefusal,
};
use linqr::ir::expression_is_fallible;
use linqr::{Plan, Queryable};
use linqr_storage::{
    lower_to_physical, ArtifactCache, ArtifactCacheStats, PhysicalTemplate, PlanCompiler, ProjectionShape,
    StorageError, TerminalDemand, ValueType,
};
use rusqlite::types::Value;

struct HeadlessSqliteCompiler;
impl PlanCompiler for HeadlessSqliteCompiler {
    type Artifact = SqliteArtifact;
    type Refusal = SqliteRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, SqliteRefusal> {
        SqliteCompiler::compile_for_dialect(tpl, RelationalDialect::SqliteHeadless, false)
    }
}

static HEADLESS_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();

/// Cache activity for SQLite statements emitted for caller-owned connections.
pub fn sqlite_emission_cache_stats() -> ArtifactCacheStats {
    HEADLESS_CACHE.stats()
}

/// SQL compiled from a plan and its bindings for execution on an existing SQLite connection.
pub struct SqliteStatement {
    sql: String,
    binds: Vec<BindRecipe>,
    values: Vec<Value>,
    outputs: Vec<ValueType>,
}

impl SqliteStatement {
    /// SQL text with numbered SQLite placeholders (`?1`, `?2`, ...).
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Value-free recipe for each numbered placeholder in parameter index order.
    pub fn binds(&self) -> &[BindRecipe] {
        &self.binds
    }

    /// Driver values in parameter index order, after validation and recipe transforms.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Types of the selected columns. Empty for a WHERE predicate fragment.
    pub fn outputs(&self) -> &[ValueType] {
        &self.outputs
    }

    pub(crate) fn into_sql_and_values(self) -> (String, Vec<Value>) {
        (self.sql, self.values)
    }
}

impl std::fmt::Debug for SqliteStatement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStatement")
            .field("sql", &self.sql)
            .field("binds", &self.binds)
            .field("outputs", &self.outputs)
            .finish_non_exhaustive()
    }
}

/// Compile a SELECT statement using the SQLite adapter's headless lowering and value checks.
pub fn compile_sqlite<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
) -> Result<SqliteStatement, StorageError> {
    let demand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
    let (template, params) = lower_to_physical(None, plan, demand)?;
    let (artifact, _) = HEADLESS_CACHE
        .get_or_compile::<HeadlessSqliteCompiler>(&template)
        .map_err(StorageError::unsupported)?;
    Ok(SqliteStatement {
        sql: artifact.sql.clone(),
        values: validate_and_bind_params(&artifact.binds, &params)?,
        binds: artifact.binds.clone(),
        outputs: artifact.outputs.clone(),
    })
}

/// Compile a filter-only plan into a predicate for a caller's WHERE clause.
/// The fragment uses unqualified column names from the entity's relational mapping.
pub fn compile_sqlite_where<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
) -> Result<SqliteStatement, StorageError> {
    compile_predicate(plan, RelationalDialect::SqliteHeadless)
}

pub(crate) fn compile_scope<T: Queryable>(plan: &Plan<T>) -> Result<SqliteStatement, StorageError> {
    compile_predicate(plan, RelationalDialect::SqliteChecked)
}

fn compile_predicate<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
    dialect: RelationalDialect,
) -> Result<SqliteStatement, StorageError> {
    plan.validate()?;
    if !plan.is_filter_only() {
        let reason = if dialect == RelationalDialect::SqliteChecked {
            SqliteRefusal::ScopePlanShape
        } else {
            SqliteRefusal::WherePlanShape
        };
        return Err(StorageError::unsupported(reason));
    }
    let (template, params) = lower_to_physical(None, plan, TerminalDemand::Count)?;
    if let Some(expr) = template.blocks[0].filter {
        if expression_is_fallible(&template.nodes, expr) {
            return Err(StorageError::unsupported(SqliteRefusal::CheckedPredicate));
        }
    }
    let (chunks, binds) = compile_relational_where(&template, dialect)
        .map_err(|reason| StorageError::unsupported(SqliteRefusal::from(reason)))?;
    let sql = chunks.render(PlaceholderStyle::QuestionNumbered);
    Ok(SqliteStatement {
        sql,
        values: validate_and_bind_params(&binds, &params)?,
        binds,
        outputs: Vec::new(),
    })
}
