//! Proves that derived boundary handles (`Scoped`, `Permitted`, `Restricted`) over reusable
//! sources auto-borrow on `.` calls just like `Vec` and `Table`, never consume themselves, and
//! keep their mandatory row scopes sealed ahead of stage 0 across every terminal, cursor, join,
//! relationship filter, and `.seam()`.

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
    fn check_column(&self, col: &ColumnDef, _usage: ColumnUsage, ctx: &AllowNotes) -> AccessDecision {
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
fn scoped_permitted_and_guarded_handles_are_reusable_without_borrows_and_seal_scopes() {
    let invoices = sample_invoices();
    let lines = sample_lines();

    // 1. Reusable `Scoped` handle over `&Vec<Invoice>` — queried repeatedly without `(&tenant)`!
    let tenant_invoices = (&invoices).scoped(|i| i.tenant_id == 1);
    let tenant_lines = (&lines).scoped(|l| l.tenant_id == 1);

    // `.or(..)` cannot attach to the sealed scope directly (`InvalidComposition`), and
    // `.query(..).or(|_| true)` cannot widen past the sealed tenant scope!
    assert!(tenant_invoices.take(10).or(|_| true).count().run().is_err());
    assert_eq!(
        tenant_invoices
            .query(|i| i.id == 999)
            .or(|_| true)
            .count()
            .run()
            .unwrap(),
        2
    );
    assert_eq!(
        tenant_invoices
            .query(|i| i.amount / i.divisor >= 50)
            .select(|i| i.id)
            .all()
            .run()
            .unwrap(),
        vec![1, 2]
    );
    assert_eq!(tenant_invoices.sum(|i| i.amount).run().unwrap(), 350);

    // Narrowing `tenant_invoices.scoped(..)` does NOT consume `tenant_invoices`!
    let high_invoices = tenant_invoices.scoped(|i| i.amount >= 200);
    assert_eq!(high_invoices.count().run().unwrap(), 1);
    assert_eq!(tenant_invoices.count().run().unwrap(), 2);

    // Cursor streaming (`rows()`) does NOT consume `tenant_invoices`!
    let mut cursor = tenant_invoices.order_by(|i| i.id).rows();
    assert_eq!(cursor.next_sync().unwrap().unwrap().id, 1);
    drop(cursor);
    assert_eq!(tenant_invoices.find(2).run().unwrap().unwrap().id, 2);

    // Joins and relationship filters reuse BOTH `tenant_invoices` and `tenant_lines` without `&`!
    let with_lines: Vec<u64> = tenant_invoices
        .with(
            tenant_lines
                .query(|l| 10 / l.divisor == 5)
                .on(|i, l| i.id == l.invoice_id),
        )
        .select(|i| i.id)
        .all()
        .run()
        .unwrap();
    assert_eq!(with_lines, vec![1]);

    let without_lines: Vec<u64> = tenant_invoices
        .without(tenant_lines.on(|i, l| i.id == l.invoice_id))
        .select(|i| i.id)
        .all()
        .run()
        .unwrap();
    assert_eq!(without_lines, vec![2]);

    let joined: Vec<(u64, i64)> = tenant_invoices
        .inner_join(&tenant_lines, |i, l| i.id == l.invoice_id)
        .query(|_i, l| 10 / l.divisor == 5)
        .select(|i, l| (i.id, l.qty))
        .all()
        .run()
        .unwrap();
    assert_eq!(joined, vec![(1, 4)]);

    // `.seam()` on reusable `Scoped` handles also leaves both handles intact!
    let seam_joined: Vec<(u64, i64)> = tenant_invoices
        .seam()
        .inner_join(tenant_lines.seam(), |i, l| i.id == l.invoice_id)
        .query(|_i, l| 10 / l.divisor == 5)
        .select(|i, l| (i.id, l.qty))
        .all()
        .run()
        .unwrap();
    assert_eq!(seam_joined, vec![(1, 4)]);
    assert_eq!(tenant_invoices.count().run().unwrap(), 2);

    // 2. Reusable `Permitted` and `Restricted` (`guarded`) handles!
    let guard = Guard::allow_unclassified().with(AllowNotes(false));
    let deny_ctx = AllowNotes(false);
    let allow_ctx = AllowNotes(true);

    let guarded = tenant_invoices.guarded(&guard, &deny_ctx);
    assert_eq!(guarded.count().run().unwrap(), 2);
    assert_eq!(
        guarded
            .query(|i| i.amount / i.divisor == 50)
            .select(|i| i.id)
            .all()
            .run()
            .unwrap(),
        vec![1, 2]
    );
    assert!(guarded.select(|i| i.note.clone()).all().run().is_err());
    // Still alive after error and multiple runs!
    assert_eq!(guarded.sum(|i| i.amount).run().unwrap(), 350);

    let permit = Permit::new(
        Invoice::filter(|i| i.tenant_id == 1),
        Guard::allow_unclassified().with(AllowNotes(true)),
        allow_ctx,
    );
    let permitted = (&invoices).permit(&permit);
    assert_eq!(permitted.count().run().unwrap(), 2);
    assert_eq!(
        permitted
            .order_by(|i| i.id)
            .select(|i| i.note.clone())
            .all()
            .run()
            .unwrap(),
        vec!["alpha".to_owned(), "beta".to_owned()]
    );
    // Narrowing `permitted` with another `Permit` leaves `permitted` reusable!
    let narrower = permitted.permit(&Permit::from_filter(Invoice::filter(|i| i.amount > 150)));
    assert_eq!(narrower.count().run().unwrap(), 1);
    assert_eq!(permitted.count().run().unwrap(), 2);

    // 3. One-shot `into_source().scoped(..)` still moves owned elements without cloning!
    let owned_out: Vec<Invoice> = invoices
        .into_source()
        .scoped(|i| i.tenant_id == 1)
        .query(|i| i.amount / i.divisor == 50)
        .all()
        .run()
        .unwrap();
    assert_eq!(owned_out.len(), 2);
}
