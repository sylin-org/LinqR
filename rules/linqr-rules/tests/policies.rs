use linqr::prelude::*;
use linqr_rules::{rules, Policy, PolicyExt, RuleError, RuleSeverity, Validatable, Validate};

#[rules]
#[derive(Queryable, Debug)]
struct Order {
    paid: bool,
    #[rule(label = "Unit price")]
    price: i64,
    units: i64,
}

#[rules]
impl Order {
    fn total(&self) -> i64 { self.price * self.units }

    fn eligible(&self, minimum: i64) -> bool { self.paid && self.total() >= minimum }
}

#[derive(Debug, Validatable)]
struct Batch(Vec<Order>);

#[test]
fn a_refused_capture_never_becomes_a_policy_rule() -> Result<(), RuleError> {
    let too_many = |order: &OrderProxy| {
        (0..=linqr::ir::MAX_DECISIONS_PER_PROBE).filter(|_| order.units >= 1).count() > 2
    };
    let expected = RuleError::Capture(CaptureError::DecisionsPerProbe);
    assert!(matches!(Order::policy().must("long", "", too_many), Err(error) if error == expected));
    assert!(matches!(Order::policy().must_plan("long", "", Order::filter(too_many)), Err(error) if error == expected));

    let mut policy = Order::policy().must("paid", "", |order| order.paid)?;
    let cached = policy.compliant_filter();
    let refused = policy.add_rule("long", RuleSeverity::Must, "", Order::plan().query(too_many));
    assert_eq!(refused, Err(expected));
    assert_eq!(policy.len(), 1);
    assert_eq!(policy.compliant_filter().describe(), cached.describe());
    assert!(policy.explain(&Order { paid: true, price: 0, units: 0 }).is_empty());
    Ok(())
}

#[test]
fn vocabulary_is_shared_between_ordinary_rust_and_both_frontends() {
    let orders = vec![
        Order { paid: true, price: 8, units: 2 },
        Order { paid: false, price: 30, units: 2 },
    ];
    assert_eq!(orders[0].total(), 16);
    assert!(orders[0].eligible(15));
    assert_eq!(orders.query(|order| order.eligible(15)).count().unwrap(), 1);
    assert_eq!(orders.query(q!(|order| order.eligible(15))).count().unwrap(), 1);
    assert_eq!(orders.sum(|order| order.total()), Ok(76));
    assert_eq!(orders.sum(q!(|order| order.total())), Ok(76));
}

#[test]
fn rules_keep_codes_labels_and_ownership() -> Result<(), RuleError> {
    let mut policy = Policy::new().with_rule(
        "price", RuleSeverity::Must, "Positive unit price", Order::plan().query(|order| order.price > 0),
    )?;
    assert!(matches!(policy.add_rule(
        "duplicate", RuleSeverity::Warn, "", Order::plan().query(q!(|order| order.price >= 1)),
    ), Err(RuleError::DuplicatePredicate)));
    policy.add_rule("paid", RuleSeverity::Warn, "Payment advised", Order::plan().query(|order| order.paid))?;
    let batch = Batch((0..70).map(|i| Order {
        paid: false, units: 1, price: if i == 65 { -4 } else { 10 },
    }).collect());
    let pointer = batch.0.as_ptr();
    let explain = policy.explain(&batch.0[65]);
    assert_eq!(explain.iter().map(|v| v.code.as_str()).collect::<Vec<_>>(), ["price", "paid"]);
    assert!(explain[0].clauses[0].expression.contains("Unit price"));
    let triage = policy.triage(&batch.0);
    assert_eq!(triage.accepted.len(), 69);
    assert_eq!(triage.rejected[0].0, 65);
    assert_eq!(batch.0.apply(&policy.violating_plan()).count().unwrap(), 1);
    let (value, violations) = batch.validate(&policy).unwrap_err().into_parts();
    assert_eq!(value.0.as_ptr(), pointer);
    assert_eq!(violations[0].index, Some(65));
    assert!((&value.0[0]).validate(&policy).is_ok());
    Ok(())
}

