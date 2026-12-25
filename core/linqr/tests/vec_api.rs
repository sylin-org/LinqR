use linqr::prelude::*;

#[derive(Queryable)]
enum Priority {
    Low,
    High,
}

#[derive(Queryable)]
struct Ticket {
    id: u64,
    owner: u64,
    open: bool,
    points: i64,
    estimate: Option<i64>,
    priority: Priority,
    title: String,
}

#[derive(Projection, Debug, PartialEq)]
struct Brief {
    id: u64,
    points: Points,
}

type Points = i64;

fn tickets() -> Vec<Ticket> {
    [
        (1, 9, true, 5),
        (2, 8, true, 7),
        (3, 9, true, 3),
        (4, 8, false, 9),
    ]
    .into_iter()
    .map(|(id, owner, open, points)| Ticket {
        id,
        owner,
        open,
        points,
        estimate: (id == 2).then_some(points),
        priority: if id == 3 {
            Priority::High
        } else {
            Priority::Low
        },
        title: id.to_string(),
    })
    .collect()
}

#[test]
fn explicit_helpers_keep_their_expression_ids_when_composed() {
    fn open(p: &ProxyOf<Ticket>) -> Pred {
        q!(Ticket => |t| t.open)(p)
    }
    fn different(p: &ProxyOf<Ticket>, limit: i64) -> Pred {
        q!(Ticket => |t| t.points != limit)(p)
    }
    fn below(p: &ProxyOf<Ticket>, limit: i64) -> Pred {
        q!(Ticket => |t| limit > t.points)(p)
    }
    let rows = tickets();
    for limit in [0, 4, 5, 6, 8, i64::MAX] {
        let expected: Vec<_> = rows
            .iter()
            .filter(|t| t.open && t.points < limit)
            .map(|t| t.id)
            .collect();
        let exclude = Ticket::plan().query(q!(|t| different(t, limit) && open(t)));
        assert_eq!(
            exclude.on(&rows).count().unwrap(),
            rows.iter().filter(|t| t.open && t.points != limit).count()
        );
        let saved = Ticket::plan().query(q!(|t| below(t, limit) && open(t)));
        let ids: Vec<u64> = saved.on(&rows).select(q!(|t| t.id)).collect().unwrap();
        assert_eq!(ids, expected);
        assert_eq!(
            rows.query(q!(|t| below(t, limit))).exists().unwrap(),
            rows.iter().any(|t| t.points < limit)
        );
    }
}

#[test]
fn explicit_nested_and_flat_fields_survive_composition() {
    #[derive(Queryable)]
    struct Estimate {
        value: i32,
    }
    #[derive(Queryable)]
    struct Job {
        open: bool,
        estimate: Estimate,
    }
    let rows = vec![
        Job {
            open: true,
            estimate: Estimate { value: 3 },
        },
        Job {
            open: false,
            estimate: Estimate { value: 9 },
        },
    ];
    let saved = Job::plan().query(q!(|j| j.estimate.value > 5));
    assert_eq!(saved.on(&rows).sum(q!(|j| j.estimate.value)), Ok(9));
    let projected: Vec<i32> = saved
        .on(&rows)
        .select(q!(|j| j.estimate.value))
        .collect()
        .unwrap();
    assert_eq!(projected, [9]);
    assert_eq!(projected.query(q!(|v| *v == 9)).count().unwrap(), 1);
    let pairs = vec![(5i64, 1u64), (7, u64::MAX)];
    assert_eq!(pairs.query(q!(|p| p.1 > 1)).sum(q!(|p| p.0)), Ok(7));
}

#[test]
fn saved_plan_shares_inspection_and_isolates_edits_and_scan_state() {
    let tickets = tickets();
    let points = Ticket::plan().query(q!(|t| t.points >= 5));
    // Cold copies can run entirely inline. Once an arena is requested,
    // subsequent bindings must share that inspection until an edit.
    let cold = points.on(&tickets);
    let arena = points.arena();
    assert_eq!(cold.count().unwrap(), 3);
    let first = points.on(&tickets);
    let second = points.on(&tickets);
    assert!(std::ptr::eq(first.plan().arena(), arena));
    assert!(std::ptr::eq(second.plan().arena(), arena));
    assert_eq!(first.count().unwrap(), 3);
    assert_eq!(second.count().unwrap(), 3);

    let window = points.order_by(|t| t.points).skip(1).take(1);
    assert_eq!(window.on(&tickets).select(|t| t.id).all().unwrap(), [2]);
    // Warm the shared recipe, then fork it and run several independent window cursors.
    assert_eq!(window.on(&tickets).count().unwrap(), 1);
    let none = window.query(|t| !t.open);
    assert!(!none.on(&tickets).exists().unwrap());
    std::thread::scope(|threads| {
        let readers: Vec<_> = (0..4)
            .map(|_| threads.spawn(|| window.on(&tickets).count().unwrap()))
            .collect();
        for reader in readers {
            assert_eq!(reader.join().unwrap(), 1);
        }
    });
    assert_eq!(points.on(&tickets).count().unwrap(), 3);
}

