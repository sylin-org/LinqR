//! A physical request and its SQL table bindings. The driver owns the connection,
//! dialect, parameter encoding and I/O. A single table uses a stack array.
use linqr::{Plan, Queryable};
use linqr_storage::{
    bound_template_window, lower_bound_join, lower_relation_to_physical, lower_to_physical,
    JoinTree, LogicalPlan, PhysicalTemplate, Scalar, StorageError, StorageRelation, TerminalDemand,
};

/// Each driver knows how to identify compatible database handles.
pub trait RelationalDatabase {
    fn same_database(&self, other: &Self) -> bool;
    fn cross_database_join() -> StorageError;
}

/// Table names and values are execution inputs and stay outside the cached template.
pub struct RelationalQuery<'a, Db, Tables = Vec<String>> {
    pub db: &'a Db,
    pub template: PhysicalTemplate,
    pub params: Vec<Scalar>,
    pub tables: Tables,
    pub exact_output_total: bool,
}

impl<'a, Db> RelationalQuery<'a, Db, [String; 1]> {
    pub fn table<T: Queryable>(
        db: &'a Db,
        name: &str,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
        exact_output_total: bool,
    ) -> Result<Self, StorageError> {
        let (template, params) = lower_to_physical(scope, plan, demand)?;
        Ok(Self {
            db,
            template,
            params,
            tables: [name.to_owned()],
            exact_output_total,
        })
    }
}

impl<'a, Db: RelationalDatabase> RelationalQuery<'a, Db> {
    pub fn related<T: Queryable>(
        db: &'a Db,
        relation: &StorageRelation<String>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
        exact_output_total: bool,
    ) -> Result<Self, StorageError> {
        let (template, params, tables) = lower_relation_to_physical(relation, plan, demand)?;
        Ok(Self {
            db,
            template,
            params,
            tables,
            exact_output_total,
        })
    }

    pub fn joined<T: Queryable, Leaf>(
        tree: &'a JoinTree<Leaf>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
        binding: impl Fn(&'a Leaf) -> (&'a Db, &'a StorageRelation<String>),
    ) -> Result<Self, StorageError> {
        let (first, template, params, tables) = lower_bound_join(
            tree,
            plan,
            demand,
            |leaf| binding(leaf).1,
            |left, right| binding(left).0.same_database(binding(right).0),
            Db::cross_database_join,
        )?;
        Ok(Self {
            db: binding(first).0,
            template,
            params,
            tables,
            exact_output_total: false,
        })
    }
}

impl<Db, Tables> RelationalQuery<'_, Db, Tables> {
    /// Larger bounds cannot be bound as a signed SQL limit. An unrestricted count
    /// still answers the same question and preserves the query's own window.
    pub fn bound_count(&mut self, bound: usize) -> Result<(), StorageError> {
        if i64::try_from(bound).is_ok() {
            bound_template_window(&mut self.template, &mut self.params, bound)?;
        }
        Ok(())
    }
}
