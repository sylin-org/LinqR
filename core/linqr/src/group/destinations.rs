use super::*;

// ============================================================================
// Destinations for member-retaining in-memory grouping (`Aggregated` and `Grouped`)
// ============================================================================

impl<S: MemSource, K: FromRow, I: QueryInput<S>> Grouped<S, K, I> {
    fn eval_vec(self) -> Result<Vec<(K, Vec<S::Item>)>, EvalError> {
        self.with_members().eval_vec()
    }

    /// Lazily materializes groups and their members in order of first appearance.
    pub fn all(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (K, Vec<S::Item>),
            Vec<(K, Vec<S::Item>)>,
            fn(Self) -> Result<Vec<(K, Vec<S::Item>)>, EvalError>,
            fn(Vec<(K, Vec<S::Item>)>) -> Vec<(K, Vec<S::Item>)>,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_vec, std::convert::identity))
    }

    /// Materializes groups and their members. Shorthand for `.all().run()`.
    #[allow(clippy::type_complexity)]
    pub fn run(self) -> Result<Vec<(K, Vec<S::Item>)>, EvalError> {
        self.all().run()
    }

    /// Lazily collects groups and their members into `Dest` (such as `Groups`, `HashMap`, or `BTreeMap`).
    pub fn collect<Dest: Collect<(K, Vec<S::Item>)>>(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (K, Vec<S::Item>),
            Dest,
            fn(Self) -> Result<Vec<(K, Vec<S::Item>)>, EvalError>,
            fn(Vec<(K, Vec<S::Item>)>) -> Dest,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_vec, Dest::from_vec))
    }
}

impl<K: GroupKey, I> Collect<(K, Vec<I>)> for Groups<K, I> {
    fn from_vec(entries: Vec<(K, Vec<I>)>) -> Self {
        let index = entries
            .iter()
            .enumerate()
            .map(|(at, (k, _))| (scalars(k), at))
            .collect();
        Groups { entries, index }
    }
}

impl<S: MemSource, O: Queryable, K: FromRow, I: QueryInput<S>> ProjectedGrouped<S, O, K, I> {
    fn eval_vec(self) -> Result<Vec<(K, Vec<O>)>, EvalError> {
        self.into_mem_grouped().eval_vec()
    }

    /// Lazily materializes groups and their projected members in order of first appearance.
    pub fn all(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (K, Vec<O>),
            Vec<(K, Vec<O>)>,
            fn(Self) -> Result<Vec<(K, Vec<O>)>, EvalError>,
            fn(Vec<(K, Vec<O>)>) -> Vec<(K, Vec<O>)>,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_vec, std::convert::identity))
    }

    /// Materializes groups and their projected members. Shorthand for `.all().run()`.
    #[allow(clippy::type_complexity)]
    pub fn run(self) -> Result<Vec<(K, Vec<O>)>, EvalError> {
        self.all().run()
    }

    /// Lazily collects groups and their projected members into `Dest`.
    pub fn collect<Dest: Collect<(K, Vec<O>)>>(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (K, Vec<O>),
            Dest,
            fn(Self) -> Result<Vec<(K, Vec<O>)>, EvalError>,
            fn(Vec<(K, Vec<O>)>) -> Dest,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_vec, Dest::from_vec))
    }
}

/// The lazy handle an in-memory group query returns from `.all()`.
type GroupRows<H, Row> = Exec<
    H,
    MemClosureOp<Row, Vec<Row>, fn(H) -> Result<Vec<Row>, EvalError>, fn(Vec<Row>) -> Vec<Row>>,
>;

/// Awaiting a group projection materializes its rows. Shorthand for `.all().await`.
impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>> IntoFuture for Aggregated<S, Sh> {
    type Output = <GroupRows<Self, Sh::Out> as IntoFuture>::Output;
    type IntoFuture = <GroupRows<Self, Sh::Out> as IntoFuture>::IntoFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.all().into_future()
    }
}

