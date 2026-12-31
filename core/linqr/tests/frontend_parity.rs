use linqr::ir::{Delta, EvalError};
use linqr::prelude::*;

// ============================================================================
// 1. Wide 150-column entity (A3) — compiles WITHOUT `#![recursion_limit]`
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct Wide150 {
    f000: u64,
    f001: u64,
    f002: u64,
    f003: u64,
    f004: u64,
    f005: u64,
    f006: u64,
    f007: u64,
    f008: u64,
    f009: u64,
    f010: u64,
    f011: u64,
    f012: u64,
    f013: u64,
    f014: u64,
    f015: u64,
    f016: u64,
    f017: u64,
    f018: u64,
    f019: u64,
    f020: u64,
    f021: u64,
    f022: u64,
    f023: u64,
    f024: u64,
    f025: u64,
    f026: u64,
    f027: u64,
    f028: u64,
    f029: u64,

    f030: i64,
    f031: i64,
    f032: i64,
    f033: i64,
    f034: i64,
    f035: i64,
    f036: i64,
    f037: i64,
    f038: i64,
    f039: i64,
    f040: i64,
    f041: i64,
    f042: i64,
    f043: i64,
    f044: i64,
    f045: i64,
    f046: i64,
    f047: i64,
    f048: i64,
    f049: i64,
    f050: i64,
    f051: i64,
    f052: i64,
    f053: i64,
    f054: i64,
    f055: i64,
    f056: i64,
    f057: i64,
    f058: i64,
    f059: i64,

    f060: i32,
    f061: i32,
    f062: i32,
    f063: i32,
    f064: i32,
    f065: i32,
    f066: i32,
    f067: i32,
    f068: i32,
    f069: i32,
    f070: i32,
    f071: i32,
    f072: i32,
    f073: i32,
    f074: i32,
    f075: i32,
    f076: i32,
    f077: i32,
    f078: i32,
    f079: i32,
    f080: i32,
    f081: i32,
    f082: i32,
    f083: i32,
    f084: i32,

    f085: f64,
    f086: f64,
    f087: f64,
    f088: f64,
    f089: f64,
    f090: f64,
    f091: f64,
    f092: f64,
    f093: f64,
    f094: f64,
    f095: f64,
    f096: f64,
    f097: f64,
    f098: f64,
    f099: f64,
    f100: f64,
    f101: f64,
    f102: f64,
    f103: f64,
    f104: f64,

    f105: String,
    f106: String,
    f107: String,
    f108: String,
    f109: String,
    f110: String,
    f111: String,
    f112: String,
    f113: String,
    f114: String,
    f115: String,
    f116: String,
    f117: String,
    f118: String,
    f119: String,
    f120: String,
    f121: String,
    f122: String,
    f123: String,
    f124: String,

    f125: Option<i64>,
    f126: Option<i64>,
    f127: Option<i64>,
    f128: Option<i64>,
    f129: Option<i64>,
    f130: Option<i64>,
    f131: Option<i64>,
    f132: Option<i64>,
    f133: Option<i64>,
    f134: Option<i64>,
    f135: Option<i64>,
    f136: Option<i64>,
    f137: Option<i64>,
    f138: Option<i64>,
    f139: Option<i64>,
    f140: Option<i64>,
    f141: Option<i64>,
    f142: Option<i64>,
    f143: Option<i64>,
    f144: Option<i64>,
    f145: Option<i64>,
    f146: Option<i64>,

    flag_a: bool,
    flag_b: bool,
    flag_c: bool,
}