#[test]
fn unrelated_query_receives_the_original_closure() {
    struct Input(Ticket);
    impl Input {
        fn query(&self, test: impl Fn(&Ticket) -> bool) -> bool {
            test(&self.0)
        }
    }
    let input = Input(tickets().pop().unwrap());
    let limit = 10;
    let matched = input.query(|t| t.points < limit);
    assert!(matched);
}

#[test]
fn foreign_vec_extension_can_consume_its_row() {
    struct Invoice {
        units: i64,
        label: String,
    }
    trait Search {
        fn query(self, f: impl FnOnce(Invoice) -> bool) -> bool;
        fn sum(self, f: impl FnOnce(Invoice) -> String) -> String;
    }
    impl Search for Vec<Invoice> {
        fn query(mut self, f: impl FnOnce(Invoice) -> bool) -> bool {
            f(self.pop().unwrap())
        }
        fn sum(mut self, f: impl FnOnce(Invoice) -> String) -> String {
            f(self.pop().unwrap())
        }
    }
    let invoices: Vec<Invoice> = vec![Invoice {
        units: 3,
        label: "first".into(),
    }];
    assert!(invoices.query(|v| v.units >= 2));
    let bills: Vec<Invoice> = vec![Invoice {
        units: 0,
        label: "paid".into(),
    }];
    assert_eq!(bills.sum(|v| v.label), "paid");
}

#[test]
fn a_foreign_source_can_request_an_actual_linqr_proxy() {
    struct Report(String);
    impl LinqSource for Report {
        type Entity = Ticket;
        type Family = linqr::InMemory;
    }
    impl Report {
        fn query(self, check: impl FnOnce(&ProxyOf<Ticket>) -> bool) -> String {
            let proxy = Ticket::make_proxy(Default::default());
            assert!(!check(&proxy));
            self.0
        }
    }
    let report: Report = Report("kept".into());
    assert_eq!(report.query(|t| t.open), "kept");
}

#[test]
fn field_to_field_filter_and_product_read_the_current_row() {
    use linqr::ir::{ArithOp, ExprNode};
    #[derive(Queryable)]
    struct Line {
        a: i64,
        b: i64,
    }
    let lines = vec![
        Line { a: 2, b: 3 },
        Line { a: 4, b: 2 },
        Line { a: 3, b: 3 },
    ];
    assert_eq!(lines.query(|t| t.a >= t.b).sum(|t| t.a * t.b), Ok(17));
    assert_eq!(lines.query(|t| t.a >= t.b).sum(q!(|t| t.a * t.b)), Ok(17));
    assert_eq!(lines.sum(|t| t.a * t.b - t.a), Ok(14));

    let plain = Line::plan().select(|t| t.b * t.a);
    let explicit = Line::plan().select(q!(|t| t.b * t.a));
    for plan in [&plain, &explicit] {
        let arena = plan.arena();
        let ExprNode::Arith(ArithOp::Mul, left, right) = arena.node(plan.projections()[0]) else {
            panic!("expected a multiplication expression")
        };
        assert_eq!(arena.node(*left), &ExprNode::Field(Line::F_B));
        assert_eq!(arena.node(*right), &ExprNode::Field(Line::F_A));
        assert_eq!(plan.on(&lines).all().unwrap(), vec![6, 8, 9]);
    }
}

#[test]
fn field_products_and_the_running_total_are_checked() {
    let overflow = Err(EvalError::ArithmeticOverflow);
    for (lines, expected) in [
        (vec![], Ok(0)),
        (vec![(10i64, 2i64), (5, 3), (10, 2)], Ok(55)),
        (vec![(i64::MIN, -1)], overflow.clone()),
        (vec![(i64::MAX, 1), (1, 1)], overflow),
        (vec![(i64::MAX, 1), (1, 1), (-1, 1)], Ok(i64::MAX)),
        (vec![(i64::MAX, 1), (-1, 1), (1, 1)], Ok(i64::MAX)),
    ] {
        assert_eq!(lines.sum(|r| r.0 * r.1), expected);
        assert_eq!(lines.sum(q!(|r| r.0 * r.1)), expected);
    }
}

