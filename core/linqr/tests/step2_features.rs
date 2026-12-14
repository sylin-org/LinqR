use linqr::prelude::*;
use linqr::ir::{Delta, EvalError};

// ============================================================================
// 1. Wide 150-column entity (A3) — compiles WITHOUT `#![recursion_limit]`
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct Wide150 {
    f000: u64, f001: u64, f002: u64, f003: u64, f004: u64,
    f005: u64, f006: u64, f007: u64, f008: u64, f009: u64,
    f010: u64, f011: u64, f012: u64, f013: u64, f014: u64,
    f015: u64, f016: u64, f017: u64, f018: u64, f019: u64,
    f020: u64, f021: u64, f022: u64, f023: u64, f024: u64,
    f025: u64, f026: u64, f027: u64, f028: u64, f029: u64,

    f030: i64, f031: i64, f032: i64, f033: i64, f034: i64,
    f035: i64, f036: i64, f037: i64, f038: i64, f039: i64,
    f040: i64, f041: i64, f042: i64, f043: i64, f044: i64,
    f045: i64, f046: i64, f047: i64, f048: i64, f049: i64,
    f050: i64, f051: i64, f052: i64, f053: i64, f054: i64,
    f055: i64, f056: i64, f057: i64, f058: i64, f059: i64,

    f060: i32, f061: i32, f062: i32, f063: i32, f064: i32,
    f065: i32, f066: i32, f067: i32, f068: i32, f069: i32,
    f070: i32, f071: i32, f072: i32, f073: i32, f074: i32,
    f075: i32, f076: i32, f077: i32, f078: i32, f079: i32,
    f080: i32, f081: i32, f082: i32, f083: i32, f084: i32,

    f085: f64, f086: f64, f087: f64, f088: f64, f089: f64,
    f090: f64, f091: f64, f092: f64, f093: f64, f094: f64,
    f095: f64, f096: f64, f097: f64, f098: f64, f099: f64,
    f100: f64, f101: f64, f102: f64, f103: f64, f104: f64,

    f105: String, f106: String, f107: String, f108: String, f109: String,
    f110: String, f111: String, f112: String, f113: String, f114: String,
    f115: String, f116: String, f117: String, f118: String, f119: String,
    f120: String, f121: String, f122: String, f123: String, f124: String,

    f125: Option<i64>, f126: Option<i64>, f127: Option<i64>, f128: Option<i64>,
    f129: Option<i64>, f130: Option<i64>, f131: Option<i64>, f132: Option<i64>,
    f133: Option<i64>, f134: Option<i64>, f135: Option<i64>, f136: Option<i64>,
    f137: Option<i64>, f138: Option<i64>, f139: Option<i64>, f140: Option<i64>,
    f141: Option<i64>, f142: Option<i64>, f143: Option<i64>, f144: Option<i64>,
    f145: Option<i64>, f146: Option<i64>,

    flag_a: bool,
    flag_b: bool,
    flag_c: bool,
}

