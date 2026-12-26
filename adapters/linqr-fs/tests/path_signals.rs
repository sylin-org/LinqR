#![forbid(unsafe_code)]
use futures_util::StreamExt;
use linqr_fs::{FeedError, prelude::*};
use std::{fs as files, io::ErrorKind, time::Duration};
use tokio::time::timeout;

async fn signal(s: &mut PathSignals) {
    assert_eq!(
        timeout(Duration::from_secs(5), s.next()).await.unwrap(),
        Some(())
    );
    // Drain the rest of this operation's event burst before the next mutation.
    timeout(Duration::from_secs(5), async {
        while let Ok(Some(())) = timeout(Duration::from_millis(100), s.next()).await {}
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn follows_name_across_two_replacements_and_recreation() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("item.txt");
    let tmp = dir.path().join("item.tmp");
    let mut signals = fs.file_signals(&target).unwrap();
    for data in ["initial", "edited"] {
        files::write(&target, data).unwrap();
        signal(&mut signals).await;
    }
    for data in ["replacement", "second"] {
        files::write(&tmp, data).unwrap();
        assert!(
            timeout(Duration::from_millis(150), signals.next())
                .await
                .is_err()
        );
        files::rename(&tmp, &target).unwrap();
        signal(&mut signals).await;
    }
    files::remove_file(&target).unwrap();
    signal(&mut signals).await;
    files::write(&target, "new").unwrap();
    signal(&mut signals).await;
    drop(signals);
    dir.close().unwrap();
}
#[tokio::test]
async fn ignores_siblings_and_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let mut signals = fs.file_signals(dir.path().join("record")).unwrap();
    let sibling = dir.path().join("other");
    files::write(&sibling, "data").unwrap();
    files::remove_file(sibling).unwrap();
    files::create_dir(dir.path().join("nested")).unwrap();
    files::write(dir.path().join("nested/record"), "data").unwrap();
    assert!(
        timeout(Duration::from_millis(350), signals.next())
            .await
            .is_err()
    );
    #[cfg(windows)]
    files::write(dir.path().join("RECORD"), "data").unwrap();
    #[cfg(not(windows))]
    files::write(dir.path().join("record"), "data").unwrap();
    signal(&mut signals).await;
}
#[test]
fn invalid_path_and_missing_parent() {
    let dir = tempfile::tempdir().unwrap();
    for path in ["", "/", ".."] {
        assert!(matches!(
            fs.file_signals(path),
            Err(FeedError::Input(ErrorKind::InvalidInput, _))
        ));
    }
    assert!(matches!(
        fs.file_signals(dir.path().join("missing/item")),
        Err(FeedError::Input(ErrorKind::NotFound, _))
    ));
}