fn make_wide150(id: u64, active: bool, tag: &str, opt: Option<i64>) -> Wide150 {
    Wide150 {
        f000: id,
        f001: 1,
        f002: 2,
        f003: 3,
        f004: 4,
        f005: 5,
        f006: 6,
        f007: 7,
        f008: 8,
        f009: 9,
        f010: 10,
        f011: 11,
        f012: 12,
        f013: 13,
        f014: 14,
        f015: 15,
        f016: 16,
        f017: 17,
        f018: 18,
        f019: 19,
        f020: 20,
        f021: 21,
        f022: 22,
        f023: 23,
        f024: 24,
        f025: 25,
        f026: 26,
        f027: 27,
        f028: 28,
        f029: 29,

        f030: 30,
        f031: 31,
        f032: 32,
        f033: 33,
        f034: 34,
        f035: 35,
        f036: 36,
        f037: 37,
        f038: 38,
        f039: 39,
        f040: 40,
        f041: 41,
        f042: 42,
        f043: 43,
        f044: 44,
        f045: 45,
        f046: 46,
        f047: 47,
        f048: 48,
        f049: 49,
        f050: 50,
        f051: 51,
        f052: 52,
        f053: 53,
        f054: 54,
        f055: 55,
        f056: 56,
        f057: 57,
        f058: 58,
        f059: 59,

        f060: 60,
        f061: 61,
        f062: 62,
        f063: 63,
        f064: 64,
        f065: 65,
        f066: 66,
        f067: 67,
        f068: 68,
        f069: 69,
        f070: 70,
        f071: 71,
        f072: 72,
        f073: 73,
        f074: 74,
        f075: 75,
        f076: 76,
        f077: 77,
        f078: 78,
        f079: 79,
        f080: 80,
        f081: 81,
        f082: 82,
        f083: 83,
        f084: id as i32 * 10,

        f085: 1.5,
        f086: 2.5,
        f087: 3.5,
        f088: 4.5,
        f089: 5.5,
        f090: 6.5,
        f091: 7.5,
        f092: 8.5,
        f093: 9.5,
        f094: 10.5,
        f095: 11.5,
        f096: 12.5,
        f097: 13.5,
        f098: 14.5,
        f099: 15.5,
        f100: 16.5,
        f101: 17.5,
        f102: 18.5,
        f103: 19.5,
        f104: 20.5,

        f105: tag.into(),
        f106: "s".into(),
        f107: "s".into(),
        f108: "s".into(),
        f109: "s".into(),
        f110: "s".into(),
        f111: "s".into(),
        f112: "s".into(),
        f113: "s".into(),
        f114: "s".into(),
        f115: "s".into(),
        f116: "s".into(),
        f117: "s".into(),
        f118: "s".into(),
        f119: "s".into(),
        f120: "s".into(),
        f121: "s".into(),
        f122: "s".into(),
        f123: "s".into(),
        f124: tag.into(),

        f125: opt,
        f126: None,
        f127: None,
        f128: None,
        f129: None,
        f130: None,
        f131: None,
        f132: None,
        f133: None,
        f134: None,
        f135: None,
        f136: None,
        f137: None,
        f138: None,
        f139: None,
        f140: None,
        f141: None,
        f142: None,
        f143: None,
        f144: None,
        f145: None,
        f146: opt,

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
        .query(q!(|r| r.flag_a
            && !r.flag_b
            && r.flag_c
            && r.f084 >= 10
            && r.f146 >= Some(40)))
        .select(q!(|r| (r.f000, r.f124, r.f146)));
    assert_eq!(plain.describe(), explicit.describe());

    let expected = vec![(1u64, "alpha".to_owned(), Some(42i64))];
    assert_eq!(plain.on(&rows).all().unwrap(), expected);
    assert_eq!(explicit.on(&rows).all().unwrap(), expected);
    assert_eq!(
        rows.query(|r| r.f105.starts_with("be") && r.f085 > 1.0 && r.f030 == 30)
            .select(|r| r.f000)
            .all()
            .unwrap(),
        vec![2]
    );
    assert_eq!(
        rows.query(q!(|r| r.f105.starts_with("be")
            && r.f085 > 1.0
            && r.f030 == 30))
            .select(q!(|r| r.f000))
            .all()
            .unwrap(),
        vec![2]
    );
}

// ============================================================================
// 2. Rule algebra and explicit capture (DX1)
// ============================================================================

#[derive(Queryable, Debug, PartialEq)]
struct Ticket {
    id: u64,
    open: bool,
    points: i64,
}

#[test]
fn a_rule_keeps_its_inputs_and_a_calculation_captures_them_per_question() -> Result<(), EvalError> {
    let rows = vec![Ticket {
        id: 1,
        open: true,
        points: 5,
    }];
    let n = std::rc::Rc::new(std::cell::Cell::new(5));
    let qualifies = Ticket::value(|t| t.points >= n.get());
    let eligible = Ticket::rule(qualifies);
    assert!(rows.query(qualifies).exists()?);
    // Owning the input makes this selector non-Copy. Both questions borrow it.
    let input = std::rc::Rc::clone(&n);
    let adjusted = Ticket::value(move |t| t.points + input.get());
    let initial = eligible.sum(&adjusted);

    n.set(6);
    assert!(eligible.matches(&rows[0])?);
    assert!(rows.every(eligible.test())?);
    assert!(!rows.query(qualifies).exists()?);
    assert!(!rows.every(qualifies)?);
    assert!(!Ticket::rule(qualifies).matches(&rows[0])?);
    assert_eq!(rows.select(qualifies).all()?, [false]);
    let explicit = Ticket::value(q!(|t| t.points >= 6));
    assert!(!rows.query(explicit).exists()?);
    assert!(!Ticket::rule(explicit).matches(&rows[0])?);
    assert_eq!(
        rows.query(explicit).count()?,
        rows.query(qualifies).count()?
    );
    assert_eq!(rows.ask(&initial)?, 10);
    assert_eq!(rows.ask(&eligible.sum(&adjusted))?, 11);
    assert_eq!(eligible.on(&rows).select(&adjusted).all()?, [11]);
    Ok(())
}

#[test]
fn one_condition_works_in_predicate_positions_and_keeps_the_right_join_role()
-> Result<(), EvalError> {
    let mut tickets = vec![
        Ticket {
            id: 1,
            open: true,
            points: 5,
        },
        Ticket {
            id: 2,
            open: true,
            points: 8,
        },
        Ticket {
            id: 3,
            open: false,
            points: 13,
        },
    ];
    let open = Ticket::rule(|t| t.open);
    let urgent = open.and(|t| t.points >= 8);
    assert!(urgent.matches(&tickets[1])?);
    assert!(!urgent.matches(&tickets[2])?);
    assert_eq!(open.on(&tickets).count()?, 2);
    assert!(!tickets.every(urgent.test())?);
    assert!(tickets.take(1).none(urgent.test())?);
    assert_eq!(tickets.take(1).query(urgent.test()).count()?, 0);
    assert_eq!(urgent.on(&tickets).take(1).count()?, 1);
    assert_eq!(tickets.unless(urgent.test()).count()?, 2);
    assert_eq!(tickets.scoped(urgent.test()).query(|_| true).count()?, 1);
    let right = urgent.test();
    let other = vec![Ticket {
        id: 2,
        open: false,
        points: 0,
    }];
    let peers = other
        .join(tickets.on(|l, r| l.id == r.id))
        .query(q!(|_, r| right(r) && r.points > 0))
        .select(|l, _| l.id)
        .all()?;
    assert_eq!(peers, [2]);
    let hidden = Ticket::rule(|t| !t.open);
    assert_eq!(tickets.query(urgent.or(hidden.test()).test()).count()?, 2);
    let window = open.order_by(|t| t.id).take(2);
    let amounts = window.select(|t| t.points);
    let high = i64::rule(|p| *p >= 8);
    assert_eq!(amounts.on(&tickets).then(&high).all()?, [8]);
    assert_eq!(amounts.on(&tickets).query(high.test()).all()?, [8]);
    assert_eq!(tickets.ask(&window.count())?, 2);
    assert_eq!(tickets.retain_matching(urgent.test())?, 2);
    assert_eq!(tickets[0].id, 2);
    Ok(())
}

#[test]
fn named_rules_and_boolean_algebra_compose_cleanly() {
    let rows = vec![
        Ticket {
            id: 1,
            open: true,
            points: 2,
        },
        Ticket {
            id: 2,
            open: true,
            points: 8,
        },
        Ticket {
            id: 3,
            open: false,
            points: 10,
        },
        Ticket {
            id: 4,
            open: false,
            points: 1,
        },
    ];

    let a = Ticket::rule(q!(|t| t.open));
    let b = Ticket::rule(|t| t.points >= 5);

    let both = &a & &b;
    let either = &a | &b;
    let closed = !&a;
    for eligible in [b.clone(), Ticket::rule(q!(|t| t.points >= 5))] {
        assert_eq!(
            rows.query(eligible.except(&a).test())
                .select(|t| t.id)
                .all(),
            Ok(vec![3])
        );
        assert_eq!(
            rows.query(a.except(&eligible).test())
                .select(|t| t.id)
                .all(),
            Ok(vec![1])
        );
        assert_eq!(rows.query(a.except(&a).test()).count(), Ok(0));
    }

    assert_eq!(
        rows.query(both.test()).select(|t| t.id).all().unwrap(),
        vec![2]
    );
    assert_eq!(
        rows.query(either.test()).select(|t| t.id).all().unwrap(),
        vec![1, 2, 3]
    );
    assert_eq!(
        rows.query(closed.test()).select(|t| t.id).all().unwrap(),
        vec![3, 4]
    );
}

// ============================================================================
// 3. Rule::matches & Delta::matching (A7 / S4) without PartialEq on entity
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
    let urgent = AlertRow::rule(q!(|a| a.active && a.severity >= 5));

    let cold = AlertRow {
        id: 1,
        active: false,
        severity: 2,
        note: None,
    };
    let cold_2 = AlertRow {
        id: 1,
        active: false,
        severity: 4,
        note: Some("ignored".into()),
    };
    let hot_1 = AlertRow {
        id: 1,
        active: true,
        severity: 5,
        note: Some("v1".into()),
    };
    let hot_same = AlertRow {
        id: 1,
        active: true,
        severity: 5,
        note: Some("v1".into()),
    };
    let hot_2 = AlertRow {
        id: 1,
        active: true,
        severity: 9,
        note: Some("v2".into()),
    };

    assert_eq!(urgent.matches(&cold), Ok(false));
    assert_eq!(urgent.matches(&hot_1), Ok(true));

    // Unmatched -> None
    assert!(matches!(
        Delta::matching(&urgent, Some(&cold), Some(&cold_2)),
        Ok(None)
    ));
    // Unchanged -> None
    assert!(matches!(
        Delta::matching(&urgent, Some(&hot_1), Some(&hot_same)),
        Ok(None)
    ));
    // Entered
    assert!(matches!(
        Delta::matching(&urgent, Some(&cold), Some(&hot_1)),
        Ok(Some(Delta::Entered(r))) if r.id == 1 && r.severity == 5
    ));
    assert!(matches!(
        Delta::matching(&urgent, None::<&AlertRow>, Some(&hot_1)),
        Ok(Some(Delta::Entered(r))) if r.id == 1
    ));
    // Modified
    assert!(matches!(
        Delta::matching(&urgent, Some(&hot_1), Some(&hot_2)),
        Ok(Some(Delta::Modified { before, after })) if before.severity == 5 && after.severity == 9
    ));
    // Exited
    assert!(matches!(
        Delta::matching(&urgent, Some(&hot_2), Some(&cold)),
        Ok(Some(Delta::Exited(r))) if r.severity == 9
    ));
    assert!(matches!(
        Delta::matching(&urgent, Some(&hot_2), None::<&AlertRow>),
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
        let policy = Order::declared_policy().unwrap();
        assert_eq!(policy.len(), 2);

        let valid = Order { id: 1, total: 250 };
        let large = Order {
            id: 2,
            total: 25_000,
        };
        let invalid = Order { id: 3, total: -15 };

        assert_eq!(
            policy.validate(&valid).unwrap(),
            &Order { id: 1, total: 250 }
        );
        assert!(policy.explain(&valid).is_empty());

        // `#[should]` surfaces in `explain`, while `validate` enforces `#[must]` rules.
        assert!(policy.validate(&large).is_ok());
        let warnings = policy.explain(&large);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "ORD_LARGE");
        assert_eq!(warnings[0].severity, RuleSeverity::Warn);
        assert_eq!(warnings[0].description, "Large order requires review");
        let size = policy.rule(&warnings[0].code).unwrap();
        assert!(!size.matches(&large).unwrap());
        assert!(policy.rule("unknown").is_none());
        assert!(!warnings[0].clauses.is_empty());

        let linqr::policy::Rejected::Violations {
            value: rejected_order,
            violations,
        } = policy.validate(invalid).unwrap_err()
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

        // `audit` evaluates both `#[must]` and `#[should]` rules in one pass,
        // matching `explain` and preserving `RuleSeverity`.
        let orders = vec![
            Order { id: 1, total: 250 },
            Order {
                id: 2,
                total: 25_000,
            },
            Order { id: 3, total: -15 },
        ];
        let audited = orders.audit(&policy).unwrap();
        assert_eq!(audited.len(), 2);
        assert_eq!(audited[0].0.id, 2);
        assert_eq!(audited[0].1.len(), 1);
        assert_eq!(audited[0].1[0].code, "ORD_LARGE");
        assert_eq!(audited[0].1[0].severity, RuleSeverity::Warn);
        assert_eq!(audited[1].0.id, 3);
        assert_eq!(audited[1].1.len(), 1);
        assert_eq!(audited[1].1[0].code, "ORD_POS");
        assert_eq!(audited[1].1[0].severity, RuleSeverity::Must);

        // `Policy::only` narrows audits (and pushdown filters) to a single severity.
        let must_only = policy.only(RuleSeverity::Must);
        let must_audited = orders.audit(&must_only).unwrap();
        assert_eq!(must_audited.len(), 1);
        assert_eq!(must_audited[0].0.id, 3);
        assert_eq!(must_audited[0].1[0].code, "ORD_POS");
        assert_eq!(must_audited[0].1[0].severity, RuleSeverity::Must);

        let warn_only = policy.only(RuleSeverity::Warn);
        assert!(warn_only.rule("ORD_POS").is_none());
        assert!(std::ptr::eq(warn_only.rule("ORD_LARGE").unwrap(), size));
        let review = policy.passing().except(size);
        assert_eq!(
            orders.query(review.test()).select(|o| o.id).all().unwrap(),
            [2]
        );
        let warn_audited = orders.audit(&warn_only).unwrap();
        assert_eq!(warn_audited.len(), 1);
        assert_eq!(warn_audited[0].0.id, 2);
        assert_eq!(warn_audited[0].1[0].code, "ORD_LARGE");
        assert_eq!(warn_audited[0].1[0].severity, RuleSeverity::Warn);
        // Enforcement gates (`validate`, `triage`) still enforce `Must` rules only.
        assert!(warn_only.validate(&orders[1]).is_ok());
        assert!(policy.triage(&orders).unwrap().rejected.len() == 1);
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
            let lhs = plain.on(&rows).all().unwrap();
            let rhs = explicit.on(&rows).all().unwrap();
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
    assert_eq!(
        plain_div.on(&zero_rows).all(),
        Err(EvalError::DivisionByZero)
    );
    assert_eq!(
        explicit_div.on(&zero_rows).all(),
        Err(EvalError::DivisionByZero)
    );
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
            assert_eq!(plain.on(&rows).select(|r| r.id).all().unwrap(), expected);
            assert_eq!(
                explicit.on(&rows).select(q!(|r| r.id)).all().unwrap(),
                expected
            );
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
        lower_plain.on(&rows).all().unwrap(),
        vec!["pre_linq_fix.rs", "pre-linq-fix", "hello"]
    );
    assert_eq!(
        lower_q.on(&rows).all().unwrap(),
        vec!["pre_linq_fix.rs", "pre-linq-fix", "hello"]
    );

    let upper_plain = Metrics::plan().select(|r| r.label.to_uppercase());
    let upper_q = Metrics::plan().select(q!(|r| r.label.to_uppercase()));
    assert_eq!(upper_plain.describe(), upper_q.describe());
    assert_eq!(
        upper_plain.on(&rows).all().unwrap(),
        vec!["PRE_LINQ_FIX.RS", "PRE-LINQ-FIX", "HELLO"]
    );
    assert_eq!(
        upper_q.on(&rows).all().unwrap(),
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
            assert_eq!(plain.on(&docs).select(|d| d.id).all().unwrap(), expected);
            assert_eq!(
                explicit.on(&docs).select(q!(|d| d.id)).all().unwrap(),
                expected
            );
        }};
    }

    check_doc!(d, d.audit.is_some(), vec![1, 2]);
    check_doc!(d, d.audit.is_none(), vec![3]);
    check_doc!(d, d.audit.score >= Some(10), vec![1]);
    check_doc!(d, d.audit.actor == Some("leo"), vec![1]);
    check_doc!(d, d.audit.note == None, vec![1, 3]);

    // Round-trip decoding of Some(Audit { .. }) and None via FromRow / all()
    let decoded_refs = docs.query(|d| d.id >= 1).all().unwrap();
    assert_eq!(decoded_refs, vec![&docs[0], &docs[1], &docs[2]]);

    let projected_plain = docs
        .select(|d| (d.id, d.audit.actor, d.audit.score, d.audit.note))
        .all()
        .unwrap();
    let projected_q = docs
        .select(q!(|d| (d.id, d.audit.actor, d.audit.score, d.audit.note)))
        .all()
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
        Ticket {
            id: 1,
            open: true,
            points: 3,
        },
        Ticket {
            id: 2,
            open: false,
            points: 7,
        },
    ];

    let plain = rows.select(|r| Summary(r.id, r.points * 2)).all().unwrap();
    let explicit = rows
        .select(q!(|r| Summary {
            id: r.id,
            doubled: r.points * 2
        }))
        .all()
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
// 7. Unified Permit<'_, T> (S3, #[cfg(feature = "guard")])
// ============================================================================

