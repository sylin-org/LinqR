use linqr::prelude::*;
use linqr::ir::{CaptureError, EvalError};

#[derive(Queryable, Debug, PartialEq, PartialOrd, Copy, Clone)]
#[repr(i32)]
enum Priority { Low = 20, High = 10 }

#[derive(Queryable)]
struct Case { id: i64, p: Priority, other: Priority }

#[test]
fn enum_rank_belongs_to_the_column() {
    let rows = vec![
        Case { id: 1, p: Priority::Low, other: Priority::High },
        Case { id: 2, p: Priority::High, other: Priority::Low },
    ];
    let plain = Case::filter(|r| r.p > Priority::Low);
    let explicit = Case::filter(q!(|r| r.p > Priority::Low));
    for f in [plain, explicit, Case::filter(|r| Priority::Low < r.p),
              Case::filter(|r| r.p > r.other), Case::filter(q!(|r| matches!(r.p, Priority::High)))] {
        assert_eq!(rows.apply(&f).select(|r| r.id).all().run().unwrap(), [2]);
    }
}

#[derive(Queryable)]
struct Row { id: i64, x: i64, y: i64 }

#[test]
fn masks_cannot_open_a_refused_plan_even_on_empty_input() {
    let f = Row::filter(|r| (0..65).filter(|_| r.id >= 0).count() >= 2);
    assert!(matches!(f.selection_masks(&[]), Err(linqr::query::PlanAlgebraError::Capture(CaptureError::DecisionsPerProbe))));
}

#[test]
fn order_is_observable_by_a_later_checked_operation() {
    let rows = vec![Row { id: 2, x: 1, y: 0 }, Row { id: 1, x: i64::MAX, y: 1 }];
    for plan in [
        Row::plan().order_by(|r| r.id).order_by(|r| r.x / r.y + 1),
        Row::plan().order_by(|r| r.id).query(|r| r.x / r.y + 1 > 0),
    ] {
        assert_eq!(rows.apply(&plan).count().run(), Err(EvalError::ArithmeticOverflow));
        assert_eq!(rows.apply(&plan).exists().run(), Err(EvalError::ArithmeticOverflow));
    }
}

#[test]
fn scoped_patterns_leave_an_unrelated_receiver_on_native_rust() {
    enum Status { Ready, Blocked }
    struct Item { status: Status }
    struct Queue;
    impl Queue {
        fn query(&self, accept: fn(&Item) -> bool) -> bool {
            accept(&Item { status: Status::Ready }) && !accept(&Item { status: Status::Blocked })
        }
    }
    let queue: Queue = Queue;
    let accepted = queue.query(|item| matches!(item.status, Status::Ready));
    assert!(accepted);
}

#[test]
fn a_decision_does_not_depend_on_the_block_containing_the_next_error() {
    for bad in [1, 2, 62, 63, 64, 65, 127, 128, 129] {
        let mut rows: Vec<_> = (0..131).map(|id| Row { id, x: 1, y: 1 }).collect();
        rows[bad].y = 0;
        for checked in [Row::filter(|r| r.x / r.y > 0), Row::filter(q!(|r| r.x / r.y > 0))] {
            let scoped = rows.scoped_filter(&checked);
            let demand = Row::plan().query(|r| r.id >= 0);
            assert_eq!(rows.apply(&checked).exists().run(), Ok(true));
            assert_eq!((&scoped).apply(&demand).exists().run(), Ok(true));
            assert_eq!((&scoped).apply(&demand).take(0).count().run(), Ok(0));
            assert_eq!((&scoped).apply(&demand).take(bad).sum(|r| r.x).run(), Ok(bad as i64));
            assert_eq!((&scoped).apply(&demand).at_least(bad + 1).run(), Err(EvalError::DivisionByZero));
            assert_eq!(rows.apply(&checked).count().run(), Err(EvalError::DivisionByZero));
            assert_eq!(rows.apply(&checked).skip(bad).exists().run(), Err(EvalError::DivisionByZero));
            assert_eq!(rows.apply(&checked).at_least(bad).run(), Ok(true));
        }
    }
}

#[test]
fn narrowing_an_owned_collection_moves_non_clone_rows() {
    let rows = vec![Row { id: 1, x: 0, y: 1 }, Row { id: 2, x: 1, y: 1 }];
    let selected = rows.into_source().scoped(|r| r.id > 1).scoped(|r| r.x == r.y);
    assert_eq!(selected.select(|r| r.id).all().run().unwrap(), [2]);
}

#[test]
fn scope_and_page_share_one_demand() {
    let rows = vec![Row { id: 1, x: 2, y: 1 }, Row { id: 2, x: 1, y: 0 }];
    let scoped = rows.scoped(|r| r.x / r.y > 0);
    let ids = Row::plan().select(|r| r.id);
    let mut pages = (&scoped).apply(&ids).rows();
    assert_eq!(pages.pull_sync(1).unwrap(), Some(vec![1]));
    assert!(matches!(pages.pull_sync(1), Err(PageError::Source(EvalError::DivisionByZero))));
    drop(pages);
    assert_eq!((&scoped).apply(&ids).take(0).rows().pull_sync(1).unwrap(), None);
    assert_eq!(scoped.apply(&ids).take(1).rows().pull_sync(3).unwrap(), Some(vec![1]));
}

#[derive(Projection)]
struct Flags { high: bool, valid: bool }

