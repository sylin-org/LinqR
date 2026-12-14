//! Translate between Cedar policy conditions and LinqR filter plans.
//!
//! Both directions support Boolean, signed and unsigned integer, string, and unit-enum resource
//! attributes, as well as `Option<T>` attributes guarded by Cedar `has` checks.
//! The Rust schema's leaf paths must match the corresponding Cedar attributes.
//!
//! # Example
//!
//! ```
//! use linqr::prelude::*;
//! use linqr_cedar::cedar_policy::{Authorizer, Context, Entities, PolicySet, Request};
//! use linqr_cedar::{emit_when, lift_authorization};
//!
//! #[derive(Queryable)]
//! struct Ticket {
//!     id: i64,
//!     open: bool,
//!     points: i64,
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // LinqR to Cedar: a filter becomes a `when` clause.
//!     let urgent = Ticket::filter(|t| t.open && t.points >= 8);
//!     let clause = emit_when(&urgent)?;
//!     let policies: PolicySet = format!("permit (principal, action, resource) {clause};").parse()?;
//!
//!     // Cedar to LinqR: with the resource unknown, what Cedar leaves undecided becomes a filter.
//!     let request = Request::builder()
//!         .principal(r#"User::"alice""#.parse()?)
//!         .action(r#"Action::"read""#.parse()?)
//!         .context(Context::empty())
//!         .build();
//!     let partial = Authorizer::new().is_authorized_partial(&request, &policies, &Entities::empty());
//!     let allowed: Filter<Ticket> = lift_authorization(&partial)?;
//!
//!     let tickets = vec![
//!         Ticket { id: 41, open: true, points: 3 },
//!         Ticket { id: 42, open: true, points: 8 },
//!     ];
//!     assert_eq!(tickets.apply(&allowed).select(|t| t.id).run()?, [42]);
//!     Ok(())
//! }
//! ```

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod emit;
mod lift;

pub use cedar_policy;
pub use emit::{emit_when, CedarEmitRefusal};
pub use lift::{lift_authorization, lift_permit, lift_permit_with_guard, CedarLiftRefusal};

use linqr::ir::{CmpOp, ValueKind};

fn supports_kind(kind: ValueKind) -> bool {
    matches!(
        kind,
        ValueKind::Bool
            | ValueKind::I64
            | ValueKind::U64
            | ValueKind::Str
            | ValueKind::Enum(_)
    )
}

