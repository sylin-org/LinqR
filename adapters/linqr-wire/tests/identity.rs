#![forbid(unsafe_code)]
use linqr::{
    guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil},
    ir::ColumnDef,
    prelude::*,
};
use linqr_wire::{AllOrError, Questions, WireError, WireExecError, WireQuery};
use serde_json::json;
#[derive(Queryable, Clone)]
struct Sensor {
    group: i64,
    code: i64,
    reading: i64,
}
fn sensors() -> Vec<Sensor> {
    vec![
        Sensor {
            group: 4,
            code: 1,
            reading: 10,
        },
        Sensor {
            group: 5,
            code: 2,
            reading: 90,
        },
    ]
}
fn request() -> WireQuery {
    serde_json::from_value(
        json!({"select":["reading"],"order_by":[{"field":"reading","dir":"desc"}]}),
    )
    .unwrap()
}
struct GuardField(&'static str, bool);
impl GuardContributor<()> for GuardField {
    fn check_column(&self, c: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if self.1 && c.path == [self.0] {
            AccessDecision::Deny("private".into())
        } else {
            AccessDecision::Abstain
        }
    }
    fn veil(&self, c: &ColumnDef, _: &()) -> Option<Veil<()>> {
        if !self.1 && c.path == [self.0] {
            Some(|_, _| "hidden".into())
        } else {
            None
        }
    }
}
fn restricted(field: &'static str, deny: bool) -> Permit<'static, Sensor> {
    Permit::from_guard(
        Guard::allow_unclassified().with(GuardField(field, deny)),
        (),
    )
}
#[test]
fn ordered_with_internal_keys_and_no_truncation() {
    let permit = Permit::<Sensor>::unrestricted();
    let family = |max_rows| {
        permit
            .answers(AllOrError { max_rows })
            .with_key_columns(&["group", "code"])
            .allow_ordering()
    };
    let desc = family(2).describe_tool("list");
    assert_eq!(
        desc["inputSchema"]["x-linqr-key-fields"],
        json!(["group", "code"])
    );
    assert!(desc["inputSchema"]["properties"]["order_by"].is_object());
    assert!(desc["inputSchema"]["properties"]["select"]["allOf"].is_null());
    let selection = family(2).compile(&request()).unwrap();
    let rows = sensors();
    let got = rows.ask(&selection).unwrap();
    assert_eq!(
        got[0],
        (vec![Scalar::I64(5), Scalar::I64(2)], json!({"reading":90}))
    );
    assert_eq!(got[1], selection.present(&rows[0]).unwrap().unwrap());
    assert!(matches!(
        rows.ask(&family(1).compile(&request()).unwrap()),
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 1
        }))
    ));
}
#[test]
fn host_keys_and_sort_rechecked_at_binding() {
    let options = |p: Permit<'static, Sensor>| {
        p.answers(AllOrError { max_rows: 2 })
            .with_key_columns(&["code"])
            .allow_ordering()
    };
    let family = options(Permit::unrestricted());
    let selected = family.compile(&request()).unwrap();
    for field in ["code", "reading"] {
        for deny in [false, true] {
            let p = restricted(field, deny);
            assert!(options(p.clone()).compile(&request()).is_err());
            assert!(sensors().under(&p).ask(&selected).is_err());
        }
    }
    let q = WireQuery {
        select: None,
        ..request()
    };
    let bound = family
        .compile(&q)
        .unwrap()
        .under(&restricted("group", true))
        .unwrap();
    let result = sensors().ask(&bound).unwrap();
    assert_eq!(
        result[0],
        (vec![Scalar::I64(2)], json!({"code":2,"reading":90}))
    );
}
#[test]
fn singleton_and_bad_keys() {
    let family = |keys: &[&str]| {
        Permit::<Sensor>::unrestricted()
            .answers(AllOrError { max_rows: 2 })
            .with_key_columns(keys)
    };
    let q = WireQuery::default();
    let unit = family(&[]).compile(&q).unwrap();
    assert!(
        sensors()
            .ask(&unit)
            .unwrap()
            .iter()
            .all(|(key, _)| key.is_empty())
    );
    assert!(matches!(
        family(&["missing"]).compile(&q),
        Err(WireError::UnknownField(_))
    ));
    assert!(matches!(
        family(&["code", "code"]).compile(&q),
        Err(WireError::DuplicateProjection(_))
    ));
}
#[cfg(feature = "router")]
#[test]
fn routing_retains_scope_and_rejects_denied_predicates() {
    let mut router = linqr::router::Router::new();
    let filter =
        serde_json::from_value(json!({"filter":{"field":"code","op":"gt","value":0}})).unwrap();
    let permit = Permit::new(
        Sensor::rule(|s| s.group == 4),
        Guard::allow_unclassified(),
        (),
    );
    let rule = permit.compile(&filter).unwrap();
    rule.subscribe(&mut router).unwrap();
    let data = sensors();
    assert_eq!(router.route(&data[0]).unwrap().len(), 1);
    assert!(router.route(&data[1]).unwrap().is_empty());
    assert!(matches!(
        restricted("code", true).compile(&filter),
        Err(WireError::AccessDenied(_))
    ));
}
