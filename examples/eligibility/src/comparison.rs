//! Disposable test data, independent expectations and the SQL comparison.
//! This module is test instrumentation. Production only needs the policy and its consumers.
use super::{Invoice, backfill};
use linqr::policy::Triage;
use sqlx::PgConnection;
use std::time::{Duration, Instant};

pub async fn seed(db: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "CREATE TEMP TABLE invoices (
             batch bigint, id bigint, paid boolean, cents bigint, units bigint,
             PRIMARY KEY (batch, id)
         );
         INSERT INTO pg_temp.invoices
            SELECT b, i, i % 17 <> 1, 175 + i % 200, i % 5
            FROM generate_series(1, 200) b CROSS JOIN generate_series(1, 250) i;
         ANALYZE pg_temp.invoices;",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub async fn read_batch(db: &mut PgConnection, batch: i64) -> sqlx::Result<Vec<Invoice>> {
    let rows = sqlx::query_as::<_, (i64, bool, i64, i64)>(
        "SELECT id, paid, cents, units FROM pg_temp.invoices WHERE batch = $1 ORDER BY id",
    )
    .bind(batch)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, paid, cents, units)| Invoice {
            id,
            paid,
            cents,
            units,
        })
        .collect())
}

pub fn verify(rows: &[Invoice], minimum: i64, intake: &Triage<'_, Invoice>) -> Vec<i64> {
    let (mut accepted, mut rejected) = (Vec::new(), Vec::new());
    for row in rows {
        if row.paid && row.units > 0 && row.cents.checked_div(row.units).unwrap() >= minimum {
            accepted.push(row.id);
        } else {
            rejected.push(row.id);
        }
    }
    assert!(
        intake
            .accepted
            .iter()
            .map(|i| i.id)
            .eq(accepted.iter().copied())
    );
    assert!(intake.rejected.iter().map(|(_, i)| i.id).eq(rejected));
    assert_eq!(intake.violations.len(), intake.rejected.len());
    assert!(
        intake
            .violations
            .iter()
            .all(|v| v.code == "rebate" && v.error.is_none())
    );
    accepted
}

const HAND: &str = "SELECT id FROM pg_temp.invoices WHERE batch = $1 AND paid
    AND CASE WHEN units > 0 THEN cents / units >= $2 ELSE false END ORDER BY id";

pub async fn measure(
    db: &mut PgConnection,
    batch: i64,
    minimum: i64,
    rule: &linqr::Rule<Invoice>,
    expected: &[i64],
) -> anyhow::Result<()> {
    let plan = backfill(rule, batch, true)?
        .build_query_scalar::<String>()
        .fetch_all(&mut *db)
        .await?;
    println!("LinqR\n{}", plan.join("\n"));
    // Both parts are constants of this file.
    let explain = sqlx::AssertSqlSafe(format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {HAND}"));
    let manual = sqlx::query_scalar::<_, String>(explain)
        .bind(batch)
        .bind(minimum)
        .fetch_all(&mut *db)
        .await?;
    println!("Hand-written SQL\n{}", manual.join("\n"));
    let mut samples = [Vec::new(), Vec::new()];
    // Alternate which statement goes first. Discard five warm-up pairs.
    for pair in 0..105 {
        for index in [pair % 2, 1 - pair % 2] {
            let start = Instant::now();
            let ids = if index == 0 {
                backfill(rule, batch, false)?
                    .build_query_scalar::<i64>()
                    .fetch_all(&mut *db)
                    .await?
            } else {
                sqlx::query_scalar::<_, i64>(HAND)
                    .bind(batch)
                    .bind(minimum)
                    .fetch_all(&mut *db)
                    .await?
            };
            let elapsed = start.elapsed();
            assert_eq!(ids, expected);
            if pair >= 5 {
                samples[index].push(elapsed);
            }
        }
    }
    let [generated, manual] = samples.map(|mut times: Vec<Duration>| {
        times.sort_unstable();
        times[94]
    });
    println!(
        "One statement per backfill, 100 warm executions each, p95 LinqR {generated:?}, SQL {manual:?}"
    );
    Ok(())
}
