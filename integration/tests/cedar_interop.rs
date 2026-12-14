use linqr::policy::{Policy, RuleSeverity};
use linqr::prelude::*;
use linqr_cedar::cedar_policy::{
    Authorizer, Context, Decision, Entities, EntityUid, PolicySet, Request,
};
use linqr_cedar::{emit_when, lift_authorization, lift_permit, CedarEmitRefusal, CedarLiftRefusal};
use linqr_live::mongo as live;
use linqr_sqlite::Sqlite;
use serde_json::{json, Value};

#[derive(Queryable)]
struct Details {
    score: i64,
}

#[derive(Queryable)]
struct Record {
    id: i64,
    tenant: String,
    open: bool,
    hold: bool,
    details: Details,
    note: Option<String>,
}

fn record(id: i64, tenant: &str, score: i64, open: bool, hold: bool) -> Record {
    Record {
        id,
        tenant: tenant.to_owned(),
        open,
        hold,
        details: Details { score },
        note: None,
    }
}

fn request() -> Request {
    Request::builder()
        .principal("User::\"alice\"".parse().unwrap())
        .action("Action::\"review\"".parse().unwrap())
        .context(Context::empty())
        .build()
}

fn entities(rows: &[Record]) -> Entities {
    let mut data = vec![
        json!({
            "uid": {"type": "User", "id": "alice"},
            "attrs": {"tenant": "north"},
            "parents": [{"type": "Role", "id": "reviewer"}]
        }),
        json!({
            "uid": {"type": "Role", "id": "reviewer"}, "attrs": {}, "parents": []
        }),
    ];
    data.extend(rows.iter().map(|row| {
        json!({
            "uid": {"type": "Record", "id": row.id.to_string()},
            "attrs": {
                "id": row.id,
                "tenant": row.tenant,
                "open": row.open,
                "hold": row.hold,
                "details": { "score": row.details.score },
                "note": row.note,
            },
            "parents": []
        })
    }));
    for entity in &mut data {
        let attrs = entity["attrs"].as_object_mut().unwrap();
        if attrs.get("note") == Some(&Value::Null) {
            attrs.remove("note");
        }
    }
    Entities::from_json_value(Value::Array(data), None).unwrap()
}

