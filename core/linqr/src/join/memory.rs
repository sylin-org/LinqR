use super::*;

struct Rows<'a> {
    len: usize,
    read: Box<dyn Fn(usize, FieldId) -> Scalar + 'a>,
    refs: Vec<&'a dyn Any>,
}

#[doc(hidden)]
pub struct MemoryJoin<'a> {
    read: Box<dyn FnOnce() -> Result<Rows<'a>, EvalError> + 'a>,
    indexes: Option<&'a RelationshipIndexes>,
}

type RelationshipIndex = Arc<HashSet<Scalar>>;
type RelationshipIndexes = Mutex<HashMap<FieldId, RelationshipIndex>>;

/// An immutable in-memory right input with lazily built relationship key indexes.
pub struct Indexed<S> {
    source: S,
    indexes: RelationshipIndexes,
}

/// Reuse right-side key indexes across relationship filters.
pub trait IndexRelationships: MemSource + Copy {
    /// Retain a shared view of the source. Its row values must stay fixed while indexed.
    fn indexed(self) -> Indexed<Self> {
        Indexed {
            source: self,
            indexes: Mutex::default(),
        }
    }
}

impl<S: MemSource + Copy> IndexRelationships for S {}

impl<S: MemSource> LinqSource for &Indexed<S> {
    type Entity = S::Entity;
    type Family = InMemory;
}

impl<S: MemSource> crate::FirstRow for &Indexed<S> {}

impl<'a, S: MemSource + Copy + 'a> JoinSource for &'a Indexed<S> {
    type Backend = MemoryJoin<'a>;

    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        let unmodified = plan.is_empty_plan();
        let mut leaf = memory_leaf(self.source, plan);
        if unmodified {
            leaf.indexes = Some(&self.indexes);
        }
        leaf
    }
}

impl MemoryJoin<'_> {
    fn keys(self, field: FieldId) -> Result<RelationshipIndex, EvalError> {
        let build = || {
            let rows = (self.read)()?;
            let mut keys = HashSet::new();
            for i in 0..rows.len {
                let key = (rows.read)(i, field).checked()?;
                if key != Scalar::Null {
                    keys.insert(key);
                }
            }
            Ok(Arc::new(keys))
        };
        if let Some(indexes) = self.indexes {
            let mut indexes = indexes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(index) = indexes.get(&field) {
                return Ok(Arc::clone(index));
            }
            let index = build()?;
            indexes.insert(field, Arc::clone(&index));
            Ok(index)
        } else {
            build()
        }
    }
}

impl<'a, E: crate::collections::VecElement + 'a> JoinSource for &'a Vec<E> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable> JoinSource for &'a VecDeque<T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable> JoinSource for &'a [T] {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable, const N: usize> JoinSource for &'a [T; N] {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable> JoinSource for &'a BTreeSet<T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable, H> JoinSource for &'a HashSet<T, H> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, K, T: Queryable> JoinSource for &'a BTreeMap<K, T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, K, T: Queryable, H> JoinSource for &'a HashMap<K, T, H> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, S: MemSource + JoinSource<Backend = MemoryJoin<'a>> + 'a> JoinSource
    for crate::scoped::OwnedScoped<S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        let (inner, scope) = self.0.into_scoped_parts();
        inner.join_leaf(crate::scoped::prepend_scope_logical(&scope, &plan))
    }
}
impl<'a, S: MemSource + JoinSource<Backend = MemoryJoin<'a>> + Clone + 'a> JoinSource
    for &crate::scoped::Scoped<S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        crate::scoped::OwnedScoped(self.clone()).join_leaf(plan)
    }
}