#[test]
fn destination_materializes_once_and_preserves_ownership() -> Result<(), EvalError> {
    let tickets = tickets();
    let open_tickets: Result<Vec<_>, _> = tickets.query(|t| t.open).all();
    let open_tickets = open_tickets?;
    let also_open = tickets.query(|t| t.open).all()?;
    assert_eq!(also_open.sum(|t| t.points)?, 15);
    let saved = tickets.query(|t| t.open);
    let from_saved = saved.all()?;
    assert!(std::ptr::eq(from_saved[0], open_tickets[0]));
    let points = open_tickets.sum(|t| t.points)?;
    assert_eq!(points, 15);
    assert!(std::ptr::eq(open_tickets[0], &tickets[0]));
    let native = [3, 2, 1];
    let ordinary: Vec<_> = native.into();
    assert_eq!(ordinary, native);
    let small = open_tickets.query(|t| t.points < 5).first()?.unwrap();
    assert!(std::ptr::eq(small, &tickets[2]));
    let open = tickets.query(|t| t.open);
    assert_eq!(open.sum(q!(|t| t.points))?, 15);
    let owned: Result<Vec<Ticket>, _> = tickets.query(|t| t.open).collect();
    let owned = owned?;
    assert_ne!(owned[0].title.as_ptr(), tickets[0].title.as_ptr());
    for (index, t) in tickets.query(|t| t.open).all()?.into_iter().enumerate() {
        assert!(std::ptr::eq(t, &tickets[index]));
    }
    let original = tickets[0].title.as_ptr();
    assert_eq!(
        tickets
            .into_source()
            .take(1)
            .first()?
            .unwrap()
            .title
            .as_ptr(),
        original
    );
    Ok(())
}

#[test]
fn a_vector_binding_requests_rows_and_a_scalar_terminal_scans_on_demand() -> Result<(), EvalError> {
    use linqr::collections::MemSource;
    use std::cell::Cell;

    struct Observed<'a> {
        rows: &'a [Ticket],
        buffers: Cell<usize>,
        scans: Cell<usize>,
    }
    impl LinqSource for &Observed<'_> {
        type Entity = Ticket;
        type Family = linqr::InMemory;
    }
    impl<'a> MemSource for &Observed<'a> {
        type Item = &'a Ticket;
        const ORDER: OrderState = OrderState::TotalOrder;
        fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
            self.buffers.set(self.buffers.get() + 1);
            Ok(self.rows.iter().collect())
        }
        fn try_for_each_item(
            self,
            visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
        ) -> Result<(), EvalError> {
            self.scans.set(self.scans.get() + 1);
            self.rows.iter().try_for_each(visit)
        }
    }

    let tickets = tickets();
    let source = Observed {
        rows: &tickets,
        buffers: Cell::new(0),
        scans: Cell::new(0),
    };
    let deferred = source.query(|t| t.open);
    assert_eq!((source.buffers.get(), source.scans.get()), (0, 0));
    let open: Result<Vec<_>, _> = source.query(|t| t.open).all();
    let open = open?;
    assert_eq!((source.buffers.get(), source.scans.get()), (0, 1));
    assert_eq!(open.sum(|t| t.points)?, 15);
    assert_eq!((source.buffers.get(), source.scans.get()), (0, 1));
    assert_eq!(deferred.sum(|t| t.points)?, 15);
    assert_eq!((source.buffers.get(), source.scans.get()), (0, 2));
    Ok(())
}

