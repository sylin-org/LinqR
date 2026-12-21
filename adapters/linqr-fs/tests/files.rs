use futures_util::StreamExt;
use linqr_fs::prelude::*;
use linqr_fs::FeedError;
use linqr_stream::watch_on;
use std::{fs as disk, time::Duration};
use tempfile::{tempdir, TempDir};
use tokio::time::timeout;

fn tree() -> TempDir {
    let dir = tempdir().unwrap();
    let root = dir.path();
    disk::create_dir_all(root.join("nested/deep")).unwrap();
    for (name, value) in [
        ("main.rs", "abc"),
        ("nested/mod.rs", "abcde"),
        ("nested/deep/é.rs", "x"),
        ("other.txt", "abcdef"),
        ("extra.rs.bak", "irrelevant"),
    ] {
        disk::write(root.join(name), value).unwrap();
    }
    dir
}

fn assert_same(a: &Plan<FileEntry>, b: &Plan<FileEntry>) {
    assert_eq!(a.stages(), b.stages());
    assert_eq!(a.arena().nodes(), b.arena().nodes());
    assert_eq!(a.arena().params(), b.arena().params());
    assert_eq!(a.describe(), b.describe());
}

#[test]
fn narrowing_a_source_preserves_each_handle() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let rust = entries.scoped(|f| f.matching("**/*.rs"));
    let nested = rust.scoped(|f| f.matching("nested/**"));
    assert_eq!(entries.count().run().unwrap(), 5);
    assert_eq!(nested.count().run().unwrap(), 2);

    let filter = Permit::from_filter(FileEntry::filter(|f| f.matching("nested/**")));
    let restricted = rust.permit(&Permit::unrestricted()).permit(&filter);
    assert_eq!((&restricted).sum(|f| f.size).run().unwrap(), 6);
    let summary = restricted
        .summarize(|g| (g.count(), g.sum(|f| f.size + 4), g.sum(|f| f.depth)))
        .run()
        .unwrap();
    assert_eq!(summary, (2, 14, 5));
    assert_eq!(rust.count().run().unwrap(), 3);
}

#[tokio::test]
async fn buffered_questions_match_the_same_inventory_in_memory() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let rows = (&entries).all().run().unwrap();
    let scope = FileEntry::filter(|f| f.matching("**/*.rs"));
    let memory = rows.scoped_filter(&scope);
    let files = entries.scoped_filter(&scope);
    let plan = FileEntry::plan().order_by(|f| f.path).skip(1);
    let summary = plan.clone().summarize(|g| (g.count(), g.sum(|f| f.size), g.sum(|f| f.depth)));
    assert_eq!((&files).ask(&summary).run().unwrap(), (&memory).ask(&summary).run().unwrap());
    let selected = plan.select(|f| f.size);
    let expected = (&memory).apply(&selected).all().run().unwrap();
    assert_eq!((&files).apply(&selected).all().run().unwrap(), expected);
    assert_eq!((&files).apply(&selected).one().run().unwrap(), expected.first().copied());
    assert_eq!((&files).apply(&selected).count().run().unwrap(), expected.len());
    assert_eq!((&files).apply(&selected).exists().run().unwrap(), !expected.is_empty());
    assert_eq!((&files).apply(&selected).is_unique().run().unwrap(), expected.len() == 1);
    assert_eq!((&files).apply(&selected).rows().pull(9).await.unwrap().unwrap(), expected);
    let grouped = FileEntry::plan().group_by(|f| f.depth)
        .select(|g| (g.key, g.sum(|f| f.size))).sum(|g| g.1);
    assert_eq!((&files).ask(&grouped).run().unwrap(), 9);
    assert_eq!((&entries).ask(&grouped).run().unwrap(), (&rows).ask(&grouped).run().unwrap());
}

