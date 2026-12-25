//! The unified query surface:
//!
//!   1. One `.query` / `.order_by` / `.select` taking either an unadorned closure or `q!(..)`.
//!   2. `order_by` law: stable stream precedence, no `.then_by()`.
//!   3. Source-directed terminal answers.
//!   4. `#[derive(Queryable)]`: a second entity with no hand-written proxy, field table, or row mapping.

use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_sqlite::*;
use linqr_store::*;
use std::collections::HashMap;
use std::fmt::Debug;

fn three_oracles<T: Queryable + PartialEq + Debug>(data: &[T], plan: &Plan<T>) -> Vec<T> {
    let unfused = eval_unfused_rows(None, plan, data).unwrap();
    let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
    let fused = eval_fused_rows(&tpl, &params, data).unwrap();
    let art = SqliteCompiler::compile(&tpl).unwrap();
    let sqlite_db = Sqlite::in_memory().unwrap().blocking();
    let sqlite_table = sqlite_db.create_table::<T>().unwrap();
    sqlite_db.insert(data).unwrap();
    let sqlite = plan.on(&sqlite_table).all().unwrap();
    assert_eq!(unfused, fused, "unfused vs fused");
    assert_eq!(unfused, sqlite, "unfused vs SQLite: {}", art.sql);
    unfused
}

fn block_orderings<T: Queryable>(plan: &Plan<T>) -> Vec<usize> {
    let (tpl, _) = lower_to_physical(None, plan, Fetch::All).unwrap();
    tpl.blocks
        .iter()
        .map(|b| match &b.ordering {
            PhysicalOrdering::By(keys) => keys.len(),
            PhysicalOrdering::Unordered => 0,
        })
        .collect()
}

fn products() -> Vec<Product> {
    (1..=8u64)
        .map(|i| Product {
            id: i,
            tenant_id: 1,
            name: format!("Item-{i}"),
            category: if i % 2 == 0 {
                "Even".into()
            } else {
                "Odd".into()
            },
            available: i >= 3,
            featured: i % 3 == 0,
            adult_only: false,
            tier: Tier::ALL[(i % 3) as usize],
            price: (i as i64) * 100,
            discount: if i % 2 == 0 { Some(20) } else { None },
            tag: None,
        })
        .collect()
}

fn ids(rows: &[Product]) -> Vec<u64> {
    rows.iter().map(|p| p.id).collect()
}

#[test]
fn later_order_by_is_primary_and_earlier_one_breaks_ties() {
    let data = products();
    let plan = Product::plan().order_by(|p| p.id).order_by(|p| p.category);
    assert_eq!(
        ids(&three_oracles(&data, &plan)),
        vec![2, 4, 6, 8, 1, 3, 5, 7]
    );
    assert_eq!(
        block_orderings(&plan),
        vec![2],
        "one block, ORDER BY category, id"
    );

    let plan = Product::plan().order_by(|p| p.category).order_by(|p| p.id);
    assert_eq!(
        ids(&three_oracles(&data, &plan)),
        vec![1, 2, 3, 4, 5, 6, 7, 8]
    );
    assert_eq!(
        block_orderings(&plan),
        vec![1],
        "keys after the unique key are dropped"
    );

    let plan = Product::plan().order_by(|p| (p.category, (p.price, SortDir::Desc)));
    assert_eq!(
        ids(&three_oracles(&data, &plan)),
        vec![8, 6, 4, 2, 7, 5, 3, 1]
    );
}

#[test]
fn skip_zero_is_an_identity_between_sorts() {
    let data = products();
    let direct = Product::plan()
        .order_by(|p| (p.price, SortDir::Desc))
        .order_by(|p| p.category);
    let via_skip0 = Product::plan()
        .order_by(|p| (p.price, SortDir::Desc))
        .skip(0)
        .order_by(|p| p.category);
    let a = three_oracles(&data, &direct);
    let b = three_oracles(&data, &via_skip0);
    assert_eq!(a, b);
    assert_eq!(ids(&a), vec![8, 6, 4, 2, 7, 5, 3, 1]);
    assert_eq!(block_orderings(&direct), block_orderings(&via_skip0));
}