/// Awaiting a grouped query materializes its groups. Shorthand for `.all().await`.
impl<S: MemSource, K: FromRow, I: QueryInput<S>> IntoFuture for Grouped<S, K, I> {
    type Output = <GroupRows<Self, (K, Vec<S::Item>)> as IntoFuture>::Output;
    type IntoFuture = <GroupRows<Self, (K, Vec<S::Item>)> as IntoFuture>::IntoFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.all().into_future()
    }
}

/// Awaiting a projected grouped query materializes its groups. Shorthand for `.all().await`.
impl<S: MemSource, O: Queryable, K: FromRow, I: QueryInput<S>> IntoFuture
    for ProjectedGrouped<S, O, K, I>
{
    type Output = <GroupRows<Self, (K, Vec<O>)> as IntoFuture>::Output;
    type IntoFuture = <GroupRows<Self, (K, Vec<O>)> as IntoFuture>::IntoFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.all().into_future()
    }
}

fn scalars<K: GroupKey>(key: &K) -> Vec<Scalar> {
    let mut out = Vec::with_capacity(K::WIDTH);
    key.key_scalars(&mut out);
    out
}

// ============================================================================
// `Groups`: the grouped result
// ============================================================================

/// The groups of a query, in order of first appearance, with lookup by key.
pub struct Groups<K, M> {
    entries: Vec<(K, Vec<M>)>,
    index: HashMap<Vec<Scalar>, usize>,
}

impl<K, M> Groups<K, M> {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.entries.iter().map(|(k, _)| k)
    }

    pub fn iter(&self) -> GroupsIter<'_, K, M> {
        GroupsIter(self.entries.iter())
    }
}

impl<K: GroupKey, M> Groups<K, M> {
    pub fn get(&self, key: &K) -> Members<'_, M> {
        Members(
            self.index
                .get(&scalars(key))
                .map_or(&[], |&at| &self.entries[at].1),
        )
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(&scalars(key))
    }
}

pub struct GroupsIter<'g, K, M>(std::slice::Iter<'g, (K, Vec<M>)>);
impl<'g, K, M> Iterator for GroupsIter<'g, K, M> {
    type Item = (&'g K, Members<'g, M>);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, members)| (k, Members(members)))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}
impl<K, M> ExactSizeIterator for GroupsIter<'_, K, M> {}

impl<'g, K, M> IntoIterator for &'g Groups<K, M> {
    type Item = (&'g K, Members<'g, M>);
    type IntoIter = GroupsIter<'g, K, M>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<K, M> IntoIterator for Groups<K, M> {
    type Item = (K, Vec<M>);
    type IntoIter = std::vec::IntoIter<(K, Vec<M>)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

/// The members of one group: a slice, in the stream's order.
pub struct Members<'g, M>(&'g [M]);
impl<M> Clone for Members<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<M> Copy for Members<'_, M> {}
impl<'g, M> Members<'g, M> {
    pub fn as_slice(&self) -> &'g [M] {
        self.0
    }
}
impl<M> Deref for Members<'_, M> {
    type Target = [M];
    fn deref(&self) -> &[M] {
        self.0
    }
}
impl<'g, M> IntoIterator for Members<'g, M> {
    type Item = &'g M;
    type IntoIter = std::slice::Iter<'g, M>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
impl<T: Queryable> LinqSource for Members<'_, &T> {
    type Entity = T;
    type Family = crate::exec::InMemory;
}
impl<'a, T: Queryable> MemSource for Members<'_, &'a T> {
    type Item = &'a T;
    const ORDER: OrderState = OrderState::TotalOrder;
    fn exact_len(&self) -> Option<usize> {
        Some(self.0.len())
    }
    fn try_visit_until(
        self,
        mut visit: impl FnMut(&'a T) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        for &row in self.0 {
            if !visit(row)? {
                break;
            }
        }
        Ok(())
    }
    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, T>> {
        Some(crate::collections::prepared::Rows::Refs(self.0))
    }
    fn try_into_items(self) -> Result<Vec<&'a T>, EvalError> {
        Ok(self.0.to_vec())
    }
}
