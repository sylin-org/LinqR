//! Compile-time scalability gate: 50 distinct `#[derive(Queryable)]` entities
//! with 20 fields each (1,000 derived columns total), exercising primitives,
//! `Option<T>`, value types, enums, and `#[linqr(transparent)]` newtypes within
//! Rust's default macro recursion limit.

#![allow(dead_code)]

use linqr::prelude::*;
use linqr::{Date, Decimal, Timestamp, Uuid};

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ScaleStatus {
    Draft,
    Active,
    Archived,
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
struct ScaleTenant(u64);

macro_rules! define_scale_entity {
    ($name:ident) => {
        #[allow(dead_code)]
        #[derive(Queryable, Clone, Debug, PartialEq)]
        struct $name {
            #[linqr(key)]
            id: u64,
            tenant: ScaleTenant,
            active: bool,
            code: String,
            title: String,
            note: Option<String>,
            status: ScaleStatus,
            rank: u8,
            tier: u16,
            bucket: u32,
            delta: i32,
            score: i64,
            ratio: f64,
            weight: f32,
            amount: Decimal,
            day: Date,
            created: Timestamp,
            uid: Uuid,
            opt_score: Option<i64>,
            tag: Option<ScaleStatus>,
        }

        impl $name {
            fn sample(id: u64, score: i64) -> Self {
                Self {
                    id,
                    tenant: ScaleTenant(id % 3),
                    active: id.is_multiple_of(2),
                    code: format!("C{id}"),
                    title: format!("Entity {id}"),
                    note: (id % 2 == 0).then(|| format!("note-{id}")),
                    status: match id % 3 {
                        0 => ScaleStatus::Draft,
                        1 => ScaleStatus::Active,
                        _ => ScaleStatus::Archived,
                    },
                    rank: (id % 10) as u8,
                    tier: (id % 100) as u16,
                    bucket: (id % 1000) as u32,
                    delta: score as i32,
                    score,
                    ratio: score as f64 / 2.0,
                    weight: 1.5,
                    amount: Decimal::from(score),
                    day: Date::from_ymd(2026, 1, 1).unwrap(),
                    created: Timestamp::EPOCH,
                    uid: Uuid::from_u128(u128::from(id)),
                    opt_score: Some(score),
                    tag: Some(ScaleStatus::Active),
                }
            }
        }
    };
}

macro_rules! define_many {
    ($($name:ident),+ $(,)?) => {
        $(define_scale_entity!($name);)+

        #[test]
        fn fifty_twenty_field_entities_compile_and_query() {
            let mut total_matches = 0usize;
            $(
                {
                    let rows = vec![$name::sample(1, 10), $name::sample(2, 50), $name::sample(3, 80)];
                    let found = rows
                        .query(|r| r.active && r.score >= 25 && r.tenant == ScaleTenant(2))
                        .order_by(|r| r.score.desc())
                        .select(|r| r.id)
                        .all()
                        .unwrap();
                    assert_eq!(found, vec![2]);
                    total_matches += found.len();
                }
            )+
            assert_eq!(total_matches, 50);
        }
    };
}

define_many!(
    ScaleEntity01,
    ScaleEntity02,
    ScaleEntity03,
    ScaleEntity04,
    ScaleEntity05,
    ScaleEntity06,
    ScaleEntity07,
    ScaleEntity08,
    ScaleEntity09,
    ScaleEntity10,
    ScaleEntity11,
    ScaleEntity12,
    ScaleEntity13,
    ScaleEntity14,
    ScaleEntity15,
    ScaleEntity16,
    ScaleEntity17,
    ScaleEntity18,
    ScaleEntity19,
    ScaleEntity20,
    ScaleEntity21,
    ScaleEntity22,
    ScaleEntity23,
    ScaleEntity24,
    ScaleEntity25,
    ScaleEntity26,
    ScaleEntity27,
    ScaleEntity28,
    ScaleEntity29,
    ScaleEntity30,
    ScaleEntity31,
    ScaleEntity32,
    ScaleEntity33,
    ScaleEntity34,
    ScaleEntity35,
    ScaleEntity36,
    ScaleEntity37,
    ScaleEntity38,
    ScaleEntity39,
    ScaleEntity40,
    ScaleEntity41,
    ScaleEntity42,
    ScaleEntity43,
    ScaleEntity44,
    ScaleEntity45,
    ScaleEntity46,
    ScaleEntity47,
    ScaleEntity48,
    ScaleEntity49,
    ScaleEntity50,
);