#[cfg(feature = "guard")]
mod guard_tests {
    use super::*;
    use linqr::entity::ColumnDef;
    use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};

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
            User {
                id: 1,
                tenant_id: 1,
                email: "a@t1.example".into(),
            },
            User {
                id: 2,
                tenant_id: 2,
                email: "b@t2.example".into(),
            },
            User {
                id: 3,
                tenant_id: 1,
                email: "c@t1.example".into(),
            },
        ];

        let tenant_filter = User::rule(q!(|u| u.tenant_id == 1));
        let guard = Guard::allow_unclassified().with(EmailGuard);
        let permit = Permit::new(tenant_filter.clone(), guard.clone(), Role::Viewer);

        // Allowed column (id) respects tenant row scope and cannot escape via .or or .take.
        let allowed = rows
            .as_slice()
            .under(&permit)
            .query(|u| u.id == 1 || u.tenant_id == 2)
            .take(10)
            .select(|u| u.id)
            .all()
            .unwrap();
        assert_eq!(allowed, vec![1]);

        let all_tenant_ids = rows
            .as_slice()
            .under(&permit)
            .take(10)
            .select(|u| u.id)
            .all()
            .unwrap();
        assert_eq!(all_tenant_ids, vec![1, 3]);

        // Disallowed column (email) is rejected with GuardedError::Denied.
        let denied_proj = rows.as_slice().under(&permit).select(|u| u.email).all();
        assert!(matches!(
            denied_proj,
            Err(GuardedError::Denied(ref d)) if d.field == "email" && d.usage == ColumnUsage::Project
        ));

        let denied_whole = rows.as_slice().under(&permit).query(|_| true).all();
        assert!(matches!(denied_whole, Err(GuardedError::Denied(_))));

        // Privileged role can project email, still isolated to tenant 1.
        let admin_permit = Permit::new(tenant_filter, guard, Role::Admin);
        let emails = rows
            .as_slice()
            .under(&admin_permit)
            .query(|u| u.id >= 1 || u.tenant_id == 2)
            .select(|u| u.email)
            .all()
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
    use linqr::verify::{Proof, Satisfiability};

    #[test]
    fn no_new_rows_can_still_leave_a_witness() {
        let current = Ticket::rule(|t| t.open && t.points >= 30);
        let proposed = Ticket::rule(|t| t.open && t.points >= 29);
        let added = proposed.except(&current);
        let rows = vec![
            Ticket {
                id: 7,
                open: true,
                points: 30,
            },
            Ticket {
                id: 3,
                open: false,
                points: 29,
            },
        ];
        assert_eq!(rows.ask(&added.count()), Ok(0));
        let witness = added.is_satisfiable().materialize().unwrap().unwrap();
        assert!(witness.open && witness.points == 29);
        assert_eq!(added.matches(&witness), Ok(true));
        assert_eq!(
            current.except(&proposed).is_satisfiable(),
            Satisfiability::Unsatisfiable
        );

        let computed = Ticket::rule(|t| t.points + 1 >= 30);
        assert_eq!(
            computed.except(&current).is_satisfiable(),
            Satisfiability::Unknown
        );
    }

    #[test]
    fn verify_checks_equivalence_implication_and_satisfiability() {
        let a = Ticket::rule(q!(|t| t.open && t.points > 4));
        let b = Ticket::rule(|t| t.points >= 5 && t.open);
        let wider = Ticket::rule(q!(|t| t.open));
        let impossible = Ticket::rule(q!(|t| t.points > 10 && t.points < 11));

        assert_eq!(a.equivalent(&b), Proof::Proven);
        assert!(matches!(a.equivalent(&wider), Proof::Counterexample(_)));

        assert_eq!(a.implies(&wider), Proof::Proven);
        let proof = wider.implies(&a);
        let row = proof.counterexample().unwrap().materialize().unwrap();
        assert_eq!(wider.matches(&row), Ok(true));
        assert_eq!(a.matches(&row), Ok(false));
        assert!(matches!(wider.implies(&a), Proof::Counterexample(_)));

        assert!(matches!(a.is_satisfiable(), Satisfiability::Satisfiable(_)));
        assert_eq!(impossible.is_satisfiable(), Satisfiability::Unsatisfiable);
    }
}

