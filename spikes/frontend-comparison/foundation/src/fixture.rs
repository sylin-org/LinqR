//! The demo entities used by the archive's tests and the conformance kit.
//!
//! SPIKE CHANGE: in the archive `Product`, `ProductProxy`, `Tier`, the column table and the SQLite
//! row mapping were all written by hand across four modules. They are generated from these
//! declarations now; every `..Proxy` and `..Fields` type is derive output.
//!
//! `serde` derives are for the document provider only (documents are `serde_json::Value` trees and
//! rows are hydrated with `Deserialize`); the relational path does not use them.

use crate::{Queryable, QueryableEnum};
use serde::{Deserialize, Serialize};

#[derive(QueryableEnum, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Clearance,
    Standard,
    Vip,
}

#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Product {
    pub id: u64, // unique key (a field named `id`, or `#[linq(key)]`)
    pub tenant_id: u64,
    pub name: String,
    pub category: String,
    pub available: bool,
    pub featured: bool,
    #[linq(val)] // cold flag: a `Val<bool>` in the concolic proxy, so it is not enumerated
    pub adult_only: bool,
    pub tier: Tier,
    pub price: i64,
    pub discount: Option<i64>,
    pub tag: Option<String>,
}

/// Declaration order is NOT alphabetical: `Low < Medium < High < Critical` as Rust `Ord`, while
/// the stored names sort 'Critical' < 'High' < 'Low' < 'Medium'.
#[derive(QueryableEnum, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Low,
    Medium,
    High,
    Critical,
}

/// A nested `1:1` value struct: flattened columns in SQLite (`meta_updated_at`, ..), a nested
/// object in the document provider (`{"meta": {"updated_at": .., ..}}`).
#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkMeta {
    pub updated_at: i64,
    pub priority: Priority,
    pub reviewer: Option<String>,
}

/// Second fixture entity: the portability cases of the conformance kit and the 6-way property
/// test (nested paths, declaration-order enum sort) run over it.
#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linq(table = "work_items")]
pub struct WorkItem {
    pub id: u64,
    pub title: String,
    pub done: bool,
    pub points: i64,
    #[linq(nested)]
    pub meta: WorkMeta,
}