#[test]
fn projections_and_group_totals_are_query_inputs() {
    let tickets = tickets();
    let ranking: Vec<_> = tickets
        .query(|t| t.open)
        .group_by(|t| t.owner)
        .select(|g| (g.key(), g.count()))
        .order_by(|r| (r.1.desc(), r.0))
        .take(3)
        .collect()
        .unwrap();
    assert_eq!(ranking, [(9, 2), (8, 1)]);
    let groups = tickets
        .select(|t| t.owner)
        .group_by(|owner| *owner)
        .select(|g| (g.key(), g.count()))
        .all()
        .unwrap();
    assert_eq!(groups, [(9, 2), (8, 2)]);
    let pair_spec = <(u64, i64)>::plan().select(q!(|p| if p.0 == 8 { p.1 * 2 } else { p.1 }));
    let amounts = tickets
        .select(|t| (t.owner, t.points))
        .then(&pair_spec)
        .then(&i64::plan().query(|n| *n > 4))
        .all()
        .unwrap();
    assert_eq!(amounts, [5, 14, 18]);
    let guarded = tickets
        .query(|t| t.open)
        .select(|t| t.points)
        .query(|points| *points > 6)
        .all()
        .unwrap();
    assert_eq!(guarded, [7]);
    assert_eq!(
        tickets
            .select(|t| t.open)
            .query(|open| *open)
            .count()
            .unwrap(),
        3
    );
    assert_eq!(
        tickets
            .select(q!(|t| t.open))
            .query(q!(|open| *open))
            .count()
            .unwrap(),
        3
    );
    let numbers = vec![10i64, 30, 45];
    fn lowest(numbers: &[i64]) -> i64 {
        LinqSource::min(numbers, q!(|inner| *inner))
            .unwrap()
            .unwrap()
    }
    assert_eq!(
        numbers
            .query(q!(|n| *n > lowest(&numbers)))
            .count()
            .unwrap(),
        2
    );
    assert_eq!(numbers.query(|m| *m >= 30).count().unwrap(), 2);
    assert_eq!(numbers.query(q!(|m| *m >= 30)).count().unwrap(), 2);
    let plan = Ticket::plan()
        .select(q!(|t| Brief {
            points: t.points * 2,
            id: t.id
        }))
        .query(|b| b.points > 7)
        .order_by(q!(|b| b.points.desc()));
    let results: Vec<Brief> = plan.on(&tickets).collect().unwrap();
    assert_eq!(results.iter().map(|b| b.id).collect::<Vec<_>>(), [4, 2, 1]);
    let swapped = tickets.select(|t| (t.owner, t.id)).plan();
    let reapplied = swapped.on(&tickets).all().unwrap();
    assert_eq!(reapplied[0], (9, 1));
    let ids = swapped
        .on(&tickets)
        .query(q!(|pair| pair.0 == 8))
        .select(q!(|pair| pair.1))
        .all()
        .unwrap();
    assert_eq!(ids, [2, 4]);
    assert_eq!(
        tickets
            .select(|t| t.points)
            .take(2)
            .query(|n| *n > 4)
            .sum(|n| *n),
        Ok(12)
    );
}

#[test]
fn optional_filters_aggregates_and_directions() {
    let tickets = tickets();
    assert_eq!(
        tickets
            .when_some(None::<u64>, |t, owner| t.owner == owner)
            .count()
            .unwrap(),
        4
    );
    assert_eq!(
        tickets
            .when_some(Some(9u64), |t, owner| t.owner == owner)
            .count()
            .unwrap(),
        2
    );
    let keys = tickets
        .order_by(|t| (t.priority.desc(), t.id))
        .select(|t| t.id)
        .all()
        .unwrap();
    assert_eq!(keys, [3, 1, 2, 4]);
    assert_eq!(
        keys,
        tickets
            .order_by(q!(|t| (t.priority.desc(), t.id)))
            .select(|t| t.id)
            .all()
            .unwrap()
    );
    assert_eq!(tickets.sum(|t| t.estimate), Ok(7));
    assert_eq!(tickets.avg(|t| t.estimate), Ok(Some(7.0)));
    assert_eq!(tickets.query(|t| !t.open).min(|t| t.estimate), Ok(None));
    assert_eq!(tickets.take(0).max(|t| t.points), Ok(None));
    assert_eq!(tickets.take(0).sum(|t| t.points), Ok(0));
    assert!(tickets.take(0).first().unwrap().is_none());
    assert!(tickets.query(|t| t.open).exists().unwrap());
    assert!(!tickets.query(|t| t.points < 0).exists().unwrap());
    assert_eq!(vec![f64::NAN].sum(|n| *n), Err(EvalError::NonFiniteFloat));
    let divisors = vec![1i64, 0];
    // Existence is decisive on the first row.
    assert_eq!(divisors.query(q!(|n| 1 / *n >= 0)).exists(), Ok(true));
    let large = vec![i64::MAX, 1];
    assert_eq!(large.sum(|n| *n), Err(EvalError::ArithmeticOverflow));
    assert_eq!(vec![i64::MAX, 1, -1].sum(|n| *n), Ok(i64::MAX));
    assert_eq!(vec![i64::MIN, -1, 1].sum(|n| *n), Ok(i64::MIN));
    assert_eq!(
        vec![u64::MAX, 1].sum(|n| *n),
        Err(EvalError::ArithmeticOverflow)
    );
    // Integer sums accumulate in i128 and check bounds at completion, so the last row reaches the filter.
    let mixed = vec![i64::MAX, 1, 0];
    assert_eq!(
        mixed.query(q!(|n| 1 / *n >= 0)).sum(|n| *n),
        Err(EvalError::DivisionByZero)
    );
    // Float sums still check the running total before the last row reaches the filter.
    let mixed_f64 = vec![f64::MAX, f64::MAX, 0.0];
    assert_eq!(
        mixed_f64.query(q!(|n| 1.0 / *n >= 0.0)).sum(|n| *n),
        Err(EvalError::ArithmeticOverflow)
    );
    let grouped = large.group_by(|_| true).select(|g| g.sum()).all();
    assert_eq!(grouped, Err(EvalError::ArithmeticOverflow));
}

