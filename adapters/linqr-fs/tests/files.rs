use linqr_fs::prelude::*;
use linqr_fs::FeedError;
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
    assert_eq!(a.arena().nodes, b.arena().nodes);
    assert_eq!(a.arena().params, b.arena().params);
    assert_eq!(a.describe(), b.describe());
}

#[tokio::test]
async fn one_predicate_across_every_spelling_and_destination() {
    let dir = tree();
    let files = || fs.files(dir.path());
    assert!(files().exists().await.unwrap());
    assert_eq!(files().count().await.unwrap(), 5);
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
    assert!(!window().matching(pat).exists().await.unwrap());
    assert!(files()
        .matching(pat)
        .order_by(|f| f.path)
        .take(1)
        .exists()
        .await
        .unwrap());
    let explicit = files().query(q!(|f| f.path.matches(pat))).plan();
    assert_same(&explicit, &files().query(q!(|f| f.matches(pat))).plan());
    assert_same(&explicit, &files().query(q!(|f| f.matching(pat))).plan());
    // Probe capture allocates handles for every field. Explicit capture only
    // allocates the referenced fields. Lowering discards unused handles.
    let lower = |p: &Plan<FileEntry>| {
        linqr_storage::lower_to_physical(None, p, linqr_storage::TerminalDemand::Exists).unwrap()
    };
    assert_eq!(lower(&reference), lower(&explicit));
    assert_eq!(reference.describe(), explicit.describe());
    assert!(!reference.describe().contains(pat));
    let captured: Vec<_> = files().matching(pat).await.unwrap();
    assert_eq!(captured.len(), 3);
    let all = files().all().await.unwrap();
    assert_eq!(all.apply(&reference).count().unwrap(), 3);
    assert_eq!(files().apply(&reference).count().await.unwrap(), 3);
    assert_eq!(files().matching("*.rs").count().await.unwrap(), 1);
    assert_eq!(files().matching("nested/?*.rs").count().await.unwrap(), 1);
    assert_eq!(files().matching("**/?.rs").count().await.unwrap(), 1);
    assert_eq!(files().matching(pat).sum(|f| f.size).await.unwrap(), 9);
    assert_eq!(
        files()
            .query(|f| f.matches(pat) && f.size > 2)
            .count()
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        files()
            .query(|f| f.matches("other.*") || f.matches("**/*.rs"))
            .count()
            .await
            .unwrap(),
        4
    );
    assert_eq!(files().query(|f| !f.matches(pat)).count().await.unwrap(), 2);
    assert_eq!(
        files()
            .query(|f| f.depth == 1)
            .matching(pat)
            .count()
            .await
            .unwrap(),
        1
    );
    assert_eq!(fs.directories(dir.path()).all().await.unwrap().len(), 2);
    assert_eq!(fs.entries(dir.path()).all().await.unwrap().len(), 7);
    assert!(files().matching("main.rs").exists().await.unwrap());
    assert!(files().matching("*.rs").is_unique().await.unwrap());
    let second = tempdir().unwrap();
    assert!(!fs
        .files(second.path())
        .apply(&reference)
        .exists()
        .await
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
        .await
        .unwrap();
    assert_eq!(sizes, [5, 3]);
    let groups = query()
        .group_by(|f| f.depth)
        .select(|g| (g.key, g.count(), g.sum(|f| f.size)))
        .order_by(|g| g.0)
        .all()
        .await
        .unwrap();
    assert_eq!(groups, [(1, 1, 3), (2, 1, 5), (3, 1, 1)]);
    let mut pages = query().order_by(|f| f.depth).paging();
    assert_eq!(pages.pull(2).await.unwrap().unwrap().len(), 2);
    assert_eq!(pages.total(), Some(3));
    assert_eq!(pages.pull(2).await.unwrap().unwrap().len(), 1);
    assert_eq!(pages.percent(), Some(100));
    let mut pages = query().paging();
    assert_eq!(pages.pull(2).await.unwrap().unwrap().len(), 2);
    assert_eq!(pages.total(), None);
    let mut emitted = 0;
    query()
        .on_each(|_| emitted += 1)
        .on_percent(|_| panic!("unknown total"))
        .await
        .unwrap();
    assert_eq!(emitted, 3);
    let mut pct = 0;
    query()
        .order_by(|f| f.depth)
        .on_percent(|p| pct = p)
        .await
        .unwrap();
    assert_eq!(pct, 100);
}

#[tokio::test]
async fn errors_are_not_exhaustion_and_unsupported_views_fail_before_open() {
    let dir = tree();
    let missing = dir.path().join("absent");
    assert!(matches!(
        fs.files(&missing).all().await,
        Err(FeedError::Input(std::io::ErrorKind::NotFound, _))
    ));
    assert!(fs.files(&missing).matching("*").count().await.is_err());
    assert!(fs.files(&missing).matching("*").exists().await.is_err());
    assert!(fs.files(&missing).sum(|f| f.size).await.is_err());
    assert!(fs.files(&missing).watch().await.is_err());
    let mut opened = false;
    assert!(matches!(
        fs.files(&missing)
            .changes()
            .on_start(|_| opened = true)
            .await,
        Err(FeedError::Input(std::io::ErrorKind::NotFound, _))
    ));
    assert!(!opened);
    assert!(fs.files(&missing).paging().pull(1).await.is_err());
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
            .on_start(|facts| {
                assert_eq!(facts.output_total, None);
                disk::rename(&a, &b).unwrap();
            })
            .on_percent(|_| panic!("a live total is unknown"))
            .on_each(|c| {
                seen.push((c.kind, c.file.size));
                assert_eq!(c.file.path, "src/a.rs");
                match seen.len() {
                    1 => disk::write(&b, "abcdef").unwrap(),
                    2 => disk::write(&b, "x").unwrap(),
                    3 => disk::write(&b, "back").unwrap(),
                    4 => disk::remove_file(&b).unwrap(),
                    _ => {}
                }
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
async fn initial_rows_are_optional_and_event_streams_are_queryable() {
    let dir = tree();
    let feed = || {
        fs.files(dir.path())
            .matching("**/*.rs")
            .changes()
            .including_current()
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
    let mut pager = feed().paging();
    let first = timeout(Duration::from_secs(5), pager.pull(1))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first[0].file.path, "main.rs");
    assert_eq!(pager.percent(), None);
    drop(pager);
    let mut changes = Vec::new();
    let run = fs
        .files(dir.path())
        .matching("**/*.rs")
        .changes()
        .take(1)
        .on_start(|_| {
            disk::rename(dir.path().join("main.rs"), dir.path().join("main.txt")).unwrap()
        })
        .on_each(|c| changes.push(c));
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
        .including_current()
        .take(4)
        .on_start(|_| disk::write(root.join("during.rs"), "new").unwrap())
        .on_each(|c| {
            events.push((c.kind, c.file.path));
            if events.len() == 2 {
                disk::rename(root.join("before.rs"), root.join("after.rs")).unwrap();
            }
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
        fs.entries(dir.path()).all().await.unwrap()[0].kind,
        EntryKind::Symlink
    );
    assert!(!fs.files(dir.path()).exists().await.unwrap());
    assert!(fs.files(&link).all().await.is_err());
    disk::write(dir.path().join(OsString::from_vec(vec![0xff])), "hello").unwrap();
    assert!(matches!(
        fs.files(dir.path()).count().await,
        Err(FeedError::Input(std::io::ErrorKind::InvalidData, _))
    ));
}
