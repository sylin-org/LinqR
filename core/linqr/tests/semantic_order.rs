use linqr::ir::{CaptureError, EvalError};
use linqr::prelude::*;

#[derive(Queryable, Debug, PartialEq, PartialOrd, Copy, Clone)]
#[repr(i32)]
enum Priority {
    Low = 20,
    High = 10,
}

#[derive(Queryable)]
struct Case {
    id: i64,
    p: Priority,
    other: Priority,
}

#[test]
fn enum_rank_belongs_to_the_column() {
    let rows = vec![
        Case {
            id: 1,
            p: Priority::Low,
            other: Priority::High,
        },
        Case {
            id: 2,
            p: Priority::High,
            other: Priority::Low,
        },
    ];
    let plain = Case::rule(|r| r.p > Priority::Low);
    let explicit = Case::rule(q!(|r| r.p > Priority::Low));
    for f in [
        plain,
        explicit,
        Case::rule(|r| Priority::Low < r.p),
        Case::rule(|r| r.p > r.other),
        Case::rule(q!(|r| matches!(r.p, Priority::High))),
    ] {
        assert_eq!(rows.query(f.test()).select(|r| r.id).all().unwrap(), [2]);
    }
}

#[derive(Queryable)]
struct Row {
    id: i64,
    x: i64,
    y: i64,
}

#[test]
fn masks_cannot_open_a_refused_plan_even_on_empty_input() {
    let f = Row::rule(|r| (0..65).filter(|_| r.id >= 0).count() >= 2);
    assert!(matches!(
        f.selection_masks(&[]),
        Err(linqr::query::PlanAlgebraError::Capture(
            CaptureError::DecisionsPerProbe
        ))
    ));
}

#[cfg(all(feature = "policy", feature = "guard"))]
#[test]
fn a_refused_combination_never_becomes_an_unrestricted_scope() {
    use linqr::guard::GuardedError;

    // Each declaration fits. Each distinct bound contributes a parameter
    // and a comparison, sharing one field in the combined rule.
    let mut policy = Policy::<Row>::new();
    for n in 0..linqr::ir::MAX_ARENA_NODES / 2 {
        policy = policy
            .must(n.to_string(), "Minimum", |r| r.x >= n as i64)
            .unwrap();
    }
    let rows = [Row {
        id: 1,
        x: i64::MAX,
        y: 1,
    }];
    assert!(policy.validate(&rows[0]).is_ok());
    let required = policy.passing();
    assert_eq!(required.capture_error(), Some(CaptureError::ArenaNodes));
    let permit = Permit::from(required);
    let count = Row::plan().count();
    let checked = count.under(&permit).unwrap();
    for source in [&rows[..], &rows[..0]] {
        assert!(matches!(
            source.ask(&checked),
            Err(GuardedError::Source(EvalError::Capture(
                CaptureError::ArenaNodes
            )))
        ));
        assert!(matches!(
            source
                .under(&permit)
                .under(&Permit::<Row>::unrestricted())
                .count(),
            Err(GuardedError::Source(EvalError::Capture(
                CaptureError::ArenaNodes
            )))
        ));
    }
}

#[test]
fn order_is_observable_by_a_later_checked_operation() {
    let rows = vec![
        Row { id: 2, x: 1, y: 0 },
        Row {
            id: 1,
            x: i64::MAX,
            y: 1,
        },
    ];
    for plan in [
        Row::plan().order_by(|r| r.id).order_by(|r| r.x / r.y + 1),
        Row::plan().order_by(|r| r.id).query(|r| r.x / r.y + 1 > 0),
    ] {
        assert_eq!(plan.on(&rows).count(), Err(EvalError::ArithmeticOverflow));
        assert_eq!(plan.on(&rows).exists(), Err(EvalError::ArithmeticOverflow));
    }
}

