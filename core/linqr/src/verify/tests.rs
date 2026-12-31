use super::*;
use crate::ir::CmpOp;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Queryable)]
enum Status {
    Draft,
    Review,
    Live,
}

#[derive(Clone, Debug, PartialEq, Queryable)]
struct Deal {
    id: u64,
    status: Status,
    min_price: i64,
    max_price: i64,
    ceiling: i64,
    margin: Decimal,
    code: String,
    quota: u8,
    note: Option<String>,
}

#[derive(Queryable)]
struct Audit {
    note: Option<String>,
    actor: String,
    score: i64,
}

#[derive(Queryable)]
struct Event {
    id: i64,
    audit: Option<Audit>,
}

#[derive(Queryable)]
struct Envelope {
    event: Option<Event>,
}

#[test]
fn optional_ancestors_follow_present_descendants_in_both_frontends() {
    let explicit = Envelope::rule(q!(|e| e.event.audit.score == Some(5)));
    let plain = Envelope::rule(|e| e.event.audit.score == Some(5));
    let row = explicit.is_satisfiable().materialize().unwrap().unwrap();
    assert!(plain.matches(&row).unwrap());
    assert!(row.event.unwrap().audit.unwrap().note.is_none());

    let missing = Envelope::rule(|e| e.event.is_none());
    assert_eq!(missing.is_disjoint(&explicit), Proof::Proven);
    let parent_only = Envelope::rule(|e| e.event.is_some() && e.event.audit.is_none());
    let row = parent_only.is_satisfiable().materialize().unwrap().unwrap();
    assert!(row.event.unwrap().audit.is_none());
}

#[test]
fn ordered_representatives_cover_short_intervals_at_both_extremes() {
    for (min, max) in [(0_u8, 5), (250, 255)] {
        for mask in 0..64 {
            let cuts: Vec<_> = (min..=max)
                .filter(|x| mask & (1 << (x - min)) != 0)
                .collect();
            for k in 1..=3 {
                let samples = sample_integers(min, max, cuts.clone(), k);
                for cut in &cuts {
                    assert!(samples.contains(cut));
                }
                for gap in 0..=cuts.len() {
                    let in_gap = |x: &u8| cuts.binary_search(x) == Err(gap);
                    let available = (min..=max).filter(in_gap).count();
                    assert_eq!(
                        samples.iter().copied().filter(in_gap).count(),
                        available.min(k)
                    );
                }
            }
        }
    }
}

#[test]
fn witnesses_respect_optional_objects_and_independently_optional_children() {
    let absent = Event::rule(|e| e.audit.is_none());
    let scored = Event::rule(|e| e.audit.score == Some(5));
    let impossible = Event::rule(|e| e.audit.is_none() && e.audit.score == Some(5));
    assert_eq!(impossible.is_satisfiable(), Satisfiability::Unsatisfiable);
    assert_eq!(absent.is_disjoint(&scored), Proof::Proven);
    let row = scored
        .except(&absent)
        .is_satisfiable()
        .materialize()
        .unwrap()
        .unwrap();
    assert!(!absent.matches(&row).unwrap());
    assert!(scored.matches(&row).unwrap());
    assert!(row.audit.unwrap().note.is_none());
    let row = absent.is_satisfiable().materialize().unwrap().unwrap();
    assert!(row.audit.is_none());
}

#[test]
fn proves_enums_inset_decimals_narrow_ints_and_materializes_witness_entities() {
    // Exhaustive enum coverage via `InSet` + equality:
    let all_statuses =
        Deal::rule(|d| d.status.is_in([Status::Draft, Status::Review]) || d.status == Status::Live);
    assert_eq!(
        (!all_statuses).is_satisfiable(),
        Satisfiability::Unsatisfiable
    );

    // `u8` narrow bound (`quota > 250 && quota > 255` is Unsatisfiable):
    let impossible_u8 = Deal::rule(|d| d.quota > 254u8 && d.quota != 255u8);
    assert_eq!(
        impossible_u8.is_satisfiable(),
        Satisfiability::Unsatisfiable
    );

    // Dense `Decimal` interval between adjacent integers (`margin > 1 && margin < 2` is Satisfiable!):
    let dec_between = Deal::rule(|d| {
        d.margin > Decimal::from(1) && d.margin < Decimal::from(2) && d.status == Status::Review
    });
    let sat = dec_between.is_satisfiable();
    let entity = sat.materialize().unwrap().expect("satisfiable witness");
    assert!(dec_between.matches(&entity).unwrap());
    assert_eq!(entity.status, Status::Review);
    assert!(entity.margin > Decimal::from(1) && entity.margin < Decimal::from(2));
}