fn make_wide150(id: u64, active: bool, tag: &str, opt: Option<i64>) -> Wide150 {
    Wide150 {
        f000: id, f001: 1, f002: 2, f003: 3, f004: 4,
        f005: 5, f006: 6, f007: 7, f008: 8, f009: 9,
        f010: 10, f011: 11, f012: 12, f013: 13, f014: 14,
        f015: 15, f016: 16, f017: 17, f018: 18, f019: 19,
        f020: 20, f021: 21, f022: 22, f023: 23, f024: 24,
        f025: 25, f026: 26, f027: 27, f028: 28, f029: 29,

        f030: 30, f031: 31, f032: 32, f033: 33, f034: 34,
        f035: 35, f036: 36, f037: 37, f038: 38, f039: 39,
        f040: 40, f041: 41, f042: 42, f043: 43, f044: 44,
        f045: 45, f046: 46, f047: 47, f048: 48, f049: 49,
        f050: 50, f051: 51, f052: 52, f053: 53, f054: 54,
        f055: 55, f056: 56, f057: 57, f058: 58, f059: 59,

        f060: 60, f061: 61, f062: 62, f063: 63, f064: 64,
        f065: 65, f066: 66, f067: 67, f068: 68, f069: 69,
        f070: 70, f071: 71, f072: 72, f073: 73, f074: 74,
        f075: 75, f076: 76, f077: 77, f078: 78, f079: 79,
        f080: 80, f081: 81, f082: 82, f083: 83, f084: id as i32 * 10,

        f085: 1.5, f086: 2.5, f087: 3.5, f088: 4.5, f089: 5.5,
        f090: 6.5, f091: 7.5, f092: 8.5, f093: 9.5, f094: 10.5,
        f095: 11.5, f096: 12.5, f097: 13.5, f098: 14.5, f099: 15.5,
        f100: 16.5, f101: 17.5, f102: 18.5, f103: 19.5, f104: 20.5,

        f105: tag.into(), f106: "s".into(), f107: "s".into(), f108: "s".into(), f109: "s".into(),
        f110: "s".into(), f111: "s".into(), f112: "s".into(), f113: "s".into(), f114: "s".into(),
        f115: "s".into(), f116: "s".into(), f117: "s".into(), f118: "s".into(), f119: "s".into(),
        f120: "s".into(), f121: "s".into(), f122: "s".into(), f123: "s".into(), f124: tag.into(),

        f125: opt, f126: None, f127: None, f128: None,
        f129: None, f130: None, f131: None, f132: None,
        f133: None, f134: None, f135: None, f136: None,
        f137: None, f138: None, f139: None, f140: None,
        f141: None, f142: None, f143: None, f144: None,
        f145: None, f146: opt,

        flag_a: active,
        flag_b: !active,
        flag_c: active && opt.is_some(),
    }
}

#[test]
fn wide_150_column_entity_compiles_and_queries_in_both_frontends() {
    assert_eq!(Wide150::LEAVES, 150);
    let rows = vec![
        make_wide150(1, true, "alpha", Some(42)),
        make_wide150(2, true, "beta", None),
        make_wide150(3, false, "gamma", Some(99)),
    ];

    let plain = Wide150::plan()
        .query(|r| r.flag_a && !r.flag_b && r.flag_c && r.f084 >= 10 && r.f146 >= Some(40))
        .select(|r| (r.f000, r.f124, r.f146));
    let explicit = Wide150::plan()
        .query(q!(|r| r.flag_a && !r.flag_b && r.flag_c && r.f084 >= 10 && r.f146 >= Some(40)))
        .select(q!(|r| (r.f000, r.f124, r.f146)));
    assert_eq!(plain.describe(), explicit.describe());

    let expected = vec![(1u64, "alpha".to_owned(), Some(42i64))];
    assert_eq!(rows.apply(&plain).all().run().unwrap(), expected);
    assert_eq!(rows.apply(&explicit).all().run().unwrap(), expected);
    assert_eq!(
        rows.query(|r| r.f105.starts_with("be") && r.f085 > 1.0 && r.f030 == 30)
            .select(|r| r.f000)
            .all()
            .run()
            .unwrap(),
        vec![2]
    );
    assert_eq!(
        rows.query(q!(|r| r.f105.starts_with("be") && r.f085 > 1.0 && r.f030 == 30))
            .select(q!(|r| r.f000))
            .all()
            .run()
            .unwrap(),
        vec![2]
    );
}

// ============================================================================
// 2. Filter algebra & filter! (DX1)
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct Ticket {
    id: u64,
    open: bool,
    points: i64,
}

