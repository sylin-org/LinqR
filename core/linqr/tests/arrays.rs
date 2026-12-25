use linqr::entity::{ArrayElemType, ColType};
use linqr::ir::{ExprNode, FieldId, LogicalStage};
use linqr::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
enum Label {
    Bug,
    Feature,
    Security,
    Docs,
}

#[derive(Clone, Debug, PartialEq, Eq, Queryable)]
#[linqr(transparent)]
struct TagId(String);

#[derive(Clone, Debug, PartialEq, Queryable)]
struct Item {
    id: i64,
    primary_tag: String,
    min_score: i64,
    tags: Vec<String>,
    scores: Vec<i64>,
    labels: Vec<Label>,
    custom_tags: Vec<TagId>,
    optional_tags: Option<Vec<String>>,
    weights: Vec<f64>,
    raw_bytes: Vec<u8>,
}

fn sample_items() -> Vec<Item> {
    vec![
        Item {
            id: 1,
            primary_tag: "rust".into(),
            min_score: 50,
            tags: vec!["rust".into(), "sql".into(), "urgent".into()],
            scores: vec![40, 60, 80],
            labels: vec![Label::Bug, Label::Security],
            custom_tags: vec![TagId("alpha".into()), TagId("beta".into())],
            optional_tags: Some(vec!["ops".into(), "p0".into()]),
            weights: vec![1.0, 2.5],
            raw_bytes: vec![1, 2, 3],
        },
        Item {
            id: 2,
            primary_tag: "go".into(),
            min_score: 90,
            tags: vec!["rust".into(), "docs".into()],
            scores: vec![95, 100],
            labels: vec![Label::Docs],
            custom_tags: vec![TagId("gamma".into())],
            optional_tags: Some(vec![]),
            weights: vec![0.5],
            raw_bytes: vec![4, 5],
        },
        Item {
            id: 3,
            primary_tag: "sql".into(),
            min_score: 10,
            tags: vec![],
            scores: vec![],
            labels: vec![],
            custom_tags: vec![],
            optional_tags: None,
            weights: vec![],
            raw_bytes: vec![],
        },
        Item {
            id: 4,
            primary_tag: "urgent".into(),
            min_score: 20,
            tags: vec!["urgent".into(), "urgent-test".into()],
            scores: vec![15, 25],
            labels: vec![Label::Feature, Label::Bug],
            custom_tags: vec![TagId("beta".into())],
            optional_tags: Some(vec!["p1".into()]),
            weights: vec![-0.0, 3.0],
            raw_bytes: vec![9],
        },
    ]
}

#[test]
fn array_schema_and_bytes_separation() {
    let schema = Item::schema();
    let ty_of = |name: &str| {
        schema
            .columns
            .iter()
            .find(|c| c.path == [name])
            .expect("column exists")
            .ty
    };
    assert_eq!(ty_of("tags"), ColType::Array(ArrayElemType::Text));
    assert_eq!(ty_of("scores"), ColType::Array(ArrayElemType::I64));
    assert_eq!(ty_of("labels"), ColType::Array(ArrayElemType::Sym));
    assert_eq!(ty_of("custom_tags"), ColType::Array(ArrayElemType::Text));
    assert_eq!(ty_of("optional_tags"), ColType::Array(ArrayElemType::Text));
    assert_eq!(ty_of("weights"), ColType::Array(ArrayElemType::F64));
    // `Vec<u8>` remains a binary byte-string column.
    assert_eq!(ty_of("raw_bytes"), ColType::Bytes);
}

