//! LinqR Executable Semantic Foundation (`linqr-foundation`)
//!
//! Deliberately compact, falsification-first crate validating:
//!   - `F1`: Concolic MDD Closure Capture, Replay Drift Trap & Amplification Ceilings
//!   - `F2`: Destination Inference, `std` Fidelity (`ByteLen` vs `CharCount`), & Async `Send` Interop
//!   - `F3`: Ordered `LogicalStage` Algebra, Guarded Stage Fusion, & Three-Oracle Equivalence
//!   - `F4`: Live `rusqlite` Provider, Cache-Safe Value-Free Artifacts, Sealed Row Authorization, & TCK

pub mod capture;
pub mod explicit;
pub mod ir;
pub mod query;
pub mod sqlite;
pub mod tck;

pub mod prelude {
    pub use crate::capture::{CharsVal, LinqField, ProductProxy, Val};
    pub use crate::ir::{
        DataDomainError, DriverError, EvalError, OrderState, Plan, Product, Scalar, SortDir, Tier,
        Unsupported,
    };
    pub use crate::query::{AsyncSqliteDb, LinqSource, Query, ScopedSqliteDb};
    pub use crate::sqlite::{PlanCompiler, SqliteArtifact, SqliteCompiler, SqliteStore};
    pub use crate::tck::{
        run_conformance_suite, CapabilityTag, ConformanceTarget, FilterDroppingDriver,
        MANDATORY_BASELINE_CAPABILITIES, OffsetIgnoringDriver, RejectAllDriver,
        SortReversingDriver, SqliteConformanceDriver, TckOutcome, TckReport,
    };
}

// SPIKE ADDITION: the explicit `q!` frontend, re-exported next to its runtime support.
pub use linqr_q_macro::q;
