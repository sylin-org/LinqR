//! Query directory entries with LinqR and follow files entering or leaving a selection.
//!
//! Use the same plan for a synchronous directory scan and a live `notify`-backed
//! subscription. A change or delta subscription starts empty and reports existing
//! matches as `Added` / `Entered`, then observes filesystem invalidations without polling.
//!
//! File paths are UTF-8, relative to the supplied root and separated by '/'.
//! A root is always a literal directory. Traversal includes descendants and
//! never intentionally follows symbolic links. Unrepresentable paths fail the run.
//! The walk classifies each path and then opens a directory by name, so a process that
//! rewrites the tree during a walk can have it list what a link points to.
//!
//! ```no_run
//! use linqr_fs::prelude::*;
//!
//! fn inspect() -> Result<(), linqr_fs::FeedError> {
//!     let rust = fs.files("src").matching("**/*.rs").plan();
//!     let bytes = rust.on(&fs.files("src")).sum(|f| f.size)?;
//!     println!("{bytes} bytes");
//!     Ok(())
//! }
//! ```
// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod scan;
mod source;

use linqr::ir::{PlanArena, WholeRowMode};
use linqr::prelude::*;
use linqr::scoped::{prepend_scope_plan, NarrowScope, ReusableScope};
use linqr::SyncAdapter;
use linqr_stream::Feed;
use std::path::{Path, PathBuf};

pub use linqr_stream::FeedError;
pub use scan::{DeltaStream, FsSignals, Input};
pub use source::FsCursor;

pub mod prelude {
    pub use crate::{
        fs, Change, ChangeKind, FileChanges, DeltaStream, Deltas, Entries, EntryKind,
        ExplicitPathMatches, FileEntry, FileSystem, FsSignals, Matching, PathMatches,
        ScopedEntries,
    };
    pub use linqr::prelude::*;
}

/// Stateless factory. No IO takes place until execution.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileSystem;

#[allow(non_upper_case_globals)]
pub const fs: FileSystem = FileSystem;

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    #[linqr(key)]
    pub path: String,
    pub name: String,
    pub extension: Option<String>,
    pub kind: EntryKind,
    pub depth: u32,
    /// Length in bytes for regular files, zero for other entries.
    pub size: u64,
    /// Nanoseconds relative to the Unix epoch. `None` when the platform reports no time, or
    /// a time outside the years 1677 to 2262 that this field can hold.
    pub modified_ns: Option<i64>,
    pub readonly: bool,
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Updated,
    Removed,
}

/// Added and updated rows carry the current entry. A removal carries the last match.
#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub file: FileEntry,
}

#[derive(Clone, Debug)]
pub struct Entries {
    root: PathBuf,
    kind: Option<EntryKind>,
}

impl Entries {
    /// Descendants of a literal directory, excluding the root itself.
    pub fn in_dir(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_owned(),
            kind: None,
        }
    }

    /// Regular files at every depth below a literal directory.
    pub fn files_in(root: impl AsRef<Path>) -> Self {
        Self {
            kind: Some(EntryKind::File),
            ..Self::in_dir(root)
        }
    }

    /// All nested directories, including direct children.
    pub fn directories_in(root: impl AsRef<Path>) -> Self {
        Self {
            kind: Some(EntryKind::Directory),
            ..Self::in_dir(root)
        }
    }

    /// Subscribes to `notify`-backed filesystem invalidation signals for this root directory
    /// with no background polling loop.
    pub fn signals(&self) -> Result<FsSignals, FeedError> {
        self.validate_root()?;
        scan::subscribe_signals(&self.root)
    }
}

/// A filesystem handle with a private, mandatory filter applied ahead of stage 0.
#[derive(Clone, Debug)]
pub struct ScopedEntries {
    entries: Entries,
    mandatory_scope: Rule<FileEntry>,
}

impl ScopeExt for Entries {
    type Scoped = ScopedEntries;

    fn seal(self, filter: &Rule<FileEntry>) -> ScopedEntries {
        ScopedEntries { entries: self, mandatory_scope: filter.clone() }
    }
}

impl ScopeExt for OwnedScopedEntries {
    type Scoped = ScopedEntries;

    fn seal(self, filter: &Rule<FileEntry>) -> ScopedEntries {
        self.0.narrow(filter)
    }
}

impl ScopeExt for &Entries {
    type Scoped = ScopedEntries;

    fn seal(self, filter: &Rule<FileEntry>) -> ScopedEntries {
        self.clone().seal(filter)
    }
}

impl ScopeExt for &ScopedEntries {
    type Scoped = ScopedEntries;

    fn seal(self, filter: &Rule<FileEntry>) -> ScopedEntries {
        self.clone().narrow(filter)
    }
}

/// Internal by-value runnable wrapper around [`ScopedEntries`].
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct OwnedScopedEntries(pub(crate) ScopedEntries);

impl NarrowScope for ScopedEntries {
    type Entity = FileEntry;
    type OwnedSource = OwnedScopedEntries;

    fn narrow(mut self, filter: &Rule<FileEntry>) -> Self {
        self.mandatory_scope = self.mandatory_scope.then(filter);
        self
    }

    fn into_owned_source(self) -> OwnedScopedEntries {
        OwnedScopedEntries(self)
    }
}

impl ReusableScope for ScopedEntries {
    type Family = SyncAdapter;
    type Borrowed<'r>
        = &'r Self
    where
        Self: 'r;

    fn borrow_source(&self) -> &Self {
        self
    }
}

impl ScopedEntries {
    /// Subscribes to `notify`-backed filesystem invalidation signals for the underlying root.
    pub fn signals(&self) -> Result<FsSignals, FeedError> {
        self.entries.signals()
    }
}