#[test]
fn q_captured_expressions_may_share_row_variable_identifier() {
    #[derive(Queryable)]
    struct OrderRow {
        id: u64,
        points: i64,
    }
    struct Req {
        order: u64,
    }
    impl Req {
        fn id(&self) -> u64 {
            self.order
        }
    }
    mod order {
        pub const LIMIT: i64 = 5;
    }

    let req = Req { order: 2 };
    let rows = vec![
        OrderRow { id: 1, points: 3 },
        OrderRow { id: 2, points: 8 },
        OrderRow { id: 3, points: 10 },
    ];

    // Captured field name (`req.order`), method name (`req.id()`), and module segment (`order::LIMIT`)
    // share the closure parameter name without being mistaken for row references.
    let by_field: Vec<u64> = rows
        .query(q!(
            |order| order.id == req.order && order.points >= order::LIMIT
        ))
        .select(|t| t.id)
        .all()
        .unwrap();
    let by_method: Vec<u64> = rows
        .query(q!(|id| id.id == req.id()))
        .select(|t| t.id)
        .all()
        .unwrap();
    let by_shadowed_closure: Vec<u64> = rows
        .query(q!(
            |order| order.id == [1u64, 2].into_iter().find(|&order| order == 2).unwrap()
        ))
        .select(|t| t.id)
        .all()
        .unwrap();

    assert_eq!(by_field, vec![2]);
    assert_eq!(by_method, vec![2]);
    assert_eq!(by_shadowed_closure, vec![2]);
}

#[test]
fn epic_2_1_closed_frontend_parity_gaps() {
    #[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
    enum Status {
        Open,
        Closed,
    }

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct ParityRow {
        id: u64,
        count: usize,
        flag_a: bool,
        flag_b: bool,
        label: Option<String>,
        created: linqr::Date,
        ts: linqr::Timestamp,
        uid: linqr::Uuid,
        amount: linqr::Decimal,
        status: Status,
    }

    let d1 = linqr::Date::from_ymd(2025, 1, 1).unwrap();
    let d2 = linqr::Date::from_ymd(2025, 6, 1).unwrap();
    let rows = vec![
        ParityRow {
            id: 10,
            count: 3,
            flag_a: false,
            flag_b: true,
            label: Some("alpha".into()),
            created: d1,
            ts: linqr::Timestamp::from_secs(100).unwrap(),
            uid: linqr::Uuid::from_u128(1),
            amount: linqr::Decimal::try_new(100, 1).unwrap(),
            status: Status::Open,
        },
        ParityRow {
            id: 2,
            count: 7,
            flag_a: true,
            flag_b: false,
            label: None,
            created: d2,
            ts: linqr::Timestamp::from_secs(200).unwrap(),
            uid: linqr::Uuid::from_u128(2),
            amount: linqr::Decimal::try_new(200, 1).unwrap(),
            status: Status::Closed,
        },
    ];

    // 1. Reversed comparison for u64 & usize
    let f_rev_closure = ParityRow::rule(|r| 5u64 < r.id && 2usize < r.count);
    let f_rev_q = ParityRow::rule(q!(|r| 5u64 < r.id && 2usize < r.count));
    assert_eq!(
        rows.query(f_rev_closure.test())
            .select(|r| r.id)
            .all()
            .unwrap(),
        rows.query(f_rev_q.test()).select(|r| r.id).all().unwrap()
    );
    assert_eq!(rows.query(f_rev_closure.test()).count().unwrap(), 1);

    // 2. bool ordering in both frontends
    #[allow(clippy::bool_comparison)]
    let f_bool_closure = ParityRow::rule(|r| r.flag_a < r.flag_b);
    let f_bool_q = ParityRow::rule(q!(|r| r.flag_a < r.flag_b));
    assert_eq!(
        rows.query(f_bool_closure.test())
            .select(|r| r.id)
            .all()
            .unwrap(),
        vec![10]
    );
    assert_eq!(
        rows.query(f_bool_q.test()).select(|r| r.id).all().unwrap(),
        vec![10]
    );

    // 3. &Option<String> equality without breaking bare `== None`
    let target: Option<String> = Some("alpha".into());
    assert_eq!(rows.query(|r| r.label == &target).count().unwrap(), 1);
    assert_eq!(rows.query(|r| r.label == None).count().unwrap(), 1);

    // 4. .is_some_and(|v| ...) parity in closures and q!
    let f_some_closure = ParityRow::rule(|r| r.label.is_some_and(|s| s.starts_with("al")));
    let f_some_q = ParityRow::rule(q!(|r| r.label.is_some_and(|s| s.starts_with("al"))));
    assert_eq!(format!("{f_some_closure}"), format!("{f_some_q}"));
    assert_eq!(
        rows.query(f_some_q.test()).select(|r| r.id).all().unwrap(),
        vec![10]
    );

    // 5. usize in Measure, Summable, and VecElement; QueryableEnum VecElement::as_rows
    assert_eq!(rows.sum(|r| r.count).unwrap(), 10u64);
    let counts: Vec<usize> = vec![3, 7, 11];
    assert_eq!(counts.query(|c| *c > 5).count().unwrap(), 2);
    let statuses: Vec<Status> = vec![Status::Open, Status::Closed, Status::Open];
    assert_eq!(statuses.query(|s| *s == Status::Open).count().unwrap(), 2);

    // 6. q! typed arguments for Date, Timestamp, Uuid, Decimal, usize
    let by_date =
        q!(ParityRow => |r, d: linqr::Date, min_c: usize| r.created >= d && r.count >= min_c);
    assert_eq!(
        rows.query(by_date(d2, 5).test())
            .select(|r| r.id)
            .all()
            .unwrap(),
        vec![2]
    );
    let by_dec = q!(ParityRow => |r, amt: linqr::Decimal| r.amount >= amt);
    assert_eq!(
        rows.query(by_dec(linqr::Decimal::try_new(150, 1).unwrap()).test())
            .count()
            .unwrap(),
        1
    );
}