#[test]
fn rejected_propagates_as_std_error_even_for_bare_non_debug_entities() {
    #[derive(Queryable)]
    struct BareItem {
        secret_token: String,
        active: bool,
    }

    fn require_active(item: BareItem, policy: &Policy<BareItem>) -> Result<BareItem, Box<dyn std::error::Error>> {
        Ok(item.validate(policy)?)
    }

    let policy = Policy::new()
        .with_rule("ACT-01", RuleSeverity::Must, "Must be active", BareItem::plan().query(|i| i.active))
        .unwrap();
    let err = require_active(
        BareItem { secret_token: "super-secret-pii".into(), active: false },
        &policy,
    )
    .err()
    .expect("inactive item is rejected");
    let display = err.to_string();
    let debug = format!("{err:?}");
    assert!(display.contains("ACT-01"), "{display}");
    assert!(!display.contains("super-secret-pii"), "Display must not leak rejected payload");
    assert!(!debug.contains("super-secret-pii"), "Debug must not leak rejected payload");
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Standard,
    Preferred,
    Enterprise,
}

#[rules]
#[derive(Queryable, Debug)]
struct Subscription {
    tier: Tier,
    currency: String,
    seats: u64,
    discount_pct: i16,
    override_cap: Option<i64>,
    starts_on: Date,
    #[linqr(val)]
    manual_hold: bool,
}

#[rules]
impl Subscription {
    fn plan_tier(&self) -> Tier {
        self.tier
    }

    fn billing_currency(&self) -> &str {
        self.currency.trim()
    }

    fn normalized_currency(&self) -> String {
        self.currency.trim().to_string()
    }

    fn seat_count(&self) -> u64 {
        self.seats
    }

    fn rebate_pct(&self) -> i16 {
        self.discount_pct
    }

    fn effective_cap(&self) -> i64 {
        self.override_cap.unwrap_or(100)
    }

    fn start_date(&self) -> Date {
        self.starts_on
    }

    fn is_held(&self) -> bool {
        self.manual_hold
    }

    fn ready_for_launch(&self, cutoff: Date) -> bool {
        !self.is_held()
            && self.plan_tier() != Tier::Standard
            && self.billing_currency() == "USD"
            && self.seat_count() >= 5
            && self.rebate_pct() <= 30
            && self.effective_cap() >= 100
            && self.start_date() >= cutoff
    }
}

