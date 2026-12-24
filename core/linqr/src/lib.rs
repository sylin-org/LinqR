//! LinqR makes Rust domains queryable across sources, interfaces and time.
//!
//! Embed a query and rules engine in your application. Start with a filter
//! on a collection. Add adapters to run it on a database, follow changes
//! or let people and tools write their own queries.
//!
//! Working with a coding assistant? [Teach your agent LinqR](https://github.com/sylin-org/LinqR/blob/main/docs/AGENT-SKILL.md)
//! with seven tested playbooks for queries, providers, streams and rules.
//!
//! ```sh
//! npx skills add sylin-org/LinqR --skill linqr
//! ```
//!
//! # Which tickets need an owner?
//!
//! Import the [prelude] and derive `Queryable` on your row type.
//!
//! ```
//! use linqr::prelude::*;
//!
//! #[derive(Queryable)]
//! struct Ticket { id: i64, open: bool, assignee: Option<String> }
//!
//! let tickets = vec![
//!     Ticket { id: 41, open: true, assignee: None },
//!     Ticket { id: 42, open: true, assignee: Some("Jo".into()) },
//!     Ticket { id: 43, open: true, assignee: None },
//!     Ticket { id: 44, open: false, assignee: None },
//! ];
//!
//! let open = tickets.query(|t| t.open).all()?;
//! assert_eq!(open.len(), 3);
//!
//! let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
//! let count = waiting.on(&tickets).count()?;
//! let ids = waiting.on(&tickets).select(|t| t.id).all()?;
//! assert_eq!(count, 2);
//! assert_eq!(ids, [41, 43]);
//! # Ok::<(), linqr::EvalError>(())
//! ```
//!
//! # What can I reuse?
//!
//! - A [`Rule`] saves the condition shared by the count and the list.
//! - A [`Plan`] can also save an ordering, a window or a projection.
//! - A [`Question`] adds the result you want, such as a count or a sum.
//!   Call `source.ask(&question)` to run it on a [`LinqSource`].
//!
//! # When do I get an answer?
//!
//! A query reads no rows until you ask for an answer. Use `.count()?` on a
//! collection or `.count().await?` on an async store. Use `.all()` to fetch
//! every match, `.first()` for an optional first row and [`Rows`] to pull
//! incrementally. Call `.measure()` or `.observe(monitor)` before the terminal.
//!
//! [Take the ticket tour](https://github.com/sylin-org/LinqR/wiki) to move the
//! queue to a database, follow events and build a query language.

// Derive output names `::linqr::..`; this alias lets it compile inside this crate and its tests.
extern crate self as linqr;

// The crate README and bundled agent skill compile and run with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

#[cfg(doctest)]
#[doc = include_str!("../SKILL.md")]
struct Skill;

#[doc(hidden)]
pub mod capture;
pub mod collections;
mod describe;
pub mod entity;
pub mod exec;
#[doc(hidden)]
pub mod explicit;
#[doc(hidden)]
pub mod expression;
mod ext_types;
mod flat;
#[cfg(feature = "guard")]
pub mod guard;
pub mod group;
pub mod inspect;
pub mod ir;
pub mod join;
pub mod monitor;
mod pattern;
#[cfg(feature = "policy")]
pub mod policy;
pub mod query;
pub mod question;
#[cfg(feature = "router")]
pub mod router;
pub mod rows;
pub mod scoped;
pub mod seam;
pub mod seek;
pub mod streaming;
pub mod value;
#[cfg(feature = "verify")]
pub mod verify;

/// Import the row derives, query operators, execution handles, and monitors with `use linqr::prelude::*;`.
pub mod prelude {
    pub use crate::capture::{CharsVal, Leaf, Val};
    pub use crate::collections::{IntoSource, RetainMatching};
    pub use crate::entity::{
        ColumnType, DecodeError, EncodeError, FromRow, HasKey, ProxyOf, Queryable, QueryableEnum,
    };
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::group::{GroupBy, Groups};
    #[cfg(feature = "guard")]
    pub use crate::guard::{Grant, Guard, Permit};
    pub use crate::inspect::ExplainSource;
    pub use crate::ir::{
        CaptureError, Delta, EvalError, Rule, OrderState, Plan, Predicate, Projected, Scalar,
        ScalarRow, SortDir, WholeRow,
    };
    pub use crate::join::{
        AskInputs, IndexRelationships, Join, LeftJoin, On, Rel, With,
    };
    pub use crate::monitor::{Monitor, Observe, Progress, RunFacts, RunReport};
    #[cfg(feature = "policy")]
    pub use crate::policy::{Policy, PolicyExt, Rejected, RuleSeverity, Violation};
    pub use crate::query::{FirstRow, LinqSource, Query, SortDirection};
    pub use crate::question::Question;
    #[cfg(feature = "router")]
    pub use crate::router::{Router, SubId};
    pub use crate::rows::{AsyncForEach, ForEach, PageError, Pages, Rows, RowsExt};
    pub use crate::scoped::{ScopeExt, Scoped, Under};
    pub use crate::seam::{locally, SeamError};
    pub use crate::seek::{Cursor, SeekError, SeekPage};
    pub use crate::value::{Date, Decimal, Timestamp, Uuid, Vector};
    #[cfg(feature = "verify")]
    pub use crate::verify::{Proof, Satisfiability};
    pub use linqr_macros::{q, Projection, Queryable};
    #[cfg(feature = "guard")]
    pub use linqr_macros::guard;
    #[cfg(feature = "policy")]
    pub use linqr_macros::rules;
}

pub use describe::ScalarPresenter;
pub use entity::{
    ColumnType, DecodeError, EncodeError, FromRow, HasKey, ProxyOf, Queryable, QueryableEnum,
};
pub use exec::{
    AsyncAdapter, ExecAsync, ExecSync, InMemory, SyncAdapter,
};
pub use ir::{
    AggregateOp, CaptureError, Delta, EvalError, Rule, GroupSlot, GroupSpec, Plan, Predicate,
    Projected, ScalarRow, SortDir, VectorData, VectorMetric, WholeRow,
};
pub use join::{Join, LeftJoin, On, Rel, With};
pub use linqr_macros::{q, Projection, Queryable};
#[cfg(feature = "guard")]
pub use linqr_macros::guard;
#[cfg(feature = "policy")]
pub use linqr_macros::rules;
pub use monitor::{Monitor, Observe, Progress, RunFacts, RunReport};
pub use query::{AsyncExecutor, BoxFuture, Collect, Executor, Fetch, FirstRow, LinqSource, PlanAlgebraError, Query};
pub use question::{Cardinality, Question};
pub use rows::{
    AsyncCursor, AsyncForEach, ForEach, PageError, Pages, ReadyCursor, RowSource, Rows, RowsExt,
    SyncCursor, SyncRowSource,
};
pub use scoped::{ScopeExt, Scoped, Under};
pub use seek::{Cursor, SeekError, SeekPage};
pub use value::{Date, Decimal, Timestamp, Uuid, Vector};