#[test]
fn scoped_patterns_leave_an_unrelated_receiver_on_native_rust() {
    enum Status {
        Ready,
        Blocked,
    }
    struct Item {
        status: Status,
    }
    struct Queue;
    impl Queue {
        fn query(&self, accept: fn(&Item) -> bool) -> bool {
            accept(&Item {
                status: Status::Ready,
            }) && !accept(&Item {
                status: Status::Blocked,
            })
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
        for checked in [
            Row::rule(|r| r.x / r.y > 0),
            Row::rule(q!(|r| r.x / r.y > 0)),
        ] {
            let mut masks = checked.selection_masks(&rows).unwrap();
            assert_eq!(masks.next(), Some((0, Ok(1))));
            assert_eq!(
                masks.nth(bad - 1),
                Some((bad, Err(EvalError::DivisionByZero)))
            );
            let scoped = rows.under(&checked);
            let demand = Row::plan().query(|r| r.id >= 0);
            assert_eq!(rows.query(checked.test()).exists(), Ok(true));
            assert_eq!(demand.on(&scoped).exists(), Ok(true));
            assert_eq!(demand.on(&scoped).take(0).count(), Ok(0));
            assert_eq!(demand.on(&scoped).take(bad).sum(|r| r.x), Ok(bad as i64));
            assert_eq!(
                demand.on(&scoped).at_least(bad + 1),
                Err(EvalError::DivisionByZero)
            );
            assert_eq!(
                rows.query(checked.test()).count(),
                Err(EvalError::DivisionByZero)
            );
            assert_eq!(
                rows.query(checked.test()).skip(bad).exists(),
                Err(EvalError::DivisionByZero)
            );
            assert_eq!(rows.query(checked.test()).at_least(bad), Ok(true));
        }
    }
}

#[test]
fn narrowing_an_owned_collection_moves_non_clone_rows() {
    let rows = vec![Row { id: 1, x: 0, y: 1 }, Row { id: 2, x: 1, y: 1 }];
    let selected = rows
        .into_source()
        .scoped(|r| r.id > 1)
        .scoped(|r| r.x == r.y);
    assert_eq!(selected.select(|r| r.id).all().unwrap(), [2]);
}

#[test]
fn scope_and_page_share_one_demand() {
    let rows = vec![Row { id: 1, x: 2, y: 1 }, Row { id: 2, x: 1, y: 0 }];
    let scoped = rows.scoped(|r| r.x / r.y > 0);
    let ids = Row::plan().select(|r| r.id);
    let mut pages = ids.on(&scoped).stream();
    assert_eq!(pages.pull(1).unwrap(), Some(vec![1]));
    assert!(matches!(
        pages.pull(1),
        Err(PageError::Source(EvalError::DivisionByZero))
    ));
    drop(pages);
    assert_eq!(ids.on(&scoped).take(0).stream().pull(1).unwrap(), None);
    assert_eq!(
        ids.on(&scoped).take(1).stream().pull(3).unwrap(),
        Some(vec![1])
    );
}

#[derive(Projection)]
struct Flags {
    high: bool,
    valid: bool,
}

fn refactored(rows: &Vec<Row>) {
    let flags = Row::plan().select(q!(|r| Flags {
        high: 9 / r.y > 0,
        valid: r.y != 0
    }));
    let chained = flags.on(rows).query(q!(|f| f.valid && f.high));
    let projected = flags.on(rows);
    let named = projected.query(q!(|f| f.valid && f.high));
    assert_eq!(chained.plan().describe(), named.plan().describe());
    assert_eq!(chained.count(), Ok(1));
    assert_eq!(named.count(), Ok(1));
    let selected = rows.select(q!(|r| Flags {
        high: 9 / r.y > 0,
        valid: r.y != 0
    }));
    let guarded = selected.query(q!(|f| f.valid && f.high));
    assert_eq!(guarded.count(), Ok(1));

    // The closure inside assert_eq! uses ordinary capture.
    assert_eq!(flags.on(rows).query(|f| f.valid && f.high).count(), Ok(1));
    assert_eq!(
        flags.on(rows).query(q!(|f| f.valid && f.high)).count(),
        Ok(1)
    );
}

#[test]
fn locals_macros_and_saved_plans_preserve_native_guard_order() {
    let rows = vec![Row { id: 1, x: 1, y: 2 }, Row { id: 2, x: 1, y: 0 }];
    refactored(&rows);
    let flags = Row::plan().select(q!(|r| Flags {
        high: 9 / r.y > 0,
        valid: r.y != 0
    }));
    let plain = Row::plan().select(|r| FlagsProj {
        high: 9 / r.y > 0,
        valid: r.y != 0,
    });
    let guard = Flags::plan().query(|f| f.valid && f.high);
    assert_eq!(
        guard.describe(),
        Flags::plan().query(q!(|f| f.valid && f.high)).describe()
    );
    for projection in [plain, flags] {
        assert_eq!(projection.then(&guard).on(&rows).count(), Ok(1));
        assert_eq!(
            projection.on(&rows).query(|f| f.high && f.valid).count(),
            Err(EvalError::DivisionByZero)
        );
        assert_eq!(
            projection
                .on(&rows)
                .query(q!(|f| f.valid && f.high))
                .count(),
            Ok(1)
        );
        assert_eq!(
            projection
                .on(&rows)
                .query(q!(|f| f.high && f.valid))
                .count(),
            Err(EvalError::DivisionByZero)
        );
        // A direct read may become checked when the projection is bound. Even
        // identical answers must observe it before dropping the row.
        #[allow(clippy::if_same_then_else, clippy::needless_bool)]
        for reject in [
            Flags::plan().query(|f| if f.high { false } else { false }),
            Flags::plan().query(q!(|f| if f.high { false } else { false })),
        ] {
            assert_eq!(
                projection.then(&reject).on(&rows).count(),
                Err(EvalError::DivisionByZero)
            );
        }
        // OR admits the zero row. Return just valid to isolate the guard from
        // evaluating high as a demanded output of the surviving row.
        for p in [
            projection.query(|f| !f.valid || f.high),
            projection.query(q!(|f| !f.valid || f.high)),
        ] {
            assert_eq!(
                p.on(&rows).select(|f| f.valid).all().unwrap(),
                [true, false]
            );
            assert_eq!(p.on(&rows).count(), Err(EvalError::DivisionByZero));
        }
        assert_eq!(
            projection
                .on(&rows)
                .query(|f| f.high || !f.valid)
                .select(|f| f.valid)
                .all(),
            Err(EvalError::DivisionByZero)
        );
    }
}

#[test]
fn sibling_slots_do_not_inherit_each_others_decisions() {
    let rows = vec![Row {
        id: 1,
        x: i64::MAX,
        y: 0,
    }];
    for p in [
        Row::plan().select(|r| (r.x / r.y, r.x + 1 > 0)),
        Row::plan().select(q!(|r| (r.x / r.y, r.x + 1 > 0))),
    ] {
        assert_eq!(p.on(&rows).all(), Err(EvalError::DivisionByZero));
    }
    assert_eq!(
        rows.select(|r| (r.x + 1 > 0, r.x / r.y)).all(),
        Err(EvalError::ArithmeticOverflow)
    );
}

#[test]
fn scopes_observe_the_same_barriers_and_zero_demand_as_explicit_stages() {
    let rows = vec![Row { id: 1, x: 1, y: 1 }, Row { id: 2, x: 1, y: 0 }];
    for f in [
        Row::rule(|r| r.x / r.y > 0),
        Row::rule(q!(|r| r.x / r.y > 0)),
    ] {
        let scoped = rows.under(&f);
        assert_eq!((&scoped).exists(), Ok(true));
        assert_eq!((&scoped).take(1).order_by(|r| r.id).exists(), Ok(true));
        assert_eq!(
            (&scoped).order_by(|r| r.id).exists(),
            Err(EvalError::DivisionByZero)
        );
        assert_eq!(
            (&scoped).order_by(|r| r.id).at_least(1),
            rows.query(f.test()).order_by(|r| r.id).at_least(1)
        );
    }
    let bad = Row::rule(|r| (0..65).filter(|_| r.id >= 0).count() >= 2);
    let refused = EvalError::Capture(CaptureError::DecisionsPerProbe);
    for input in [&rows[..], &rows[..0]] {
        let scoped = input.under(&bad);
        assert_eq!((&scoped).take(0).count(), Err(refused.clone()));
        assert_eq!((&scoped).at_least(0), Err(refused.clone()));
        assert_eq!(
            (&scoped).take(0).select(|r| r.id).all(),
            Err(refused.clone())
        );
        assert_eq!((&scoped).take(0).sum(|r| r.x), Err(refused.clone()));
        assert_eq!(scoped.take(0).exists(), Err(refused.clone()));
    }
}
