//! Row-preserving analytic window functions (`row_number`, `rank`, `dense_rank`, `lag`, `lead`,
//! and running or row-framed `count`, `sum`, `min`, `max`, and `avg`).
//!
//! Unlike [`GroupBy`](crate::group::GroupBy), which collapses each partition into a single summary
//! row, `.window()` and `.window_by(|t| key)` keep every surviving input row and attach computed
//! window columns to it:
//!
//! ```
//! use linqr::prelude::*;
//!
//! #[derive(Queryable)]
//! struct Tx { id: i64, account: String, ts: i64, amount: i64 }
//!
//! let txs = vec![
//!     Tx { id: 1, account: "A".into(), ts: 10, amount: 100 },
//!     Tx { id: 2, account: "A".into(), ts: 20, amount: 50 },
//!     Tx { id: 3, account: "B".into(), ts: 15, amount: 75 },
//! ];
//!
//! let rows = txs
//!     .window_by(|t| t.account)
//!     .order_by(|t| t.ts)
//!     .select(|w| (w.id, w.row_number(), w.lag(w.amount, 1), w.running_sum(w.amount)))
//!     .order_by(|r| r.0)
//!     .all()?;
//!
//! assert_eq!(rows, vec![
//!     (1, 1, None, 100),
//!     (2, 2, Some(100), 150),
//!     (3, 1, None, 75),
//! ]);
//! # Ok::<(), linqr::EvalError>(())
//! ```

use crate::capture::{BuilderId, LeafTerm, Val, capture_values};
use crate::entity::{ColumnType, FromRow, Queryable};
use crate::group::{Measure, Summable, TotalOf};
use crate::ir::{
    AnalyticSlot, AnalyticSpec, CaptureError, ExprId, ExprNode, FrameBound, LogicalStage, Plan,
    PlanArena, Projected, SortSpec, ValueKind, WholeRowMode, WindowFrame, WindowOp,
};
use crate::join::QueryInput;
use crate::query::{IntoOrder, IntoSelect, LinqSource, Query};
use std::marker::PhantomData;
use std::ops::Deref;

/// Maps a column type `C` to its optional form (`T -> Option<T>`, `Option<T> -> Option<T>`).
pub trait NullableOutput: ColumnType {
    /// Resulting optional column type returned by `lag` and `lead`.
    type Nullable: ColumnType;
}

impl<C: Measure> NullableOutput for C {
    type Nullable = Option<C::Base>;
}

/// One output column of an analytic `.select(|w| ..)` projection.
pub struct WindowSlot<Out> {
    owner: BuilderId,
    slot: AnalyticSlot,
    _out: PhantomData<fn() -> Out>,
}

impl<Out> Clone for WindowSlot<Out> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Out> Copy for WindowSlot<Out> {}

/// Shape accepted by `.window().select(|w| ..)` and `.window_by(..).select(|w| ..)`.
pub trait AnalyticShape {
    /// Output row type decoded from the emitted analytic slots.
    type Out: FromRow;
    #[doc(hidden)]
    const INPUTS: usize;
    /// Window results are fixed across probes. Only row expressions participate in replay.
    #[doc(hidden)]
    fn same_windows(&self, _other: &Self) -> bool {
        true
    }
    #[doc(hidden)]
    fn visit_inputs(&mut self, owner: BuilderId, sink: &mut dyn FnMut(LeafTerm)) -> bool;
    #[doc(hidden)]
    fn push_slots(&self, ids: &mut std::vec::IntoIter<ExprId>, emit: &mut dyn FnMut(AnalyticSlot));
}

impl<Out: ColumnType> AnalyticShape for WindowSlot<Out> {
    type Out = Out;
    const INPUTS: usize = 0;
    fn same_windows(&self, other: &Self) -> bool {
        self.slot == other.slot
    }
    fn visit_inputs(&mut self, owner: BuilderId, _: &mut dyn FnMut(LeafTerm)) -> bool {
        self.owner == owner
    }
    fn push_slots(&self, _: &mut std::vec::IntoIter<ExprId>, emit: &mut dyn FnMut(AnalyticSlot)) {
        emit(self.slot);
    }
}