#[test]
fn prepared_exists_rebinds_parameters_and_reads_current_rows() {
    let mut rows = tickets();
    let below =
        |rows: &Vec<Ticket>, threshold: i64| rows.query(|t| t.points < threshold).exists().unwrap();
    assert!(!below(&rows, 3));
    assert!(below(&rows, 4));
    assert!(!below(&rows, 3));
    rows[0].points = -1;
    assert!(below(&rows, 3));
    assert!(!below(&Vec::new(), 3));

    // The same closure site can capture a different operator.
    let either = |greater: bool| {
        rows.query(|t| {
            if greater {
                t.points > 10
            } else {
                t.points < 10
            }
        })
        .exists()
        .unwrap()
    };
    assert!(!either(true));
    assert!(either(false));
    assert!(!rows.query(q!(|t| t.points > 10)).exists().unwrap());
    assert!(
        rows.as_slice()
            .query(q!(|t| t.points < 0))
            .exists()
            .unwrap()
    );
    assert!(!rows.take(0).query(|t| t.points < 0).exists().unwrap());
    assert!(
        rows.iter()
            .collect::<Vec<_>>()
            .query(|t| t.points < 0)
            .exists()
            .unwrap()
    );

    let threshold = 4;
    let saved = Ticket::plan().query(|t| t.points < threshold);
    rows.iter_mut().for_each(|t| t.points = threshold);
    assert!(!saved.on(&rows).exists().unwrap());
    rows[0].points -= 1;
    assert!(saved.on(&rows).exists().unwrap());
    assert!(saved.on(rows.into_source()).exists().unwrap());
}

#[test]
fn prepared_comparisons_agree_with_rust_at_integer_boundaries() {
    #[derive(Queryable)]
    struct Bounds {
        small: i8,
        wide: u64,
        other: u64,
    }
    let rows = vec![Bounds {
        small: i8::MIN,
        wide: u64::MAX,
        other: 0,
    }];
    for v in [0, 1, i64::MAX as u64, u64::MAX - 1, u64::MAX] {
        let a = rows[0].wide;
        assert_eq!(rows.query(|r| r.wide < v).exists().unwrap(), a < v);
        assert_eq!(rows.query(|r| r.wide <= v).exists().unwrap(), a <= v);
        assert_eq!(rows.query(|r| r.wide > v).exists().unwrap(), a > v);
        assert_eq!(rows.query(|r| r.wide >= v).exists().unwrap(), a >= v);
        assert_eq!(rows.query(|r| r.wide == v).exists().unwrap(), a == v);
        assert_eq!(rows.query(|r| r.wide != v).exists().unwrap(), a != v);
        assert_eq!(rows.query(q!(|r| r.other < v)).exists().unwrap(), 0 < v);
        assert_eq!(rows.query(q!(|r| v <= r.wide)).exists().unwrap(), v <= a);
        assert_eq!(rows.query(q!(|r| v > r.wide)).exists().unwrap(), v > a);
    }
    assert!(rows.query(q!(|r| r.small <= i8::MIN)).exists().unwrap());
    assert!(!rows.query(|r| r.small < i8::MIN).exists().unwrap());
}

