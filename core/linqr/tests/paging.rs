use linqr::paging::{PageError, Pager};
use linqr::prelude::*;
use std::cell::Cell;

#[derive(Queryable)]
struct Ticket {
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
    let mut pages = rows.apply(&plan).paging();
    let mut another = rows.apply(&plan).paging();
    assert_eq!(
        (pages.position(), pages.total(), pages.percent()),
        (0, Some(23), Some(0))
    );
    assert!(matches!(pages.pull(0), Err(PageError::ZeroSize)));
    let first = pages.pull(10)?.unwrap();
    assert!(std::ptr::eq(first[0], &rows[2]));
    assert_eq!(another.position(), 0);
    assert_eq!(another.pull(1)?.unwrap()[0].id, 3);
    let second = pages.pull(10)?.unwrap();
    let third = pages.pull(50)?.unwrap();
    assert_eq!((first.len(), second.len(), third.len()), (10, 10, 3));
    let ids: Vec<_> = first
        .into_iter()
        .chain(second)
        .chain(third)
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, (3..=25).collect::<Vec<_>>());
    assert_eq!(
        (pages.position(), pages.total(), pages.percent()),
        (23, Some(23), Some(100))
    );
    assert!(pages.pull(1)?.is_none());
    assert!(pages.pull(1)?.is_none());
    Ok(())
}

#[test]
fn filtered_projection_keeps_output_total_unknown_across_blocks(
) -> Result<(), Box<dyn std::error::Error>> {
    let rows: Vec<_> = (0..221).map(|id| Ticket { id, rank: 0 }).collect();
    let mut pages = rows
        .into_source()
        .query(|t| t.id > 60)
        .skip(10)
        .take(65)
        .select(q!(|t| t.id * 2))
        .paging();
    assert_eq!(pages.total(), None);
    let mut output = Vec::new();
    while let Some(page) = pages.pull(11)? {
        output.extend(page);
    }
    assert_eq!(output, (71..136).map(|n| n * 2).collect::<Vec<_>>());
    assert_eq!(
        (pages.position(), pages.total(), pages.percent()),
        (65, None, None)
    );
    Ok(())
}

#[test]
fn failure_discards_partial_page_and_exact_empty_finishes() {
    let reads = Cell::new(0);
    let values = [Ok(1), Err("failed")];
    let mut pages = Pager::new(
        RunFacts::input(2),
        values.into_iter().inspect(|_| reads.set(reads.get() + 1)),
    );
    assert_eq!(
        (
            pages.position(),
            pages.total(),
            pages.percent(),
            reads.get()
        ),
        (0, None, None, 0)
    );
    assert_eq!(pages.pull(2), Err(PageError::Source("failed")));
    assert_eq!((pages.position(), reads.get()), (0, 2));
    assert_eq!(pages.pull(2), Err(PageError::Closed));
    let rows: Vec<i64> = vec![];
    let mut pages = rows.take(3).paging();
    assert_eq!(pages.percent(), Some(0));
    assert!(pages.pull(1).unwrap().is_none());
    assert_eq!(pages.percent(), Some(100));
}
