//! Lazy directory queries and changes to their matching sets.
//!
//! File paths are UTF-8, relative to the supplied root and separated by '/'.
//! A root is always a literal directory. Traversal includes descendants and
//! never intentionally follows symbolic links. Unrepresentable paths fail the run.
//!
//! ```
//! use linqr_fs::prelude::*;
//!
//! async fn inspect() -> Result<(), linqr_fs::FeedError> {
//!     let rust = fs.files("src").matching("**/*.rs").plan();
//!     let bytes = fs.files("src").apply(&rust).sum(|f| f.size).await?;
//!     println!("{bytes} bytes");
//!     fs.files("src").apply(&rust)
//!         .query(|f| f.size > 0)
//!         .changes()
//!         .including_current()
//!         .take(10)
//!         .on_each(|c| println!("{:?} {}", c.kind, c.file.path))
//!         .await?;
//!     Ok(())
//! }
//! ```
mod scan;
mod source;

use linqr::ir::{LogicalPlan, PlanArena};
use linqr::prelude::*;
use linqr_stream::Feed;
use std::path::{Path, PathBuf};

pub use linqr_stream::FeedError;
pub use scan::Input;

pub mod prelude {
    pub use crate::{
        fs, Change, ChangeKind, Changes, EntryKind, ExplicitPathMatches, FileEntry, FileSystem,
        IncludeCurrent, Matching, PathMatches,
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

impl FileSystem {
    /// Descendants of a literal directory, excluding the root itself.
    pub fn entries(self, root: impl AsRef<Path>) -> Entries {
        Entries {
            root: root.as_ref().to_owned(),
            kind: None,
        }
    }
    /// Regular files at every depth below a literal directory.
    pub fn files(self, root: impl AsRef<Path>) -> Entries {
        Entries {
            kind: Some(EntryKind::File),
            ..self.entries(root)
        }
    }
    /// All nested directories, including direct children.
    pub fn directories(self, root: impl AsRef<Path>) -> Entries {
        Entries {
            kind: Some(EntryKind::Directory),
            ..self.entries(root)
        }
    }
}

impl LinqSource for Entries {
    type Entity = FileEntry;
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
pub trait Matching<Dest> {
    type Output;
    fn matching(self, pattern: &str) -> Self::Output;
}
impl Matching<()> for &FileEntryProxy {
    type Output = bool;
    fn matching(self, pattern: &str) -> bool {
        self.matches(pattern)
    }
}
impl<Dest> Matching<Dest> for Entries {
    type Output = Query<Self, FileEntry, Dest>;
    fn matching(self, pattern: &str) -> Self::Output {
        self.query(|f| f.matches(pattern))
    }
}
impl<Dest, M: linqr::ir::WholeRowMode> Matching<Dest> for Query<Entries, FileEntry, Dest, M> {
    type Output = Self;
    fn matching(self, pattern: &str) -> Self {
        self.query(|f| f.matches(pattern))
    }
}

pub type ChangeFeed = Feed<Input<Change>>;

/// The stages before changes describe set membership. Stages after changes
/// operate on the stream of transitions in arrival order.
pub trait Changes {
    fn changes(self) -> ChangeFeed;
}
impl Changes for Entries {
    fn changes(self) -> ChangeFeed {
        self.apply(&FileEntry::plan()).changes()
    }
}
impl<M: linqr::ir::WholeRowMode> Changes for Query<Entries, FileEntry, (), M> {
    fn changes(self) -> ChangeFeed {
        let (entries, plan) = self.into_parts();
        Feed::new(Input::changes(entries, LogicalPlan::clone(&plan)))
    }
}

/// Emit existing matches as `Added` before delivering new changes.
pub trait IncludeCurrent {
    fn including_current(self) -> Self;
}
impl IncludeCurrent for ChangeFeed {
    fn including_current(self) -> Self {
        let mut input = self.into_inner();
        input.include_current = true;
        Feed::new(input)
    }
}