#[cfg(feature = "rust_decimal")]
#[test]
fn rust_decimal_reversed_division_and_argument_parity() {
    #[derive(Queryable)]
    struct PriceRow {
        id: u64,
        price: rust_decimal::Decimal,
    }
    let rows = vec![
        PriceRow {
            id: 1,
            price: rust_decimal::Decimal::new(2, 0),
        },
        PriceRow {
            id: 2,
            price: rust_decimal::Decimal::new(5, 0),
        },
    ];
    let ten = rust_decimal::Decimal::new(10, 0);
    let three = rust_decimal::Decimal::new(3, 0);
    let by_closure = rows
        .query(|r| ten / r.price > three)
        .select(|r| r.id)
        .all()
        .unwrap();
    let by_q = rows
        .query(q!(|r| ten / r.price > three))
        .select(|r| r.id)
        .all()
        .unwrap();
    assert_eq!(by_closure, vec![1]);
    assert_eq!(by_q, vec![1]);

    let parameterized = q!(PriceRow => |r, min_p: rust_decimal::Decimal| r.price >= min_p);
    assert_eq!(
        rows.query(parameterized(three).test())
            .select(|r| r.id)
            .all()
            .unwrap(),
        vec![2]
    );
}

#[test]
fn epic_2_2_uniform_tuple_arities_up_to_eight() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Wide {
        a: i64,
        b: i64,
        c: i64,
        d: i64,
        e: i64,
        f: i64,
        g: i64,
        h: i64,
    }

    let rows = vec![
        Wide {
            a: 1,
            b: 2,
            c: 3,
            d: 4,
            e: 5,
            f: 6,
            g: 7,
            h: 9,
        },
        Wide {
            a: 1,
            b: 2,
            c: 3,
            d: 4,
            e: 5,
            f: 6,
            g: 7,
            h: 8,
        },
    ];

    // 8-key order_by in both frontends
    let sorted_closure: Vec<i64> = rows
        .order_by(|w| (w.a, w.b, w.c, w.d, w.e, w.f, w.g, w.h))
        .select(|w| w.h)
        .all()
        .unwrap();
    let sorted_q: Vec<i64> = rows
        .order_by(q!(|w| (w.a, w.b, w.c, w.d, w.e, w.f, w.g, w.h)))
        .select(q!(|w| w.h))
        .all()
        .unwrap();
    assert_eq!(sorted_closure, vec![8, 9]);
    assert_eq!(sorted_q, vec![8, 9]);

    // 8-column select in both frontends
    let proj_c = rows
        .order_by(|w| (w.h,))
        .select(|w| (w.a, w.b, w.c, w.d, w.e, w.f, w.g, w.h))
        .all()
        .unwrap();
    let proj_q = rows
        .order_by(q!(|w| (w.h,)))
        .select(q!(|w| (w.a, w.b, w.c, w.d, w.e, w.f, w.g, w.h)))
        .all()
        .unwrap();
    assert_eq!(proj_c, proj_q);
    assert_eq!(proj_c[0], (1, 2, 3, 4, 5, 6, 7, 8));

    // 4-column and 8-column group_by into Groups
    let groups4 = rows
        .group_by(|w| (w.a, w.b, w.c, w.d))
        .select(|g| (g.key(), g.count()))
        .all()
        .unwrap();
    assert_eq!(groups4.len(), 1);
    assert_eq!(groups4[0], ((1, 2, 3, 4), 2));

    let groups8 = rows
        .group_by(|w| (w.a, w.b, w.c, w.d, w.e, w.f, w.g, w.h))
        .select(|g| (g.key(), g.count()))
        .all()
        .unwrap();
    assert_eq!(groups8.len(), 2);
}

#[test]
fn enum_rename_all_and_per_variant_rename_preserve_declaration_order() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "snake_case")]
    enum PortKind {
        LinkUp,
        #[linqr(rename = "usb-c")]
        UsbC,
        Wildcard,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "kebab-case")]
    enum KebabKind {
        FastPath,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "camelCase")]
    enum CamelKind {
        LinkUp,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "SCREAMING_SNAKE_CASE")]
    enum ScreamingKind {
        LinkUp,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "SCREAMING-KEBAB-CASE")]
    enum ScreamingKebabKind {
        LinkUp,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "lowercase")]
    enum LowerKind {
        LinkUp,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "UPPERCASE")]
    enum UpperKind {
        LinkUp,
    }

    assert_eq!(
        <PortKind as QueryableEnum>::VARIANTS,
        &["link_up", "usb-c", "wildcard"]
    );
    assert_eq!(PortKind::LinkUp.as_str(), "link_up");
    assert_eq!(PortKind::UsbC.as_str(), "usb-c");
    assert_eq!(PortKind::try_from_name("usb-c").unwrap(), PortKind::UsbC);
    assert!(PortKind::try_from_name("UsbC").is_err());
    assert_eq!(KebabKind::FastPath.as_str(), "fast-path");
    assert_eq!(CamelKind::LinkUp.as_str(), "linkUp");
    assert_eq!(ScreamingKind::LinkUp.as_str(), "LINK_UP");
    assert_eq!(ScreamingKebabKind::LinkUp.as_str(), "LINK-UP");
    assert_eq!(LowerKind::LinkUp.as_str(), "linkup");
    assert_eq!(UpperKind::LinkUp.as_str(), "LINKUP");

    #[derive(Clone, Debug, PartialEq, Eq, Queryable)]
    struct Port {
        id: u64,
        kind: PortKind,
    }

    let schema = Port::schema();
    assert_eq!(
        schema.columns[1].variants,
        Some(<PortKind as QueryableEnum>::VARIANTS)
    );

    let ports = vec![
        Port {
            id: 1,
            kind: PortKind::Wildcard,
        },
        Port {
            id: 2,
            kind: PortKind::LinkUp,
        },
        Port {
            id: 3,
            kind: PortKind::UsbC,
        },
    ];
    // Declaration order (LinkUp < UsbC < Wildcard), even though "link_up" < "usb-c" < "wildcard"
    // or if renamed out of alphabetical order:
    let by_closure: Vec<u64> = ports.order_by(|p| p.kind).select(|p| p.id).all().unwrap();
    let by_q: Vec<u64> = ports
        .order_by(q!(|p| p.kind))
        .select(q!(|p| p.id))
        .all()
        .unwrap();
    assert_eq!(by_closure, vec![2, 3, 1]);
    assert_eq!(by_q, vec![2, 3, 1]);
}

