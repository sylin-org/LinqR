#![forbid(unsafe_code)]

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_codec::{Clause, Codec, CodecErgonomics, CodecError};
use linqr_wire::{Questions, WireFilter, WireLimits, WireOp, WireResponse};

#[derive(Queryable, Clone, Copy)]
#[linqr(rename_all = "snake_case")]
enum Stage {
    InProgress,
    Complete,
}

#[derive(Queryable)]
struct Ticket {
    team: String,
    points: u64,
    stage: Stage,
    memo: String,
}

fn language(options: CodecErgonomics) -> Codec {
    Codec::builder()
        .schema("tickets", &[], Ticket::schema())
        .ergonomics(options)
        .build()
        .unwrap()
}

#[test]
fn string_ops_are_opt_in_and_preserve_literals() {
    for (source, strict, folded) in [
        ("team contains MiX", WireOp::Contains, WireOp::Icontains),
        (
            "team startswith MiX",
            WireOp::StartsWith,
            WireOp::IstartsWith,
        ),
        ("team endswith MiX", WireOp::EndsWith, WireOp::IendsWith),
        ("team\u{7e}MiX", WireOp::Contains, WireOp::Icontains),
    ] {
        for (on, expected) in [(false, strict), (true, folded)] {
            let c = language(CodecErgonomics {
                case_insensitive_string_ops: on,
                ..Default::default()
            });
            let q = c.decode(&format!("tickets where {source}")).unwrap();
            assert_eq!(
                q.query.filter,
                Some(WireFilter::Predicate {
                    field: "team".into(),
                    op: expected,
                    value: Some("MiX".into())
                })
            );
            assert_eq!(c.decode(&c.encode(&q)).unwrap(), q);
        }
    }
}

#[test]
fn aliases_are_local_and_cannot_shadow_fields() {
    let c = Codec::builder()
        .column_alias("t", "score", "points")
        .schema("tickets", &["t"], Ticket::schema())
        .schema("other", &[], Ticket::schema())
        .build()
        .unwrap();
    assert!(c.decode("other select score").is_err());
    let q = c
        .decode("tickets where SCORE=3 orderby score select score")
        .unwrap();
    assert_eq!(
        q,
        c.decode("tickets where points=3 orderby points select points")
            .unwrap()
    );
    for (alias, field) in [("points", "memo"), ("foo", "unknown"), ("where", "memo")] {
        assert!(
            Codec::builder()
                .schema("tickets", &[], Ticket::schema())
                .column_alias("tickets", alias, field)
                .build()
                .is_err()
        );
    }
}

#[test]
fn multiple_filters_keep_disjunctions_grouped() {
    let text = "tickets where points=1 or points=2 where team=blue where stage=complete";
    assert!(matches!(
        language(Default::default()).decode(text),
        Err(CodecError::DuplicateClause { .. })
    ));
    let c = language(CodecErgonomics {
        merge_multiple_where: true,
        ..Default::default()
    });
    let q = c.decode(text).unwrap();
    assert_eq!(
        q,
        c.decode("tickets where (points=1 or points=2) and team=blue and stage=complete")
            .unwrap()
    );
    assert_eq!(q, c.decode(&c.encode(&q)).unwrap());
}

#[test]
fn normalized_enum_members_only() {
    let strict = language(Default::default());
    let c = language(CodecErgonomics {
        normalize_enum_hyphens: true,
        ..Default::default()
    });
    for text in [
        "tickets where stage=in-progress",
        "tickets where stage in (In-Progress,complete)",
    ] {
        assert!(strict.decode(text).is_err());
        let q = c.decode(text).unwrap();
        assert_eq!(q, c.decode(&c.encode(&q)).unwrap());
        assert!(c.encode(&q).contains("in_progress"));
    }
    assert_eq!(
        c.decode("tickets where team=in-progress").unwrap(),
        strict.decode("tickets where team=in-progress").unwrap()
    );
}

