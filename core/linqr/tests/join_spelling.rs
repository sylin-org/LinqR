//! Feasibility experiment for the join spelling in the v0.3 design. Only this test
//! defines the join methods. The entities, generated proxies, expression recorder,
//! checked arithmetic and Vec executor come from LinqR.
use linqr::prelude::{CollectionResults, EvalError, Plan, Query, Queryable, Val};
use linqr::query::LinqSource;

#[derive(Queryable, PartialEq)]
enum Status {
    Paid,
    Pending,
}

#[derive(Queryable)]
struct Order {
    id: i64,
    status: Status,
}

#[derive(Queryable)]
struct Item {
    order_id: i64,
    item_value: i64,
    item_count: i64,
}

// Each nested occurrence has its own field range, including the two Order rows
// in a self-join. These derived fixtures stand in for a future multi-source IR.
#[derive(Queryable)]
struct OrderItem {
    order: Order,
    item: Item,
}

#[derive(Queryable)]
struct OrderPair {
    first: Order,
    second: Order,
}

trait PairWith<R: Queryable>: Queryable {
    type Pair: linqr::entity::ConcolicEntity;
    fn pair(&self, right: &R) -> Self::Pair;
    fn bindings(p: &<Self::Pair as Queryable>::Proxy) -> (&Self::Proxy, &R::Proxy);
}

impl PairWith<Item> for Order {
    type Pair = OrderItem;
    fn pair(&self, right: &Item) -> OrderItem {
        OrderItem {
            order: self.duplicate(),
            item: right.duplicate(),
        }
    }
    fn bindings(p: &OrderItemProxy) -> (&OrderProxy, &ItemProxy) {
        (&p.order, &p.item)
    }
}

impl PairWith<Order> for Order {
    type Pair = OrderPair;
    fn pair(&self, right: &Order) -> OrderPair {
        OrderPair {
            first: self.duplicate(),
            second: right.duplicate(),
        }
    }
    fn bindings(p: &OrderPairProxy) -> (&OrderProxy, &OrderProxy) {
        (&p.first, &p.second)
    }
}

impl PairWith<Order> for Item {
    type Pair = OrderItem;
    fn pair(&self, order: &Order) -> OrderItem {
        order.pair(self)
    }
    fn bindings(p: &OrderItemProxy) -> (&ItemProxy, &OrderProxy) {
        (&p.item, &p.order)
    }
}

struct Relationship<'a, LeftProxy, Right: Queryable> {
    rows: &'a [Right],
    predicate: fn(&LeftProxy, &Right::Proxy) -> bool,
}

impl<P, R: Queryable> Copy for Relationship<'_, P, R> {}
impl<P, R: Queryable> Clone for Relationship<'_, P, R> {
    fn clone(&self) -> Self {
        *self
    }
}

// Keeping the left proxy in the expected descriptor type lets the call to join
// supply it to the closure at on(). The fn pointer provides a coercion site.
trait WithRelationship<R: Queryable> {
    fn on<P>(&self, predicate: fn(&P, &R::Proxy) -> bool) -> Relationship<'_, P, R>;
}

impl<R: Queryable> WithRelationship<R> for [R] {
    fn on<P>(&self, predicate: fn(&P, &R::Proxy) -> bool) -> Relationship<'_, P, R> {
        Relationship {
            rows: self,
            predicate,
        }
    }
}

struct Joined<'a, Left, L: PairWith<R>, R: Queryable> {
    left: Left,
    right: &'a [R],
    relationship: Plan<L::Pair>,
}