#[cfg(feature = "policy")]
#[test]
fn policy_composition_is_ordinary_rule_composition_with_independent_bindings() {
    use linqr::policy::RuleError;
    let min = Policy::<Ticket>::new()
        .must("min", "Minimum", |t| t.points >= 5)
        .unwrap();
    let large = Policy::<Ticket>::new()
        .warn("large", "Large", q!(|t| t.points >= 8))
        .unwrap();
    let open = Ticket::rule(|t| t.open);
    let rules = min
        .clone()
        .and(&large)
        .unwrap()
        .must("open", "Open", open.test())
        .unwrap();
    let five = rules.rule("min").unwrap();
    let eight = rules.rule("large").unwrap();
    let direct = five & &open;
    let passing = rules.passing();
    assert_eq!(passing.to_string(), direct.to_string());
    assert_eq!(passing.params_unredacted(), direct.params_unredacted());
    assert_eq!(passing.stages(), direct.stages());
    assert_eq!(passing.params_unredacted(), [Scalar::I64(5)]);
    assert_eq!(eight.params_unredacted(), [Scalar::I64(8)]);

    let same = Policy::<Ticket>::new()
        .warn("again", "Another code", q!(|t| t.points >= 5))
        .unwrap();
    assert!(matches!(
        rules.clone().and(&same),
        Err(RuleError::DuplicatePredicate)
    ));
    assert!(matches!(
        rules.clone().and(&min),
        Err(RuleError::DuplicateCode)
    ));

    let rows = (0..131)
        .map(|id| Ticket {
            id,
            points: (id % 10) as i64,
            open: id % 3 != 0,
        })
        .collect::<Vec<_>>();
    let triage = rules.triage(&rows).unwrap();
    let mut rejected = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let allowed = row.open && row.points >= 5;
        assert_eq!(passing.matches(row).unwrap(), allowed);
        assert_eq!(rules.validate(row).is_ok(), allowed);
        if !allowed {
            rejected.push(i);
        }
    }
    assert_eq!(
        triage.rejected.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        rejected
    );
    assert!(
        matches!(rules.validate_batch(&rows), Err(Rejected::Violations { violations, .. })
        if violations == triage.violations)
    );
    assert_eq!(
        rows.query(rules.failing().test()).count().unwrap(),
        rejected.len()
    );
    for advisory in [large, Policy::<Ticket>::new()] {
        assert_eq!(
            rows.query(advisory.passing().test()).count().unwrap(),
            rows.len()
        );
        assert!(!rows.query(advisory.failing().test()).exists().unwrap());
        assert!(advisory.validate_batch(&rows).is_ok());
    }
}

#[cfg(feature = "policy")]
#[test]
fn a_derived_policy_keeps_the_original_rules_and_refuses_duplicates() {
    use linqr::policy::RuleError;
    let open = Ticket::rule(|t| t.open);
    let rules = Policy::<Ticket>::new()
        .must("open", "Open", open.test())
        .unwrap();
    let saved = rules.passing();
    let failures = rules.failing();
    assert!(matches!(
        rules.clone().warn("open", "Size", |t| t.points > 0),
        Err(RuleError::DuplicateCode)
    ));
    assert!(matches!(
        rules.clone().must("also", "Same rule", q!(|t| t.open)),
        Err(RuleError::DuplicatePredicate)
    ));
    let sized = Policy::<Ticket>::new()
        .must("sized", "Size", |t| t.points > 10)
        .unwrap();
    let stricter = rules.and(&sized).unwrap();
    let sample = [Ticket {
        open: true,
        points: 3,
        id: 1,
    }];
    assert!(saved.on(&sample).exists().unwrap());
    assert!(!failures.on(&sample).exists().unwrap());
    assert!(stricter.failing().on(&sample).exists().unwrap());
    assert!(!stricter.passing().on(&sample).exists().unwrap());
}

#[test]
fn block_local_binding_does_not_escape_to_the_other_branch() {
    #[derive(Queryable)]
    struct Ticket {
        open: bool,
        points: i64,
    }
    let x = 3_i64;
    let rule = Ticket::rule(q!(|t| if t.open {
        let x = t.points;
        x > 5
    } else {
        t.points > x
    }));
    for open in [true, false] {
        for points in [3, 4, 5, 6] {
            let row = Ticket { open, points };
            assert_eq!(
                rule.matches(&row).unwrap(),
                points > if open { 5 } else { x }
            );
        }
    }
}

#[test]
fn reversed_text_char_bytes_and_borrowed_defaults_match_the_macro() {
    #[derive(Queryable)]
    struct Entry {
        name: String,
        ch: char,
        bytes: Vec<u8>,
        tag: Option<String>,
    }
    let rows = vec![Entry {
        name: "foo".into(),
        ch: 'a',
        bytes: b"abc".to_vec(),
        tag: None,
    }];
    let name = String::from("foo");
    let bytes = b"abc".to_vec();
    let slice = &bytes[..];
    macro_rules! both {
        ($e:ident, $predicate:expr) => {{
            let plain = Entry::rule(|$e| $predicate);
            let explicit = Entry::rule(q!(|$e| $predicate));
            assert_eq!(rows.query(plain.test()).count().unwrap(), 1);
            assert_eq!(rows.query(explicit.test()).count().unwrap(), 1);
        }};
    }
    both!(e, "foo" == e.name);
    both!(e, name == e.name);
    both!(e, 'a' == e.ch);
    both!(e, b"abc" == e.bytes);
    both!(e, bytes == e.bytes);
    both!(e, slice <= e.bytes);
    both!(e, e.tag.unwrap_or("none") == "none");
}

#[test]
fn delta_matching_and_route_cdc_reject_non_finite_unreferenced_columns() {
    #[derive(Queryable, Debug, PartialEq)]
    struct Sample {
        id: i64,
        flag: bool,
        ratio: f64,
        small: f32,
        vec2: linqr::Vector<2>,
    }
    let sample = |id, ratio, small, vec2: [f32; 2]| Sample {
        id,
        flag: true,
        ratio,
        small,
        vec2: linqr::Vector::new(vec2),
    };
    let rule = Sample::rule(|s| s.flag);
    let ok = sample(1, 1.0, 1.0, [0.0, 0.0]);
    let ok_diff = sample(2, 1.0, 1.0, [0.0, 0.0]);
    for bad in [
        sample(1, f64::NAN, 1.0, [0.0, 0.0]),
        sample(1, f64::INFINITY, 1.0, [0.0, 0.0]),
        sample(1, 1.0, f32::NAN, [0.0, 0.0]),
    ] {
        assert_eq!(
            Delta::matching(&rule, Some(&ok), Some(&bad)),
            Err(EvalError::NonFiniteFloat)
        );
        assert_eq!(
            Delta::matching(&rule, Some(&bad), Some(&bad)),
            Err(EvalError::NonFiniteFloat)
        );
        assert_eq!(
            Delta::matching(&rule, Some(&ok_diff), Some(&bad)),
            Err(EvalError::NonFiniteFloat)
        );
        #[cfg(feature = "router")]
        {
            let mut router = linqr::router::Router::new();
            router.subscribe(rule.clone()).unwrap();
            assert_eq!(
                router.route_cdc(Some(&ok), Some(&bad)),
                Err(EvalError::NonFiniteFloat)
            );
            assert_eq!(
                router.route_cdc(Some(&ok_diff), Some(&bad)),
                Err(EvalError::NonFiniteFloat)
            );
        }
    }
    // Check Vector::from_raw is not needed when ok values are finite.
    assert_eq!(Delta::matching(&rule, Some(&ok), Some(&ok)), Ok(None));
}

