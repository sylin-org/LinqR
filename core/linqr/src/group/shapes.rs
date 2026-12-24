use super::*;

// ============================================================================
// What a group projection is made of
// ============================================================================

/// The group a `.select(|g| ..)` closure receives.
pub struct Group<T: Queryable, K, S = ()> {
    /// The group's key.
    pub key: Key<K>,
    arena: RefCell<PlanArena>,
    _marker: PhantomData<fn() -> (T, S)>,
}

impl<T: Queryable, K, S> Group<T, K, S> {
    pub(crate) fn build<Sh: SlotKind>(plan: &mut Plan<T>, f: impl FnOnce(&Self) -> Sh) -> Sh {
        struct RestoreGroupArena<'a, T: Queryable, K, S> {
            dest: &'a mut PlanArena,
            group: Group<T, K, S>,
        }
        impl<T: Queryable, K, S> Drop for RestoreGroupArena<'_, T, K, S> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.group.arena.try_borrow_mut() {
                    *self.dest = std::mem::take(&mut *guard);
                }
            }
        }
        let arena = &mut plan.logical.data_mut().arena;
        let owner = BuilderId::new();
        let group = Self {
            key: Key(owner, PhantomData),
            arena: RefCell::new(std::mem::take(arena)),
            _marker: PhantomData,
        };
        let shape = {
            let guard = RestoreGroupArena { dest: arena, group };
            f(&guard.group)
        };
        if !shape.belongs_to(owner) {
            arena.refuse(CaptureError::ForeignCapture);
        }
        shape
    }

    fn lower<P: IntoSelect<T>, F: Fn(&T::Proxy) -> P>(&self, f: F) -> ExprId {
        let ids = P::lower(&mut self.arena.borrow_mut(), f);
        assert!(ids.len() == 1, "an aggregate takes one column expression");
        ids[0]
    }

    /// How many rows the group has.
    pub fn count(&self) -> Count {
        Count { owner: self.key.0 }
    }

    /// The sum of a numeric expression over the group. Null values are skipped; a group with
    /// nothing to add sums to zero. Overflow is an error.
    pub fn sum<P, F>(&self, f: F) -> Sum<<<P::Out as Measure>::Base as Summable>::Total>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&T::Proxy) -> P,
    {
        Sum {
            owner: self.key.0,
            measure: MeasureExpr::Expression(self.lower(f)),
            _value: PhantomData,
        }
    }

    /// The mean of a numeric expression over the group's non-null values, or `None` if there is
    /// none. Integers are averaged as `f64`.
    pub fn avg<P, F>(&self, f: F) -> Avg
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&T::Proxy) -> P,
    {
        Avg {
            owner: self.key.0,
            expr: self.lower(f),
        }
    }

    /// The smallest non-null value of an expression over the group, or `None` if there is none.
    pub fn min<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        F: Fn(&T::Proxy) -> P,
    {
        Extreme {
            owner: self.key.0,
            expr: self.lower(f),
            largest: false,
            _value: PhantomData,
        }
    }

    /// The largest non-null value of an expression over the group, or `None` if there is none.
    pub fn max<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        F: Fn(&T::Proxy) -> P,
    {
        Extreme {
            owner: self.key.0,
            expr: self.lower(f),
            largest: true,
            _value: PhantomData,
        }
    }
}

impl<T: Queryable, K, S: MemSource<Entity = T>> Group<T, K, S> {
    /// The group's members, in the stream's order: `&T` from a borrowed source, `T` from an
    /// owned one. Available on in-memory sources only; may appear once in a projection.
    pub fn rows(&self) -> Rows<S::Item> {
        Rows(self.key.0, PhantomData)
    }
}