#[test]
fn fused_terminals_agree_across_sparse_and_full_blocks() {
    #[derive(Queryable)]
    struct Row {
        id: u64,
        open: bool,
        points: i64,
        estimate: Option<i64>,
    }
    for len in [0, 1, 7, 8, 63, 64, 65, 129, 260] {
        let rows: Vec<_> = (0..len)
            .map(|i| Row {
                id: i,
                open: i % 3 != 0,
                points: (i % 17) as i64 - 4,
                estimate: (i % 5 != 0).then_some(i as i64),
            })
            .collect();
        for skip in [0, 1, 63, 64, 65, 500] {
            for take in [0, 1, 64, 95, usize::MAX] {
                let plan = Row::plan()
                    .query(|r| r.open || r.points < 0)
                    .skip(skip)
                    .take(take)
                    .query(q!(|r| !(r.id < 3)))
                    .skip(1);
                let expected = rows
                    .iter()
                    .filter(|r| r.open || r.points < 0)
                    .skip(skip)
                    .take(take)
                    .filter(|r| r.id >= 3)
                    .skip(1)
                    .collect::<Vec<_>>();
                let count = expected.len();
                let total = expected.iter().map(|r| r.points).sum::<i64>();
                let estimates = expected
                    .iter()
                    .filter_map(|r| r.estimate)
                    .collect::<Vec<_>>();
                assert_eq!(plan.on(&rows).count().unwrap(), count);
                assert_eq!(plan.on(&rows).exists().unwrap(), count != 0);
                assert_eq!(plan.on(&rows).sum(|r| r.points), Ok(total));
                assert_eq!(
                    plan.on(&rows).sum(|r| r.estimate),
                    Ok(estimates.iter().sum())
                );
                assert_eq!(
                    plan.on(&rows).min(|r| r.estimate),
                    Ok(estimates.iter().min().copied())
                );
                assert_eq!(
                    plan.on(&rows).max(|r| r.estimate),
                    Ok(estimates.iter().max().copied())
                );
                let avg = (!estimates.is_empty())
                    .then(|| estimates.iter().sum::<i64>() as f64 / estimates.len() as f64);
                assert_eq!(plan.on(&rows).avg(|r| r.estimate), Ok(avg));
                let actual: Vec<&Row> = plan.on(&rows).collect().unwrap();
                assert_eq!(
                    actual.iter().map(|r| r.id).collect::<Vec<_>>(),
                    expected.iter().map(|r| r.id).collect::<Vec<_>>()
                );
                assert_eq!(actual.sum(|r| r.points), Ok(total));
            }
        }
    }
}

#[test]
fn fused_reduction_preserves_error_order_and_only_reads_selected_measures() {
    #[derive(Queryable)]
    struct Sample {
        open: bool,
        divisor: i64,
        cost: f64,
    }
    let mut rows: Vec<_> = (0..130)
        .map(|_| Sample {
            open: true,
            divisor: 1,
            cost: 1.0,
        })
        .collect();
    rows[63].open = false;
    rows[63].cost = f64::NAN;
    assert_eq!(rows.query(|r| r.open).sum(|r| r.cost), Ok(129.0));
    rows[64].divisor = 0;
    assert_eq!(
        rows.query(|r| r.open).take(63).sum(q!(|r| 1 / r.divisor)),
        Ok(63)
    );
    assert_eq!(
        rows.query(|r| r.open).sum(q!(|r| 1 / r.divisor)),
        Err(EvalError::DivisionByZero)
    );
    assert_eq!(
        rows.query(q!(|r| 1 / r.divisor > 0)).sum(|r| r.cost),
        Err(EvalError::NonFiniteFloat)
    );
    rows[64].divisor = i64::MAX;
    assert_eq!(
        rows.query(|r| r.open).sum(|r| r.divisor),
        Err(EvalError::ArithmeticOverflow)
    );
}

