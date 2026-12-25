use super::*;

// ============================================================================
// What a group projection is made of
// ============================================================================

/// Fields of the current row, plus operations on the set of rows.
/// Only a keyed group has a `key()`. Only a memory group can retain `rows()`.
pub struct Group<'a, T: Queryable, K = (), S = ()> {
    __input: &'a T::Proxy,
    __owner: BuilderId,
    _marker: PhantomData<fn() -> (K, S)>,
}

impl<T: Queryable, K, S> Deref for Group<'_, T, K, S> {
    type Target = T::Proxy;
    fn deref(&self) -> &Self::Target {
        self.__input
    }
}

impl<T: Queryable, K, S> Group<'_, T, K, S> {
    pub(crate) fn build<Sh: SlotKind>(
        plan: &mut Plan<T>,
        f: impl Fn(Group<'_, T, K, S>) -> Sh,
    ) -> Result<Sh, CaptureError> {
        Self::capture(&mut plan.logical.data_mut().arena, f)
    }

    // The shape fixes the operation in each slot. Trace only its row
    // operands, just like the fields of a tuple projection.
    pub(super) fn capture<Sh: SlotKind>(
        arena: &mut PlanArena,
        f: impl Fn(Group<'_, T, K, S>) -> Sh,
    ) -> Result<Sh, CaptureError> {
        let mut slot = None;
        let ids = capture_values::<T, _, _, _>(
            arena,
            Sh::INPUTS,
            |input| {
                f(Group {
                    __input: input,
                    __owner: BuilderId::current(),
                    _marker: PhantomData,
                })
            },
            |mut shape, sink| {
                let owner = BuilderId::current();
                if !shape.inputs(owner, &mut |id| sink(LeafTerm::Expr(*id))) {
                    return Err(CaptureError::ForeignCapture);
                }
                slot = Some((owner, shape));
                Ok(())
            },
        );
        if let Some(error) = arena.capture_error() {
            return Err(error);
        }
        let (owner, mut shape) = slot.expect("successful capture produced a shape");
        let mut ids = ids.into_iter();
        shape.inputs(owner, &mut |id| *id = ids.next().unwrap());
        Ok(shape)
    }

    /// Count every row, including rows with absent fields.
    pub fn count(&self) -> Count {
        Count {
            owner: self.__owner,
        }
    }

    /// Apply a saved selector or `q!` expression to each row before reducing.
    pub fn value<P: IntoSelect<T>>(&self, f: impl Fn(&T::Proxy) -> P) -> Val<P::Out>
    where
        P::Out: Measure,
    {
        crate::capture::selected::<T, P>(self.__owner, f)
    }
}

impl<T: Queryable, K: FromRow, S> Group<'_, T, K, S> {
    /// The value used to partition the rows. A field named `key` remains `g.key`.
    pub fn key(&self) -> Key<K> {
        Key(self.__owner, PhantomData)
    }
}

impl<T: Queryable, K, S: MemSource<Entity = T>> Group<'_, T, K, S> {
    /// Retain the actual members of this group in source order.
    pub fn rows(&self) -> Rows<S::Item> {
        Rows(self.__owner, PhantomData)
    }
}

impl<C: Measure> Val<C> {
    /// Sum non-null values using checked arithmetic. An empty sum is zero.
    pub fn sum(self) -> Sum<TotalOf<C>>
    where
        C::Base: Summable,
    {
        Sum {
            owner: BuilderId::current(),
            expr: self.id(),
            _value: PhantomData,
        }
    }

    /// Mean of non-null values, or `None` if there are none.
    pub fn avg(self) -> Avg
    where
        C::Base: Summable,
    {
        Avg {
            owner: BuilderId::current(),
            expr: self.id(),
        }
    }

    /// Smallest non-null value.
    pub fn min(self) -> Extreme<C::Base, false> {
        Extreme {
            owner: BuilderId::current(),
            expr: self.id(),
            _value: PhantomData,
        }
    }

    /// Largest non-null value.
    pub fn max(self) -> Extreme<C::Base, true> {
        Extreme {
            owner: BuilderId::current(),
            expr: self.id(),
            _value: PhantomData,
        }
    }
}

