//! A projection of the provider's chosen plan, without its query text or operands.
use crate::plan::{BoxFuture, StorageError};

pub type ExplainFuture<'a> = BoxFuture<'a, Result<ExecutionPlan, StorageError>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionPlan {
    pub engine: &'static str,
    /// User stages, with parameter values redacted.
    pub logical: String,
    /// Reuse of the LinqR artifact. This says nothing about the server's own cache.
    pub cache_hit: bool,
    /// Native operations in traversal order. A provider may omit details.
    pub steps: Vec<PlanStep>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanStep {
    /// The provider's operation name. Exclude predicates and query text.
    pub operation: String,
    pub kind: StepKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StepKind {
    Scan,
    Index,
    Sort,
    Other,
}

impl PlanStep {
    pub fn new(operation: impl Into<String>, kind: StepKind) -> Self {
        Self {
            operation: operation.into(),
            kind,
        }
    }
}

impl ExecutionPlan {
    pub fn uses_index(&self) -> bool {
        self.steps.iter().any(|s| s.kind == StepKind::Index)
    }

    pub fn scans_table(&self) -> bool {
        self.steps.iter().any(|s| s.kind == StepKind::Scan)
    }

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