fn memory_leaf<'a, S: MemSource + 'a>(source: S, plan: LogicalPlan<S::Entity>) -> MemoryJoin<'a>
where
    S::Item: 'a,
{
    use crate::collections::MemItem;
    let read = Box::new(move || {
        if plan.has_group() {
            // A qualified right branch projects just the matching group keys.
            let key_fields: Vec<FieldId> = plan
                .stages()
                .iter()
                .rev()
                .find_map(|stage| match stage {
                    LogicalStage::Group(spec) => Some(
                        spec.keys
                            .iter()
                            .map(|&k| match plan.arena().node(k) {
                                ExprNode::Field(f) => *f,
                                _ => unreachable!("qualified join group key must be a field"),
                            })
                            .collect(),
                    ),
                    _ => None,
                })
                .unwrap_or_default();
            let keys = crate::collections::try_eval_grouped_scalars(source, &plan)?;
            return Ok(Rows {
                len: keys.len(),
                read: Box::new(move |i, field| {
                    let pos = key_fields
                        .iter()
                        .position(|&f| f == field)
                        .expect("qualified join key field");
                    keys[i][pos].clone()
                }),
                refs: Vec::new(),
            });
        }
        let items = try_run(source, &plan)?;
        let refs: Vec<&'a dyn Any> = items.iter().filter_map(|it| it.borrowed_any()).collect();
        Ok(Rows {
            len: items.len(),
            read: Box::new(move |i, field| items[i].borrow().field_scalar(field)),
            refs,
        })
    });
    MemoryJoin {
        read,
        indexes: None,
    }
}

#[doc(hidden)]
pub struct MemoryRelated<'a, S: MemSource> {
    left: S,
    plan: LogicalPlan<S::Entity>,
    right: MemoryJoin<'a>,
    on: Result<JoinExpression, EvalError>,
    presence: bool,
}

impl<'a, S: JoinSource<Backend = MemoryJoin<'a>> + MemSource> RelationshipBackend<S>
    for MemoryJoin<'a>
{
    type Filtered = MemoryRelated<'a, S>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        MemoryRelated {
            left,
            plan,
            right,
            on,
            presence,
        }
    }
}

impl<S: MemSource> LinqSource for MemoryRelated<'_, S> {
    type Entity = S::Entity;
    type Family = InMemory;
}

impl<S: MemSource> crate::FirstRow for MemoryRelated<'_, S> {}

impl<'a, S: MemSource + 'a> JoinSource for MemoryRelated<'a, S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}

impl<'a, S: MemSource + 'a> JoinStart for MemoryRelated<'a, S>
where
    S::Entity: Field<Leaf = NotAColumn>,
    S::Item: 'a,
{
}

impl<S: MemSource> MemSource for MemoryRelated<'_, S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let on = self.on?;
        let left_width = S::Entity::LEAVES;
        let (pairs, residual) = on.split_semi_join_predicate(left_width)?;
        let has_float_key = pairs
            .iter()
            .any(|&(lk, _)| matches!(on.schema.col(lk).ty, ColType::F64));
        if pairs.is_empty() || has_float_key {
            let rows = (self.right.read)()?;
            let left = try_run(self.left, &self.plan)?;
            let mut selected = Vec::new();
            for item in left {
                let read_left = |field| item.borrow().field_scalar(field);
                let mut matched = false;
                for i in 0..rows.len {
                    let read_right = |field| (rows.read)(i, field);
                    let row = |field| read_pair(&read_left, &read_right, left_width, field);
                    if on.matches(&|f| FieldValue::owned(row(f)))? {
                        matched = true;
                        break;
                    }
                }
                if matched == self.presence {
                    selected.push(item);
                }
            }
            return Ok(selected);
        }
        if let Some(residual) = residual {
            let rows = (self.right.read)()?;
            let mut buckets: HashMap<Vec<Scalar>, Vec<usize>> = HashMap::new();
            for i in 0..rows.len {
                let mut key = Vec::with_capacity(pairs.len());
                let mut has_null = false;
                for &(_, rk) in &pairs {
                    let s = (rows.read)(i, rk).checked()?;
                    has_null |= s == Scalar::Null;
                    key.push(s);
                }
                if !has_null {
                    buckets.entry(key).or_default().push(i);
                }
            }
            let left = try_run(self.left, &self.plan)?;
            let mut selected = Vec::new();
            let mut key = Vec::with_capacity(pairs.len());
            for item in left {
                key.clear();
                let mut has_null = false;
                for &(lk, _) in &pairs {
                    let s = item.borrow().field_scalar(lk).checked()?;
                    has_null |= s == Scalar::Null;
                    key.push(s);
                }
                let mut matched = false;
                if !has_null && let Some(candidates) = buckets.get(&key) {
                    let read_left = |field| item.borrow().field_scalar(field);
                    for &i in candidates {
                        let read_right = |field| (rows.read)(i, field);
                        let row = |field| read_pair(&read_left, &read_right, left_width, field);
                        if residual.matches(&|f| FieldValue::owned(row(f)))? {
                            matched = true;
                            break;
                        }
                    }
                }
                if matched == self.presence {
                    selected.push(item);
                }
            }
            return Ok(selected);
        }
        if pairs.len() == 1 {
            let (left_key, right_key) = pairs[0];
            let keys = self.right.keys(right_key)?;
            let mut selected = Vec::new();
            crate::collections::visit_selected(self.left, &self.plan, |item| {
                let key = item.borrow().field_scalar(left_key).checked()?;
                if keys.contains(&key) == self.presence {
                    selected.push(item);
                }
                Ok(())
            })?;
            return Ok(selected);
        }
        let rows = (self.right.read)()?;
        let mut keys: HashSet<Vec<Scalar>> = HashSet::new();
        for i in 0..rows.len {
            let mut key = Vec::with_capacity(pairs.len());
            let mut has_null = false;
            for &(_, rk) in &pairs {
                let s = (rows.read)(i, rk).checked()?;
                has_null |= s == Scalar::Null;
                key.push(s);
            }
            if !has_null {
                keys.insert(key);
            }
        }
        let mut selected = Vec::new();
        crate::collections::visit_selected(self.left, &self.plan, |item| {
            let mut key = Vec::with_capacity(pairs.len());
            let mut has_null = false;
            for &(lk, _) in &pairs {
                let s = item.borrow().field_scalar(lk).checked()?;
                has_null |= s == Scalar::Null;
                key.push(s);
            }
            let matched = !has_null && keys.contains(&key);
            if matched == self.presence {
                selected.push(item);
            }
            Ok(())
        })?;
        Ok(selected)
    }
}

