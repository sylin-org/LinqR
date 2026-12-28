use super::{Change, ChangeKind, Entries, EntryKind, FileEntry};
use futures_core::Stream;
use linqr::Rule;
use linqr::ir::{Delta, Plan};
use linqr_stream::{FeedError, RowStream};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::mpsc::{Receiver as Rows, Sender, channel};

pub(crate) fn error(kind: ErrorKind, msg: impl ToString) -> FeedError {
    FeedError::Input(kind, msg.to_string())
}

pub(crate) fn io_error(path: &Path, e: io::Error) -> FeedError {
    error(e.kind(), format!("{}: {e}", path.display()))
}

fn text(path: &Path) -> Result<&str, FeedError> {
    path.to_str()
        .ok_or_else(|| error(ErrorKind::InvalidData, format!("non-UTF-8 path {path:?}")))
}

pub(crate) struct WalkItem {
    path: PathBuf,
    entry: Option<std::fs::DirEntry>,
    depth: u32,
    emit_self: bool,
}

fn kind_from_file_type(ft: std::fs::FileType) -> EntryKind {
    if ft.is_symlink() {
        EntryKind::Symlink
    } else if ft.is_dir() {
        EntryKind::Directory
    } else if ft.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

impl Entries {
    pub(crate) fn validate_root(&self) -> Result<(), FeedError> {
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

    pub(crate) fn initial_stack(
        &self,
        start: &Path,
        include_start: bool,
    ) -> Result<Vec<WalkItem>, FeedError> {
        let relative_start = start.strip_prefix(&self.root).map_err(|_| {
            error(
                ErrorKind::InvalidData,
                "watcher returned a path outside the root",
            )
        })?;
        let start_depth = relative_start.components().count() as u32;
        Ok(vec![WalkItem {
            path: start.to_owned(),
            entry: None,
            depth: start_depth,
            emit_self: include_start,
        }])
    }

    /// Advance one matching [`FileEntry`] from a depth-first directory traversal stack.
    /// Every node is classified without following symlinks (`DirEntry::metadata` /
    /// `symlink_metadata`), so a link is emitted as an entry and is never traversed.
    pub(crate) fn step_walk(
        &self,
        stack: &mut Vec<WalkItem>,
    ) -> Result<Option<FileEntry>, FeedError> {
        while let Some(WalkItem {
            path,
            entry,
            depth,
            emit_self,
        }) = stack.pop()
        {
            if let Some(dir_entry) = &entry
                && let Ok(ft) = dir_entry.file_type()
            {
                let kind = kind_from_file_type(ft);
                if kind != EntryKind::Directory
                    && (!emit_self || self.kind.is_some_and(|wanted| wanted != kind))
                {
                    continue;
                }
            }
            let meta = match entry
                .as_ref()
                .map(|e| e.metadata())
                .unwrap_or_else(|| path.symlink_metadata())
            {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                res => res.map_err(|e| io_error(&path, e))?,
            };
            let kind = kind_from_file_type(meta.file_type());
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
                    stack.push(WalkItem {
                        path: child.path(),
                        entry: Some(child),
                        depth: depth + 1,
                        emit_self: true,
                    });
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
            // Anyone who can write a file can date it outside the range of the field. Such
            // a time is not available as nanoseconds, and the entry is still listed.
            let modified_ns = meta.modified().ok().and_then(|t| {
                let ns = match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => i128::try_from(d.as_nanos()).ok()?,
                    Err(e) => -i128::try_from(e.duration().as_nanos()).ok()?,
                };
                i64::try_from(ns).ok()
            });
            let size = if meta.is_file() { meta.len() } else { 0 };
            return Ok(Some(FileEntry {
                path: path_text,
                name,
                extension,
                kind,
                depth,
                size,
                modified_ns,
                readonly: meta.permissions().readonly(),
            }));
        }
        Ok(None)
    }

    /// Synchronously walk either the descendants of the root or one invalidated path and
    /// its subtree, stopping early if `emit` returns `Ok(false)`.
    pub(crate) fn walk_sync(
        &self,
        start: &Path,
        include_start: bool,
        mut emit: impl FnMut(FileEntry) -> Result<bool, FeedError>,
    ) -> Result<(), FeedError> {
        let mut stack = self.initial_stack(start, include_start)?;
        while let Some(entry) = self.step_walk(&mut stack)? {
            if !emit(entry)? {
                break;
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
    dyn FnOnce(Sender<Message<T>>, SyncSender<()>, Receiver<()>) -> Result<(), FeedError> + Send,
>;

/// A lazy, bounded producer. The consumer dropping its receiver interrupts
/// blocked sends, and the wake channel interrupts an idle subscription.
pub struct Input<T> {
    launch: Option<Start<T>>,
    rows: Option<Rows<Message<T>>>,
    wake: Option<SyncSender<()>>,
    opened: bool,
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
        }
    }

    fn receive(&mut self, cx: &mut Context<'_>) -> Poll<Result<Message<T>, FeedError>> {
        if let Some(start) = self.launch.take() {
            let (tx, rx) = channel(32);
            let (wake, signals) = sync_channel(1);
            self.wake = Some(wake.clone());
            self.rows = Some(rx);
            std::thread::Builder::new()
                .name("linqr-fs".into())
                .spawn(move || {
                    let end = match start(tx.clone(), wake, signals) {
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

/// Asynchronous stream of [`Delta<FileEntry>`] transitions backed by `notify` OS events.
pub struct DeltaStream {
    input: Option<Pin<Box<Input<Delta<FileEntry>>>>>,
    remaining: Option<usize>,
}

impl DeltaStream {
    pub(crate) fn new(input: Input<Delta<FileEntry>>) -> Self {
        Self {
            input: Some(Box::pin(input)),
            remaining: None,
        }
    }

    /// Limits the stream to at most `n` transitions. `take(0)` never opens the watcher.
    pub fn take(mut self, n: usize) -> Self {
        self.remaining = Some(self.remaining.map_or(n, |old| old.min(n)));
        if n == 0 {
            self.input = None;
        }
        self
    }
}

impl Stream for DeltaStream {
    type Item = Result<Delta<FileEntry>, FeedError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(input) = self.input.as_mut() else {
            return Poll::Ready(None);
        };
        let next = std::task::ready!(input.as_mut().poll_row(cx));
        if let Some(left) = &mut self.remaining {
            *left -= 1;
        }
        if self.remaining == Some(0) || !matches!(next, Ok(Some(_))) {
            self.input = None;
        }
        Poll::Ready(next.transpose())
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
    is_closed: &dyn Fn() -> bool,
    filter: &Rule<FileEntry>,
) -> Result<Inventory, FeedError> {
    let mut inventory = Inventory::new();
    entries.walk_sync(start, include_start, |file| {
        if is_closed() {
            return Ok(false);
        }
        if filter.matches(&file)? {
            inventory.insert(file.path.clone(), file);
        }
        Ok(true)
    })?;
    Ok(inventory)
}

type FileDeltaPair = (Vec<Delta<FileEntry>>, Vec<Delta<FileEntry>>);

fn merge_delta(
    filter: &Rule<FileEntry>,
    remaining: &mut Inventory,
    mut old: Inventory,
    current: Inventory,
) -> Result<FileDeltaPair, FeedError> {
    let mut upserts = BTreeMap::new();
    for (key, file) in current {
        let prev = old.remove(&key);
        if let Some(delta) = Delta::matching(filter, prev, Some(file.clone()))? {
            upserts.insert(key.clone(), delta);
        }
        remaining.insert(key, file);
    }
    let mut removed = Vec::with_capacity(old.len());
    for (_, prev) in old {
        if let Some(delta) = Delta::matching(filter, Some(prev), None)? {
            removed.push(delta);
        }
    }
    Ok((removed, upserts.into_values().collect()))
}

fn reconcile(
    entries: &Entries,
    is_closed: &dyn Fn() -> bool,
    filter: &Rule<FileEntry>,
    previous: &mut Inventory,
    affected: Vec<PathBuf>,
    full_rescan: bool,
    send: &impl Fn(Delta<FileEntry>) -> bool,
) -> Result<(), FeedError> {
    entries.validate_root()?;
    if full_rescan {
        let current = selected_inventory(entries, &entries.root, false, is_closed, filter)?;
        let old = std::mem::take(previous);
        let (removed, upserts) = merge_delta(filter, previous, old, current)?;
        for delta in removed.into_iter().chain(upserts) {
            if !send(delta) {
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
            return reconcile(entries, is_closed, filter, previous, Vec::new(), true, send);
        }
        let path = safe_invalidation_path(entries, &path)?;
        if path == entries.root {
            return reconcile(entries, is_closed, filter, previous, Vec::new(), true, send);
        }
        if !roots.iter().any(|root| path.starts_with(root)) {
            roots.push(path);
        }
    }

    let mut removed = Vec::new();
    let mut upserts = Vec::new();
    for path in roots {
        let exact = path_key(entries, &path)?;
        let old = take_affected(previous, &exact);
        let current = selected_inventory(entries, &path, true, is_closed, filter)?;
        let (mut old_removed, mut new_rows) = merge_delta(filter, previous, old, current)?;
        removed.append(&mut old_removed);
        upserts.append(&mut new_rows);
    }

    for delta in removed.into_iter().chain(upserts) {
        if !send(delta) {
            return Ok(());
        }
    }
    Ok(())
}

const INVALIDATION_CAPACITY: usize = 64;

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

enum SignalTarget {
    Thread {
        invalidations: SyncSender<Invalidation>,
        overflow: Arc<AtomicBool>,
        wake: SyncSender<()>,
    },
    Async(Sender<()>),
}

struct Subscriber {
    id: usize,
    target: SignalTarget,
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

fn ensure_hub(root: &Path) -> Result<(Arc<RootHub>, PathBuf), FeedError> {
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
                if let Ok(event) = &event
                    && matches!(event.kind, EventKind::Access(_))
                    && !event.need_rescan()
                {
                    return true;
                }
                match &subscriber.target {
                    SignalTarget::Thread {
                        invalidations,
                        overflow,
                        wake,
                    } => {
                        let paths = match &event {
                            Ok(event) if !event.need_rescan() => event
                                .paths
                                .iter()
                                .take(INVALIDATION_CAPACITY + 1)
                                .cloned()
                                .collect::<Vec<_>>(),
                            _ => {
                                overflow.store(true, Ordering::Release);
                                Vec::new()
                            }
                        };
                        let alive = enqueue_invalidation(invalidations, overflow, paths);
                        let _ = wake.try_send(());
                        alive
                    }
                    SignalTarget::Async(tx) => match tx.try_send(()) {
                        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(())) => true,
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => false,
                    },
                }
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
    Ok((hub, canonical))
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
    let (hub, canonical) = ensure_hub(root)?;
    let (tx, rx) = sync_channel(INVALIDATION_CAPACITY);
    let overflow = Arc::new(AtomicBool::new(false));
    let id = hub.next_subscriber.fetch_add(1, Ordering::Relaxed);
    hub.subscribers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Subscriber {
            id,
            target: SignalTarget::Thread {
                invalidations: tx,
                overflow: Arc::clone(&overflow),
                wake,
            },
        });
    Ok((RootSubscription { hub, id }, rx, overflow, canonical))
}

/// Single-file invalidations. The subscription follows a name across
/// replacements and ends when the stream is dropped.
pub struct PathSignals {
    _watcher: notify::RecommendedWatcher,
    rx: Rows<()>,
}

impl Stream for PathSignals {
    type Item = ();
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<()>> {
        self.rx.poll_recv(cx)
    }
}

fn same_file_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    #[cfg(windows)]
    if let (Some(a), Some(b)) = (a.to_str(), b.to_str()) {
        return a.eq_ignore_ascii_case(b) || a.to_uppercase() == b.to_uppercase();
    }
    a == b
}

pub(crate) fn subscribe_file(path: &Path) -> Result<PathSignals, FeedError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(error(
            ErrorKind::InvalidInput,
            "expected a literal file name",
        ));
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let root = std::fs::canonicalize(parent).map_err(|e| io_error(parent, e))?;
    if !root.is_dir() {
        return Err(error(
            ErrorKind::InvalidInput,
            "expected a parent directory",
        ));
    }
    let target = root.join(name);
    let (tx, rx) = channel(1);
    let callback = move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !event.need_rescan()
            && (matches!(event.kind, EventKind::Access(_))
                || !event.paths.iter().any(|p| {
                    p.parent() == target.parent()
                        && p.file_name()
                            .is_some_and(|n| same_file_name(n, target.file_name().unwrap()))
                }))
        {
            return;
        }
        let _ = tx.try_send(());
    };
    let config = notify::Config::default().with_follow_symlinks(false);
    let mut watcher = notify::RecommendedWatcher::new(callback, config)
        .map_err(|e| error(ErrorKind::Other, e))?;
    watcher
        .watch(&root, RecursiveMode::NonRecursive)
        .map_err(|e| error(ErrorKind::Other, e))?;
    Ok(PathSignals {
        _watcher: watcher,
        rx,
    })
}

/// Live `notify`-backed filesystem invalidation signal stream with no background polling timer.
pub struct FsSignals {
    _subscription: RootSubscription,
    rx: Rows<()>,
}

impl Stream for FsSignals {
    type Item = ();

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

pub(crate) fn subscribe_signals(root: &Path) -> Result<FsSignals, FeedError> {
    let (hub, _) = ensure_hub(root)?;
    let (tx, rx) = channel(1);
    let id = hub.next_subscriber.fetch_add(1, Ordering::Relaxed);
    hub.subscribers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Subscriber {
            id,
            target: SignalTarget::Async(tx),
        });
    Ok(FsSignals {
        _subscription: RootSubscription { hub, id },
        rx,
    })
}

fn delta_to_change(delta: Delta<FileEntry>) -> Change {
    match delta {
        Delta::Entered(file) => Change {
            kind: ChangeKind::Added,
            file,
        },
        Delta::Modified { after, .. } => Change {
            kind: ChangeKind::Updated,
            file: after,
        },
        Delta::Exited(file) => Change {
            kind: ChangeKind::Removed,
            file,
        },
    }
}

fn watch_deltas<T: Send + 'static, M: linqr::ir::WholeRowMode + Send + 'static>(
    entries: Entries,
    plan: Plan<FileEntry, FileEntry, M>,
    map_delta: fn(Delta<FileEntry>) -> T,
) -> Input<T> {
    Input::new(Box::new(move |tx, wake, signals| {
        plan.validate().map_err(FeedError::Evaluation)?;
        let filter = Rule::try_from(linqr::ir::LogicalPlan::from(plan)).map_err(|_| {
            error(
                ErrorKind::InvalidInput,
                "changes requires a filter-only selection; put event windows after changes()",
            )
        })?;
        entries.validate_root()?;
        // Register before the baseline. Events racing with the walk stay
        // queued and are applied after the initial set has been delivered.
        let (_subscription, invalidations, overflow, canonical) = root_hub(&entries.root, wake)?;
        let entries = Entries {
            root: canonical,
            kind: entries.kind,
        };
        let is_closed = || tx.is_closed();
        let initial = selected_inventory(&entries, &entries.root, false, &is_closed, &filter)?;
        if tx.blocking_send(Message::Ready).is_err() {
            return Ok(());
        }
        let send =
            |delta: Delta<FileEntry>| tx.blocking_send(Message::Row(map_delta(delta))).is_ok();
        let mut previous = Inventory::new();
        let (_, added) = merge_delta(&filter, &mut previous, Inventory::new(), initial)?;
        for delta in added {
            if !send(delta) {
                return Ok(());
            }
        }
        while !tx.is_closed() {
            if signals.recv().is_err() || tx.is_closed() {
                break;
            }
            let mut affected = Vec::new();
            let mut full_rescan = overflow.swap(false, Ordering::AcqRel);
            let mut received = false;
            while let Ok(event) = invalidations.try_recv() {
                received = true;
                affected.extend(event.paths);
            }
            if !received && !full_rescan {
                continue;
            }
            // Coalesce an OS notification burst across the full 20ms debounce window
            // before reading metadata. Waiting on `signals` lets `Drop` wake the worker
            // immediately.
            if received {
                let deadline = Instant::now() + Duration::from_millis(20);
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let _ = signals.recv_timeout(remaining);
                    if tx.is_closed() {
                        return Ok(());
                    }
                    while let Ok(event) = invalidations.try_recv() {
                        affected.extend(event.paths);
                    }
                    full_rescan |= overflow.swap(false, Ordering::AcqRel);
                }
            }
            reconcile(
                &entries,
                &is_closed,
                &filter,
                &mut previous,
                affected,
                full_rescan,
                &send,
            )?;
        }
        Ok(())
    }))
}

impl Input<Change> {
    pub(super) fn changes<M: linqr::ir::WholeRowMode + Send + 'static>(
        entries: Entries,
        plan: Plan<FileEntry, FileEntry, M>,
    ) -> Self {
        watch_deltas(entries, plan, delta_to_change)
    }
}

impl Input<Delta<FileEntry>> {
    pub(super) fn deltas<M: linqr::ir::WholeRowMode + Send + 'static>(
        entries: Entries,
        plan: Plan<FileEntry, FileEntry, M>,
    ) -> Self {
        watch_deltas(entries, plan, std::convert::identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Instant;

    #[tokio::test]
    async fn dropping_a_full_input_releases_the_blocked_producer() {
        let (full, filled) = sync_channel(1);
        let (done, stopped) = sync_channel(1);
        let mut input = Box::pin(Input::new(Box::new(move |rows, _wake, _signals| {
            rows.blocking_send(Message::Ready).unwrap();
            // After the consumer receives Ready, exactly one buffer of rows fits.
            for _ in 0..rows.max_capacity() {
                rows.blocking_send(Message::Row(1)).unwrap();
            }
            full.send(()).unwrap();
            done.send(rows.blocking_send(Message::Row(2)).is_err())
                .unwrap();
            Ok(())
        })));
        std::future::poll_fn(|cx| input.as_mut().poll_open(cx))
            .await
            .unwrap();
        filled.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(input);
        assert!(stopped.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    #[tokio::test]
    async fn delivering_the_last_delta_releases_the_idle_producer() {
        use futures_util::StreamExt;
        let (done, stopped) = sync_channel(1);
        let input = Input::new(Box::new(move |rows, _wake, signals| {
            rows.blocking_send(Message::Ready).unwrap();
            let entry = FileEntry {
                path: "one".into(),
                name: "one".into(),
                extension: None,
                kind: EntryKind::File,
                depth: 1,
                size: 0,
                modified_ns: None,
                readonly: false,
            };
            rows.blocking_send(Message::Row(Delta::Entered(entry)))
                .unwrap();
            let _ = signals.recv();
            let _ = done.send(());
            Ok(())
        }));
        let mut deltas = DeltaStream::new(input).take(1);
        assert!(matches!(deltas.next().await, Some(Ok(Delta::Entered(_)))));
        stopped
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert!(deltas.next().await.is_none());
    }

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
        let mut visited = Vec::new();
        entries
            .walk_sync(&dir.path().join("changed"), true, |entry| {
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
        let mut visited = Vec::new();
        entries
            .walk_sync(&invalidated, true, |entry| {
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
