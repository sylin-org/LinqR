//! Query directory entries with LinqR and follow files entering or leaving a selection.
//!
//! Use the same plan for a synchronous directory scan and a live `notify`-backed
//! subscription. A change or delta subscription starts empty and reports existing
//! matches as `Added` / `Entered`, then observes filesystem invalidations without polling.
//!
//! File paths are UTF-8, relative to the supplied root and separated by '/'.
//! A root is always a literal directory. Traversal includes descendants and
//! never intentionally follows symbolic links. Unrepresentable paths fail the run.
//!
//! ```no_run
//! use linqr_fs::prelude::*;
//!
//! fn inspect() -> Result<(), linqr_fs::FeedError> {
//!     let rust = fs.files("src").matching("**/*.rs").plan();
//!     let bytes = fs.files("src").apply(&rust).sum(|f| f.size).run()?;
//!     println!("{bytes} bytes");
//!     Ok(())
//! }
//! ```
mod scan;
mod source;

use linqr::ir::{PlanArena, WholeRowMode};
use linqr::prelude::*;
use linqr::scoped::prepend_scope_plan;
use linqr::{PlanAlgebraError, SyncAdapter};
use linqr_stream::Feed;
use std::path::{Path, PathBuf};

pub use linqr_stream::FeedError;
pub use scan::{DeltaStream, FsSignals, Input};
pub use source::FsCursor;

pub mod prelude {
    pub use crate::{
        fs, Change, ChangeKind, Changes, DeltaStream, Deltas, Entries, EntryKind,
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
    /// Nanoseconds relative to the Unix epoch, if available.
    pub modified_ns: Option<i64>,
    pub readonly: bool,
}

pub use linqr_stream::ChangeKind;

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

    /// Returns a sealed handle that only observes entries matching `f`.
    /// The mandatory scope runs ahead of stage 0 and cannot be widened by `.or(..)` or `.take(..)`.
    pub fn scoped<R, F>(&self, f: F) -> ScopedEntries
    where
        R: linqr::query::IntoFilter<FileEntry>,
        F: Fn(&FileEntryProxy) -> R,
    {
        self.scoped_filter(&FileEntry::filter(f))
    }

    /// Seals a typed [`Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(&self, filter: &Filter<FileEntry>) -> ScopedEntries {
        ScopedEntries {
            entries: self.clone(),
            mandatory_scope: filter.clone(),
        }
    }

    /// Validates and seals a filter-only [`Plan`] ahead of all caller-supplied query stages.
    pub fn try_scoped_plan(
        &self,
        plan: &Plan<FileEntry>,
    ) -> Result<ScopedEntries, PlanAlgebraError> {
        let filter = Filter::try_from(plan.clone())?;
        Ok(self.scoped_filter(&filter))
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
    mandatory_scope: Filter<FileEntry>,
}

impl ScopedEntries {
    /// Narrows this scoped handle further by conjoining another mandatory filter.
    pub fn scoped<R, F>(&self, f: F) -> Self
    where
        R: linqr::query::IntoFilter<FileEntry>,
        F: Fn(&FileEntryProxy) -> R,
    {
        self.scoped_filter(&FileEntry::filter(f))
    }

    /// Narrows this scoped handle further by conjoining another typed [`Filter`].
    pub fn scoped_filter(&self, filter: &Filter<FileEntry>) -> Self {
        Self {
            entries: self.entries.clone(),
            mandatory_scope: self.mandatory_scope.clone().then(filter),
        }
    }