trait Join<L: Queryable>: Sized {
    fn join<R: Queryable>(self, rel: Relationship<'_, L::Proxy, R>) -> Joined<'_, Self, L, R>
    where
        L: PairWith<R>,
    {
        self.join_on(rel.rows, rel.predicate)
    }

    // A syntax-aware frontend can lower an inline descriptor to this call.
    // Keeping the closure next to the known left receiver supports captured values.
    fn join_on<'a, R, F>(self, rows: &'a [R], predicate: F) -> Joined<'a, Self, L, R>
    where
        L: PairWith<R>,
        R: Queryable,
        F: Fn(&L::Proxy, &R::Proxy) -> bool,
    {
        let relationship = L::Pair::plan().query(|pair| {
            let (left, right) = L::bindings(pair);
            predicate(left, right)
        });
        Joined {
            left: self,
            right: rows,
            relationship,
        }
    }
}

impl<S, L> Join<L> for Query<S, L, ()>
where
    L: Queryable,
    S: LinqSource<Entity = L>,
{
}

impl<Left, L, R> Joined<'_, Left, L, R>
where
    L: PairWith<R>,
    R: Queryable,
{
    fn sum<'a>(self, selector: impl Fn(&L::Proxy, &R::Proxy) -> Val<i64>) -> Result<i64, EvalError>
    where
        Left: CollectionResults<Item = &'a L>,
    {
        // Materialize candidates only in this test oracle, at the terminal. Use
        // LinqR's captured filter and sum to test binding, cardinality and overflow.
        let mut pairs = Vec::new();
        for left in self.left.to_vec()? {
            pairs.extend(self.right.iter().map(|right| left.pair(right)));
        }
        pairs.as_slice().apply(&self.relationship).sum(|pair| {
            let (left, right) = L::bindings(pair);
            selector(left, right)
        })
    }
}

fn inputs() -> (Vec<Order>, Vec<Item>) {
    (
        vec![
            Order {
                id: 1,
                status: Status::Paid,
            },
            Order {
                id: 2,
                status: Status::Pending,
            },
            Order {
                id: 3,
                status: Status::Paid,
            },
        ],
        vec![
            Item {
                order_id: 1,
                item_value: 10,
                item_count: 2,
            },
            Item {
                order_id: 1,
                item_value: 5,
                item_count: 3,
            },
            Item {
                order_id: 2,
                item_value: 100,
                item_count: 1,
            },
            Item {
                order_id: 99,
                item_value: 50,
                item_count: 1,
            },
        ],
    )
}

#[test]
fn exact_single_join_uses_real_proxies_and_checks_the_product() {
    fn total(orders: &Vec<Order>, items: &Vec<Item>) -> Result<i64, EvalError> {
        orders
            .query(|o| o.status == Status::Paid)
            .join(items.on(|o, i| o.id == i.order_id))
            .sum(|_, i| i.item_value * i.item_count)
    }
    let (orders, mut items) = inputs();
    assert_eq!(total(&orders, &items), Ok(35));
    items.push(items[0].duplicate());
    assert_eq!(total(&orders, &items), Ok(55));
    items[0].item_value = i64::MAX;
    assert_eq!(total(&orders, &items), Err(EvalError::ArithmeticOverflow));
    assert_eq!(total(&orders, &vec![]), Ok(0));
}

#[test]
fn a_saved_descriptor_and_self_join_keep_distinct_field_occurrences() {
    let (orders, items) = inputs();
    let order_items = items.on(|o: &OrderProxy, i| o.id == i.order_id);
    assert_eq!(
        orders
            .query(|o| o.status == Status::Paid)
            .join(order_items)
            .sum(|o, i| o.id * i.item_count),
        Ok(5)
    );
    assert_eq!(
        orders
            .query(|o| o.status == Status::Pending)
            .join(order_items)
            .sum(|o, i| o.id * i.item_count),
        Ok(2)
    );

    let result = orders
        .query(|o| o.status == Status::Paid)
        .join(orders.on(|a, b| a.id < b.id))
        .sum(|a, b| a.id * b.id);
    // Pairs (1, 2) and (1, 3) contribute. Order 3 has no match.
    assert_eq!(result, Ok(5));

    // The same Order source can infer an Item on its left, with no source metadata.
    let from_items = items
        .query(|i| i.item_count > 1)
        .join(orders.on(|i, o| o.id == i.order_id))
        .sum(|i, o| i.item_value * o.id);
    assert_eq!(from_items, Ok(15));
}

