use crate::{
    BindRecipe, PlaceholderStyle, RelationalDialect, SqliteArtifact, SqliteCompiler, SqliteRefusal,
    compile_relational_where, validate_and_bind_params,
};
use linqr::{Plan, Queryable};
use linqr_store::{
    ArtifactCache, ArtifactCacheStats, Fetch, PhysicalTemplate, PlanCompiler, StorageError,
    ValueType, lower_to_physical,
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
    let (template, params) = lower_to_physical(None, plan, Fetch::All)?;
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

impl SqliteStatement {
    /// Emit a rule for a caller-owned WHERE clause using unqualified mapped columns.
    ///
    /// ```compile_fail
    /// use linqr::prelude::*;
    /// #[derive(Queryable)]
    /// struct Ticket { id: i64 }
    /// let first = Ticket::rule(|t| t.id > 0).take(1);
    /// linqr_sqlite::SqliteStatement::predicate(&first).unwrap();
    /// ```
    pub fn predicate<T: Queryable>(rule: &linqr::Rule<T>) -> Result<Self, StorageError> {
        let (chunks, binds, params) =
            compile_relational_where(rule, RelationalDialect::SqliteHeadless, |e| {
                StorageError::unsupported(SqliteRefusal::from(e))
            })?;
        Ok(Self {
            sql: chunks.render(PlaceholderStyle::QuestionNumbered),
            values: validate_and_bind_params(&binds, &params)?,
            binds,
            outputs: Vec::new(),
        })
    }
}
