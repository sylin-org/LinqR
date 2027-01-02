use futures_util::StreamExt;
use linqr_fs::FeedError;
use linqr_fs::prelude::*;
use linqr_stream::Follow;
use std::{fs as disk, time::Duration};
use tempfile::{TempDir, tempdir};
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
fn first_on_a_file_inventory_handles_empty_and_populated_directories() {
    let dir = tempdir().unwrap();
    assert!(fs.files(dir.path()).first().unwrap().is_none());
    disk::write(dir.path().join("ticket"), "abc").unwrap();
    assert_eq!(fs.files(dir.path()).first().unwrap().unwrap().size, 3);
}

#[test]
fn narrowing_a_source_preserves_each_handle() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let rust = (&entries).scoped(|f| f.matches("**/*.rs"));
    let nested = rust.scoped(|f| f.matches("nested/**"));
    assert_eq!(entries.count().unwrap(), 5);
    assert_eq!(nested.count().unwrap(), 2);

    let filter = Permit::from(FileEntry::rule(|f| f.matches("nested/**")));
    let restricted = rust.under(&Permit::unrestricted()).under(&filter);
    assert_eq!((&restricted).sum(|f| f.size).unwrap(), 6);
    let summary = restricted
        .aggregate(|g| (g.count(), (g.size + 4).sum(), g.depth.sum()))
        .unwrap();
    assert_eq!(summary, (2, 14, 5));
    assert_eq!(rust.count().unwrap(), 3);
}

#[tokio::test]
async fn buffered_questions_match_the_same_inventory_in_memory() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let rows = (&entries).all().unwrap();
    let scope = FileEntry::rule(|f| f.matches("**/*.rs"));
    let memory = rows.under(&scope);
    let files = (&entries).under(&scope);
    let plan = FileEntry::plan().order_by(|f| f.path).skip(1);
    let summary = plan.aggregate(|g| (g.count(), g.size.sum(), g.depth.sum()));
    assert_eq!(
        (&files).ask(&summary).unwrap(),
        (&memory).ask(&summary).unwrap()
    );
    let selected = plan.select(|f| f.size);
    let expected = selected.on(&memory).all().unwrap();
    assert_eq!(selected.on(&files).all().unwrap(), expected);
    assert_eq!(
        selected.on(&files).first().unwrap(),
        expected.first().copied()
    );
    assert_eq!(selected.on(&files).count().unwrap(), expected.len());
    assert_eq!(selected.on(&files).exists().unwrap(), !expected.is_empty());
    assert_eq!(selected.on(&files).exactly(1).unwrap(), expected.len() == 1);
    assert_eq!(
        selected.on(&files).stream().pull(9).unwrap().unwrap(),
        expected
    );
    let grouped = FileEntry::plan()
        .group_by(|f| f.depth)
        .select(|g| (g.key(), g.size.sum()))
        .sum(|g| g.1);
    assert_eq!((&files).ask(&grouped).unwrap(), 9);
    assert_eq!(
        (&entries).ask(&grouped).unwrap(),
        (&rows).ask(&grouped).unwrap()
    );
}

