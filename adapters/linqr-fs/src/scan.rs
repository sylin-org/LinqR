use super::{Change, ChangeKind, Entries, EntryKind, FileEntry};
use linqr::ir::LogicalPlan;
use linqr::streaming::StreamingStages;
use linqr_stream::{FeedError, RowStream};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::mpsc::{channel, Receiver as Rows, Sender};

fn error(kind: ErrorKind, msg: impl ToString) -> FeedError {
    FeedError::Input(kind, msg.to_string())
}
fn io_error(path: &Path, e: io::Error) -> FeedError {
    error(e.kind(), format!("{}: {e}", path.display()))
}
fn text(path: &Path) -> Result<&str, FeedError> {
    path.to_str()
        .ok_or_else(|| error(ErrorKind::InvalidData, format!("non-UTF-8 path {path:?}")))
}

impl Entries {
    fn validate_root(&self) -> Result<(), FeedError> {
        let meta = self
            .root
            .symlink_metadata()
            .map_err(|e| io_error(&self.root, e))?;
        if !meta.is_dir() {
            return Err(error(
                ErrorKind::InvalidInput,
                "root must be a directory, not a file or symlink",
            ));
        }
        Ok(())
    }

    /// Walk either the descendants of the root or one invalidated path and
    /// its subtree. Every node is classified with `symlink_metadata`, so a
    /// link is emitted as an entry and is never traversed.
    fn walk<T>(
        &self,
        start: &Path,
        include_start: bool,
        out: &Sender<Message<T>>,
        mut emit: impl FnMut(FileEntry) -> Result<bool, FeedError>,
    ) -> Result<(), FeedError> {
        let relative_start = start.strip_prefix(&self.root).map_err(|_| {
            error(
                ErrorKind::InvalidData,
                "watcher returned a path outside the root",
            )
        })?;
        let start_depth = relative_start.components().count() as u32;
        let mut stack = vec![(start.to_owned(), start_depth, include_start)];
        while let Some((path, depth, emit_self)) = stack.pop() {
            if out.is_closed() {
                break;
            }
            let meta = match path.symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                res => res.map_err(|e| io_error(&path, e))?,
            };
            let kind = if meta.file_type().is_symlink() {
                EntryKind::Symlink
            } else if meta.is_dir() {
                EntryKind::Directory
            } else if meta.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            if kind == EntryKind::Directory {
                let children = match std::fs::read_dir(&path) {
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    res => res.map_err(|e| io_error(&path, e))?,
                };
                for child in children {
                    let child = match child {
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        res => res.map_err(|e| io_error(&path, e))?,
                    };
                    stack.push((child.path(), depth + 1, true));
                }
            }
            if !emit_self {
                continue;
            }
            if self.kind.is_some_and(|wanted| wanted != kind) {
                continue;
            }
            let relative = path.strip_prefix(&self.root).expect("contained path");
            let name = relative.file_name().unwrap_or_default();
            let path_text = text(relative)?.replace(std::path::MAIN_SEPARATOR, "/");
            let name = text(Path::new(name))?.to_owned();
            let extension = relative
                .extension()
                .and_then(|x| x.to_str())
                .map(str::to_owned);
            let modified_ns = meta
                .modified()
                .ok()
                .map(|t| {
                    let ns = match t.duration_since(UNIX_EPOCH) {
                        Ok(d) => d.as_nanos() as i128,
                        Err(e) => -(e.duration().as_nanos() as i128),
                    };
                    i64::try_from(ns).map_err(|_| {
                        error(ErrorKind::InvalidData, "timestamp outside nanosecond range")
                    })
                })
                .transpose()?;
            let size = if meta.is_file() { meta.len() } else { 0 };
            if !emit(FileEntry {
                path: path_text,
                name,
                extension,
                kind,
                depth,
                size,
                modified_ns,
                readonly: meta.permissions().readonly(),
            })? {
                return Ok(());
            }
        }
        Ok(())
    }
}

enum Message<T> {
    Ready,
    Row(T),
    Error(FeedError),
    End,
}
type Start<T> = Box<
    dyn FnOnce(Sender<Message<T>>, bool, SyncSender<()>, Receiver<()>) -> Result<(), FeedError>
        + Send,
>;

/// A lazy, bounded producer. The consumer dropping its receiver interrupts
/// blocked sends, and the wake channel interrupts an idle subscription.
pub struct Input<T> {
    launch: Option<Start<T>>,
    rows: Option<Rows<Message<T>>>,
    wake: Option<SyncSender<()>>,
    opened: bool,
    pub(super) include_current: bool,
}