#[test]
fn proves_field_to_field_inequalities_and_discrete_vs_dense_gaps() {
    // Transitive 3-field cycle `min_price < max_price < ceiling <= min_price` -> Unsatisfiable:
    let cycle = Deal::rule(|d| {
        d.min_price < d.max_price && d.max_price < d.ceiling && d.ceiling <= d.min_price
    });
    assert_eq!(cycle.is_satisfiable(), Satisfiability::Unsatisfiable);

    // Discrete integer squeezing: `10 < min_price < max_price < ceiling < 13` has only {11, 12} -> Unsatisfiable!
    let squeezed = Deal::rule(|d| {
        d.min_price > 10 && d.min_price < d.max_price && d.max_price < d.ceiling && d.ceiling < 13
    });
    assert_eq!(squeezed.is_satisfiable(), Satisfiability::Unsatisfiable);

    // Relaxing `ceiling < 14` opens `{11, 12, 13}` -> Satisfiable and materializable!
    let fits = Deal::rule(|d| {
        d.min_price > 10 && d.min_price < d.max_price && d.max_price < d.ceiling && d.ceiling < 14
    });
    let deal = fits.is_satisfiable().materialize().unwrap().unwrap();
    assert_eq!((deal.min_price, deal.max_price, deal.ceiling), (11, 12, 13));
}

/// `min_price < quota`, where `min_price` is `i64` and `quota` is `u8`. A closure cannot
/// compare columns of two integer types, so the test builds the comparison directly, as a
/// bridge from another policy language does.
fn price_below_quota(extra: Option<(CmpOp, i64)>) -> Rule<Deal> {
    let field = |name: &str| {
        let index = Deal::schema()
            .columns
            .iter()
            .position(|c| c.path == [name])
            .unwrap();
        FieldId(index as u16)
    };
    Rule::try_from_expr(|b| {
        let price = b.intern(N::Field(field("min_price")));
        let quota = b.intern(N::Field(field("quota")));
        let below = b.intern(N::Cmp(CmpOp::Lt, price, quota));
        match extra {
            None => below,
            Some((op, value)) => {
                let literal = b.compare_literal(op, price, Scalar::I64(value));
                b.mk_and(below, literal)
            }
        }
    })
    .unwrap()
}

#[test]
fn columns_of_different_integer_widths_share_sampling_points() {
    let nothing = Deal::rule(|_| false);
    let admits = |f: &Rule<Deal>, price: i64, quota: u8| {
        let deal = Deal {
            id: 1,
            status: Status::Draft,
            min_price: price,
            max_price: 0,
            ceiling: 0,
            margin: Decimal::from(1),
            code: String::new(),
            quota,
            note: None,
        };
        f.matches(&deal).unwrap()
    };

    // A literal outside the narrow column's range must not hide the rows the rule admits.
    for extra in [
        None,
        Some((CmpOp::Ne, 1000)),
        Some((CmpOp::Lt, 1000)),
        Some((CmpOp::Ne, -1000)),
    ] {
        let rule = price_below_quota(extra);
        assert!(admits(&rule, 0, 1));
        let found = rule
            .is_satisfiable()
            .materialize()
            .unwrap()
            .expect("a row the rule admits");
        assert!(admits(&rule, found.min_price, found.quota));
        assert!(rule.except(&nothing).is_satisfiable().witness().is_some());
        assert!(matches!(rule.implies(&nothing), Proof::Counterexample(_)));
    }

    // The only prices below a quota that are also above 253 are 254 with a quota of 255.
    let top = price_below_quota(Some((CmpOp::Gt, 253)));
    let found = top.is_satisfiable().materialize().unwrap().unwrap();
    assert_eq!((found.min_price, found.quota), (254, 255));

    // No `u8` exceeds 255, and no price below one is 255 or more.
    assert_eq!(
        price_below_quota(Some((CmpOp::Ge, 255))).is_satisfiable(),
        Satisfiability::Unsatisfiable
    );
    // A negative price is below every quota.
    let negative = price_below_quota(Some((CmpOp::Lt, -5)));
    assert!(
        negative
            .is_satisfiable()
            .materialize()
            .unwrap()
            .unwrap()
            .min_price
            < -5
    );
}