#[tokio::test]
async fn one_predicate_across_every_spelling_and_destination() {
    let dir = tree();
    let files_handle = fs.files(dir.path());
    let files = || &files_handle;
    assert!(files().exists().run().unwrap());
    assert!(files().exists().await.unwrap());
    assert_eq!(files().count().run().unwrap(), 5);

    let pat = "**/*.rs";
    let reference = files().query(|f| f.path.matches(pat)).plan();
    for other in [
        files().query(|f| f.matches(pat)).plan(),
        files().query(|f| f.matching(pat)).plan(),
        files().matching(pat).plan(),
    ] {
        assert_same(&reference, &other);
    }
    // The same predicate must keep its position on either side of a window.
    let window = || files().order_by(|f| f.path).take(1);
    assert_same(
        &window().matching(pat).plan(),
        &window().query(|f| f.path.matches(pat)).plan(),
    );
    assert!(!window().matching(pat).exists().run().unwrap());
    assert!(files()
        .matching(pat)
        .order_by(|f| f.path)
        .take(1)
        .exists()
        .run()
        .unwrap());
    let explicit = files().query(q!(|f| f.path.matches(pat))).plan();
    assert_same(&explicit, &files().query(q!(|f| f.matches(pat))).plan());
    assert_same(&explicit, &files().query(q!(|f| f.matching(pat))).plan());
    // Import the reachable expressions to ignore unused proxy handles.
    assert_same(&FileEntry::plan().then(&reference), &FileEntry::plan().then(&explicit));
    assert_eq!(reference.describe(), explicit.describe());
    assert!(!reference.describe().contains(pat));
    let captured: Vec<_> = files().matching(pat).all().run().unwrap();
    assert_eq!(captured.len(), 3);
    let all = files().all().run().unwrap();
    assert_eq!(all.apply(&reference).count().run().unwrap(), 3);
    assert_eq!(files().apply(&reference).count().run().unwrap(), 3);
    assert_eq!(files().matching("*.rs").count().run().unwrap(), 1);
    assert_eq!(files().matching("nested/?*.rs").count().run().unwrap(), 1);
    assert_eq!(files().matching("**/?.rs").count().run().unwrap(), 1);
    assert_eq!(files().matching(pat).sum(|f| f.size).run().unwrap(), 9);
    assert_eq!(
        files()
            .query(|f| f.matches(pat) && f.size > 2)
            .count()
            .run()
            .unwrap(),
        2
    );
    assert_eq!(
        files()
            .query(|f| f.matches("other.*") || f.matches("**/*.rs"))
            .count()
            .run()
            .unwrap(),
        4
    );
    assert_eq!(files().query(|f| !f.matches(pat)).count().run().unwrap(), 2);
    assert_eq!(
        files()
            .query(|f| f.depth == 1)
            .matching(pat)
            .count()
            .run()
            .unwrap(),
        1
    );
    assert_eq!(fs.directories(dir.path()).all().run().unwrap().len(), 2);
    assert_eq!(Entries::in_dir(dir.path()).all().run().unwrap().len(), 7);

    // Borrowed `&Entries` and `ScopedEntries` isolation across `.or(|_| true)`:
    let dir_entries = Entries::in_dir(dir.path());
    assert_eq!((&dir_entries).count().run().unwrap(), 7);
    let scoped_rs = dir_entries
        .scoped(|f| f.kind == EntryKind::File)
        .scoped(|f| f.path.ends_with(".rs"));
    assert_eq!(
        (&scoped_rs)
            .query(|f| f.size > 100)
            .or(|_| true)
            .count()
            .run()
            .unwrap(),
        3
    );
    assert_eq!(
        (&scoped_rs)
            .order_by(|f| f.path)
            .one()
            .run()
            .unwrap()
            .unwrap()
            .path,
        "main.rs"
    );

    assert!(files().matching("main.rs").exists().run().unwrap());
    assert!(files().matching("*.rs").is_unique().run().unwrap());
    let second = tempdir().unwrap();
    assert!(!fs
        .files(second.path())
        .apply(&reference)
        .exists()
        .run()
        .unwrap());
}

