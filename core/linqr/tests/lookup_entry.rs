use linqr::lookup::Entry;
use linqr::prelude::*;

#[derive(Queryable, Debug, PartialEq)]
struct Ticket {
    id: i64,
    done: bool,
}

#[test]
fn entries_preserve_optional_structure_and_key_paths() {
    type Row = Entry<i64, Ticket>;
    let rows = vec![
        Row {
            key: 7,
            value: Some(Ticket { id: 7, done: false }),
        },
        Row {
            key: 2,
            value: None,
        },
        Row {
            key: 4,
            value: Some(Ticket { id: 4, done: true }),
        },
    ];
    assert_eq!(Row::schema().columns[0].path, ["key"]);
    assert_eq!(Row::schema().columns[1].path, ["value", "id"]);
    assert!(Row::schema().columns[1].nullable);
    assert!(Row::schema().key.is_empty());
    for row in &rows {
        assert_eq!(
            &Row::try_from_row(&mut row.leaf_scalars().into_iter()).unwrap(),
            row
        );
    }
    assert_eq!(
        rows.query(|e| e.value.is_none())
            .select(|e| e.key)
            .all()
            .unwrap(),
        [2]
    );
    assert_eq!(
        rows.query(q!(|e| e.value.is_none()))
            .select(q!(|e| e.key))
            .all()
            .unwrap(),
        [2]
    );
    assert_eq!(
        rows.query(|e| e.value.is_some_and(|t| !t.done))
            .select(|e| e.key)
            .all()
            .unwrap(),
        [7]
    );
    assert_eq!(
        rows.query(q!(|e| e.value.is_some_and(|t| !t.done)))
            .select(q!(|e| e.key))
            .all()
            .unwrap(),
        [7]
    );
}

#[test]
#[cfg(feature = "guard")]
fn optional_value_preserves_column_notes_and_denials() {
    use linqr::guard::{AccessDecision, ColumnUsage, GuardContributor, GuardedError};
    #[derive(Queryable)]
    struct Note {
        id: i64,
        #[linqr(note("access", "class", "private"))]
        text: String,
    }
    struct Deny;
    impl GuardContributor<()> for Deny {
        fn check_column(
            &self,
            column: &linqr::entity::ColumnDef,
            _: ColumnUsage,
            _: &(),
        ) -> AccessDecision {
            if column.note("access", "class") == Some("private") {
                AccessDecision::Deny("private".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let found = Lookup::try_new(
        [1, 2],
        [Note {
            id: 1,
            text: "one".into(),
        }],
    )
    .unwrap();
    let permit = Guard::allow_unclassified().with(Deny).on(&());
    let source = (&found).under(&permit);
    assert_eq!(
        source
            .query(|e| e.value.is_none())
            .select(|e| e.key)
            .all()
            .unwrap(),
        [2]
    );
    assert!(matches!(
        source.select(|e| e.value.text).all(),
        Err(GuardedError::Denied(_))
    ));
    assert!(matches!(
        source.select(q!(|e| e.value.text)).all(),
        Err(GuardedError::Denied(_))
    ));
}

#[test]
fn composite_projection_and_component_access_agree() {
    type Line = Entry<(i64, String), Ticket>;
    let rows = [
        Line {
            key: (10, "a".to_owned()),
            value: None,
        },
        Line {
            key: (11, "b".to_owned()),
            value: Some(Ticket { id: 11, done: true }),
        },
    ];
    assert_eq!(Line::schema().columns[0].path, ["key", "item0"]);
    assert_eq!(Line::schema().columns[1].path, ["key", "item1"]);
    assert_eq!(Line::schema().columns[2].path, ["value", "id"]);
    for plan in [
        Line::plan().query(|e| e.value.is_none()).select(|e| e.key),
        Line::plan()
            .query(q!(|e| e.value.is_none()))
            .select(q!(|e| e.key)),
    ] {
        assert_eq!(plan.needed_fields(false).len(), 3);
        assert_eq!(rows.ask(&plan.all()).unwrap(), [(10, "a".to_owned())]);
    }
    let plain = rows
        .query(|e| e.key.0 > 10)
        .select(|e| e.key.1)
        .all()
        .unwrap();
    let explicit = rows
        .query(q!(|e| e.key.0 > 10))
        .select(q!(|e| e.key.1))
        .all()
        .unwrap();
    assert_eq!(plain, ["b"]);
    assert_eq!(plain, explicit);
}