#[test]
fn checked_work_follows_the_demanded_rows_across_block_boundaries() {
    #[derive(Queryable)]
    struct Row {
        divisor: i64,
        increment: i64,
    }
    let mut rows: Vec<_> = (0..131)
        .map(|_| Row {
            divisor: 1,
            increment: 0,
        })
        .collect();
    rows[0].increment = i64::MAX;
    rows[130].divisor = 0;

    let prior = Row::plan().query(q!(|r| 1 / r.divisor > 0));
    let both = prior.query(q!(|r| r.increment + 1 > 0));
    assert_eq!(
        both.on(&rows).sum(|r| r.divisor),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(prior.on(&rows).take(0).sum(|r| r.increment), Ok(0));
    assert_eq!(rows.take(0).then(&prior).sum(|r| r.increment), Ok(0));
    assert_eq!(
        prior.on(&rows).take(1).sum(q!(|r| r.increment + 1)),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(prior.on(&rows).exists(), Ok(true));
    assert_eq!(
        both.on(&rows).order_by(|r| r.divisor).sum(|r| r.increment),
        Err(EvalError::ArithmeticOverflow)
    );
    rows[130].divisor = 1;
    assert_eq!(
        both.on(&rows).sum(|r| r.divisor),
        Err(EvalError::ArithmeticOverflow)
    );
}

#[test]
fn prepared_fields_are_shared_across_terminals_and_fresh_bindings() {
    #[derive(Queryable)]
    struct Row {
        open: bool,
        points: i64,
    }
    std::thread::scope(|scope| {
        for threshold in -2..12 {
            scope.spawn(move || {
                let rows: Vec<_> = (0..140)
                    .map(|i| Row {
                        open: i % 3 == 0,
                        points: i % 11,
                    })
                    .collect();
                let expected = rows.iter().filter(|r| r.open && r.points > threshold);
                let count = expected.clone().count();
                let total: i64 = expected.map(|r| r.points).sum();
                let plan = Row::plan().query(|r| r.open && r.points > threshold);
                assert_eq!(plan.on(&rows).count().unwrap(), count);
                assert_eq!(plan.on(&rows).exists().unwrap(), count > 0);
                assert_eq!(plan.on(&rows).sum(|r| r.points), Ok(total));
            });
        }
    });
}

#[test]
fn sparse_prefixes_preserve_matches_windows_and_checked_filters() {
    #[derive(Queryable)]
    struct Row {
        id: u64,
        open: bool,
        points: i64,
        divisor: i64,
    }

    for len in [0, 63, 64, 65, 128, 129, 195, 196, 257, 411] {
        let rows: Vec<_> = (0..len)
            .map(|i| {
                let hit = [129, 131, 135, 195, 255, 256, 410].contains(&i);
                Row {
                    id: i,
                    open: hit,
                    points: if hit { -3 } else { 1 },
                    divisor: i64::from(hit),
                }
            })
            .collect();
        let hits = rows.iter().filter(|r| r.open).count();
        assert_eq!(rows.query(|r| r.points < 0).exists().unwrap(), hits != 0);
        assert_eq!(rows.query(|r| r.open).skip(1).exists().unwrap(), hits > 1);
        assert!(!rows.query(|r| r.open).skip(hits).exists().unwrap());
        assert_eq!(
            rows.query(q!(|r| r.points < 0))
                .query(|r| r.id > 195)
                .exists()
                .unwrap(),
            rows.iter().any(|r| r.open && r.id > 195)
        );
        assert_eq!(
            rows.query(|r| r.id >= 195).count().unwrap(),
            len.saturating_sub(195) as usize
        );
        assert_eq!(rows.query(q!(|r| r.open)).count().unwrap(), hits);
        let refs: Vec<_> = rows.iter().collect();
        assert_eq!(
            refs.query(|r| r.points < 0).sum(|r| r.points),
            Ok(-3 * hits as i64)
        );
        let plan = Row::plan()
            .query(|r| r.open)
            .skip(1)
            .take(3)
            .query(q!(|r| 1 / r.divisor > 0));
        assert_eq!(
            plan.on(&rows).sum(|r| r.points),
            Ok(-3 * hits.saturating_sub(1).min(3) as i64)
        );
        // The filter following a window may not seek past the window's source rows.
        assert!(!rows.take(128).query(|r| r.points < 0).exists().unwrap());
    }

    let largest = u64::MAX;
    let mut wide = vec![largest - 1; 257];
    wide[193] = largest;
    assert_eq!(wide.query(q!(|x| largest <= *x)).count().unwrap(), 1);
    assert_eq!(wide.query(|x| *x > largest - 1).sum(|x| *x), Ok(largest));

    let mut rows: Vec<_> = (0..400)
        .map(|id| Row {
            id,
            open: id == 130 || id == 390,
            points: 1,
            divisor: 1,
        })
        .collect();
    rows[390].divisor = 0;
    let checked = Row::plan()
        .query(|r| r.open)
        .query(q!(|r| 1 / r.divisor > 0));
    assert_eq!(checked.on(&rows).exists(), Ok(true));
    assert_eq!(checked.on(&rows).take(1).sum(|r| r.points), Ok(1));
}

#[test]
fn a_foreign_query_can_require_a_function_pointer() {
    struct Item {
        size: i64,
    }
    trait Has {
        fn query(&self, f: fn(&Item) -> bool) -> bool;
    }
    impl Has for Vec<Item> {
        fn query(&self, f: fn(&Item) -> bool) -> bool {
            self.iter().any(f)
        }
    }
    let items: Vec<Item> = vec![Item { size: 4 }];
    assert!(items.query(|i| i.size >= 3));
}

#[test]
fn row_terminals_report_checked_filters() {
    let rows = vec![1i64, 0];
    let plan = i64::plan().query(q!(|n| 1 / *n > 0));
    assert_eq!(plan.on(&rows).count(), Err(EvalError::DivisionByZero));
    assert_eq!(plan.on(rows.as_slice()).first(), Ok(Some(&1)));
    assert_eq!(plan.on(&rows).exactly(1), Err(EvalError::DivisionByZero));
    assert_eq!(plan.on(&rows).all(), Err(EvalError::DivisionByZero));
}

#[test]
fn a_sealed_scope_observes_the_same_prefix_as_the_query() {
    let rows = vec![1i64, 0];
    let scoped = rows.scoped(q!(|n| 1 / *n > 0));
    let plan = i64::plan();
    assert_eq!(plan.on(&scoped).count(), Err(EvalError::DivisionByZero));
    assert_eq!(plan.on(&scoped).exists(), Ok(true));
    assert_eq!(plan.on(&scoped).first(), Ok(Some(&1)));
    assert_eq!(plan.on(&scoped).at_least(1), Ok(true));
    assert_eq!(plan.on(&scoped).all(), Err(EvalError::DivisionByZero));
    assert_eq!(
        plan.on(&scoped).observe(Monitor::new()).all(),
        Err(EvalError::DivisionByZero)
    );
}

#[test]
fn select_fields_projects_scalar_rows_and_prunes_needed_fields() {
    use linqr::ir::{FieldId, ScalarRow};

    let rows = tickets();

    // Validation errors.
    assert!(Ticket::plan().select_fields(&[]).is_err());
    assert!(
        Ticket::plan()
            .select_fields(&[FieldId(Ticket::LEAVES as u16)])
            .is_err()
    );

    let plan = Ticket::plan()
        .query(|t| t.open)
        .order_by(|t| t.points)
        .select_fields(&[Ticket::F_ID, Ticket::F_TITLE])
        .unwrap();

    assert_eq!(
        plan.needed_fields(false),
        vec![
            Ticket::F_ID,
            Ticket::F_OPEN,
            Ticket::F_POINTS,
            Ticket::F_TITLE
        ],
    );
    assert_eq!(
        plan.needed_fields(true),
        vec![
            Ticket::F_ID,
            Ticket::F_OPEN,
            Ticket::F_POINTS,
            Ticket::F_TITLE
        ],
    );

    let projected = plan.on(&rows).all().unwrap();
    assert_eq!(
        projected,
        vec![
            ScalarRow::new(vec![Scalar::U64(3), Scalar::Str("3".into())]),
            ScalarRow::new(vec![Scalar::U64(1), Scalar::Str("1".into())]),
            ScalarRow::new(vec![Scalar::U64(2), Scalar::Str("2".into())]),
        ]
    );
    assert_eq!(projected[0].len(), 2);
    assert!(!projected[0].is_empty());
    assert_eq!(projected[0][0], Scalar::U64(3));
    assert_eq!(projected[0].get(1), Some(&Scalar::Str("3".into())));
    assert_eq!(projected[0].get(2), None);
    assert_eq!(
        projected[0].as_slice(),
        &[Scalar::U64(3), Scalar::Str("3".into())]
    );
    let iterated: Vec<_> = (&projected[0]).into_iter().cloned().collect();
    assert_eq!(iterated, projected[0].clone().into_vec());

    let first = plan.on(&rows).first().unwrap().unwrap();
    assert_eq!(first, projected[0]);

    // `needed_fields` on unprojected plans: whole-row vs count/exists/grouped.
    let filter_only = Ticket::plan().query(|t| t.open);
    assert_eq!(filter_only.needed_fields(false), vec![Ticket::F_OPEN]);
    assert_eq!(
        filter_only.needed_fields(true),
        (0..Ticket::LEAVES)
            .map(|i| FieldId(i as u16))
            .collect::<Vec<_>>()
    );

    let grouped = Ticket::plan()
        .group_by(|t| t.owner)
        .select(|g| (g.key(), g.points.sum()));
    assert_eq!(
        grouped.needed_fields(true),
        vec![Ticket::F_OWNER, Ticket::F_POINTS]
    );
    assert_eq!(
        grouped.needed_fields(false),
        vec![Ticket::F_OWNER, Ticket::F_POINTS]
    );
}
