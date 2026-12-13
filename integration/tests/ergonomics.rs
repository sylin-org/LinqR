//! Ergonomics: container destination inference, explicit `.count()` / `.exists()`, `std` string
//! fidelity (`len` vs `chars().count()`), and interop with native Rust (`for`, `match`, `tokio::spawn`).

use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_sqlite::Sqlite;
use linqr_store::StorageError;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Serialize)]
struct ApiEnvelope<T> {
    data: T,
}

fn seed_products() -> Vec<Product> {
    vec![
        Product {
            id: 1,
            tenant_id: 42,
            name: "Café".into(), // UTF-8: 5 bytes ('C','a','f',0xC3,0xA9), 4 chars
            category: "Drink".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Standard,
            price: 500,
            discount: None,
            tag: None,
        },
        Product {
            id: 2,
            tenant_id: 42,
            name: "🦀".into(), // UTF-8: 4 bytes, 1 Unicode scalar value
            category: "Mascot".into(),
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Vip,
            price: 900,
            discount: Some(50),
            tag: Some("RUST".into()),
        },
        Product {
            id: 3,
            tenant_id: 42,
            name: "ASCII".into(), // UTF-8: 5 bytes, 5 chars
            category: "Text".into(),
            available: false,
            featured: false,
            adult_only: false,
            tier: Tier::Clearance,
            price: 100,
            discount: Some(10),
            tag: None,
        },
    ]
}

#[tokio::test]
async fn std_string_len_vs_chars_count_fidelity_across_memory_and_sqlite() -> anyhow::Result<()> {
    let catalog = seed_products();
    let sqlite = Sqlite::in_memory()?;
    let db_owned = sqlite.create_table::<Product>()?;
    sqlite.insert(&catalog)?;
    let db = &db_owned;

    assert_eq!("Café".len(), 5);
    assert_eq!("Café".chars().count(), 4);
    assert_eq!("🦀".len(), 4);
    assert_eq!("🦀".chars().count(), 1);

    // 1. `.len()` counts UTF-8 bytes ("Café" == 5, "ASCII" == 5; "🦀" == 4):
    let mem_5_bytes: Vec<Product> = catalog
        .query(|p| p.name.len() == 5usize)
        .order_by(|p| p.id)
        .collect::<Vec<_>>()
        .run()?;
    let sql_5_bytes: Vec<Product> = db
        .query(|p| p.name.len() == 5usize)
        .order_by(|p| p.id)
        .all()
        .await?;
    assert_eq!(mem_5_bytes, sql_5_bytes);
    assert_eq!(
        sql_5_bytes.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![1, 3]
    );

    // 2. `.chars().count()` counts Unicode scalar values ("Café" == 4, "🦀" == 1):
    let mem_4_chars: Vec<Product> = catalog
        .query(|p| p.name.chars().count() == 4usize)
        .collect::<Vec<_>>()
        .run()?;
    let sql_4_chars: Vec<Product> = db
        .query(|p| p.name.chars().count() == 4usize)
        .all()
        .await?;
    assert_eq!(mem_4_chars, sql_4_chars);
    assert_eq!(sql_4_chars.len(), 1);
    assert_eq!(sql_4_chars[0].name, "Café");

    let sql_1_char: Option<Product> = db
        .query(|p| p.name.chars().count() == 1usize)
        .one()
        .await?;
    assert_eq!(sql_1_char.unwrap().name, "🦀");

    Ok(())
}

#[tokio::test]
async fn destination_inference_into_iterator_and_tokio_spawn_send() -> anyhow::Result<()> {
    let catalog = seed_products();
    let sqlite = Sqlite::in_memory()?;
    let db_owned = sqlite.create_table::<Product>()?;
    sqlite.insert(&catalog)?;
    let db = &db_owned;

    // 1. Direct `for` loop on an in-memory slice:
    let mut visited_ids = Vec::new();
    for item in catalog
        .query(|p| p.available)
        .order_by(|p| (p.price, SortDir::Desc))
        .all()
        .run()?
    {
        visited_ids.push(item.id);
    }
    assert_eq!(visited_ids, vec![2, 1]);

    // 2. Async materialization and sync `.run()` on the same API:
    let count = db.query(|p| p.available).count().await?;
    let exists = db.query(|p| p.tier == Tier::Vip).exists().await?;
    if db.query(|p| p.price > 10_000).exists().await? {
        panic!("no product is that expensive");
    }
    assert_eq!(catalog.query(|p| p.available).count().run()?, 2);
    assert!(catalog.query(|p| p.tier == Tier::Vip).exists().run()?);
    let first: Option<Product> = db.query(|p| p.available).order_by(|p| p.price).one().await?;
    assert_eq!(count, 2);
    assert!(exists);
    assert_eq!(first.unwrap().id, 1);

    // Native Rust `match` inside `.select()` -> SQLite `CASE WHEN` -> `HashMap<_, _>`.
    let repriced: HashMap<_, _> = db
        .query(|p| p.available)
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
    assert_eq!(repriced[&1], 500);
    assert_eq!(repriced[&2], 800);

    // 3. Generic consumer (`serde_json::to_string`) via `.all()`:
    let json = serde_json::to_string(&ApiEnvelope {
        data: db
            .query(|p| p.id == 2)
            .select(|p| (p.id, p.price))
            .all()
            .await?,
    })?;
    assert_eq!(json, r#"{"data":[[2,900]]}"#);

    // 4. Multi-threaded `tokio::spawn` proves `Exec`'s `IntoFuture` is `Send + 'static`:
    let db_clone = db_owned.clone();
    let spawned = tokio::spawn(async move {
        let rows: Vec<Product> = (&db_clone)
            .query(|p| p.available && p.price >= 400)
            .order_by(|p| p.id)
            .all()
            .await?;
        Ok::<Vec<u64>, StorageError>(rows.into_iter().map(|p| p.id).collect())
    })
    .await??;
    assert_eq!(spawned, vec![1, 2]);

    Ok(())
}