impl<T> Drop for Input<T> {
    fn drop(&mut self) {
        if let Some(rows) = &mut self.rows {
            rows.close();
        }
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }
}

impl<T: Send + 'static> Input<T> {
    fn new(start: Start<T>) -> Self {
        Self {
            launch: Some(start),
            rows: None,
            wake: None,
            opened: false,
            include_current: false,
        }
    }
    fn receive(&mut self, cx: &mut Context<'_>) -> Poll<Result<Message<T>, FeedError>> {
        if let Some(start) = self.launch.take() {
            let (tx, rx) = channel(32);
            let (wake, signals) = sync_channel(1);
            self.wake = Some(wake.clone());
            self.rows = Some(rx);
            let include = self.include_current;
            std::thread::Builder::new()
                .name("linqr-fs".into())
                .spawn(move || {
                    let end = match start(tx.clone(), include, wake, signals) {
                        Ok(()) => Message::End,
                        Err(e) => Message::Error(e),
                    };
                    let _ = tx.blocking_send(end);
                })
                .map_err(|e| error(e.kind(), e))?;
        }
        self.rows
            .as_mut()
            .expect("worker started")
            .poll_recv(cx)
            .map(|msg| match msg {
                Some(Message::Error(e)) => Err(e),
                Some(other) => Ok(other),
                None => Err(error(
                    ErrorKind::BrokenPipe,
                    "filesystem worker stopped unexpectedly",
                )),
            })
    }
}
impl<T: Send + 'static> RowStream for Input<T> {
    type Item = T;
    fn poll_open(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), FeedError>> {
        if !self.opened {
            match std::task::ready!(self.receive(cx))? {
                Message::Ready => self.opened = true,
                _ => unreachable!("worker starts with Ready or Error"),
            }
        }
        Poll::Ready(Ok(()))
    }
    fn poll_row(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<T>, FeedError>> {
        std::task::ready!(self.as_mut().poll_open(cx))?;
        self.receive(cx).map(|m| {
            m.map(|m| match m {
                Message::Row(row) => Some(row),
                Message::End => None,
                _ => unreachable!("worker ready"),
            })
        })
    }
}

impl Input<FileEntry> {
    pub(super) fn scan(entries: Entries) -> Self {
        Self::new(Box::new(move |tx, _, _, _| {
            entries.validate_root()?;
            if tx.blocking_send(Message::Ready).is_err() {
                return Ok(());
            }
            entries.walk(&entries.root, false, &tx, |f| {
                Ok(tx.blocking_send(Message::Row(f)).is_ok())
            })
        }))
    }
}

type Inventory = BTreeMap<String, FileEntry>;

fn safe_invalidation_path(entries: &Entries, path: &Path) -> Result<PathBuf, FeedError> {
    let relative = path.strip_prefix(&entries.root).map_err(|_| {
        error(
            ErrorKind::InvalidData,
            "watcher returned a path outside the root",
        )
    })?;
    let components: Vec<_> = relative.components().collect();
    let mut current = entries.root.clone();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        if index + 1 == components.len() {
            break;
        }
        match current.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(current),
            Err(e) => return Err(io_error(&current, e)),
        }
    }
    Ok(current)
}

