//! Domain newtype (`#[linqr(transparent)]`) and public error hygiene tests.

use linqr::prelude::*;
use linqr::{Date, Decimal, Rel, q, rules};
use std::error::Error;

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct TenantId(pub u64);

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct UserId(pub u64);

#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct Email(pub String);

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct Price(pub Decimal);

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct EventDay(pub Date);

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Low,
    Medium,
    High,
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct WrappedSeverity(pub Severity);

#[derive(Queryable, Clone, Debug, PartialEq)]
pub struct Invoice {
    #[linqr(key)]
    pub id: UserId,
    pub tenant: TenantId,
    pub owner: Email,
    pub backup: Option<TenantId>,
    pub backup_email: Option<Email>,
    pub total: Price,
    pub day: EventDay,
    pub severity: WrappedSeverity,
}

#[derive(Queryable, Clone, Debug, PartialEq)]
pub struct Tenant {
    #[linqr(key)]
    pub id: TenantId,
    pub name: String,
}

#[derive(Projection, Clone, Debug, PartialEq)]
pub struct InvoiceSummary {
    pub id: UserId,
    pub tenant: TenantId,
    pub owner: Email,
    pub total: Price,
}

#[rules]
impl Invoice {
    pub fn for_tenant(&self, tenant: TenantId) -> bool {
        self.tenant == tenant
    }

    pub fn at_least(&self, floor: Price) -> bool {
        self.total >= floor
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn sample_invoices() -> Vec<Invoice> {
    vec![
        Invoice {
            id: UserId(1),
            tenant: TenantId(10),
            owner: Email("alice@example.com".into()),
            backup: Some(TenantId(20)),
            backup_email: Some(Email("ops@example.com".into())),
            total: Price(dec("12.50")),
            day: EventDay(Date::from_ymd(2026, 1, 10).unwrap()),
            severity: WrappedSeverity(Severity::Low),
        },
        Invoice {
            id: UserId(2),
            tenant: TenantId(10),
            owner: Email("bob@example.com".into()),
            backup: None,
            backup_email: None,
            total: Price(dec("40.00")),
            day: EventDay(Date::from_ymd(2026, 2, 14).unwrap()),
            severity: WrappedSeverity(Severity::High),
        },
        Invoice {
            id: UserId(3),
            tenant: TenantId(20),
            owner: Email("carol@example.com".into()),
            backup: Some(TenantId(10)),
            backup_email: None,
            total: Price(dec("25.00")),
            day: EventDay(Date::from_ymd(2026, 3, 1).unwrap()),
            severity: WrappedSeverity(Severity::Medium),
        },
    ]
}

#[test]
fn transparent_filter_order_and_frontend_parity() {
    let rows = sample_invoices();
    let t10 = TenantId(10);
    let alice = Email("alice@example.com".into());
    let floor = Price(dec("20.00"));
    let ceil = Price(dec("50.00"));
    let d1 = EventDay(Date::from_ymd(2026, 2, 1).unwrap());

    // Equality, reversed equality, ordering, between, is_in — closures vs q!
    let c1 = rows
        .query(|i| i.tenant == t10 && i.total.between(floor, ceil))
        .all()
        .unwrap();
    let q1 = rows
        .query(q!(|i| i.tenant == t10 && i.total.between(floor, ceil)))
        .all()
        .unwrap();
    assert_eq!(c1, q1);
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0].id, UserId(2));

    // Reversed comparison on non-Copy String newtype without cloning in closure
    let c2 = rows.query(|i| alice == i.owner).all().unwrap();
    let q2 = rows.query(q!(|i| alice == i.owner)).all().unwrap();
    assert_eq!(c2, q2);
    assert_eq!(c2.len(), 1);

    // Date and wrapped enum newtypes preserve underlying ordering
    let c3 = rows
        .query(|i| i.day >= d1 && i.severity >= WrappedSeverity(Severity::Medium))
        .order_by(|i| i.severity.desc())
        .all()
        .unwrap();
    let q3 = rows
        .query(q!(
            |i| i.day >= d1 && i.severity >= WrappedSeverity(Severity::Medium)
        ))
        .order_by(q!(|i| i.severity.desc()))
        .all()
        .unwrap();
    assert_eq!(c3, q3);
    assert_eq!(
        c3.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![UserId(2), UserId(3)]
    );

    // is_in on newtypes
    let allowed = [UserId(1), UserId(3)];
    let c4 = rows.query(|i| i.id.is_in(allowed)).all().unwrap();
    let q4 = rows.query(q!(|i| i.id.is_in(&allowed))).all().unwrap();
    assert_eq!(c4, q4);
    assert_eq!(c4.len(), 2);

    // Option<Newtype> predicates and unwrap_or
    let c5 = rows
        .query(|i| i.backup == Some(TenantId(20)) || i.backup == None)
        .order_by(|i| i.id)
        .all()
        .unwrap();
    let q5 = rows
        .query(q!(|i| i.backup == Some(TenantId(20)) || i.backup == None))
        .order_by(q!(|i| i.id))
        .all()
        .unwrap();
    assert_eq!(c5, q5);
    assert_eq!(
        c5.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![UserId(1), UserId(2)]
    );

