use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    #[linqr(key)]
    id: i64,
    rank: i64,
}

#[test]
fn variable_pulls_share_one_ordered_run() -> Result<(), Box<dyn std::error::Error>> {
    let rows: Vec<_> = (1..=28)
        .map(|id| Ticket {
            id,
            rank: (id - 1) / 3,
        })
        .collect();
    let plan = Ticket::plan().order_by(|t| (t.rank, t.id)).skip(2).take(23);
    let mut cursor: Rows<'_, _, Ticket> = plan.on(&rows).stream();
    let mut another = plan.on(&rows).stream();
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (0, Some(23), Some(0))
    );
    assert!(matches!(cursor.pull(0), Err(PageError::ZeroSize)));
    let first = cursor.pull(10)?.unwrap();
    assert!(std::ptr::eq(first[0], &rows[2]));
    assert_eq!(another.position(), 0);
    assert_eq!(another.pull(1)?.unwrap()[0].id, 3);
    let second = cursor.pull(10)?.unwrap();
    let third = cursor.pull(50)?.unwrap();
    assert_eq!((first.len(), second.len(), third.len()), (10, 10, 3));
    let ids: Vec<_> = first
        .into_iter()
        .chain(second)
        .chain(third)
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, (3..=25).collect::<Vec<_>>());
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (23, Some(23), Some(100))
    );
    assert!(cursor.report().is_some());
    assert!(cursor.pull(1)?.is_none());
    assert!(cursor.pull(1)?.is_none());
    Ok(())
}

#[test]
fn filtered_projection_keeps_output_total_unknown_across_blocks()
-> Result<(), Box<dyn std::error::Error>> {
    let rows: Vec<_> = (0..221).map(|id| Ticket { id, rank: 0 }).collect();
    let mut pages: Chunks<'_, _, i64, Projected> = rows
        .into_source()
        .query(|t| t.id > 60)
        .skip(10)
        .take(65)
        .select(q!(|t| t.id * 2))
        .chunks(11)
        .unwrap();
    assert_eq!(pages.total(), None);
    let mut output = Vec::new();
    while let Some(page) = pages.next()? {
        output.extend(page);
    }
    assert_eq!(output, (71..136).map(|n| n * 2).collect::<Vec<_>>());
    assert_eq!(
        (pages.position(), pages.total(), pages.percent()),
        (65, None, None)
    );
    assert_eq!(pages.report().map(|r| r.progress.yielded), Some(65));
    Ok(())
}

#[test]
fn failure_discards_partial_page_and_exact_empty_finishes() {
    let values = vec![1i64, 0];
    let mut cursor = values.select(q!(|n| 10 / *n)).stream();
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (0, Some(2), Some(0))
    );
    assert_eq!(
        cursor.pull(2),
        Err(PageError::Source(EvalError::DivisionByZero))
    );
    assert!(cursor.is_closed());
    assert_eq!(cursor.position(), 0);
    assert_eq!(cursor.pull(2), Err(PageError::Closed));

    let rows: Vec<i64> = vec![];
    let mut empty = rows.take(3).stream();
    assert_eq!(empty.percent(), Some(0));
    assert!(empty.pull(1).unwrap().is_none());
    assert_eq!(empty.percent(), Some(100));
}

#[test]
fn native_chunks_and_query_chunks_remain_distinct() -> Result<(), Box<dyn std::error::Error>> {
    let rows: Vec<_> = (1..=5).collect::<Vec<i64>>();
    let mut slices = rows.chunks(2);
    assert_eq!(slices.next(), Some(&[1, 2][..]));
    let mut chunks = rows.query(|n| *n > 2).select(|n| *n).chunks(2)?;
    assert_eq!(chunks.next()?, Some(vec![3, 4]));
    assert_eq!(chunks.next()?, Some(vec![5]));
    assert_eq!(chunks.next()?, None);
    Ok(())
}

#[test]
fn numbered_pages_resume_in_the_same_order_and_keep_the_full_population() -> Result<(), SeekError> {
    let rows: Vec<_> = (0..8).rev().map(|id| Ticket { id, rank: id / 4 }).collect();
    let ranked = Ticket::rule(|t| t.id > 0)
        .order_by(|t| t.rank)
        .select(|t| t.id);
    let first = ranked.on(&rows).page(2).after(None::<String>).run()?;
    assert_eq!(first.items, [1, 2]);
    assert_eq!(first, rows.ask(&ranked.page(2).number(1))?);
    let token = first.next.unwrap();
    let second = ranked.on(&rows).page(2).number(2).run()?;
    assert_eq!(second.items, [3, 4]);
    assert_eq!(second, rows.ask(&ranked.page(2).after(&token))?);
    assert_eq!(
        second,
        ranked.on(&rows).page(2).after(Some(token.clone())).run()?
    );
    assert_eq!(
        second,
        ranked.on(&rows).page(2).after(token.as_str()).run()?
    );
    assert_eq!(
        second,
        ranked.on(&rows).page(2).after(Some(token.as_str())).run()?
    );
    assert_eq!(
        second,
        ranked.on(&rows).page(2).after(token.into_string()).run()?
    );
    let third = ranked
        .on(&rows)
        .page(2)
        .after(second.next)
        .with_total()
        .run()?;
    assert_eq!((&third.items[..], third.total), (&[5, 6][..], 7));
    let last = rows.ask(&ranked.page(2).with_total().after(third.next))?;
    assert_eq!(last.items, [7]);
    assert!(!last.has_more && last.next.is_none());
    let empty = ranked.on(&rows).page(2).with_total().number(5).run()?;
    assert!(empty.items.is_empty() && !empty.has_more && empty.next.is_none());
    assert_eq!(empty.total, 7);
    let suffix = Ticket::rule(|t| t.id > 0).page(2).number(2).with_total();
    let composed = rows.order_by(|t| t.rank).ask(&suffix)?;
    assert_eq!(composed.items[0].id, 3);
    assert_eq!(composed.total, 7);
    let owned = ranked
        .on(rows.into_source())
        .page(2)
        .number(2)
        .with_total()
        .run()?;
    assert_eq!(owned.items, [3, 4]);
    assert_eq!(owned.total, 7);
    Ok(())
}