fn path_key(entries: &Entries, path: &Path) -> Result<String, FeedError> {
    let relative = path.strip_prefix(&entries.root).map_err(|_| {
        error(
            ErrorKind::InvalidData,
            "watcher returned a path outside the root",
        )
    })?;
    Ok(text(relative)?.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn take_affected(inventory: &mut Inventory, exact: &str) -> Inventory {
    let mut affected = Inventory::new();
    if let Some(entry) = inventory.remove(exact) {
        affected.insert(exact.to_owned(), entry);
    }
    if !exact.is_empty() {
        let prefix = format!("{exact}/");
        let keys: Vec<_> = inventory
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(entry) = inventory.remove(&key) {
                affected.insert(key, entry);
            }
        }
    }
    affected
}

fn selected_inventory(
    entries: &Entries,
    start: &Path,
    include_start: bool,
    tx: &Sender<Message<Change>>,
    selection: &mut StreamingStages<FileEntry>,
) -> Result<Inventory, FeedError> {
    let mut inventory = Inventory::new();
    entries.walk(start, include_start, tx, |file| {
        if selection.accept(&file)? {
            inventory.insert(file.path.clone(), file);
        }
        Ok(true)
    })?;
    Ok(inventory)
}

fn merge_delta(
    remaining: &mut Inventory,
    mut old: Inventory,
    current: Inventory,
) -> (Inventory, BTreeMap<String, (ChangeKind, FileEntry)>) {
    let mut removed = Inventory::new();
    let mut upserts = BTreeMap::new();
    for (key, file) in current {
        match old.remove(&key) {
            Some(previous) if previous == file => {
                remaining.insert(key, file);
            }
            Some(_) => {
                upserts.insert(key.clone(), (ChangeKind::Updated, file.clone()));
                remaining.insert(key, file);
            }
            None => {
                upserts.insert(key.clone(), (ChangeKind::Added, file.clone()));
                remaining.insert(key, file);
            }
        }
    }
    removed.extend(old);
    (removed, upserts)
}

fn reconcile(
    entries: &Entries,
    tx: &Sender<Message<Change>>,
    selection: &mut StreamingStages<FileEntry>,
    previous: &mut Inventory,
    affected: Vec<PathBuf>,
    full_rescan: bool,
    send: &impl Fn(ChangeKind, &FileEntry) -> bool,
) -> Result<(), FeedError> {
    entries.validate_root()?;
    if full_rescan {
        let current = selected_inventory(entries, &entries.root, false, tx, selection)?;
        let old = std::mem::take(previous);
        let (removed, upserts) = merge_delta(previous, old, current);
        for old in removed.values() {
            if !send(ChangeKind::Removed, old) {
                return Ok(());
            }
        }
        for (kind, file) in upserts.values() {
            if !send(*kind, file) {
                return Ok(());
            }
        }
        return Ok(());
    }

    let mut paths = affected;
    paths.sort();
    paths.dedup();
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !path.starts_with(&entries.root) {
            return reconcile(entries, tx, selection, previous, Vec::new(), true, send);
        }
        let path = safe_invalidation_path(entries, &path)?;
        if path == entries.root {
            return reconcile(entries, tx, selection, previous, Vec::new(), true, send);
        }
        // The event count is bounded; this prunes nested duplicate paths while
        // keeping filesystem and inventory work proportional to affected roots.
        if !roots.iter().any(|root| path.starts_with(root)) {
            roots.push(path);
        }
    }

    let mut removed = Inventory::new();
    let mut upserts = BTreeMap::new();
    for path in roots {
        let exact = path_key(entries, &path)?;
        let old = take_affected(previous, &exact);
        let current = selected_inventory(entries, &path, true, tx, selection)?;
        let (mut old_removed, mut new_rows) = merge_delta(previous, old, current);
        removed.append(&mut old_removed);
        upserts.append(&mut new_rows);
    }

    // BTreeMaps keep deterministic path order without sorting a second time.
    for old in removed.values() {
        if !send(ChangeKind::Removed, old) {
            return Ok(());
        }
    }
    for (kind, file) in upserts.values() {
        if !send(*kind, file) {
            return Ok(());
        }
    }
    Ok(())
}

const INVALIDATION_CAPACITY: usize = 64;
const RECOVERY_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Invalidation {
    paths: Vec<PathBuf>,
}

struct RootHub {
    subscribers: Subscribers,
    next_subscriber: AtomicUsize,
    // Keeping the watcher in the hub shares the OS registration between live
    // subscriptions with the same canonical root.
    _watcher: notify::RecommendedWatcher,
}

struct Subscriber {
    id: usize,
    invalidations: SyncSender<Invalidation>,
    overflow: Arc<AtomicBool>,
    wake: SyncSender<()>,
}
type Subscribers = Arc<Mutex<Vec<Subscriber>>>;

static ROOT_HUBS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<RootHub>>>> = OnceLock::new();

fn enqueue_invalidation(
    tx: &SyncSender<Invalidation>,
    overflow: &AtomicBool,
    paths: Vec<PathBuf>,
) -> bool {
    if paths.is_empty() || paths.len() > INVALIDATION_CAPACITY {
        overflow.store(true, Ordering::Release);
        return true;
    }
    match tx.try_send(Invalidation { paths }) {
        Ok(()) => true,
        Err(std::sync::mpsc::TrySendError::Full(_)) => {
            overflow.store(true, Ordering::Release);
            true
        }
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
    }
}

struct RootSubscription {
    hub: Arc<RootHub>,
    id: usize,
}
impl Drop for RootSubscription {
    fn drop(&mut self) {
        self.hub
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|subscriber| subscriber.id != self.id);
    }
}

