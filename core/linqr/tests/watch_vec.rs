use linqr::collections::MemSource;
use linqr::prelude::*;
use std::cell::Cell;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    lane: i64,
    open: bool,
    title: String,
}

fn tickets(len: i64) -> Vec<Ticket> {
    (0..len)
        .map(|id| Ticket {
            id,
            lane: id % 3,
            open: id % 2 == 0,
            title: id.to_string(),
        })
        .collect()
}

#[test]
fn whole_row_callbacks_keep_borrowed_and_owned_sources() {
    let rows = tickets(5);
    let mut borrowed = Vec::new();
    rows.query(|r| r.open)
        .all()
        .monitor(Monitor::new().on_item(|r: &&Ticket, _| borrowed.push(*r)))
        .run()
        .unwrap();
    assert_eq!(borrowed.len(), 3);
    assert!(std::ptr::eq(borrowed[1], &rows[2]));

    let mut from_refs = Vec::new();
    borrowed
        .skip(1)
        .all()
        .monitor(Monitor::new().on_item(|r: &&Ticket, _| from_refs.push(*r)))
        .run()
        .unwrap();
    assert!(std::ptr::eq(from_refs[0], &rows[2]));

    let title = rows[2].title.as_ptr() as usize;
    let mut seen_ptr = None;
    let owned = rows
        .into_source()
        .skip(2)
        .take(1)
        .all()
        .monitor(Monitor::new().on_item(|r: &Ticket, _| seen_ptr = Some(r.title.as_ptr() as usize)))
        .run()
        .unwrap();
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].title.as_ptr() as usize, title);
    assert_eq!(seen_ptr, Some(title));
}

#[cfg(feature = "guard")]
#[test]
fn detached_matches_validates_capture_but_skips_excluded_row_arithmetic() {
    use linqr::guard::GuardedError;
    let rows = tickets(1);
    let excluded = Permit::from_filter(Ticket::filter(|t| t.id > 0));
    let refused = Ticket::filter(|t| {
        (0..=linqr::ir::MAX_DECISIONS_PER_PROBE).filter(|_| t.id >= 0).count() > 2
    });
    let expected = refused.validate().unwrap_err();
    for result in [
        excluded.matches(&refused, &rows[0]),
        rows.permit(&excluded).apply(&refused).exists().run(),
    ] {
        assert!(matches!(result, Err(GuardedError::Source(e)) if e == expected));
    }
    let division = Ticket::filter(|t| 10 / t.id > 0);
    assert!(!excluded.matches(&division, &rows[0]).unwrap());
}

#[cfg(feature = "guard")]
#[test]
fn a_column_guard_preserves_known_collection_totals_without_skipping_row_scopes() {
    let rows = tickets(6);
    let mut facts = None;
    let guard = Guard::allow_unclassified();
    let checked = rows.guarded(&guard, &());
    let selected = (&checked).all()
        .monitor(Monitor::new().on_start(|f| facts = Some(f)))
        .run().unwrap();
    assert_eq!(selected.len(), 6);
    assert_eq!(facts, Some(RunFacts::collection(6, Some(6))));
    let visible = Permit::from_filter(Ticket::filter(|t| t.id < 2));
    let columns = Permit::from_guard(Guard::allow_unclassified(), ());
    let first = rows.permit(&visible).permit(&columns);
    let (ids, report) = (&first).select(|t| t.id).all().report().run().unwrap();
    assert_eq!(ids, [0, 1]);
    assert_eq!(report.progress.facts.input_total, None);
    assert_eq!(report.progress.seen, Some(2));
    for source in [
        rows.permit(&columns).permit(&visible),
        rows.permit(&visible).guarded(&guard, &()),
        checked.permit(&visible),
    ] {
        let (other, run) = (&source).select(|t| t.id).all().report().run().unwrap();
        assert_eq!(other, ids);
        assert_eq!(run.progress, report.progress);
        let mut cursor = source.select(|t| t.id).rows();
        assert_eq!(cursor.progress().facts.input_total, None);
        assert_eq!(cursor.pull_sync(6).unwrap().unwrap(), ids);
        // The reader scanned all six rows. A grant that admits two reports no input count.
        assert_eq!(cursor.progress().seen, None);
    }

    let hidden = Ticket::filter(|t| t.id < 0);
    assert_eq!(rows.permit(&Permit::from_filter(hidden)).count().run().unwrap(), 0);
}