fn supports_kind_cmp(op: CmpOp, left: ValueKind, right: ValueKind) -> bool {
    supports_kind(left)
        && left == right
        && (matches!(left, ValueKind::I64 | ValueKind::U64)
            || matches!(op, CmpOp::Eq | CmpOp::Ne))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cedar_policy::{Authorizer, Context, Decision, Entities, EntityUid, PolicySet, Request};
    use linqr::prelude::*;
    use serde_json::{json, Value};

    #[derive(Queryable, Clone, Debug)]
    struct Item {
        id: i64,
        label: String,
        note: Option<String>,
        price: Decimal,
        discount: Option<Decimal>,
    }

    fn item_entities(rows: &[Item]) -> Entities {
        let mut data = vec![json!({
            "uid": {"type": "User", "id": "alice"},
            "attrs": {},
            "parents": []
        })];
        for row in rows {
            let mut attrs = serde_json::Map::new();
            attrs.insert("id".into(), json!(row.id));
            attrs.insert("label".into(), json!(row.label));
            if let Some(note) = &row.note {
                attrs.insert("note".into(), json!(note));
            }
            data.push(json!({
                "uid": {"type": "Item", "id": row.id.to_string()},
                "attrs": Value::Object(attrs),
                "parents": []
            }));
        }
        Entities::from_json_value(Value::Array(data), None).unwrap()
    }

    fn partial_request() -> Request {
        Request::builder()
            .principal("User::\"alice\"".parse().unwrap())
            .action("Action::\"read\"".parse().unwrap())
            .context(Context::empty())
            .build()
    }

    fn allowed_ids(policies: &PolicySet, entities: &Entities, rows: &[Item]) -> Vec<i64> {
        let authorizer = Authorizer::new();
        rows.iter()
            .filter(|row| {
                let uid: EntityUid = format!("Item::\"{}\"", row.id).parse().unwrap();
                let req = Request::new(
                    "User::\"alice\"".parse().unwrap(),
                    "Action::\"read\"".parse().unwrap(),
                    uid,
                    Context::empty(),
                    None,
                )
                .unwrap();
                let resp = authorizer.is_authorized(&req, policies, entities);
                assert_eq!(resp.diagnostics().errors().count(), 0);
                resp.decision() == Decision::Allow
            })
            .map(|r| r.id)
            .collect()
    }

    #[test]
    fn contains_emits_and_lifts_faithfully_for_special_chars_unicode_empty_and_optionals() {
        let rows = vec![
            Item {
                id: 1,
                label: "alpha*beta\\gamma\"delta\ncafé".into(),
                note: Some("tag: VIP*1".into()),
                price: Decimal::new(1000, 2),
                discount: None,
            },
            Item {
                id: 2,
                label: "alphaXbeta\\gamma\"delta\ncafé".into(),
                note: None,
                price: Decimal::new(2000, 2),
                discount: Some(Decimal::new(150, 2)),
            },
            Item {
                id: 3,
                label: "plain".into(),
                note: Some("regular".into()),
                price: Decimal::new(3000, 2),
                discount: None,
            },
        ];
        let entities = item_entities(&rows);

        // Literal `*`, `\`, `"`, `\n`, and Unicode `café` inside `.contains(..)` must NOT act as wildcards:
        let tricky = "a*beta\\gamma\"delta\ncafé";
        let filters = [
            Item::filter(|p| p.label.contains(tricky)),
            Item::filter(q!(|p| p.label.contains(tricky))),
            Item::filter(|p| p.label.contains("")),
            Item::filter(q!(|p| p.note.is_some() && p.label.contains("alpha"))),
        ];

        for filter in &filters {
            let expected: Vec<i64> = (&rows).apply(filter).select(|p| p.id).all().run().unwrap();
            let clause = emit_when(filter).unwrap();
            let cedar: PolicySet =
                format!("permit (principal, action, resource) {clause};")
                    .parse()
                    .unwrap();
            assert_eq!(allowed_ids(&cedar, &entities, &rows), expected);

            // Round-trip lift back to LinqR Filter<Item> and verify identical selection:
            let partial = Authorizer::new().is_authorized_partial(
                &partial_request(),
                &cedar,
                &Entities::empty(),
            );
            let lifted = lift_authorization::<Item>(&partial).unwrap();
            let actual: Vec<i64> = (&rows).apply(&lifted).select(|p| p.id).all().run().unwrap();
            assert_eq!(actual, expected);
        }

        // Guarded optional `like "*VIP\**"` lifts and agrees with Cedar without AttrDoesNotExist:
        let opt_cedar: PolicySet =
            r#"permit (principal, action, resource) when { resource has note && resource.note like "*VIP\**" };"#
                .parse()
                .unwrap();
        assert_eq!(allowed_ids(&opt_cedar, &entities, &rows), vec![1]);
        let partial = Authorizer::new().is_authorized_partial(
            &partial_request(),
            &opt_cedar,
            &Entities::empty(),
        );
        let lifted = lift_authorization::<Item>(&partial).unwrap();
        let actual: Vec<i64> = (&rows).apply(&lifted).select(|p| p.id).all().run().unwrap();
        assert_eq!(actual, vec![1]);

        // Unsupported `like` patterns (suffix, prefix, multi-wildcard, exact) cleanly refuse to lift:
        for bad_pattern in [r#"*plain"#, r#"plain*"#, r#"*a*b*"#, r#"plain"#] {
            let bad: PolicySet = format!(
                r#"permit (principal, action, resource) when {{ resource.label like "{bad_pattern}" }};"#
            )
            .parse()
            .unwrap();
            let partial = Authorizer::new().is_authorized_partial(
                &partial_request(),
                &bad,
                &Entities::empty(),
            );
            assert_eq!(
                lift_authorization::<Item>(&partial).unwrap_err(),
                CedarLiftRefusal::UnsupportedExpression,
                "pattern {bad_pattern} must be refused"
            );
        }
    }

    #[test]
    fn emission_preserves_capture_errors() {
        let tick = std::cell::Cell::new(0);
        let plan = Item::plan().query(|item| {
            tick.set(tick.get() + 1);
            item.id >= tick.get() && item.note.is_some()
        });
        assert_eq!(
            emit_when(&plan),
            Err(CedarEmitRefusal::Capture(CaptureError::ReplayDrift))
        );
    }

    #[test]
    fn decimal_columns_and_literals_refuse_cleanly_without_affecting_other_columns() {
        // 1. Emit refusals for Decimal fields (comparisons, nullable checks, in-set, arithmetic):
        assert_eq!(
            emit_when(&Item::filter(|p| p.price == Decimal::new(10, 0))),
            Err(CedarEmitRefusal::UnsupportedAttribute("price".into()))
        );
        assert_eq!(
            emit_when(&Item::filter(q!(|p| p.price >= Decimal::new(1050, 2)))),
            Err(CedarEmitRefusal::UnsupportedAttribute("price".into()))
        );
        assert_eq!(
            emit_when(&Item::filter(|p| p.discount.is_some())),
            Err(CedarEmitRefusal::UnsupportedAttribute("discount".into()))
        );
        assert_eq!(
            emit_when(&Item::filter(|p| p.price.is_in([
                Decimal::new(10, 0),
                Decimal::new(20, 0)
            ]))),
            Err(CedarEmitRefusal::UnsupportedAttribute("price".into()))
        );

        // 2. Lift refusals for Cedar policies touching Decimal attributes on `Item`:
        for cond in [
            "resource.price == 10",
            "resource has price",
            "resource has discount",
            r#"resource.price like "*10*""#,
        ] {
            let cedar: PolicySet =
                format!("permit (principal, action, resource) when {{ {cond} }};")
                    .parse()
                    .unwrap();
            let partial = Authorizer::new().is_authorized_partial(
                &partial_request(),
                &cedar,
                &Entities::empty(),
            );
            let err = lift_authorization::<Item>(&partial).unwrap_err();
            assert!(
                matches!(err, CedarLiftRefusal::UnsupportedAttribute(ref p) if p == "price" || p == "discount"),
                "expected UnsupportedAttribute for `{cond}`, got {err:?}"
            );
        }

        // 3. Supported columns on an entity that also carries Decimal fields still emit & lift cleanly:
        let clause = emit_when(&Item::filter(|p| p.id >= 2 && p.label.contains("plain"))).unwrap();
        let cedar: PolicySet = format!("permit (principal, action, resource) {clause};")
            .parse()
            .unwrap();
        let partial = Authorizer::new().is_authorized_partial(
            &partial_request(),
            &cedar,
            &Entities::empty(),
        );
        assert!(lift_authorization::<Item>(&partial).is_ok());
    }

    #[test]
    fn lift_permit_combines_cedar_row_scope_and_column_guard() {
        use linqr::entity::ColumnDef;
        use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};

        struct DenyNote;
        impl GuardContributor<()> for DenyNote {
            fn check_column(
                &self,
                column: &ColumnDef,
                _usage: ColumnUsage,
                _context: &(),
            ) -> AccessDecision {
                if column.path == ["note"] {
                    AccessDecision::Deny("note is restricted".into())
                } else {
                    AccessDecision::Abstain
                }
            }
        }

        let rows = vec![
            Item {
                id: 1,
                label: "alpha".into(),
                note: Some("VIP".into()),
                price: Decimal::new(1000, 2),
                discount: None,
            },
            Item {
                id: 2,
                label: "beta".into(),
                note: Some("std".into()),
                price: Decimal::new(2000, 2),
                discount: None,
            },
        ];
        let cedar: PolicySet =
            r#"permit (principal, action, resource) when { resource has note && resource.note == "VIP" };"#
                .parse()
                .unwrap();
        let partial = Authorizer::new().is_authorized_partial(
            &partial_request(),
            &cedar,
            &Entities::empty(),
        );

        let row_only = lift_permit::<Item>(&partial).unwrap();
        assert_eq!(
            (&rows)
                .permit(&row_only)
                .select(|p| p.id)
                .all()
                .run()
                .unwrap(),
            vec![1]
        );

        let guard = Guard::allow_unclassified().with(DenyNote);
        let guarded = lift_permit_with_guard::<Item, _>(&partial, guard, ()).unwrap();
        assert_eq!(
            (&rows)
                .permit(&guarded)
                .query(|p| p.id == 2)
                .or(|p| p.id == 3)
                .select(|p| p.id)
                .all()
                .run()
                .unwrap(),
            Vec::<i64>::new()
        );
        let denied = (&rows)
            .permit(&guarded)
            .select(|p| p.note)
            .all()
            .run()
            .unwrap_err();
        assert!(matches!(
            denied,
            GuardedError::Denied(ref d) if d.field == "note" && d.usage == ColumnUsage::Project
        ));
    }

    #[test]
    fn emit_when_refuses_unsupported_string_transforms_and_suffix() {
        assert_eq!(
            emit_when(&Item::filter(|p| p.label.ends_with("x"))),
            Err(CedarEmitRefusal::UnsupportedExpression)
        );
        assert_eq!(
            emit_when(&Item::filter(|p| p.label.to_lowercase() == "plain")),
            Err(CedarEmitRefusal::UnsupportedExpression)
        );
        assert_eq!(
            emit_when(&Item::filter(|p| p.label.to_uppercase() == "PLAIN")),
            Err(CedarEmitRefusal::UnsupportedExpression)
        );
    }
}