impl<C: ColumnType> AnalyticShape for Val<C> {
    type Out = C;
    const INPUTS: usize = 1;
    fn visit_inputs(&mut self, _owner: BuilderId, sink: &mut dyn FnMut(LeafTerm)) -> bool {
        sink(LeafTerm::Expr(self.id()));
        true
    }
    fn push_slots(&self, ids: &mut std::vec::IntoIter<ExprId>, emit: &mut dyn FnMut(AnalyticSlot)) {
        let id = ids.next().expect("row slot input");
        emit(AnalyticSlot::Row(id));
    }
}

impl AnalyticShape for bool {
    type Out = bool;
    const INPUTS: usize = 1;
    fn visit_inputs(&mut self, _owner: BuilderId, sink: &mut dyn FnMut(LeafTerm)) -> bool {
        sink(LeafTerm::Bool(*self));
        true
    }
    fn push_slots(&self, ids: &mut std::vec::IntoIter<ExprId>, emit: &mut dyn FnMut(AnalyticSlot)) {
        let id = ids.next().expect("bool slot input");
        emit(AnalyticSlot::Row(id));
    }
}

macro_rules! tuple_analytic_shape {
    ($(($name:ident, $idx:tt)),+) => {
        impl<$($name: AnalyticShape),+> AnalyticShape for ($($name,)+)
        where
            ($($name::Out,)+): FromRow,
        {
            type Out = ($($name::Out,)+);
            const INPUTS: usize = 0 $(+ $name::INPUTS)+;
            fn same_windows(&self, other: &Self) -> bool {
                true $(&& self.$idx.same_windows(&other.$idx))+
            }
            fn visit_inputs(&mut self, owner: BuilderId, sink: &mut dyn FnMut(LeafTerm)) -> bool {
                true $(&& self.$idx.visit_inputs(owner, sink))+
            }
            fn push_slots(
                &self,
                ids: &mut std::vec::IntoIter<ExprId>,
                emit: &mut dyn FnMut(AnalyticSlot),
            ) {
                $(self.$idx.push_slots(ids, emit);)+
            }
        }
    };
}
tuple_analytic_shape!((A, 0));
tuple_analytic_shape!((A, 0), (B, 1));
tuple_analytic_shape!((A, 0), (B, 1), (C, 2));
tuple_analytic_shape!((A, 0), (B, 1), (C, 2), (D, 3));
tuple_analytic_shape!((A, 0), (B, 1), (C, 2), (D, 3), (E, 4));
tuple_analytic_shape!((A, 0), (B, 1), (C, 2), (D, 3), (E, 4), (F, 5));
tuple_analytic_shape!((A, 0), (B, 1), (C, 2), (D, 3), (E, 4), (F, 5), (G, 6));
tuple_analytic_shape!(
    (A, 0),
    (B, 1),
    (C, 2),
    (D, 3),
    (E, 4),
    (F, 5),
    (G, 6),
    (H, 7)
);

/// Current row proxy plus analytic window functions (`row_number`, `rank`, `dense_rank`,
/// `lag`, `lead`, running aggregates, and explicit row frames).
pub struct Window<'a, T: Queryable> {
    __input: &'a T::Proxy,
    __owner: BuilderId,
}

impl<T: Queryable> Deref for Window<'_, T> {
    type Target = T::Proxy;
    fn deref(&self) -> &Self::Target {
        self.__input
    }
}