impl<Shape: Queryable> MemSource for JoinedSource<MemoryJoin<'_>, Shape> {
    type Item = Shape;
    const ORDER: OrderState = OrderState::TotalOrder;

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let mut out = Vec::new();
        self.tree.visit(&mut |row| {
            let mut scalars = (0..Shape::LEAVES).map(|i| row(FieldId(i as u16)));
            let item = Shape::try_from_row(&mut scalars)?;
            out.push(item);
            Ok(())
        })?;
        Ok(out)
    }
}

impl<'a, P0: BindInput<H0>, P1: BindInput<H1>, H0, H1, A: Queryable, B: Queryable>
    Joined<MemoryJoin<'a>, Pair<A, B>, 2, (Branch<A, P0, false>, Branch<B, P1, false>), (H0, H1)>
where
    P0::Source: JoinSource<Entity = A, Backend = MemoryJoin<'a>>,
    P1::Source: JoinSource<Entity = B, Backend = MemoryJoin<'a>>,
{
    fn eval_pairs(self) -> Result<Vec<(&'a A, &'a B)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin(
                    "left join source does not lend borrowed references",
                ))?;
            let b = refs
                .get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin(
                    "right join source does not lend borrowed references",
                ))?;
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes zero-copy borrowed entity reference pairs `(&A, &B)` without cloning rows.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn pairs(self) -> Result<Vec<(&'a A, &'a B)>, EvalError> {
        self.eval_pairs()
    }
}

impl<'a, P0: BindInput<H0>, P1: BindInput<H1>, H0, H1, A: Queryable, B: Queryable + OptionalField>
    Joined<
        MemoryJoin<'a>,
        Pair<A, NullableRow<B>>,
        2,
        (Branch<A, P0, false>, Branch<B, P1, true>),
        (H0, H1),
    >
where
    B::OptProxy: QProxy,
    P0::Source: JoinSource<Entity = A, Backend = MemoryJoin<'a>>,
    P1::Source: JoinSource<Entity = B, Backend = MemoryJoin<'a>>,
{
    fn eval_pairs(self) -> Result<Vec<(&'a A, Option<&'a B>)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin(
                    "left join source does not lend borrowed references",
                ))?;
            let slot1 = refs.get(1).ok_or(EvalError::UnsupportedJoin(
                "right join source does not lend borrowed references",
            ))?;
            let b = if let Some(b) = slot1.downcast_ref::<B>() {
                Some(b)
            } else if slot1.is::<Absent>() {
                None
            } else {
                return Err(EvalError::UnsupportedJoin(
                    "right join source does not lend borrowed references",
                ));
            };
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes zero-copy borrowed entity reference pairs `(&A, Option<&B>)` for a `left_join`.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn pairs(self) -> Result<Vec<(&'a A, Option<&'a B>)>, EvalError> {
        self.eval_pairs()
    }
}