#[test]
fn rules_generalize_across_column_types_and_terse_policy_builders() -> Result<(), RuleError> {
    let launch_day = Date::from_ymd(2026, 5, 1).unwrap();
    let subs = vec![
        Subscription {
            tier: Tier::Enterprise,
            currency: " USD ".into(),
            seats: 25,
            discount_pct: 15,
            override_cap: None,
            starts_on: Date::from_ymd(2026, 6, 1).unwrap(),
            manual_hold: false,
        },
        Subscription {
            tier: Tier::Standard,
            currency: "USD".into(),
            seats: 10,
            discount_pct: 5,
            override_cap: Some(250),
            starts_on: Date::from_ymd(2026, 6, 1).unwrap(),
            manual_hold: false,
        },
        Subscription {
            tier: Tier::Preferred,
            currency: "USD".into(),
            seats: 8,
            discount_pct: 45,
            override_cap: Some(150),
            starts_on: Date::from_ymd(2026, 6, 1).unwrap(),
            manual_hold: false,
        },
    ];

    assert!(subs[0].ready_for_launch(launch_day));
    assert_eq!(subs[0].normalized_currency(), "USD");
    assert!(!subs[1].ready_for_launch(launch_day));
    assert!(!subs[2].ready_for_launch(launch_day));

    let unadorned: Vec<(Tier, String)> = subs
        .query(|s| s.ready_for_launch(launch_day))
        .select(|s| (s.plan_tier(), s.normalized_currency()))
        .collect_into().unwrap();
    let explicit: Vec<(Tier, String)> = subs
        .query(q!(|s| s.ready_for_launch(launch_day)))
        .select(q!(|s| (s.plan_tier(), s.normalized_currency())))
        .collect_into().unwrap();
    assert_eq!(unadorned, vec![(Tier::Enterprise, "USD".into())]);
    assert_eq!(explicit, vec![(Tier::Enterprise, "USD".into())]);

    let saved_hold_rule = Subscription::plan().query(|s| !s.is_held());
    let saved_rebate_advisory = Subscription::plan().query(q!(|s| s.rebate_pct() <= 20));
    let policy = Subscription::policy()
        .must("LAUNCH-01", "Meets paid tier launch criteria", |s| {
            s.plan_tier() != Tier::Standard && s.seat_count() >= 5 && s.start_date() >= launch_day
        })?
        .must_plan("HOLD-01", "Not under manual hold", saved_hold_rule)?
        .warn("CURR-01", "Billed in USD", q!(|s| s.billing_currency() == "USD"))?
        .warn_plan("DISC-01", "Discount stays within standard 20% band", saved_rebate_advisory)?;

    assert!((&subs[0]).validate(&policy).is_ok());
    let rejected = (&subs[1]).validate(&policy).unwrap_err();
    assert_eq!(rejected.violations.len(), 1);
    assert_eq!(rejected.violations[0].code, "LAUNCH-01");

    // `subs[2]` passes all `Must` rules but triggers the `DISC-01` warning in `explain`.
    assert!((&subs[2]).validate(&policy).is_ok());
    let warnings = policy.explain(&subs[2]);
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].code, "DISC-01");
    assert_eq!(warnings[0].severity, RuleSeverity::Warn);
    Ok(())
}

#[rules]
#[derive(Queryable, Debug)]
struct FeeSchedule {
    vip: bool,
    tier: Tier,
    #[rule(label = "Base fee")]
    fee: i64,
    divisor: i64,
    code: String,
}

#[rules]
impl FeeSchedule {
    fn effective_fee(&self) -> i64 {
        if self.vip {
            0
        } else {
            match self.tier {
                Tier::Enterprise => 5,
                Tier::Preferred => self.fee / 2,
                Tier::Standard => self.fee,
            }
        }
    }

    fn effective_tier(&self) -> Tier {
        if self.vip {
            Tier::Enterprise
        } else {
            self.tier
        }
    }
}

