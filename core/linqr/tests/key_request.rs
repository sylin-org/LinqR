use linqr::exec::KeyArg;
use linqr::lookup::KeyRequest;
use linqr::prelude::*;
use std::collections::{BTreeSet, HashSet};

struct Get<K>(std::marker::PhantomData<K>);

fn encode<K>(arg: impl KeyArg<K>) -> Vec<Scalar> {
    let mut key = Vec::new();
    arg.push_key_scalars(&mut key);
    key
}

impl<K> Get<K> {
    fn get<C, A: KeyRequest<K, C>>(arg: A) -> A::Output<Vec<Scalar>, Vec<Vec<Scalar>>> {
        arg.dispatch(encode, |batch| batch.into_iter().map(encode).collect())
    }
}

#[test]
fn literals_references_and_collections_infer_cardinality() {
    type Id = Get<u64>;
    let single = Id::get(42);
    assert_eq!(single, [Scalar::U64(42)]);
    let borrowed = &42;
    assert_eq!(Id::get(borrowed), single);
    let ids = vec![7, 2, 7];
    let expected = [Id::get(7), Id::get(2), Id::get(7)];
    assert_eq!(Id::get([7, 2, 7]), expected);
    let array = &[7, 2, 7];
    assert_eq!(Id::get(array), expected);
    assert_eq!(Id::get(ids.as_slice()), expected);
    assert_eq!(Id::get(&ids), expected);
    assert_eq!(Id::get(ids), expected);
    assert_eq!(Id::get(BTreeSet::from([7, 2])), [Id::get(2), Id::get(7)]);
    let set = HashSet::from([7, 2]);
    let iteration = set.iter().map(Id::get).collect::<Vec<_>>();
    assert_eq!(Id::get(set), iteration);
    assert!(Id::get(Vec::<u64>::new()).is_empty());
}

#[test]
fn binary_keys_and_byte_batches_are_distinct() {
    let bytes = vec![1, 2];
    let binary = Get::<Vec<u8>>::get(bytes.clone());
    assert_eq!(binary, [Scalar::Bytes(bytes.clone())]);
    assert_eq!(Get::<Vec<u8>>::get(bytes.as_slice()), binary);
    assert_eq!(Get::<Vec<u8>>::get([bytes.clone()]), [binary]);
    assert_eq!(
        Get::<u8>::get(bytes),
        [vec![Scalar::I64(1)], vec![Scalar::I64(2)]]
    );
}

#[derive(Queryable)]
#[linqr(transparent)]
struct Id(i64);
#[derive(Queryable)]
enum Status {
    Open,
    Closed,
}

#[test]
fn derived_keys_and_borrowed_composites_reuse_find_encoding() {
    assert_eq!(Get::<Id>::get([Id(1)]), [Get::<Id>::get(Id(1))]);
    assert_eq!(
        Get::<Status>::get([Status::Open]),
        [Get::<Status>::get(Status::Open)]
    );
    let names = &["abc", "def"];
    assert_eq!(
        Get::<String>::get(names),
        [Get::<String>::get("abc"), Get::<String>::get("def")]
    );
    type Line = Get<(i64, String)>;
    let lines = &[(10, "sku-a"), (20, "sku-b")];
    assert_eq!(
        Line::get(lines),
        [Line::get((10, "sku-a")), Line::get((20, "sku-b"))]
    );
    macro_rules! check {
        ($($n:expr),+) => {{
            let tuple = ($($n,)+);
            let mut values = Vec::new();
            (&tuple).push_key_scalars(&mut values);
            assert_eq!(values, vec![$(Scalar::I64(i64::from($n))),+]);
        }};
    }
    check!(1, 2);
    check!(1, 2, 3);
    check!(1, 2, 3, 4);
    check!(1, 2, 3, 4, 5);
    check!(1, 2, 3, 4, 5, 6);
    check!(1, 2, 3, 4, 5, 6, 7);
    check!(1, 2, 3, 4, 5, 6, 7, 8);
}
