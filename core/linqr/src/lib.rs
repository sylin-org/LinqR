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
//! let open = tickets.query(|t| t.open).run()?;
//! assert_eq!(open.len(), 3);
//!
//! let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
//! let count = tickets.apply(&waiting).count().run()?;
//! let ids = tickets.apply(&waiting).select(|t| t.id).run()?;
//! assert_eq!(count, 2);
//! assert_eq!(ids, [41, 43]);
//! # Ok::<(), linqr::EvalError>(())
//! ```
//!
//! # What can I reuse?
//!
//! - A [`Filter`] saves the condition shared by the count and the list.
//! - A [`Plan`] can also save an ordering, a window or a projection.
//! - A [`Question`] adds the result you want, such as a count or a sum.
//!   Call `source.ask(&question)` to run it on a [`LinqSource`].
//!
//! # When do I get an answer?
//!
//! Building a query reads no rows. A terminal such as `count()` returns a lazy
//! [`Exec`]. Use `.run()?` on synchronous sources or `.await?` on any source.
//! With no terminal, the answer is all matching rows. Use [`Rows`] to read one
//! at a time and [`Monitor`] to follow progress during a run.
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
pub mod cardinality;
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
    pub use crate::collections::{IntoSource, RetainQuery};
    pub use crate::entity::{
        ColumnType, DecodeError, EncodeError, FromRow, HasKey, ProxyOf, Queryable, QueryableEnum,
    };
    pub use crate::exec::{Exec, ExecReport};
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::group::{GroupBy, Groups};
    #[cfg(feature = "guard")]
    pub use crate::guard::{Guard, GuardSourceExt, Permit, PermitSourceExt};
    pub use crate::inspect::ExplainSource;
    pub use crate::ir::{
        CaptureError, Delta, EvalError, Filter, OrderState, Plan, Predicate, Projected, Scalar,
        ScalarRow, SortDir, Transition, WholeRow,
    };
    pub use crate::join::{
        FlatJoinExt, HasExt, IndexRelationships, Join, On, Rel, RelatedTo, With,
    };
    pub use crate::monitor::{LifecycleMonitor, Monitor, Observe, Progress, RunFacts, RunReport};
    #[cfg(feature = "policy")]
    pub use crate::policy::{Policy, PolicyExt, Rejected, RuleSeverity, Validate, Violation};
    pub use crate::query::{LinqSource, Query, SortDirection};
    pub use crate::question::Question;
    #[cfg(feature = "router")]
    pub use crate::router::{Router, SubId};
    pub use crate::rows::{PageError, Pages, Rows, RowsExt};
    pub use crate::scoped::{ScopeExt, Scoped};
    pub use crate::seam::{AsyncSeam, AsyncSeamExt, Seam, SeamError, SeamExt};
    pub use crate::seek::{Cursor, SeekError, SeekPage};
    pub use crate::value::{Date, Decimal, Timestamp, Uuid, Vector};
    #[cfg(feature = "verify")]
    pub use crate::verify::{Proof, Satisfiability, Verify};
    pub use linqr_macros::{filter, guard, q, rules, Projection, Queryable, Validatable};
}

pub use cardinality::Cardinality;
pub use describe::ScalarPresenter;
pub use entity::{
    ColumnType, DecodeError, EncodeError, FromRow, HasKey, ProxyOf, Queryable, QueryableEnum,
};
pub use exec::{
    AsyncAdapter, Exec, ExecAsync, ExecReport, ExecSync, InMemory, SyncAdapter,
};
pub use ir::{
    AggregateOp, CaptureError, Delta, EvalError, Filter, GroupSlot, GroupSpec, Plan, Predicate,
    Projected, ScalarRow, SortDir, Transition, VectorData, VectorMetric, WholeRow,
};
pub use join::{FlatJoinExt, HasExt, Rel, RelatedTo};
pub use linqr_macros::{filter, guard, q, rules, Projection, Queryable, Validatable};
pub use monitor::{LifecycleMonitor, Monitor, Observe, Progress, RunFacts, RunReport};
pub use query::{AsyncExecutor, BoxFuture, Collect, Executor, Fetch, LinqSource, PlanAlgebraError, Query};
pub use question::Question;
pub use rows::{
    AsyncCursor, CountMode, Counted, PageError, Pages, ReadyCursor, RowSource, Rows, RowsExt,
    SyncCursor, SyncRowSource, Uncounted,
};
pub use scoped::{ScopeExt, Scoped};
pub use seek::{Cursor, SeekError, SeekPage};
pub use value::{Date, Decimal, Timestamp, Uuid, Vector};