#[test]
fn ordering_crosses_a_window_barrier() {
    let data = products();
    let plan = Product::plan()
        .order_by(|p| (p.price, SortDir::Desc))
        .take(4)
        .order_by(|p| p.category);
    assert_eq!(ids(&three_oracles(&data, &plan)), vec![8, 6, 7, 5]);
    assert_eq!(block_orderings(&plan), vec![1, 2]);

    let plan_q = Product::plan()
        .order_by(q!(|p| (p.price, SortDir::Desc)))
        .take(4)
        .order_by(q!(|p| p.category));
    assert_eq!(ids(&three_oracles(&data, &plan_q)), vec![8, 6, 7, 5]);
}

#[test]
fn repeated_sort_keys_are_dropped() {
    let data = products();
    let plan = Product::plan()
        .order_by(|p| p.category)
        .order_by(|p| p.featured_key())
        .order_by(|p| p.category);
    assert_eq!(block_orderings(&plan), vec![2]);
    three_oracles(
        &data,
        &Product::plan()
            .order_by(|p| p.id)
            .order_by(|p| p.category)
            .order_by(|p| p.id),
    );
}

trait FeaturedKey {
    fn featured_key(&self) -> Val<i64>;
}
impl FeaturedKey for ProductProxy {
    fn featured_key(&self) -> Val<i64> {
        self.price
    }
}

#[tokio::test]
async fn both_frontends_in_every_position_without_annotations() -> anyhow::Result<()> {
    let data = products();
    let sqlite_db = Sqlite::in_memory()?;
    let db_owned = sqlite_db.create_table::<Product>()?;
    sqlite_db.insert(&data)?;
    let db = &db_owned;
    let min = 300i64;

    let a: Vec<Product> = db
        .query(|p| p.available && p.price >= min)
        .order_by(|p| p.id)
        .all()
        .await?;
    let b: Vec<Product> = db
        .query(q!(|p| !p.adult_only && p.price >= min))
        .order_by(q!(|p| p.id))
        .all()
        .await?;
    assert_eq!(ids(&a), vec![3, 4, 5, 6, 7, 8]);
    assert_eq!(ids(&b), vec![3, 4, 5, 6, 7, 8]);

    let mem: Vec<Product> = data
        .query(|p| p.available)
        .query(q!(|p| p.price >= min))
        .query(q!(|p| !p.featured || p.id == 1))
        .when(true, q!(|p| p.price < 800))
        .when_some(Some(2u64), |p, floor| p.id >= floor)
        .order_by(q!(|p| (p.category, (p.price, SortDir::Desc))))
        .collect::<Vec<_>>()?;
    let sql: Vec<Product> = db
        .query(|p| p.available)
        .query(q!(|p| p.price >= min))
        .query(q!(|p| !p.featured || p.id == 1))
        .when(true, q!(|p| p.price < 800))
        .when_some(Some(2u64), |p, floor| p.id >= floor)
        .order_by(q!(|p| (p.category, (p.price, SortDir::Desc))))
        .all()
        .await?;
    assert_eq!(mem, sql);
    assert_eq!(ids(&sql), vec![4, 7, 5]);

    let scoped = db.scoped(q!(|p| p.category == "Even"));
    let rows: Vec<Product> = (&scoped).order_by(|p| p.id).take(2).all().await?;
    assert_eq!(ids(&rows), vec![2, 4]);

    let cheap = q!(|p: &ProductProxy| p.price < 300);
    assert_eq!(db.query(cheap).count().await?, 2);
    assert_eq!(data.query(cheap).query(|p| p.available).count()?, 0);

    let mut seen = Vec::new();
    for p in data
        .query(q!(|p| p.featured))
        .order_by(|p| (p.id, SortDir::Desc))
        .all()?
    {
        seen.push(p.id);
    }
    assert_eq!(seen, vec![6, 3]);
    Ok(())
}

