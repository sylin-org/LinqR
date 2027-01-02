use linqr::policy::{Policy, rules};
use linqr::prelude::*;
use linqr_live::mongo as live;
use linqr_mongodb::{Mongo, MongoArtifact, to_document};
use linqr_sqlite::Sqlite;
use linqr_stream::Feed;
use mongodb::bson::Document;
use mongodb::error::{ErrorKind, WriteFailure};

#[rules]
#[derive(Clone, Debug, Queryable)]
struct Invoice {
    id: i64,
    tenant_id: i64,
    paid: bool,
    receipt_sent: bool,
    #[rule(label = "Amount charged")]
    amount_cents: i64,
}

#[rules]
impl Invoice {
    fn charge(&self) -> i64 {
        self.amount_cents
    }

    fn is_billable(&self, minimum: i64) -> bool {
        self.paid && self.charge() >= minimum
    }
}

const MINIMUM_CHARGE: i64 = 100;

fn invoices() -> Vec<Invoice> {
    [
        (1, 9, true, true, 150),
        (2, 7, false, true, 250),
        (3, 7, true, false, 200),
        (4, 7, true, false, 50),
    ]
    .into_iter()
    .map(
        |(id, tenant_id, paid, receipt_sent, amount_cents)| Invoice {
            id,
            tenant_id,
            paid,
            receipt_sent,
            amount_cents,
        },
    )
    .collect()
}

fn billing_policy() -> anyhow::Result<Policy<Invoice>> {
    Ok(Policy::<Invoice>::new()
        .must(
            "billable",
            "Invoice has been paid and meets the minimum charge",
            |invoice| invoice.is_billable(MINIMUM_CHARGE),
        )?
        .warn("receipt", "Send the customer a receipt", |invoice| {
            invoice.receipt_sent
        })?)
}

fn visible_to(tenant: i64) -> Rule<Invoice> {
    Invoice::rule(|invoice| invoice.tenant_id == tenant)
}

fn visibility_policy(visible: &Rule<Invoice>) -> anyhow::Result<Policy<Invoice>> {
    Ok(Policy::<Invoice>::new().must(
        "tenant",
        "Invoice belongs to the active tenant",
        visible.test(),
    )?)
}

