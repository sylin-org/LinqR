//! LinqR's macros called from a 2021-edition crate. The tokens a macro generates are
//! compiled as 2024 code and the tokens written here keep the 2021 edition, a mix no other
//! package in the workspace produces.

use linqr::entity::ColumnDef;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};
use linqr::prelude::*;
use linqr_store::sql::{column_name, relational, table_name};

#[derive(Queryable, Debug, PartialEq)]
enum Stage {
    Draft,
    Review,
    Approved,
}

#[guard]
#[derive(Queryable, Debug, PartialEq)]
struct Order {
    id: u64,
    tenant_id: u64,
    stage: Stage,
    total: i64,
    #[guard(class = "pii.email", veil = "email")]
    email: String,
    note: Option<String>,
}

#[rules]
#[allow(dead_code)]
impl Order {
    /// An order total is positive
    #[must("ORD_POS")]
    pub fn positive_total(&self) -> bool {
        self.total > 0
    }

    pub fn large(&self) -> bool {
        self.total >= 1_000
    }
}

#[derive(Projection, Debug, PartialEq)]
struct Summary {
    id: u64,
    doubled: i64,
}

struct Orders(Vec<Order>);

impl AsRef<[Order]> for Orders {
    fn as_ref(&self) -> &[Order] {
        &self.0
    }
}

#[relational(table = "shipments")]
#[derive(Queryable)]
struct Shipment {
    id: u64,
    #[relational(column = "carrier_code")]
    carrier: String,
}

fn order(id: u64, tenant_id: u64, stage: Stage, total: i64, note: Option<&str>) -> Order {
    Order {
        id,
        tenant_id,
        stage,
        total,
        email: format!("o{id}@example.test"),
        note: note.map(Into::into),
    }
}

fn orders() -> Vec<Order> {
    vec![
        order(1, 1, Stage::Draft, 250, None),
        order(2, 1, Stage::Approved, 4_000, Some("rush")),
        order(3, 2, Stage::Review, 900, None),
        order(4, 2, Stage::Approved, 120, None),
    ]
}

#[test]
fn both_frontends_and_a_saved_filter_agree() {
    let rows = orders();
    let by_closure = rows
        .query(|o| o.total >= 500 && o.tenant_id == 1)
        .select(|o| o.id)
        .all()
        .unwrap();
    let by_macro = rows
        .query(q!(|o| o.total >= 500 && o.tenant_id == 1))
        .select(q!(|o| o.id))
        .all()
        .unwrap();
    let saved = Order::rule(q!(|o| o.total >= 500 && o.tenant_id == 1));
    assert_eq!(by_closure, [2]);
    assert_eq!(by_macro, by_closure);
    assert_eq!(
        rows.query(saved.test()).select(|o| o.id).all().unwrap(),
        by_closure
    );
}

#[test]
fn control_flow_and_rules_expand_inside_q() {
    let rows = orders();
    let picked = rows
        .query(q!(|o| {
            let unannotated = o.note.is_none();
            match o.stage {
                Stage::Approved if o.large() => true,
                Stage::Draft | Stage::Review => {
                    if o.tenant_id == 1 {
                        unannotated
                    } else {
                        o.total > 500
                    }
                }
                _ => false,
            }
        }))
        .select(|o| o.id)
        .all()
        .unwrap();
    assert_eq!(picked, [1, 2, 3]);
}

#[test]
fn rules_projections_and_batches_expand() {
    let policy = Order::declared_policy().unwrap();
    assert!(policy.validate_batch(Orders(orders())).is_ok());
    assert!(policy
        .validate_batch(Orders(vec![order(9, 1, Stage::Draft, -5, None)]))
        .is_err());

    let rows = orders();
    let plain = rows
        .query(|o| o.id <= 2)
        .select(|o| Summary(o.id, o.total * 2))
        .all()
        .unwrap();
    let explicit = rows
        .query(|o| o.id <= 2)
        .select(q!(|o| Summary {
            id: o.id,
            doubled: o.total * 2
        }))
        .all()
        .unwrap();
    assert_eq!(
        plain,
        [
            Summary {
                id: 1,
                doubled: 500
            },
            Summary {
                id: 2,
                doubled: 8_000
            }
        ]
    );
    assert_eq!(explicit, plain);
}

struct NoEmail;
impl GuardContributor<()> for NoEmail {
    fn check_column(&self, column: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if column.note("guard", "class") == Some("pii.email") {
            AccessDecision::Deny("no email".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

#[test]
fn guard_notes_scope_rows_and_refuse_a_column() {
    let rows = orders();
    let permit = Permit::new(
        Order::rule(q!(|o| o.tenant_id == 2)),
        Guard::allow_unclassified().with(NoEmail),
        (),
    );
    assert_eq!(
        rows.as_slice()
            .under(&permit)
            .select(|o| o.id)
            .all()
            .unwrap(),
        [3, 4]
    );
    let refused = rows.as_slice().under(&permit).select(|o| o.email).all();
    assert!(matches!(refused, Err(GuardedError::Denied(ref denied)) if denied.field == "email"));
}

#[test]
fn relational_names_reach_the_schema() {
    assert_eq!(table_name(Shipment::schema()), "shipments");
    let columns: Vec<String> = Shipment::schema().columns.iter().map(column_name).collect();
    assert_eq!(columns, ["id", "carrier_code"]);
}

// `gen` is an ordinary name in a 2021 crate and a reserved word in 2024.
#[relational(table = "turbines")]
#[guard]
#[derive(Queryable, Debug, PartialEq)]
struct Turbine {
    id: u64,
    #[relational(column = "generation")]
    #[guard(class = "plant.output")]
    gen: i64,
}

#[rules]
#[allow(dead_code)]
impl Turbine {
    #[must("GEN_POS")]
    pub fn gen(&self) -> bool {
        self.gen > 0
    }
}

#[derive(Projection, Debug, PartialEq)]
struct Reading {
    gen: i64,
}

#[test]
fn a_name_reserved_in_2024_stays_usable() {
    let rows = vec![Turbine { id: 1, gen: 40 }, Turbine { id: 2, gen: -3 }];
    assert_eq!(
        rows.query(|gen| gen.gen > 0)
            .select(|gen| gen.id)
            .all()
            .unwrap(),
        [1]
    );
    assert_eq!(
        rows.query(q!(|gen| gen.gen > 0 && gen.gen()))
            .select(q!(|gen| gen.id))
            .all()
            .unwrap(),
        [1]
    );
    assert_eq!(
        rows.query(Turbine::rule(q!(|gen| gen.gen > 0)).test())
            .count()
            .unwrap(),
        1
    );
    assert_eq!(
        rows.select(q!(|t| Reading { gen: t.gen })).all().unwrap(),
        [Reading { gen: 40 }, Reading { gen: -3 }]
    );
    assert_eq!(rows.select(|t| Reading(t.gen)).all().unwrap().len(), 2);
    assert!(Turbine::declared_policy()
        .unwrap()
        .validate(&rows[1])
        .is_err());
    assert_eq!(
        Turbine::schema()
            .columns
            .iter()
            .map(column_name)
            .collect::<Vec<_>>(),
        ["id", "generation"]
    );
}