#[tokio::test]
async fn q_lowers_let_match_and_if_to_case_when() -> anyhow::Result<()> {
    let data = products();
    let sqlite_db = Sqlite::in_memory()?;
    let db_owned = sqlite_db.create_table::<Product>()?;
    sqlite_db.insert(&data)?;
    let db = &db_owned;

    let native: HashMap<u64, i64> = data
        .iter()
        .filter(|p| p.available)
        .map(|p| {
            let base = p.price - p.discount.unwrap_or(0);
            let final_price = match p.tier {
                Tier::Clearance => p.price / 2,
                Tier::Vip if p.featured => base - 50,
                _ => base,
            };
            (p.id, final_price)
        })
        .collect();

    let concolic: HashMap<_, _> = db
        .query(|p| p.available)
        .select(|p| {
            let base = p.price - p.discount.unwrap_or(0);
            let final_price = if p.tier == Tier::Clearance {
                p.price / 2
            } else if p.tier == Tier::Vip && p.featured {
                base - 50
            } else {
                base
            };
            (p.id, final_price)
        })
        .collect::<HashMap<_, _>>()
        .await?;

    let explicit: HashMap<_, _> = db
        .query(q!(|p| p.available))
        .select(q!(|p| {
            let base = p.price - p.discount.unwrap_or(0);
            let final_price = match p.tier {
                Tier::Clearance => p.price / 2,
                Tier::Vip if p.featured => base - 50,
                _ => base,
            };
            (p.id, final_price)
        }))
        .collect::<HashMap<_, _>>()
        .await?;

    let explicit_mem: HashMap<u64, i64> = data
        .query(q!(|p| p.available))
        .select(q!(|p| {
            let base = p.price - p.discount.unwrap_or(0);
            let final_price = match p.tier {
                Tier::Clearance => p.price / 2,
                Tier::Vip if p.featured => base - 50,
                _ => base,
            };
            (p.id, final_price)
        }))
        .collect::<HashMap<_, _>>()?;

    assert_eq!(concolic, native);
    assert_eq!(explicit, native);
    assert_eq!(explicit_mem, native);

    let cutoff = 500i64;
    let native: Vec<(u64, i64)> = data
        .iter()
        .map(|p| {
            (
                p.id,
                if p.price > cutoff {
                    p.price - 100
                } else if p.featured {
                    0
                } else {
                    p.price
                },
            )
        })
        .collect();
    let banded: Vec<(u64, i64)> = db
        .order_by(q!(|p| p.id))
        .select(q!(|p| (
            p.id,
            if p.price > cutoff {
                p.price - 100
            } else if p.featured {
                0
            } else {
                p.price
            }
        )))
        .all()
        .await?;
    assert_eq!(banded, native);

    let native: Vec<u64> = data
        .iter()
        .filter(|p| {
            if p.available {
                p.price > cutoff
            } else {
                p.id == 1
            }
        })
        .map(|p| p.id)
        .collect();
    let rows: Vec<Product> = db
        .query(q!(|p| if p.available {
            p.price > cutoff
        } else {
            p.id == 1
        }))
        .order_by(q!(|p| p.id))
        .all()
        .await?;
    assert_eq!(ids(&rows), native);
    Ok(())
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Open,
    Pending,
    Closed,
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum Priority {
    Low,
    High,
}

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    number: u64,
    title: String,
    status: Status,
    priority: Priority,
    escalated: bool,
    points: i64,
    assignee: Option<String>,
    due_in_days: Option<i64>,
}

