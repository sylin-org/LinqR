//! LinqR is a native query engine for Rust. Ask your data a question in one line, then run the
//! same question on a collection, a database or a stream.
//!
//! Import the [prelude], derive `Queryable` on a row type and query any collection or database
//! handle directly. Every terminal returns a lazy [`Exec`] handle that supports `.await` across
//! all sources and `.run()` on synchronous sources. A query with no terminal runs the same way
//! and returns all its rows.
//!
//! ```
//! use linqr::prelude::*;
//!
//! #[derive(Queryable)]
//! struct Invoice { id: u64, paid: bool, days_overdue: i64 }
//!
//! let overdue = Invoice::plan().query(|i| !i.paid && i.days_overdue > 0).count();
//! let invoices = vec![
//!     Invoice { id: 1, paid: false, days_overdue: 7 },
//!     Invoice { id: 2, paid: true, days_overdue: 3 },
//! ];
//!
//! assert_eq!(invoices.ask(&overdue).run()?, 1);
//!
//! let unpaid = invoices.query(|i| !i.paid).run()?;
//! assert_eq!(unpaid[0].id, 1);
//! # Ok::<(), linqr::EvalError>(())
//! ```
//!
//! # What the crate contains
//!
//! - **Entities & Rules:** `#[derive(Queryable)]` and `#[rules]` declare domain entities and
//!   first-class `#[must]` / `#[should]` business invariants.
//! - **Plans & Filters:** [`Plan`] and [`Filter`] (`&`, `|`, `!`) express pure relational algebra.
//!   [`Query`] binds a plan to a [`LinqSource`]. [`Question`] pairs a plan with a terminal.
//! - **Execution (`Exec` & `Rows`):** Every terminal returns a lazy [`Exec`] (`.await` everywhere,
//!   `.run()` on synchronous sources) or pull-first [`Rows`] cursor (`.rows()`, `.pages(n)`,
//!   `.try_for_each(async |item| ..)`).
//! - **Observation (`Monitor` & `Observe`):** Runtime progress, per-item hooks, timing reports,
//!   error hooks, and drop-safe cancellation live in standalone [`Monitor`] objects attached to
//!   one run with `.monitor(&mut mon)` or `.report()`.
//!
//! A coding-agent usage guide ships with this crate as `SKILL.md` (`[package.metadata.ai]`).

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
