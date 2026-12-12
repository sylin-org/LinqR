use garde::Validate;
use linqr::prelude::*;
use linqr_garde::GardePolicyExt;
use linqr_rules::{Policy, RuleSeverity};

#[derive(Queryable)]
struct Limits {
    maximum: i64,
}

#[derive(Queryable)]
struct Order {
    quantity: i64,
    limits: Limits,
    expedited: bool,
}

type OrderPolicy = Policy<Order>;

#[derive(garde::Validate)]
#[garde(context(OrderPolicy as policy))]
struct Request {
    #[garde(length(min = 1))]
    name: String,
    #[garde(custom(policy.as_garde()))]
    order: Order,
}

fn policy() -> OrderPolicy {
    Policy::new()
        .with_rule(
            "capacity",
            RuleSeverity::Must,
            "Quantity exceeds capacity",
            Order::plan().query(q!(|p| p.quantity <= p.limits.maximum)),
        )
        .unwrap()
        .with_rule(
            "expedited",
            RuleSeverity::Warn,
            "Expedited processing is recommended",
            Order::plan().query(q!(|p| p.expedited)),
        )
        .unwrap()
}

#[test]
fn custom_derive_runs_required_rules_alongside_built_in_rules() {
    let policy = policy();
    let mut request = Request {
        name: String::new(),
        order: Order {
            quantity: 750,
            limits: Limits { maximum: 2 },
            expedited: false,
        },
    };
    let errors = request.validate_with(&policy).unwrap_err();
    let errors: Vec<_> = errors
        .iter()
        .map(|(p, e)| (p.to_string(), e.to_string()))
        .collect();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors[0].0, "name");
    assert_eq!(
        errors[1],
        (
            "order".into(),
            "Quantity exceeds capacity (capacity)".into()
        )
    );

    request.name = "A name".into();
    request.order.quantity = 2;
    assert!(request.validate_with(&policy).is_ok());
}

#[test]
fn a_row_report_maps_failures_to_nested_and_top_level_fields() {
    let policy = policy()
        .with_rule(
            "root",
            RuleSeverity::Must,
            "",
            Order::plan().query(q!(|_p| false)),
        )
        .unwrap();
    let row = Order {
        quantity: 750,
        limits: Limits { maximum: 2 },
        expedited: false,
    };
    let errors = policy.validate_garde(&row).unwrap_err();
    let paths: Vec<_> = errors.iter().map(|(path, _)| path.to_string()).collect();
    assert_eq!(&paths[..2], ["limits.maximum", "quantity"]);
    assert!(errors.iter().last().unwrap().0.is_empty());
}

#[test]
fn multi_clause_conjunction_flags_all_broken_structural_paths_even_with_rule_labels() {
    #[linqr_rules::rules]
    #[derive(Queryable)]
    struct LineItem {
        #[rule(label = "Ordered quantity")]
        qty: i64,
        #[rule(label = "Unit price (cents)")]
        unit_cents: i64,
        #[rule(label = "SKU code")]
        sku: String,
    }

    let policy = Policy::<LineItem>::new()
        .must("LINE-01", "Valid line item", |item| {
            item.qty > 0 && item.unit_cents > 0 && !item.sku.is_empty()
        })
        .unwrap();

    let broken = LineItem {
        qty: 0,
        unit_cents: -50,
        sku: String::new(),
    };
    let report = policy.validate_garde(&broken).unwrap_err();
    let paths: Vec<_> = report.iter().map(|(path, _)| path.to_string()).collect();
    // Structural Rust column paths are used (not human `#[rule(label)]` strings), and all 3 fail in one pass:
    assert_eq!(paths, vec!["qty", "sku", "unit_cents"]);
}

#[test]
fn garde_attributes_contains_and_decimal_predicates_across_nested_paths_and_custom_derive() {
    #[linqr_rules::rules]
    #[derive(Queryable)]
    struct Pricing {
        #[rule(label = "Unit price")]
        unit_price: Decimal,
        #[rule(label = "Discount")]
        discount: Decimal,
    }

    #[linqr_rules::rules]
    #[derive(Queryable)]
    struct Quote {
        #[rule(label = "Notes")]
        notes: String,
        pricing: Pricing,
    }

    type QuotePolicy = Policy<Quote>;

    #[derive(garde::Validate)]
    #[garde(context(QuotePolicy as policy))]
    struct QuoteRequest {
        #[garde(length(min = 1))]
        caller: String,
        #[garde(custom(policy.as_garde()))]
        quote: Quote,
    }

    let policy = Policy::<Quote>::new()
        .must("QUOTE-PRICE", "Net unit price must be at least 10.00", |row| {
            row.pricing.unit_price - row.pricing.discount >= Decimal::new(10, 0)
        })
        .unwrap()
        .must(
            "QUOTE-TAG",
            "Notes must include approval reference",
            q!(|row| row.notes.contains("APPROVED")),
        )
        .unwrap();

    // Passing quote succeeds in both `validate_garde` and `#[garde(custom(policy.as_garde()))]`:
    let valid = QuoteRequest {
        caller: "ops".into(),
        quote: Quote {
            notes: "APPROVED-2026".into(),
            pricing: Pricing {
                unit_price: Decimal::new(1550, 2),
                discount: Decimal::new(250, 2),
            },
        },
    };
    assert!(policy.validate_garde(&valid.quote).is_ok());
    assert!(valid.validate_with(&policy).is_ok());

    // Failing both `Decimal` arithmetic predicate and `.contains(..)` predicate attributes every
    // participating structural path (`notes`, `pricing.discount`, `pricing.unit_price`):
    let failing = QuoteRequest {
        caller: "ops".into(),
        quote: Quote {
            notes: "draft only".into(),
            pricing: Pricing {
                unit_price: Decimal::new(1100, 2),
                discount: Decimal::new(250, 2),
            },
        },
    };
    let report = policy.validate_garde(&failing.quote).unwrap_err();
    let entries: Vec<(String, String)> = report
        .iter()
        .map(|(path, err)| (path.to_string(), err.to_string()))
        .collect();
    let paths: Vec<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths,
        vec!["pricing.discount", "pricing.unit_price", "notes"]
    );
    assert!(entries[0].1.contains("QUOTE-PRICE"));
    assert!(entries[1].1.contains("QUOTE-PRICE"));
    assert!(entries[2].1.contains("QUOTE-TAG"));

    let derive_err = failing.validate_with(&policy).unwrap_err();
    let derive_entries: Vec<(String, String)> = derive_err
        .iter()
        .map(|(path, err)| (path.to_string(), err.to_string()))
        .collect();
    assert_eq!(derive_entries.len(), 1);
    assert_eq!(derive_entries[0].0, "quote");
    assert!(derive_entries[0].1.contains("QUOTE-PRICE"));
    assert!(derive_entries[0].1.contains("QUOTE-TAG"));

    // Checked `Decimal` overflow inside a rule still attributes the failing fields cleanly:
    let overflow_quote = Quote {
        notes: "APPROVED".into(),
        pricing: Pricing {
            unit_price: Decimal::try_new(-Decimal::MAX_MANTISSA, 0).unwrap(),
            discount: Decimal::ONE,
        },
    };
    let overflow_report = policy.validate_garde(&overflow_quote).unwrap_err();
    let overflow_paths: Vec<String> = overflow_report
        .iter()
        .map(|(path, _)| path.to_string())
        .collect();
    assert_eq!(
        overflow_paths,
        vec!["pricing.discount", "pricing.unit_price"]
    );
}
