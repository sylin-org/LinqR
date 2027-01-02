//! Proves that derived boundary handles (`Scoped`, `Restricted`) over reusable
//! sources auto-borrow on `.` calls just like `Vec` and `Table`, never consume themselves, and
//! keep their mandatory row scopes sealed ahead of stage 0 across every terminal, cursor, join,
//! relationship filter, and `locally`.

use linqr::entity::ColumnDef;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::prelude::*;

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq)]
struct Invoice {
    id: u64,
    tenant_id: u64,
    amount: i64,
    divisor: i64,
    #[guard(class = "pii.note", veil = "redact")]
    note: String,
}

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Line {
    id: u64,
    tenant_id: u64,
    invoice_id: u64,
    qty: i64,
    divisor: i64,
}

struct AllowNotes(bool);

impl GuardContributor<AllowNotes> for AllowNotes {
    fn check_column(
        &self,
        col: &ColumnDef,
        _usage: ColumnUsage,
        ctx: &AllowNotes,
    ) -> AccessDecision {
        if col.note("guard", "class") == Some("pii.note") {
            return if ctx.0 {
                AccessDecision::Permit
            } else {
                AccessDecision::Deny("notes denied".into())
            };
        }
        AccessDecision::Abstain
    }
}

fn sample_invoices() -> Vec<Invoice> {
    vec![
        // Tenant 1: safe divisors
        Invoice {
            id: 1,
            tenant_id: 1,
            amount: 100,
            divisor: 2,
            note: "alpha".into(),
        },
        Invoice {
            id: 2,
            tenant_id: 1,
            amount: 250,
            divisor: 5,
            note: "beta".into(),
        },
        // Tenant 2: zero divisor — must NEVER be evaluated by tenant 1 queries!
        Invoice {
            id: 3,
            tenant_id: 2,
            amount: 999,
            divisor: 0,
            note: "poison".into(),
        },
    ]
}

fn sample_lines() -> Vec<Line> {
    vec![
        Line {
            id: 10,
            tenant_id: 1,
            invoice_id: 1,
            qty: 4,
            divisor: 2,
        },
        // Out-of-scope line matching invoice 2 with poison divisor == 0
        Line {
            id: 20,
            tenant_id: 2,
            invoice_id: 2,
            qty: 99,
            divisor: 0,
        },
    ]
}