#[test]
fn single_pass_rules_support_branching_literals_policy_merge_and_full_clause_tracing() -> Result<(), RuleError> {
    let rows = vec![
        FeeSchedule { vip: true, tier: Tier::Standard, fee: 80, divisor: 2, code: "OK".into() },
        FeeSchedule { vip: false, tier: Tier::Enterprise, fee: 80, divisor: 2, code: "OK".into() },
        FeeSchedule { vip: false, tier: Tier::Preferred, fee: 80, divisor: 2, code: "OK".into() },
        FeeSchedule { vip: false, tier: Tier::Standard, fee: -10, divisor: 0, code: "".into() },
    ];

    // Native Rust, unadorned closure, and `q!` agree on `if`/`match` rules with literal branches:
    let native_fees: Vec<i64> = rows.iter().map(FeeSchedule::effective_fee).collect();
    let unadorned_fees: Vec<i64> = rows.select(|r| r.effective_fee()).to_vec().unwrap();
    let explicit_fees: Vec<i64> = rows.select(q!(|r| r.effective_fee())).to_vec().unwrap();
    assert_eq!(native_fees, vec![0, 5, 40, -10]);
    assert_eq!(unadorned_fees, native_fees);
    assert_eq!(explicit_fees, native_fees);

    assert_eq!(rows[0].effective_tier(), Tier::Enterprise);
    let enterprise_count = rows.query(|r| r.effective_tier() == Tier::Enterprise).count().unwrap();
    assert_eq!(enterprise_count, 2);

    // Policy::merge / with_policy atomically detects duplicate codes and predicates:
    let base = FeeSchedule::policy()
        .must("FEE-01", "Positive fee and non-empty code", |r| r.fee > 0 && !r.code.is_empty())?;
    let guard_div = FeeSchedule::policy()
        .must("DIV-01", "Safe ratio", q!(|r| r.divisor != 0 && 100 / r.divisor >= 10))?;
    let merged = base.clone().with_policy(&guard_div)?;
    assert_eq!(merged.len(), 2);

    let dup_pred = FeeSchedule::policy().must("OTHER", "Dup", q!(|r| r.fee >= 1 && !r.code.is_empty()))?;
    let mut untouched = base.clone();
    assert_eq!(untouched.merge(&dup_pred), Err(RuleError::DuplicatePredicate));
    assert_eq!(untouched.len(), 1);

    // Full-conjunct tracing reports BOTH broken fields on `FEE-01` with clean human formatting,
    // while `DIV-01` stops after `divisor != 0` fails so `100 / 0` does not error:
    let violations = merged.explain(&rows[3]);
    assert_eq!(violations.len(), 2);
    let fee_v = &violations[0];
    assert_eq!(fee_v.clauses.len(), 2);
    assert!(fee_v.clauses.iter().all(|c| !c.passed));
    assert_eq!(fee_v.clauses[0].actual[0], ("Base fee".into(), "-10".into()));
    assert_eq!(fee_v.clauses[0].columns[0].path, &["fee"]);
    assert_eq!(fee_v.clauses[1].columns[0].path, &["code"]);

    let div_v = &violations[1];
    assert_eq!(div_v.error, None);
    assert_eq!(div_v.clauses.len(), 1);
    assert!(!div_v.clauses[0].passed);

    let audited: Vec<usize> = merged.audit_slice(&rows).map(|(idx, _, _)| idx).collect();
    assert_eq!(audited, vec![3]);
    Ok(())
}

#[rules]
#[derive(Queryable, Debug, Clone)]
struct Invoice {
    #[rule(label = "Unit price")]
    unit_price: Decimal,
    quantity: Decimal,
    #[rule(label = "Vendor note")]
    vendor_note: String,
    discount: Option<Decimal>,
}

#[rules]
impl Invoice {
    fn gross_amount(&self) -> Decimal {
        self.unit_price * self.quantity
    }

    fn within_budget(&self, limit: Decimal) -> bool {
        self.gross_amount() <= limit
    }

    fn approved_vendor(&self) -> bool {
        self.vendor_note.contains("APPROVED")
    }
}

