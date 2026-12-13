use linqr::prelude::*;
use linqr_conformance::{arbitrary_row, GeneratedRow};
use linqr_jsondoc::{compile_cached_jsondoc, JsonDoc};
use linqr_mongodb::compile_cached_mongo;
use linqr_sqlite::{compile_cached_sqlite, Sqlite};
use linqr_store::{
    decode_rows, eval_fused_rows, eval_unfused_rows, lower_to_physical, PhysicalRequest,
    ProjectionShape, SyncDriver, TerminalDemand,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, FileFailurePersistence};
use std::sync::Arc;

#[derive(Queryable)]
enum Rating {
    Low,
    High,
}

#[derive(Queryable)]
struct Details {
    rating: Rating,
    marker: char,
    retries: u8,
    content: Vec<u8>,
    ratio: f32,
    since: linqr::Timestamp,
    on: linqr::Date,
    token: linqr::Uuid,
    active: bool,
}

#[derive(Queryable)]
struct Sample {
    id: u64,
    quantity: Option<i8>,
    details: Details,
}

fn ids(rows: &[Sample]) -> Vec<u64> {
    rows.iter().map(|r| r.id).collect()
}

#[test]
fn membership_reuses_one_template_and_rebinds_each_list() {
    let plans = [vec![], vec![1, 4, 9], (0..200).collect()].map(|values| {
        let plan = Sample::plan().query(q!(|p| p.id.is_in(&values)));
        let probed = Sample::plan().query(|p| p.id.is_in(&values));
        let demand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
        let (template, params) = lower_to_physical(None, &plan, demand.clone()).unwrap();
        assert!(template == lower_to_physical(None, &probed, demand).unwrap().0);
        assert_eq!(
            params,
            vec![Scalar::List(values.into_iter().map(Scalar::U64).collect())]
        );
        (template, params)
    });
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    use proptest::strategy::ValueTree;
    let rows: Vec<_> = [0, 1, 4, 9, 199, 200]
        .into_iter()
        .map(|id| {
            let GeneratedRow(mut row) = arbitrary_row::<Sample>()
                .new_tree(&mut runner)
                .unwrap()
                .current();
            row.id = id;
            row
        })
        .collect();
    let sqlite_db = Sqlite::in_memory().unwrap();
    let sql_table = sqlite_db.create_table::<Sample>().unwrap();
    sqlite_db.insert(&rows).unwrap();
    let json_db = JsonDoc::new();
    json_db.replace(&rows).unwrap();
    let json_coll = json_db.collection::<Sample>();

    let (sqlite_artifact, _) = compile_cached_sqlite(&plans[0].0).unwrap();
    let (json_artifact, _) = compile_cached_jsondoc(&plans[0].0).unwrap();
    let (mongo_artifact, _) = compile_cached_mongo(&plans[0].0).unwrap();
    for ((template, params), expected) in
        plans.iter().zip([&[][..], &[1, 4, 9], &[0, 1, 4, 9, 199]])
    {
        assert!(template == &plans[0].0);
        let (cached_sqlite, sqlite_hit) = compile_cached_sqlite(template).unwrap();
        let (cached_json, json_hit) = compile_cached_jsondoc(template).unwrap();
        let (cached_mongo, mongo_hit) = compile_cached_mongo(template).unwrap();
        assert!(sqlite_hit && Arc::ptr_eq(&sqlite_artifact, &cached_sqlite));
        assert!(json_hit && Arc::ptr_eq(&json_artifact, &cached_json));
        assert!(mongo_hit && Arc::ptr_eq(&mongo_artifact, &cached_mongo));
        let pipeline = cached_mongo.bind(params).unwrap();
        let bound = pipeline[0]
            .get_document("$match")
            .unwrap()
            .get_document("id")
            .unwrap()
            .get_array("$in")
            .unwrap();
        let Scalar::List(values) = &params[0] else {
            unreachable!()
        };
        assert_eq!(bound.len(), values.len());
        for (actual, value) in bound.iter().zip(values) {
            let Scalar::U64(value) = value else {
                unreachable!()
            };
            assert_eq!(actual.as_i64(), Some(*value as i64));
        }

        let sql_rels = [sql_table.name().to_owned()];
        let sql_raw = sqlite_db
            .driver()
            .query_rows_sync(PhysicalRequest {
                template: template.clone(),
                params: params.clone(),
                relations: &sql_rels,
                exact_output_total: false,
            })
            .unwrap();
        let mut sql_ids = ids(&decode_rows::<Sample>(sql_raw).unwrap());

        let json_rels = [json_coll.name().to_owned()];
        let json_raw = json_db
            .driver()
            .query_rows_sync(PhysicalRequest {
                template: template.clone(),
                params: params.clone(),
                relations: &json_rels,
                exact_output_total: false,
            })
            .unwrap();
        let mut json_ids = ids(&decode_rows::<Sample>(json_raw).unwrap());

        sql_ids.sort_unstable();
        json_ids.sort_unstable();
        assert_eq!(sql_ids, expected);
        assert_eq!(json_ids, expected);
    }
}

proptest! {
    #![proptest_config(Config {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..Config::default()
    })]

    #[test]
    fn nullable_membership_matches_rust_and_each_oracle(
        seed in prop::collection::vec(arbitrary_row::<Sample>(), 0..8),
        values in prop::collection::vec(prop::option::of(0..=127i8), 0..8),
        negate in any::<bool>(),
    ) {
        let rows: Vec<_> = seed.into_iter().enumerate().map(|(i, GeneratedRow(mut row))| {
            row.id = i as u64;
            row
        }).collect();
        let expected: Vec<_> = rows.iter()
            .filter(|row| values.contains(&row.quantity) != negate).map(|row| row.id).collect();
        let sqlite_db = Sqlite::in_memory().unwrap();
        let sql_table = sqlite_db.create_table::<Sample>().unwrap();
        sqlite_db.insert(&rows).unwrap();
        let json_db = JsonDoc::new();
        json_db.replace(&rows).unwrap();
        let json_coll = json_db.collection::<Sample>();

        let probed = Sample::plan().query(|p| p.quantity.is_in(&values) != negate);
        let explicit = Sample::plan().query(q!(|p| p.quantity.is_in(&values) != negate));
        for plan in [probed, explicit] {
            let plan = plan.order_by(|p| p.id);
            let (tpl, params) = lower_to_physical(None, &plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();
            prop_assert_eq!(ids(&eval_unfused_rows(None, &plan, &rows).unwrap()), &expected[..]);
            prop_assert_eq!(ids(&eval_fused_rows(&tpl, &params, &rows).unwrap()), &expected[..]);
            prop_assert_eq!(ids(&(&sql_table).apply(&plan).all().run().unwrap()), &expected[..]);
            prop_assert_eq!(ids(&(&json_coll).apply(&plan).all().run().unwrap()), &expected[..]);
        }
    }
}
