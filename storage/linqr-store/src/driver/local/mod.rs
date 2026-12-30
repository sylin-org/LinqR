//! Opt-in completion for a single native relation.
use super::*;
use crate::{ExecutionPlan, ExplainFuture, FieldId, PlanStep, StepKind};
mod cursor;
mod split;
pub use cursor::LocalCursor;

/// Native compilers that can decide support without opening a connection.
/// Only a structural `Unsupported` permits a split. Bindings must be checked
/// independently, including those used solely by a residual.
pub trait SplitDriver: DriverBase {
    /// Compile the requested shape without executing it. Refusal descriptions
    /// must be structural and safe to include in an explanation.
    fn check_native(&self, template: &PhysicalTemplate) -> Result<(), StorageError>;
    /// Enforce this driver's value domain before considering a local operation.
    fn check_values(&self, params: &[Scalar]) -> Result<(), StorageError>;
}

/// The prefix returned a candidate beyond the caller's allowance.
/// Inspect with [`StorageError::reason`].
#[derive(Debug, PartialEq, Eq)]
pub struct CandidateLimit {
    /// Maximum admitted candidates for this run.
    pub max_candidates: usize,
}
impl fmt::Display for CandidateLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "local execution exceeds {} candidates",
            self.max_candidates
        )
    }
}
impl std::error::Error for CandidateLimit {}

type Decode = dyn Fn(FieldId, Scalar) -> Result<Scalar, StorageError> + Send + Sync;
/// Driver bound by [`Dataset::locally`]. The allowance and decoder live on
/// this handle, outside both templates and their cache keys.
#[derive(Clone)]
pub struct Local<D> {
    inner: D,
    limit: usize,
    opaque: Arc<[FieldId]>,
    decode: Option<Arc<Decode>>,
    input: linqr::monitor::InputCounter,
}

impl<D> Local<D> {
    pub(super) fn new(inner: D, limit: usize) -> Self {
        Self {
            inner,
            limit,
            opaque: Arc::default(),
            decode: None,
            input: Default::default(),
        }
    }
}

impl<D, T, A> Dataset<'_, Local<D>, T, A> {
    /// Keep operations on these leaves local. The driver still returns their
    /// physical values as scalars. Use [`Self::decode_with`] when necessary.
    pub fn opaque(mut self, fields: &[FieldId]) -> Self {
        self.input.driver.opaque = fields.into();
        self
    }

    /// Restore each demanded opaque cell once, before any local expressions.
    /// Return the scalar representation of the original logical column.
    pub fn decode_with(
        mut self,
        decode: impl Fn(FieldId, Scalar) -> Result<Scalar, StorageError> + Send + Sync + 'static,
    ) -> Self {
        self.input.driver.decode = Some(Arc::new(decode));
        self
    }
}

#[doc(hidden)]
pub trait AppendSteps {
    fn append_steps(self, steps: Vec<PlanStep>) -> Self;
}
impl AppendSteps for Result<ExecutionPlan, StorageError> {
    fn append_steps(self, steps: Vec<PlanStep>) -> Self {
        self.map(|mut plan| {
            plan.steps.extend(steps);
            plan
        })
    }
}
impl AppendSteps for ExplainFuture<'_> {
    fn append_steps(self, steps: Vec<PlanStep>) -> Self {
        Box::pin(async move { self.await.append_steps(steps) })
    }
}

impl<D: SplitDriver> DriverBase for Local<D>
where
    D::Explanation: AppendSteps,
{
    type Family = D::Family;
    type Explanation = D::Explanation;
    const ASSUME_UNIQUE_KEYS: bool = D::ASSUME_UNIQUE_KEYS;
    const COUNTS_INPUT: bool = true;
    fn track_input(&mut self, input: linqr::monitor::InputCounter) {
        self.input = input;
    }
    fn require_unique_key(
        &mut self,
        slot: usize,
        schema: &'static Schema,
    ) -> Result<(), StorageError> {
        self.inner.require_unique_key(slot, schema)
    }
    fn default_relation_name(&self, schema: &'static Schema) -> String {
        self.inner.default_relation_name(schema)
    }
    fn same_database(&self, other: &Self) -> bool {
        self.inner.same_database(&other.inner)
    }
    fn explain_error(error: StorageError) -> Self::Explanation {
        D::explain_error(error)
    }
    fn explain_request(
        &self,
        mut req: PhysicalRequest<'_>,
        description: String,
    ) -> Self::Explanation {
        match self.plan(&mut req) {
            Ok(None) => self.inner.explain_request(req, description),
            Err(err) => D::explain_error(err),
            Ok(Some(split)) => {
                let steps = split.steps(&req.template, self.limit);
                self.inner
                    .explain_request(req, description)
                    .append_steps(steps)
            }
        }
    }
}
