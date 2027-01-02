//! The only dependency is a facade. Even one hard-coded library path fails here.
#![deny(dead_code)]
use engine::prelude::*;
use facade::api as engine;

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent, crate = engine)]
pub struct Id(pub u64);

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[linqr(crate = "facade::api", rename_all = "snake_case")]
pub enum Stage {
    Open,
    Closed,
}

#[derive(Queryable)]
#[linqr(crate = ::facade::api, note("model", "name", "Ticket"))]
struct Ticket {
    id: Id,
    stage: Stage,
    #[linqr(note("model", "units", "points"))]
    points: i64,
}

#[engine::rules(crate = ::facade::api)]
impl Ticket {
    #[must]
    pub fn valid(&self) -> bool {
        self.points > 0
    }

    #[should("SMALL")]
    pub fn small(&self) -> bool {
        self.stage == Stage::Closed || self.points < 8
    }
}

#[derive(Projection, Debug, PartialEq)]
#[linqr(crate = crate::engine)]
struct Summary {
    points: i64,
}

#[derive(Queryable)]
#[linqr(no_policy)]
#[linqr(crate = engine)]
struct Empty {
    id: Id,
}

#[test]
fn a_host_dispatches_nominal_keys_through_the_facade() -> Result<(), Box<dyn std::error::Error>> {
    use engine::lookup::KeyRequest;

    fn get<C, A: KeyRequest<Id, C>>(arg: A) -> A::Output<Option<Id>, Lookup<Id, Ticket>> {
        let seed = || Ticket {
            id: Id(4),
            stage: Stage::Open,
            points: 10,
        };
        arg.dispatch(
            |key| [seed()].as_slice().find(key).unwrap().map(|r| r.id),
            |keys| Lookup::try_new(keys, [seed()]).unwrap(),
        )
    }

    assert_eq!(get(Id(4)), Some(Id(4)));
    let found = get([Id(4), Id(2), Id(4)]);
    assert_eq!(
        found
            .query(q!(crate = engine; |e| e.value.is_none()))
            .select(q!(crate = engine; |e| e.key))
            .all()?,
        [Id(2)]
    );
    assert_eq!(
        found.into_values().map(|t| t.id).collect::<Vec<_>>(),
        [Id(4)]
    );
    Ok(())
}

#[test]
fn re_export_covers_every_generated_path() -> Result<(), Box<dyn std::error::Error>> {
    let rows = vec![Ticket {
        id: Id(1),
        stage: Stage::Open,
        points: 12,
    }];
    let policy = Ticket::declared_policy()?;
    assert_eq!(policy.len(), 2);
    assert_eq!(policy.explain(&rows[0])[0].code, "SMALL");
    assert!(rows[0].valid() && !rows[0].small());
    assert_eq!(rows.query(|t| t.valid()).count()?, 1);
    assert_eq!(
        rows.query(q!(crate = engine; crate::Ticket => |t| t.small()))
            .count()?,
        0
    );
    let output = rows
        .query(q!(crate = facade::api; |t| t.points > 2))
        .select(q!(crate = crate::engine; |t| Summary { points: t.points }))
        .all()?;
    assert_eq!(output, [Summary { points: 12 }]);
    assert_eq!(Ticket::schema().note("model", "name"), Some("Ticket"));
    assert_eq!(
        Ticket::schema().columns[2].note("model", "units"),
        Some("points")
    );
    assert!(Empty::declared_policy()?.is_empty());
    Ok(())
}

#[derive(Queryable)]
#[linqr(crate = engine)]
pub struct Order {
    pub assigned: bool,
    pub owner: Option<u64>,
}

#[engine::rules(crate = engine)]
impl Order {
    #[cfg(any())]
    #[must]
    fn disabled(&self) -> bool {
        self.missing
    }

    #[should]
    #[cfg_attr(test, cfg(any()))]
    fn also_disabled(&self) -> bool {
        self.missing
    }

    #[must]
    #[cfg(test)]
    fn assigned_has_owner(&self) -> bool {
        !self.assigned || self.owner.is_some()
    }
}

#[test]
fn private_invariants_need_no_separate_row_caller() -> Result<(), RuleError> {
    let invalid = Order {
        assigned: true,
        owner: None,
    };
    assert_eq!(
        Order::declared_policy()?.explain(&invalid)[0].code,
        "assigned_has_owner"
    );
    Ok(())
}

#[engine::rules(crate = engine)]
impl Draft {
    #[should]
    #[cfg(any())]
    fn disabled(&self) -> bool {
        self.points > 0
    }
}

#[derive(Queryable)]
#[linqr(crate = engine)]
pub struct Draft {
    pub points: i64,
}

#[test]
fn registration_follows_each_predicates_configuration() -> Result<(), RuleError> {
    assert_eq!(Order::declared_policy()?.len(), 1);
    assert!(Draft::declared_policy()?.is_empty());
    Ok(())
}