impl<T: Queryable> Window<'_, T> {
    /// Evaluates a saved selector or `q!` expression against the current row for use as a row slot
    /// or window function operand.
    pub fn value<P: IntoSelect<T>>(&self, f: impl Fn(&T::Proxy) -> P) -> Val<P::Out>
    where
        P::Out: ColumnType,
    {
        crate::capture::selected::<T, P>(self.__owner, f)
    }

    /// 1-based ordinal row number within the ordered partition (`ROW_NUMBER()`).
    pub fn row_number(&self) -> WindowSlot<u64> {
        WindowSlot {
            owner: self.__owner,
            slot: AnalyticSlot::Window(WindowOp::RowNumber),
            _out: PhantomData,
        }
    }

    /// 1-based rank with gaps on equal sort keys (`RANK()`).
    pub fn rank(&self) -> WindowSlot<u64> {
        WindowSlot {
            owner: self.__owner,
            slot: AnalyticSlot::Window(WindowOp::Rank),
            _out: PhantomData,
        }
    }

    /// 1-based rank without gaps on equal sort keys (`DENSE_RANK()`).
    pub fn dense_rank(&self) -> WindowSlot<u64> {
        WindowSlot {
            owner: self.__owner,
            slot: AnalyticSlot::Window(WindowOp::DenseRank),
            _out: PhantomData,
        }
    }

    /// Value of `val` from `offset` rows earlier in the partition, or `None` if out of bounds.
    pub fn lag<C: NullableOutput>(&self, val: Val<C>, offset: u64) -> WindowSlot<C::Nullable> {
        WindowSlot {
            owner: self.__owner,
            slot: AnalyticSlot::Window(WindowOp::Lag {
                expr: val.id(),
                offset,
            }),
            _out: PhantomData,
        }
    }

    /// Value of `val` from `offset` rows later in the partition, or `None` if out of bounds.
    pub fn lead<C: NullableOutput>(&self, val: Val<C>, offset: u64) -> WindowSlot<C::Nullable> {
        WindowSlot {
            owner: self.__owner,
            slot: AnalyticSlot::Window(WindowOp::Lead {
                expr: val.id(),
                offset,
            }),
            _out: PhantomData,
        }
    }

    /// Running row count from the start of the partition through the current row.
    pub fn running_count(&self) -> WindowSlot<u64> {
        self.frame(WindowFrame::RUNNING).count()
    }

    /// Checked running sum from the start of the partition through the current row.
    pub fn running_sum<C: Measure>(&self, val: Val<C>) -> WindowSlot<TotalOf<C>>
    where
        C::Base: Summable,
    {
        self.frame(WindowFrame::RUNNING).sum(val)
    }

    /// Running minimum from the start of the partition through the current row.
    pub fn running_min<C: Measure>(&self, val: Val<C>) -> WindowSlot<Option<C::Base>> {
        self.frame(WindowFrame::RUNNING).min(val)
    }

    /// Running maximum from the start of the partition through the current row.
    pub fn running_max<C: Measure>(&self, val: Val<C>) -> WindowSlot<Option<C::Base>> {
        self.frame(WindowFrame::RUNNING).max(val)
    }

    /// Running arithmetic mean from the start of the partition through the current row.
    pub fn running_avg<C: Measure>(&self, val: Val<C>) -> WindowSlot<Option<f64>>
    where
        C::Base: Summable,
    {
        self.frame(WindowFrame::RUNNING).avg(val)
    }

    /// Selects an explicit row-based frame (`ROWS BETWEEN start AND end`) for framed aggregates.
    pub fn rows(&self, start: FrameBound, end: FrameBound) -> WindowFrameOps {
        self.frame(WindowFrame::rows(start, end))
    }

    /// Selects the full partition frame (`UNBOUNDED PRECEDING` through `UNBOUNDED FOLLOWING`).
    pub fn partition(&self) -> WindowFrameOps {
        self.frame(WindowFrame::PARTITION)
    }

    /// Selects an explicit [`WindowFrame`] for framed aggregates.
    pub fn frame(&self, frame: WindowFrame) -> WindowFrameOps {
        WindowFrameOps {
            owner: self.__owner,
            frame,
        }
    }
}

/// Framed analytic aggregate builder returned by [`Window::rows`], [`Window::partition`], or [`Window::frame`].
#[derive(Clone, Copy)]
pub struct WindowFrameOps {
    owner: BuilderId,
    frame: WindowFrame,
}

impl WindowFrameOps {
    /// Counts rows inside this frame (`COUNT(*) OVER (...)`).
    pub fn count(self) -> WindowSlot<u64> {
        WindowSlot {
            owner: self.owner,
            slot: AnalyticSlot::Window(WindowOp::Count(self.frame)),
            _out: PhantomData,
        }
    }

    /// Checked sum of non-null `val` values inside this frame.
    pub fn sum<C: Measure>(self, val: Val<C>) -> WindowSlot<TotalOf<C>>
    where
        C::Base: Summable,
    {
        WindowSlot {
            owner: self.owner,
            slot: AnalyticSlot::Window(WindowOp::Sum {
                expr: val.id(),
                total: <TotalOf<C> as crate::group::SumTotal>::KIND,
                frame: self.frame,
            }),
            _out: PhantomData,
        }
    }