#[tokio::test]
async fn one_predicate_across_every_spelling_and_destination() {
    let dir = tree();
    let files_handle = fs.files(dir.path());
    let files = || &files_handle;
    assert!(files().exists().unwrap());
    assert_eq!(files().count().unwrap(), 5);

    let pat = "**/*.rs";
    let rust = FileEntry::rule(|f| f.matches(pat));
    let reference = files().query(|f| f.path.matches(pat)).plan();
    for other in [
        files().query(|f| f.matches(pat)).plan(),
        files().query(rust.test()).plan(),
        rust.on(files()).plan(),
    ] {
        assert_same(&reference, &other);
    }
    // The same predicate must keep its position on either side of a window.
    let window = || files().order_by(|f| f.path).take(1);
    assert_same(
        &window().query(|f| f.matches(pat)).plan(),
        &window().query(|f| f.path.matches(pat)).plan(),
    );
    assert!(!window().query(|f| f.matches(pat)).exists().unwrap());
    assert!(
        files()
            .query(|f| f.matches(pat))
            .order_by(|f| f.path)
            .take(1)
            .exists()
            .unwrap()
    );
    let explicit = files().query(q!(|f| f.path.matches(pat))).plan();
    assert_same(&explicit, &files().query(q!(|f| f.matches(pat))).plan());
    // Import the reachable expressions to ignore unused proxy handles.
    assert_same(
        &FileEntry::plan().then(&reference),
        &FileEntry::plan().then(&explicit),
    );
    assert_eq!(reference.describe(), explicit.describe());
    assert!(!reference.describe().contains(pat));
    let captured: Vec<_> = files().query(|f| f.matches(pat)).all().unwrap();
    assert_eq!(captured.len(), 3);
    let all = files().all().unwrap();
    let pattern = String::from(pat);
    assert_eq!(all.query(|f| f.matches(&pattern)).count().unwrap(), 3);
    assert_eq!(reference.on(&all).count().unwrap(), 3);
    assert_eq!(reference.on(files()).count().unwrap(), 3);
    assert_eq!(files().query(|f| f.matches("*.rs")).count().unwrap(), 1);
    assert_eq!(
        files()
            .query(|f| f.matches("nested/?*.rs"))
            .count()
            .unwrap(),
        1
    );
    assert_eq!(files().query(|f| f.matches("**/?.rs")).count().unwrap(), 1);
    assert_eq!(
        files().query(|f| f.matches(pat)).sum(|f| f.size).unwrap(),
        9
    );
    assert_eq!(
        files()
            .query(|f| f.matches(pat) && f.size > 2)
            .count()
            .unwrap(),
        2
    );
    assert_eq!(
        files()
            .query(|f| f.matches("other.*") || f.matches("**/*.rs"))
            .count()
            .unwrap(),
        4
    );
    assert_eq!(files().query(|f| !f.matches(pat)).count().unwrap(), 2);
    assert_eq!(
        files()
            .query(|f| f.depth == 1)
            .query(|f| f.matches(pat))
            .count()
            .unwrap(),
        1
    );
    assert_eq!(fs.directories(dir.path()).all().unwrap().len(), 2);
    assert_eq!(Entries::in_dir(dir.path()).all().unwrap().len(), 7);

    // Borrowed `&Entries` and `ScopedEntries` isolation across `.query(|_| true)`:
    let dir_entries = Entries::in_dir(dir.path());
    assert_eq!((&dir_entries).count().unwrap(), 7);
    let scoped_rs = dir_entries
        .scoped(|f| f.kind == EntryKind::File)
        .scoped(|f| f.path.ends_with(".rs"));
    assert_eq!((&scoped_rs).query(|_| true).count().unwrap(), 3);
    assert_eq!(
        (&scoped_rs)
            .order_by(|f| f.path)
            .first()
            .unwrap()
            .unwrap()
            .path,
        "main.rs"
    );

    assert!(files().query(|f| f.matches("main.rs")).exists().unwrap());
    assert!(files().query(|f| f.matches("*.rs")).exactly(1).unwrap());
    let second = tempdir().unwrap();
    assert!(!reference.on(&fs.files(second.path())).exists().unwrap());
}

#[tokio::test]
async fn finite_barriers_progress_and_pages() {
    let dir = tree();
    let query = || fs.files(dir.path()).query(|f| f.matches("**/*.rs"));
    let sizes = query()
        .order_by(|f| f.size.desc())
        .take(2)
        .select(|f| f.size)
        .all()
        .unwrap();
    assert_eq!(sizes, [5, 3]);
    let groups = query()
        .group_by(|f| f.depth)
        .select(|g| (g.key(), g.count(), g.size.sum()))
        .order_by(|g| g.0)
        .all()
        .unwrap();
    assert_eq!(groups, [(1, 1, 3), (2, 1, 5), (3, 1, 1)]);

    let mut rows = query().order_by(|f| f.depth).stream();
    assert_eq!(rows.pull(2).unwrap().unwrap().len(), 2);
    assert_eq!(rows.total(), Some(3));
    assert_eq!(rows.pull(2).unwrap().unwrap().len(), 1);
    assert_eq!(rows.percent(), Some(100));

    let mut pages = query().chunks(2).unwrap();
    assert_eq!(pages.next().unwrap().unwrap().len(), 2);
    assert_eq!(pages.total(), None);

    let mut emitted = 0;
    query()
        .observe(
            Monitor::new()
                .on_item(|_, _| emitted += 1)
                .on_percent(|_| panic!("unknown total")),
        )
        .for_each(|_| {})
        .unwrap();
    assert_eq!(emitted, 3);

    let mut pct = 0;
    query()
        .order_by(|f| f.depth)
        .observe(Monitor::new().on_percent(|p| pct = p))
        .all()
        .unwrap();
    assert_eq!(pct, 100);
}

