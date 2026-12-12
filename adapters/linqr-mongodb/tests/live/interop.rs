use super::{database, Scratch};
use linqr::prelude::*;
use linqr_mongodb::{
    live, to_document, AsyncMongoCollection, MongoArtifact, MongoCollection, MongoCompiler,
    MongoRefusal,
};
use linqr_storage::{
    lower_to_physical, PlanCompiler, ProjectionShape, StorageError, TerminalDemand,
};
use mongodb::bson::{doc, Document};
use mongodb::error::{ErrorKind, WriteFailure};
use mongodb::options::{Collation, CollationStrength};

#[derive(Queryable)]
struct Record {
    id: i64,
    tenant: String,
    quantity: i64,
    minimum: i64,
    tag: Option<String>,
}

fn record(id: i64, tenant: &str, quantity: i64, tag: Option<&str>) -> Record {
    Record {
        id,
        tenant: tenant.into(),
        quantity,
        minimum: 3,
        tag: tag.map(str::to_owned),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn driver_executes_a_bound_pipeline_inside_the_callers_session() {
    let Some(uri) = live::discover_uri() else {
        eprintln!("SKIPPED: MongoDB is unavailable");
        return;
    };
    let client = mongodb::Client::with_uri_str(uri).await.unwrap();
    let db = client.database(&format!("linqr_test_{}", std::process::id()));
    let coll = db.collection::<Document>("bound_session");
    let rows = [
        record(1, "A", 8, None),
        record(2, "A", 4, None),
        record(3, "A", 2, None),
    ];
    coll.insert_many(rows.iter().map(|row| to_document(row).unwrap()))
        .await
        .unwrap();

    let hello = db.run_command(doc! { "hello": 1 }).await.unwrap();
    let supports_transactions =
        hello.contains_key("setName") || hello.get_str("msg") == Ok("isdbgrid");
    let mut session = client.start_session().await.unwrap();
    if supports_transactions {
        session.start_transaction().await.unwrap();
    }
    let plan = Record::plan()
        .order_by(|p| p.quantity)
        .take(2)
        .query(|p| p.quantity >= 3);
    let (template, params) = lower_to_physical(
        None,
        &plan,
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    ).unwrap();
    let pipeline = MongoCompiler::compile(&template)
        .unwrap()
        .bind(&params)
        .unwrap();
    let mut cursor = coll
        .aggregate(pipeline)
        .session(&mut session)
        .await
        .unwrap();
    assert_eq!(
        cursor
            .next(&mut session)
            .await
            .unwrap()
            .unwrap()
            .get_i64("id")
            .unwrap(),
        2
    );
    assert!(cursor.next(&mut session).await.is_none());
    if supports_transactions {
        session.commit_transaction().await.unwrap();
    }
    coll.drop().await.unwrap();
}

#[test]
fn the_server_validator_agrees_with_the_filter_and_its_complement() {
    let Some(db) = database() else { return };
    let compliant = Record::plan()
        .query(q!(|p| p.quantity >= p.minimum))
        .query(|p| p.tag != Some("blocked"));
    let violating = compliant.try_not().unwrap();
    let validator = MongoArtifact::validator(&compliant).unwrap();
    assert!(format!("{validator:?}").contains("\"$expr\""));
    db.create_collection("filter_validator")
        .validator(validator)
        .run()
        .unwrap();
    let coll = db.collection::<Document>("filter_validator");

    let rows = [
        record(1, "A", 3, None),
        record(2, "A", 2, None),
        record(3, "A", 5, Some("blocked")),
        record(4, "A", 8, Some("other")),
    ];
    let anomaly_ids: Vec<i64> = rows.apply(&violating).select(|p| p.id).to_vec().unwrap();
    assert_eq!(anomaly_ids, [2, 3]);
    for row in &rows {
        let mut document = to_document(row).unwrap();
        if row.id == 1 {
            document.remove("tag");
        }
        let inserted = coll.insert_one(document).run();
        if anomaly_ids.contains(&row.id) {
            let error = inserted.unwrap_err();
            assert!(
                matches!(
                    error.kind.as_ref(),
                    ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 121
                ),
                "{error}"
            );
        } else {
            inserted.unwrap();
        }
    }
    assert_eq!(coll.count_documents(doc! {}).run().unwrap(), 2);
    coll.drop().run().unwrap();
}

fn visible_to(tenant: &str) -> Plan<Record> {
    Record::plan().query(|p| p.tenant == tenant)
}

#[test]
fn a_saved_scope_is_sealed_and_checked_batches_reject_before_writing() {
    let Some(db) = database() else { return };
    let collation = Collation::builder()
        .locale("en")
        .strength(CollationStrength::Secondary)
        .build();
    db.create_collection("saved_scope")
        .collation(collation)
        .run()
        .unwrap();
    let raw = db.collection::<Document>("saved_scope");
    let all = MongoCollection::<Record>::new(raw.clone());
    let rows = [
        record(1, "A", 8, None),
        record(2, "a", 4, None),
        record(3, "A", 2, None),
    ];
    all.insert_ordered(&rows).unwrap();

    let visibility = visible_to("A");
    let scope = all.scoped_plan(&visibility).unwrap();
    let expected: Vec<i64> = rows
        .apply(&visibility)
        .order_by(|p| p.quantity)
        .take(2)
        .select(|p| p.id)
        .to_vec()
        .unwrap();
    let selected: Vec<i64> = scope
        .order_by(|p| p.quantity)
        .take(2)
        .select(|p| p.id)
        .to_vec()
        .unwrap();
    assert_eq!(selected, expected);
    assert!(!scope.query(|p| p.tenant == "a").exists().unwrap());
    assert_eq!(
        scope
            .summarize(|g| (g.count(), g.sum(|p| p.quantity)))
            .unwrap(),
        (2, 10)
    );

    let error = scope
        .insert_ordered_checked(&[record(4, "A", 1, None), record(5, "a", 6, None)])
        .unwrap_err();
    assert!(matches!(error, StorageError::Value(_)));
    assert_eq!(
        error.reason::<MongoRefusal>(),
        Some(&MongoRefusal::ScopeViolation { row_index: 1 })
    );
    assert_eq!(raw.count_documents(doc! {}).run().unwrap(), 3);
    scope.insert_checked(&record(4, "A", 1, None)).unwrap();
    assert_eq!(raw.count_documents(doc! {}).run().unwrap(), 4);
    assert!(all.scoped_plan(&visibility.take(1)).is_err());
    raw.drop().run().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn native_async_scopes_check_writes_and_use_the_same_filter() {
    let Some(db) = database() else { return };
    let scratch = Scratch::seeded(db, &[record(1, "A", 8, None), record(2, "B", 7, None)]).unwrap();
    let client = mongodb::Client::with_uri_str(live::discover_uri().unwrap())
        .await
        .unwrap();
    let raw = client
        .database(db.name())
        .collection::<Document>(scratch.0.collection().name());
    let all = AsyncMongoCollection::<Record>::new(raw.clone());
    let scope = all.scoped_plan(&visible_to("A")).unwrap();
    let error = scope
        .insert_checked(&record(3, "B", 4, None))
        .await
        .unwrap_err();
    assert_eq!(
        error.reason::<MongoRefusal>(),
        Some(&MongoRefusal::ScopeViolation { row_index: 0 })
    );
    assert_eq!(raw.count_documents(doc! {}).await.unwrap(), 2);
    scope
        .insert_checked(&record(4, "A", 1, None))
        .await
        .unwrap();
    assert_eq!(
        scope
            .summarize(|g| (g.count(), g.sum(|p| p.quantity)))
            .await
            .unwrap(),
        (2, 9)
    );
}

#[test]
fn projected_joins_reject_a_third_collection_from_another_binding() {
    let Some(db) = database() else { return };
    let left_db = linqr_mongodb::MongoDatabase::new(db.clone());
    let other_db = linqr_mongodb::MongoDatabase::new(db.clone());
    let left = left_db.collection::<Record>("binding_left");
    let right = left_db.collection::<Record>("binding_right");
    let other = other_db.collection::<Record>("binding_other");

    let error = (&left)
        .join((&right).on(|a, b| a.id == b.id))
        .join((&other).on(|_, b, c| b.id == c.id))
        .select(|a, _, _| a.id)
        .count()
        .unwrap_err();
    assert!(matches!(error.reason::<MongoRefusal>(),
        Some(MongoRefusal::Operator(message)) if message.contains("different database bindings")));

    let uri = live::discover_uri().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let client = mongodb::Client::with_uri_str(uri).await.unwrap();
        let raw = client.database(db.name());
        let left_db = linqr_mongodb::AsyncMongoDatabase::new(raw.clone());
        let other_db = linqr_mongodb::AsyncMongoDatabase::new(raw);
        let left = left_db.collection::<Record>("binding_left");
        let right = left_db.collection::<Record>("binding_right");
        let other = other_db.collection::<Record>("binding_other");

        let error = (&left)
            .join((&right).on(|a, b| a.id == b.id))
            .join((&other).on(|_, b, c| b.id == c.id))
            .select(|a, _, _| a.id)
            .count()
            .await
            .unwrap_err();
        assert!(matches!(error.reason::<MongoRefusal>(),
            Some(MongoRefusal::Operator(message)) if message.contains("different database bindings")));
    });
}