impl<'a, Ps: JoinLeaves<H, Backend = MemoryJoin<'a>>, H, A: Queryable, B: Queryable, C: Queryable>
    Joined<MemoryJoin<'a>, Pair<Pair<A, B>, C>, 3, Ps, H>
{
    fn eval_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin("join input 0 is not borrowed"))?;
            let b = refs
                .get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin("join input 1 is not borrowed"))?;
            let c = refs
                .get(2)
                .and_then(|slot| slot.downcast_ref::<C>())
                .ok_or(EvalError::UnsupportedJoin("join input 2 is not borrowed"))?;
            out.push((a, b, c));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes all matching 3-way joined rows as borrowed entity triples.
    pub fn tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError> {
        self.eval_tuples()
    }
}

impl<
    'a,
    Ps: JoinLeaves<H, Backend = MemoryJoin<'a>>,
    H,
    A: Queryable,
    B: Queryable,
    C: Queryable,
    D: Queryable,
> Joined<MemoryJoin<'a>, Pair<Pair<Pair<A, B>, C>, D>, 4, Ps, H>
{
    fn eval_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C, &'a D)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin("join input 0 is not borrowed"))?;
            let b = refs
                .get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin("join input 1 is not borrowed"))?;
            let c = refs
                .get(2)
                .and_then(|slot| slot.downcast_ref::<C>())
                .ok_or(EvalError::UnsupportedJoin("join input 2 is not borrowed"))?;
            let d = refs
                .get(3)
                .and_then(|slot| slot.downcast_ref::<D>())
                .ok_or(EvalError::UnsupportedJoin("join input 3 is not borrowed"))?;
            out.push((a, b, c, d));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes all matching 4-way joined rows as borrowed entity 4-tuples.
    pub fn tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C, &'a D)>, EvalError> {
        self.eval_tuples()
    }
}

impl JoinBackend for MemoryJoin<'_> {
    type Family = InMemory;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}
