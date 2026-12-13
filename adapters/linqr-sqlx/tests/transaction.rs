use linqr::prelude::*;
use linqr_rules::{Policy, RuleSeverity};
use linqr_sqlx::{
    compile_postgres, compile_postgres_where, compile_sqlite, compile_sqlite_where, push_postgres,
    push_postgres_with_tables, push_sqlite, SqlxRefusal,
};
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder, SqliteConnection};

#[derive(Queryable)]
struct Record {
    id: i64,
    tenant: i64,
    name: String,
    points: Option<i64>,
}

#[tokio::test]
async fn plans_and_policy_predicates_bind_inside_a_caller_transaction() -> anyhow::Result<()> {
    let mut connection = SqliteConnection::connect("sqlite::memory:").await?;
    sqlx::query(
        "CREATE TABLE records (id INTEGER PRIMARY KEY, tenant INTEGER, name TEXT COLLATE NOCASE, points INTEGER)",
    )
    .execute(&mut connection)
    .await?;
    let mut transaction = connection.begin().await?;
    let prefix = "O'Reilly%_? --";
    for (id, tenant, name, points) in [
        (1, 99, prefix, Some(0)),
        (2, 42, prefix, None),
        (3, 42, "O'REILLY%_? --", Some(20)),
        (4, 42, "O'Reilly%_? --later", Some(3)),
    ] {
        sqlx::query("INSERT INTO records VALUES (?, ?, ?, ?)")
            .bind(id)
            .bind(tenant)
            .bind(name)
            .bind(points)
            .execute(&mut *transaction)
            .await?;
    }

    let projection_cutoff = 1_i64;
    let plan = Record::plan()
        .query(|row| row.tenant == 42)
        .order_by(|row| row.id)
        .take(2)
        .query(|row| row.name.starts_with(prefix))
        .select(q!(|row| (row.id, if row.id > projection_cutoff { row.tenant } else { row.id })));
    let statement = compile_sqlite(&plan)?;
    assert_eq!(statement.binds().len(), 4);
    assert_eq!(statement.outputs().len(), 2);
    assert!(statement.sql().starts_with("SELECT _q1.id, CASE WHEN (_q1.id >= ?3)"));
    assert!(statement.sql().contains("LIMIT ?2"));
    let mut builder = QueryBuilder::new("");
    push_sqlite(&mut builder, &statement);
    assert!(!builder.sql().contains(prefix));
    let rows = builder
        .build_query_as::<(i64, i64)>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(rows, [(2, 42)]);

    let exact = Record::plan()
        .query(|row| row.name == prefix)
        .order_by(|row| row.id)
        .select(|row| row.id);
    let statement = compile_sqlite(&exact)?;
    let mut builder = QueryBuilder::new("");
    push_sqlite(&mut builder, &statement);
    let rows = builder
        .build_query_scalar::<i64>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(rows, [1, 2]);

    let policy = Policy::new().with_rule(
        "approved-points",
        RuleSeverity::Must,
        "A qualifying record has twenty points",
        Record::plan().query(|row| row.points == Some(20)),
    )?;
    let predicate = compile_sqlite_where(&policy.violating_plan())?;
    assert_eq!(predicate.binds().len(), 1);
    assert!(predicate.outputs().is_empty());
    let mut builder = QueryBuilder::new("SELECT id FROM records WHERE tenant = ");
    builder.push_bind(42).push(" AND (");
    push_sqlite(&mut builder, &predicate);
    builder.push(") ORDER BY id");
    let ids = builder
        .build_query_scalar::<i64>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(ids, [2, 4]);

    let membership = Record::plan().query(|row| row.points.is_in([None, Some(20)]));
    let predicate = compile_sqlite_where(&membership)?;
    assert_eq!(predicate.binds().len(), 1);
    let mut builder = QueryBuilder::new("SELECT id FROM records WHERE ");
    push_sqlite(&mut builder, &predicate);
    builder.push(" ORDER BY id");
    let ids = builder
        .build_query_scalar::<i64>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(ids, [2, 3]);

    transaction.rollback().await?;
    let remaining = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM records")
        .fetch_one(&mut connection)
        .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[tokio::test]
async fn postgres_native_values_bind_inside_a_caller_transaction() -> anyhow::Result<()> {
    let Some(uri) = linqr_sqlx::live::discover_uri() else {
        eprintln!("SKIPPED: no PostgreSQL server available for caller transaction");
        return Ok(());
    };
    #[derive(Queryable)]
    struct Delivery {
        id: Uuid,
        due: Date,
        delivered: Timestamp,
    }

    let mut connection = PgConnection::connect(&uri).await?;
    sqlx::query("CREATE TEMP TABLE caller_deliveries (id UUID, due DATE, delivered TIMESTAMPTZ)")
        .execute(&mut connection)
        .await?;
    let mut transaction = connection.begin().await?;
    sqlx::query(
        "INSERT INTO caller_deliveries VALUES ('80000000-0000-0000-0000-000000000001',
         DATE '2000-01-01', TIMESTAMPTZ '2000-01-01 00:00:00.123456+00')",
    )
    .execute(&mut *transaction)
    .await?;

    let id = Uuid::from_u128((1 << 127) | 1);
    let due = Date::from_ymd(2000, 1, 1).unwrap();
    let delivered = Timestamp::from_micros(due.start().micros() + 123_456);
    let filter =
        Delivery::plan().query(|row| row.id == id && row.due == due && row.delivered == delivered);
    let statement = compile_postgres(&filter.clone().select(|row| row.id))?;
    let mut builder = QueryBuilder::<Postgres>::new("SELECT id FROM (");
    push_postgres_with_tables(&mut builder, &statement, &["caller_deliveries".to_owned()]);
    builder.push(") AS selected WHERE id = ");
    builder.push_bind(sqlx::types::Uuid::from_u128(id.as_u128()));
    let selected = builder
        .build_query_scalar::<sqlx::types::Uuid>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(selected, [sqlx::types::Uuid::from_u128(id.as_u128())]);

    let fragment = compile_postgres_where(&filter)?;
    let mut builder =
        QueryBuilder::<Postgres>::new("SELECT pg_typeof(id)::text FROM caller_deliveries WHERE ");
    push_postgres(&mut builder, &fragment);
    assert_eq!(
        builder
            .build_query_scalar::<String>()
            .fetch_one(&mut *transaction)
            .await?,
        "uuid"
    );

    transaction.rollback().await?;
    let remaining = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM caller_deliveries")
        .fetch_one(&mut connection)
        .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[test]
fn postgres_refuses_out_of_range_temporal_binds_before_execution() {
    #[derive(Queryable)]
    struct Event {
        due: Date,
        created: Timestamp,
    }

    let invalid_day = Date::from_days(i32::MAX);
    let invalid_instant = Timestamp::from_micros(i64::MIN);
    let date = Event::plan().query(|event| event.due == invalid_day);
    let timestamp = Event::plan().query(|event| event.created.is_in([invalid_instant]));
    for (error, reason) in [
        (
            compile_postgres(&date).unwrap_err(),
            SqlxRefusal::PostgresDateRange,
        ),
        (
            compile_postgres_where(&timestamp).unwrap_err(),
            SqlxRefusal::PostgresTimestampRange,
        ),
    ] {
        assert!(matches!(error, linqr_storage::StorageError::Value(_)));
        assert_eq!(error.reason::<SqlxRefusal>(), Some(&reason));
    }
}

#[test]
fn headless_policy_predicates_refuse_unchecked_sqlite_arithmetic() {
    let plan = Record::plan().query(q!(|row| row.id + 1 > 0));
    assert!(matches!(
        compile_sqlite_where(&plan)
            .unwrap_err()
            .reason::<SqlxRefusal>(),
        Some(SqlxRefusal::CheckedSqlitePredicate),
    ));
}

#[test]
fn headless_sql_refuses_arithmetic_it_cannot_evaluate_exactly() {
    use linqr_conformance::fixture::LedgerLine;

    let decimal = LedgerLine::plan().select(q!(|l| l.unit_price / l.qty));
    for error in [compile_sqlite(&decimal).unwrap_err(), compile_postgres(&decimal).unwrap_err()] {
        assert!(matches!(
            error.reason::<SqlxRefusal>(),
            Some(SqlxRefusal::UncheckedDecimalArithmetic),
        ));
    }
    let integer = Record::plan().select(|r| r.id + 1);
    assert!(matches!(
        compile_sqlite(&integer).unwrap_err().reason::<SqlxRefusal>(),
        Some(SqlxRefusal::UncheckedIntegerArithmetic),
    ));
}

#[test]
fn postgres_chunks_render_dollar_binds_and_renumber_inside_caller_query_builder() -> anyhow::Result<()> {
    let prefix = "O'Reilly%_? $1 --";
    let offset = 500_i64;
    let plan = Record::plan()
        .query(|row| row.tenant == 42)
        .order_by(|row| row.id)
        .take(2)
        .query(|row| {
            row.name.starts_with(prefix)
                && row.name.len() >= 4
                && row.name.chars().count() >= 4
                && row.points == None
        })
        .select(q!(|row| (row.id, row.id + offset)));

    let statement = compile_postgres(&plan)?;
    assert_eq!(statement.binds().len(), 6);
    assert_eq!(statement.outputs().len(), 2);
    // Outer projection bind (`$6`) precedes inner subquery bind (`$1`) in SQL text:
    assert!(
        statement.sql().starts_with("SELECT _selected.id, (_selected.id + $6) FROM (SELECT "),
        "sql={}",
        statement.sql()
    );
    assert!(statement.sql().contains("STARTS_WITH(_q1.name, $5)"), "sql={}", statement.sql());
    assert!(statement.sql().contains("LIMIT $2"));
    assert!(statement.sql().contains("OCTET_LENGTH(_q1.name)"), "sql={}", statement.sql());
    assert!(statement.sql().contains("CHAR_LENGTH(_q1.name)"), "sql={}", statement.sql());
    assert!(statement.sql().contains("(_q1.points IS NULL)"), "sql={}", statement.sql());

    // Pushing into a caller-owned `QueryBuilder<Postgres>` renumbers every chunk in text order
    // without any SQL quote/placeholder re-lexing:
    let mut builder = QueryBuilder::<Postgres>::new("WITH filtered AS (");
    push_postgres(&mut builder, &statement);
    builder.push(") SELECT * FROM filtered WHERE id > ");
    builder.push_bind(0_i64);
    let built_sql = builder.sql();
    assert!(!built_sql.contains(prefix));
    assert!(
        built_sql.starts_with("WITH filtered AS (SELECT _selected.id, (_selected.id + $1) FROM (SELECT "),
        "built_sql={built_sql}"
    );
    assert!(built_sql.contains("LIMIT $3"), "built_sql={built_sql}");
    assert!(built_sql.ends_with("WHERE id > $7"), "built_sql={built_sql}");

    let opt_target: Option<i64> = Some(20);
    let null_safe_eq = compile_postgres_where(&Record::plan().query(q!(|row| row.points == opt_target)))?;
    assert!(null_safe_eq.sql().contains("IS NOT DISTINCT FROM $1"), "sql={}", null_safe_eq.sql());

    // PostgreSQL `BIGINT` arithmetic is natively checked on the server, so `compile_postgres_where`
    // accepts arithmetic policy predicates and membership `jsonb_array_elements`:
    let pg_arith_where = compile_postgres_where(&Record::plan().query(q!(|row| row.id + 1 > 0)))?;
    assert!(pg_arith_where.sql().contains("((id + $1) > $2)"), "sql={}", pg_arith_where.sql());

    let pg_in_where =
        compile_postgres_where(&Record::plan().query(|row| row.points.is_in([None, Some(20)])))?;
    assert!(
        pg_in_where.sql().contains("jsonb_array_elements($1::jsonb)"),
        "sql={}",
        pg_in_where.sql()
    );
    let mut where_builder =
        QueryBuilder::<Postgres>::new("SELECT id FROM records WHERE tenant = ");
    where_builder.push_bind(42_i64).push(" AND (");
    push_postgres(&mut where_builder, &pg_in_where);
    where_builder.push(")");
    // Nullable `InSet` references slot 0 twice, so `QueryBuilder<Postgres>` assigns `$2` and `$3`:
    assert!(
        where_builder.sql().contains("jsonb_array_elements($2::jsonb)")
            && where_builder.sql().contains("jsonb_array_elements($3::jsonb)"),
        "where_sql={}",
        where_builder.sql()
    );

    // Server-side `GROUP BY ... HAVING` emission for both headless SQLite and PostgreSQL:
    let grouped = Record::plan()
        .query(|r| r.tenant == 42)
        .group_by(|r| r.name)
        .select(|g| (g.key, g.count(), g.min(|r| r.points), g.max(|r| r.points), g.avg(|r| r.points)))
        .query(|r| r.1 >= 2)
        .order_by(|r| r.0);
    // An unmanaged connection lacks the wide integer mean used by managed SQLite.
    assert!(compile_sqlite(&grouped).is_err());
    let keys = Record::plan().group_by(|r| r.name).select(|g| (g.key, g.count()));
    let sqlite_grouped = compile_sqlite(&keys)?;
    assert!(sqlite_grouped.sql().contains("GROUP BY _q0.name COLLATE BINARY"), "sql={}", sqlite_grouped.sql());

    let pg_grouped = compile_postgres(&grouped)?;
    assert!(pg_grouped.sql().contains("GROUP BY (_q0.name COLLATE \"C\")"), "sql={}", pg_grouped.sql());
    assert!(pg_grouped.sql().contains("SUM(CAST(_q0.points AS NUMERIC))::double precision"), "sql={}", pg_grouped.sql());
    Ok(())
}

#[test]
fn headless_sqlite_requires_an_exact_float_set_decoder() {
    #[derive(Queryable)]
    struct Sample { value: f64 }
    let plan = Sample::plan().query(|s| s.value.is_in([1e-250]));
    for error in [compile_sqlite(&plan).unwrap_err(), compile_sqlite_where(&plan).unwrap_err()] {
        assert_eq!(error.reason::<SqlxRefusal>(), Some(&SqlxRefusal::FloatMembership));
    }
    assert!(compile_postgres(&plan).is_ok());
}

#[tokio::test]
async fn sqlite_decimal_predicates_bind_the_ordered_blob_in_an_existing_table() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Bill { amount: Decimal }

    let mut db = SqliteConnection::connect("sqlite::memory:").await?;
    sqlx::query("CREATE TABLE bills (amount BLOB NOT NULL CHECK (typeof(amount) = 'blob' AND length(amount) = 24))")
        .execute(&mut db).await?;
    for n in ["-100", "2", "10.50", "100"] {
        sqlx::query("INSERT INTO bills VALUES (?)")
            .bind(n.parse::<Decimal>()?.to_ordered_bytes().to_vec())
            .execute(&mut db).await?;
    }
    let amount: Decimal = "10.5".parse()?;
    for (query, expected) in [
        (Bill::filter(|b| b.amount == amount), 1_i64),
        (Bill::filter(|b| b.amount < amount), 2),
    ] {
        let predicate = compile_sqlite_where(&query)?;
        let mut sql = QueryBuilder::new("SELECT COUNT(*) FROM bills WHERE ");
        push_sqlite(&mut sql, &predicate);
        assert_eq!(sql.build_query_scalar::<i64>().fetch_one(&mut db).await?, expected);
    }
    Ok(())
}
