//! Boundary column-usage governance, value veiling, and sealed capabilities (`Guard`, `Permit`).
//!
//! [`Guard`] evaluates application column policies (`Filter`, `Sort`, `Project`, `Cursor`, `Explain`) and
//! scalar transformations (`GuardContributor::veil`) against a finished [`LogicalPlan`].
//! [`Permit`] pairs a flat column policy set with a sealed mandatory row [`Filter`] at a source
//! or wire boundary, keeping the core query algebra and physical storage tier completely
//! governance-agnostic.

#[cfg(test)]
use crate::entity::FromRow;
use crate::entity::{ColumnDef, Schema};
use crate::exec::{Binding, PrecheckedFuture, QuestionAsync, QuestionSync};
use crate::ir::{FieldId, Filter, LogicalPlan, Plan, Scalar};
#[cfg(test)]
use crate::ir::LogicalStage;
use crate::monitor::{ActiveRun, Observe, RunFacts, RunReport};
#[cfg(test)]
use crate::query::{AsyncExecutor, Fetch};
use crate::query::LinqSource;
use crate::question::{Question, Terminal};
#[cfg(test)]
use crate::question::Measures;
use crate::rows::{AsyncCursor, RowSource, SyncRowSource};
use crate::scoped::{NarrowScope, OneShotSource, ReusableScope, ScopeExt};
use crate::Queryable;
use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

pub use crate::ScalarPresenter;
pub use linqr_macros::guard;

pub use crate::ir::ColumnUsage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDecision {
    Abstain,
    Permit,
    Deny(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub field: String,
    pub usage: ColumnUsage,
    pub reason: String,
}

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "access to {} as {:?} was denied", self.field, self.usage)
    }
}
impl std::error::Error for Denied {}

/// Error returned when running a query through a [`Restricted`] or [`Permitted`] boundary.
#[derive(Debug, PartialEq, Eq)]
pub enum GuardedError<E> {
    Denied(Denied),
    Source(E),
}

impl<E> From<Denied> for GuardedError<E> {
    fn from(denied: Denied) -> Self {
        Self::Denied(denied)
    }
}

impl<E: std::fmt::Display> std::fmt::Display for GuardedError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(denied) => denied.fmt(f),
            Self::Source(err) => err.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for GuardedError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Denied(denied) => Some(denied),
            Self::Source(err) => Some(err),
        }
    }
}

pub type Veil<Ctx> = fn(&Scalar, &Ctx) -> String;

pub trait GuardContributor<Ctx> {
    fn check_column(
        &self,
        _column: &ColumnDef,
        _usage: ColumnUsage,
        _context: &Ctx,
    ) -> AccessDecision {
        AccessDecision::Abstain
    }
    /// Choose presentation at binding time, independently of a particular cell.
    fn veil(&self, _column: &ColumnDef, _context: &Ctx) -> Option<Veil<Ctx>> {
        None
    }
    fn on_access(&self, _column: &ColumnDef, _usage: ColumnUsage, _context: &Ctx) {}
}

// ============================================================================
// Pure logical-plan column demand extraction
// ============================================================================

fn collect_plan_touches<T: Queryable>(plan: &LogicalPlan<T>) -> BTreeSet<(u16, ColumnUsage)> {
    let mut touches = BTreeSet::new();
    plan.visit_columns(true, |field, usage| { touches.insert((field.0, usage)); });
    touches
}

// ============================================================================
// Flat boundary `Guard<Ctx>`
// ============================================================================

pub struct Guard<Ctx> {
    strict: bool,
    contributors: Arc<Vec<Arc<dyn GuardContributor<Ctx> + Send + Sync>>>,
}

impl<Ctx> Clone for Guard<Ctx> {
    fn clone(&self) -> Self {
        Self {
            strict: self.strict,
            contributors: Arc::clone(&self.contributors),
        }
    }
}

impl<Ctx> Default for Guard<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Ctx> Guard<Ctx> {
    /// Require explicit grants for every column, including unclassified ones.
    pub fn new() -> Self {
        Self {
            strict: true,
            contributors: Arc::new(Vec::new()),
        }
    }

    /// Allow unclassified columns when no contributor denies the requested use.
    pub fn allow_unclassified() -> Self {
        Self { strict: false, ..Self::new() }
    }

    fn veil(&self, column: &ColumnDef, context: &Ctx) -> Option<Veil<Ctx>> {
        self.contributors.iter().find_map(|c| c.veil(column, context))
    }

    /// Attaches a contributor to this guard.
    pub fn with(mut self, contributor: impl GuardContributor<Ctx> + Send + Sync + 'static) -> Self {
        Arc::make_mut(&mut self.contributors).push(Arc::new(contributor));
        self
    }