fn root_hub(
    root: &Path,
    wake: SyncSender<()>,
) -> Result<
    (
        RootSubscription,
        Receiver<Invalidation>,
        Arc<AtomicBool>,
        PathBuf,
    ),
    FeedError,
> {
    let canonical = std::fs::canonicalize(root).map_err(|e| io_error(root, e))?;
    let registry = ROOT_HUBS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut registry = registry.lock().unwrap_or_else(|e| e.into_inner());
    registry.retain(|_, hub| hub.strong_count() > 0);
    let hub = if let Some(hub) = registry.get(&canonical).and_then(Weak::upgrade) {
        hub
    } else {
        let subscribers: Subscribers = Arc::new(Mutex::new(Vec::new()));
        let targets = Arc::clone(&subscribers);
        let callback = move |event: notify::Result<notify::Event>| {
            let mut targets = targets.lock().unwrap_or_else(|e| e.into_inner());
            targets.retain(|subscriber| {
                let paths = match &event {
                    Ok(event)
                        if matches!(event.kind, EventKind::Access(_)) && !event.need_rescan() =>
                    {
                        return true
                    }
                    Ok(event) if !event.need_rescan() => event
                        .paths
                        .iter()
                        .take(INVALIDATION_CAPACITY + 1)
                        .cloned()
                        .collect::<Vec<_>>(),
                    _ => {
                        subscriber.overflow.store(true, Ordering::Release);
                        Vec::new()
                    }
                };
                let alive =
                    enqueue_invalidation(&subscriber.invalidations, &subscriber.overflow, paths);
                let _ = subscriber.wake.try_send(());
                alive
            });
        };
        let config = notify::Config::default().with_follow_symlinks(false);
        let mut watcher = notify::RecommendedWatcher::new(callback, config)
            .map_err(|e| error(ErrorKind::Other, e))?;
        watcher
            .watch(&canonical, RecursiveMode::Recursive)
            .map_err(|e| error(ErrorKind::Other, e))?;
        let hub = Arc::new(RootHub {
            subscribers,
            next_subscriber: AtomicUsize::new(0),
            _watcher: watcher,
        });
        registry.insert(canonical.clone(), Arc::downgrade(&hub));
        hub
    };
    let (tx, rx) = sync_channel(INVALIDATION_CAPACITY);
    let overflow = Arc::new(AtomicBool::new(false));
    let id = hub.next_subscriber.fetch_add(1, Ordering::Relaxed);
    hub.subscribers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Subscriber {
            id,
            invalidations: tx,
            overflow: Arc::clone(&overflow),
            wake,
        });
    Ok((RootSubscription { hub, id }, rx, overflow, canonical))
}

