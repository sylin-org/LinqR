//! LinqR Executable Semantic Foundation (`linqr-foundation`)
//!
//! Deliberately compact, falsification-first crate validating:
//!   - `F1`: Concolic MDD Closure Capture, Replay Drift Trap & Amplification Ceilings
//!   - `F2`: Destination Inference, `std` Fidelity (`ByteLen` vs `CharCount`), & Async `Send` Interop
//!   - `F3`: Ordered `LogicalStage` Algebra, Guarded Stage Fusion, & Three-Oracle Equivalence
//!   - `F4`: Live `rusqlite` Provider, Cache-Safe Value-Free Artifacts, Sealed Row Authorization, & TCK

//!
//! Spike additions (`spikes/frontend-comparison`): `entity` (the `Queryable` contract the engine is
//! generic over), `explicit` (runtime for the `q!` frontend), `fixture` (the derived demo entity).

// Lets derive output, which names `::linqr_foundation::..`, compile inside this crate too.
extern crate self as linqr_foundation;

pub mod capture;
pub mod entity;
pub mod explicit;
pub mod fixture;
pub mod ir;
pub mod jsondoc;
pub mod query;
pub mod sqlite;
pub mod tck;

pub mod prelude {
    pub use crate::capture::{CharsVal, Leaf, LinqField, Val};
    pub use crate::entity::{ColumnType, FromRow, ProxyOf, Queryable, QueryableEnum};
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::fixture::{Priority, Product, ProductFields, ProductProxy, Tier, WorkItem, WorkMeta};
    pub use crate::jsondoc::{JsonDocArtifact, JsonDocCompiler, JsonDocConformanceDriver, JsonDocStore};
    pub use crate::ir::{
        DataDomainError, DriverError, EvalError, OrderState, Plan, Scalar, SortDir, Unsupported,
    };
    pub use crate::query::{AsyncSqliteDb, LinqSource, Query, ScopedSqliteDb};
    pub use crate::sqlite::{PlanCompiler, SqliteArtifact, SqliteCompiler, SqliteStore};
    pub use crate::tck::{
        run_conformance_suite, CapabilityTag, ConformanceTarget, FilterDroppingDriver,
        EnumLexicalSortDriver, MANDATORY_BASELINE_CAPABILITIES, OffsetIgnoringDriver, RejectAllDriver,
        SortReversingDriver, SqliteConformanceDriver, TckOutcome, TckReport,
    };
    pub use linqr_q_macro::{q, Projection, Queryable, QueryableEnum};
}

// The explicit `q!` frontend and the entity derives, re-exported next to their runtime support.
pub use linqr_q_macro::{q, Projection, Queryable, QueryableEnum};