#[test]
fn filter_macro_and_boolean_algebra_compose_cleanly() {
    let rows = vec![
        Ticket { id: 1, open: true, points: 2 },
        Ticket { id: 2, open: true, points: 8 },
        Ticket { id: 3, open: false, points: 10 },
        Ticket { id: 4, open: false, points: 1 },
    ];

    let a = filter!(Ticket => |t| t.open);
    let b = Ticket::filter(|t| t.points >= 5);

    let both = &a & &b;
    let either = &a | &b;
    let closed = !&a;
    for eligible in [b.clone(), Ticket::filter(q!(|t| t.points >= 5))] {
        assert_eq!(
            rows.apply(&eligible.except(&a))
                .select(|t| t.id)
                .all()
                .run(),
            Ok(vec![3])
        );
        assert_eq!(
            rows.apply(&a.except(&eligible))
                .select(|t| t.id)
                .all()
                .run(),
            Ok(vec![1])
        );
        assert_eq!(rows.apply(&a.except(&a)).count().run(), Ok(0));
    }

    assert_eq!(rows.apply(&both).select(|t| t.id).all().run().unwrap(), vec![2]);
    assert_eq!(rows.apply(&either).select(|t| t.id).all().run().unwrap(), vec![1, 2, 3]);
    assert_eq!(rows.apply(&closed).select(|t| t.id).all().run().unwrap(), vec![3, 4]);
}

// ============================================================================
// 3. Filter::matches & Filter::transition (A7 / S4) without PartialEq on entity
// ============================================================================

// Intentionally does NOT derive PartialEq: transition compares column scalars.
#[derive(Queryable, Debug)]
struct AlertRow {
    id: u64,
    active: bool,
    severity: i64,
    note: Option<String>,
}

#[test]
fn filter_matches_and_transition_classify_deltas_without_partial_eq() {
    let urgent = filter!(AlertRow => |a| a.active && a.severity >= 5);

    let cold = AlertRow { id: 1, active: false, severity: 2, note: None };
    let cold_2 = AlertRow { id: 1, active: false, severity: 4, note: Some("ignored".into()) };
    let hot_1 = AlertRow { id: 1, active: true, severity: 5, note: Some("v1".into()) };
    let hot_same = AlertRow { id: 1, active: true, severity: 5, note: Some("v1".into()) };
    let hot_2 = AlertRow { id: 1, active: true, severity: 9, note: Some("v2".into()) };

    assert_eq!(urgent.matches(&cold), Ok(false));
    assert_eq!(urgent.matches(&hot_1), Ok(true));

    // Unmatched -> None
    assert!(matches!(urgent.transition(Some(&cold), Some(&cold_2)), Ok(None)));
    // Unchanged -> None
    assert!(matches!(urgent.transition(Some(&hot_1), Some(&hot_same)), Ok(None)));
    // Entered
    assert!(matches!(
        urgent.transition(Some(&cold), Some(&hot_1)),
        Ok(Some(Delta::Entered(r))) if r.id == 1 && r.severity == 5
    ));
    assert!(matches!(
        urgent.transition(None::<&AlertRow>, Some(&hot_1)),
        Ok(Some(Delta::Entered(r))) if r.id == 1
    ));
    // Modified
    assert!(matches!(
        urgent.transition(Some(&hot_1), Some(&hot_2)),
        Ok(Some(Delta::Modified { before, after })) if before.severity == 5 && after.severity == 9
    ));
    // Exited
    assert!(matches!(
        urgent.transition(Some(&hot_2), Some(&cold)),
        Ok(Some(Delta::Exited(r))) if r.severity == 9
    ));
    assert!(matches!(
        urgent.transition(Some(&hot_2), None::<&AlertRow>),
        Ok(Some(Delta::Exited(r))) if r.id == 1
    ));
}

// ============================================================================
// 4. Declarative #[rules] with #[must] & #[should] + doc harvesting (DX2)
// ============================================================================

#[cfg(feature = "policy")]
mod policy_tests {
    use super::*;

    #[derive(Queryable, Debug, PartialEq)]
    struct Order {
        id: u64,
        total: i64,
    }

    #[rules]
    #[allow(dead_code)]
    impl Order {
        /// Order total must be positive
        #[must("ORD_POS")]
        pub fn positive_total(&self) -> bool {
            self.total > 0
        }

        #[should("ORD_LARGE", "Large order requires review")]
        pub fn not_huge(&self) -> bool {
            self.total <= 10_000
        }
    }

