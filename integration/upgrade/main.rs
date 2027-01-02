//! Downstream application compiled unchanged on either side of an upgrade.
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use linqr_store::{Db, StorageError};
use sample_adapter::{Sample, Samples};
use std::path::Path;

struct HidePayload;

impl GuardContributor<()> for HidePayload {
    fn check_column(&self, column: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if column.path == ["payload"] {
            AccessDecision::Deny("private payload".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    let path = Path::new(&args[2]);
    let token = path.with_extension("cursor");
    let create = args[1] == "write";
    assert_eq!(create, !path.exists());
    let db = Sqlite::open(path)?.blocking();
    if create {
        db.create_table::<Sample>()?;
        let samples: Vec<_> = (1..=12)
            .rev()
            .map(|id| Sample {
                id,
                site: (id - 1) % 3,
                payload: "xxx".to_owned(),
            })
            .collect();
        db.insert(&samples)?;
    }

    // The consumer can move between a database and a separately built driver.
    let input = Samples::new(12, 3, 3);
    let external = Db::new(input.clone()).dataset::<Sample>();
    let table = db.table::<Sample>();
    let permit = Permit::new(
        Sample::rule(|s| s.site == 1),
        Guard::allow_unclassified().with(HidePayload),
        (),
    );
    let ids = Sample::plan().order_by(|s| s.id).select(|s| s.id);
    let expected = [2, 5, 8, 11];
    assert_eq!(ids.on(&table.under(&permit)).all()?, expected);
    assert_eq!(ids.on(&external.under(&permit)).all()?, expected);
    assert!(matches!(
        table.under(&permit).all(),
        Err(GuardedError::Denied(_))
    ));
    assert!(matches!(
        external.under(&permit).all(),
        Err(GuardedError::Denied(_))
    ));

    let scope = (&table).scoped(|s| s.site == 1);
    #[cfg(feature = "legacy-traversal")]
    let page = ids.on(&scope).seek_after(None, 2)?;
    #[cfg(not(feature = "legacy-traversal"))]
    let page = ids.on(&scope).page(2).run()?;
    assert_eq!(page.items, expected[..2]);
    assert!(page.has_more);
    if create {
        #[cfg(feature = "legacy-traversal")]
        std::fs::write(&token, page.next_cursor.unwrap().as_str())?;
        #[cfg(not(feature = "legacy-traversal"))]
        std::fs::write(&token, page.next.unwrap().as_str())?;
    }
    let cursor: Cursor = std::fs::read_to_string(&token)?.parse()?;
    #[cfg(feature = "legacy-traversal")]
    let rest = ids.on(&scope).seek_after(Some(&cursor), 2)?;
    #[cfg(not(feature = "legacy-traversal"))]
    let rest = ids.on(&scope).page(2).after(&cursor).run()?;
    assert_eq!(rest.items, expected[2..]);
    assert!(!rest.has_more);

    let pattern = Sample::plan()
        .query(q!(|s| s.payload.matches_pattern("x*", None)))
        .order_by(q!(|s| s.id))
        .select(q!(|s| s.id));
    assert!(matches!(
        pattern.on(&scope).all(),
        Err(StorageError::Unsupported(_))
    ));
    assert!(matches!(
        pattern.on(&scope.locally(3)).all(),
        Err(StorageError::Unsupported(_))
    ));
    let (found, report) = pattern.on(&scope.locally(4)).measure().all()?;
    assert_eq!(found, expected);
    assert_eq!(
        (report.progress.seen, report.progress.yielded),
        (Some(4), 4)
    );
    let bad = Sample::plan().select(|s| 9 / s.site);
    assert!(matches!(
        bad.on(&table).all(),
        Err(StorageError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        bad.on(&external).all(),
        Err(StorageError::Eval(EvalError::DivisionByZero))
    ));

    let before = input.reads();
    {
        #[cfg(feature = "legacy-traversal")]
        let mut rows = external.select(|s| s.id).rows();
        #[cfg(not(feature = "legacy-traversal"))]
        let mut rows = external.select(|s| s.id).stream();
        assert_eq!(rows.next()?, Some(1));
    }
    assert_eq!(input.open_readers(), 0);
    assert_eq!(input.reads() - before, 1);
    if !create {
        // The upgraded writer must recognize the existing managed schema too.
        db.insert_one(&Sample {
            id: 13,
            site: 0,
            payload: "new".into(),
        })?;
        assert_eq!(table.count()?, 13);
    }
    println!(
        "{found:?} resumed={:?} seen={:?} delivered={} reads={}",
        rest.items,
        report.progress.seen,
        report.progress.yielded,
        input.reads() - before
    );
    Ok(())
}