#[tokio::test]
async fn finite_barriers_progress_and_pages() {
    let dir = tree();
    let query = || fs.files(dir.path()).matching("**/*.rs");
    let sizes = query()
        .order_by(|f| f.size.desc())
        .take(2)
        .select(|f| f.size)
        .all()
        .run()
        .unwrap();
    assert_eq!(sizes, [5, 3]);
    let groups = query()
        .group_by(|f| f.depth)
        .select(|g| (g.key, g.count(), g.sum(|f| f.size)))
        .order_by(|g| g.0)
        .all()
        .run()
        .unwrap();
    assert_eq!(groups, [(1, 1, 3), (2, 1, 5), (3, 1, 1)]);

    let mut rows = query().order_by(|f| f.depth).rows();
    assert_eq!(rows.pull_sync(2).unwrap().unwrap().len(), 2);
    assert_eq!(rows.total(), Some(3));
    assert_eq!(rows.pull_sync(2).unwrap().unwrap().len(), 1);
    assert_eq!(rows.percent(), Some(100));

    let mut pages = query().rows().pages(2);
    assert_eq!(pages.next_sync().unwrap().unwrap().len(), 2);
    assert_eq!(pages.total(), None);

    let mut emitted = 0;
    query()
        .rows()
        .monitor(
            Monitor::new()
                .on_item(|_, _| emitted += 1)
                .on_percent(|_| panic!("unknown total")),
        )
        .try_for_each_sync(|_| Ok::<_, FeedError>(()))
        .unwrap();
    assert_eq!(emitted, 3);

    let mut pct = 0;
    query()
        .order_by(|f| f.depth)
        .all()
        .monitor(Monitor::new().on_percent(|p| pct = p))
        .run()
        .unwrap();
    assert_eq!(pct, 100);
}

#[tokio::test]
async fn errors_are_not_exhaustion_and_unsupported_views_fail_before_open() {
    let dir = tree();
    let missing = dir.path().join("absent");
    assert!(matches!(
        fs.files(&missing).all().run(),
        Err(FeedError::Input(std::io::ErrorKind::NotFound, _))
    ));
    assert!(fs.files(&missing).matching("*").count().run().is_err());
    assert!(fs.files(&missing).matching("*").exists().run().is_err());
    assert!(fs.files(&missing).sum(|f| f.size).run().is_err());
    assert!(fs.files(&missing).rows().next_sync().is_err());

    let mut opened = false;
    assert!(matches!(
        fs.files(&missing)
            .changes()
            .rows()
            .monitor(Monitor::new().on_item(|_, _| opened = true))
            .try_for_each(async |_| Ok::<_, FeedError>(()))
            .await,
        Err(linqr::PageError::Source(FeedError::Input(
            std::io::ErrorKind::NotFound,
            _
        )))
    ));
    assert!(!opened);
    assert!(fs.files(&missing).rows().pull_sync(1).is_err());
    assert!(matches!(
        fs.files(&missing).take(5).changes().one().await,
        Err(FeedError::Input(std::io::ErrorKind::InvalidInput, _))
    ));
    assert!(fs
        .files(&missing)
        .changes()
        .take(0)
        .all()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        fs.files(&missing)
            .changes()
            .order_by(|c| c.file.size)
            .all()
            .await
            .unwrap_err(),
        FeedError::UnsupportedSort
    );
}

#[tokio::test]
async fn live_changes_reconcile_membership_on_every_spelling() {
    for spelling in 0..4 {
        let dir = tempdir().unwrap();
        let root = dir.path();
        disk::create_dir(root.join("src")).unwrap();
        let a = root.join("src/a.txt");
        let b = root.join("src/a.rs");
        disk::write(&a, "old").unwrap();
        let source = fs.files(root);
        let query = match spelling {
            0 => source.matching("**/*.rs"),
            1 => source.query(|f| f.matches("**/*.rs")),
            2 => source.query(|f| f.matching("**/*.rs")),
            _ => source.query(|f| f.path.matches("**/*.rs")),
        };
        let mut seen = vec![];
        let run = query
            .query(|f| f.size >= 3)
            .changes()
            .take(5)
            .rows()
            .monitor(
                Monitor::new()
                    .on_start(|facts| {
                        assert_eq!(facts.output_total, None);
                        disk::rename(&a, &b).unwrap();
                    })
                    .on_percent(|_| panic!("a live total is unknown")),
            )
            .try_for_each(async |c| {
                seen.push((c.kind, c.file.size));
                assert_eq!(c.file.path, "src/a.rs");
                match seen.len() {
                    1 => disk::write(&b, "abcdef").unwrap(),
                    2 => disk::write(&b, "x").unwrap(),
                    3 => disk::write(&b, "back").unwrap(),
                    4 => disk::remove_file(&b).unwrap(),
                    _ => {}
                }
                Ok::<_, FeedError>(())
            });
        timeout(Duration::from_secs(15), run)
            .await
            .unwrap()
            .unwrap();
        use ChangeKind::*;
        assert_eq!(
            seen,
            [
                (Added, 3),
                (Updated, 6),
                (Removed, 6),
                (Added, 4),
                (Removed, 4)
            ]
        );
    }
}