#[test]
fn page_errors_are_checked_before_execution() {
    let rows: Vec<Ticket> = vec![];
    let plan = Ticket::plan().order_by(|t| t.rank).select(|t| t.id);
    for (q, expected) in [
        (plan.page(0), SeekError::ZeroLimit),
        (plan.page(1).number(0), SeekError::ZeroNumber),
        (plan.page(usize::MAX), SeekError::WindowOverflow),
        (plan.page(3).number(usize::MAX), SeekError::WindowOverflow),
        (
            plan.page(1).after("bad").number(2),
            SeekError::ConflictingPosition,
        ),
        (
            plan.page(2).number(1).after(None::<Cursor>),
            SeekError::ConflictingPosition,
        ),
        (plan.skip(1).page(1), SeekError::WindowBeforeSeek),
        (plan.take(1).page(1).number(1), SeekError::WindowBeforeSeek),
    ] {
        assert_eq!(rows.ask(&q).unwrap_err(), expected);
        assert_eq!(rows.ask(&q.with_total()).unwrap_err(), expected);
    }
    assert!(matches!(
        Ticket::plan().on(&rows).page(1).number(1).run(),
        Err(SeekError::RequiresOrderBy)
    ));
    assert!(matches!(
        plan.on(&rows).page(1).after("bad").run(),
        Err(SeekError::InvalidCursor(_))
    ));
}

#[test]
fn async_pages_are_lazy_and_request_count_only_when_selected() {
    use linqr::ir::{EvalError, LogicalPlan, LogicalStage};
    use linqr::question::{Measures, Reduction};
    use linqr::{AsyncAdapter, AsyncExecutor, Fetch};
    use std::cell::Cell;
    use std::future::{IntoFuture, Ready, ready};
    use std::task::{Context, Poll, Waker};

    #[derive(Default)]
    struct Probe {
        counts: Cell<usize>,
        reads: Cell<usize>,
    }

    impl LinqSource for &Probe {
        type Entity = Ticket;
        type Family = AsyncAdapter;
    }
    impl AsyncExecutor for &Probe {
        type Error = EvalError;
        type FetchFuture<Out: FromRow> = Ready<Result<Vec<Out>, EvalError>>;
        type CountFuture = Ready<Result<usize, EvalError>>;
        type AggregateFuture<Out: FromRow> = Ready<Result<Out, EvalError>>;

        fn fetch_async<Out: FromRow + Send>(
            self,
            plan: LogicalPlan<Ticket>,
            _: Fetch,
        ) -> Self::FetchFuture<Out> {
            self.reads.set(self.reads.get() + 1);
            assert!(matches!(
                plan.stages(),
                [.., LogicalStage::Skip(6), LogicalStage::Take(4)]
            ));
            ready(Ok(vec![]))
        }

        fn count_async(self, plan: LogicalPlan<Ticket>) -> Self::CountFuture {
            self.counts.set(self.counts.get() + 1);
            assert!(matches!(plan.reduction(), Reduction::Count(None)));
            assert!(
                plan.stages()
                    .iter()
                    .all(|s| !matches!(s, LogicalStage::Skip(_) | LogicalStage::Take(_)))
            );
            ready(Ok(5))
        }

        fn aggregate_async<Out: FromRow + Send>(
            self,
            _: Question<Ticket, Measures<Out>>,
        ) -> Self::AggregateFuture<Out> {
            unreachable!()
        }
    }

    let source = Probe::default();
    let query = || source.order_by(|t| t.rank).select(|t| t.id);
    let mut cx = Context::from_waker(Waker::noop());
    let mut read = std::pin::pin!(query().page(3).number(3).into_future());
    assert_eq!(source.reads.get(), 0);
    assert!(matches!(read.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    assert_eq!((source.reads.get(), source.counts.get()), (1, 0));

    let mut invalid = std::pin::pin!(query().page(3).number(0).with_total().into_future());
    assert!(matches!(
        invalid.as_mut().poll(&mut cx),
        Poll::Ready(Err(SeekError::ZeroNumber))
    ));
    let mut counted = std::pin::pin!(
        query()
            .measure()
            .page(3)
            .number(3)
            .with_total()
            .into_future()
    );
    assert_eq!((source.reads.get(), source.counts.get()), (1, 0));
    let Poll::Ready(Ok((page, _report))) = counted.as_mut().poll(&mut cx) else {
        panic!("ready source")
    };
    assert_eq!(page.total, 5);
    assert!(page.items.is_empty() && !page.has_more);
    assert_eq!((source.reads.get(), source.counts.get()), (2, 1));
}
