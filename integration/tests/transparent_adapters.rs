//! Cross-adapter verification for `#[linqr(transparent)]` domain newtypes and
//! `linqr-store` error hygiene (`Send + Sync + 'static`).

use linqr::Decimal;
use linqr::guard::Permit;
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_parquet::Parquet;
use linqr_redb::Redb;
use linqr_sqlite::Sqlite;
use linqr_wire::{Questions, WireLimits, WireQuery, WireResponse};
use serde_json::json;
use std::error::Error;

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct TenantId(pub u64);

#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct Email(pub String);

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
pub struct Price(pub Decimal);

#[derive(Queryable, Clone, Debug, PartialEq)]
pub struct LedgerItem {
    #[linqr(key)]
    pub id: u64,
    pub tenant: TenantId,
    pub contact: Email,
    pub alt_tenant: Option<TenantId>,
    pub amount: Price,
}

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn seed_items() -> Vec<LedgerItem> {
    vec![
        LedgerItem {
            id: 1,
            tenant: TenantId(100),
            contact: Email("a@corp.test".into()),
            alt_tenant: Some(TenantId(200)),
            amount: Price(dec("15.25")),
        },
        LedgerItem {
            id: 2,
            tenant: TenantId(100),
            contact: Email("b@corp.test".into()),
            alt_tenant: None,
            amount: Price(dec("42.75")),
        },
        LedgerItem {
            id: 3,
            tenant: TenantId(200),
            contact: Email("c@corp.test".into()),
            alt_tenant: Some(TenantId(100)),
            amount: Price(dec("30.00")),
        },
    ]
}

#[tokio::test]
async fn transparent_newtypes_agree_across_adapters_and_wire() {
    let items = seed_items();
    let t100 = TenantId(100);
    let floor = Price(dec("20.00"));

    let plan = LedgerItem::plan()
        .query(|r| r.tenant == t100 && r.amount >= floor)
        .order_by(|r| r.id);

    // 1. Memory
    let expected: Vec<LedgerItem> = plan
        .on(&items)
        .all()
        .unwrap()
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0].id, 2);
    assert_eq!(expected[0].contact, Email("b@corp.test".into()));

    // 2. SQLite (async driver)
    let sqlite = Sqlite::in_memory().unwrap();
    sqlite.create_table::<LedgerItem>().unwrap();
    sqlite.insert(&items).unwrap();
    let sqlite_table = sqlite.table::<LedgerItem>();
    let sqlite_rows = plan.on(&sqlite_table).all().await.unwrap();
    assert_eq!(sqlite_rows, expected);

    // 3. JsonDoc
    let jsondoc = JsonDoc::new();
    jsondoc.insert(&items).unwrap();
    let jsondoc_col = jsondoc.collection::<LedgerItem>();
    let jsondoc_rows = plan.on(&jsondoc_col).all().unwrap();
    assert_eq!(jsondoc_rows, expected);

    // 4. Parquet (pure in-memory!)
    let pq = Parquet::in_memory();
    pq.insert(&items).unwrap();
    let pq_table = pq.table::<LedgerItem>();
    let pq_rows = plan.on(&pq_table).all().unwrap();
    assert_eq!(pq_rows, expected);

    // 5. Redb (pure in-memory!)
    let redb = Redb::in_memory().unwrap();
    redb.insert(&items).unwrap();
    let redb_table = redb.table::<LedgerItem>();
    let redb_rows = plan.on(&redb_table).all().unwrap();
    assert_eq!(redb_rows, expected);

    // 6. Wire (newtype columns appear transparently as their underlying scalar types on the wire)
    let wire_query = WireQuery::try_from(json!({
        "filter": {
            "and": [
                { "field": "tenant", "op": "eq", "value": 100 },
                { "field": "amount", "op": "ge", "value": "20.00" }
            ]
        }
    }))
    .unwrap();
    let compiled = Permit::<LedgerItem>::unrestricted()
        .answers(WireLimits::default())
        .compile(&wire_query)
        .unwrap();
    let WireResponse::Rows(rows) = items.ask(&compiled).unwrap() else {
        panic!("expected wire rows");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(2));
    assert_eq!(rows[0]["tenant"], json!(100));
    assert_eq!(rows[0]["contact"], json!("b@corp.test"));
}

#[test]
fn store_errors_are_send_sync_static() {
    fn assert_err<E: Error + Send + Sync + 'static>() {}

    assert_err::<linqr_store::StorageError>();
    assert_err::<linqr_store::doc::DocShapeRefusal>();
    assert_err::<linqr_store::sql::RelationalShapeRefusal>();
}