#[test]
fn linqr_skip_and_default_exclude_runtime_fields_from_schema_and_deltas() {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    #[derive(Queryable)]
    struct LiveRecord {
        #[linqr(key)]
        id: u64,
        score: i64,
        #[linqr(skip)]
        cache: OnceLock<u64>,
        #[linqr(skip, default = "String::from(\"rebuilt\")")]
        origin: String,
        #[linqr(skip)]
        extra: HashMap<String, String>,
    }

    assert_eq!(LiveRecord::LEAVES, 2);
    let col_names: Vec<_> = LiveRecord::schema()
        .columns
        .iter()
        .map(|c| c.path.join("."))
        .collect();
    assert_eq!(col_names, ["id", "score"]);

    let mk = |id, score, cached, origin: &str| {
        let cache = OnceLock::new();
        let _ = cache.set(cached);
        let mut extra = HashMap::new();
        extra.insert("k".into(), origin.into());
        LiveRecord {
            id,
            score,
            cache,
            origin: origin.into(),
            extra,
        }
    };
    let rows = vec![mk(1, 10, 111, "live-1"), mk(2, 30, 222, "live-2")];

    // Borrowed collection queries keep live skipped fields intact without Default/Clone.
    let hits = rows.query(|r| r.score >= 20).all().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].cache.get().copied(), Some(222));
    assert_eq!(hits[0].origin, "live-2");
    assert_eq!(hits[0].extra.get("k").map(String::as_str), Some("live-2"));

    // Materialized / FromRow decoding initializes skipped fields via Default or custom default expr.
    let owned: Vec<LiveRecord> = rows.query(|r| r.score >= 20).collect().unwrap();
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].id, 2);
    assert_eq!(owned[0].cache.get(), None);
    assert_eq!(owned[0].origin, "rebuilt");
    assert!(owned[0].extra.is_empty());

    // Delta::matching compares columns only; changes to skipped fields are invisible.
    let rule = LiveRecord::rule(|r| r.score >= 10);
    let a = mk(1, 10, 111, "before");
    let b = mk(1, 10, 999, "after");
    assert!(
        Delta::matching(&rule, Some(&a), Some(&b))
            .unwrap()
            .is_none()
    );
}

#[test]
fn option_vocabulary_and_nested_option_agree_across_frontends() {
    #[derive(Clone, Debug, PartialEq, Queryable)]
    struct Shipping {
        country: String,
        expedited: bool,
        boxes: i64,
        weight: i64,
    }

    #[derive(Clone, Debug, PartialEq, Queryable)]
    struct Order {
        id: u64,
        score: Option<i64>,
        fallback: i64,
        lo: i64,
        hi: i64,
        note: Option<String>,
        shipping: Option<Shipping>,
        vec_a: Vector<2>,
        vec_b: Vector<2>,
    }

    let mk =
        |id, score, fallback, lo, hi, note: Option<&str>, shipping, a: [f32; 2], b: [f32; 2]| {
            Order {
                id,
                score,
                fallback,
                lo,
                hi,
                note: note.map(str::to_owned),
                shipping,
                vec_a: Vector::new(a),
                vec_b: Vector::new(b),
            }
        };
    let rows = vec![
        mk(
            1,
            Some(10),
            5,
            8,
            12,
            Some("rush"),
            Some(Shipping {
                country: "US".into(),
                expedited: true,
                boxes: 2,
                weight: 20,
            }),
            [0.0, 0.0],
            [3.0, 4.0],
        ),
        mk(2, None, 9, 5, 15, None, None, [1.0, 0.0], [1.0, 0.0]),
        mk(
            3,
            Some(4),
            10,
            5,
            15,
            Some("std"),
            Some(Shipping {
                country: "CA".into(),
                expedited: false,
                boxes: 1,
                weight: 5,
            }),
            [0.0, 2.0],
            [0.0, 5.0],
        ),
        // boxes = 0 would divide by zero if evaluated when shipping is Some, but shipping is None on row 2.
    ];

    // is_none_or (including short-circuiting a fallible division when None)
    let c_none_or = rows
        .query(|o| o.score.is_none_or(|s| s > 5))
        .select(|o| o.id)
        .all()
        .unwrap();
    let q_none_or = rows
        .query(q!(|o| o.score.is_none_or(|s| s > 5)))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(c_none_or, vec![1, 2]);
    assert_eq!(c_none_or, q_none_or);

    let c_sc = rows
        .query(|o| o.score.is_none_or(|s| 100 / s > 15))
        .select(|o| o.id)
        .all()
        .unwrap();
    let q_sc = rows
        .query(q!(|o| o.score.is_none_or(|s| 100 / s > 15)))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(c_sc, vec![2, 3]);
    assert_eq!(c_sc, q_sc);

    // unwrap_or_default + column-arg unwrap_or
    let c_def = rows.select(|o| o.score.unwrap_or_default()).all().unwrap();
    let q_def = rows
        .select(q!(|o| o.score.unwrap_or_default()))
        .all()
        .unwrap();
    assert_eq!(c_def, vec![10, 0, 4]);
    assert_eq!(c_def, q_def);

    let c_col_uo = rows
        .select(|o| o.score.unwrap_or(o.fallback))
        .all()
        .unwrap();
    let q_col_uo = rows
        .select(q!(|o| o.score.unwrap_or(o.fallback)))
        .all()
        .unwrap();
    assert_eq!(c_col_uo, vec![10, 9, 4]);
    assert_eq!(c_col_uo, q_col_uo);

    // map & and_then (short-circuiting on None)
    let c_map = rows.select(|o| o.score.map(|s| s * 3)).all().unwrap();
    let q_map = rows.select(q!(|o| o.score.map(|s| s * 3))).all().unwrap();
    assert_eq!(c_map, vec![Some(30), None, Some(12)]);
    assert_eq!(c_map, q_map);

    let c_map_bool = rows.select(|o| o.score.map(|s| s >= 10)).all().unwrap();
    let q_map_bool = rows.select(q!(|o| o.score.map(|s| s >= 10))).all().unwrap();
    assert_eq!(c_map_bool, vec![Some(true), None, Some(false)]);
    assert_eq!(c_map_bool, q_map_bool);

    let c_at = rows
        .select(|o| {
            o.score.and_then(|s| {
                if s > 5 {
                    o.note.map(|n| n.len())
                } else {
                    Val::lit(None)
                }
            })
        })
        .all()
        .unwrap();
    let q_at = rows
        .select(q!(|o| o.score.and_then(|s| if s > 5 {
            o.note.map(|n| n.len())
        } else {
            None
        })))
        .all()
        .unwrap();
    assert_eq!(c_at, vec![Some(4usize), None, None]);
    assert_eq!(c_at, q_at);

    // Option<NestedStruct>::is_some_and and is_none_or (with unwrapped bool + scalar fields)
    let c_ns = rows
        .query(|o| o.shipping.is_some_and(|s| s.country == "US" && s.expedited))
        .select(|o| o.id)
        .all()
        .unwrap();
    let q_ns = rows
        .query(q!(|o| o
            .shipping
            .is_some_and(|s| s.country == "US" && s.expedited)))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(c_ns, vec![1]);
    assert_eq!(c_ns, q_ns);

    let c_nno = rows
        .query(|o| o.shipping.is_none_or(|s| s.weight / s.boxes >= 10))
        .select(|o| o.id)
        .all()
        .unwrap();
    let q_nno = rows
        .query(q!(|o| o.shipping.is_none_or(|s| s.weight / s.boxes >= 10)))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(c_nno, vec![1, 2]);
    assert_eq!(c_nno, q_nno);

    // Column-to-column between and vector distances
    let c_bet = rows
        .query(|o| o.fallback.between(o.lo, o.hi))
        .select(|o| o.id)
        .all()
        .unwrap();
    let q_bet = rows
        .query(q!(|o| o.fallback.between(o.lo, o.hi)))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(c_bet, vec![2, 3]);
    assert_eq!(c_bet, q_bet);

    let c_lit_bet = rows
        .query(|o| o.fallback.between(5, 9))
        .select(|o| o.id)
        .all()
        .unwrap();
    let q_lit_bet = rows
        .query(q!(|o| o.fallback.between(5, 9)))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(c_lit_bet, vec![1, 2]);
    assert_eq!(c_lit_bet, q_lit_bet);

    let c_dist = rows.select(|o| o.vec_a.l2_distance(o.vec_b)).all().unwrap();
    let q_dist = rows
        .select(q!(|o| o.vec_a.l2_distance(o.vec_b)))
        .all()
        .unwrap();
    assert_eq!(c_dist, vec![5.0, 0.0, 3.0]);
    assert_eq!(c_dist, q_dist);
}