    #[test]
    fn declarative_rules_harvest_docs_validate_and_explain_clauses() {
        let policy = Order::policy();
        assert_eq!(policy.len(), 2);

        let valid = Order { id: 1, total: 250 };
        let large = Order { id: 2, total: 25_000 };
        let invalid = Order { id: 3, total: -15 };

        assert_eq!((&valid).validate(&policy).unwrap(), &Order { id: 1, total: 250 });
        assert!(policy.explain(&valid).is_empty());

        // `#[should]` surfaces in `explain`, while `validate` enforces `#[must]` rules.
        assert!((&large).validate(&policy).is_ok());
        let warnings = policy.explain(&large);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "ORD_LARGE");
        assert_eq!(warnings[0].severity, RuleSeverity::Warn);
        assert_eq!(warnings[0].description, "Large order requires review");
        assert!(!warnings[0].clauses.is_empty());

        let linqr::policy::Rejected::Violations {
            value: rejected_order,
            violations,
        } = invalid.validate(&policy).unwrap_err()
        else {
            panic!("expected an ordinary rejection")
        };
        assert_eq!(rejected_order.id, 3);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].code, "ORD_POS");
        assert_eq!(violations[0].severity, RuleSeverity::Must);
        assert_eq!(violations[0].description, "Order total must be positive");
        assert!(!violations[0].clauses.is_empty());
        assert!(!violations[0].clauses[0].passed);

        let explained = policy.explain(&rejected_order);
        assert_eq!(explained.len(), 1);
        assert_eq!(explained[0].code, "ORD_POS");
        assert_eq!(explained[0].description, "Order total must be positive");
        assert!(!explained[0].clauses.is_empty());
    }
}

// ============================================================================
// 5. Expression parity (DX7) in BOTH unadorned and q! frontends
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct Metrics {
    id: u64,
    small: i32,
    unsigned: u32,
    rate: f64,
    opt_score: Option<i64>,
    opt_tag: Option<String>,
    label: String,
}

#[test]
fn i32_u32_and_f64_arithmetic_and_lhs_literals_agree_across_frontends() {
    let rows = vec![
        Metrics {
            id: 1,
            small: 25,
            unsigned: 4,
            rate: 2.0,
            opt_score: Some(15),
            opt_tag: Some("alpha".into()),
            label: "Pre_Linq_fix.rs".into(),
        },
        Metrics {
            id: 2,
            small: -10,
            unsigned: 5,
            rate: 4.0,
            opt_score: None,
            opt_tag: Some("zeta".into()),
            label: "other.txt".into(),
        },
    ];

    macro_rules! check_select {
        ($r:ident, $body:expr) => {{
            let plain = Metrics::plan().select(|$r| $body);
            let explicit = Metrics::plan().select(q!(|$r| $body));
            assert_eq!(plain.describe(), explicit.describe());
            assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
            let lhs = rows.apply(&plain).all().run().unwrap();
            let rhs = rows.apply(&explicit).all().run().unwrap();
            assert_eq!(lhs, rhs);
            lhs
        }};
    }

    // i32 arithmetic (including LHS literal)
    assert_eq!(check_select!(r, r.small + 5i32), vec![30, -5]);
    assert_eq!(check_select!(r, 100i32 - r.small), vec![75, 110]);
    assert_eq!(check_select!(r, r.small * 3i32), vec![75, -30]);
    assert_eq!(check_select!(r, 100i32 / r.small), vec![4, -10]);

    // u32 arithmetic (including LHS literal)
    assert_eq!(check_select!(r, r.unsigned + 6u32), vec![10, 11]);
    assert_eq!(check_select!(r, 20u32 - r.unsigned), vec![16, 15]);
    assert_eq!(check_select!(r, r.unsigned * 3u32), vec![12, 15]);
    assert_eq!(check_select!(r, 100u32 / r.unsigned), vec![25, 20]);

    // f64 arithmetic (including LHS literal)
    assert_eq!(check_select!(r, r.rate + 1.5f64), vec![3.5, 5.5]);
    assert_eq!(check_select!(r, 10.0f64 - r.rate), vec![8.0, 6.0]);
    assert_eq!(check_select!(r, r.rate * 2.5f64), vec![5.0, 10.0]);
    assert_eq!(check_select!(r, 10.0f64 / r.rate), vec![5.0, 2.5]);

    // DivisionByZero on f64 0.0
    let zero_rows = vec![Metrics {
        id: 3,
        small: 1,
        unsigned: 1,
        rate: 0.0,
        opt_score: None,
        opt_tag: None,
        label: String::new(),
    }];
    let plain_div = Metrics::plan().select(|r| 10.0f64 / r.rate);
    let explicit_div = Metrics::plan().select(q!(|r| 10.0f64 / r.rate));
    assert_eq!(plain_div.describe(), explicit_div.describe());
    assert_eq!(zero_rows.apply(&plain_div).all().run(), Err(EvalError::DivisionByZero));
    assert_eq!(zero_rows.apply(&explicit_div).all().run(), Err(EvalError::DivisionByZero));
}

