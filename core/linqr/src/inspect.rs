//! Ask a source how it would execute a query. Only the source knows the answer.
//! Inspection borrows the query and leaves it available for execution.
use crate::ir::LogicalPlan;
use crate::join::{BindInput, InputPlan, QueryInput};
use crate::question::Terminal;
use crate::{LinqSource, Query, Queryable};

/// A source chooses its own evidence, error type and sync or async delivery.
pub trait ExplainSource: LinqSource {
    /// Source-defined explanation result (value or future).
    type Explanation;

    /// Explain the actual terminal, using the same scope, bindings and compiler as execution.
    fn explain<K>(self, question: &crate::Question<Self::Entity, K>) -> Self::Explanation
    where
        K: Terminal,
    {
        if let Some(error) = question.preparation_error() {
            return Self::explain_error(error);
        }
        self.explain_plan(
            question.plan().clone(),
            question.terminal().fetch(),
            question.describe(),
        )
    }

    /// Produces an explanation carrying a question preparation error.
    fn explain_error(error: crate::question::PreparationError) -> Self::Explanation;

    /// Explains how this source would execute `plan` for the given `fetch` mode.
    fn explain_plan(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: crate::query::Fetch,
        description: String,
    ) -> Self::Explanation;
}

impl<S, O, M, I> Query<S, O, M, I>
where
    S: ExplainSource,
    I: QueryInput<S> + Clone,
{
    /// Inspect the row-producing plan, including all bound input branches.
    pub fn explain(&self) -> S::Explanation {
        let (inputs, handles) = self.source.clone().split();
        let description = self
            .plan
            .describe_from(inputs.describe_input(S::Entity::schema().entity));
        inputs.attach(handles).explain_plan(
            self.plan.logical.clone(),
            crate::query::Fetch::All,
            description,
        )
    }
}