#[test]
fn group_window_and_correlated_semi_join_agree_across_frontends() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Account {
        id: u64,
        tier: String,
        limit: i64,
    }
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Charge {
        id: u64,
        account_id: u64,
        amount: i64,
    }

    let accounts = vec![
        Account {
            id: 1,
            tier: "gold".into(),
            limit: 100,
        },
        Account {
            id: 2,
            tier: "gold".into(),
            limit: 50,
        },
        Account {
            id: 3,
            tier: "gold".into(),
            limit: 200,
        },
        Account {
            id: 4,
            tier: "silver".into(),
            limit: 80,
        },
        Account {
            id: 5,
            tier: "silver".into(),
            limit: 40,
        },
    ];
    let charges = vec![
        Charge {
            id: 10,
            account_id: 1,
            amount: 40,
        },
        Charge {
            id: 11,
            account_id: 1,
            amount: 120,
        },
        Charge {
            id: 12,
            account_id: 2,
            amount: 20,
        },
        Charge {
            id: 13,
            account_id: 4,
            amount: 30,
        },
        Charge {
            id: 14,
            account_id: 4,
            amount: 35,
        },
    ];

    // 1. Per-group top / bottom / order_by+skip+take parity between closures and q!.
    let top_c = Account::plan()
        .group_by(|a| a.tier)
        .top(2, |a| (a.limit, a.id))
        .order_by(|a| a.id)
        .select(|a| a.id);
    let top_q = Account::plan()
        .group_by(q!(|a| a.tier))
        .top(2, q!(|a| (a.limit, a.id)))
        .order_by(q!(|a| a.id))
        .select(q!(|a| a.id));
    assert_eq!(top_c.on(&accounts).all().unwrap(), vec![1, 3, 4, 5]);
    assert_eq!(
        top_c.on(&accounts).all().unwrap(),
        top_q.on(&accounts).all().unwrap()
    );

    let bot_c = Account::plan()
        .group_by(|a| a.tier)
        .bottom(1, |a| (a.limit, a.id))
        .order_by(|a| a.id)
        .select(|a| a.id);
    let bot_q = Account::plan()
        .group_by(q!(|a| a.tier))
        .bottom(1, q!(|a| (a.limit, a.id)))
        .order_by(q!(|a| a.id))
        .select(q!(|a| a.id));
    assert_eq!(bot_c.on(&accounts).all().unwrap(), vec![2, 5]);
    assert_eq!(
        bot_c.on(&accounts).all().unwrap(),
        bot_q.on(&accounts).all().unwrap()
    );

    // 2. Quantifiers (`at_most`, `exactly`, `RelatedSum::{at_least, below, at_most}`) + correlated `on` & `every_with`.
    let rel = linqr::Rel::<Account, Charge>::new(|a, c| a.id == c.account_id);
    let rel_q = linqr::Rel::<Account, Charge>::new(q!(|a, c| a.id == c.account_id));

    let at_most_1_c: Vec<u64> = (&accounts)
        .with(rel.on(&charges).at_most(1))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    let at_most_1_q: Vec<u64> = (&accounts)
        .with(rel_q.on(&charges).at_most(1))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(at_most_1_c, vec![2, 3, 5]);
    assert_eq!(at_most_1_c, at_most_1_q);

    let exact_2_c: Vec<u64> = (&accounts)
        .with(rel.on(&charges).exactly(2))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    let exact_2_q: Vec<u64> = (&accounts)
        .with(rel_q.on(&charges).exactly(2))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(exact_2_c, vec![1, 4]);
    assert_eq!(exact_2_c, exact_2_q);

    let sum_ge_65_c: Vec<u64> = (&accounts)
        .with(rel.on(&charges).sum(|c| c.amount).at_least(65))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    let sum_ge_65_q: Vec<u64> = (&accounts)
        .with(rel_q.on(&charges).sum(q!(|c| c.amount)).at_least(65))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(sum_ge_65_c, vec![1, 4]);
    assert_eq!(sum_ge_65_c, sum_ge_65_q);

    let sum_lt_65: Vec<u64> = (&accounts)
        .with(rel.on(&charges).sum(|c| c.amount).below(65))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(sum_lt_65, vec![2, 3, 5]);

    let sum_le_65: Vec<u64> = (&accounts)
        .with(rel.on(&charges).sum(|c| c.amount).at_most(65))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(sum_le_65, vec![2, 3, 4, 5]);

    // Correlated `on`: account has a charge exceeding its own limit.
    let over_limit_c: Vec<u64> = (&accounts)
        .with((&charges).on(|a, c| a.id == c.account_id && c.amount > a.limit))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    let over_limit_q: Vec<u64> = (&accounts)
        .with((&charges).on(q!(|a, c| a.id == c.account_id && c.amount > a.limit)))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(over_limit_c, vec![1]);
    assert_eq!(over_limit_c, over_limit_q);

    // Correlated `every_with`: every charge of the account is within its own limit (vacuous for no charges).
    let within_limit_c: Vec<u64> = (&accounts)
        .with(rel.on(&charges).every_with(|a, c| c.amount <= a.limit))
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    let within_limit_q: Vec<u64> = (&accounts)
        .with(
            rel_q
                .on(&charges)
                .every_with(q!(|a, c| c.amount <= a.limit)),
        )
        .order_by(|a| a.id)
        .select(|a| a.id)
        .all()
        .unwrap();
    assert_eq!(within_limit_c, vec![2, 3, 4, 5]);
    assert_eq!(within_limit_c, within_limit_q);
}

#[test]
fn ignored_and_skipped_fields_share_schema_predicates_and_row_encoding() {
    #[derive(Queryable)]
    struct Entry {
        id: i64,
        #[linqr(ignore)]
        handle: Option<String>,
        #[linqr(skip)]
        cache: Option<String>,
        #[linqr(ignore, default = "17")]
        revision: u64,
        #[linqr(skip, default = "17")]
        generation: u64,
        open: bool,
    }
    let rows = vec![Entry {
        id: 7,
        handle: Some("private".into()),
        cache: Some("private".into()),
        revision: 11,
        generation: 11,
        open: true,
    }];
    assert_eq!(Entry::LEAVES, 2);
    let paths: Vec<_> = Entry::schema()
        .columns
        .iter()
        .map(|c| c.path.join("."))
        .collect();
    assert_eq!(paths, ["id", "open"]);
    assert_eq!(
        rows[0].try_leaf_scalars().unwrap(),
        [Scalar::I64(7), Scalar::Bool(true)]
    );
    let live = rows.query(|e| e.open && e.id == 7).all().unwrap();
    assert_eq!(live[0].handle.as_deref(), Some("private"));
    assert_eq!(live[0].cache, live[0].handle);
    assert_eq!((live[0].revision, live[0].generation), (11, 11));
    let decoded: Vec<Entry> = rows.query(|e| e.open).collect().unwrap();
    assert_eq!((decoded[0].id, decoded[0].open), (7, true));
    assert_eq!(decoded[0].handle, None);
    assert_eq!(decoded[0].cache, None);
    assert_eq!((decoded[0].revision, decoded[0].generation), (17, 17));
}