#[tokio::test]
async fn errors_are_not_exhaustion_and_unsupported_views_fail_before_open() {
    let dir = tree();
    let missing = dir.path().join("absent");
    assert!(matches!(
        fs.files(&missing).all(),
        Err(FeedError::Input(std::io::ErrorKind::NotFound, _))
    ));
    assert!(
        fs.files(&missing)
            .query(|f| f.matches("*"))
            .count()
            .is_err()
    );
    assert!(
        fs.files(&missing)
            .query(|f| f.matches("*"))
            .exists()
            .is_err()
    );
    assert!(fs.files(&missing).sum(|f| f.size).is_err());
    assert!(fs.files(&missing).stream().next().is_err());

    let mut opened = false;
    assert!(matches!(
        fs.files(&missing)
            .changes()
            .observe(Monitor::new().on_item(|_, _| opened = true))
            .for_each(async |_| {})
            .await,
        Err(FeedError::Input(std::io::ErrorKind::NotFound, _))
    ));
    assert!(!opened);
    assert!(fs.files(&missing).stream().pull(1).is_err());
    assert!(matches!(
        fs.files(&missing)
            .take(5)
            .changes()
            .ask(&linqr_fs::Change::plan().first())
            .await,
        Err(FeedError::Input(std::io::ErrorKind::InvalidInput, _))
    ));
    assert!(
        fs.files(&missing)
            .changes()
            .take(0)
            .all()
            .await
            .unwrap()
            .is_empty()
    );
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
            0 => source.query(q!(|f| f.matches("**/*.rs"))),
            1 => source.query(|f| f.matches("**/*.rs")),
            2 => source.query(FileEntry::rule(|f| f.matches("**/*.rs")).test()),
            _ => source.query(|f| f.path.matches("**/*.rs")),
        };
        let mut seen = vec![];
        let run = query
            .query(|f| f.size >= 3)
            .changes()
            .take(5)
            .observe(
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
    let feed = || {
        fs.files(dir.path())
            .query(|f| f.matches("**/*.rs"))
            .changes()
    };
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
    let mut pages = feed().chunks(1).unwrap();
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
        .query(|f| f.matches("**/*.rs"))
        .changes()
        .query(|c| c.kind == ChangeKind::Removed)
        .take(1)
        .observe(Monitor::new().on_start(|_| {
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
        .query(|f| f.matches("**/*.rs"))
        .changes()
        .take(4)
        .observe(Monitor::new().on_start(|_| {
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
async fn notify_deltas_and_follow_observe_filesystem_events_without_polling() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    disk::write(root.join("a.rs"), "one").unwrap();

    // 1. Typed `Delta<FileEntry>` stream via `Delta::matching`:
    let mut deltas = fs
        .files(root)
        .query(|f| f.matches("**/*.rs"))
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

    // 2. `FsSignals` + `linqr_stream::follow` re-evaluates only on `notify` invalidation:
    let entries = fs.files(root);
    let total_bytes = FileEntry::plan().sum(|f| f.size);
    let signals = entries.signals().unwrap();
    let mut watched = (&entries).follow(signals).ask(&total_bytes);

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
        fs.entries(dir.path()).all().unwrap()[0].kind,
        EntryKind::Symlink
    );
    assert!(!fs.files(dir.path()).exists().unwrap());
    assert!(fs.files(&link).all().is_err());
    disk::write(dir.path().join(OsString::from_vec(vec![0xff])), "hello").unwrap();
    assert!(matches!(
        fs.files(dir.path()).count(),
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
        assert_eq!(plan.on(&entries).at_least(k), Err(err.clone()));
        assert_eq!(plan.on(&entries).take(k).count(), Err(err.clone()));
    }
}

#[test]
fn file_terminals_observe_the_same_window_as_the_inventory() {
    let dir = tree();
    let entries = fs.files(dir.path());
    let rows = (&entries).all().unwrap();
    let checked = FileEntry::plan().query(|f| f.size / (f.size - f.size) > 0);
    for plan in [
        FileEntry::plan().query(|f| f.size > 3),
        FileEntry::plan().order_by(|f| f.size).skip(1),
        checked.skip(10),
        checked.take(0),
    ] {
        let p = plan.select(|f| f.size);
        let expected = p.on(&rows).all().map_err(FeedError::Evaluation);
        assert_eq!(p.on(&entries).all(), expected);
        let page = p.on(&entries).stream().pull(rows.len() + 1);
        assert_eq!(
            page.map(Option::unwrap_or_default),
            expected.map_err(PageError::Source)
        );
        for k in [0, 1, 2, rows.len() + 1] {
            let target = p
                .on(&rows)
                .take(k)
                .count()
                .map(|n| n >= k)
                .map_err(FeedError::Evaluation);
            assert_eq!((&entries).ask(&p.at_least(k)), target);
            assert_eq!(p.on(&entries).take(k).count().map(|n| n >= k), target);
            let suffix = u64::plan().take(k);
            assert_eq!(
                p.on(&entries).ask(&suffix.all()),
                p.on(&entries).then(&suffix).all()
            );
        }
    }
}

#[test]
fn a_file_dated_outside_the_nanosecond_range_is_listed_without_a_time() {
    let dir = tree();
    let far = disk::File::options()
        .write(true)
        .open(dir.path().join("other.txt"))
        .unwrap();
    // The year 2302. Nanoseconds in an `i64` end in 2262.
    let dated = std::time::UNIX_EPOCH + Duration::from_secs(332 * 365 * 86_400);
    if far.set_modified(dated).is_err() {
        eprintln!("SKIPPED: this filesystem does not hold a time in 2302");
        return;
    }
    drop(far);

    let entries = &fs.files(dir.path());
    // A query that never looks at the file, or at its time, is not disturbed by it.
    assert_eq!(entries.query(|f| f.matches("**/*.rs")).count().unwrap(), 3);
    assert_eq!(entries.count().unwrap(), 5);
    // The time is neither before nor after any moment, and can be asked for by its absence.
    let undated = entries
        .query(|f| f.modified_ns.is_none())
        .select(|f| f.path)
        .all()
        .unwrap();
    assert_eq!(undated, ["other.txt"]);
    assert_eq!(
        entries.query(|f| f.modified_ns > Some(0)).count().unwrap(),
        4
    );
    assert_eq!(
        entries
            .query(|f| f.modified_ns < Some(i64::MAX))
            .count()
            .unwrap(),
        4
    );
}

#[test]
fn exact_totals_count_selected_files_on_each_handle() {
    let dir = tree();
    let files = fs.files(dir.path());
    let mut rows = (&files)
        .query(|f| f.matches("**/*.rs"))
        .with_total()
        .stream();
    assert!(rows.next().unwrap().is_some());
    assert_eq!(rows.total(), Some(3));
    let scoped = (&files).under(&FileEntry::rule(|f| f.size > 1));
    let mut selected = (&scoped)
        .query(|f| f.matches("**/*.rs"))
        .with_total()
        .stream();
    assert!(selected.next().unwrap().is_some());
    assert_eq!(selected.total(), Some(2));
}

#[tokio::test]
async fn owned_watchers_keep_the_sealed_input() {
    use linqr::scoped::NarrowScope;
    let dir = tree();
    let sealed = ScopeExt::seal(fs.files(dir.path()), &FileEntry::rule(|f| f.size == 3));
    let owned = sealed.into_owned_source();
    assert_eq!(
        owned
            .clone()
            .query(|f| f.matches("**/*.rs"))
            .count()
            .unwrap(),
        1
    );
    let change = owned.clone().changes().take(1).all().await.unwrap();
    assert_eq!(change[0].file.name, "main.rs");
    let mut delta = owned.query(|f| f.matches("**/*.rs")).deltas().take(1);
    let item = timeout(Duration::from_secs(5), delta.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(item, Delta::Entered(f) if f.name == "main.rs"));
}

#[test]
fn file_and_stream_imports_keep_both_change_apis_in_scope() {
    use linqr_fs::prelude::*;
    use linqr_stream::*;
    fn accepts_files(_: impl FileChanges) {}
    accepts_files(fs.files("."));
    let _: Option<Changes<(), ()>> = None;
}
