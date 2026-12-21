use linqr::join::{JoinBackend, JoinSource, JoinStart, JoinTree, JoinedSource};
use linqr::prelude::*;
use linqr::query::LinqSource;

#[derive(Queryable)]
struct Order {
    id: u64,
    tier_id: u64,
}

#[derive(Queryable)]
struct Tier {
    id: u64,
    name: String,
}

struct ForeignBackend;
impl JoinBackend for ForeignBackend {
    type Family = linqr::SyncAdapter;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;
    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}

struct ForeignTable<T>(std::marker::PhantomData<T>);
impl<T: Queryable> LinqSource for ForeignTable<T> {
    type Entity = T;
    type Family = linqr::SyncAdapter;
}
impl<T: Queryable> JoinSource for ForeignTable<T> {
    type Backend = ForeignBackend;
    fn join_leaf(self, _plan: linqr::ir::LogicalPlan<T>) -> Self::Backend {
        ForeignBackend
    }
}
impl<T: Queryable> JoinStart for ForeignTable<T> {}

fn main() {
    let remote: ForeignTable<Order> = ForeignTable(std::marker::PhantomData);
    let local: Vec<Tier> = Vec::new();
    let _ = remote.inner_join(&local, |o, t| o.tier_id == t.id);
}
