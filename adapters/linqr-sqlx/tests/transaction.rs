use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_sqlx::{
    Postgres, PushFilter, SqlxRefusal, SqlxSqlite, StorageError, compile_postgres, compile_sqlite,
    postgres_cache_stats, push_postgres, push_postgres_with_tables, push_sqlite,
    sqlite_cache_stats,
};
use sqlx::{Connection, PgConnection, QueryBuilder, SqliteConnection};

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
        .select(q!(|row| (
            row.id,
            if row.id > projection_cutoff {
                row.tenant
            } else {
                row.id
            }
        )));
    let statement = compile_sqlite(&plan)?;
    assert_eq!(statement.binds().len(), 4);
    assert_eq!(statement.outputs().len(), 2);
    assert!(
        statement
            .sql()
            .starts_with("SELECT _q1.\"id\", CASE WHEN (_q1.\"id\" >= ?3)")
    );
    assert!(statement.sql().contains("LIMIT ?2"));
    let mut builder = QueryBuilder::new("");
    push_sqlite(&mut builder, &statement);
    assert!(!builder.sql().as_str().contains(prefix));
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

    let policy = Policy::<Record>::new().must(
        "approved-points",
        "A qualifying record has twenty points",
        |row| row.points == Some(20),
    )?;
    let mut builder = QueryBuilder::new("SELECT id FROM records WHERE tenant = ");
    builder.push_bind(42).push(" AND (");
    builder
        .push_filter(&policy.failing())?
        .push(") ORDER BY id");
    let ids = builder
        .build_query_scalar::<i64>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(ids, [2, 4]);

    let membership = Record::rule(|row| row.points.is_in([None, Some(20)]));
    let mut builder = QueryBuilder::new("SELECT id FROM records WHERE ");
    builder.push_filter(&membership)?;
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
    assert!(sqlite_cache_stats().misses > 0);
    Ok(())
}