#[test]
fn a_scoped_cursor_keeps_the_size_of_its_collection_to_itself() {
    let rows = tickets(6);
    let mut whole = rows.rows();
    assert_eq!(whole.pull_sync(6).unwrap().unwrap().len(), 6);
    assert_eq!(whole.progress().seen, Some(6));

    // A fold visits the rows in scope and counts those.
    let scoped = rows.scoped(|t| t.id < 2);
    let (inside, report) = (&scoped).all().report().run().unwrap();
    assert_eq!((inside.len(), report.progress.seen), (2, Some(2)));

    // A pull cursor scans the collection underneath, so it reports no input count
    // before, during or after the run, in source order or after a sort.
    for plan in [Ticket::plan(), Ticket::plan().order_by(|t| t.id.desc())] {
        let mut cursor = (&scoped).apply(&plan).rows();
        assert_eq!((cursor.progress().seen, cursor.progress().facts.input_total), (None, None));
        assert_eq!(cursor.pull_sync(1).unwrap().unwrap().len(), 1);
        assert_eq!(cursor.progress().seen, None);
        assert_eq!(cursor.pull_sync(6).unwrap().unwrap().len(), 1);
        assert!(cursor.pull_sync(6).unwrap().is_none());
        let finished = cursor.report().unwrap().progress;
        assert_eq!((finished.seen, finished.yielded, finished.facts.input_total), (None, 2, None));
    }
}

