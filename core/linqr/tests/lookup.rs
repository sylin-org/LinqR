use linqr::exec::KeyArg;
use linqr::lookup::{Entry, LookupError};
use linqr::prelude::*;

#[derive(Queryable, Debug)]
struct Ticket {
    id: i64,
    title: String,
}

fn ticket(id: i64) -> Ticket {
    Ticket {
        id,
        title: format!("ticket {id}"),
    }
}

#[test]
fn requests_keep_gaps_without_cloning_or_duplicating_values() {
    let first = ticket(7);
    let title = first.title.as_ptr();
    let found = Lookup::try_new([7, 2, 7, 4], [ticket(4), first]).unwrap();
    assert_eq!(found.len(), 3);
    assert!(found.contains_key(2));
    assert!(!found.contains_key(9));
    assert!(found.get(2).is_none());
    assert!(found.entry(2).unwrap().value.is_none());
    assert!(found.entry(9).is_none());
    assert_eq!(found.missing_keys().copied().collect::<Vec<_>>(), [2]);
    let key = &7;
    assert_eq!(found.get(key).unwrap().title.as_ptr(), title);
    let entries = found.query(|e| e.value.is_some()).all().unwrap();
    assert!(std::ptr::eq(entries[0], &found.entries()[0]));
    assert_eq!(found.take(2).count().unwrap(), 2);
    let owned = found.into_source().take(1).all().unwrap();
    assert_eq!(owned[0].value.as_ref().unwrap().title.as_ptr(), title);

    let empty = Lookup::try_new(Vec::<i64>::new(), Vec::<Ticket>::new()).unwrap();
    assert!(empty.is_empty());
    assert!(empty.into_entries().is_empty());
}

#[test]
fn duplicate_and_unsolicited_results_are_rejected() {
    for (keys, rows, expected) in [
        (
            vec![7, 7],
            vec![ticket(7), ticket(7)],
            LookupError::DuplicateKey,
        ),
        (vec![7], vec![ticket(8)], LookupError::UnexpectedKey),
        (vec![], vec![ticket(7)], LookupError::UnexpectedKey),
    ] {
        assert_eq!(Lookup::try_new(keys, rows).unwrap_err(), expected);
    }
}

#[test]
fn scalar_identity_does_not_require_rust_hash_or_equality_traits() {
    #[derive(Queryable)]
    struct Reading {
        id: f64,
    }
    let result = Lookup::try_new([-0.0, 0.0, 1.0], [Reading { id: 0.0 }]).unwrap();
    assert_eq!(result.len(), 2);
    assert!(result.get(-0.0).is_some());
    assert!(matches!(
        result.try_entry(f64::INFINITY),
        Err(LookupError::InvalidKey)
    ));
    assert!(matches!(
        Lookup::try_new([f64::NAN], Vec::<Reading>::new()),
        Err(LookupError::InvalidKey)
    ));
    assert!(matches!(
        Lookup::try_new([1.0], [Reading { id: f64::NAN }]),
        Err(LookupError::InvalidKey)
    ));
}

#[test]
fn custom_argument_must_match_width_and_domain() {
    struct Encoded(Vec<Scalar>);
    impl KeyArg<i64> for Encoded {
        fn push_key_scalars(self, out: &mut Vec<Scalar>) {
            out.extend(self.0);
        }
    }
    for cells in [
        vec![],
        vec![Scalar::I64(1), Scalar::I64(2)],
        vec![Scalar::Null],
        vec![Scalar::Str("7".into())],
    ] {
        assert_eq!(
            Lookup::try_new([Encoded(cells)], Vec::<Ticket>::new()).unwrap_err(),
            LookupError::InvalidKey
        );
    }
}

#[test]
fn borrowed_text_bytes_and_composite_identity_match_find() {
    #[derive(Queryable)]
    struct Doc {
        id: String,
    }
    let names = &["abc", "def"];
    let docs = Lookup::try_new(names, [Doc { id: "abc".into() }]).unwrap();
    assert_eq!(docs.get("abc").unwrap().id, "abc");
    assert!(docs.contains_key("def"));

    #[derive(Queryable)]
    struct Blob {
        id: Vec<u8>,
    }
    let bytes = [1, 2, 3];
    let blobs = Lookup::try_new([bytes.as_slice()], [Blob { id: bytes.to_vec() }]).unwrap();
    assert!(blobs.get(bytes.as_slice()).is_some());

    #[derive(Queryable)]
    struct Line {
        #[linqr(key)]
        order: i64,
        #[linqr(key)]
        sku: String,
    }
    let requested = [(10, "sku-a"), (10, "sku-b")];
    let borrowed = &requested;
    let lines = Lookup::try_new(
        borrowed,
        [Line {
            order: 10,
            sku: "sku-a".into(),
        }],
    )
    .unwrap();
    assert_eq!(lines.get((10, "sku-a")).unwrap().sku, "sku-a");
    let missing = &requested[1];
    assert!(lines.entry(missing).unwrap().value.is_none());
    let entries: Vec<Entry<_, _>> = lines.into_entries();
    assert_eq!(entries[1].key, (10, "sku-b".to_owned()));
}