    /// Minimum non-null `val` value inside this frame.
    pub fn min<C: Measure>(self, val: Val<C>) -> WindowSlot<Option<C::Base>> {
        WindowSlot {
            owner: self.owner,
            slot: AnalyticSlot::Window(WindowOp::Min {
                expr: val.id(),
                frame: self.frame,
            }),
            _out: PhantomData,
        }
    }

    /// Maximum non-null `val` value inside this frame.
    pub fn max<C: Measure>(self, val: Val<C>) -> WindowSlot<Option<C::Base>> {
        WindowSlot {
            owner: self.owner,
            slot: AnalyticSlot::Window(WindowOp::Max {
                expr: val.id(),
                frame: self.frame,
            }),
            _out: PhantomData,
        }
    }

    /// Arithmetic mean of non-null `val` values inside this frame.
    pub fn avg<C: Measure>(self, val: Val<C>) -> WindowSlot<Option<f64>>
    where
        C::Base: Summable,
    {
        WindowSlot {
            owner: self.owner,
            slot: AnalyticSlot::Window(WindowOp::Avg {
                expr: val.id(),
                frame: self.frame,
            }),
            _out: PhantomData,
        }
    }
}

fn capture_analytic<T: Queryable, Sh: AnalyticShape>(
    arena: &mut PlanArena,
    f: impl Fn(Window<'_, T>) -> Sh,
) -> Result<Vec<AnalyticSlot>, CaptureError> {
    let mut captured: Option<Sh> = None;
    let ids = capture_values::<T, _, _, _>(
        arena,
        Sh::INPUTS,
        |input| {
            f(Window {
                __input: input,
                __owner: BuilderId::current(),
            })
        },
        |mut shape, sink| {
            let owner = BuilderId::current();
            if !shape.visit_inputs(owner, sink) {
                return Err(CaptureError::ForeignCapture);
            }
            // A choice between two lags belongs to the current row. Moving
            // that choice into the operand would test the previous row.
            if let Some(first) = &captured {
                if !first.same_windows(&shape) {
                    return Err(CaptureError::InvalidOperands);
                }
            } else {
                captured = Some(shape);
            }
            Ok(())
        },
    );
    if let Some(error) = arena.capture_error() {
        return Err(error);
    }
    let shape = captured.expect("successful capture produced a shape");
    let mut iter = ids.into_iter();
    let mut slots = Vec::with_capacity(Sh::Out::WIDTH);
    shape.push_slots(&mut iter, &mut |slot| slots.push(slot));
    Ok(slots)
}

fn append_analytic_stage<T: Queryable, Out: FromRow>(
    mut plan: Plan<T>,
    partition_by: Vec<ExprId>,
    order_by: Vec<SortSpec>,
    slots: Result<Vec<AnalyticSlot>, CaptureError>,
) -> Plan<T, Out, Projected> {
    let Ok(slots) = slots else {
        return Plan::from_logical(plan.logical);
    };
    if plan.capture_error().is_some() {
        return Plan::from_logical(plan.logical);
    }
    let data = plan.logical.data_mut();
    let invalid_key = partition_by.iter().any(|&k| {
        matches!(
            data.arena.ty(k).kind,
            ValueKind::Vector(_) | ValueKind::Array(_)
        )
    });
    let invalid_order = order_by.iter().any(|s| {
        matches!(
            data.arena.ty(s.expr).kind,
            ValueKind::Vector(_) | ValueKind::Array(_)
        )
    });
    if invalid_key || invalid_order {
        data.arena.refuse(CaptureError::InvalidOperands);
        return Plan::from_logical(plan.logical);
    }
    let generation = data
        .stages
        .iter()
        .filter(|s| matches!(s, LogicalStage::Group(_) | LogicalStage::Analytic(_)))
        .count() as u16;
    let projections: Vec<ExprId> = slots
        .iter()
        .enumerate()
        .map(|(i, slot)| {
            let ty = slot.output_type(&data.arena);
            data.arena.intern_checked(ExprNode::GroupSlot {
                generation,
                slot: i as u16,
                ty,
            })
        })
        .collect();
    data.stages.push(LogicalStage::Analytic(AnalyticSpec {
        generation,
        partition_by,
        order_by,
        slots,
    }));
    data.projections = projections;
    Plan::from_logical(plan.logical)
}

// ============================================================================
// Detached and bound `.window()` / `.window_by(..)` builders
// ============================================================================

/// A detached [`Plan`] awaiting optional `.order_by(..)` and `.select(|w| ..)`.
pub struct PlanWindowed<T: Queryable> {
    plan: Plan<T>,
    partition_by: Vec<ExprId>,
    order_by: Vec<SortSpec>,
}

impl<T: Queryable, M: WholeRowMode> Plan<T, T, M> {
    /// Opens an unpartitioned analytic window over surviving rows. Follow with optional
    /// `.order_by(..)` and `.select(|w| ..)`.
    pub fn window(&self) -> PlanWindowed<T> {
        PlanWindowed {
            plan: Plan::from_logical(self.logical.clone()),
            partition_by: Vec::new(),
            order_by: Vec::new(),
        }
    }

    /// Opens an analytic window partitioned by `f`. Follow with optional `.order_by(..)` and
    /// `.select(|w| ..)`.
    pub fn window_by<P, F>(&self, f: F) -> PlanWindowed<T>
    where
        P: IntoSelect<T>,
        F: Fn(&T::Proxy) -> P,
    {
        let mut plan: Plan<T> = Plan::from_logical(self.logical.clone());
        let partition_by = P::lower(&mut plan.logical.data_mut().arena, f);
        PlanWindowed {
            plan,
            partition_by,
            order_by: Vec::new(),
        }
    }
}

impl<T: Queryable> PlanWindowed<T> {
    /// Orders rows inside each partition stably (later `.order_by` becomes primary).
    pub fn order_by<O, F>(mut self, f: F) -> Self
    where
        O: IntoOrder<T>,
        F: Fn(&T::Proxy) -> O,
    {
        let mut next = O::lower(&mut self.plan.logical.data_mut().arena, f);
        next.extend(self.order_by);
        self.order_by = next;
        self
    }

    /// Enriches every surviving row with the selected row and window expressions, returning a
    /// reusable projected [`Plan<T, Sh::Out, Projected>`].
    /// Use [`Window::value`] for a conditional operand. To choose between window
    /// results on the current row, return both and apply a following `select`.
    pub fn select<Sh, F>(mut self, f: F) -> Plan<T, Sh::Out, Projected>
    where
        Sh: AnalyticShape,
        F: Fn(Window<'_, T>) -> Sh,
    {
        let slots = capture_analytic(&mut self.plan.logical.data_mut().arena, f);
        append_analytic_stage(self.plan, self.partition_by, self.order_by, slots)
    }
}

/// A projected detached [`Plan<T, O, Projected>`] awaiting `.order_by(..)` and `.select(|w| ..)`.
pub struct ProjectedPlanWindowed<T: Queryable, O: Queryable> {
    base: Plan<T, O, Projected>,
    inner: PlanWindowed<O>,
}

impl<T: Queryable, O: Queryable> Plan<T, O, Projected> {
    /// Opens an unpartitioned analytic window over projected rows `O`.
    pub fn window(&self) -> ProjectedPlanWindowed<T, O> {
        ProjectedPlanWindowed {
            base: self.clone(),
            inner: O::plan().window(),
        }
    }

    /// Opens a partitioned analytic window over projected rows `O`.
    pub fn window_by<P, F>(&self, f: F) -> ProjectedPlanWindowed<T, O>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        ProjectedPlanWindowed {
            base: self.clone(),
            inner: O::plan().window_by(f),
        }
    }
}

impl<T: Queryable, O: Queryable> ProjectedPlanWindowed<T, O> {
    /// Orders rows inside each partition stably.
    pub fn order_by<Ord, F>(mut self, f: F) -> Self
    where
        Ord: IntoOrder<O>,
        F: Fn(&O::Proxy) -> Ord,
    {
        self.inner = self.inner.order_by(f);
        self
    }

    /// Enriches every surviving row with the selected analytic shape.
    pub fn select<Sh, F>(self, f: F) -> Plan<T, Sh::Out, Projected>
    where
        Sh: AnalyticShape,
        F: Fn(Window<'_, O>) -> Sh,
    {
        self.base.then(&self.inner.select(f))
    }
}

/// Bound analytic window builder (`source.window()` / `source.window_by(|t| key)`).
pub struct Windowed<S: LinqSource, I = S> {
    source: I,
    inner: PlanWindowed<S::Entity>,
}

/// `source.window()` and `source.window_by(|t| key)` on any [`LinqSource`].
pub trait WindowBy: LinqSource {
    /// Opens an unpartitioned analytic window over all rows from this source.
    fn window(self) -> Windowed<Self> {
        Windowed {
            source: self,
            inner: Plan::new().window(),
        }
    }

    /// Opens an analytic window partitioned by `f` over rows from this source.
    fn window_by<P, F>(self, f: F) -> Windowed<Self>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Windowed {
            source: self,
            inner: Plan::new().window_by(f),
        }
    }
}
impl<S: LinqSource> WindowBy for S {}

impl<S: LinqSource, M: WholeRowMode, I: QueryInput<S>> Query<S, S::Entity, M, I> {
    /// Opens an unpartitioned analytic window over surviving rows of this query.
    pub fn window(self) -> Windowed<S, I> {
        let plan: Plan<S::Entity> = Plan::from_logical(self.plan.logical);
        Windowed {
            source: self.source,
            inner: plan.window(),
        }
    }

    /// Opens an analytic window partitioned by `f` over surviving rows of this query.
    pub fn window_by<P, F>(self, f: F) -> Windowed<S, I>
    where
        P: IntoSelect<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> P,
    {
        let plan: Plan<S::Entity> = Plan::from_logical(self.plan.logical);
        Windowed {
            source: self.source,
            inner: plan.window_by(f),
        }
    }
}

impl<S: LinqSource, I: QueryInput<S>> Windowed<S, I> {
    /// Orders rows inside each partition stably (later `.order_by` becomes primary).
    pub fn order_by<O, F>(mut self, f: F) -> Self
    where
        O: IntoOrder<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> O,
    {
        self.inner = self.inner.order_by(f);
        self
    }

    /// Enriches every surviving row with the selected analytic shape, returning a [`Query`]
    /// supporting downstream `.query(..)`, `.order_by(..)`, `.skip(..)`, `.take(..)`, `.all()`, etc.
    pub fn select<Sh, F>(self, f: F) -> Query<S, Sh::Out, Projected, I>
    where
        Sh: AnalyticShape,
        F: Fn(Window<'_, S::Entity>) -> Sh,
    {
        Query::from_input(self.source, self.inner.select(f))
    }
}

/// Bound analytic window over a projected [`Query<S, O, Projected, I>`].
pub struct ProjectedWindowed<S: LinqSource, O: Queryable, I = S> {
    source: I,
    base: Plan<S::Entity, O, Projected>,
    inner: PlanWindowed<O>,
}

impl<S: LinqSource, O: Queryable, I: QueryInput<S>> Query<S, O, Projected, I> {
    /// Opens an unpartitioned analytic window over projected rows `O`.
    pub fn window(self) -> ProjectedWindowed<S, O, I> {
        ProjectedWindowed {
            source: self.source,
            base: self.plan,
            inner: O::plan().window(),
        }
    }

    /// Opens an analytic window partitioned by `f` over projected rows `O`.
    pub fn window_by<P, F>(self, f: F) -> ProjectedWindowed<S, O, I>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        ProjectedWindowed {
            source: self.source,
            base: self.plan,
            inner: O::plan().window_by(f),
        }
    }
}

impl<S: LinqSource, O: Queryable, I: QueryInput<S>> ProjectedWindowed<S, O, I> {
    /// Orders rows inside each partition stably.
    pub fn order_by<Ord, F>(mut self, f: F) -> Self
    where
        Ord: IntoOrder<O>,
        F: Fn(&O::Proxy) -> Ord,
    {
        self.inner = self.inner.order_by(f);
        self
    }

    /// Enriches every surviving row with the selected analytic shape.
    pub fn select<Sh, F>(self, f: F) -> Query<S, Sh::Out, Projected, I>
    where
        Sh: AnalyticShape,
        F: Fn(Window<'_, O>) -> Sh,
    {
        Query::from_input(self.source, self.base.then(&self.inner.select(f)))
    }
}
