use super::*;

pub(crate) fn array<D: ConformanceTarget>(driver: &D, outcomes: &mut Vec<TckOutcome>) {
    // 34. ArrayColumn: homogeneous `Vec<T>` and `Option<Vec<T>>` storage, equality, `.contains`,
    //     `.len`, `.is_empty`, `.any`, `.all`, nested quantifiers, and enum elements.
    let rows = vec![
        TaggedRecord {
            id: 1,
            primary: "rust".into(),
            threshold: 50,
            tags: vec!["rust".into(), "sql".into(), "urgent".into()],
            scores: vec![40, 60, 80],
            tiers: vec![Tier::Standard, Tier::Vip],
            extra: Some(vec!["sql".into(), "p0".into()]),
        },
        TaggedRecord {
            id: 2,
            primary: "go".into(),
            threshold: 90,
            tags: vec!["rust".into(), "docs".into()],
            scores: vec![95, 100],
            tiers: vec![Tier::Clearance],
            extra: Some(vec![]),
        },
        TaggedRecord {
            id: 3,
            primary: "sql".into(),
            threshold: 10,
            tags: vec![],
            scores: vec![],
            tiers: vec![],
            extra: None,
        },
        TaggedRecord {
            id: 4,
            primary: "urgent".into(),
            threshold: 20,
            tags: vec!["urgent".into(), "urgent-test".into()],
            scores: vec![15, 25],
            tiers: vec![Tier::Vip],
            extra: Some(vec!["p1".into()]),
        },
    ];

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_round_trip_and_equality",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags == &["rust", "docs"])
            .order_by(|r| r.id),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_equality_explicit_frontend",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(q!(|r| r.tags == &["rust", "docs"]))
            .order_by(|r| r.id),
    );

    let empty_tags: Vec<String> = vec![];
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_empty_equality",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags == empty_tags)
            .order_by(|r| r.id),
    );

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_contains_literal",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags.contains("rust"))
            .order_by(|r| r.id),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_contains_literal_explicit",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(q!(|r| r.tags.contains("rust")))
            .order_by(|r| r.id),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_contains_column_operand",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags.contains(r.primary))
            .order_by(|r| r.id),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_contains_enum_element",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tiers.contains(Tier::Vip))
            .order_by(|r| r.id),
    );

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_len_and_is_empty",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags.is_empty() || r.scores.len() >= 3)
            .order_by(|r| r.id),
    );

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_any_compound_predicate",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags.any(|t| t.starts_with("urg") && t != "urgent-test"))
            .order_by(|r| r.id),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_any_explicit_frontend",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(q!(|r| {
                r.tags.any(|t| t.starts_with("urg") && t != "urgent-test")
            }))
            .order_by(|r| r.id),
    );

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_all_with_outer_column_and_vacuous_empty",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.scores.all(|s| s > r.threshold))
            .order_by(|r| r.id),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "array_all_explicit_frontend",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(q!(|r| r.scores.all(|s| s > r.threshold)))
            .order_by(|r| r.id),
    );

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_nested_quantifier_and_optional_array",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.tags.any(|t| r.extra.is_some_and(|xs| xs.any(|e| e == t))))
            .order_by(|r| r.id),
    );

    check_rows(
        driver,
        outcomes,
        &rows,
        "array_optional_is_none_or_empty",
        CapabilityTag::ArrayColumn,
        TaggedRecord::plan()
            .query(|r| r.extra.is_none_or(|xs| xs.is_empty()))
            .order_by(|r| r.id),
    );

    let proj = TaggedRecord::plan()
        .order_by(|r| r.id)
        .select(|r| (r.id, r.tags, r.scores.len(), r.tiers, r.extra));
    check_projected(
        driver,
        outcomes,
        &rows,
        "array_projection_round_trip",
        CapabilityTag::ArrayColumn,
        &proj,
        OrderState::TotalOrder,
    );
}
