use super::*;

// ============================================================================
// Internal multi-relation source wrapper over `StorageRelation<()>`
// ============================================================================

pub(super) struct TckTable<T: Queryable> {
    scope: Option<Plan<T>>,
}

impl<T: Queryable> TckTable<T> {
    pub(super) fn new() -> Self {
        Self { scope: None }
    }

    pub(super) fn scoped(scope: Plan<T>) -> Self {
        Self { scope: Some(scope) }
    }
}

impl<T: Queryable> Clone for TckTable<T> {
    fn clone(&self) -> Self {
        Self {
            scope: self.scope.clone(),
        }
    }
}

impl<T: Queryable> LinqSource for TckTable<T> {
    type Entity = T;
    type Family = linqr::SyncAdapter;
}

#[derive(Clone)]
pub(super) struct TckJoinBackend(pub(super) StorageRelation<()>);

impl JoinBackend for TckJoinBackend {
    type Family = linqr::SyncAdapter;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}

impl<T: Queryable> JoinSource for TckTable<T> {
    type Backend = TckJoinBackend;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        TckJoinBackend(StorageRelation::from_table::<T>((), self.scope.as_deref()).with_plan(&plan))
    }
}

impl<T: Queryable> JoinStart for TckTable<T> {}

#[derive(Clone)]
pub(super) struct TckRelated<T>(pub(super) StorageRelation<()>, std::marker::PhantomData<fn() -> T>);

impl<T: Queryable> LinqSource for TckRelated<T> {
    type Entity = T;
    type Family = linqr::SyncAdapter;
}

impl<T: Queryable> JoinSource for TckRelated<T> {
    type Backend = TckJoinBackend;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        TckJoinBackend(self.0.with_plan(&plan))
    }
}

impl<T: Queryable> JoinStart for TckRelated<T> {}

impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for TckJoinBackend {
    type Filtered = TckRelated<S::Entity>;
    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_rel = left.join_leaf(plan).0;
        TckRelated(
            left_rel.with_semi_join(right.0, on, presence),
            std::marker::PhantomData,
        )
    }
}

pub(super) fn map_tck_join_tree(tree: &JoinTree<TckJoinBackend>) -> JoinTree<StorageRelation<()>> {
    match tree {
        JoinTree::Source(b) => JoinTree::Source(b.0.clone()),
        JoinTree::Invalid(e) => JoinTree::Invalid(e.clone()),
        JoinTree::Filter(inner, expr) => {
            JoinTree::Filter(Box::new(map_tck_join_tree(inner)), expr.clone())
        }
        JoinTree::Inner {
            left,
            right,
            on,
            left_width,
        } => JoinTree::Inner {
            left: Box::new(map_tck_join_tree(left)),
            right: right.0.clone(),
            on: on.clone(),
            left_width: *left_width,
        },
        JoinTree::Left {
            left,
            right,
            on,
            left_width,
            right_width,
        } => JoinTree::Left {
            left: Box::new(map_tck_join_tree(left)),
            right: right.0.clone(),
            on: on.clone(),
            left_width: *left_width,
            right_width: *right_width,
        },
    }
}

