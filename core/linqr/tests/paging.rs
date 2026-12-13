use linqr::prelude::*;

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
    let mut cursor: Rows<'_, _, Ticket> = rows.apply(&plan).rows();
    let mut another = rows.apply(&plan).rows();
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (0, Some(23), Some(0))
    );
    assert!(matches!(cursor.pull_sync(0), Err(PageError::ZeroSize)));
    let first = cursor.pull_sync(10)?.unwrap();
    assert!(std::ptr::eq(first[0], &rows[2]));
    assert_eq!(another.position(), 0);
    assert_eq!(another.pull_sync(1)?.unwrap()[0].id, 3);
    let second = cursor.pull_sync(10)?.unwrap();
    let third = cursor.pull_sync(50)?.unwrap();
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
    assert!(cursor.pull_sync(1)?.is_none());
    assert!(cursor.pull_sync(1)?.is_none());
    Ok(())
}

#[test]
fn filtered_projection_keeps_output_total_unknown_across_blocks(
) -> Result<(), Box<dyn std::error::Error>> {
    let rows: Vec<_> = (0..221).map(|id| Ticket { id, rank: 0 }).collect();
    let mut pages: Pages<'_, _, i64, Projected> = rows
        .into_source()
        .query(|t| t.id > 60)
        .skip(10)
        .take(65)
        .select(q!(|t| t.id * 2))
        .rows()
        .pages(11);
    assert_eq!(pages.total(), None);
    let mut output = Vec::new();
    while let Some(page) = pages.next_sync()? {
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
    let mut cursor = values.select(q!(|n| 10 / *n)).rows();
    assert_eq!(
        (cursor.position(), cursor.total(), cursor.percent()),
        (0, Some(2), Some(0))
    );
    assert_eq!(
        cursor.pull_sync(2),
        Err(PageError::Source(EvalError::DivisionByZero))
    );
    assert!(cursor.is_closed());
    assert_eq!(cursor.position(), 0);
    assert_eq!(cursor.pull_sync(2), Err(PageError::Closed));

    let rows: Vec<i64> = vec![];
    let mut empty = rows.take(3).rows();
    assert_eq!(empty.percent(), Some(0));
    assert!(empty.pull_sync(1).unwrap().is_none());
    assert_eq!(empty.percent(), Some(100));
}