fn tickets() -> Vec<Ticket> {
    let mk =
        |number, title: &str, status, priority, escalated, points, assignee: Option<&str>, due| {
            Ticket {
                number,
                title: title.into(),
                status,
                priority,
                escalated,
                points,
                assignee: assignee.map(Into::into),
                due_in_days: due,
            }
        };
    vec![
        mk(
            101,
            "Login loop",
            Status::Open,
            Priority::High,
            true,
            8,
            Some("ana"),
            Some(1),
        ),
        mk(
            102,
            "Typo on invoice",
            Status::Open,
            Priority::Low,
            false,
            1,
            None,
            None,
        ),
        mk(
            103,
            "Export times out",
            Status::Pending,
            Priority::High,
            false,
            5,
            Some("bo"),
            Some(3),
        ),
        mk(
            104,
            "Dark mode",
            Status::Closed,
            Priority::Low,
            false,
            3,
            Some("ana"),
            None,
        ),
        mk(
            105,
            "Data loss on sync",
            Status::Pending,
            Priority::High,
            true,
            13,
            None,
            Some(0),
        ),
        mk(
            106,
            "Login banner",
            Status::Closed,
            Priority::High,
            true,
            2,
            Some("cy"),
            Some(9),
        ),
        mk(
            107,
            "Slow search",
            Status::Open,
            Priority::Low,
            false,
            5,
            Some("bo"),
            Some(3),
        ),
    ]
}

fn numbers(rows: &[Ticket]) -> Vec<u64> {
    let mut v: Vec<u64> = rows.iter().map(|t| t.number).collect();
    v.sort();
    v
}

macro_rules! ticket_case {
    ($db:expr, $data:expr, |$t:ident| $body:expr) => {{
        let native: Vec<u64> = $data.iter().filter(|$t| $body).map(|x| x.number).collect();
        let mem_c: Vec<Ticket> = $data.query(|$t| $body).collect::<Vec<_>>()?;
        let mem_q: Vec<Ticket> = $data.query(q!(|$t| $body)).collect::<Vec<_>>()?;
        let sql_c: Vec<Ticket> = $db.query(|$t| $body).all().await?;
        let sql_q: Vec<Ticket> = $db.query(q!(|$t| $body)).all().await?;
        let what = stringify!($body);
        assert_eq!(numbers(&mem_c), native, "closure/memory: {what}");
        assert_eq!(numbers(&mem_q), native, "q!/memory: {what}");
        assert_eq!(numbers(&sql_c), native, "closure/sqlite: {what}");
        assert_eq!(numbers(&sql_q), native, "q!/sqlite: {what}");
        assert_eq!($data.query(|$t| $body).count()?, native.len());
        assert_eq!($db.query(q!(|$t| $body)).count().await?, native.len());
        assert_eq!($data.query(q!(|$t| $body)).exists()?, !native.is_empty());
        assert_eq!($db.query(|$t| $body).exists().await?, !native.is_empty());
        native
    }};
}