fn allowed_ids(cedar: &PolicySet, entities: &Entities, rows: &[Record]) -> Vec<i64> {
    let authorizer = Authorizer::new();
    rows.iter()
        .filter(|row| {
            let uid: EntityUid = format!("Record::\"{}\"", row.id).parse().unwrap();
            let request = Request::new(
                "User::\"alice\"".parse().unwrap(),
                "Action::\"review\"".parse().unwrap(),
                uid,
                Context::empty(),
                None,
            )
            .unwrap();
            let result = authorizer.is_authorized(&request, cedar, entities);
            assert_eq!(result.diagnostics().errors().count(), 0);
            result.decision() == Decision::Allow
        })
        .map(|row| row.id)
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn cedar_partial_authorization_matches_vec_sqlite_and_live_mongodb() -> anyhow::Result<()> {
    let rows = [
        record(1, "north", 10, true, false),
        record(2, "north", 10, true, true),
        record(3, "south", 100, true, false),
        record(4, "north", 9, true, false),
        record(5, "north", 11, false, false),
        record(6, "south", 30, false, false),
    ];
    let policies: PolicySet = r#"
        permit (principal in Role::"reviewer", action == Action::"review", resource)
            when { resource.tenant == principal.tenant && resource.open && resource.details.score >= 10 };
        permit (principal == User::"alice", action == Action::"review", resource)
            when { resource.tenant == "south" && resource.details.score == 30 };
        forbid (principal, action, resource) when { resource.hold };
        permit (principal in Role::"admin", action, resource);
    "#.parse()?;
    let entities = entities(&rows);
    let expected = allowed_ids(&policies, &entities, &rows);
    assert_eq!(expected, [1, 6]);
    let response = Authorizer::new().is_authorized_partial(&request(), &policies, &entities);
    assert_eq!(response.decision(), None);
    let plan = lift_authorization::<Record>(&response)?;
    let permit = lift_permit::<Record>(&response)?;

    let local: Vec<i64> = rows
        .permit(&permit)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .run()?;
    assert_eq!(local, expected);

    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_table = sqlite_db.create_table::<Record>()?;
    sqlite_db.insert(&rows)?;
    let sql: Vec<i64> = (&sqlite_table)
        .apply(&plan)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .await?;
    assert_eq!(sql, expected);

    if let Some(db) = live::database() {
        let mongo = live::Scratch::seeded(db, &rows)?;
        let docs: Vec<i64> = (&mongo.0)
            .apply(&plan)
            .order_by(|p| p.id)
            .select(|p| p.id)
            .all()
            .run()?;
        assert_eq!(docs, expected);
    }
    Ok(())
}

#[test]
fn unsupported_residuals_refuse_to_lift() {
    let authorizer = Authorizer::new();
    for (condition, reason) in [
        (
            r#"resource.tenant like "*orth""#,
            CedarLiftRefusal::UnsupportedExpression,
        ),
        (
            "resource.note == \"missing\"",
            CedarLiftRefusal::UnsupportedAttribute("note".into()),
        ),
        (
            "resource.missing",
            CedarLiftRefusal::UnknownAttribute("missing".into()),
        ),
        (
            "resource.details.score + 1 > 10",
            CedarLiftRefusal::UnsupportedExpression,
        ),
    ] {
        let policies: PolicySet =
            format!("permit (principal, action, resource) when {{ {condition} }};")
                .parse()
                .unwrap();
        let response = authorizer.is_authorized_partial(&request(), &policies, &Entities::empty());
        assert_eq!(lift_authorization::<Record>(&response).unwrap_err(), reason);
    }
}

#[test]
fn an_oversized_residual_returns_a_refusal() {
    let policies: PolicySet = (0..400)
        .map(|value| {
            format!(
                "permit (principal, action, resource) when {{ resource.details.score == {value} }};\n"
            )
        })
        .collect::<String>()
        .parse()
        .unwrap();
    let response =
        Authorizer::new().is_authorized_partial(&request(), &policies, &Entities::empty());
    assert_eq!(
        lift_authorization::<Record>(&response).unwrap_err(),
        CedarLiftRefusal::ExpressionLimit,
    );
}

#[test]
fn a_policy_when_clause_preserves_rule_selection_and_string_literals() -> anyhow::Result<()> {
    let tenant = "north\"\\\n café";
    let mut rows = Vec::new();
    for candidate in ["north", tenant] {
        for score in [-1, 0, 1, 2] {
            for open in [false, true] {
                let id = rows.len() as i64 + 1;
                rows.push(record(id, candidate, score, open, id % 2 == 0));
            }
        }
    }
    let policy = Policy::new()
        .with_rule(
            "range",
            RuleSeverity::Must,
            "Eligible score and tenant",
            Record::plan().query(q!(|p| p.tenant == tenant && p.details.score >= 0)),
        )?
        .with_rule(
            "open",
            RuleSeverity::Must,
            "Open to review",
            Record::plan().query(|p| p.open),
        )?
        .with_rule(
            "hold",
            RuleSeverity::Warn,
            "Flag holds during review",
            Record::plan().query(|p| !p.hold),
        )?;
    let plan = policy.compliant_plan();
    let clause = emit_when(&plan)?;
    let cedar: PolicySet = format!("permit (principal, action, resource) {clause};").parse()?;
    let expected: Vec<i64> = rows.apply(&plan).select(|p| p.id).all().run()?;
    assert_eq!(expected.len(), 3);
    assert_eq!(allowed_ids(&cedar, &entities(&rows), &rows), expected);
    assert_eq!(
        emit_when(&plan.take(0)),
        Err(CedarEmitRefusal::FilterPlanRequired)
    );
    Ok(())
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Draft,
    Review,
    Closed,
}

#[derive(Queryable, Clone, Debug)]
struct RichRecord {
    id: i64,
    stage: Stage,
    attempts: u32,
    priority: i16,
    quota: u64,
    note: Option<String>,
    ratio: f64,
}

fn rich_entities(rows: &[RichRecord]) -> Entities {
    let mut data = vec![json!({
        "uid": {"type": "User", "id": "alice"},
        "attrs": {"tenant": "north"},
        "parents": []
    })];
    data.extend(rows.iter().map(|row| {
        let stage = match row.stage {
            Stage::Draft => "Draft",
            Stage::Review => "Review",
            Stage::Closed => "Closed",
        };
        let mut attrs = serde_json::Map::new();
        attrs.insert("id".into(), json!(row.id));
        attrs.insert("stage".into(), json!(stage));
        attrs.insert("attempts".into(), json!(row.attempts));
        attrs.insert("priority".into(), json!(row.priority));
        attrs.insert("quota".into(), json!(row.quota));
        if let Some(note) = &row.note {
            attrs.insert("note".into(), json!(note));
        }
        json!({
            "uid": {"type": "RichRecord", "id": row.id.to_string()},
            "attrs": Value::Object(attrs),
            "parents": []
        })
    }));
    Entities::from_json_value(Value::Array(data), None).unwrap()
}

fn allowed_rich_ids(cedar: &PolicySet, entities: &Entities, rows: &[RichRecord]) -> Vec<i64> {
    let authorizer = Authorizer::new();
    rows.iter()
        .filter(|row| {
            let uid: EntityUid = format!("RichRecord::\"{}\"", row.id).parse().unwrap();
            let req = Request::new(
                "User::\"alice\"".parse().unwrap(),
                "Action::\"review\"".parse().unwrap(),
                uid,
                Context::empty(),
                None,
            )
            .unwrap();
            let result = authorizer.is_authorized(&req, cedar, entities);
            assert_eq!(result.diagnostics().errors().count(), 0);
            result.decision() == Decision::Allow
        })
        .map(|row| row.id)
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn cedar_round_trips_enums_unsigned_ints_sets_and_guarded_optionals_across_backends(
) -> anyhow::Result<()> {
    let rows = [
        RichRecord {
            id: 1,
            stage: Stage::Review,
            attempts: 2,
            priority: 10,
            quota: 500,
            note: None,
            ratio: 0.5,
        },
        RichRecord {
            id: 2,
            stage: Stage::Review,
            attempts: 2,
            priority: 10,
            quota: 500,
            note: Some("muted".into()),
            ratio: 0.5,
        },
        RichRecord {
            id: 3,
            stage: Stage::Draft,
            attempts: 0,
            priority: 25,
            quota: 1_000,
            note: Some("ready".into()),
            ratio: 0.25,
        },
        RichRecord {
            id: 4,
            stage: Stage::Closed,
            attempts: 1,
            priority: 30,
            quota: 500,
            note: None,
            ratio: 1.0,
        },
        RichRecord {
            id: 5,
            stage: Stage::Review,
            attempts: 9,
            priority: 15,
            quota: 500,
            note: Some("ready".into()),
            ratio: 0.75,
        },
    ];

    let allowed_stages = [Stage::Draft, Stage::Review];
    let allowed_attempts = [0u32, 1, 2];
    let filter: Filter<RichRecord> = RichRecord::filter(q!(|p| {
        p.stage.is_in(allowed_stages)
            && p.attempts.is_in(allowed_attempts)
            && p.priority >= 10i16
            && p.quota <= 1_000u64
            && p.note != Some("muted")
    }));

    let expected: Vec<i64> = (&rows)
        .scoped_filter(&filter)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .run()?;
    assert_eq!(expected, [1, 3]);

    let when_clause = emit_when(&filter)?;
    let also_require_some = emit_when(&RichRecord::filter(|p| p.note.is_some()))?;
    let forbid_none = emit_when(&RichRecord::filter(|p| p.note.is_none()))?;
    assert!(forbid_none.to_string().contains("has"));

    let cedar: PolicySet = format!("permit (principal, action, resource) {when_clause};").parse()?;
    let entities = rich_entities(&rows);
    assert_eq!(allowed_rich_ids(&cedar, &entities, &rows), expected);

    let strict_cedar: PolicySet = format!(
        "permit (principal, action, resource) {when_clause} {also_require_some};\n\
         forbid (principal, action, resource) {forbid_none};"
    )
    .parse()?;
    assert_eq!(allowed_rich_ids(&strict_cedar, &entities, &rows), [3]);

    let partial = Authorizer::new().is_authorized_partial(&request(), &cedar, &Entities::empty());
    let lifted: Filter<RichRecord> = lift_authorization::<RichRecord>(&partial)?;

    let vec_ids: Vec<i64> = (&rows)
        .scoped_filter(&lifted)
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .run()?;
    assert_eq!(vec_ids, expected);

    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_table = sqlite_db.create_table::<RichRecord>()?;
    sqlite_db.insert(&rows)?;
    let sql_ids: Vec<i64> = (&sqlite_table.scoped_filter(&lifted))
        .order_by(|p| p.id)
        .select(|p| p.id)
        .all()
        .await?;
    assert_eq!(sql_ids, expected);

    if let Some(db) = live::database() {
        let mongo = live::Scratch::seeded(db, &rows)?;
        let mongo_ids: Vec<i64> = (&mongo.0.scoped_filter(&lifted))
            .order_by(|p| p.id)
            .select(|p| p.id)
            .all()
            .run()?;
        assert_eq!(mongo_ids, expected);
    }

    assert_eq!(
        emit_when(&RichRecord::filter(q!(|p| p.ratio == 0.5))),
        Err(CedarEmitRefusal::UnsupportedAttribute("ratio".into())),
    );
    assert_eq!(
        emit_when(&RichRecord::filter(q!(|p| p.stage < Stage::Closed))),
        Err(CedarEmitRefusal::IncompatibleComparison),
    );
    assert_eq!(
        emit_when(&RichRecord::filter(q!(|p| p.quota == u64::MAX))),
        Err(CedarEmitRefusal::IncompatibleComparison),
    );

    for (cond, expected_err) in [
        (
            "resource.quota == -1",
            CedarLiftRefusal::IncompatibleComparison,
        ),
        (
            "resource.stage == \"UnknownVariant\"",
            CedarLiftRefusal::IncompatibleComparison,
        ),
        (
            "resource.note == \"unguarded\"",
            CedarLiftRefusal::UnsupportedAttribute("note".into()),
        ),
    ] {
        let bad: PolicySet =
            format!("permit (principal, action, resource) when {{ {cond} }};").parse()?;
        let resp = Authorizer::new().is_authorized_partial(&request(), &bad, &Entities::empty());
        assert_eq!(
            lift_authorization::<RichRecord>(&resp).unwrap_err(),
            expected_err
        );
    }

    Ok(())
}

#[test]
fn nested_presence_is_a_resource_rooted_path() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Address { city: Option<String> }
    #[derive(Queryable)]
    struct Customer { id: i64, address: Address }
    let emitted = emit_when(&Customer::filter(|c| c.address.city.is_some()))?;
    let _: PolicySet = format!("permit(principal, action, resource) {emitted};").parse()?;
    assert!(emitted.to_string().contains("resource has address.city"), "{emitted}");

    let rows = [("Oslo", 1), ("", 2), ("Bergen", 3), ("", 4)].map(|(city, id)| Customer {
        id,
        address: Address { city: (!city.is_empty()).then(|| city.to_owned()) },
    });
    let entities = Entities::from_json_value(
        Value::Array(
            rows.iter()
                .map(|row| {
                    let address = match &row.address.city {
                        Some(city) => json!({ "city": city }),
                        None => json!({}),
                    };
                    json!({
                        "uid": {"type": "Customer", "id": row.id.to_string()},
                        "attrs": { "id": row.id, "address": address },
                        "parents": []
                    })
                })
                .collect(),
        ),
        None,
    )?;
    let decided = |cedar: &PolicySet| -> Vec<i64> {
        rows.iter()
            .filter(|row| {
                let request = Request::new(
                    "User::\"alice\"".parse().unwrap(),
                    "Action::\"review\"".parse().unwrap(),
                    format!("Customer::\"{}\"", row.id).parse().unwrap(),
                    Context::empty(),
                    None,
                )
                .unwrap();
                let result = Authorizer::new().is_authorized(&request, cedar, &entities);
                assert_eq!(result.diagnostics().errors().count(), 0);
                result.decision() == Decision::Allow
            })
            .map(|row| row.id)
            .collect()
    };

    // Each question is emitted, decided row by row in Cedar, partially evaluated with the
    // resource unknown, and lifted back. All three readings select the same rows.
    for (question, expected) in [
        (Customer::filter(|c| c.address.city.is_some()), vec![1, 3]),
        (Customer::filter(|c| c.address.city.is_none()), vec![2, 4]),
        (Customer::filter(|c| c.address.city == Some("Oslo")), vec![1]),
        (Customer::filter(|c| c.address.city != Some("Oslo") && c.id > 2), vec![3, 4]),
    ] {
        let clause = emit_when(&question)?;
        let cedar: PolicySet = format!("permit (principal, action, resource) {clause};").parse()?;
        let local: Vec<i64> = rows.apply(&question).select(|c| c.id).all().run()?;
        assert_eq!(local, expected, "{clause}");
        assert_eq!(decided(&cedar), expected, "{clause}");
        let partial = Authorizer::new().is_authorized_partial(&request(), &cedar, &Entities::empty());
        let lifted = lift_authorization::<Customer>(&partial)?;
        let lifted_ids: Vec<i64> = rows.apply(&lifted).select(|c| c.id).all().run()?;
        assert_eq!(lifted_ids, expected, "{clause}");
    }

    // Presence asked of an intermediate record is not total: Cedar errors when the record
    // itself is absent, so the lift refuses it.
    let partial_path: PolicySet =
        "permit (principal, action, resource) when { resource.address has city };".parse()?;
    let partial =
        Authorizer::new().is_authorized_partial(&request(), &partial_path, &Entities::empty());
    assert_eq!(
        lift_authorization::<Customer>(&partial).unwrap_err(),
        CedarLiftRefusal::UnsupportedExpression
    );
    Ok(())
}