#[test]
fn row_scopeted_and_guarded_handles_are_reusable_without_borrows_and_seal_scopes() {
    let invoices = sample_invoices();
    let lines = sample_lines();

    // 1. Reusable `Scoped` handle over `&Vec<Invoice>` — queried repeatedly without `(&tenant)`!
    let tenant_invoices = (&invoices).scoped(|i| i.tenant_id == 1);
    let tenant_lines = (&lines).scoped(|l| l.tenant_id == 1);

    // The alternative matches a row outside the grant. Neither binding can expose it.
    let either = Invoice::rule(|i| i.id == 2).or(|i| i.tenant_id == 2);
    assert_eq!(invoices.query(either.test()).count().unwrap(), 2);
    assert_eq!(
        tenant_invoices
            .query(either.test())
            .select(|i| i.id)
            .all()
            .unwrap(),
        [2]
    );
    assert_eq!(tenant_invoices.query(either.test()).count().unwrap(), 1);
    assert_eq!(
        tenant_invoices
            .query(|i| i.amount / i.divisor >= 50)
            .select(|i| i.id)
            .all()
            .unwrap(),
        vec![1, 2]
    );
    assert_eq!(tenant_invoices.sum(|i| i.amount).unwrap(), 350);

    // Narrowing `tenant_invoices.scoped(..)` does NOT consume `tenant_invoices`!
    let high_invoices = tenant_invoices.scoped(|i| i.amount >= 200);
    assert_eq!(high_invoices.count().unwrap(), 1);
    assert_eq!(tenant_invoices.count().unwrap(), 2);

    // Cursor streaming (`stream()`) does NOT consume `tenant_invoices`!
    let mut cursor = tenant_invoices.order_by(|i| i.id).stream();
    assert_eq!(cursor.next().unwrap().unwrap().id, 1);
    drop(cursor);
    assert_eq!(tenant_invoices.find(2).unwrap().unwrap().id, 2);

    // Joins and relationship filters reuse BOTH `tenant_invoices` and `tenant_lines` without `&`!
    let with_lines: Vec<u64> = tenant_invoices
        .with(
            tenant_lines
                .query(|l| 10 / l.divisor == 5)
                .on(|i, l| i.id == l.invoice_id),
        )
        .select(|i| i.id)
        .all()
        .unwrap();
    assert_eq!(with_lines, vec![1]);

    let without_lines: Vec<u64> = tenant_invoices
        .without(tenant_lines.on(|i, l| i.id == l.invoice_id))
        .select(|i| i.id)
        .all()
        .unwrap();
    assert_eq!(without_lines, vec![2]);

    let joined: Vec<(u64, i64)> = tenant_invoices
        .join(tenant_lines.on(|i, l| i.id == l.invoice_id))
        .query(|_i, l| 10 / l.divisor == 5)
        .select(|i, l| (i.id, l.qty))
        .all()
        .unwrap();
    assert_eq!(joined, vec![(1, 4)]);

    // `locally` on reusable `Scoped` handles also leaves both handles intact!
    let (local_invoices, local_lines) = locally((&tenant_invoices, &tenant_lines), 100);
    let seam_joined: Vec<(u64, i64)> = local_invoices
        .join(local_lines.on(|i, l| i.id == l.invoice_id))
        .query(|_i, l| 10 / l.divisor == 5)
        .select(|i, l| (i.id, l.qty))
        .all()
        .unwrap();
    assert_eq!(seam_joined, vec![(1, 4)]);
    assert_eq!(tenant_invoices.count().unwrap(), 2);

    // 2. Reusable `Restricted` handles under borrowed and owned grants.
    let guard = Guard::allow_unclassified().with(AllowNotes(false));
    let deny_ctx = AllowNotes(false);
    let allow_ctx = AllowNotes(true);

    let guarded = tenant_invoices.under(&guard.on(&deny_ctx));
    assert_eq!(guarded.count().unwrap(), 2);
    assert_eq!(
        guarded
            .query(|i| i.amount / i.divisor == 50)
            .select(|i| i.id)
            .all()
            .unwrap(),
        vec![1, 2]
    );
    assert!(guarded.select(|i| i.note).all().is_err());
    // Still alive after error and multiple runs!
    assert_eq!(guarded.sum(|i| i.amount).unwrap(), 350);

    let permit = Permit::new(
        Invoice::rule(|i| i.tenant_id == 1),
        Guard::allow_unclassified().with(AllowNotes(true)),
        allow_ctx,
    );
    let permitted = (&invoices).under(&permit);
    assert_eq!(permitted.count().unwrap(), 2);
    assert_eq!(
        permitted
            .order_by(|i| i.id)
            .select(|i| i.note)
            .all()
            .unwrap(),
        vec!["alpha".to_owned(), "beta".to_owned()]
    );
    // Narrowing `permitted` with another `Permit` leaves `permitted` reusable!
    let narrower = permitted.under(&Permit::from(Invoice::rule(|i| i.amount > 150)));
    assert_eq!(narrower.count().unwrap(), 1);
    assert_eq!(permitted.count().unwrap(), 2);

    // 3. One-shot `into_source().scoped(..)` still moves owned elements without cloning!
    let owned_out: Vec<Invoice> = invoices
        .into_source()
        .scoped(|i| i.tenant_id == 1)
        .query(|i| i.amount / i.divisor == 50)
        .all()
        .unwrap();
    assert_eq!(owned_out.len(), 2);
}
