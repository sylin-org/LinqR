//! SQL compilation, table mapping, static index advising, and parameter binding for LinqR
//! relational database adapters.
//!
//! [`RelationalQuery`] prepares tables, relationships, and joins.
//! [`compile_relational`] produces SQL chunks and a binding recipe for a dialect.
//! Use [`compile_relational_where`] for a predicate inside a caller-owned query.
//! [`IndexAdvisor`] and [`advise_indexes`] synthesize DDL index recommendations from LinqR plans.
//!
//! [`table_name`] and [`column_name`] supply default names. Place `#[relational(..)]` or
//! `#[sql(..)]` above `#[derive(Queryable)]` to override them.

use crate::plan::{
    bound_template_window, lower_bound_join, lower_relation_to_physical, lower_to_physical,
    PhysicalTemplate, StorageError, StorageRelation, TerminalDemand,
};
use linqr::entity::{ColumnDef, Schema};
use linqr::ir::{LogicalPlan, Scalar};
use linqr::join::JoinTree;
use linqr::Queryable;

pub mod advisor;
pub use advisor::*;

pub mod chunks;
pub use chunks::*;

pub use linqr_store_macros::{relational, sql};

/// The owner of the notes this module reads from a schema.
pub const OWNER: &str = "relational";

/// The table an entity is stored in: the `table` given to `#[relational(..)]` / `#[sql(..)]`,
/// or the type name in snake case with a plain English plural (`user_accounts` for `UserAccount`).
pub fn table_name(schema: &Schema) -> String {
    if let Some(table) = schema.note(OWNER, "table") {
        return table.to_owned();
    }
    let mut out = String::new();
    for (i, ch) in schema.entity.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    let vowel_before_y =
        out.len() >= 2 && matches!(out.as_bytes()[out.len() - 2], b'a' | b'e' | b'i' | b'o' | b'u');
    if out.ends_with('y') && !vowel_before_y {
        out.pop();
        out.push_str("ies");
    } else if out.ends_with('s')
        || out.ends_with('x')
        || out.ends_with("ch")
        || out.ends_with("sh")
    {
        out.push_str("es");
    } else {
        out.push('s');
    }
    out
}

/// The column a field is stored in: the `column` given to `#[relational(..)]` / `#[sql(..)]`,
/// or the field's path joined with `_` (`meta_priority` for `meta.priority`).
pub fn column_name(column: &ColumnDef) -> String {
    match column.note(OWNER, "column") {
        Some(name) => name.to_owned(),
        None => column.path.join("_"),
    }
}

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
        mandatory_scope: Option<&LogicalPlan<T>>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
        exact_output_total: bool,
    ) -> Result<Self, StorageError> {
        let (template, params) = lower_to_physical(mandatory_scope, plan, demand)?;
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