#[test]
fn filtered_runs_measure_input_even_when_every_row_is_rejected() {
    let rows = tickets(200);
    let mut facts = None;
    let mut percents = Vec::new();
    let (out, report) = rows
        .query(|r| r.id < 0)
        .all()
        .monitor(
            Monitor::new()
                .on_start(|start| facts = Some(start))
                .on_item(|_, _| panic!("the predicate rejects every row"))
                .on_percent(|percent| percents.push(percent)),
        )
        .report()
        .run()
        .unwrap();
    assert!(out.is_empty());

    let progress = report.progress;
    assert_eq!(facts, Some(RunFacts::collection(200, None)));
    assert_eq!(progress.seen, Some(200));
    assert_eq!(progress.yielded, 0);
    assert_eq!(percents.first(), Some(&0));
    assert_eq!(percents.last(), Some(&100));
    assert!(percents.iter().any(|p| (1..100).contains(p)));
    assert!(percents.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn a_small_filtered_batch_reports_each_input_row() {
    let rows = tickets(4);
    let mut percents = Vec::new();
    let (_, report) = rows
        .query(|r| r.open)
        .all()
        .monitor(Monitor::new().on_percent(|p| percents.push(p)))
        .report()
        .run()
        .unwrap();
    assert_eq!(report.progress.seen, Some(4));
    assert_eq!(report.progress.yielded, 2);
    assert_eq!(percents, [0, 25, 50, 75, 100]);
}

#[test]
fn take_after_filter_can_complete_with_input_left_unscanned() {
    let rows = tickets(256);
    let mut ids = Vec::new();
    let mut percents = Vec::new();
    let (_, report) = rows
        .query(q!(|r| r.id >= 4))
        .take(2)
        .select(|r| r.id)
        .all()
        .monitor(
            Monitor::new()
                .on_item(|id: &i64, _| ids.push(*id))
                .on_percent(|percent| percents.push(percent)),
        )
        .report()
        .run()
        .unwrap();

    let progress = report.progress;
    assert_eq!(ids, [4, 5]);
    assert_eq!(progress.facts, RunFacts::collection(256, None));
    assert!((6..256).contains(&progress.seen.unwrap()));
    assert!((1..100).contains(&progress.percent().unwrap()));
    assert_eq!(percents.last().copied(), progress.percent());
}

#[test]
fn sorting_and_windowing_keep_stage_order_and_count_the_source_once() {
    let rows = tickets(192);
    let mut ids = Vec::new();
    let (_, report) = rows
        .order_by(|r| (r.id, SortDir::Desc))
        .query(|r| r.open)
        .take(8)
        .order_by(|r| r.lane)
        .skip(1)
        .take(3)
        .select(q!(|r| r.id))
        .all()
        .monitor(Monitor::new().on_item(|id: &i64, _| ids.push(*id)))
        .report()
        .run()
        .unwrap();

    let progress = report.progress;
    assert_eq!(ids, [180, 190, 184]);
    assert_eq!(progress.facts, RunFacts::collection(192, None));
    assert_eq!(progress.seen, Some(192));
    assert_eq!(progress.yielded, 3);
}

#[test]
fn a_window_without_filters_has_an_exact_output_total() {
    let rows = tickets(20);
    let mut ids = Vec::new();
    let mut percents = Vec::new();
    let (_, report) = rows
        .order_by(|r| (r.id, SortDir::Desc))
        .skip(2)
        .take(4)
        .select(|r| r.id)
        .all()
        .monitor(
            Monitor::new()
                .on_item(|id: &i64, _| ids.push(*id))
                .on_percent(|p| percents.push(p)),
        )
        .report()
        .run()
        .unwrap();

    let progress = report.progress;
    assert_eq!(progress.facts, RunFacts::collection(20, Some(4)));
    assert_eq!(progress.seen, Some(20));
    assert_eq!(ids, [17, 16, 15, 14]);
    assert_eq!(percents, [0, 25, 50, 75, 100]);
}

#[test]
fn a_watched_window_stops_before_a_later_filter_error() {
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
    let plan = Row::plan().query(q!(|r| 1 / r.divisor > 0));
    let mut yielded = Vec::new();
    let result = rows
        .apply(&plan)
        .take(1)
        .select(q!(|r| r.increment + 1))
        .all()
        .monitor(Monitor::new().on_item(|n: &i64, _| yielded.push(*n)))
        .run();
    assert!(matches!(result, Err(EvalError::ArithmeticOverflow)));
    assert!(yielded.is_empty());
    assert!(rows
        .apply(&plan)
        .take(0)
        .all()
        .monitor(Monitor::new())
        .run()
        .is_ok());
}

#[test]
fn watching_an_unknown_length_source_uses_one_scan_and_take_zero_leaves_it_unread() {
    struct Counted<'a>(&'a Cell<usize>);

    impl LinqSource for Counted<'_> {
        type Entity = i64;
        type Family = linqr::InMemory;
    }

    impl MemSource for Counted<'_> {
        type Item = i64;
        const ORDER: OrderState = OrderState::TotalOrder;

        fn try_into_items(self) -> Result<Vec<i64>, EvalError> {
            panic!("the source supports a scan")
        }

        fn try_visit_until(
            self,
            mut visit: impl FnMut(i64) -> Result<bool, EvalError>,
        ) -> Result<(), EvalError> {
            for row in 0..4 {
                self.0.set(self.0.get() + 1);
                if !visit(row)? {
                    break;
                }
            }
            Ok(())
        }
    }

    let reads = Cell::new(0);
    let mut percents = Vec::new();
    let (empty_rows, empty_report) = Counted(&reads)
        .take(0)
        .all()
        .monitor(Monitor::new().on_percent(|p| percents.push(p)))
        .report()
        .run()
        .unwrap();
    assert!(empty_rows.is_empty());
    assert_eq!(reads.get(), 0);
    assert_eq!(empty_report.progress.seen, Some(0));
    assert_eq!(empty_report.progress.yielded, 0);
    assert_eq!(percents, [0, 100]);

    let (selected, report) = Counted(&reads)
        .query(|n| *n > 1)
        .all()
        .monitor(Monitor::new().on_percent(|_| panic!("this source exposes no denominator")))
        .report()
        .run()
        .unwrap();
    assert_eq!(selected, [2, 3]);
    assert_eq!(reads.get(), 4);
    assert_eq!(report.progress.seen, Some(4));
    assert_eq!(report.progress.yielded, 2);
}

