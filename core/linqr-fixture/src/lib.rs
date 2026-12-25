//! The fixture entities used by the conformance kit and by the workspace's tests.
//!
//! Every `..Proxy` and `..Fields` type, the column table and the row mapping are derive output
//! generated from these declarations.
//!
//! `Queryable` is the only derive the engine needs. The others are here because the kit and the
//! tests clone, compare, sort and print these rows.

use linqr::{Date, Decimal, Duration, Queryable, Timestamp, Uuid, Vector};

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Clearance,
    Standard,
    Vip,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Product {
    pub id: u64, // unique key (a field named `id`, or `#[linqr(key)]`)
    pub tenant_id: u64,
    pub name: String,
    pub category: String,
    pub available: bool,
    pub featured: bool,
    #[linqr(val)] // Exercise a symbolic Boolean alongside two native flags.
    pub adult_only: bool,
    pub tier: Tier,
    pub price: i64,
    pub discount: Option<i64>,
    pub tag: Option<String>,
}

/// Declaration order is not alphabetical: `Low < Medium < High < Critical` as Rust `Ord`, while
/// the stored names sort 'Critical' < 'High' < 'Low' < 'Medium'.
#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Low,
    Medium,
    High,
    Critical,
}

/// A nested `1:1` value struct: flattened columns in SQLite (`meta_updated_at`, ..), a nested
/// object in the document provider (`{"meta": {"updated_at": .., ..}}`).
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkMeta {
    pub updated_at: i64,
    pub priority: Priority,
    pub reviewer: Option<String>,
}

/// Second fixture entity: the portability cases of the conformance kit and the 6-way property
/// test (nested paths, declaration-order enum sort) run over it.
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkItem {
    pub id: u64,
    pub title: String,
    pub done: bool,
    pub points: i64,
    pub meta: WorkMeta,
}

/// Third fixture entity: the column types beyond `bool`, `u64`, `i64`, `String` and enums.
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reading {
    pub id: u64,
    pub tiny: i8,
    pub small: i16,
    pub medium: i32,
    pub byte: u8,
    pub word: u16,
    pub hits: u32,
    pub offset: Option<i32>,
    pub grade: char,
    pub mark: Option<char>,
    pub digest: Vec<u8>,
    pub extra: Option<Vec<u8>>,
}

/// Fourth fixture entity: float columns. It has no `Eq` or `Ord`, as no type holding a float does;
/// the kit compares rows by their column values.
#[derive(Queryable, Clone, Debug, PartialEq)]
pub struct Measurement {
    pub id: u64,
    pub ratio: f64,
    pub level: f32,
    pub drift: Option<f64>,
}

/// Fifth fixture entity: instants, calendar days and UUIDs.
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Event {
    pub id: u64,
    pub at: Timestamp,
    pub day: Date,
    pub token: Uuid,
    pub ended: Option<Timestamp>,
    pub parent: Option<Uuid>,
}

/// Sixth fixture entity: financial ledger orders with exact `Decimal` columns and foreign-key joins.
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LedgerOrder {
    pub id: u64,
    pub tenant_id: u64,
    pub region: String,
    pub customer: String,
    pub tier: Tier,
    pub tax_rate: Decimal,
    pub credit: Option<Decimal>,
}

/// Seventh fixture entity: child line items joined to [`LedgerOrder`] on `order_id == id`.
#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LedgerLine {
    pub id: u64,
    pub order_id: u64,
    pub line_no: i64,
    pub sku: String,
    pub qty: Decimal,
    pub unit_price: Decimal,
    pub rebate: Option<Decimal>,
}

/// Eighth fixture entity: fixed-dimension embedding vectors (`Vector<3>` and `Option<Vector<3>>`).
#[derive(Queryable, Clone, Debug, PartialEq, Eq, Hash)]
pub struct EmbeddingDoc {
    pub id: u64,
    pub tenant_id: u64,
    pub embedding: Vector<3>,
    pub backup: Option<Vector<3>>,
}

/// Ninth fixture entity: homogeneous array columns (`Vec<String>`, `Vec<i64>`, `Vec<Tier>`,
/// and `Option<Vec<String>>`).
#[derive(Queryable, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TaggedRecord {
    pub id: u64,
    pub primary: String,
    pub threshold: i64,
    pub tags: Vec<String>,
    pub scores: Vec<i64>,
    pub tiers: Vec<Tier>,
    pub extra: Option<Vec<String>>,
}

/// Tenth fixture entity: signed [`Duration`] columns and temporal arithmetic alongside [`Timestamp`].
#[derive(Queryable, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SlaEvent {
    pub id: u64,
    pub opened_at: Timestamp,
    pub resolved_at: Timestamp,
    pub sla: Duration,
    pub adjustment: Duration,
    pub slack: Option<Duration>,
    pub milestones: Vec<Duration>,
}