#[test]
fn array_contains_len_is_empty_and_equality_parity() {
    let items = sample_items();

    // contains literal
    let c1 = Item::rule(|it| it.tags.contains("rust"));
    let q1 = Item::rule(q!(|it| it.tags.contains("rust")));
    assert_eq!(c1.describe(), q1.describe());
    let ids_c: Vec<i64> = items.query(c1.test()).select(|it| it.id).all().unwrap();
    let ids_q: Vec<i64> = items.query(q1.test()).select(|it| it.id).all().unwrap();
    assert_eq!(ids_c, vec![1, 2]);
    assert_eq!(ids_q, vec![1, 2]);

    // contains column value
    let c2 = Item::rule(|it| it.tags.contains(it.primary_tag));
    let q2 = Item::rule(q!(|it| it.tags.contains(it.primary_tag)));
    assert_eq!(c2.describe(), q2.describe());
    assert_eq!(
        items.query(c2.test()).select(|it| it.id).all().unwrap(),
        vec![1, 4]
    );
    assert_eq!(
        items.query(q2.test()).select(|it| it.id).all().unwrap(),
        vec![1, 4]
    );

    // len and is_empty (canonical equivalence)
    let c_empty = Item::rule(|it| it.tags.is_empty());
    #[allow(clippy::len_zero)]
    let c_len0 = Item::rule(|it| it.tags.len() == 0);
    let q_empty = Item::rule(q!(|it| it.tags.is_empty()));
    assert_eq!(c_empty.describe(), c_len0.describe());
    assert_eq!(c_empty.describe(), q_empty.describe());
    assert_eq!(
        items
            .query(c_empty.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![3]
    );

    let c_len = Item::rule(|it| it.scores.len() >= 2);
    let q_len = Item::rule(q!(|it| it.scores.len() >= 2));
    assert_eq!(c_len.describe(), q_len.describe());
    assert_eq!(
        items.query(c_len.test()).select(|it| it.id).all().unwrap(),
        vec![1, 2, 4]
    );

    // array equality with slice/array/vec literals
    let c_eq = Item::rule(|it| it.tags == &["rust", "docs"]);
    let q_eq = Item::rule(q!(|it| it.tags == &["rust", "docs"]));
    assert_eq!(c_eq.describe(), q_eq.describe());
    assert_eq!(
        items.query(c_eq.test()).select(|it| it.id).all().unwrap(),
        vec![2]
    );

    // empty vec literal
    let empty_tags: Vec<String> = vec![];
    let c_eq_empty = Item::rule(|it| it.tags == empty_tags);
    let q_eq_empty = Item::rule(q!(|it| it.tags == empty_tags));
    assert_eq!(
        items
            .query(c_eq_empty.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![3]
    );
    assert_eq!(
        items
            .query(q_eq_empty.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![3]
    );

    // enum & transparent newtype arrays
    let c_enum = Item::rule(|it| it.labels.contains(Label::Security));
    let q_enum = Item::rule(q!(|it| it.labels.contains(Label::Security)));
    assert_eq!(c_enum.describe(), q_enum.describe());
    assert_eq!(
        items.query(c_enum.test()).select(|it| it.id).all().unwrap(),
        vec![1]
    );

    let beta = TagId("beta".into());
    let c_nt = Item::rule(|it| it.custom_tags.contains(beta.clone()));
    let q_nt = Item::rule(q!(|it| it.custom_tags.contains(beta)));
    assert_eq!(c_nt.describe(), q_nt.describe());
    assert_eq!(
        items.query(c_nt.test()).select(|it| it.id).all().unwrap(),
        vec![1, 4]
    );
}

#[test]
fn array_any_and_all_quantifiers_parity() {
    let items = sample_items();

    // `any` with compound boolean predicate
    let c_any = Item::rule(|it| it.tags.any(|t| t.starts_with("urg") && t != "urgent-test"));
    let q_any = Item::rule(q!(|it| {
        it.tags.any(|t| t.starts_with("urg") && t != "urgent-test")
    }));
    assert_eq!(c_any.describe(), q_any.describe());
    assert_eq!(
        items.query(c_any.test()).select(|it| it.id).all().unwrap(),
        vec![1, 4]
    );

    // `all` with outer-column reference (vacuous truth on empty array id=3)
    let c_all = Item::rule(|it| it.scores.all(|s| s > it.min_score));
    let q_all = Item::rule(q!(|it| it.scores.all(|s| s > it.min_score)));
    assert_eq!(c_all.describe(), q_all.describe());
    // id=1: [40,60,80] > 50 -> false (40)
    // id=2: [95,100] > 90 -> true
    // id=3: [] -> true (vacuous)
    // id=4: [15,25] > 20 -> false (15)
    assert_eq!(
        items.query(c_all.test()).select(|it| it.id).all().unwrap(),
        vec![2, 3]
    );

    // Non-empty all
    let c_non_empty_all =
        Item::rule(|it| !it.scores.is_empty() && it.scores.all(|s| s > it.min_score));
    let q_non_empty_all = Item::rule(q!(
        |it| !it.scores.is_empty() && it.scores.all(|s| s > it.min_score)
    ));
    assert_eq!(
        items
            .query(c_non_empty_all.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![2]
    );
    assert_eq!(
        items
            .query(q_non_empty_all.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![2]
    );

    // Nested quantifiers across two array columns
    let c_nested = Item::rule(|it| {
        it.tags.any(|t| {
            it.optional_tags
                .is_some_and(|ot| ot.any(|o| o.len() == t.len()))
        })
    });
    let q_nested = Item::rule(q!(|it| {
        it.tags.any(|t| {
            it.optional_tags
                .is_some_and(|ot| ot.any(|o| o.len() == t.len()))
        })
    }));
    assert_eq!(c_nested.describe(), q_nested.describe());
    // id=1: tags len [4,3,6], optional_tags len [3,2] -> 3 == 3 -> true
    // id=2: optional_tags=[] -> false
    // id=3: tags=[] -> false
    // id=4: tags len [6,11], optional_tags len [2] -> false
    assert_eq!(
        items
            .query(c_nested.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![1]
    );
}

#[test]
fn optional_array_and_projection_roundtrip() {
    let items = sample_items();

    let c_opt = Item::rule(|it| it.optional_tags.is_some_and(|t| t.contains("p0")));
    let q_opt = Item::rule(q!(|it| it.optional_tags.is_some_and(|t| t.contains("p0"))));
    assert_eq!(c_opt.describe(), q_opt.describe());
    assert_eq!(
        items.query(c_opt.test()).select(|it| it.id).all().unwrap(),
        vec![1]
    );

    let c_none_or = Item::rule(|it| it.optional_tags.is_none_or(|t| t.is_empty()));
    let q_none_or = Item::rule(q!(|it| it.optional_tags.is_none_or(|t| t.is_empty())));
    assert_eq!(c_none_or.describe(), q_none_or.describe());
    assert_eq!(
        items
            .query(c_none_or.test())
            .select(|it| it.id)
            .all()
            .unwrap(),
        vec![2, 3]
    );

    // Projecting arrays and array lengths
    let projected = items
        .query(|it| it.id <= 3)
        .select(|it| (it.id, it.tags, it.scores.len(), it.optional_tags))
        .all()
        .unwrap();
    assert_eq!(projected.len(), 3);
    assert_eq!(projected[0].1, vec!["rust", "sql", "urgent"]);
    assert_eq!(projected[0].2, 3);
    assert_eq!(
        projected[0].3,
        Some(vec!["ops".to_owned(), "p0".to_owned()])
    );
    assert_eq!(projected[2].1, Vec::<String>::new());
    assert_eq!(projected[2].2, 0);
    assert_eq!(projected[2].3, None);

    // Verify IR node structure
    let rule = Item::rule(|it| it.tags.contains("rust"));
    let &[LogicalStage::Filter(root)] = rule.stages() else {
        panic!("expected filter stage");
    };
    assert!(matches!(
        rule.arena().node(root),
        ExprNode::ArrayContains(..)
    ));
}

#[test]
fn array_float_nan_refused_and_dynamic_group_rejected() {
    let bad = vec![Item {
        id: 99,
        primary_tag: "x".into(),
        min_score: 0,
        tags: vec![],
        scores: vec![],
        labels: vec![],
        custom_tags: vec![],
        optional_tags: None,
        weights: vec![1.0, f64::NAN],
        raw_bytes: vec![],
    }];
    let res = bad.query(|it| !it.weights.is_empty()).all();
    assert_eq!(res, Err(EvalError::NonFiniteFloat));

    let tags_fid = FieldId(
        Item::schema()
            .columns
            .iter()
            .position(|c| c.path == ["tags"])
            .unwrap() as u16,
    );
    let id_fid = FieldId(0);
    assert!(
        Plan::<Item>::new()
            .group_by_fields(&[tags_fid], &[], &[])
            .is_err()
    );
    assert!(
        Plan::<Item>::new()
            .group_window_fields(&[tags_fid], &[(id_fid, SortDir::Asc)], 0, 1)
            .is_err()
    );
    assert!(
        Plan::<Item>::new()
            .group_window_fields(&[id_fid], &[(tags_fid, SortDir::Asc)], 0, 1)
            .is_err()
    );
}