impl Input<Change> {
    pub(super) fn changes(entries: Entries, plan: LogicalPlan<FileEntry>) -> Self {
        Self::new(Box::new(move |tx, include, wake, signals| {
            plan.validate()
                .map_err(|error| FeedError::Evaluation(error))?;
            if !plan.is_filter_only() {
                return Err(error(
                    ErrorKind::InvalidInput,
                    "changes requires a filter-only selection; put event windows after changes()",
                ));
            }
            let mut selection = StreamingStages::new(plan).expect("filters are streaming");
            entries.validate_root()?;
            // Register before the baseline. Events racing with the walk stay
            // queued and are applied after the initial set has been delivered.
            let (_subscription, invalidations, overflow, canonical) =
                root_hub(&entries.root, wake)?;
            let entries = Entries {
                root: canonical,
                kind: entries.kind,
            };
            let mut previous =
                selected_inventory(&entries, &entries.root, false, &tx, &mut selection)?;
            if tx.blocking_send(Message::Ready).is_err() {
                return Ok(());
            }
            let send = |kind, file: &FileEntry| {
                tx.blocking_send(Message::Row(Change {
                    kind,
                    file: file.clone(),
                }))
                .is_ok()
            };
            if include {
                for f in previous.values() {
                    if !send(ChangeKind::Added, f) {
                        return Ok(());
                    }
                }
            }
            let mut last_recovery = std::time::Instant::now();
            while !tx.is_closed() {
                if tx.is_closed() {
                    break;
                }
                let signaled = signals.recv_timeout(RECOVERY_INTERVAL).is_ok();
                if tx.is_closed() {
                    break;
                }
                let message = invalidations.try_recv();
                let mut affected = Vec::new();
                let mut full_rescan = overflow.swap(false, Ordering::AcqRel)
                    || last_recovery.elapsed() >= RECOVERY_INTERVAL;
                let received = message.is_ok();
                if let Ok(event) = message {
                    affected.extend(event.paths);
                }
                if !received && !full_rescan && !signaled {
                    continue;
                }
                // Coalesce an OS notification burst before reading metadata.
                // This avoids reporting an intermediate truncate/write state
                // as a removal followed by an addition.
                if received {
                    std::thread::sleep(Duration::from_millis(20));
                    while let Ok(event) = invalidations.try_recv() {
                        affected.extend(event.paths);
                    }
                    full_rescan |= overflow.swap(false, Ordering::AcqRel);
                }
                if full_rescan {
                    last_recovery = std::time::Instant::now();
                }
                reconcile(
                    &entries,
                    &tx,
                    &mut selection,
                    &mut previous,
                    affected,
                    full_rescan,
                    &send,
                )?;
            }
            Ok(())
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Instant;

    #[test]
    fn subscriptions_share_one_root_watcher_and_receive_bounded_invalidations() {
        let dir = tempfile::tempdir().unwrap();
        let (wake1, _signals1) = sync_channel(1);
        let (wake2, _signals2) = sync_channel(1);
        let (first, rx1, _, _) = root_hub(dir.path(), wake1).unwrap();
        let (second, rx2, _, _) = root_hub(dir.path(), wake2).unwrap();
        assert!(Arc::ptr_eq(&first.hub, &second.hub));
        fs::write(dir.path().join("new.txt"), "content").unwrap();
        for rx in [&rx1, &rx2] {
            let deadline = Instant::now() + Duration::from_secs(5);
            let event = loop {
                if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
                    break event;
                }
                assert!(
                    Instant::now() < deadline,
                    "watcher did not publish an invalidation"
                );
            };
            assert!(event.paths.iter().any(|path| path.ends_with("new.txt")));
        }
        assert_eq!(first.hub.subscribers.lock().unwrap().len(), 2);
        drop(second);
        assert_eq!(first.hub.subscribers.lock().unwrap().len(), 1);
        drop(first);
    }

    #[test]
    fn subtree_refresh_visits_only_the_invalidated_branch() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("changed/nested")).unwrap();
        fs::create_dir_all(dir.path().join("untouched/deep")).unwrap();
        fs::write(dir.path().join("changed/nested/a.rs"), "a").unwrap();
        fs::write(dir.path().join("untouched/deep/b.rs"), "b").unwrap();
        let entries = Entries {
            root: dir.path().to_owned(),
            kind: None,
        };
        let (tx, _rx) = channel::<Message<FileEntry>>(8);
        let mut visited = Vec::new();
        entries
            .walk(&dir.path().join("changed"), true, &tx, |entry| {
                visited.push(entry.path);
                Ok(true)
            })
            .unwrap();
        visited.sort();
        assert_eq!(
            visited,
            ["changed", "changed/nested", "changed/nested/a.rs"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn parent_replaced_by_symlink_is_scanned_as_a_link_not_followed() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("branch/deep")).unwrap();
        fs::write(root.path().join("branch/deep/old.txt"), "old").unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        fs::remove_dir_all(root.path().join("branch")).unwrap();
        symlink(outside.path(), root.path().join("branch")).unwrap();

        let entries = Entries {
            root: root.path().to_owned(),
            kind: None,
        };
        let invalidated =
            safe_invalidation_path(&entries, &root.path().join("branch/deep/secret.txt")).unwrap();
        assert_eq!(invalidated, root.path().join("branch"));
        let (tx, _rx) = channel::<Message<FileEntry>>(8);
        let mut visited = Vec::new();
        entries
            .walk(&invalidated, true, &tx, |entry| {
                visited.push((entry.path, entry.kind));
                Ok(true)
            })
            .unwrap();
        assert_eq!(visited, [("branch".to_owned(), EntryKind::Symlink)]);
    }

    #[test]
    fn a_full_invalidation_queue_requests_recovery_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = sync_channel(INVALIDATION_CAPACITY);
        let overflow = AtomicBool::new(false);
        for index in 0..=INVALIDATION_CAPACITY {
            assert!(enqueue_invalidation(
                &tx,
                &overflow,
                vec![dir.path().join(index.to_string())],
            ));
        }
        assert!(overflow.load(Ordering::Acquire));
    }
}