/// A value an aggregate can be taken over: a column type, or `Option` of one.
pub trait Measure: ColumnType {
    /// Non-optional underlying column type.
    type Base: ColumnType;
}
macro_rules! measure {
    ($($t:ty),+) => {$(
        impl Measure for $t {
            type Base = $t;
        }
    )+};
}
crate::expression::for_all_column_types!(primitives => measure);
impl<C: ColumnType> Measure for Option<C> {
    type Base = C;
}

/// A numeric type `sum` and `avg` can fold. Narrower integers total as `i64`.
pub trait Summable: ColumnType {
    /// Widened total type produced by summing values of this column type.
    type Total: SumTotal;
}
impl Summable for i64 {
    type Total = i64;
}
impl Summable for u64 {
    type Total = u64;
}
impl Summable for usize {
    type Total = u64;
}
macro_rules! narrow_summable {
    ($($t:ty),+) => {$(
        impl Summable for $t {
            type Total = i64;
        }
    )+};
}
narrow_summable!(i8, i16, i32, u8, u16, u32);
impl Summable for f64 {
    type Total = f64;
}
impl Summable for f32 {
    type Total = f64;
}
impl Summable for crate::value::Decimal {
    type Total = crate::value::Decimal;
}
impl Summable for crate::value::Duration {
    type Total = crate::value::Duration;
}

/// The type a sum is held in.
pub trait SumTotal: ColumnType + Copy {
    /// Intermediate accumulator type used while folding rows.
    type Acc: Copy;
    /// Identity value for starting an empty accumulation.
    const ZERO_ACC: Self::Acc;
    /// Logical scalar kind of the finished total.
    const KIND: ValueKind;
    /// Folds one scalar value into `acc`, returning `None` on overflow or non-finite results.
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc>;
    /// Finalizes the accumulator into `Self`, checking for range overflow.
    fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError>;
}
impl SumTotal for i64 {
    type Acc = i128;
    const ZERO_ACC: Self::Acc = 0;
    const KIND: ValueKind = ValueKind::I64;
    #[inline]
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc> {
        match value {
            Scalar::Null => Some(acc),
            Scalar::I64(v) => acc.checked_add(i128::from(*v)),
            Scalar::U64(v) => acc.checked_add(i128::from(*v)),
            other => panic!("expected an integer, got {:?}", other.kind()),
        }
    }
    #[inline]
    fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError> {
        i64::try_from(acc).map_err(|_| EvalError::ArithmeticOverflow)
    }
}
impl SumTotal for crate::value::Duration {
    type Acc = i128;
    const ZERO_ACC: Self::Acc = 0;
    const KIND: ValueKind = ValueKind::Duration;
    #[inline]
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc> {
        match value {
            Scalar::Null => Some(acc),
            Scalar::Duration(v) => acc.checked_add(i128::from(*v)),
            other => panic!("expected a duration, got {:?}", other.kind()),
        }
    }
    #[inline]
    fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError> {
        i64::try_from(acc)
            .map(crate::value::Duration::from_micros)
            .map_err(|_| EvalError::ArithmeticOverflow)
    }
}
impl SumTotal for f64 {
    type Acc = f64;
    const ZERO_ACC: Self::Acc = 0.0;
    const KIND: ValueKind = ValueKind::F64;
    #[inline]
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc> {
        let next = match value {
            Scalar::Null => acc,
            Scalar::F64(v) => acc + v.0,
            other => panic!("expected a float, got {:?}", other.kind()),
        };
        next.is_finite().then_some(next)
    }
    #[inline]
    fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError> {
        Ok(acc)
    }
}
impl SumTotal for u64 {
    type Acc = u128;
    const ZERO_ACC: Self::Acc = 0;
    const KIND: ValueKind = ValueKind::U64;
    #[inline]
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc> {
        match value {
            Scalar::Null => Some(acc),
            Scalar::U64(v) => acc.checked_add(u128::from(*v)),
            Scalar::I64(v) => u128::try_from(*v).ok().and_then(|v| acc.checked_add(v)),
            other => panic!("expected an integer, got {:?}", other.kind()),
        }
    }
    #[inline]
    fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError> {
        u64::try_from(acc).map_err(|_| EvalError::ArithmeticOverflow)
    }
}
impl SumTotal for crate::value::Decimal {
    type Acc = Self;
    const ZERO_ACC: Self::Acc = crate::value::Decimal::ZERO;
    const KIND: ValueKind = ValueKind::Decimal;
    #[inline]
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc> {
        match value {
            Scalar::Null => Some(acc),
            Scalar::Decimal(v) => acc.checked_add(*v),
            other => panic!("expected a decimal, got {:?}", other.kind()),
        }
    }
    #[inline]
    fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError> {
        Ok(acc)
    }
}

