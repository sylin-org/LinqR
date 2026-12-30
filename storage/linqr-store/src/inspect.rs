//! A projection of the provider's chosen plan, without its query text or operands.
use crate::plan::{BoxFuture, StorageError};

/// Boxed future resolving to a provider's [`ExecutionPlan`].
pub type ExplainFuture<'a> = BoxFuture<'a, Result<ExecutionPlan, StorageError>>;

/// Summary of the execution plan chosen by a storage provider, with query text
/// and parameter values omitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionPlan {
    /// Static identifier of the underlying engine (for example, `"sqlite"` or `"postgres"`).
    pub engine: &'static str,
    /// User stages, with parameter values redacted.
    pub logical: String,
    /// Reuse of the LinqR artifact. This says nothing about the server's own cache.
    pub cache_hit: bool,
    /// Native operations in traversal order. A provider may omit details.
    pub steps: Vec<PlanStep>,
}

/// One step in a provider's [`ExecutionPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanStep {
    /// The provider's operation name. Exclude predicates and query text.
    pub operation: String,
    /// Coarse category of the operation.
    pub kind: StepKind,
}

/// Coarse classification of a [`PlanStep`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StepKind {
    /// Full table, collection, or file scan.
    Scan,
    /// Index lookup or index scan.
    Index,
    /// Explicit sorting operator.
    Sort,
    /// Native operations supplying a bounded local execution.
    StorePrefix,
    /// Work performed on candidates admitted under an explicit limit.
    LocalResidual,
    /// Any other provider-specific operation.
    Other,
}

impl PlanStep {
    /// Creates a [`PlanStep`] with the given provider operation label and [`StepKind`].
    pub fn new(operation: impl Into<String>, kind: StepKind) -> Self {
        Self {
            operation: operation.into(),
            kind,
        }
    }
}

impl ExecutionPlan {
    /// Returns `true` if any step in this plan uses an index.
    pub fn uses_index(&self) -> bool {
        self.steps.iter().any(|s| s.kind == StepKind::Index)
    }

    /// Returns `true` if any step in this plan performs a full scan.
    pub fn scans_table(&self) -> bool {
        self.steps.iter().any(|s| s.kind == StepKind::Scan)
    }

    /// Returns `true` if any step in this plan performs an explicit sort.
    pub fn sorts(&self) -> bool {
        self.steps.iter().any(|s| s.kind == StepKind::Sort)
    }
}

impl std::fmt::Display for ExecutionPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}", self.logical)?;
        write!(
            f,
            "{} (artifact {})",
            self.engine,
            if self.cache_hit { "hit" } else { "miss" }
        )?;
        for step in &self.steps {
            write!(f, "\n  {}", step.operation)?;
        }
        Ok(())
    }
}
