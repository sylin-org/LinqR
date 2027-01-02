//! Typed key requests and ordered lookup results.
use crate::exec::KeyArg;

mod entry;
pub use entry::Entry;
mod ordered;
pub use ordered::{Lookup, LookupError};

/// Cardinality of a single key, including a composite key.
pub enum One {}
/// Cardinality of a batch, including an empty batch.
pub enum Many {}

/// Select a caller-defined result type from the argument's cardinality.
///
/// The entity fixes `K`. Let the compiler infer `Cardinality`. The same byte
/// vector can be one binary key or a batch of individual byte keys.
///
/// ```
/// use linqr::lookup::KeyRequest;
///
/// fn get<C, A: KeyRequest<u64, C>>(arg: A) -> A::Output<bool, usize> {
///     arg.dispatch(|_| true, |keys| keys.into_iter().count())
/// }
/// assert!(get(42));
/// assert_eq!(get([7, 2, 7]), 3);
/// ```
pub trait KeyRequest<K, Cardinality>: Sized {
    /// A single argument accepted by `find`.
    type Arg: KeyArg<K>;
    /// Input passed to the batch callback.
    type Batch: IntoIterator<Item = Self::Arg>;
    /// The selected callback's return type.
    type Output<Single, Batch>;

    /// Invoke exactly one callback. No keys are encoded or deduplicated here.
    fn dispatch<S, B>(
        self,
        single: impl FnOnce(Self::Arg) -> S,
        batch: impl FnOnce(Self::Batch) -> B,
    ) -> Self::Output<S, B>;
}

impl<K, A: KeyArg<K>> KeyRequest<K, One> for A {
    type Arg = A;
    type Batch = std::iter::Once<A>;
    type Output<S, B> = S;

    fn dispatch<S, B>(self, single: impl FnOnce(A) -> S, _: impl FnOnce(Self::Batch) -> B) -> S {
        single(self)
    }
}

impl<K, I: IntoIterator> KeyRequest<K, Many> for I
where
    I::Item: KeyArg<K>,
{
    type Arg = I::Item;
    type Batch = I;
    type Output<S, B> = B;

    fn dispatch<S, B>(self, _: impl FnOnce(Self::Arg) -> S, batch: impl FnOnce(I) -> B) -> B {
        batch(self)
    }
}
