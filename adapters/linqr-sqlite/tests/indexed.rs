//! Run with cargo test -p linqr-sqlite --test indexed -- --nocapture
use linqr::prelude::*;
use linqr_sqlite::compile_sqlite;
use rusqlite::{Connection, StatementStatus as Status, params_from_iter};

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
    title: String,
}

#[test]
fn ranked_search_uses_composite_and_partial_keys() -> anyhow::Result<()> {
    let plan = Ticket::plan()
        .query(|t| t.open && t.points >= 8)
        .order_by(|t| (t.points.desc(), t.id))
        .take(20);
    let generated = compile_sqlite(&plan)?;
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE tickets(id INTEGER PRIMARY KEY, open INTEGER NOT NULL CHECK(open IN (0,1)),
            points INTEGER NOT NULL, title TEXT NOT NULL);
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<99999)
         INSERT INTO tickets SELECT i,i%50=0,i*17%997,'item' FROM n;",
    )?;
    println!("SQLite {}  {}", rusqlite::version(), generated.sql());
    for (key, predicate) in [
        ("(open, points DESC, id)", "open=1"),
        ("(points DESC,id) WHERE open", "open"),
        ("(points DESC,id) WHERE open=1", "open=1"),
    ] {
        db.execute_batch(&format!(
            "DROP INDEX IF EXISTS ranking; CREATE INDEX ranking ON tickets{key}; ANALYZE;"
        ))?;
        let manual = format!(
            "SELECT id,open,points,title FROM tickets WHERE {predicate} AND points>=?1 ORDER BY points DESC,id LIMIT ?2"
        );
        let mut sets = Vec::new();
        for (label, sql) in [("LinqR", generated.sql()), ("manual", &manual)] {
            let mut stmt = db.prepare(sql)?;
            let mut result = Vec::new();
            {
                let mut rows = if label == "LinqR" {
                    stmt.query(params_from_iter(generated.values()))?
                } else {
                    stmt.query([8_i64, 20])?
                };
                while let Some(row) = rows.next()? {
                    result.push((
                        row.get::<_, i64>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ));
                }
            }
            assert_eq!(result.len(), 20);
            sets.push(result);
            let steps = stmt.get_status(Status::VmStep);
            let sorts = stmt.get_status(Status::Sort);
            let scans = stmt.get_status(Status::FullscanStep);
            println!("{key} {label}  {steps} VM steps, {sorts} sorts, {scans} full scan steps");
            assert_eq!((sorts, scans), (0, 0));
            assert!(steps < 1000, "unexpected work for an indexed top 20");
        }
        assert_eq!(sets[0], sets[1]);
    }
    Ok(())
}