    fn allowed_column(&self, column: &ColumnDef, usage: ColumnUsage, context: &Ctx) -> Result<(), Denied> {
        let deny = |reason| Denied {
            field: column.path.join("."),
            usage,
            reason,
        };
        let mut permit = false;
        for contributor in self.contributors.iter() {
            match contributor.check_column(column, usage, context) {
                AccessDecision::Abstain => {}
                AccessDecision::Permit => permit = true,
                AccessDecision::Deny(reason) => return Err(deny(reason)),
            }
        }
        if self.veil(column, context).is_some() {
            if usage == ColumnUsage::Cursor {
                return Err(deny("a cursor requires an unmasked key".into()));
            }
            if !permit && matches!(usage, ColumnUsage::Filter | ColumnUsage::Sort) {
                return Err(deny("querying a masked field requires an explicit permit".into()));
            }
        }
        if permit || (!self.strict && column.note("guard", "class").is_none()) {
            Ok(())
        } else {
            Err(deny("column requires a permit".into()))
        }
    }

    fn publish_column(&self, column: &ColumnDef, usage: ColumnUsage, context: &Ctx) {
        for contributor in self.contributors.iter() {
            contributor.on_access(column, usage, context);
        }
    }

    /// Inspects all explicit filter, sort, and projection references before row execution.
    /// A whole-row result implicitly projects every leaf.
    pub fn check<E: Queryable>(&self, plan: &LogicalPlan<E>, context: &Ctx) -> Result<(), Denied> {
        self.check_touches(E::schema(), &collect_plan_touches(plan), context, true)
    }

    fn check_touches(
        &self,
        schema: &'static Schema,
        touches: &BTreeSet<(u16, ColumnUsage)>,
        context: &Ctx,
        notify: bool,
    ) -> Result<(), Denied> {
        for &(fid, usage) in touches {
            self.allowed_column(schema.col(FieldId(fid)), usage, context)?;
        }
        if notify {
            for &(fid, usage) in touches {
                self.publish_column(schema.col(FieldId(fid)), usage, context);
            }
        }
        Ok(())
    }

    pub fn presenter<'a>(&'a self, context: &'a Ctx) -> impl ScalarPresenter + 'a {
        Presentation(self, context)
    }

    /// Applies the diagnostic display view granted to the context (requesting [`ColumnUsage::Explain`]).
    pub fn present(&self, column: &ColumnDef, value: &Scalar, context: &Ctx) -> String {
        self.replacement(column, value, context, true)
            .unwrap_or_else(|| value.display_human())
    }

    fn replacement(
        &self,
        column: &ColumnDef,
        value: &Scalar,
        context: &Ctx,
        diagnostic: bool,
    ) -> Option<String> {
        if diagnostic {
            if self.allowed_column(column, ColumnUsage::Explain, context).is_err() {
                return Some("[REDACTED]".into());
            }
            self.publish_column(column, ColumnUsage::Explain, context);
        }
        self.veil(column, context).map(|render| render(value, context))
    }
}

struct Presentation<'a, Ctx>(&'a Guard<Ctx>, &'a Ctx);

impl<Ctx> ScalarPresenter for Presentation<'_, Ctx> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        column.map_or_else(
            || Some("[REDACTED]".into()),
            |column| self.0.replacement(column, value, self.1, true),
        )
    }
}

/// Redacts values of classified columns, even for contexts allowed to inspect them.
pub struct Redact;
impl<Ctx> GuardContributor<Ctx> for Redact {
    fn veil(&self, column: &ColumnDef, _: &Ctx) -> Option<Veil<Ctx>> {
        column.note("guard", "class")?;
        Some(|_, _| "[REDACTED]".into())
    }
}

/// Applies the last4, email, or zero mask declared in the column's guard note.
pub struct Mask;
impl<Ctx> GuardContributor<Ctx> for Mask {
    fn veil(&self, column: &ColumnDef, _: &Ctx) -> Option<Veil<Ctx>> {
        Some(match column.note("guard", "veil")? {
            "zero" => |value, _| match value {
                Scalar::Decimal(_) => crate::Decimal::ZERO.to_string(),
                Scalar::I64(_) | Scalar::U64(_) => "0".into(),
                Scalar::F64(_) => "0.0".into(),
                _ => "[REDACTED]".into(),
            },
            "last4" => |value, _| match value {
                Scalar::Str(s) if s.chars().count() > 4 => {
                    let start = s.char_indices().rev().nth(3).map_or(0, |(i, _)| i);
                    format!("***-{}", &s[start..])
                }
                _ => "[REDACTED]".into(),
            },
            "email" => |value, _| match value {
                Scalar::Str(s) => s.split_once('@')
                    .filter(|(local, domain)| !local.is_empty() && !domain.is_empty())
                    .map_or_else(|| "[REDACTED]".into(), |(_, domain)| format!("***@{domain}")),
                _ => "[REDACTED]".into(),
            },
            _ => |_, _| "[REDACTED]".into(),
        })
    }
}


mod permit;
mod restricted;
mod exec;
#[cfg(test)]
mod tests;

pub use permit::{Columns, Permit};
pub use restricted::{
    AsRestricted, GuardSourceExt, GuardedFamily, IntoRestricted, OwnedRestricted,
    PermitSourceExt, Permitted, Restricted,
};
pub use exec::{GuardedCursor, GuardedNextFuture, GuardedOpenFuture};
