use linqr::ir::{CmpOp, ExprNode, FieldId};
use linqr::prelude::*;
use linqr_conformance::{arbitrary_row, GeneratedRow};
use linqr_jsondoc::JsonDoc;
use linqr_mongodb::live;
use linqr_sqlite::Sqlite;
use linqr_store::{
    eval_fused_rows, eval_unfused_rows, lower_to_physical, ProjectionShape, TerminalDemand,
};
use mongodb::sync::Database;
use proptest::prelude::*;
use proptest::test_runner::{Config, FileFailurePersistence, TestCaseError, TestRunner};

#[derive(Queryable)]
struct Entry {
    id: u64,
    quantity: Option<i64>,
    ceiling: Option<i64>,
    amount: i64,
    active: bool,
}

#[derive(Debug)]
struct Case {
    seed: Vec<GeneratedRow<Entry>>,
    cmp: CmpOp,
    lo: i64,
    hi: i64,
    blocked: Vec<Option<i64>>,
}

fn cases() -> impl Strategy<Value = Case> {
    (
        prop::collection::vec(arbitrary_row::<Entry>(), 1..12),
        prop::sample::select(vec![
            CmpOp::Eq,
            CmpOp::Ne,
            CmpOp::Lt,
            CmpOp::Le,
            CmpOp::Gt,
            CmpOp::Ge,
        ]),
        0..=127i64,
        0..=127i64,
        prop::collection::vec(prop::option::of(0..=127i64), 0..5),
    )
        .prop_map(|(seed, cmp, lo, hi, blocked)| Case {
            seed,
            cmp,
            lo,
            hi,
            blocked,
        })
}

fn presence_comparison(op: CmpOp, row: &Entry) -> bool {
    let (Some(lhs), Some(rhs)) = (row.quantity, row.ceiling) else {
        return false;
    };
    match op {
        CmpOp::Eq => lhs == rhs,
        CmpOp::Ne => lhs != rhs,
        CmpOp::Lt => lhs < rhs,
        CmpOp::Le => lhs <= rhs,
        CmpOp::Gt => lhs > rhs,
        CmpOp::Ge => lhs >= rhs,
    }
}

fn ids(rows: &[Entry]) -> Vec<u64> {
    rows.iter().map(|row| row.id).collect()
}

fn check_case(case: Case, mongo: Option<&Database>) -> Result<(), TestCaseError> {
    let Case {
        seed,
        cmp,
        lo,
        hi,
        blocked,
    } = case;
    let rows: Vec<_> = seed
        .into_iter()
        .enumerate()
        .map(|(i, GeneratedRow(mut row))| {
            row.id = i as u64;
            row
        })
        .collect();
    let sqlite_db = Sqlite::in_memory().unwrap();
    let sqlite_table = sqlite_db.create_table::<Entry>().unwrap();
    sqlite_db.insert(&rows).unwrap();
    let json_db = JsonDoc::new();
    json_db.replace(&rows).unwrap();
    let json_coll = json_db.collection::<Entry>();
    let mongo = mongo.map(|db| live::Scratch::seeded(db, &rows).unwrap());

    let quantity = FieldId(1);
    let ceiling = FieldId(2);
    assert_eq!(Entry::schema().col(quantity).path, ["quantity"]);
    assert_eq!(Entry::schema().col(ceiling).path, ["ceiling"]);
    let left = Plan::<Entry>::try_filter_expr(|arena| {
        let lhs = arena.intern(ExprNode::Field(quantity));
        let rhs = arena.intern(ExprNode::Field(ceiling));
        arena.intern(ExprNode::Cmp(cmp, lhs, rhs))
    })
    .unwrap();
    let right = Entry::plan().query(q!(|p| {
        p.active && p.amount.between(lo, hi) && !p.quantity.is_in(&blocked)
    }));
    let right_probed = Entry::plan()
        .query(|p| p.active && p.amount.between(lo, hi) && !p.quantity.is_in(&blocked));

    let where_ids = |accept: fn(bool, bool) -> bool| {
        rows.iter()
            .filter(|row| {
                let l = presence_comparison(cmp, row);
                let r = row.active
                    && (lo..=hi).contains(&row.amount)
                    && !blocked.contains(&row.quantity);
                accept(l, r)
            })
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    let lhs = where_ids(|l, _| l);
    let not_lhs = where_ids(|l, _| !l);
    let rhs = where_ids(|_, r| r);
    let neither = where_ids(|l, r| !(l || r));
    let not_both = where_ids(|l, r| !(l && r));
    let not_left = left.clone().not();
    let not_right = right.clone().not();
    for (name, plan, expected) in [
        ("nullable comparison", left.clone(), &lhs),
        ("nullable complement", not_left.clone(), &not_lhs),
        ("double complement", not_left.clone().not(), &lhs),
        ("explicit membership and range", right.clone(), &rhs),
        ("probed membership and range", right_probed, &rhs),
        (
            "negated disjunction",
            left.clone().or_plan(&right).not(),
            &neither,
        ),
        (
            "conjoined complements",
            not_left.clone().then(&not_right),
            &neither,
        ),
        ("negated conjunction", left.then(&right).not(), &not_both),
        (
            "disjoined complements",
            not_left.or_plan(&not_right),
            &not_both,
        ),
    ] {
        let plan = plan.order_by(|p| p.id);
        let (tpl, params) = lower_to_physical(
            None,
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )
        .unwrap();
        let vec_rows: Vec<Entry> = rows
            .apply(&plan)
            .all()
            .run()
            .unwrap()
            .into_iter()
            .map(|r| Entry {
                id: r.id,
                quantity: r.quantity,
                ceiling: r.ceiling,
                amount: r.amount,
                active: r.active,
            })
            .collect();
        for (engine, actual) in [
            ("Vec", vec_rows),
            ("unfused", eval_unfused_rows(None, &plan, &rows).unwrap()),
            ("fused", eval_fused_rows(&tpl, &params, &rows).unwrap()),
            ("SQLite", (&sqlite_table).apply(&plan).all().run().unwrap()),
            ("JSON documents", (&json_coll).apply(&plan).all().run().unwrap()),
        ] {
            prop_assert_eq!(ids(&actual), &expected[..], "{} on {}", name, engine);
        }
        if let Some(mongo) = &mongo {
            let actual = (&mongo.0).apply(&plan).all().run().unwrap();
            prop_assert_eq!(ids(&actual), &expected[..], "{} on MongoDB", name);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(Config {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..Config::default()
    })]

    #[test]
    fn nullable_complements_and_de_morgan_agree_across_local_engines(case in cases()) {
        check_case(case, None)?;
    }
}

#[test]
fn nullable_complements_and_de_morgan_agree_with_live_mongodb() {
    let Some(db) = live::database() else {
        return;
    };
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        ..Config::with_cases(24)
    });
    runner
        .run(&cases(), |case| check_case(case, Some(db)))
        .unwrap();
}