#[tokio::test]
async fn second_entity_through_both_frontends() -> anyhow::Result<()> {
    let data = tickets();
    let sqlite_db = Sqlite::in_memory()?;
    let db_owned = sqlite_db.create_table::<Ticket>()?;
    sqlite_db.insert(&data)?;
    let db = &db_owned;
    let (min, due) = (5i64, 3i64);

    ticket_case!(db, data, |t| t.escalated);
    ticket_case!(db, data, |t| t.escalated && t.points >= min);
    ticket_case!(db, data, |t| t.status == Status::Open
        || t.priority == Priority::High);
    ticket_case!(db, data, |t| t.status != Status::Closed && !t.escalated);
    ticket_case!(db, data, |t| (t.status == Status::Open
        || t.status == Status::Pending)
        && t.points < 6);
    ticket_case!(db, data, |t| t.due_in_days == Some(due)
        || t.assignee.is_none());
    ticket_case!(db, data, |t| t.due_in_days != Some(3)
        && t.title.starts_with("Login"));
    ticket_case!(db, data, |t| t.priority == Priority::Low
        && t.points - t.due_in_days.unwrap_or(0) > 0);
    let none = ticket_case!(db, data, |t| t.number == 999);
    assert!(none.is_empty());

    let by_points: Vec<Ticket> = db
        .order_by(|t| ((t.points, SortDir::Desc), t.number))
        .take(3)
        .all()
        .await?;
    assert_eq!(
        by_points.iter().map(|t| t.number).collect::<Vec<_>>(),
        vec![105, 101, 103]
    );

    let plan = Ticket::plan().order_by(q!(|t| (t.status, (t.points, SortDir::Desc), t.number)));
    let ordered = three_oracles(&data, &plan);
    assert_eq!(
        ordered.iter().map(|t| t.number).collect::<Vec<_>>(),
        vec![101, 107, 102, 105, 103, 104, 106]
    );
    let plan = Ticket::plan().order_by(|t| (t.status, (t.points, SortDir::Desc), t.number));
    assert_eq!(three_oracles(&data, &plan), ordered);

    let plan = Ticket::plan()
        .order_by(|t| (t.points, t.number))
        .skip(2)
        .take(4)
        .order_by(q!(|t| t.priority));
    let rows = three_oracles(&data, &plan);
    assert_eq!(
        rows.iter().map(|t| t.number).collect::<Vec<_>>(),
        vec![104, 107, 103, 101]
    );

    let pairs: Vec<(u64, i64)> = db
        .order_by(|t| t.number)
        .select(|t| (t.number, t.points))
        .take(2)
        .all()
        .await?;
    assert_eq!(pairs, vec![(101, 8), (102, 1)]);

    let native: HashMap<u64, i64> = data
        .iter()
        .map(|t| {
            let weight = match t.status {
                Status::Open | Status::Pending if t.escalated => t.points * 3,
                Status::Closed => 0,
                _ => t.points,
            };
            (
                t.number,
                if t.priority == Priority::High {
                    weight + 10
                } else {
                    weight
                },
            )
        })
        .collect();
    let via_q: HashMap<u64, i64> = db
        .select(q!(|t| {
            let weight = match t.status {
                Status::Open | Status::Pending if t.escalated => t.points * 3,
                Status::Closed => 0,
                _ => t.points,
            };
            (
                t.number,
                if t.priority == Priority::High {
                    weight + 10
                } else {
                    weight
                },
            )
        }))
        .collect::<HashMap<_, _>>()
        .await?;
    assert_eq!(via_q, native);

    let via_closure: HashMap<u64, i64> = db
        .select(|t| {
            let weight = if (t.status == Status::Open || t.status == Status::Pending) && t.escalated
            {
                t.points * 3
            } else if t.status == Status::Closed {
                t.points - t.points
            } else {
                t.points
            };
            (
                t.number,
                if t.priority == Priority::High {
                    weight + 10
                } else {
                    weight
                },
            )
        })
        .collect::<HashMap<_, _>>()
        .await?;
    assert_eq!(via_closure, native);

    let high = db.scoped(|t| t.priority == Priority::High);
    assert_eq!(
        (&high)
            .query(q!(|t| t.status != Status::Closed))
            .count()
            .await?,
        3
    );
    assert!(!(&high).query(|t| t.points > 100).exists().await?);
    Ok(())
}

#[test]
fn derive_emits_schema_and_field_metadata() {
    let schema = Ticket::schema();
    assert_eq!(schema.entity, "Ticket");
    assert_eq!(
        schema
            .columns
            .iter()
            .map(|c| c.path.join("."))
            .collect::<Vec<_>>(),
        vec![
            "number",
            "title",
            "status",
            "priority",
            "escalated",
            "points",
            "assignee",
            "due_in_days"
        ]
    );
    assert_eq!(schema.key, &[Ticket::F_NUMBER]);
    assert!(schema.columns[6].nullable && !schema.columns[0].nullable);
    assert_eq!(linqr_sqlite::table_name(Product::schema()), "products");
}