fn refactored(rows: &Vec<Row>) {
    let flags = Row::plan().select(q!(|r| Flags { high: 9 / r.y > 0, valid: r.y != 0 }));
    let chained = rows.apply(&flags).query(q!(|f| f.valid && f.high));
    let projected = rows.apply(&flags);
    let named = projected.query(q!(|f| f.valid && f.high));
    assert_eq!(chained.plan().describe(), named.plan().describe());
    assert_eq!(chained.count().run(), Ok(1));
    assert_eq!(named.count().run(), Ok(1));
    let selected = rows.select(q!(|r| Flags { high: 9 / r.y > 0, valid: r.y != 0 }));
    let guarded = selected.query(q!(|f| f.valid && f.high));
    assert_eq!(guarded.count().run(), Ok(1));

    // The closure inside assert_eq! uses ordinary capture.
    assert_eq!(rows.apply(&flags).query(|f| f.valid && f.high).count().run(), Ok(1));
    assert_eq!(rows.apply(&flags).query(q!(|f| f.valid && f.high)).count().run(), Ok(1));
}

#[test]
fn locals_macros_and_saved_plans_preserve_native_guard_order() {
    let rows = vec![Row { id: 1, x: 1, y: 2 }, Row { id: 2, x: 1, y: 0 }];
    refactored(&rows);
    let flags = Row::plan().select(q!(|r| Flags { high: 9 / r.y > 0, valid: r.y != 0 }));
    let plain = Row::plan().select(|r| FlagsProj { high: 9 / r.y > 0, valid: r.y != 0 });
    let guard = Flags::plan().query(|f| f.valid && f.high);
    assert_eq!(guard.describe(), Flags::plan().query(q!(|f| f.valid && f.high)).describe());
    for projection in [plain, flags] {
        assert_eq!(rows.apply(&projection.clone().then(&guard)).count().run(), Ok(1));
        assert_eq!(rows.apply(&projection).query(|f| f.high && f.valid).count().run(), Err(EvalError::DivisionByZero));
        assert_eq!(rows.apply(&projection).query(q!(|f| f.valid && f.high)).count().run(), Ok(1));
        assert_eq!(rows.apply(&projection).query(q!(|f| f.high && f.valid)).count().run(), Err(EvalError::DivisionByZero));
        // A direct read may become checked when the projection is bound. Even
        // identical answers must observe it before dropping the row.
        for reject in [
            Flags::plan().query(|f| if f.high { false } else { false }),
            Flags::plan().query(q!(|f| if f.high { false } else { false })),
        ] {
            assert_eq!(rows.apply(&projection.clone().then(&reject)).count().run(), Err(EvalError::DivisionByZero));
        }
        // OR admits the zero row. Return just valid to isolate the guard from
        // evaluating high as a demanded output of the surviving row.
        for p in [projection.clone().query(|f| !f.valid || f.high),
                  projection.clone().query(q!(|f| !f.valid || f.high))] {
            assert_eq!(rows.apply(&p).select(|f| f.valid).all().run().unwrap(), [true, false]);
            assert_eq!(rows.apply(&p).count().run(), Err(EvalError::DivisionByZero));
        }
        assert_eq!(rows.apply(&projection).query(|f| f.high || !f.valid)
            .select(|f| f.valid).all().run(), Err(EvalError::DivisionByZero));
    }
}

#[test]
fn sibling_slots_do_not_inherit_each_others_decisions() {
    let rows = vec![Row { id: 1, x: i64::MAX, y: 0 }];
    for p in [Row::plan().select(|r| (r.x / r.y, r.x + 1 > 0)),
              Row::plan().select(q!(|r| (r.x / r.y, r.x + 1 > 0)))] {
        assert_eq!(rows.apply(&p).all().run(), Err(EvalError::DivisionByZero));
    }
    assert_eq!(rows.select(|r| (r.x + 1 > 0, r.x / r.y)).all().run(), Err(EvalError::ArithmeticOverflow));
}

#[test]
fn scopes_observe_the_same_barriers_and_zero_demand_as_explicit_stages() {
    let rows = vec![Row { id: 1, x: 1, y: 1 }, Row { id: 2, x: 1, y: 0 }];
    for f in [Row::filter(|r| r.x / r.y > 0), Row::filter(q!(|r| r.x / r.y > 0))] {
        let scoped = rows.scoped_filter(&f);
        assert_eq!((&scoped).exists().run(), Ok(true));
        assert_eq!((&scoped).take(1).order_by(|r| r.id).exists().run(), Ok(true));
        assert_eq!((&scoped).order_by(|r| r.id).exists().run(), Err(EvalError::DivisionByZero));
        assert_eq!((&scoped).order_by(|r| r.id).at_least(1).run(),
            rows.apply(&f).order_by(|r| r.id).at_least(1).run());
    }
    let bad = Row::filter(|r| (0..65).filter(|_| r.id >= 0).count() >= 2);
    let refused = EvalError::Capture(CaptureError::DecisionsPerProbe);
    for input in [&rows[..], &rows[..0]] {
        let scoped = input.scoped_filter(&bad);
        assert_eq!((&scoped).take(0).count().run(), Err(refused.clone()));
        assert_eq!((&scoped).at_least(0).run(), Err(refused.clone()));
        assert_eq!((&scoped).take(0).select(|r| r.id).all().run(), Err(refused.clone()));
        assert_eq!((&scoped).take(0).sum(|r| r.x).run(), Err(refused.clone()));
        assert_eq!(scoped.take(0).exists().run(), Err(refused.clone()));
    }
}