#[test]
fn known_left_context_accepts_a_parameterized_relationship() {
    // Stand-in for a syntax-aware frontend. This local macro covers exactly one
    // grammar production; it leaves the original capturing closure intact.
    macro_rules! scoped {
        ($left:ident.query($filter:expr).join($right:ident.on($on:expr)).sum($measure:expr)) => {
            $left.query($filter).join_on(&$right, $on).sum($measure)
        };
    }
    let (orders, items) = inputs();
    for (minimum, expected) in [(5, 35), (10, 20), (11, 0)] {
        let total = scoped!(orders
            .query(|o| o.status == Status::Paid)
            .join(items.on(|o, i| o.id == i.order_id && i.item_value >= minimum))
            .sum(|_, i| i.item_value * i.item_count));
        assert_eq!(total, Ok(expected));
    }
}

// A separate spelling experiment. Borrow the closure long enough to capture its
// values. The resulting descriptor owns a plan, so it can outlive the closure.
mod borrowed_predicate {
    use super::{inputs, Item, ItemProxy, Joined, Order, OrderProxy, PairWith, Status};
    use linqr::prelude::{LinqSource, Plan, Query, Queryable};

    // Supply the reverse mapping for the two derives in this experiment. Exposing P directly
    // in the callable's signature lets Rust infer the closure arguments at the coercion site.
    trait RowProxy: Sized {
        type Row: Queryable<Proxy = Self>;
    }
    impl RowProxy for OrderProxy {
        type Row = Order;
    }
    impl RowProxy for ItemProxy {
        type Row = Item;
    }

    struct Bound<'a, P: RowProxy, R: Queryable>
    where
        P::Row: PairWith<R>,
    {
        rows: &'a [R],
        plan: Plan<<P::Row as PairWith<R>>::Pair>,
    }

    trait On<R: Queryable> {
        fn on<P: RowProxy>(&self, f: &dyn Fn(&P, &R::Proxy) -> bool) -> Bound<'_, P, R>
        where
            P::Row: PairWith<R>;
    }
    impl<R: Queryable> On<R> for [R] {
        fn on<P: RowProxy>(&self, f: &dyn Fn(&P, &R::Proxy) -> bool) -> Bound<'_, P, R>
        where
            P::Row: PairWith<R>,
        {
            let plan = <P::Row as PairWith<R>>::Pair::plan().query(|pair| {
                let (left, right) = P::Row::bindings(pair);
                f(left, right)
            });
            Bound { rows: self, plan }
        }
    }

    trait Attach<L: Queryable>: Sized {
        fn join<R: Queryable>(self, rel: Bound<'_, L::Proxy, R>) -> Joined<'_, Self, L, R>
        where
            L: PairWith<R>,
            L::Proxy: RowProxy<Row = L>,
        {
            Joined {
                left: self,
                right: rel.rows,
                relationship: rel.plan,
            }
        }
    }
    impl<L: Queryable, S: LinqSource<Entity = L>> Attach<L> for Query<S, L, ()> {}

    #[test]
    fn an_ampersand_preserves_capture_syntax_and_snapshots_values() {
        let (orders, items) = inputs();
        let mut minimum = 10;
        let saved = items.on(&|o: &OrderProxy, i| o.id == i.order_id && i.item_value >= minimum);
        minimum = 5;
        let fresh = orders
            .query(|o| o.status == Status::Paid)
            .join(items.on(&|o, i| o.id == i.order_id && i.item_value >= minimum))
            .sum(|_, i| i.item_value * i.item_count);
        assert_eq!(fresh, Ok(35));
        assert_eq!(
            orders
                .query(|o| o.status == Status::Paid)
                .join(saved)
                .sum(|_, i| i.item_value * i.item_count),
            Ok(20)
        );
    }
}