#[tokio::test]
async fn rules_partition_vec_feed_and_sqlite_and_seal_the_scope() -> anyhow::Result<()> {
    let invoices = invoices();
    let policy = billing_policy()?;
    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_owned = sqlite_db.create_table::<Invoice>()?;
    sqlite_db.insert(&invoices)?;
    let sqlite = &sqlite_owned;

    let native = invoices
        .iter()
        .filter(|invoice| invoice.is_billable(MINIMUM_CHARGE));
    assert_eq!(native.map(Invoice::charge).sum::<i64>(), 350);
    let plain = Invoice::plan().query(|invoice| invoice.is_billable(MINIMUM_CHARGE));
    let explicit = Invoice::plan().query(q!(|invoice| invoice.is_billable(MINIMUM_CHARGE)));
    for filter in [&plain, &explicit] {
        assert_eq!(
            filter
                .on(&invoices)
                .aggregate(|group| (group.count(), (group.charge()).sum()))?,
            (2, 350)
        );
        assert_eq!(
            filter
                .on(sqlite)
                .aggregate(|group| (
                    group.count(),
                    group.value(q!(|invoice| invoice.charge())).sum()
                ))
                .await?,
            (2, 350)
        );
    }

    assert_eq!(policy.explain(&invoices[2])[0].code, "receipt");
    assert!(policy.validate(&invoices[2]).is_ok());
    let explanation = policy.explain(&invoices[3]);
    assert_eq!(
        explanation
            .iter()
            .map(|violation| violation.code.as_str())
            .collect::<Vec<_>>(),
        ["billable", "receipt"]
    );
    assert!(
        explanation[0]
            .clauses
            .iter()
            .any(|clause| clause.expression.contains("Amount charged"))
    );

    let triage = policy.triage(&invoices)?;
    let compliant = triage
        .accepted
        .iter()
        .map(|invoice| invoice.id)
        .collect::<Vec<_>>();
    let violating = triage
        .rejected
        .iter()
        .map(|(_, invoice)| invoice.id)
        .collect::<Vec<_>>();
    assert_eq!(compliant, [1, 3]);
    assert_eq!(violating, [2, 4]);

    // Multi-severity audits select both `Must` and `Warn` findings across Vec and SQLite.
    let vec_audited = invoices.audit(&policy)?;
    let sql_audited = sqlite.order_by(|i| i.id).audit(&policy).await?;
    let ids = |rows: &[(Invoice, Vec<linqr::policy::Violation>)]| {
        rows.iter().map(|(inv, _)| inv.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(&vec_audited), [2, 3, 4]);
    assert_eq!(ids(&sql_audited), [2, 3, 4]);
    assert_eq!(vec_audited[1].1.len(), 1);
    assert_eq!(vec_audited[1].1[0].code, "receipt");
    assert_eq!(
        vec_audited[1].1[0].severity,
        linqr::policy::RuleSeverity::Warn
    );
    assert_eq!(
        ids(&sqlite
            .order_by(|i| i.id)
            .audit(&policy.only(linqr::policy::RuleSeverity::Must))
            .await?),
        [2, 4]
    );
    assert_eq!(
        ids(&sqlite
            .order_by(|i| i.id)
            .audit(&policy.only(linqr::policy::RuleSeverity::Warn))
            .await?),
        [3, 4]
    );
    for (plan, expected) in [(policy.passing(), compliant), (policy.failing(), violating)] {
        let local: Vec<i64> = invoices
            .query(plan.test())
            .select(|invoice| invoice.id)
            .all()?;
        let database: Vec<i64> = sqlite
            .query(plan.test())
            .order_by(|invoice| invoice.id)
            .select(|invoice| invoice.id)
            .all()
            .await?;
        let mut streamed = Vec::new();
        let projection = plan.select(|invoice| invoice.id);
        let mut cursor = projection
            .on(Feed::new(futures_util::stream::iter(invoices.clone())))
            .stream();
        while let Some(id) = cursor.next().await? {
            streamed.push(id);
        }
        assert_eq!(local, expected);
        assert_eq!(database, expected);
        assert_eq!(streamed, expected);
    }

    // Reuse an advisory condition without promoting it to a requirement.
    // Widening a caller rule cannot admit invoice 1 across the tenant boundary.
    let receipt = policy.rule("receipt").unwrap();
    let reminder = policy.passing().except(receipt);
    let visibility = visible_to(7);
    let authorization = visibility_policy(&visibility)?;
    let scoped = sqlite.under(&visibility);
    let member = Permit::from(visibility.clone());
    let eligible = Permit::from(policy.passing());
    let permit = member.and(&eligible);
    let all = (reminder | receipt)
        .order_by(|i| i.id)
        .take(1)
        .select(|i| i.id)
        .all();
    let checked = all.under(&permit)?;
    assert_eq!(invoices.ask(&checked)?, [3]);
    assert_eq!(sqlite.ask(&checked).await?, [3]);
    assert_eq!(sqlite.under(&member).under(&eligible).ask(&all).await?, [3]);
    let audit = Invoice::plan().order_by(|i| i.id).take(1).audit(&policy);
    let checked = audit.under(&permit)?;
    let findings = sqlite.ask(&checked).await?;
    assert_eq!(ids(&findings), [3]);
    assert_eq!(findings[0].1[0].code, "receipt");
    let expected = invoices
        .iter()
        .filter(|invoice| authorization.validate(*invoice).is_ok())
        .map(|invoice| invoice.id)
        .collect::<Vec<_>>();
    let selected: Vec<i64> = (&scoped)
        .order_by(|invoice| invoice.id)
        .take(3)
        .select(|invoice| invoice.id)
        .all()
        .await?;
    assert_eq!(selected, expected);
    let allowed = Invoice {
        id: 5,
        ..invoices[2].clone()
    };
    let denied = Invoice {
        id: 6,
        ..invoices[0].clone()
    };
    sqlite_db.insert_one(authorization.validate(&allowed).expect("allowed invoice"))?;
    assert!(authorization.validate(&denied).is_err());
    let selected: Vec<i64> = (&scoped)
        .order_by(|invoice| invoice.id)
        .select(|invoice| invoice.id)
        .all()
        .await?;
    assert_eq!(selected, [2, 3, 4, 5]);
    Ok(())
}

#[tokio::test]
async fn live_mongo_matches_policy_audits_and_enforces_validator_and_scope() -> anyhow::Result<()> {
    let (Some(db), Some(uri)) = (live::database(), live::discover_uri()) else {
        return Ok(());
    };
    let invoices = invoices();
    let policy = billing_policy()?;
    let scratch = live::Scratch::seeded(db, &invoices)?;
    let mongo_db = Mongo::connect(&uri, db.name()).await?;
    let mongo_owned = mongo_db.collection_named::<Invoice>(scratch.0.name());
    let mongo = &mongo_owned;

    let plain = Invoice::plan().query(|invoice| invoice.is_billable(MINIMUM_CHARGE));
    let explicit = Invoice::plan().query(q!(|invoice| invoice.is_billable(MINIMUM_CHARGE)));
    for filter in [&plain, &explicit] {
        assert_eq!(
            filter
                .on(mongo)
                .aggregate(|group| (
                    group.count(),
                    group.value(q!(|invoice| invoice.charge())).sum()
                ))
                .await?,
            (2, 350)
        );
    }

    let triage = policy.triage(&invoices)?;
    let expected_compliant = triage
        .accepted
        .iter()
        .map(|invoice| invoice.id)
        .collect::<Vec<_>>();
    let expected_violating = triage
        .rejected
        .iter()
        .map(|(_, invoice)| invoice.id)
        .collect::<Vec<_>>();
    for (plan, expected) in [
        (policy.passing(), &expected_compliant),
        (policy.failing(), &expected_violating),
    ] {
        let selected: Vec<i64> = mongo
            .query(plan.test())
            .order_by(|invoice| invoice.id)
            .select(|invoice| invoice.id)
            .all()
            .await?;
        assert_eq!(&selected, expected);
    }

    // Unified `.audit(&policy).await` pushes down any-severity violations (`Must` + `Warn`),
    // while `policy.only(RuleSeverity::Must)` narrows to required failures:
    let mongo_audited = mongo.query(|_| true).audit(&policy).await?;
    let mut audited_ids: Vec<i64> = mongo_audited.iter().map(|(inv, _)| inv.id).collect();
    audited_ids.sort_unstable();
    assert_eq!(audited_ids, [2, 3, 4]);
    assert!(mongo_audited.iter().all(|(_, v)| !v.is_empty()));

    let mongo_must = mongo
        .query(|_| true)
        .audit(&policy.only(linqr::policy::RuleSeverity::Must))
        .await?;
    let mut must_ids: Vec<i64> = mongo_must.iter().map(|(inv, _)| inv.id).collect();
    must_ids.sort_unstable();
    assert_eq!(must_ids, expected_violating);

    let visibility = visible_to(7);
    let authorization = visibility_policy(&visibility)?;
    let scope = mongo.under(&visibility);
    let expected = invoices
        .iter()
        .filter(|invoice| authorization.validate(*invoice).is_ok())
        .map(|invoice| invoice.id)
        .collect::<Vec<_>>();
    let selected: Vec<i64> = (&scope)
        .order_by(|invoice| invoice.id)
        .take(3)
        .select(|invoice| invoice.id)
        .all()
        .await?;
    assert_eq!(selected, expected);

    let allowed = Invoice {
        id: 5,
        ..invoices[2].clone()
    };
    let denied = Invoice {
        id: 6,
        ..invoices[0].clone()
    };
    let validated = authorization.validate(&allowed).expect("allowed invoice");
    mongo_db
        .insert_ordered_named(scratch.0.name(), std::slice::from_ref(validated))
        .await?;
    assert!(authorization.validate(&denied).is_err());

    let selected: Vec<i64> = (&scope)
        .order_by(|invoice| invoice.id)
        .select(|invoice| invoice.id)
        .all()
        .await?;
    assert_eq!(selected, [2, 3, 4, 5]);

    let validator = MongoArtifact::validator(&policy.passing())?;
    let raw_db = mongo_db.database();
    let name = format!("{}_policy_validator", scratch.0.name());
    let collection = raw_db.collection::<Document>(&name);
    raw_db.create_collection(&name).validator(validator).await?;
    let checked = async {
        for invoice in &invoices {
            let insertion = collection.insert_one(to_document(invoice)?).await;
            match (insertion, expected_violating.contains(&invoice.id)) {
                (Ok(_), false) => {}
                (Err(error), true)
                    if matches!(
                        error.kind.as_ref(),
                        ErrorKind::Write(WriteFailure::WriteError(failure)) if failure.code == 121
                    ) => {}
                (result, rejected) => anyhow::bail!(
                    "validator result for {} was {result:?}, expected rejection {rejected}",
                    invoice.id
                ),
            }
        }
        let count = collection.count_documents(Document::new()).await?;
        anyhow::ensure!(
            count == expected_compliant.len() as u64,
            "validator accepted {count} invoices"
        );
        anyhow::Ok(())
    }
    .await;
    let dropped = collection.drop().await;
    checked?;
    dropped?;
    Ok(())
}