type Visit<'a> = dyn FnMut(&dyn Fn(FieldId) -> Scalar) -> Result<(), EvalError> + 'a;
type VisitRefs<'r, 'a> =
    dyn FnMut(&dyn Fn(FieldId) -> Scalar, &[&'r dyn Any]) -> Result<(), EvalError> + 'a;

struct Absent;

fn visit_join_step<'r>(
    left: JoinTree<MemoryJoin<'r>>,
    right: MemoryJoin<'r>,
    on: JoinExpression,
    left_width: usize,
    pad_right_width: Option<usize>,
    pass: &mut VisitRefs<'r, '_>,
) -> Result<(), EvalError> {
    let (pairs, residual) = on.split_semi_join_predicate(left_width)?;
    let rows = (right.read)()?;
    let mut combined: Vec<&'r dyn Any> = Vec::with_capacity(4);
    let emit_unmatched = |left: &dyn Fn(FieldId) -> Scalar,
                          left_refs: &[&'r dyn Any],
                          combined: &mut Vec<&'r dyn Any>,
                          pass: &mut VisitRefs<'r, '_>|
     -> Result<(), EvalError> {
        if let Some(right_width) = pad_right_width {
            combined.clear();
            combined.extend_from_slice(left_refs);
            combined.push(&Absent as &'r dyn Any);
            pass(
                &|field| {
                    let idx = usize::from(field.0);
                    if idx < left_width {
                        left(field)
                    } else {
                        debug_assert!(idx < left_width + right_width);
                        Scalar::Null
                    }
                },
                combined,
            )?;
        }
        Ok(())
    };

    // Keep row offsets in input order so a multi-match bucket expands stably.
    // Pure non-equijoins or float keys are evaluated by the reference loop in encounter order.
    if pairs.is_empty()
        || pairs
            .iter()
            .any(|&(lk, _)| matches!(on.schema.col(lk).ty, ColType::F64))
    {
        return left.visit_with_refs(&mut |left, left_refs| {
            let mut matched = false;
            for i in 0..rows.len {
                let right = |field| (rows.read)(i, field);
                let row = |field| read_pair(left, &right, left_width, field);
                if on.matches(&|f| FieldValue::owned(row(f)))? {
                    matched = true;
                    combined.clear();
                    combined.extend_from_slice(left_refs);
                    if let Some(&r_ref) = rows.refs.get(i) {
                        combined.push(r_ref);
                    }
                    pass(&row, &combined)?;
                }
            }
            if !matched {
                emit_unmatched(left, left_refs, &mut combined, pass)?;
            }
            Ok(())
        });
    }

    if pairs.len() == 1 {
        let (left_key, right_key) = pairs[0];
        let mut index: HashMap<Scalar, Vec<usize>> = HashMap::new();
        for i in 0..rows.len {
            let key = (rows.read)(i, right_key).checked()?;
            if key != Scalar::Null {
                index.entry(key).or_default().push(i);
            }
        }
        return left.visit_with_refs(&mut |left, left_refs| {
            let lkey = left(left_key).checked()?;
            let mut matched = false;
            if lkey != Scalar::Null
                && let Some(matches) = index.get(&lkey)
            {
                for &i in matches {
                    let right = |field| (rows.read)(i, field);
                    let row = |field| read_pair(left, &right, left_width, field);
                    if let Some(res) = &residual
                        && !res.matches(&|f| FieldValue::owned(row(f)))?
                    {
                        continue;
                    }
                    matched = true;
                    combined.clear();
                    combined.extend_from_slice(left_refs);
                    if let Some(&r_ref) = rows.refs.get(i) {
                        combined.push(r_ref);
                    }
                    pass(&row, &combined)?;
                }
            }
            if !matched {
                emit_unmatched(left, left_refs, &mut combined, pass)?;
            }
            Ok(())
        });
    }

    let mut index: HashMap<Vec<Scalar>, Vec<usize>> = HashMap::new();
    for i in 0..rows.len {
        let mut key = Vec::with_capacity(pairs.len());
        let mut has_null = false;
        for &(_, rk) in &pairs {
            let s = (rows.read)(i, rk).checked()?;
            has_null |= s == Scalar::Null;
            key.push(s);
        }
        if !has_null {
            index.entry(key).or_default().push(i);
        }
    }
    left.visit_with_refs(&mut |left, left_refs| {
        let mut key = Vec::with_capacity(pairs.len());
        let mut has_null = false;
        for &(lk, _) in &pairs {
            let s = left(lk).checked()?;
            has_null |= s == Scalar::Null;
            key.push(s);
        }
        let mut matched = false;
        if !has_null && let Some(matches) = index.get(&key) {
            for &i in matches {
                let right = |field| (rows.read)(i, field);
                let row = |field| read_pair(left, &right, left_width, field);
                if let Some(res) = &residual
                    && !res.matches(&|f| FieldValue::owned(row(f)))?
                {
                    continue;
                }
                matched = true;
                combined.clear();
                combined.extend_from_slice(left_refs);
                if let Some(&r_ref) = rows.refs.get(i) {
                    combined.push(r_ref);
                }
                pass(&row, &combined)?;
            }
        }
        if !matched {
            emit_unmatched(left, left_refs, &mut combined, pass)?;
        }
        Ok(())
    })
}

impl<'r> JoinTree<MemoryJoin<'r>> {
    fn visit(self, pass: &mut Visit<'_>) -> Result<(), EvalError> {
        self.visit_with_refs(&mut |row, _refs| pass(row))
    }

    fn visit_with_refs(self, pass: &mut VisitRefs<'r, '_>) -> Result<(), EvalError> {
        match self {
            Self::Invalid(error) => Err(error),
            Self::Source(MemoryJoin { read: rows, .. }) => {
                let rows = rows()?;
                for i in 0..rows.len {
                    let slice = rows.refs.get(i..=i).unwrap_or(&[]);
                    pass(&|field| (rows.read)(i, field), slice)?;
                }
                Ok(())
            }
            Self::Filter(input, condition) => input.visit_with_refs(&mut |row, refs| {
                if condition.matches(&|f| FieldValue::owned(row(f)))? {
                    pass(row, refs)?;
                }
                Ok(())
            }),
            Self::Inner {
                left,
                right,
                on,
                left_width,
            } => visit_join_step(*left, right, on, left_width, None, pass),
            Self::Left {
                left,
                right,
                on,
                left_width,
                right_width,
            } => visit_join_step(*left, right, on, left_width, Some(right_width), pass),
        }
    }
}

fn read_pair(
    left: &dyn Fn(FieldId) -> Scalar,
    right: &dyn Fn(FieldId) -> Scalar,
    width: usize,
    field: FieldId,
) -> Scalar {
    if usize::from(field.0) < width {
        left(field)
    } else {
        right(FieldId(field.0 - width as u16))
    }
}