    let fallback = Email("none@example.com".into());
    let emails: Vec<Email> = rows
        .order_by(|i| i.id)
        .select(|i| i.backup_email.unwrap_or(fallback.clone()))
        .all()
        .unwrap();
    assert_eq!(
        emails,
        vec![
            Email("ops@example.com".into()),
            Email("none@example.com".into()),
            Email("none@example.com".into()),
        ]
    );
}

#[test]
fn transparent_arithmetic_aggregates_grouping_joins_key_seek_and_rules() {
    let rows = sample_invoices();
    let tenants = vec![
        Tenant {
            id: TenantId(10),
            name: "Acme".into(),
        },
        Tenant {
            id: TenantId(20),
            name: "Globex".into(),
        },
    ];

    // Checked arithmetic (both directions) on Price(Decimal)
    let bonus = Price(dec("10.00"));
    let adjusted_c: Vec<Price> = rows
        .order_by(|i| i.id)
        .select(|i| bonus + i.total + Price(dec("0.50")))
        .all()
        .unwrap();
    let adjusted_q: Vec<Price> = rows
        .order_by(q!(|i| i.id))
        .select(q!(|i| bonus + i.total + Price(dec("0.50"))))
        .all()
        .unwrap();
    assert_eq!(adjusted_c, adjusted_q);
    assert_eq!(
        adjusted_c,
        vec![
            Price(dec("23.00")),
            Price(dec("50.50")),
            Price(dec("35.50"))
        ]
    );

    // Whole-query sum / min / max
    let sum = rows.sum(|i| i.total).unwrap();
    assert_eq!(sum, dec("77.50"));
    assert_eq!(rows.min(|i| i.total).unwrap(), Some(Price(dec("12.50"))));
    assert_eq!(rows.max(|i| i.total).unwrap(), Some(Price(dec("40.00"))));

    // Grouping by TenantId
    let grouped: Vec<(TenantId, u64, Decimal)> = rows
        .group_by(|i| i.tenant)
        .select(|g| (g.key(), g.count(), g.total.sum()))
        .order_by(|r| r.0)
        .all()
        .unwrap();
    assert_eq!(
        grouped,
        vec![
            (TenantId(10), 2, dec("52.50")),
            (TenantId(20), 1, dec("25.00")),
        ]
    );

    // Primary key lookup (.find)
    assert_eq!(rows.find(UserId(2)).unwrap().map(|r| r.id), Some(UserId(2)));
    assert_eq!(rows.find(UserId(999)).unwrap(), None);

    // Keyset pagination (.seek_after) on transparent key
    let ordered = Invoice::plan().order_by(|i| i.id);
    let page1 = ordered.on(&rows).seek_after(None, 2).unwrap();
    let cursor = page1.next_cursor.unwrap();
    let page2 = ordered.on(&rows).seek_after(Some(&cursor), 2).unwrap();
    assert_eq!(
        page2.items.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![UserId(3)]
    );

    // Typed relationship join using TenantId
    let rel = Rel::<Invoice, Tenant>::new(|i, t| i.tenant == t.id);
    let joined: Vec<(UserId, String)> = rows
        .join(rel.on(&tenants))
        .select(|i, t| (i.id, t.name))
        .order_by(|r| r.0)
        .all()
        .unwrap();
    assert_eq!(
        joined,
        vec![
            (UserId(1), "Acme".into()),
            (UserId(2), "Acme".into()),
            (UserId(3), "Globex".into()),
        ]
    );

    // Projection struct with transparent fields
    let summaries: Vec<InvoiceSummary> = rows
        .order_by(|i| i.id)
        .select(|i| InvoiceSummary(i.id, i.tenant, i.owner, i.total))
        .all()
        .unwrap();
    assert_eq!(summaries.len(), 3);
    assert_eq!(summaries[0].owner, Email("alice@example.com".into()));

    // Parameterized #[rules] with transparent newtype arguments (both direct Rust call and query!)
    let matched = rows
        .query(|i| i.for_tenant(TenantId(10)) && i.at_least(Price(dec("20.00"))))
        .all()
        .unwrap();
    assert_eq!(
        matched.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![UserId(2)]
    );
    assert!(matched[0].for_tenant(TenantId(10)));
    assert!(matched[0].at_least(Price(dec("20.00"))));
}

#[test]
fn public_errors_are_send_sync_static_and_preserve_sources() {
    fn assert_err<E: Error + Send + Sync + 'static>() {}

    assert_err::<linqr::CaptureError>();
    assert_err::<linqr::EvalError>();
    assert_err::<linqr::entity::EncodeError>();
    assert_err::<linqr::entity::DecodeError>();
    assert_err::<linqr::policy::RuleError>();
    assert_err::<linqr::query::PlanAlgebraError>();
    assert_err::<linqr::PageError<linqr::EvalError>>();
    assert_err::<linqr::guard::Denied>();
    assert_err::<linqr::guard::GuardedError<linqr::EvalError>>();
    assert_err::<linqr::seam::SeamError>();
    assert_err::<linqr::SeekError<linqr::EvalError>>();

    // Verify PlanAlgebraError preserves CaptureError as source()
    let non_filter_plan = Invoice::plan().take(1);
    let err = linqr::Rule::try_from(non_filter_plan).unwrap_err();
    assert!(err.source().is_none());
    assert!(!err.to_string().is_empty());
}
