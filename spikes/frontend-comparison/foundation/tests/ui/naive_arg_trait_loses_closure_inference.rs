// The trait pattern the unified API does NOT use, reduced to plain Rust with no LinqR types:
// the ARGUMENT implements the frontend trait, with one impl for closures and one for a built
// expression value. Both impls are accepted, but an untyped `|p|` no longer gets its parameter
// type: rustc reads closure signatures from `Fn*` bounds on the expected type, and here the only
// bound it has is `A: IntoFilter<M>`.
struct Proxy {
    available: bool,
    price: i64,
}
struct BuiltExpr;

struct ByClosure;
struct ByExpr;
trait IntoFilter<Marker> {}
impl<F: Fn(&Proxy) -> bool> IntoFilter<ByClosure> for F {}
impl IntoFilter<ByExpr> for BuiltExpr {}

fn query<M, A: IntoFilter<M>>(_arg: A) {}

fn main() {
    query(BuiltExpr);
    query(|p: &Proxy| p.available && p.price >= 10); // compiles: the parameter is annotated
    query(|p| p.available && p.price >= 10); // does not: `p` has no type
}