#[test]
fn option_ordered_comparisons_and_string_methods_agree_across_frontends() {
    let rows = vec![
        Metrics {
            id: 1,
            small: 1,
            unsigned: 1,
            rate: 1.0,
            opt_score: Some(10),
            opt_tag: Some("alpha".into()),
            label: "Pre_Linq_fix.rs".into(),
        },
        Metrics {
            id: 2,
            small: 2,
            unsigned: 2,
            rate: 1.0,
            opt_score: Some(5),
            opt_tag: Some("omega".into()),
            label: "PRE-linq-FIX".into(),
        },
        Metrics {
            id: 3,
            small: 3,
            unsigned: 3,
            rate: 1.0,
            opt_score: None,
            opt_tag: None,
            label: "HeLLo".into(),
        },
    ];

    macro_rules! check_filter {
        ($r:ident, $pred:expr, $expected:expr) => {{
            let plain = Metrics::plan().query(|$r| $pred);
            let explicit = Metrics::plan().query(q!(|$r| $pred));
            assert_eq!(plain.describe(), explicit.describe());
            assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
            let expected: Vec<u64> = $expected;
            assert_eq!(rows.apply(&plain).select(|r| r.id).all().run().unwrap(), expected);
            assert_eq!(rows.apply(&explicit).select(q!(|r| r.id)).all().run().unwrap(), expected);
        }};
    }

    // Option<i64> ordered comparisons and Option<String> equality; None yields false for ordering
    check_filter!(r, r.opt_score >= Some(10), vec![1]);
    check_filter!(r, r.opt_score < Some(10), vec![2]);
    check_filter!(r, r.opt_tag == Some("alpha"), vec![1]);
    check_filter!(r, r.opt_tag == None, vec![3]);

    // String methods
    check_filter!(r, r.label.ends_with(".rs"), vec![1]);
    check_filter!(r, r.label.icontains("linq"), vec![1, 2]);
    check_filter!(r, r.label.istarts_with("pre"), vec![1, 2]);
    check_filter!(r, r.label.iends_with("fix"), vec![2]);
    check_filter!(r, r.label.ieq("hello"), vec![3]);

    let lower_plain = Metrics::plan().select(|r| r.label.to_lowercase());
    let lower_q = Metrics::plan().select(q!(|r| r.label.to_lowercase()));
    assert_eq!(lower_plain.describe(), lower_q.describe());
    assert_eq!(
        rows.apply(&lower_plain).all().run().unwrap(),
        vec!["pre_linq_fix.rs", "pre-linq-fix", "hello"]
    );
    assert_eq!(
        rows.apply(&lower_q).all().run().unwrap(),
        vec!["pre_linq_fix.rs", "pre-linq-fix", "hello"]
    );

    let upper_plain = Metrics::plan().select(|r| r.label.to_uppercase());
    let upper_q = Metrics::plan().select(q!(|r| r.label.to_uppercase()));
    assert_eq!(upper_plain.describe(), upper_q.describe());
    assert_eq!(
        rows.apply(&upper_plain).all().run().unwrap(),
        vec!["PRE_LINQ_FIX.RS", "PRE-LINQ-FIX", "HELLO"]
    );
    assert_eq!(
        rows.apply(&upper_q).all().run().unwrap(),
        vec!["PRE_LINQ_FIX.RS", "PRE-LINQ-FIX", "HELLO"]
    );
}