#[test]
fn analytic_keywords_are_opt_in_and_round_trip() {
    let opts = CodecErgonomics {
        analytics: true,
        ..Default::default()
    };
    let host = || {
        Codec::builder()
            .schema("tickets", &[], Ticket::schema())
            .clause(Clause::keyword("aggregate"))
    };
    assert_eq!(
        host()
            .build()
            .unwrap()
            .decode("tickets aggregate count")
            .unwrap()
            .clauses
            .value("aggregate"),
        Some("count")
    );
    assert!(host().ergonomics(opts).build().is_err());
    let c = Codec::builder()
        .schema("tickets", &[], Ticket::schema())
        .ergonomics(opts)
        .column_alias("tickets", "value", "points")
        .build()
        .unwrap();
    for text in [
        "tickets groupby team aggregate count",
        "tickets aggregate count",
        r#"tickets group_by team aggregate '{"n":{"op":"count"},"total":{"op":"sum","field":"value"}}' orderby total desc take 3"#,
    ] {
        assert!(language(Default::default()).decode(text).is_err());
        let q = c.decode(text).unwrap();
        assert_eq!(q, c.decode(&c.encode(&q)).unwrap());
        assert!(q.clauses.is_empty());
    }
    let q = c
        .decode(r#"tickets groupby team aggregate '{"total":{"op":"sum","field":"value"}}'"#)
        .unwrap();
    let permit = Permit::<Ticket>::unrestricted();
    let prepared = permit
        .answers(WireLimits::default())
        .compile(&q.query)
        .unwrap();
    let rows = [
        Ticket {
            team: "blue".into(),
            points: 3,
            stage: Stage::Complete,
            memo: String::new(),
        },
        Ticket {
            team: "blue".into(),
            points: 2,
            stage: Stage::InProgress,
            memo: String::new(),
        },
    ];
    assert_eq!(
        rows.ask(&prepared).unwrap(),
        WireResponse::Groups(vec![serde_json::json!({"team":"blue","total":5})])
    );
    for bad in [
        "tickets aggregate bad",
        "tickets aggregate count aggregate count",
        "tickets groupby team group_by team",
        r#"tickets aggregate '{"bad":{"op":"sum"}}'"#,
    ] {
        assert!(c.decode(bad).is_err());
    }
}

#[test]
fn grouping_and_measure_hints_only_offer_usable_columns() {
    struct Limits;
    impl GuardContributor<()> for Limits {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            match (col.path.as_slice(), usage) {
                (["memo"], _)
                | (["points"], ColumnUsage::Filter)
                | (["stage"], ColumnUsage::Sort) => AccessDecision::Deny("restricted".into()),
                _ => AccessDecision::Permit,
            }
        }
    }
    let permit = Permit::<Ticket>::from_guard(Guard::new().with(Limits), ());
    let c = Codec::builder()
        .questions("tickets", &[], &permit.answers(WireLimits::default()))
        .ergonomics(CodecErgonomics {
            analytics: true,
            ..Default::default()
        })
        .column_alias("tickets", "score", "points")
        .build()
        .unwrap();
    for (text, expected) in [
        ("tickets groupby score", "group_by"),
        (
            r#"tickets aggregate '{"n":{"op":"sum","field":"score"}}'"#,
            "aggregate",
        ),
    ] {
        let CodecError::DisallowedField {
            clause,
            valid_fields,
            ..
        } = c.decode(text).unwrap_err()
        else {
            panic!()
        };
        assert_eq!(clause, expected);
        assert!(valid_fields.iter().any(|name| name == "team"));
        assert!(
            !valid_fields
                .iter()
                .any(|name| matches!(name.as_str(), "points" | "memo"))
        );
        assert_eq!(
            valid_fields.iter().any(|name| name == "stage"),
            expected == "aggregate"
        );
    }
    assert!(matches!(
        c.decode("tickets groupby memo"),
        Err(CodecError::UnknownField { .. })
    ));
}