/// Portable group projection shape lowerable into [`GroupSlot`]s for in-memory and server pushdown.
pub trait PortableGroupShape: SlotKind<Kind = PortableKind> {
    /// Output row type decoded from the emitted group slots.
    type Out: FromRow;
    #[doc(hidden)]
    fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot));
}

/// One slot of an in-memory group projection, or a tuple of slots. `Acc` is the state kept per
/// group while rows are read; only `Rows` keeps the items themselves.
pub trait GroupShape<T: Queryable, I> {
    /// Per-group accumulator state maintained while scanning rows.
    type Acc;
    /// Final projected output produced for each group.
    type Out;
    /// Creates the initial accumulator state for a new group.
    fn init(&self) -> Self::Acc;
    /// Incorporates one row into a group's accumulator.
    fn observe(&self, acc: &mut Self::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError>;
    /// Optionally retains the row item itself (used by member-collecting slots).
    fn keep(&self, _acc: &mut Self::Acc, _item: &mut Option<I>) {}
    /// Finalizes the group accumulator and key scalars into the output value.
    fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Result<Self::Out, EvalError>;
}

/// `g.key()`.
pub struct Key<K>(BuilderId, PhantomData<fn() -> K>);
impl<K> Clone for Key<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Key<K> {}
impl<K> SlotKind for Key<K> {
    type Kind = PortableKind;
    const INPUTS: usize = 0;
    fn inputs(&mut self, owner: BuilderId, _: &mut dyn FnMut(&mut ExprId)) -> bool {
        self.0 == owner
    }
}
impl<K: FromRow> PortableGroupShape for Key<K> {
    type Out = K;
    fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot)) {
        for idx in 0..K::WIDTH {
            emit(GroupSlot::Key(idx));
        }
    }
}
impl<T: Queryable, I, K: FromRow> GroupShape<T, I> for Key<K> {
    type Acc = ();
    type Out = K;
    fn init(&self) {}
    fn observe(&self, _acc: &mut (), _arena: &PlanArena, _row: &T) -> Result<(), EvalError> {
        Ok(())
    }
    fn finish(&self, _acc: (), key: &[Scalar]) -> Result<K, EvalError> {
        Ok(K::try_from_row(&mut key.iter().cloned())?)
    }
}

// A count has no row operand. Each other measure has exactly one.
macro_rules! measure_slot {
    ($ty:ty, [$($param:tt)*], $inputs:literal $(, $field:ident)?) => {
        impl<$($param)*> SlotKind for $ty {
            type Kind = PortableKind;
            const INPUTS: usize = $inputs;
            fn inputs(&mut self, owner: BuilderId, _visit: &mut dyn FnMut(&mut ExprId)) -> bool {
                $(_visit(&mut self.$field);)?
                self.owner == owner
            }
        }
    };
}

/// `g.count()`.
#[derive(Clone, Copy)]
pub struct Count {
    owner: BuilderId,
}
measure_slot!(Count, [], 0);
impl PortableGroupShape for Count {
    type Out = u64;
    fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot)) {
        emit(GroupSlot::Aggregate(AggregateOp::Count));
    }
}
impl<T: Queryable, I> GroupShape<T, I> for Count {
    type Acc = u64;
    type Out = u64;
    fn init(&self) -> u64 {
        0
    }
    fn observe(&self, acc: &mut u64, _arena: &PlanArena, _row: &T) -> Result<(), EvalError> {
        *acc += 1;
        Ok(())
    }
    fn finish(&self, acc: u64, _key: &[Scalar]) -> Result<u64, EvalError> {
        Ok(acc)
    }
}

/// `g.points.sum()`.
#[derive(Clone, Copy)]
pub struct Sum<V> {
    owner: BuilderId,
    expr: ExprId,
    _value: PhantomData<fn() -> V>,
}
measure_slot!(Sum<V>, [V: SumTotal], 1, expr);
impl<V: SumTotal> PortableGroupShape for Sum<V> {
    type Out = V;
    fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot)) {
        emit(GroupSlot::Aggregate(AggregateOp::Sum {
            expr: self.expr,
            total: V::KIND,
        }));
    }
}

