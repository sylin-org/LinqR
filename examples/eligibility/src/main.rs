//! One rebate policy for intake, a live feed, and a PostgreSQL backfill.
mod comparison;

use linqr::policy::{Policy, PolicyExt};
use linqr::prelude::*;
use linqr_sqlx::{compile_postgres_where, push_postgres, PostgresStatement};
use linqr_stream::Feed;
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};
use std::sync::Mutex;

#[derive(Clone, Queryable)]
struct Invoice {
    id: i64,
    paid: bool,
    cents: i64,
    units: i64,
}

fn eligibility(minimum: i64) -> anyhow::Result<Policy<Invoice>> {
    Ok(Invoice::policy().must(
        "rebate",
        "A paid invoice must meet the minimum price per unit",
        |i| i.paid && i.units > 0 && i.cents / i.units >= minimum,
    )?)
}

// The caller owns the statement, batch selection, connection and transaction.
fn backfill(
    predicate: &PostgresStatement,
    batch: i64,
    explain: bool,
) -> QueryBuilder<'_, Postgres> {
    let mut query = QueryBuilder::new(if explain {
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) "
    } else {
        ""
    });
    query
        .push("SELECT id FROM pg_temp.invoices WHERE batch = ")
        .push_bind(batch)
        .push(" AND (");
    push_postgres(&mut query, predicate);
    query.push(") ORDER BY id");
    query
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let mut db = PgConnection::connect(&std::env::var("LINQR_TEST_POSTGRES_URI")?).await?;
    comparison::seed(&mut db).await?;
    let batch = 42;
    let mut tx = db.begin().await?;
    // Make an uncommitted correction visible to all three consumers.
    sqlx::query("UPDATE pg_temp.invoices SET paid = true WHERE batch = $1 AND id = 1")
        .bind(batch)
        .execute(&mut *tx)
        .await?;
    let invoices = comparison::read_batch(&mut tx, batch).await?;

    let mut sets = Vec::new();
    for minimum in [100, 150] {
        let policy = eligibility(minimum)?;
        let intake = policy.triage(&invoices)?;
        let eligible = policy.compliant_plan();
        let ids = eligible.clone().select(|i| i.id);
        let local: Vec<i64> = invoices.apply(&ids).all().run()?;
        let arrivals = Mutex::new(Vec::new());
        Feed::new(futures_util::stream::iter(invoices.iter().cloned()))
            .apply(&ids)
            .all()
            .monitor(Monitor::new().on_item(|id: &i64, _| arrivals.lock().unwrap().push(*id)))
            .await?;
        let arrivals = arrivals.into_inner().unwrap();

        let predicate = compile_postgres_where(&eligible)?;
        let historical = backfill(&predicate, batch, false)
            .build_query_scalar::<i64>()
            .fetch_all(&mut *tx)
            .await?;
        let expected = comparison::verify(&invoices, minimum, &intake);
        assert_eq!(local, expected);
        assert_eq!(arrivals, expected);
        assert_eq!(historical, expected);
        assert!(historical.contains(&1));
        println!(
            "Minimum {minimum} cents, {} eligible and {} rejected",
            expected.len(),
            intake.rejected.len()
        );
        comparison::measure(&mut tx, batch, minimum, &predicate, &expected).await?;
        sets.push(expected);
    }
    assert_ne!(sets[0], sets[1]);
    tx.rollback().await?;
    let paid: bool =
        sqlx::query_scalar("SELECT paid FROM pg_temp.invoices WHERE batch = $1 AND id = 1")
            .bind(batch)
            .fetch_one(&mut db)
            .await?;
    assert!(!paid);
    println!("Rollback verified");
    Ok(())
}
