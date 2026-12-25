//! Documents another writer stored: a missing field, a null in a required field, an enum name
//! this build does not declare, a value of another type. A mandatory scope must decide the same
//! rows whatever the caller's query adds, and must not admit a document it cannot read.

use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_store::StorageError;
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
enum Clearance {
    Public,
    Internal,
    Secret,
}

#[derive(Debug, Queryable)]
struct Paper {
    id: i64,
    level: i64,
    clearance: Clearance,
    public: bool,
    price: i64,
    qty: i64,
}

const PAPERS: &str = "papers";

/// Every way a caller can ask a scoped handle, as the ids it reads and the total it sums.
/// Each `price * qty` is 6, so a sum counts the rows that reached it.
macro_rules! seen_through {
    ($scoped:expr) => {{
        let scoped = &$scoped;
        let ids = |mut found: Vec<i64>| {
            found.sort_unstable();
            found
        };
        let plain = ids(scoped.select(|p| p.id).all().unwrap());
        let checked = ids(scoped
            .query(|p| p.price * p.qty > 0)
            .select(|p| p.id)
            .all()
            .unwrap());
        let windowed = ids(scoped
            .query(|p| p.price * p.qty > 0)
            .order_by(|p| p.id)
            .take(100)
            .select(|p| p.id)
            .all()
            .unwrap());
        let n = plain.len();
        assert_eq!(
            checked, plain,
            "a checked filter changed the rows of the scope"
        );
        assert_eq!(
            windowed, plain,
            "a checked, windowed filter changed the rows of the scope"
        );
        assert_eq!(scoped.count().unwrap(), n);
        assert_eq!(scoped.query(|p| p.price * p.qty > 0).count().unwrap(), n);
        assert_eq!(scoped.query(|p| p.qty > 0).count().unwrap(), n);
        assert_eq!(scoped.exists().unwrap(), n > 0);
        assert_eq!(scoped.sum(|p| p.qty).unwrap(), 3 * n as i64);
        assert_eq!(
            scoped
                .query(|p| p.price * p.qty > 0)
                .sum(|p| p.price * p.qty)
                .unwrap(),
            6 * n as i64
        );
        plain
    }};
}

#[test]
fn a_scope_decides_the_same_rows_in_every_query_and_refuses_what_it_cannot_read() {
    let db = JsonDoc::new();
    db.driver().insert_documents(PAPERS, [
        json!({"id": 1, "level": 1, "clearance": "Public", "public": true, "price": 2, "qty": 3}),
        json!({"id": 2, "level": 9, "clearance": "Secret", "public": false, "price": 2, "qty": 3}),
        // No `level`, and a clearance this build does not declare.
        json!({"id": 3, "clearance": "TopSecret", "public": true, "price": 2, "qty": 3}),
        // A null where the entity requires a value.
        json!({"id": 4, "level": null, "clearance": "Internal", "public": true, "price": 2, "qty": 3}),
        // A flag of another type.
        json!({"id": 5, "level": 2, "clearance": "Internal", "public": "yes", "price": 2, "qty": 3}),
    ]);
    let papers = db.collection_named::<Paper>(PAPERS);

    assert_eq!(seen_through!(papers.scoped(|p| p.level <= 3)), [1, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level != 9)), [1, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level >= 0)), [1, 2, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level <= p.price)), [1, 5]);
    assert_eq!(seen_through!(papers.scoped(|p| p.level != p.price)), [1, 2]);
    assert_eq!(
        seen_through!(papers.scoped(|p| p.clearance <= Clearance::Internal)),
        [1, 4, 5]
    );
    assert_eq!(
        seen_through!(papers.scoped(|p| p.clearance >= Clearance::Public)),
        [1, 2, 4, 5]
    );
    assert_eq!(
        seen_through!(papers.scoped(|p| p.clearance > Clearance::Secret)),
        [0i64; 0]
    );
    assert_eq!(seen_through!(papers.scoped(|p| p.public)), [1, 3, 4]);
    assert_eq!(
        seen_through!(papers.scoped(|p| p.public && p.level <= 3)),
        [1]
    );

    // Reading a field the document does not hold is an error, never a default value.
    assert!(
        papers
            .scoped(|p| p.id == 3)
            .select(|p| p.level)
            .all()
            .is_err()
    );
    assert!(
        papers
            .scoped(|p| p.id == 3)
            .select(|p| p.clearance)
            .all()
            .is_err()
    );
}

#[test]
fn a_scope_is_matched_ahead_of_a_fold_and_its_shape_stays_out_of_the_report() {
    let db = JsonDoc::new();
    let papers = db.collection_named::<Paper>(PAPERS);
    let scoped = papers.scoped(|p| p.level <= 3);

    // A sum over arithmetic sorts its rows and reads them into one group. The scope is
    // matched before either, so the group never holds a row outside it.
    let cost = Paper::rule(|p| p.price * p.qty > 0).sum(|p| p.price * p.qty);
    let fold = (&scoped).explain(&cost).unwrap();
    let steps: Vec<&str> = fold
        .steps
        .iter()
        .map(|step| step.operation.as_str())
        .collect();
    assert_eq!(steps[0], "$match", "{steps:?}");
    assert!(steps.contains(&"$group"), "{steps:?}");

    // The report names stages. It holds no field or operator of the mandatory scope.
    let unscoped = (&papers).explain(&cost).unwrap();
    assert_eq!(unscoped.steps[0].operation, "$sort");
    for report in [fold, (&scoped).select(|p| p.id).explain().unwrap()] {
        let text = format!("{report:?}");
        assert!(!text.contains("level") && !text.contains("$lt"), "{text}");
    }
}

#[test]
fn a_stored_byte_string_that_is_not_hex_is_an_error() {
    #[derive(Debug, PartialEq, Queryable)]
    struct Blob {
        id: i64,
        body: Vec<u8>,
    }

    let db = JsonDoc::new();
    db.driver()
        .insert_documents("blobs", [json!({"id": 1, "body": {"$bytes": "00ff"}})]);
    let blobs = db.collection_named::<Blob>("blobs");
    assert_eq!(
        (&blobs).select(|b| b.body).all().unwrap(),
        [vec![0x00, 0xff]]
    );

    // Two bytes that do not fall on a character boundary, a sign, and an odd length.
    for (name, stored) in [("split", "a€"), ("signed", "+f"), ("odd", "abc")] {
        db.driver()
            .insert_documents(name, [json!({"id": 2, "body": {"$bytes": stored}})]);
        let blobs = db.collection_named::<Blob>(name);
        assert!(
            matches!(
                (&blobs).select(|b| b.body).all(),
                Err(StorageError::Engine(_))
            ),
            "{name}"
        );
        assert!(
            matches!((&blobs).count(), Err(StorageError::Engine(_))),
            "{name}"
        );
    }
}