#[test]
fn proves_string_prefix_suffix_and_lexicographic_order() {
    // `starts_with("INV-")` implies `starts_with("INV")`:
    let narrow = Deal::rule(|d| d.code.starts_with("INV-") && d.code.ends_with(".pdf"));
    let wide = Deal::rule(|d| d.code.starts_with("INV"));
    assert_eq!(narrow.implies(&wide), Proof::Proven);

    // Conflicting prefixes `starts_with("INV-") && starts_with("PO-")` -> Unsatisfiable:
    let conflict = Deal::rule(|d| d.code.starts_with("INV-") && d.code.starts_with("PO-"));
    assert_eq!(conflict.is_satisfiable(), Satisfiability::Unsatisfiable);

    // `starts_with("ab") && ends_with("ba") && code != "aba"` is Satisfiable:
    let affix =
        Deal::rule(|d| d.code.starts_with("ab") && d.code.ends_with("ba") && d.code != "aba");
    let deal = affix.is_satisfiable().materialize().unwrap().unwrap();
    assert!(affix.matches(&deal).unwrap());
}

#[derive(Clone, Debug, PartialEq, Queryable)]
struct FloatAndDecimalProbe {
    gain: f32,
    gain_b: f32,
    wide_a: f64,
    wide_b: f64,
    dec_a: Decimal,
    dec_b: Decimal,
    letter: char,
}

#[test]
fn f32_ulp_boundary_subnormals_and_decimal_96bit_intervals_are_sound_and_complete() {
    // 1. Exact P0.2 `f32` `2^24` ULP boundary (`16_777_216.0_f32` -> next representable is `16_777_218.0_f32`):
    let above_2p24 = FloatAndDecimalProbe::rule(|s| s.gain > 16_777_216.0_f32);
    let witness = above_2p24
        .is_satisfiable()
        .materialize()
        .unwrap()
        .expect("must find witness >= 16_777_218.0_f32");
    assert!(above_2p24.matches(&witness).unwrap());
    assert!(witness.gain >= 16_777_218.0_f32);

    // Between `16_777_216.0_f32` and `16_777_218.0_f32`, NO `f32` exists -> truly Unsatisfiable!
    let squeezed_f32 =
        FloatAndDecimalProbe::rule(|s| s.gain > 16_777_216.0_f32 && s.gain < 16_777_218.0_f32);
    assert_eq!(squeezed_f32.is_satisfiable(), Satisfiability::Unsatisfiable);

    // Subnormal `f32` chain (`0.0 < gain < gain_b < f32::from_bits(3)` has bits {1, 2} -> Satisfiable!):
    let sub_3 = f32::from_bits(3);
    let subnormal_chain = FloatAndDecimalProbe::rule(move |s| {
        s.gain > 0.0_f32 && s.gain < s.gain_b && s.gain_b < sub_3
    });
    let sub_w = subnormal_chain
        .is_satisfiable()
        .materialize()
        .unwrap()
        .expect("subnormal f32 chain witness");
    assert!(subnormal_chain.matches(&sub_w).unwrap());

    // 2. Exact P0.2 `Decimal` `10 < a && a < b && b < 11` (and high-magnitude `10^27 < a < b < 10^27 + 1`):
    let dec_chain = FloatAndDecimalProbe::rule(|s| {
        s.dec_a > Decimal::from(10) && s.dec_a < s.dec_b && s.dec_b < Decimal::from(11)
    });
    let dec_w = dec_chain
        .is_satisfiable()
        .materialize()
        .unwrap()
        .expect("must find witness in (10, 11)");
    assert!(dec_chain.matches(&dec_w).unwrap());

    let huge_lo = Decimal::try_new(10i128.pow(27), 0).unwrap();
    let huge_hi = Decimal::try_new(10i128.pow(27) + 1, 0).unwrap();
    let huge_chain = FloatAndDecimalProbe::rule(move |s| {
        s.dec_a > huge_lo && s.dec_a < s.dec_b && s.dec_b < huge_hi
    });
    let huge_w = huge_chain
        .is_satisfiable()
        .materialize()
        .unwrap()
        .expect("must find witness in (10^27, 10^27 + 1) at scale 1");
    assert!(huge_chain.matches(&huge_w).unwrap());

    // A high-precision interval with room for two ordered values, even
    // when a fixed-width arithmetic stride would exceed the mantissa.
    let ceiling = Decimal::try_new(6 * 10i128.pow(28) + 1, 27).unwrap();
    let interval = FloatAndDecimalProbe::rule(move |s| {
        s.dec_a > Decimal::ZERO && s.dec_a < s.dec_b && s.dec_b < ceiling
    });
    let row = interval.is_satisfiable().materialize().unwrap().unwrap();
    assert!(interval.matches(&row).unwrap());

    // Verify `Decimal::next_up` / `next_down` round-trip across tricky 96-bit scale boundaries:
    let tricky = [
        Decimal::ZERO,
        Decimal::from(8),
        Decimal::from(10),
        Decimal::from(-10),
        Decimal::try_new(Decimal::MAX_MANTISSA, 28).unwrap(),
        Decimal::try_new(Decimal::MAX_MANTISSA, 1).unwrap(),
        Decimal::try_new(-Decimal::MAX_MANTISSA, 28).unwrap(),
    ];
    for d in tricky {
        let up = d.next_up().expect("below MAX");
        assert!(up > d);
        assert_eq!(up.next_down(), Some(d), "round-trip up/down failed at {d}");
        let down = d.next_down().expect("above MIN");
        assert!(down < d);
        assert_eq!(down.next_up(), Some(d), "round-trip down/up failed at {d}");
    }
    assert_eq!(Decimal::MAX.next_up(), None);
    assert_eq!(Decimal::MIN.next_down(), None);

    // Adjacent ULP Decimal squeeze (`d < a < d.next_up()`) is genuinely Unsatisfiable:
    let d10 = Decimal::from(10);
    let d10_next = d10.next_up().unwrap();
    let squeezed_dec = FloatAndDecimalProbe::rule(move |s| s.dec_a > d10 && s.dec_a < d10_next);
    assert_eq!(squeezed_dec.is_satisfiable(), Satisfiability::Unsatisfiable);

    // 3. `char` witness materialization (`letter != 'a'` -> valid 1-Unicode-scalar `char` witness):
    let char_ne = FloatAndDecimalProbe::rule(|s| s.letter != 'a');
    let cw = char_ne.is_satisfiable().materialize().unwrap().unwrap();
    assert_ne!(cw.letter, 'a');
}

