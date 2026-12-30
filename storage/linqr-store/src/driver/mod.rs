//! Universal database driver shell (`Db`, `Dataset`, `Table`, `Collection`) over
//! [`SyncDriver`] and [`AsyncDriver`].
//!
//! Concrete database adapters implement [`DriverBase`] plus [`SyncDriver`] or
//! [`AsyncDriver`] and automatically inherit the full LinqR query surface, sealed
//! mandatory row scopes, multi-relation joins, semi-joins, pull-first [`Rows`](linqr::Rows) cursors,
//! [`ExplainSource`], and [`Monitor`](linqr::Monitor) instrumentation.

use crate::plan::{
    PhysicalTemplate, StorageError, StorageRelation, TerminalDemand, decode_row, decode_rows,
    lower_dataset, lower_join,
};
use linqr::inspect::ExplainSource;
use linqr::ir::{EvalError, LogicalPlan, Plan, Rule, Scalar, Schema};
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedTreeSource,
    RelationshipBackend,
};
use linqr::question::{Measures, Question};
use linqr::scoped::{NarrowScope, ReusableScope, ScopeExt};
use linqr::{
    AsyncAdapter, AsyncCursor, AsyncExecutor, BoxFuture, Executor, Fetch, FromRow, LinqSource,
    Queryable, ReadyCursor, RowSource, RunFacts, SyncAdapter, SyncCursor, SyncRowSource,
};
use std::fmt;
use std::future::{Future, Ready, ready};
use std::marker::PhantomData;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

mod dataset;
mod exec;
mod local;
pub use local::*;
#[cfg(test)]
mod tests;
mod traits;

pub use dataset::*;
pub use traits::*;
