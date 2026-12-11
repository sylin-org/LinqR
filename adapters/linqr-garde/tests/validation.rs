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