#[test]
fn policy_audit_rules_detects_redundant_and_contradictory_rules() {
    let policy = Policy::<Deal>::new()
        .must("POSITIVE_MIN", "min_price >= 100", |d| d.min_price >= 100)
        .unwrap()
        .must("REDUNDANT_NONNEG", "min_price >= 0", |d| d.min_price >= 0)
        .unwrap()
        .must("IMPOSSIBLE_CAP", "min_price < 50", |d| d.min_price < 50)
        .unwrap();

    let report = policy.audit_rules();
    assert!(!report.is_clean());
    assert!(report.unchecked_codes.is_empty());
    assert_eq!(
        report.issues,
        vec![
            RuleAuditIssue {
                code: "REDUNDANT_NONNEG".into(),
                severity: RuleSeverity::Must,
                kind: RuleAuditIssueKind::RedundantWithPrior {
                    implied_by_codes: vec!["POSITIVE_MIN".into()],
                },
            },
            RuleAuditIssue {
                code: "IMPOSSIBLE_CAP".into(),
                severity: RuleSeverity::Must,
                kind: RuleAuditIssueKind::ContradictsPriorMust {
                    prior_codes: vec!["POSITIVE_MIN".into()],
                },
            },
        ]
    );
}

#[test]
fn an_audit_with_an_undecided_rule_is_not_clean() {
    // `contains` is outside what the audit decides.
    let undecided = Policy::<Deal>::new()
        .must("MENTIONS_X", "code mentions x", |d| d.code.contains("x"))
        .unwrap();
    let report = undecided.audit_rules();
    assert!(report.issues.is_empty());
    assert_eq!(report.unchecked_codes, ["MENTIONS_X"]);
    assert!(!report.is_clean());

    // A decided rule beside an undecided one leaves exactly that one unchecked, once.
    let mixed = Policy::<Deal>::new()
        .must("POSITIVE_MIN", "min_price >= 100", |d| d.min_price >= 100)
        .unwrap()
        .must("MENTIONS_X", "code mentions x", |d| d.code.contains("x"))
        .unwrap()
        .warn("CAPPED", "ceiling < 500", |d| d.ceiling < 500)
        .unwrap();
    let report = mixed.audit_rules();
    assert_eq!(report.unchecked_codes, ["MENTIONS_X"]);
    assert!(!report.is_clean());

    let decided = Policy::<Deal>::new()
        .must("POSITIVE_MIN", "min_price >= 100", |d| d.min_price >= 100)
        .unwrap()
        .warn("CAPPED", "ceiling < 500", |d| d.ceiling < 500)
        .unwrap();
    let report = decided.audit_rules();
    assert!(report.unchecked_codes.is_empty());
    assert!(report.is_clean());
}