#[derive(Queryable, Debug, Clone, PartialEq)]
struct Audit {
    actor: String,
    score: i64,
    note: Option<String>,
}

#[derive(Queryable, Debug, Clone, PartialEq)]
struct Doc {
    id: u64,
    audit: Option<Audit>,
}

#[test]
fn option_nested_struct_predicates_and_round_trip_decoding() {
    let docs = vec![
        Doc {
            id: 1,
            audit: Some(Audit {
                actor: "leo".into(),
                score: 12,
                note: None,
            }),
        },
        Doc {
            id: 2,
            audit: Some(Audit {
                actor: "ada".into(),
                score: 4,
                note: Some("reviewed".into()),
            }),
        },
        Doc { id: 3, audit: None },
    ];

    macro_rules! check_doc {
        ($d:ident, $pred:expr, $expected:expr) => {{
            let plain = Doc::plan().query(|$d| $pred);
            let explicit = Doc::plan().query(q!(|$d| $pred));
            assert_eq!(plain.describe(), explicit.describe());
            assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
            let expected: Vec<u64> = $expected;
            assert_eq!(docs.apply(&plain).select(|d| d.id).all().run().unwrap(), expected);
            assert_eq!(docs.apply(&explicit).select(q!(|d| d.id)).all().run().unwrap(), expected);
        }};
    }

    check_doc!(d, d.audit.is_some(), vec![1, 2]);
    check_doc!(d, d.audit.is_none(), vec![3]);
    check_doc!(d, d.audit.score >= Some(10), vec![1]);
    check_doc!(d, d.audit.actor == Some("leo"), vec![1]);
    check_doc!(d, d.audit.note == None, vec![1, 3]);

    // Round-trip decoding of Some(Audit { .. }) and None via FromRow / all().run()
    let decoded_refs = docs.query(|d| d.id >= 1).all().run().unwrap();
    assert_eq!(decoded_refs, vec![&docs[0], &docs[1], &docs[2]]);

    let projected_plain = docs
        .select(|d| (d.id, d.audit.actor, d.audit.score, d.audit.note))
        .all()
        .run()
        .unwrap();
    let projected_q = docs
        .select(q!(|d| (d.id, d.audit.actor, d.audit.score, d.audit.note)))
        .all()
        .run()
        .unwrap();
    assert_eq!(projected_plain, projected_q);
    assert_eq!(
        projected_plain,
        vec![
            (1, Some("leo".into()), Some(12), None),
            (2, Some("ada".into()), Some(4), Some("reviewed".into())),
            (3, None, None, None),
        ]
    );

    let round_tripped: Vec<Doc> = docs
        .iter()
        .map(|d| Doc::try_from_row(&mut d.try_leaf_scalars().unwrap().into_iter()).unwrap())
        .collect();
    assert_eq!(round_tripped, docs);
}

// ============================================================================
// 6. Clean #[derive(Projection)] (DX8)
// ============================================================================

#[derive(Projection, Debug, PartialEq)]
struct Summary {
    id: u64,
    doubled: i64,
}

#[test]
fn clean_projection_syntax_agrees_between_frontends() {
    let rows = vec![
        Ticket { id: 1, open: true, points: 3 },
        Ticket { id: 2, open: false, points: 7 },
    ];

    let plain = rows.select(|r| Summary(r.id, r.points * 2)).all().run().unwrap();
    let explicit = rows
        .select(q!(|r| Summary {
            id: r.id,
            doubled: r.points * 2
        }))
        .all()
        .run()
        .unwrap();

    assert_eq!(plain, explicit);
    assert_eq!(
        plain,
        vec![
            Summary { id: 1, doubled: 6 },
            Summary { id: 2, doubled: 14 },
        ]
    );
}

// ============================================================================
// 7. Unified Permit<T> (S3, #[cfg(feature = "guard")])
// ============================================================================

#[cfg(feature = "guard")]
mod guard_tests {
    use super::*;
    use linqr::entity::ColumnDef;
    use linqr::guard::{
        AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError,
    };

    #[guard]
    #[derive(Queryable, Debug, PartialEq)]
    struct User {
        id: u64,
        tenant_id: u64,
        #[guard(class = "pii.email", veil = "email")]
        email: String,
    }