/// A value an aggregate can be taken over: a column type, or `Option` of one.
pub trait Measure: ColumnType {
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

/// The type a sum is held in.
pub trait SumTotal: ColumnType + Copy {
    type Acc: Copy;
    const ZERO_ACC: Self::Acc;
    const KIND: ValueKind;
    fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc>;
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
    type Out: FromRow;
    #[doc(hidden)]
    fn push_slots(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        num_keys: usize,
        out: &mut Vec<GroupSlot>,
    );
}

/// Whole-query measure or tuple of measures lowerable into [`AggregateOp`]s for `.aggregate(..)`.
pub trait SummaryShape: SlotKind<Kind = PortableKind> {
    type Out: FromRow;
    #[doc(hidden)]
    fn push_ops(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut dyn FnMut(AggregateOp),
    );
}

/// One slot of an in-memory group projection, or a tuple of slots. `Acc` is the state kept per
/// group while rows are read; only `Rows` keeps the items themselves.
pub trait GroupShape<T: Queryable, I> {
    type Acc;
    type Out;
    fn init(&self) -> Self::Acc;
    fn observe(&self, acc: &mut Self::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError>;
    fn keep(&self, _acc: &mut Self::Acc, _item: &mut Option<I>) {}
    fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Result<Self::Out, EvalError>;
}

/// `g.key`.
pub struct Key<K>(BuilderId, PhantomData<fn() -> K>);
impl<K> Clone for Key<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Key<K> {}
impl<K> SlotKind for Key<K> {
    type Kind = PortableKind;
    fn belongs_to(&self, owner: BuilderId) -> bool { self.0 == owner }
}
impl<K: FromRow> PortableGroupShape for Key<K> {
    type Out = K;
    fn push_slots(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        num_keys: usize,
        out: &mut Vec<GroupSlot>,
    ) {
        for idx in 0..num_keys {
            out.push(GroupSlot::Key(idx));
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

// A measure has one lowering. A portable group simply stores its operation in a slot.
macro_rules! measure_slot {
    ($name:ident $(<$v:ident: $bound:ident>)?) => {
        impl$(<$v>)? SlotKind for $name$(<$v>)? {
            type Kind = PortableKind;
            fn belongs_to(&self, owner: BuilderId) -> bool { self.owner == owner }
        }
        impl$(<$v: $bound>)? PortableGroupShape for $name$(<$v>)? {
            type Out = <Self as SummaryShape>::Out;
            fn push_slots(
                &self,
                intern_field: &mut dyn FnMut(FieldId) -> ExprId,
                _num_keys: usize,
                out: &mut Vec<GroupSlot>,
            ) {
                self.push_ops(intern_field, &mut |op| out.push(GroupSlot::Aggregate(op)));
            }
        }
    };
}

/// `g.count()`.
pub struct Count {
    pub(super) owner: BuilderId,
}
measure_slot!(Count);
impl SummaryShape for Count {
    type Out = u64;
    fn push_ops(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut dyn FnMut(AggregateOp),
    ) {
        out(AggregateOp::Count);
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

/// `g.sum(..)`.
pub struct Sum<V> {
    pub(super) owner: BuilderId,
    pub(super) measure: MeasureExpr,
    pub(super) _value: PhantomData<fn() -> V>,
}
measure_slot!(Sum<V: SumTotal>);
impl<V: SumTotal> SummaryShape for Sum<V> {
    type Out = V;
    fn push_ops(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut dyn FnMut(AggregateOp),
    ) {
        let expr = match self.measure {
            MeasureExpr::SourceField(fid) => intern_field(fid),
            MeasureExpr::Expression(e) => e,
        };
        out(AggregateOp::Sum {
            expr,
            total: V::KIND,
        });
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
        let selected = match self.measure {
            MeasureExpr::SourceField(field) => row.field_scalar(field).finite()?,
            MeasureExpr::Expression(expr) => value(arena, expr, row)?,
        };
        self.observe_value(acc, selected)
    }
    fn finish(&self, acc: V::Acc, _key: &[Scalar]) -> Result<V, EvalError> {
        V::finish_acc(acc)
    }
}

/// `g.avg(..)`.
pub struct Avg {
    pub(super) owner: BuilderId,
    pub(super) expr: ExprId,
}
measure_slot!(Avg);
impl SummaryShape for Avg {
    type Out = Option<f64>;
    fn push_ops(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut dyn FnMut(AggregateOp),
    ) {
        out(AggregateOp::Avg { expr: self.expr });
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

/// `g.min(..)` and `g.max(..)`.
pub struct Extreme<V> {
    pub(super) owner: BuilderId,
    pub(super) expr: ExprId,
    pub(super) largest: bool,
    pub(super) _value: PhantomData<fn() -> V>,
}
measure_slot!(Extreme<V: ColumnType>);
impl<V: ColumnType> SummaryShape for Extreme<V> {
    type Out = Option<V>;
    fn push_ops(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut dyn FnMut(AggregateOp),
    ) {
        let op = if self.largest {
            AggregateOp::Max { expr: self.expr }
        } else {
            AggregateOp::Min { expr: self.expr }
        };
        out(op);
    }
}
impl<V> ObserveValue<Option<Scalar>> for Extreme<V> {
    #[inline]
    fn observe_value(&self, acc: &mut Option<Scalar>, v: Scalar) -> Result<(), EvalError> {
        if v == Scalar::Null {
            return Ok(());
        }
        let replace = match acc {
            None => true,
            Some(best) => {
                if self.largest {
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
impl<T: Queryable, I, V: ColumnType> GroupShape<T, I> for Extreme<V> {
    type Acc = Option<Scalar>;
    type Out = Option<V>;
    fn init(&self) -> Option<Scalar> {
        None
    }
    fn observe(&self, acc: &mut Option<Scalar>, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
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
    fn belongs_to(&self, owner: BuilderId) -> bool { self.0 == owner }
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
    fn belongs_to(&self, owner: BuilderId) -> bool { self.0.belongs_to(owner) }
}

macro_rules! tuple_group_shape {
    ($first:ident . $head:tt, $($rest:ident . $idx:tt),+) => {
        impl<$first: SlotKind, $($rest: SlotKind),+> SlotKind for ($first, $($rest,)+)
        where
            ($($rest,)+): SlotKind,
            $first::Kind: CombineGroupKind<<($($rest,)+) as SlotKind>::Kind>,
        {
            type Kind = <$first::Kind as CombineGroupKind<<($($rest,)+) as SlotKind>::Kind>>::Out;
            fn belongs_to(&self, owner: BuilderId) -> bool {
                self.$head.belongs_to(owner) $(&& self.$idx.belongs_to(owner))+
            }
        }
        tuple_group_shape!(@shape $first.$head, $($rest.$idx),+);
    };
    (@shape $($t:ident . $i:tt),+) => {
        impl<$($t: PortableGroupShape),+> PortableGroupShape for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn push_slots(
                &self,
                intern_field: &mut dyn FnMut(FieldId) -> ExprId,
                num_keys: usize,
                out: &mut Vec<GroupSlot>,
            ) {
                $(self.$i.push_slots(intern_field, num_keys, out);)+
            }
        }

        impl<$($t: SummaryShape),+> SummaryShape for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn push_ops(
                &self,
                intern_field: &mut dyn FnMut(FieldId) -> ExprId,
                out: &mut dyn FnMut(AggregateOp),
            ) {
                $(self.$i.push_ops(intern_field, out);)+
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