#[test]
fn rules_and_policy_support_decimal_and_contains_across_frontends_explain_and_introspection(
) -> Result<(), RuleError> {
    let cap = Decimal::new(50000, 2); // 500
    let rows = vec![
        Invoice {
            unit_price: Decimal::new(1250, 2), // 12.5
            quantity: Decimal::new(10, 0),
            vendor_note: "APPROVED: tier-1".into(),
            discount: Some(Decimal::new(50, 2)), // 0.5
        },
        Invoice {
            unit_price: Decimal::new(30000, 2), // 300
            quantity: Decimal::new(2, 0),
            vendor_note: "pending review".into(),
            discount: None,
        },
        Invoice {
            unit_price: Decimal::try_new(Decimal::MAX_MANTISSA, 0).unwrap(),
            quantity: Decimal::new(2, 0),
            vendor_note: "APPROVED: overflow".into(),
            discount: None,
        },
    ];

    // Native Rust, unadorned closure, and `q!` agree on `#[rules]` Decimal + `.contains(..)` methods:
    assert_eq!(rows[0].gross_amount(), Decimal::new(125, 0));
    assert!(rows[0].within_budget(cap));
    assert!(rows[0].approved_vendor());
    assert!(!rows[1].within_budget(cap));
    assert!(!rows[1].approved_vendor());

    let inline_gross: Vec<Decimal> = rows[..2].select(|inv| inv.gross_amount()).to_vec().unwrap();
    let explicit_gross: Vec<Decimal> = rows[..2].select(q!(|inv| inv.gross_amount())).to_vec().unwrap();
    assert_eq!(
        inline_gross,
        vec![Decimal::new(125, 0), Decimal::new(600, 0)]
    );
    assert_eq!(explicit_gross, inline_gross);

    let inline_ok = rows[..2]
        .query(|inv| inv.within_budget(cap) && inv.approved_vendor())
        .count().unwrap();
    let explicit_ok = rows[..2]
        .query(q!(|inv| inv.within_budget(cap) && inv.approved_vendor()))
        .count().unwrap();
    assert_eq!(inline_ok, 1);
    assert_eq!(explicit_ok, 1);

    // Policy with Decimal threshold + `.contains(..)` and canonical duplicate detection
    // (10.50 normalizes to 10.5 so duplicate predicates are caught across frontends):
    let mut policy = Invoice::policy()
        .must("CAP-01", "Gross amount stays within budget", |inv| {
            inv.within_budget(cap)
        })?
        .must("VEND-01", "Vendor note must carry approval tag", q!(|inv| {
            inv.approved_vendor()
        }))?
        .warn("MIN-01", "Unit price at least 10.5", |inv| {
            inv.unit_price >= Decimal::new(1050, 2)
        })?;

    assert_eq!(
        policy.add_rule(
            "MIN-DUP",
            RuleSeverity::Warn,
            "Normalized duplicate",
            Invoice::plan().query(q!(|inv| inv.unit_price >= Decimal::new(105, 1))),
        ),
        Err(RuleError::DuplicatePredicate)
    );
    assert_eq!(
        policy.add_rule(
            "VEND-DUP",
            RuleSeverity::Must,
            "Duplicate contains",
            Invoice::plan().query(|inv| inv.vendor_note.contains("APPROVED")),
        ),
        Err(RuleError::DuplicatePredicate)
    );

    // Compliant / violating introspection and description:
    assert!(policy.compliant_plan().describe().contains("contains"));
    assert_eq!(rows[..2].apply(&policy.compliant_filter()).count().unwrap(), 1);
    assert_eq!(rows[..2].apply(&policy.violating_filter()).count().unwrap(), 1);

    // Violation reporting & `explain` inspect labels, normalized Decimal formatting, and columns:
    assert!((&rows[0]).validate(&policy).is_ok());
    let rejected = (&rows[1]).validate(&policy).unwrap_err();
    let codes: Vec<&str> = rejected.violations.iter().map(|v| v.code.as_str()).collect();
    assert_eq!(codes, vec!["CAP-01", "VEND-01"]);

    let cap_clause = &rejected.violations[0].clauses[0];
    assert!(!cap_clause.passed);
    assert!(cap_clause.expression.contains("Unit price"));
    assert!(cap_clause.expression.contains("500"));
    assert_eq!(cap_clause.actual[0], ("Unit price".into(), "300".into()));
    assert_eq!(cap_clause.columns[0].path, &["unit_price"]);

    let vend_clause = &rejected.violations[1].clauses[0];
    assert!(!vend_clause.passed);
    assert!(vend_clause.expression.contains("contains(Vendor note, \"APPROVED\")"));
    assert_eq!(vend_clause.columns[0].path, &["vendor_note"]);
    assert_eq!(
        vend_clause.actual[0],
        ("Vendor note".into(), "\"pending review\"".into())
    );

    // Triage & audit_slice work over Decimal + contains policies:
    let triage = policy.triage(&rows[..2]);
    assert_eq!(triage.accepted.len(), 1);
    assert_eq!(triage.rejected.len(), 1);
    assert_eq!(triage.rejected[0].0, 1);

    // Checked Decimal overflow inside a rule surfaces `EvalError::ArithmeticOverflow` in `explain`:
    let overflow_violations = policy.explain(&rows[2]);
    assert_eq!(overflow_violations.len(), 1);
    assert_eq!(overflow_violations[0].code, "CAP-01");
    assert_eq!(
        overflow_violations[0].error,
        Some(EvalError::ArithmeticOverflow)
    );
    Ok(())
}