#[tokio::test]
async fn initial_rows_are_additions_and_event_streams_are_queryable() {
    let dir = tree();
    let feed = || fs.files(dir.path()).matching("**/*.rs").changes();
    let events = timeout(
        Duration::from_secs(5),
        feed()
            .query(|c| c.kind == ChangeKind::Added && c.file.size >= 3)
            .select(|c| c.file.size)
            .take(2)
            .all(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(events, [3, 5]);
    let mut pages = feed().rows().pages(1);
    let first = timeout(Duration::from_secs(5), pages.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first[0].file.path, "main.rs");
    assert_eq!(pages.percent(), None);
    drop(pages);
    let mut changes = Vec::new();
    let run = fs
        .files(dir.path())
        .matching("**/*.rs")
        .changes()
        .query(|c| c.kind == ChangeKind::Removed)
        .take(1)
        .rows()
        .monitor(Monitor::new().on_start(|_| {
            disk::rename(dir.path().join("main.rs"), dir.path().join("main.txt")).unwrap()
        }))
        .try_for_each(async |c| {
            changes.push(c);
            Ok::<_, FeedError>(())
        });
    timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    assert_eq!(changes[0].kind, ChangeKind::Removed);
    assert_eq!(changes[0].file.path, "main.rs");
}

#[tokio::test]
async fn initial_snapshot_and_live_updates_share_one_subscription() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    disk::write(root.join("before.rs"), "hello").unwrap();
    let mut events = vec![];
    let run = fs
        .files(root)
        .matching("**/*.rs")
        .changes()
        .take(4)
        .rows()
        .monitor(Monitor::new().on_start(|_| {
            disk::write(root.join("during.rs"), "new").unwrap();
        }))
        .try_for_each(async |c| {
            events.push((c.kind, c.file.path));
            if events.len() == 2 {
                disk::rename(root.join("before.rs"), root.join("after.rs")).unwrap();
            }
            Ok::<_, FeedError>(())
        });
    timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        events,
        [
            (ChangeKind::Added, "before.rs".to_owned()),
            (ChangeKind::Added, "during.rs".to_owned()),
            (ChangeKind::Removed, "before.rs".to_owned()),
            (ChangeKind::Added, "after.rs".to_owned()),
        ]
    );
}

#[tokio::test]
async fn notify_deltas_and_watch_on_observe_filesystem_events_without_polling() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    disk::write(root.join("a.rs"), "one").unwrap();

    // 1. Typed `Delta<FileEntry>` stream via `Filter::classify` / `Filter::transition`:
    let mut deltas = fs
        .files(root)
        .matching("**/*.rs")
        .query(|f| f.size >= 3)
        .deltas()
        .take(3);

    let first = timeout(Duration::from_secs(5), deltas.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(first, Delta::Entered(ref f) if f.path == "a.rs" && f.size == 3));

    disk::write(root.join("a.rs"), "updated").unwrap();
    let second = timeout(Duration::from_secs(5), deltas.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        second,
        Delta::Modified { ref before, ref after }
            if before.size == 3 && after.size == 7 && after.path == "a.rs"
    ));

    disk::write(root.join("a.rs"), "x").unwrap();
    let third = timeout(Duration::from_secs(5), deltas.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(third, Delta::Exited(ref f) if f.path == "a.rs" && f.size == 7));
    assert!(deltas.next().await.is_none());

    // 2. `FsSignals` + `linqr_stream::watch_on` re-evaluates only on `notify` invalidation:
    let entries = fs.files(root);
    let total_bytes = FileEntry::plan().sum(|f| f.size);
    let signals = entries.signals().unwrap();
    let mut watched = watch_on(&entries, &total_bytes, signals);

    let initial = timeout(Duration::from_secs(5), watched.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(initial, 1);

    disk::write(root.join("b.rs"), "hello").unwrap();
    let updated = timeout(Duration::from_secs(5), watched.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(updated, 6);
}

#[cfg(unix)]
#[tokio::test]
async fn links_are_entries_and_unrepresentable_paths_fail_the_run() {
    use std::ffi::OsString;
    use std::os::unix::{ffi::OsStringExt, fs::symlink};
    let dir = tempdir().unwrap();
    let outside = tree();
    let link = dir.path().join("other");
    symlink(outside.path(), &link).unwrap();
    assert_eq!(
        fs.entries(dir.path()).all().run().unwrap()[0].kind,
        EntryKind::Symlink
    );
    assert!(!fs.files(dir.path()).exists().run().unwrap());
    assert!(fs.files(&link).all().run().is_err());
    disk::write(dir.path().join(OsString::from_vec(vec![0xff])), "hello").unwrap();
    assert!(matches!(
        fs.files(dir.path()).count().run(),
        Err(FeedError::Input(std::io::ErrorKind::InvalidData, _))
    ));
}

#[test]
fn bounded_counts_preserve_buffered_errors() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let plan = FileEntry::plan().order_by(|f| f.size / (f.size - f.size));
    let err = FeedError::Evaluation(EvalError::DivisionByZero);
    for k in [0, 1, 2, 6] {
        assert_eq!((&entries).apply(&plan).at_least(k).run(), Err(err.clone()));
        assert_eq!(
            (&entries).apply(&plan).take(k).count().run(),
            Err(err.clone())
        );
    }
}