impl FileSystem {
    /// Descendants of a literal directory, excluding the root itself.
    pub fn entries(self, root: impl AsRef<Path>) -> Entries {
        Entries::in_dir(root)
    }
    /// Regular files at every depth below a literal directory.
    pub fn files(self, root: impl AsRef<Path>) -> Entries {
        Entries::files_in(root)
    }
    /// All nested directories, including direct children.
    pub fn directories(self, root: impl AsRef<Path>) -> Entries {
        Entries::directories_in(root)
    }
}

impl LinqSource for Entries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

impl linqr::FirstRow for Entries {}

impl LinqSource for &Entries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

impl linqr::FirstRow for &Entries {}

impl LinqSource for OwnedScopedEntries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

impl linqr::FirstRow for OwnedScopedEntries {}

impl LinqSource for &ScopedEntries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

impl linqr::FirstRow for &ScopedEntries {}

/// A wildcard predicate with component-aware relative path semantics.
pub trait PathMatches {
    fn matches(self, pattern: &str) -> bool;
}
impl PathMatches for Val<String> {
    fn matches(self, pattern: &str) -> bool {
        self.matches_pattern(pattern, Some('/'))
    }
}

#[doc(hidden)]
pub trait ExplicitPathMatches {
    fn matches(self, arena: &mut PlanArena, pattern: &str) -> Ex<bool>;
}
impl ExplicitPathMatches for Ex<String> {
    fn matches(self, arena: &mut PlanArena, pattern: &str) -> Ex<bool> {
        self.matches_pattern(arena, pattern, Some('/'))
    }
}

impl FileEntryProxy {
    pub fn matches(&self, pattern: &str) -> bool {
        self.path.matches(pattern)
    }
    #[doc(hidden)]
    pub fn __linqr_q_matches(&self, pattern: &str) -> Q<Ex<bool>> {
        (q!(FileEntry => |f| f.path.matches(pattern)))(self)
    }
    #[doc(hidden)]
    pub fn __linqr_q_matching(&self, pattern: &str) -> Q<Ex<bool>> {
        self.__linqr_q_matches(pattern)
    }
}

/// A row or a selection can name the same path predicate.
pub trait Matching {
    type Output;
    fn matching(self, pattern: &str) -> Self::Output;
}
impl Matching for &FileEntryProxy {
    type Output = bool;
    fn matching(self, pattern: &str) -> bool {
        self.matches(pattern)
    }
}
impl<S: WatchInput> Matching for S {
    type Output = Query<Self, FileEntry>;
    fn matching(self, pattern: &str) -> Self::Output {
        self.query(|f| f.matches(pattern))
    }
}
impl<S, M, I> Matching for Query<S, FileEntry, M, I>
where
    S: LinqSource<Entity = FileEntry>,
    I: linqr::join::QueryInput<S>,
{
    type Output = Self;
    fn matching(self, pattern: &str) -> Self {
        self.query(|f| f.matches(pattern))
    }
}

pub type ChangeFeed = Feed<Input<Change>>;

/// Existing matches arrive as additions. The stages before changes describe set membership. Stages after changes
/// operate on the stream of transitions in arrival order.
pub trait FileChanges {
    fn changes(self) -> ChangeFeed;
}

/// Existing matches arrive as `Delta::Entered`. Subsequent OS events classify transitions
/// with [`Delta::matching`] into [`Delta::Entered`],
/// [`Delta::Modified`], and [`Delta::Exited`].
pub trait Deltas {
    fn deltas(self) -> DeltaStream;
}

// A live input must own the root and preserve every sealed rule.
trait WatchInput: LinqSource<Entity = FileEntry> + Sized {
    fn watch_input<M>(self, plan: Plan<FileEntry, FileEntry, M>) -> (Entries, Plan<FileEntry, FileEntry, M>);
}

impl WatchInput for Entries {
    fn watch_input<M>(self, plan: Plan<FileEntry, FileEntry, M>) -> (Entries, Plan<FileEntry, FileEntry, M>) {
        (self, plan)
    }
}

impl WatchInput for OwnedScopedEntries {
    fn watch_input<M>(self, plan: Plan<FileEntry, FileEntry, M>) -> (Entries, Plan<FileEntry, FileEntry, M>) {
        (self.0.entries, prepend_scope_plan(&self.0.mandatory_scope, &plan))
    }
}

impl WatchInput for &Entries {
    fn watch_input<M>(self, plan: Plan<FileEntry, FileEntry, M>) -> (Entries, Plan<FileEntry, FileEntry, M>) {
        self.clone().watch_input(plan)
    }
}

impl WatchInput for &ScopedEntries {
    fn watch_input<M>(self, plan: Plan<FileEntry, FileEntry, M>) -> (Entries, Plan<FileEntry, FileEntry, M>) {
        self.clone().into_owned_source().watch_input(plan)
    }
}

impl<S: WatchInput> FileChanges for S {
    fn changes(self) -> ChangeFeed {
        FileEntry::plan().on(self).changes()
    }
}

impl<S: WatchInput> Deltas for S {
    fn deltas(self) -> DeltaStream {
        FileEntry::plan().on(self).deltas()
    }
}

impl<S: WatchInput, M: WholeRowMode + Send + 'static> FileChanges for Query<S, FileEntry, M> {
    fn changes(self) -> ChangeFeed {
        let (source, plan) = self.into_parts();
        let (entries, plan) = source.watch_input(plan);
        Feed::new(Input::changes(entries, plan))
    }
}

impl<S: WatchInput, M: WholeRowMode + Send + 'static> Deltas for Query<S, FileEntry, M> {
    fn deltas(self) -> DeltaStream {
        let (source, plan) = self.into_parts();
        let (entries, plan) = source.watch_input(plan);
        DeltaStream::new(Input::deltas(entries, plan))
    }
}