#[tokio::test]
async fn postgres_native_values_bind_inside_a_caller_transaction() -> anyhow::Result<()> {
    let Some(uri) = linqr_live::postgres::discover_uri() else {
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
    let delivered = Timestamp::from_micros(due.start().unwrap().micros() + 123_456);
    let filter = Delivery::rule(|row| row.id == id && row.due == due && row.delivered == delivered);
    let statement = compile_postgres(&filter.select(|row| row.id))?;
    let mut builder = QueryBuilder::<sqlx::Postgres>::new("SELECT id FROM (");
    push_postgres_with_tables(&mut builder, &statement, &["caller_deliveries".to_owned()]).unwrap();
    builder.push(") AS selected WHERE id = ");
    builder.push_bind(sqlx::types::Uuid::from_u128(id.as_u128()));
    let selected = builder
        .build_query_scalar::<sqlx::types::Uuid>()
        .fetch_all(&mut *transaction)
        .await?;
    assert_eq!(selected, [sqlx::types::Uuid::from_u128(id.as_u128())]);

    let mut builder = QueryBuilder::<sqlx::Postgres>::new(
        "SELECT pg_typeof(id)::text FROM caller_deliveries WHERE ",
    );
    builder.push_filter(&filter)?;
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
    assert!(postgres_cache_stats().misses > 0);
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
    let timestamp = Event::rule(|event| event.created.is_in([invalid_instant]));
    for (error, reason) in [
        (
            compile_postgres(&date).unwrap_err(),
            SqlxRefusal::PostgresDateRange,
        ),
        (
            QueryBuilder::<sqlx::Postgres>::new("")
                .push_filter(&timestamp)
                .err()
                .unwrap(),
            SqlxRefusal::PostgresTimestampRange,
        ),
    ] {
        assert!(matches!(error, StorageError::Value(_)));
        assert_eq!(error.reason::<SqlxRefusal>(), Some(&reason));
    }
}

#[test]
fn headless_policy_predicates_refuse_unchecked_sqlite_arithmetic() {
    let plan = Record::rule(q!(|row| row.id + 1 > 0));
    let mut builder = QueryBuilder::<sqlx::Sqlite>::new("WHERE owner = ");
    builder.push_bind(42).push(" AND ");
    let err = builder.push_filter(&plan).err().unwrap();
    assert_eq!(
        err.reason::<SqlxRefusal>(),
        Some(&SqlxRefusal::UncheckedIntegerArithmetic)
    );
    assert_eq!(builder.sql().as_str(), "WHERE owner = ? AND ");
}

#[test]
fn headless_sql_refuses_arithmetic_it_cannot_evaluate_exactly() {
    use linqr_conformance::fixture::LedgerLine;

    let decimal = LedgerLine::plan().select(q!(|l| l.unit_price / l.qty));
    for error in [
        compile_sqlite(&decimal).unwrap_err(),
        compile_postgres(&decimal).unwrap_err(),
    ] {
        assert!(matches!(
            error.reason::<SqlxRefusal>(),
            Some(SqlxRefusal::UncheckedDecimalArithmetic),
        ));
    }
    let integer = Record::plan().select(|r| r.id + 1);
    assert!(matches!(
        compile_sqlite(&integer)
            .unwrap_err()
            .reason::<SqlxRefusal>(),
        Some(SqlxRefusal::UncheckedIntegerArithmetic),
    ));
}

#[test]
fn postgres_chunks_render_dollar_binds_and_renumber_inside_caller_query_builder()
-> anyhow::Result<()> {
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
        statement
            .sql()
            .starts_with("SELECT _selected.\"id\", (_selected.\"id\" + $6) FROM (SELECT "),
        "sql={}",
        statement.sql()
    );
    assert!(
        statement.sql().contains("STARTS_WITH(_q1.\"name\", $5)"),
        "sql={}",
        statement.sql()
    );
    assert!(statement.sql().contains("LIMIT $2"));
    assert!(
        statement.sql().contains("OCTET_LENGTH(_q1.\"name\")"),
        "sql={}",
        statement.sql()
    );
    assert!(
        statement.sql().contains("CHAR_LENGTH(_q1.\"name\")"),
        "sql={}",
        statement.sql()
    );
    assert!(
        statement.sql().contains("(_q1.\"points\" IS NULL)"),
        "sql={}",
        statement.sql()
    );

    // Pushing into a caller-owned `QueryBuilder<Postgres>` renumbers every chunk in text order
    // without any SQL quote/placeholder re-lexing:
    let mut builder = QueryBuilder::<sqlx::Postgres>::new("WITH filtered AS (");
    push_postgres(&mut builder, &statement);
    builder.push(") SELECT * FROM filtered WHERE id > ");
    builder.push_bind(0_i64);
    let built_sql = builder.sql();
    let built_sql = built_sql.as_str();
    assert!(!built_sql.contains(prefix));
    assert!(
        built_sql.starts_with(
            "WITH filtered AS (SELECT _selected.\"id\", (_selected.\"id\" + $1) FROM (SELECT "
        ),
        "built_sql={built_sql}"
    );
    assert!(built_sql.contains("LIMIT $3"), "built_sql={built_sql}");
    assert!(
        built_sql.ends_with("WHERE id > $7"),
        "built_sql={built_sql}"
    );

    let opt_target: Option<i64> = Some(20);
    let mut predicate = QueryBuilder::<sqlx::Postgres>::new("");
    predicate.push_filter(&Record::rule(q!(|row| row.points == opt_target)))?;
    assert!(predicate.sql().as_str().contains("IS NOT DISTINCT FROM $1"));

    // PostgreSQL checks BIGINT arithmetic on the server.
    let mut arithmetic = QueryBuilder::<sqlx::Postgres>::new("");
    arithmetic.push_filter(&Record::rule(q!(|row| row.id + 1 > 0)))?;
    assert!(arithmetic.sql().as_str().contains(r#"(("id" + $1) > $2)"#));

    let membership = Record::rule(|row| row.points.is_in([None, Some(20)]));
    let mut where_builder =
        QueryBuilder::<sqlx::Postgres>::new("SELECT id FROM records WHERE tenant = ");
    where_builder.push_bind(42_i64).push(" AND (");
    where_builder.push_filter(&membership)?;
    where_builder.push(")");
    // Nullable `InSet` references slot 0 twice, so `QueryBuilder<Postgres>` assigns `$2` and `$3`:
    let where_sql = where_builder.sql();
    let where_sql = where_sql.as_str();
    assert!(
        where_sql.contains("jsonb_array_elements($2::jsonb)")
            && where_sql.contains("jsonb_array_elements($3::jsonb)"),
        "where_sql={where_sql}"
    );

    // Server-side `GROUP BY ... HAVING` emission for both headless SQLite and PostgreSQL:
    let grouped = Record::plan()
        .query(|r| r.tenant == 42)
        .group_by(|r| r.name)
        .select(|g| {
            (
                g.key(),
                g.count(),
                g.points.min(),
                g.points.max(),
                g.points.avg(),
            )
        })
        .query(|r| r.1 >= 2)
        .order_by(|r| r.0);
    // An unmanaged connection lacks the wide integer mean used by managed SQLite.
    assert!(compile_sqlite(&grouped).is_err());
    let keys = Record::plan()
        .group_by(|r| r.name)
        .select(|g| (g.key(), g.count()));
    let sqlite_grouped = compile_sqlite(&keys)?;
    assert!(
        sqlite_grouped
            .sql()
            .contains("GROUP BY _q0.\"name\" COLLATE BINARY"),
        "sql={}",
        sqlite_grouped.sql()
    );

    let pg_grouped = compile_postgres(&grouped)?;
    assert!(
        pg_grouped
            .sql()
            .contains("GROUP BY (_q0.\"name\" COLLATE \"C\")"),
        "sql={}",
        pg_grouped.sql()
    );
    assert!(
        pg_grouped
            .sql()
            .contains("SUM(CAST(_q0.\"points\" AS NUMERIC))::double precision"),
        "sql={}",
        pg_grouped.sql()
    );
    Ok(())
}

#[test]
fn headless_sqlite_requires_an_exact_float_set_decoder() {
    #[derive(Queryable)]
    struct Sample {
        value: f64,
    }
    let plan = Sample::rule(|s| s.value.is_in([1e-250]));
    for error in [
        compile_sqlite(&plan).unwrap_err(),
        QueryBuilder::<sqlx::Sqlite>::new("")
            .push_filter(&plan)
            .err()
            .unwrap(),
    ] {
        assert_eq!(
            error.reason::<SqlxRefusal>(),
            Some(&SqlxRefusal::FloatMembership)
        );
    }
    assert!(compile_postgres(&plan).is_ok());
}

#[tokio::test]
async fn sqlite_decimal_predicates_bind_the_ordered_blob_in_an_existing_table() -> anyhow::Result<()>
{
    #[derive(Queryable)]
    struct Bill {
        amount: Decimal,
    }

    let mut db = SqliteConnection::connect("sqlite::memory:").await?;
    sqlx::query("CREATE TABLE bills (amount BLOB NOT NULL CHECK (typeof(amount) = 'blob' AND length(amount) = 24))")
        .execute(&mut db).await?;
    for n in ["-100", "2", "10.50", "100"] {
        sqlx::query("INSERT INTO bills VALUES (?)")
            .bind(n.parse::<Decimal>()?.to_ordered_bytes().to_vec())
            .execute(&mut db)
            .await?;
    }
    let amount: Decimal = "10.5".parse()?;
    for (query, expected) in [
        (Bill::rule(|b| b.amount == amount), 1_i64),
        (Bill::rule(|b| b.amount < amount), 2),
    ] {
        let mut sql = QueryBuilder::new("SELECT COUNT(*) FROM bills WHERE ");
        sql.push_filter(&query)?;
        assert_eq!(
            sql.build_query_scalar::<i64>().fetch_one(&mut db).await?,
            expected
        );
    }
    Ok(())
}

struct DenySecret;
impl GuardContributor<bool> for DenySecret {
    fn check_column(
        &self,
        column: &ColumnDef,
        _usage: ColumnUsage,
        allow_secret: &bool,
    ) -> AccessDecision {
        if column.note("guard", "class") == Some("pii.secret") && !*allow_secret {
            AccessDecision::Deny("secret denied".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

#[tokio::test]
async fn sqlx_sqlite_pool_and_tx_participate_in_uncommitted_transactions() -> anyhow::Result<()> {
    #[guard]
    #[derive(Queryable, Debug, PartialEq)]
    struct TxOrder {
        id: i64,
        tenant: i64,
        customer: String,
        #[guard(class = "pii.secret", veil = "zero")]
        secret: String,
    }

    #[derive(Queryable, Debug, PartialEq)]
    struct TxLine {
        id: i64,
        order_id: i64,
        sku: String,
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::query(
        "CREATE TABLE tx_orders (id INTEGER PRIMARY KEY, tenant INTEGER NOT NULL, customer TEXT NOT NULL, secret TEXT NOT NULL)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "CREATE TABLE tx_lines (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, sku TEXT NOT NULL)",
    )
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO tx_orders VALUES (1, 10, 'Committed', 's1')")
        .execute(&pool)
        .await?;

    assert_eq!(SqlxSqlite::pool(&pool).table::<TxOrder>().count().await?, 1);

    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO tx_orders VALUES (2, 10, 'Uncommitted A', 's2'), (3, 99, 'Other Tenant', 's3')")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO tx_lines VALUES (101, 1, 'GPU'), (102, 2, 'NIC')")
        .execute(&mut *tx)
        .await?;

    {
        let db = SqlxSqlite::tx(&mut tx);
        let orders = db.table::<TxOrder>();
        let lines = db.table::<TxLine>();
        let scoped = (&orders).scoped(|o| o.tenant == 10);

        let ids = (&scoped).order_by(|o| o.id).select(|o| o.id).all().await?;
        assert_eq!(ids, vec![1, 2]);
        assert!((&scoped).exists().await?);
        assert_eq!(
            (&scoped)
                .order_by(|o| o.id)
                .select(|o| o.id)
                .explain()
                .await?
                .engine,
            "SQLite (sqlx)"
        );

        let joined: Vec<(i64, String)> = (&scoped)
            .join(lines.on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.id, l.sku))
            .order_by(|r| r.0)
            .all()
            .await?;
        assert_eq!(joined, vec![(1, "GPU".into()), (2, "NIC".into())]);

        let left_joined: Vec<(i64, Option<String>)> = (&scoped)
            .left_join(
                (&lines)
                    .query(|l| l.sku == "GPU")
                    .on(|o, l| o.id == l.order_id),
            )
            .select(|o, l| (o.id, l.sku))
            .order_by(|r| r.0)
            .all()
            .await?;
        assert_eq!(left_joined, vec![(1, Some("GPU".into())), (2, None)]);

        let has_gpu = (&scoped)
            .with(
                (&lines)
                    .query(|l| l.sku == "NIC")
                    .on(|o, l| o.id == l.order_id),
            )
            .select(|o| o.id)
            .all()
            .await?;
        assert_eq!(has_gpu, vec![2]);

        let guard = Guard::allow_unclassified().with(DenySecret);
        let permit = Permit::new(TxOrder::rule(|o| o.tenant == 10), guard, false);
        assert!(matches!(
            orders.under(&permit).all().await,
            Err(GuardedError::Denied(_))
        ));
        let permitted = orders
            .under(&permit)
            .order_by(|o| o.id)
            .select(|o| o.customer)
            .all()
            .await?;
        assert_eq!(permitted, vec!["Committed", "Uncommitted A"]);

        let mut pages = (&scoped)
            .order_by(|o| o.id)
            .select(|o| o.id)
            .with_total()
            .pages(1)?;
        assert_eq!(pages.next().await?.unwrap(), vec![1]);
        assert_eq!(pages.total(), Some(2));
        assert_eq!(pages.next().await?.unwrap(), vec![2]);
        assert_eq!(pages.next().await?, None);

        let seek1 = (&scoped)
            .order_by(|o| o.id)
            .select(|o| o.id)
            .seek_after(None, 1)
            .await?;
        assert_eq!(seek1.items, vec![1]);
        assert!(seek1.has_more);
        let seek2 = (&scoped)
            .order_by(|o| o.id)
            .select(|o| o.id)
            .seek_after(seek1.next_cursor.as_ref(), 1)
            .await?;
        assert_eq!(seek2.items, vec![2]);
        assert!(!seek2.has_more);

        // Headless SQLite still refuses unchecked i64 arithmetic inside a transaction.
        let unchecked = orders.select(|o| o.id + 1).all().await;
        assert!(matches!(
            unchecked.unwrap_err().reason::<SqlxRefusal>(),
            Some(SqlxRefusal::UncheckedIntegerArithmetic)
        ));
    }

    tx.rollback().await?;
    assert_eq!(SqlxSqlite::pool(&pool).table::<TxOrder>().count().await?, 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn postgres_tx_participates_in_uncommitted_transactions() -> anyhow::Result<()> {
    let Some(uri) = linqr_live::postgres::discover_uri() else {
        eprintln!("SKIPPED: no PostgreSQL server available for Postgres::tx test");
        return Ok(());
    };

    #[guard]
    #[derive(Queryable, Debug, PartialEq)]
    struct TxPgOrder {
        id: i64,
        tenant: i64,
        customer: String,
        #[guard(class = "pii.secret", veil = "zero")]
        secret: String,
    }

    #[derive(Queryable, Debug, PartialEq)]
    struct TxPgLine {
        id: i64,
        order_id: i64,
        amount: i64,
    }

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&uri)
        .await?;
    sqlx::query(
        "CREATE TEMP TABLE tx_pg_orders (id BIGINT PRIMARY KEY, tenant BIGINT NOT NULL, customer TEXT COLLATE \"C\" NOT NULL, secret TEXT COLLATE \"C\" NOT NULL)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "CREATE TEMP TABLE tx_pg_lines (id BIGINT PRIMARY KEY, order_id BIGINT NOT NULL, amount BIGINT NOT NULL)",
    )
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO tx_pg_orders VALUES (1, 10, 'Committed', 's1')")
        .execute(&pool)
        .await?;

    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO tx_pg_orders VALUES (2, 10, 'Draft', 's2'), (3, 99, 'Other', 's3')")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO tx_pg_lines VALUES (101, 1, 25), (102, 2, 75)")
        .execute(&mut *tx)
        .await?;

    {
        let db = Postgres::tx(&mut tx);
        let orders = db.table::<TxPgOrder>();
        let lines = db.table::<TxPgLine>();
        let scoped = (&orders).scoped(|o| o.tenant == 10);

        let ids = (&scoped).order_by(|o| o.id).select(|o| o.id).all().await?;
        assert_eq!(ids, vec![1, 2]);
        assert!((&scoped).exists().await?);
        assert_eq!(
            (&scoped)
                .order_by(|o| o.id)
                .select(|o| o.id)
                .explain()
                .await?
                .engine,
            "PostgreSQL"
        );

        let total_amount = (&scoped)
            .join(lines.on(|o, l| o.id == l.order_id))
            .sum(|_, l| l.amount)
            .await?;
        assert_eq!(total_amount, 100);

        let left_rows: Vec<(i64, Option<i64>)> = (&scoped)
            .left_join(
                (&lines)
                    .query(|l| l.amount > 50)
                    .on(|o, l| o.id == l.order_id),
            )
            .select(|o, l| (o.id, l.amount))
            .order_by(|r| r.0)
            .all()
            .await?;
        assert_eq!(left_rows, vec![(1, None), (2, Some(75))]);

        let with_lines = (&scoped)
            .with(lines.on(|o, l| o.id == l.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .all()
            .await?;
        assert_eq!(with_lines, vec![1, 2]);

        let guard = Guard::allow_unclassified().with(DenySecret);
        let permit = Permit::new(TxPgOrder::rule(|o| o.tenant == 10), guard, false);
        assert!(matches!(
            orders.under(&permit).all().await,
            Err(GuardedError::Denied(_))
        ));
        let permitted = orders
            .under(&permit)
            .order_by(|o| o.id)
            .select(|o| o.customer)
            .all()
            .await?;
        assert_eq!(permitted, vec!["Committed", "Draft"]);

        let seen = std::sync::Mutex::new(Vec::new());
        let start_total = std::sync::Mutex::new(None);
        let mon = Monitor::new()
            .on_start(|facts| *start_total.lock().unwrap() = facts.output_total)
            .on_item(|id: &i64, _| seen.lock().unwrap().push(*id));
        let mut pages = (&scoped)
            .order_by(|o| o.id)
            .select(|o| o.id)
            .observe(mon)
            .with_total()
            .pages(1)?;
        assert_eq!(pages.next().await?.unwrap(), vec![1]);
        assert_eq!(*start_total.lock().unwrap(), Some(2));
        assert_eq!(pages.total(), Some(2));
        assert_eq!(pages.next().await?.unwrap(), vec![2]);
        assert_eq!(pages.next().await?, None);
        assert_eq!(*seen.lock().unwrap(), vec![1, 2]);

        let seek1 = (&scoped)
            .order_by(|o| o.id)
            .select(|o| o.id)
            .seek_after(None, 1)
            .await?;
        assert_eq!(seek1.items, vec![1]);
        assert!(seek1.has_more);
        let seek2 = (&scoped)
            .order_by(|o| o.id)
            .select(|o| o.id)
            .seek_after(seek1.next_cursor.as_ref(), 1)
            .await?;
        assert_eq!(seek2.items, vec![2]);
        assert!(!seek2.has_more);
    }

    tx.rollback().await?;
    assert_eq!(Postgres::pool(&pool).table::<TxPgOrder>().count().await?, 1);
    Ok(())
}

#[derive(Queryable)]
struct Stock {
    index: i64,
    name: String,
    stock: u64,
    reserved: u64,
    price: f64,
    quantity: f64,
}

#[test]
fn every_headless_entry_point_requires_checked_operators_and_unicode_case() {
    for plan in [
        Stock::rule(|s| s.stock - s.reserved < 5),
        Stock::rule(|s| s.price / s.quantity > 0.0),
        Stock::rule(|s| s.name.to_lowercase() == "é"),
        Stock::rule(|s| s.name.to_uppercase() == "É"),
        Stock::rule(|s| s.name.ieq("é")),
        Stock::rule(|s| s.name.icontains("é")),
    ] {
        assert!(compile_sqlite(&plan).unwrap_err().is_refusal());
        assert!(
            QueryBuilder::<sqlx::Sqlite>::new("")
                .push_filter(&plan)
                .err()
                .unwrap()
                .is_refusal()
        );
        assert!(
            linqr_sqlite::compile_sqlite(&plan)
                .err()
                .unwrap()
                .is_refusal()
        );
        assert!(
            linqr_sqlite::SqliteStatement::predicate(&plan)
                .err()
                .unwrap()
                .is_refusal()
        );
    }
}

#[tokio::test]
async fn keyword_identifiers_and_complete_relation_bindings() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let writer = linqr_sqlite::Sqlite::open(file.path())?;
    let table = writer.create_table_named::<Stock>("values")?;
    writer.insert_named(
        "values",
        &[Stock {
            index: 7,
            name: "É".into(),
            stock: 1,
            reserved: 2,
            price: 1.,
            quantity: 0.,
        }],
    )?;
    let plan = Stock::rule(|s| s.index == 7).select(|s| s.index);
    assert_eq!(plan.on(&table).all().await?, [7]);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(file.path()))
        .await?;
    let reader = SqlxSqlite::pool(&pool).table_named::<Stock>("values");
    assert_eq!(plan.on(&reader).all().await?, [7]);
    let mut builder = QueryBuilder::new("prefix");
    let stmt = compile_postgres(&plan)?;
    assert!(push_postgres_with_tables(&mut builder, &stmt, &[]).is_err());
    assert_eq!(builder.sql(), "prefix");
    let mut builder = QueryBuilder::new("prefix");
    let stmt = compile_sqlite(&plan)?;
    assert!(linqr_sqlx::push_sqlite_with_tables(&mut builder, &stmt, &[]).is_err());
    assert_eq!(builder.sql(), "prefix");
    pool.close().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_postgres_evaluation_error_ends_the_callers_transaction_unless_a_savepoint_holds_it()
-> anyhow::Result<()> {
    let Some(uri) = linqr_live::postgres::discover_uri() else {
        eprintln!("SKIPPED: no PostgreSQL server available for the evaluation error test");
        return Ok(());
    };

    #[derive(Queryable)]
    struct TxPgStep {
        id: i64,
        n: i64,
    }
    let overflows = TxPgStep::plan().order_by(|s| s.id).select(|s| s.n + 1);

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&uri)
        .await?;
    sqlx::query("CREATE TEMP TABLE tx_pg_steps (id BIGINT PRIMARY KEY, n BIGINT NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO tx_pg_steps VALUES (1, 9223372036854775807)")
        .execute(&pool)
        .await?;

    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO tx_pg_steps VALUES (2, 5)")
        .execute(&mut *tx)
        .await?;

    // The caller's savepoint takes the failure. The transaction and its insert continue.
    let mut savepoint = tx.begin().await?;
    assert!(matches!(
        overflows
            .on(&Postgres::tx(&mut savepoint).table::<TxPgStep>())
            .all()
            .await,
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    savepoint.rollback().await?;
    assert_eq!(Postgres::tx(&mut tx).table::<TxPgStep>().count().await?, 2);

    // Without one, PostgreSQL refuses every later statement until the caller rolls back.
    assert!(matches!(
        overflows
            .on(&Postgres::tx(&mut tx).table::<TxPgStep>())
            .all()
            .await,
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    assert!(
        Postgres::tx(&mut tx)
            .table::<TxPgStep>()
            .count()
            .await
            .is_err()
    );
    let refused = sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap_err();
    assert_eq!(
        refused
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("25P02")
    );
    tx.rollback().await?;
    assert_eq!(Postgres::pool(&pool).table::<TxPgStep>().count().await?, 1);
    Ok(())
}

#[tokio::test]
async fn sqlx_sqlite_refuses_lossy_i64_in_f64_column_and_classifies_covering_index()
-> anyhow::Result<()> {
    #[derive(Queryable, Debug, PartialEq)]
    struct Metric {
        id: i64,
        val: f64,
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::query("CREATE TABLE metrics (id INTEGER PRIMARY KEY, val NUMERIC NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("CREATE INDEX idx_metrics_val ON metrics (val)")
        .execute(&pool)
        .await?;
    // 2^53 is exact in f64; 2^53 + 1 would silently round if coerced via sqlite3_column_double.
    sqlx::query(
        "INSERT INTO metrics (id, val) VALUES (1, 9007199254740992), (2, 9007199254740993)",
    )
    .execute(&pool)
    .await?;

    let db = SqlxSqlite::pool(&pool);
    let metrics = db.table::<Metric>();

    let exact: Vec<f64> = metrics.query(|m| m.id == 1).select(|m| m.val).all().await?;
    assert_eq!(exact, vec![9_007_199_254_740_992.0]);

    let lossy = metrics.query(|m| m.id == 2).select(|m| m.val).all().await;
    assert!(
        matches!(lossy, Err(StorageError::Engine(_))),
        "expected refusal for 2^53 + 1 in f64 column, got {lossy:?}"
    );

    let explained = metrics
        .order_by(|m| m.val)
        .select(|m| m.val)
        .explain()
        .await?;
    assert!(
        explained
            .steps
            .iter()
            .any(|step| step.operation.contains("INDEX")
                && step.kind == linqr_store::StepKind::Index),
        "expected covering index scan to classify as StepKind::Index, got {:?}",
        explained.steps
    );
    Ok(())
}

#[tokio::test]
async fn cloned_sqlx_pools_share_database_identity_and_distinct_pools_suggest_local_join()
-> anyhow::Result<()> {
    #[derive(Queryable, Debug, PartialEq)]
    struct LeftRow {
        id: i64,
        right_id: i64,
    }
    #[derive(Queryable, Debug, PartialEq)]
    struct RightRow {
        id: i64,
        label: String,
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::query("CREATE TABLE left_rows (id INTEGER PRIMARY KEY, right_id INTEGER NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("CREATE TABLE right_rows (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO left_rows VALUES (1, 10)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO right_rows VALUES (10, 'ok')")
        .execute(&pool)
        .await?;

    // Two distinct Db wrappers over cloned handles of the SAME pool can join natively.
    let db_a = SqlxSqlite::from_pool(pool.clone());
    let db_b = SqlxSqlite::from_pool(pool.clone());
    let joined: Vec<(i64, String)> = db_a
        .table::<LeftRow>()
        .join((&db_b.table::<RightRow>()).on(|l, r| l.right_id == r.id))
        .select(|l, r| (l.id, r.label))
        .all()
        .await?;
    assert_eq!(joined, vec![(1, "ok".into())]);

    // Separate pool instances are refused with the `locally` hint.
    let other_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    let db_other = SqlxSqlite::from_pool(other_pool);
    let err = db_a
        .table::<LeftRow>()
        .join((&db_other.table::<RightRow>()).on(|l, r| l.right_id == r.id))
        .select(|l, r| (l.id, r.label))
        .all()
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("use locally((left, right), max_rows) to execute across database boundaries"),
        "expected locally hint in error, got: {err}"
    );
    Ok(())
}

#[tokio::test]
async fn explain_redacts_mandatory_scope_and_storage_names() -> anyhow::Result<()> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::query(
        "CREATE TABLE private_records (id INTEGER, tenant INTEGER, name TEXT, points INTEGER)",
    )
    .execute(&pool)
    .await?;
    sqlx::query("CREATE INDEX private_access ON private_records (tenant)")
        .execute(&pool)
        .await?;
    let db = SqlxSqlite::pool(&pool);
    let table = db.table_named::<Record>("private_records");
    let scoped = table.under(&Record::rule(|r| r.tenant == 741926));
    let plan = scoped.select(|r| r.id).explain().await?;
    assert!(!plan.steps.is_empty());
    for step in &plan.steps {
        for secret in ["private_records", "tenant", "private_access", "741926"] {
            assert!(!step.operation.contains(secret), "{step:?}");
        }
    }
    Ok(())
}