#[test]
fn file_terminals_observe_the_same_window_as_the_inventory() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let rows = (&entries).all().run().unwrap();
    let checked = FileEntry::plan().query(|f| f.size / (f.size - f.size) > 0);
    for plan in [
        FileEntry::plan().query(|f| f.size > 3),
        FileEntry::plan().order_by(|f| f.size).skip(1),
        checked.clone().skip(10),
        checked.take(0),
    ] {
        let p = plan.select(|f| f.size);
        let expected = rows.apply(&p).all().run().map_err(FeedError::Evaluation);
        assert_eq!((&entries).apply(&p).all().run(), expected);
        let page = (&entries).apply(&p).rows().pull_sync(rows.len() + 1);
        assert_eq!(
            page.map(Option::unwrap_or_default),
            expected.map_err(PageError::Source)
        );
        for k in [0, 1, 2, rows.len() + 1] {
            let target = rows
                .apply(&p)
                .take(k)
                .count()
                .run()
                .map(|n| n >= k)
                .map_err(FeedError::Evaluation);
            assert_eq!((&entries).ask(&p.clone().at_least(k)).run(), target);
            assert_eq!(
                (&entries).apply(&p).take(k).count().run().map(|n| n >= k),
                target
            );
            let suffix = u64::plan().take(k);
            assert_eq!(
                (&entries).apply(&p).ask(&suffix.clone().all()).run(),
                (&entries).apply(&p).apply(&suffix).all().run()
            );
        }
    }
}

#[test]
fn a_file_dated_outside_the_nanosecond_range_is_listed_without_a_time() {
    let dir = tree();
    let far = disk::File::options().write(true).open(dir.path().join("other.txt")).unwrap();
    // The year 2302. Nanoseconds in an `i64` end in 2262.
    let dated = std::time::UNIX_EPOCH + Duration::from_secs(332 * 365 * 86_400);
    if far.set_modified(dated).is_err() {
        eprintln!("SKIPPED: this filesystem does not hold a time in 2302");
        return;
    }
    drop(far);

    let entries = &fs.files(dir.path());
    // A query that never looks at the file, or at its time, is not disturbed by it.
    assert_eq!(entries.query(|f| f.matching("**/*.rs")).count().run().unwrap(), 3);
    assert_eq!(entries.count().run().unwrap(), 5);
    // The time is neither before nor after any moment, and can be asked for by its absence.
    let undated = entries.query(|f| f.modified_ns.is_none()).select(|f| f.path).run().unwrap();
    assert_eq!(undated, ["other.txt"]);
    assert_eq!(entries.query(|f| f.modified_ns > Some(0)).count().run().unwrap(), 4);
    assert_eq!(entries.query(|f| f.modified_ns < Some(i64::MAX)).count().run().unwrap(), 4);
}