    #[derive(Clone, Copy)]
    enum Role {
        Viewer,
        Admin,
    }

    struct EmailGuard;
    impl GuardContributor<Role> for EmailGuard {
        fn check_column(
            &self,
            column: &ColumnDef,
            usage: ColumnUsage,
            role: &Role,
        ) -> AccessDecision {
            if column.note("guard", "class") != Some("pii.email") {
                return AccessDecision::Abstain;
            }
            match (role, usage) {
                (Role::Admin, _) => AccessDecision::Permit,
                (Role::Viewer, _) => AccessDecision::Deny("pii.email denied for Viewer".into()),
            }
        }
    }

    #[test]
    fn permit_enforces_both_row_isolation_and_column_denial() {
        let rows = vec![
            User { id: 1, tenant_id: 1, email: "a@t1.example".into() },
            User { id: 2, tenant_id: 2, email: "b@t2.example".into() },
            User { id: 3, tenant_id: 1, email: "c@t1.example".into() },
        ];

        let tenant_filter = filter!(User => |u| u.tenant_id == 1);
        let guard = Guard::allow_unclassified().with(EmailGuard);
        let permit = Permit::new(tenant_filter.clone(), guard.clone(), Role::Viewer);

        // Allowed column (id) respects tenant row scope and cannot escape via .or or .take.
        let allowed = rows
            .as_slice()
            .permit(&permit)
            .query(|u| u.id == 1)
            .or(|u| u.tenant_id == 2)
            .take(10)
            .select(|u| u.id)
            .all()
            .run()
            .unwrap();
        assert_eq!(allowed, vec![1]);

        let all_tenant_ids = rows
            .as_slice()
            .permit(&permit)
            .take(10)
            .select(|u| u.id)
            .all()
            .run()
            .unwrap();
        assert_eq!(all_tenant_ids, vec![1, 3]);

        // Disallowed column (email) is rejected with GuardedError::Denied.
        let denied_proj = rows
            .as_slice()
            .permit(&permit)
            .select(|u| u.email)
            .all()
            .run();
        assert!(matches!(
            denied_proj,
            Err(GuardedError::Denied(ref d)) if d.field == "email" && d.usage == ColumnUsage::Project
        ));

        let denied_whole = rows.as_slice().permit(&permit).query(|_| true).all().run();
        assert!(matches!(denied_whole, Err(GuardedError::Denied(_))));

        // Privileged role can project email, still isolated to tenant 1.
        let admin_permit = Permit::new(tenant_filter, guard, Role::Admin);
        let emails = rows
            .as_slice()
            .permit(&admin_permit)
            .query(|u| u.id >= 1)
            .or(|u| u.tenant_id == 2)
            .select(|u| u.email)
            .all()
            .run()
            .unwrap();
        assert_eq!(emails, vec!["a@t1.example", "c@t1.example"]);
    }
}

// ============================================================================
// 8. linqr::verify (#[cfg(feature = "verify")])
// ============================================================================

#[cfg(feature = "verify")]
mod verify_tests {
    use super::*;
    use linqr::verify::{self, Proof, Satisfiability};

    #[test]
    fn verify_checks_equivalence_implication_and_satisfiability() {
        let a = filter!(Ticket => |t| t.open && t.points > 4);
        let b = Ticket::filter(|t| t.points >= 5 && t.open);
        let wider = filter!(Ticket => |t| t.open);
        let impossible = filter!(Ticket => |t| t.points > 10 && t.points < 11);

        assert_eq!(verify::are_equivalent(&a, &b), Proof::Proven);
        assert!(matches!(verify::are_equivalent(&a, &wider), Proof::Counterexample(_)));

        assert_eq!(verify::implies(&a, &wider), Proof::Proven);
        assert!(matches!(verify::implies(&wider, &a), Proof::Counterexample(_)));

        assert!(matches!(verify::is_satisfiable(&a), Satisfiability::Satisfiable(_)));
        assert_eq!(verify::is_satisfiable(&impossible), Satisfiability::Unsatisfiable);
    }
}