trait ObserveValue<A> {
    fn observe_value(&self, acc: &mut A, v: Scalar) -> Result<(), EvalError>;
}

impl<V: SumTotal> ObserveValue<V::Acc> for Sum<V> {
    #[inline]
    fn observe_value(&self, acc: &mut V::Acc, value: Scalar) -> Result<(), EvalError> {
        *acc = V::add_acc(*acc, &value).ok_or(EvalError::ArithmeticOverflow)?;
        Ok(())
    }
}

impl<T: Queryable, I, V: SumTotal> GroupShape<T, I> for Sum<V> {
    type Acc = V::Acc;
    type Out = V;
    fn init(&self) -> V::Acc {
        V::ZERO_ACC
    }
    fn observe(&self, acc: &mut V::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
        self.observe_value(acc, value(arena, self.expr, row)?)
    }
    fn finish(&self, acc: V::Acc, _key: &[Scalar]) -> Result<V, EvalError> {
        V::finish_acc(acc)
    }
}

/// `g.points.avg()`.
#[derive(Clone, Copy)]
pub struct Avg {
    owner: BuilderId,
    expr: ExprId,
}
measure_slot!(Avg, [], 1, expr);
impl PortableGroupShape for Avg {
    type Out = Option<f64>;
    fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot)) {
        emit(GroupSlot::Aggregate(AggregateOp::Avg { expr: self.expr }));
    }
}

impl ObserveValue<Mean> for Avg {
    #[inline]
    fn observe_value(&self, acc: &mut Mean, v: Scalar) -> Result<(), EvalError> {
        acc.push(v)
    }
}
impl<T: Queryable, I> GroupShape<T, I> for Avg {
    type Acc = Mean;
    type Out = Option<f64>;
    fn init(&self) -> Mean {
        Mean::default()
    }
    fn observe(&self, acc: &mut Mean, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
        self.observe_value(acc, value(arena, self.expr, row)?)
    }
    fn finish(&self, acc: Mean, _key: &[Scalar]) -> Result<Option<f64>, EvalError> {
        Ok(acc.finish())
    }
}

/// `g.points.min()` and `g.points.max()`.
#[derive(Clone, Copy)]
pub struct Extreme<V, const MAX: bool> {
    owner: BuilderId,
    expr: ExprId,
    _value: PhantomData<fn() -> V>,
}
measure_slot!(Extreme<V, MAX>, [V: ColumnType, const MAX: bool], 1, expr);
impl<V: ColumnType, const MAX: bool> PortableGroupShape for Extreme<V, MAX> {
    type Out = Option<V>;
    fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot)) {
        let op = if MAX {
            AggregateOp::Max { expr: self.expr }
        } else {
            AggregateOp::Min { expr: self.expr }
        };
        emit(GroupSlot::Aggregate(op));
    }
}
impl<V, const MAX: bool> ObserveValue<Option<Scalar>> for Extreme<V, MAX> {
    #[inline]
    fn observe_value(&self, acc: &mut Option<Scalar>, v: Scalar) -> Result<(), EvalError> {
        if v == Scalar::Null {
            return Ok(());
        }
        let replace = match acc {
            None => true,
            Some(best) => {
                if MAX {
                    v > *best
                } else {
                    v < *best
                }
            }
        };
        if replace {
            *acc = Some(v);
        }
        Ok(())
    }
}
impl<T: Queryable, I, V: ColumnType, const MAX: bool> GroupShape<T, I> for Extreme<V, MAX> {
    type Acc = Option<Scalar>;
    type Out = Option<V>;
    fn init(&self) -> Option<Scalar> {
        None
    }
    fn observe(
        &self,
        acc: &mut Option<Scalar>,
        arena: &PlanArena,
        row: &T,
    ) -> Result<(), EvalError> {
        self.observe_value(acc, value(arena, self.expr, row)?)
    }
    fn finish(&self, acc: Option<Scalar>, _key: &[Scalar]) -> Result<Option<V>, EvalError> {
        Ok(acc.map(V::try_from_scalar).transpose()?)
    }
}

