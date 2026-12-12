//! Ask a source how it would execute a query. Only the source knows the answer.
//! Inspection borrows the query and leaves it available for execution.
use crate::ir::LogicalPlan;
use crate::join::{BindInput, InputPlan, QueryInput};
use crate::{LinqSource, Query, Queryable};

/// A source chooses its own evidence, error type and sync or async delivery.
pub trait ExplainSource: LinqSource {
    type Explanation;

    fn explain_plan(
        self,
        plan: LogicalPlan<Self::Entity>,
        description: String,
    ) -> Self::Explanation;
}

impl<S, O, M, I> Query<S, O, (), M, I>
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
        inputs
            .attach(handles)
            .explain_plan(self.plan.logical.clone(), description)
    }
}
