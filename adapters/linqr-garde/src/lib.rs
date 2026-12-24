//! Apply LinqR policies alongside Garde validation rules.
//!
//! `#[garde(custom(policy.as_garde()))]` applies the policy to the annotated field
//! of a Garde DTO. Use [`GardePolicyExt::validate_garde`] when reporting errors at
//! individual paths within the validated row.
//!
//! # Example
//!
//! ```
//! use garde::Validate;
//! use linqr::policy::{Policy, PolicyExt};
//! use linqr::prelude::*;
//! use linqr_garde::GardePolicyExt;
//!
//! #[derive(Queryable)]
//! struct Order {
//!     quantity: i64,
//!     capacity: i64,
//! }
//!
//! type OrderPolicy = Policy<Order>;
//!
//! #[derive(Validate)]
//! #[garde(context(OrderPolicy as policy))]
//! struct Request {
//!     #[garde(length(min = 1))]
//!     name: String,
//!     #[garde(custom(policy.as_garde()))]
//!     order: Order,
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let policy = Order::policy().must("capacity", "Quantity exceeds capacity", |o| {
//!         o.quantity <= o.capacity
//!     })?;
//!
//!     let request = Request {
//!         name: "Restock".into(),
//!         order: Order { quantity: 750, capacity: 2 },
//!     };
//!     let report = request.validate_with(&policy).unwrap_err();
//!     let (path, error) = report.iter().next().unwrap();
//!
//!     assert_eq!(path.to_string(), "order");
//!     assert_eq!(error.to_string(), "Quantity exceeds capacity (capacity)");
//!     Ok(())
//! }
//! ```

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use garde::error::{Path, Report};
use linqr::policy::{Policy, RuleSeverity, Violation};
use linqr::Queryable;
use std::collections::BTreeSet;

pub trait GardePolicyExt<T: Queryable> {
    /// Returns a custom field validator for `#[garde(custom(policy.as_garde()))]`.
    ///
    /// Garde attaches the required rule failures to the annotated field.
    fn as_garde<C>(&self) -> impl FnOnce(&T, &C) -> garde::Result + '_;

    /// Reports failures of required rules on the structural column paths of the failed clauses.
    /// A rule with no column references produces an error at the root.
    fn validate_garde(&self, row: &T) -> Result<(), Report>;
}

impl<T: Queryable> GardePolicyExt<T> for Policy<T> {
    fn as_garde<C>(&self) -> impl FnOnce(&T, &C) -> garde::Result + '_ {
        move |row, _| {
            let messages: Vec<_> = required_violations(self, row)
                .map(|violation| rule_message(&violation))
                .collect();
            if messages.is_empty() {
                Ok(())
            } else {
                Err(garde::Error::new(messages.join("\n")))
            }
        }
    }

    fn validate_garde(&self, row: &T) -> Result<(), Report> {
        let mut report = Report::new();
        for violation in required_violations(self, row) {
            let paths: BTreeSet<&'static [&'static str]> = violation
                .clauses
                .iter()
                .filter(|clause| !clause.passed)
                .flat_map(|clause| clause.columns.iter().map(|col| col.path.as_slice()))
                .collect();
            let error = garde::Error::new(rule_message(&violation));
            if paths.is_empty() {
                report.append(Path::empty(), error);
            } else {
                for segments in paths {
                    let path = segments
                        .iter()
                        .fold(Path::empty(), |path, part| path.join(part));
                    report.append(path, error.clone());
                }
            }
        }
        if report.is_empty() {
            Ok(())
        } else {
            Err(report)
        }
    }
}

fn required_violations<T: Queryable>(
    policy: &Policy<T>,
    row: &T,
) -> impl Iterator<Item = Violation> + use<T> {
    // A validation decision preserves the input and first error. Forms also
    // need the failing columns, including when a calculation overflowed.
    policy
        .explain(row)
        .into_iter()
        .filter(|violation| violation.severity == RuleSeverity::Must)
}

fn rule_message(violation: &Violation) -> String {
    if let Some(error) = &violation.error {
        return format!("{} ({})", error, violation.code);
    }
    if violation.description.is_empty() {
        violation.code.clone()
    } else {
        format!("{} ({})", violation.description, violation.code)
    }
}