/// `g.rows()`.
pub struct Rows<I>(BuilderId, PhantomData<fn() -> I>);
impl<I> SlotKind for Rows<I> {
    type Kind = RowsKind;
    const INPUTS: usize = 0;
    fn inputs(&mut self, owner: BuilderId, _: &mut dyn FnMut(&mut ExprId)) -> bool {
        self.0 == owner
    }
}
impl<T: Queryable, I> GroupShape<T, I> for Rows<I> {
    type Acc = Vec<I>;
    type Out = Vec<I>;
    fn init(&self) -> Vec<I> {
        Vec::new()
    }
    fn observe(&self, _acc: &mut Vec<I>, _arena: &PlanArena, _row: &T) -> Result<(), EvalError> {
        Ok(())
    }
    fn keep(&self, acc: &mut Vec<I>, item: &mut Option<I>) {
        acc.extend(item.take());
    }
    fn finish(&self, acc: Vec<I>, _key: &[Scalar]) -> Result<Vec<I>, EvalError> {
        Ok(acc)
    }
}

impl<A: SlotKind> SlotKind for (A,) {
    type Kind = A::Kind;
    const INPUTS: usize = A::INPUTS;
    fn inputs(&mut self, owner: BuilderId, visit: &mut dyn FnMut(&mut ExprId)) -> bool {
        self.0.inputs(owner, visit)
    }
}

macro_rules! tuple_group_shape {
    ($first:ident . $head:tt, $($rest:ident . $idx:tt),+) => {
        impl<$first: SlotKind, $($rest: SlotKind),+> SlotKind for ($first, $($rest,)+)
        where
            ($($rest,)+): SlotKind,
            $first::Kind: CombineGroupKind<<($($rest,)+) as SlotKind>::Kind>,
        {
            type Kind = <$first::Kind as CombineGroupKind<<($($rest,)+) as SlotKind>::Kind>>::Out;
            const INPUTS: usize = $first::INPUTS $(+ $rest::INPUTS)+;
            fn inputs(&mut self, owner: BuilderId, visit: &mut dyn FnMut(&mut ExprId)) -> bool {
                self.$head.inputs(owner, visit) $(& self.$idx.inputs(owner, visit))+
            }
        }
        tuple_group_shape!(@shape $first.$head, $($rest.$idx),+);
    };
    (@shape $($t:ident . $i:tt),+) => {
        impl<$($t: PortableGroupShape),+> PortableGroupShape for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn push_slots(&self, emit: &mut dyn FnMut(GroupSlot)) {
                $(self.$i.push_slots(emit);)+
            }
        }

        impl<T: Queryable, I, $($t: GroupShape<T, I>),+> GroupShape<T, I> for ($($t,)+) {
            type Acc = ($($t::Acc,)+);
            type Out = ($($t::Out,)+);
            fn init(&self) -> Self::Acc {
                ($(self.$i.init(),)+)
            }
            fn observe(&self, acc: &mut Self::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
                $(self.$i.observe(&mut acc.$i, arena, row)?;)+
                Ok(())
            }
            fn keep(&self, acc: &mut Self::Acc, item: &mut Option<I>) {
                $(self.$i.keep(&mut acc.$i, item);)+
            }
            fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Result<Self::Out, EvalError> {
                Ok(($(self.$i.finish(acc.$i, key)?,)+))
            }
        }
    };
}
tuple_group_shape!(@shape A.0);
tuple_group_shape!(A.0, B.1);
tuple_group_shape!(A.0, B.1, C.2);
tuple_group_shape!(A.0, B.1, C.2, D.3);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4, F.5);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);

/// An in-memory member-keeping grouped projection is a deferred source for the next stage.
impl<S, Sh> LinqSource for Aggregated<S, Sh>
where
    S: MemSource,
    Sh: GroupShape<S::Entity, S::Item>,
    Sh::Out: Queryable,
{
    type Entity = Sh::Out;
    type Family = crate::exec::InMemory;
}

impl<S: MemSource, Sh> crate::FirstRow for Aggregated<S, Sh> where Self: LinqSource {}
impl<S, Sh> MemSource for Aggregated<S, Sh>
where
    S: MemSource,
    Sh: GroupShape<S::Entity, S::Item>,
    Sh::Out: Queryable,
{
    type Item = Sh::Out;
    const ORDER: OrderState = S::ORDER;
    fn validate_input(&self) -> Result<(), EvalError> {
        self.source.validate_input()?;
        self.plan.validate()
    }
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        self.eval_vec()
    }
}