#[test]
fn scoped_collections_defeat_or_broadening_and_window_slot_leakage() {
    #[derive(Queryable, Debug, PartialEq, Eq)]
    struct Item {
        id: u64,
        tenant: u64,
        open: bool,
        price: i64,
    }

    let rows = vec![
        Item {
            id: 1,
            tenant: 99,
            open: true,
            price: 10,
        },
        Item {
            id: 2,
            tenant: 99,
            open: true,
            price: 20,
        },
        Item {
            id: 3,
            tenant: 42,
            open: false,
            price: 30,
        },
        Item {
            id: 4,
            tenant: 42,
            open: true,
            price: 40,
        },
        Item {
            id: 5,
            tenant: 42,
            open: true,
            price: 50,
        },
    ];

    let tenant_42 = rows.scoped(|i| i.tenant == 42);
    // `.or(|_| true)` and leading `.take(2)` operate strictly within tenant 42:
    let widener: Vec<u64> = (&tenant_42)
        .query(|i| i.open)
        .or(|_| true)
        .take(2)
        .select(|i| i.id)
        .all()
        .run()
        .unwrap();
    assert_eq!(widener, vec![3, 4]);
    assert_eq!((&tenant_42).apply(&Filter::empty()).count().run().unwrap(), 3);
    assert_eq!((&tenant_42).sum(|i| i.price).run().unwrap(), 120);

    // Chained `.scoped(..)` narrows monotonically and never exposes unscoped input total:
    let open_42 = tenant_42.scoped(|i| i.open);
    let mut start_facts = None;
    let mut tapped = Vec::new();
    let collected: Vec<&Item> = open_42
        .all()
        .monitor(
            Monitor::new()
                .on_start(|facts| start_facts = Some(facts))
                .on_item(|row: &&Item, _| tapped.push(row.id)),
        )
        .run()
        .unwrap();
    assert_eq!(start_facts.unwrap().input_total, None);
    assert_eq!(tapped, vec![4, 5]);
    assert_eq!(collected.len(), 2);
}

#[test]
fn composable_tap_observers_chain_and_materialize_to_vec() {
    let rows = vec![10i64, 20, 30, 40];
    let mut percents_a = Vec::new();
    let mut percents_b = Vec::new();
    let mut tapped = Vec::new();

    let out: Vec<i64> = rows
        .take(2)
        .select(q!(|x| *x * 2))
        .all()
        .monitor(
            Monitor::new()
                .on_percent(|p| percents_a.push(p))
                .on_percent(|p| percents_b.push(p))
                .on_item(|v: &i64, _| tapped.push(*v)),
        )
        .run()
        .unwrap();

    assert_eq!(out, vec![20, 40]);
    assert_eq!(tapped, vec![20, 40]);
    assert_eq!(percents_a, vec![0, 50, 100]);
    assert_eq!(percents_b, vec![0, 50, 100]);
}

#[test]
fn watched_materialization_reports_projection_failure() {
    let rows = vec![1i64, 0];
    let mut tapped = Vec::new();
    let mut errored = None;
    let mut finished = false;
    let result = rows
        .select(q!(|n| 10 / *n))
        .all()
        .monitor(
            Monitor::new()
                .on_item(|n: &i64, _| tapped.push(*n))
                .on_error(|err, p| errored = Some((err.to_string(), p.yielded)))
                .on_finish(|_| finished = true),
        )
        .run();
    assert_eq!(result, Err(EvalError::DivisionByZero));
    assert_eq!(tapped, [10]);
    assert!(errored.is_some());
    assert_eq!(errored.unwrap().1, 1);
    assert!(!finished);
}

#[test]
fn finish_reports_one_run_including_empty_and_failed_delivery() {
    let rows = tickets(8);
    let mut reports = Vec::new();
    let mut mon = LifecycleMonitor::new().on_finish(|r| reports.push(r));
    let filtered = rows
        .query(|r| r.open)
        .all()
        .monitor(&mut mon)
        .run()
        .unwrap();
    assert_eq!(filtered.len(), 4);

    let (empty_rows, empty_report) = rows
        .query(|r| r.id < 0)
        .all()
        .monitor(&mut mon)
        .report()
        .run()
        .unwrap();
    assert!(empty_rows.is_empty());
    drop(mon);

    assert_eq!(reports.len(), 2);
    let report = reports[0];
    assert_eq!(report.progress.yielded, 4);
    assert!(report.opened_after <= report.first_row_after.unwrap());
    assert!(report.first_row_after.unwrap() <= report.elapsed);

    assert_eq!(reports[1], empty_report);
    assert_eq!(reports[1].progress.yielded, 0);
    assert_eq!(reports[1].first_row_after, None);

    let mut error_fired = false;
    let failed = rows
        .query(|r| r.id / r.lane > 1)
        .all()
        .monitor(
            Monitor::new()
                .on_finish(|_| panic!("failed run"))
                .on_error(|_, _| error_fired = true),
        )
        .run();
    assert!(failed.is_err());
    assert!(error_fired);
}
