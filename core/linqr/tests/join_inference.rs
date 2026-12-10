//! Compile-time experiments for the join proposal, using LinqR's generated proxies.
//! These types carry only the information rustc needs. They do not execute a join.
//! Each receiver offers one concrete argument shape so its expected predicate
//! signature can reach the closure at the inner `.on(...)` call.

use linqr::prelude::{LinqSource, Queryable, Val};
use linqr::Query;
use std::marker::PhantomData;

#[derive(Queryable)]
struct Order {
    id: i64,
    customer_id: i64,
    paid: bool,
}
#[derive(Queryable)]
struct Item {
    order_id: i64,
    product_id: i64,
    price: i64,
    quantity: i64,
}
#[derive(Queryable)]
struct Product {
    id: i64,
}
#[derive(Queryable)]
struct Customer {
    id: i64,
}

struct Descriptor<'a, R, P, F> {
    _rows: &'a [R],
    _predicate: F,
    _right_proxy: PhantomData<fn(&P)>,
}

trait On<R: Queryable> {
    fn on<F>(&self, f: F) -> Descriptor<'_, R, R::Proxy, F>;
}
impl<R: Queryable> On<R> for [R] {
    fn on<F>(&self, f: F) -> Descriptor<'_, R, R::Proxy, F> {
        Descriptor {
            _rows: self,
            _predicate: f,
            _right_proxy: PhantomData,
        }
    }
}

// Exposing the right proxy as its own type parameter lets .on() supply that
// concrete type while the surrounding join supplies the earlier row types.
type On2<'a, A, R, P> = Descriptor<'a, R, P, fn(&A, &P) -> bool>;
type On3<'a, A, B, R, P> = Descriptor<'a, R, P, fn(&A, &B, &P) -> bool>;
type On4<'a, A, B, C, R, P> = Descriptor<'a, R, P, fn(&A, &B, &C, &P) -> bool>;
type Relationship<'a, L, R> = On2<'a, <L as Queryable>::Proxy, R, <R as Queryable>::Proxy>;

struct Scope<S>(PhantomData<S>);
trait Join<D> {
    type Output;
    fn join(self, _: D) -> Scope<Self::Output>
    where
        Self: Sized,
    {
        Scope(PhantomData)
    }
}

impl<S, L, R, P> Join<On2<'_, L::Proxy, R, P>> for Query<S, L>
where
    S: LinqSource,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    type Output = (L::Proxy, P);
}
impl<A, B, R: Queryable<Proxy = P>, P> Join<On3<'_, A, B, R, P>> for Scope<(A, B)> {
    type Output = (A, B, P);
}
impl<A, B, C, R: Queryable<Proxy = P>, P> Join<On4<'_, A, B, C, R, P>> for Scope<(A, B, C)> {
    type Output = (A, B, C, P);
}

fn assert_product_selector<A, B, C, D>(
    _: Scope<(A, B, C, D)>,
    _: impl Fn(&A, &B, &C, &D) -> Val<i64>,
) {
}

// A separate receiver tests the tuple signature in isolation. Giving the original
// receiver both an impl for a descriptor and an impl for a tuple loses inference.
struct TupleOnly<Q>(Q);
impl<S, L, I, PI, P, PP, C, PC>
    Join<(
        On2<'_, L::Proxy, I, PI>,
        On3<'_, L::Proxy, PI, P, PP>,
        On4<'_, L::Proxy, PI, PP, C, PC>,
    )> for TupleOnly<Query<S, L>>
where
    S: LinqSource,
    L: Queryable,
    I: Queryable<Proxy = PI>,
    P: Queryable<Proxy = PP>,
    C: Queryable<Proxy = PC>,
{
    type Output = (L::Proxy, PI, PP, PC);
}

#[test]
fn unannotated_inline_chains_and_a_concrete_tuple_signature_infer_real_proxies() {
    let orders = Vec::<Order>::new();
    let items = Vec::<Item>::new();
    let products = Vec::<Product>::new();
    let customers = Vec::<Customer>::new();

    let chained = orders
        .query(|o| o.paid)
        .join(items.on(|o, i| o.id == i.order_id))
        .join(products.on(|_, i, p| i.product_id == p.id))
        .join(customers.on(|o, _, _, c| o.customer_id == c.id));
    assert_product_selector(chained, |_, i, _, _| i.price * i.quantity);

    let tuple = TupleOnly(orders.query(|o| o.paid)).join((
        items.on(|o, i| o.id == i.order_id),
        products.on(|_, i, p| i.product_id == p.id),
        customers.on(|o, _, _, c| o.customer_id == c.id),
    ));
    assert_product_selector(tuple, |_, i, _, _| i.price * i.quantity);
}

#[test]
fn naming_the_detached_descriptor_type_supplies_both_bindings() {
    let orders = Vec::<Order>::new();
    let items = Vec::<Item>::new();
    let relationship: Relationship<Order, Item> = items.on(|o, i| o.id == i.order_id);
    let _: Scope<(OrderProxy, ItemProxy)> = orders.query(|o| o.paid).join(relationship);
}

// Alternative signature for a detached relationship with captured parameters.
// Keeping it in a separate module gives this experiment its own .on() contract.
mod detached_capture {
    use super::{Descriptor, Item, Order, Scope};
    use linqr::prelude::{LinqSource, Queryable};
    use linqr::Query;
    use std::marker::PhantomData;

    trait CaptureOn<R: Queryable> {
        fn on<L: Queryable>(
            &self,
            f: impl Fn(&L::Proxy, &R::Proxy) -> bool,
        ) -> Descriptor<'_, R, R::Proxy, impl Fn(&L::Proxy, &R::Proxy) -> bool>;
    }
    impl<R: Queryable> CaptureOn<R> for [R] {
        fn on<L: Queryable>(
            &self,
            f: impl Fn(&L::Proxy, &R::Proxy) -> bool,
        ) -> Descriptor<'_, R, R::Proxy, impl Fn(&L::Proxy, &R::Proxy) -> bool> {
            Descriptor {
                _rows: self,
                _predicate: f,
                _right_proxy: PhantomData,
            }
        }
    }

    trait Attach<L: Queryable> {
        fn join<R: Queryable>(
            self,
            _: &Descriptor<'_, R, R::Proxy, impl Fn(&L::Proxy, &R::Proxy) -> bool>,
        ) -> Scope<(L::Proxy, R::Proxy)>
        where
            Self: Sized,
        {
            Scope(PhantomData)
        }
    }
    impl<S: LinqSource, L: Queryable> Attach<L> for Query<S, L> {}

    #[test]
    fn one_domain_type_binds_a_reusable_capturing_closure() {
        let orders = Vec::<Order>::new();
        let items = Vec::<Item>::new();
        let limit = 3;
        let relationship = items.on::<Order>(|o, i| o.id == i.order_id && i.quantity >= limit);
        orders.query(|o| o.paid).join(&relationship);
        orders.query(|o| !o.paid).join(&relationship);
    }
}