    /// Validates and narrows this scoped handle with a filter-only [`Plan`].
    pub fn try_scoped_plan(&self, plan: &Plan<FileEntry>) -> Result<Self, PlanAlgebraError> {
        let filter = Filter::try_from(plan.clone())?;
        Ok(self.scoped_filter(&filter))
    }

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

impl LinqSource for &Entries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

impl LinqSource for ScopedEntries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

impl LinqSource for &ScopedEntries {
    type Entity = FileEntry;
    type Family = SyncAdapter;
}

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
impl Matching for Entries {
    type Output = Query<Self, FileEntry>;
    fn matching(self, pattern: &str) -> Self::Output {
        self.query(|f| f.matches(pattern))
    }
}
impl Matching for &Entries {
    type Output = Query<Self, FileEntry>;
    fn matching(self, pattern: &str) -> Self::Output {
        self.query(|f| f.matches(pattern))
    }
}
impl Matching for ScopedEntries {
    type Output = Query<Self, FileEntry>;
    fn matching(self, pattern: &str) -> Self::Output {
        self.query(|f| f.matches(pattern))
    }
}
impl Matching for &ScopedEntries {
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
pub trait Changes {
    fn changes(self) -> ChangeFeed;
}

/// Existing matches arrive as `Delta::Entered`. Subsequent OS events classify transitions
/// with [`Filter::classify`] / [`Filter::transition`] into [`Delta::Entered`],
/// [`Delta::Modified`], and [`Delta::Exited`].
pub trait Deltas {
    fn deltas(self) -> DeltaStream;
}

impl Changes for Entries {
    fn changes(self) -> ChangeFeed {
        self.apply(&FileEntry::plan()).changes()
    }
}
impl Changes for &Entries {
    fn changes(self) -> ChangeFeed {
        self.clone().changes()
    }
}
impl Changes for ScopedEntries {
    fn changes(self) -> ChangeFeed {
        self.apply(&FileEntry::plan()).changes()
    }
}
impl Changes for &ScopedEntries {
    fn changes(self) -> ChangeFeed {
        self.clone().changes()
    }
}
impl<M: WholeRowMode + Send + 'static> Changes for Query<Entries, FileEntry, M> {
    fn changes(self) -> ChangeFeed {
        let (entries, plan) = self.into_parts();
        Feed::new(Input::changes(entries, plan))
    }
}
impl<M: WholeRowMode + Send + 'static> Changes for Query<&Entries, FileEntry, M> {
    fn changes(self) -> ChangeFeed {
        let (entries, plan) = self.into_parts();
        Feed::new(Input::changes(entries.clone(), plan))
    }
}
impl<M: WholeRowMode + Send + 'static> Changes for Query<ScopedEntries, FileEntry, M> {
    fn changes(self) -> ChangeFeed {
        let (scoped, plan) = self.into_parts();
        let effective = prepend_scope_plan(&scoped.mandatory_scope, &plan);
        Feed::new(Input::changes(scoped.entries, effective))
    }
}
impl<M: WholeRowMode + Send + 'static> Changes for Query<&ScopedEntries, FileEntry, M> {
    fn changes(self) -> ChangeFeed {
        let (scoped, plan) = self.into_parts();
        let effective = prepend_scope_plan(&scoped.mandatory_scope, &plan);
        Feed::new(Input::changes(scoped.entries.clone(), effective))
    }
}

impl Deltas for Entries {
    fn deltas(self) -> DeltaStream {
        self.apply(&FileEntry::plan()).deltas()
    }
}
impl Deltas for &Entries {
    fn deltas(self) -> DeltaStream {
        self.clone().deltas()
    }
}
impl Deltas for ScopedEntries {
    fn deltas(self) -> DeltaStream {
        self.apply(&FileEntry::plan()).deltas()
    }
}
impl Deltas for &ScopedEntries {
    fn deltas(self) -> DeltaStream {
        self.clone().deltas()
    }
}
impl<M: WholeRowMode + Send + 'static> Deltas for Query<Entries, FileEntry, M> {
    fn deltas(self) -> DeltaStream {
        let (entries, plan) = self.into_parts();
        DeltaStream::new(Input::deltas(entries, plan))
    }
}
impl<M: WholeRowMode + Send + 'static> Deltas for Query<&Entries, FileEntry, M> {
    fn deltas(self) -> DeltaStream {
        let (entries, plan) = self.into_parts();
        DeltaStream::new(Input::deltas(entries.clone(), plan))
    }
}
impl<M: WholeRowMode + Send + 'static> Deltas for Query<ScopedEntries, FileEntry, M> {
    fn deltas(self) -> DeltaStream {
        let (scoped, plan) = self.into_parts();
        let effective = prepend_scope_plan(&scoped.mandatory_scope, &plan);
        DeltaStream::new(Input::deltas(scoped.entries, effective))
    }
}
impl<M: WholeRowMode + Send + 'static> Deltas for Query<&ScopedEntries, FileEntry, M> {
    fn deltas(self) -> DeltaStream {
        let (scoped, plan) = self.into_parts();
        let effective = prepend_scope_plan(&scoped.mandatory_scope, &plan);
        DeltaStream::new(Input::deltas(scoped.entries.clone(), effective))
    }
}
