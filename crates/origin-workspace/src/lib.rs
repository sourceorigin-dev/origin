//! Reads an origin working copy: its files, what changed since a base, and
//! which files can be deleted without losing content. Never writes, records a
//! draft or contacts the remote, and needs neither Git nor the `origin` binary.
//!
//! ```no_run
//! use origin_workspace::{PathStatus, Tokens, Workspace};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let workspace = Workspace::discover(".".as_ref(), &Tokens::load()?)?;
//! for path in workspace.files()? {
//!     println!("{path}");
//! }
//! let base = workspace.base_on(&"main".parse()?)?;
//! println!("{} paths changed", workspace.changed_paths(base)?.len());
//! let old = "docs/old.md".parse()?;
//! if workspace.status(&old)? == PathStatus::Recoverable {
//!     std::fs::remove_file(workspace.root().join("docs/old.md"))?;
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use origin_core::store::Store;
use origin_core::tree::Snapshots;
use origin_platform::Native;
use origin_shared::{EntryKind, ParseIdError, Source, TreeEntry, TreeId};

pub use origin_core::config::{ConfigError, Tokens};
pub use origin_core::store::StoreError;
pub use origin_shared::{AcceptanceId, Base, RepoPath, RevisionId, TargetName};

pub use scan::ScanError;

#[doc(hidden)]
pub mod access;
#[doc(hidden)]
pub mod layout;
#[doc(hidden)]
pub mod scan;

use layout::Layout;
use scan::{Scanner, StatCache};

/// A working copy, as of the revision it was on when opened.
///
/// Calls fail with [`Error::Moving`] or [`Error::Moved`] once another command
/// moves the working copy to another revision, records its edits or changes
/// which paths the user may read. Open it again then.
#[derive(Debug)]
pub struct Workspace {
    layout: Layout,
    store: Store,
    tokens: Tokens,
    revision: RevisionId,
    snapshot: TreeId,
}

impl Workspace {
    /// Opens the working copy that contains `start`, including one that shares
    /// another's repository. [`Self::files`] and [`Self::changed_paths`] leave
    /// out the paths that the checkout, or the rights of the user with `tokens`
    /// as of their last sync, withhold. [`Self::status`] returns
    /// [`PathStatus::Withheld`] for them.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotFound`] outside a working copy, or if the working
    /// copy or its repository is incomplete or cannot be read.
    pub fn discover(start: &Path, tokens: &Tokens) -> Result<Self, Error> {
        let start = fs::canonicalize(start).map_err(|source| Error::io(start, source))?;
        let layout = Layout::find(&start)?;
        let store = Store::open(layout.store()?, Native::default())?;
        let visible = layout.visible(&store, tokens)?;
        let revision = layout.recorded()?;
        Ok(Self {
            snapshot: store.get(revision)?.snapshot,
            store: store.with_withheld(visible),
            layout,
            tokens: tokens.clone(),
            revision,
        })
    }

    /// The root of the working copy, without symlinks.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.layout.root()
    }

    /// The recorded revision, which decides which files are tracked. It lacks
    /// the edits made since.
    #[must_use]
    pub fn revision(&self) -> RevisionId {
        self.revision
    }

    /// Lists the files and symlinks that recording the working copy would
    /// keep: tracked files still on disk, even ones that match an ignore rule,
    /// and new files that match none.
    ///
    /// # Errors
    ///
    /// Fails if the working copy cannot be read, or a file's name cannot be
    /// tracked.
    pub fn files(&self) -> Result<BTreeSet<RepoPath>, Error> {
        self.settled(|| {
            let paths = self.scanner().paths(Some(self.snapshot))?;
            Ok(paths.into_iter().filter(|path| self.reads(path)).collect())
        })
    }

    /// Lists the paths whose content or kind differs between `base` and the
    /// working copy with its unrecorded edits. Includes deleted files, and both
    /// names of a renamed one.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::files`], or if the repository lacks part of `base`.
    pub fn changed_paths(&self, base: Base) -> Result<BTreeSet<RepoPath>, Error> {
        self.settled(|| {
            let base = self.store.base_snapshot(base)?;
            let mut before: HashMap<_, _> = self
                .store
                .diff_at(&RepoPath::root(), None, Some(base))?
                .into_iter()
                .filter_map(|file| Some((file.path, file.new?)))
                .collect();
            let cache = StatCache::load(&self.layout.file(Layout::STATE));
            let mut changed = BTreeSet::new();
            for (path, entry) in self.scanner().entries(Some(self.snapshot), &cache)? {
                if self.reads(&path) && before.remove(&path) != Some(entry) {
                    changed.insert(path);
                }
            }
            changed.extend(before.into_keys());
            Ok(changed)
        })
    }

    /// Returns the last acceptance of `target` that the working copy's stack of
    /// changes builds on, like Git's merge base with a branch. If the stack is on
    /// another target, returns the last acceptance of `target` landed on that one,
    /// directly or through other targets.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NoBase`] if the stack builds on none or the repository
    /// doesn't know the target, as of its last sync if it's a clone, and with
    /// [`Error::Shallow`] if a clone lacks the history to tell. Fails if a record
    /// on the way cannot be read.
    pub fn base_on(&self, target: &TargetName) -> Result<Base, Error> {
        self.settled(|| {
            let wanted = target.id();
            if self.store.target_name(wanted)?.is_none() {
                return Err(Error::NoBase(target.clone()));
            }
            let mut base = Base::Revision(self.revision);
            let start = loop {
                match base {
                    Base::Revision(id) => base = self.store.get(id)?.base,
                    Base::Acceptance(id) => break id,
                }
            };
            let read = |id: AcceptanceId| {
                self.store.get(id).map_err(|error| match error {
                    StoreError::NotFound(_) => Error::Shallow {
                        target: target.clone(),
                        missing: id,
                    },
                    error => error.into(),
                })
            };
            let mut newest = None;
            let mut seen = HashSet::new();
            let mut next = vec![start];
            while let Some(id) = next.pop() {
                if !seen.insert(id) {
                    continue;
                }
                let record = read(id)?;
                let body = record.body();
                if body.target == wanted {
                    newest = newest.max(Some((body.seq, id)));
                    continue;
                }
                let mut parents: Vec<_> = body.prev.into_iter().collect();
                for source in &body.landed {
                    if let Source::Target(landed) = *source {
                        if read(landed)?.body().target == wanted {
                            parents.clear();
                        }
                        parents.push(landed);
                    }
                }
                next.extend(parents);
            }
            newest
                .map(|(_, id)| Base::Acceptance(id))
                .ok_or_else(|| Error::NoBase(target.clone()))
        })
    }

    /// Returns the state of the file at `path`, reading its content. Another
    /// process can still edit the file afterwards, so call it right before
    /// changing the file.
    ///
    /// # Errors
    ///
    /// Fails if the file or its recorded content cannot be read, or the latter
    /// is corrupt.
    pub fn status(&self, path: &RepoPath) -> Result<PathStatus, Error> {
        self.settled(|| {
            if !self.reads(path) {
                return Ok(PathStatus::Withheld);
            }
            if path.is_root() {
                return Ok(PathStatus::Directory);
            }
            let recorded = Snapshots::new(&self.store)
                .entry_at(self.snapshot, path)?
                .and_then(TreeEntry::file);
            let found = self.scanner().locate(path)?;
            Ok(match (recorded, found) {
                (None, None) => PathStatus::Absent,
                (None, Some((_, metadata))) if metadata.is_dir() => PathStatus::Directory,
                (None, Some(_)) => PathStatus::Untracked,
                (Some(_), None) => PathStatus::Deleted,
                (Some(entry), Some((file, metadata))) => {
                    if metadata.is_dir() || !self.scanner().lists(path)? {
                        PathStatus::Deleted
                    } else if !Scanner::<Native>::holds(path, &file, entry)? {
                        PathStatus::Modified
                    } else if self.store.try_read(entry.id)?.is_none() {
                        PathStatus::Unstored
                    } else if entry.kind == EntryKind::Symlink || metadata.nlink() > 1 {
                        PathStatus::RecoverableLink
                    } else {
                        PathStatus::Recoverable
                    }
                }
            })
        })
    }

    fn scanner(&self) -> Scanner<'_, Native> {
        Scanner::new(self.root(), &self.store)
    }

    /// Whether the user may read `path`.
    fn reads(&self, path: &RepoPath) -> bool {
        self.store
            .read_access()
            .is_none_or(|access| access.reads(path))
    }

    /// Returns what `read` returns. Fails with [`Error::Moving`] or
    /// [`Error::Moved`] if a command moved the working copy, or changed what the
    /// user may read, before or while it ran.
    fn settled<T>(&self, read: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
        self.check_settled()?;
        let result = read();
        self.check_settled()?;
        result
    }

    fn check_settled(&self) -> Result<(), Error> {
        let moving = self.layout.file(Layout::MOVING);
        if moving
            .try_exists()
            .map_err(|source| Error::io(&moving, source))?
        {
            return Err(Error::Moving(self.root().to_owned()));
        }
        let visible = self.layout.visible(&self.store, &self.tokens)?;
        if self.layout.recorded()? != self.revision
            || self.store.read_access() != Some(&visible).filter(|paths| !paths.reads_all())
        {
            return Err(Error::Moved(self.root().to_owned()));
        }
        Ok(())
    }
}

/// The state of a file, compared with the recorded revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathStatus {
    /// It is a file as recorded, and the repository holds its content. It is
    /// safe to delete or overwrite.
    Recoverable,
    /// It is as recorded and the repository can restore it, but it is a symlink
    /// or has other hard links. It is safe to delete or replace, but writing to
    /// it changes another path's file, which may not be recoverable.
    RecoverableLink,
    /// It is as recorded, but the repository lacks its content.
    Unstored,
    /// Its content or kind differs from the recorded one.
    Modified,
    /// It was recorded, but no file with that exact name is there now. The path
    /// may be a directory, lead through a symlink, or, on a case-insensitive
    /// volume, find a file whose name differs in case.
    Deleted,
    /// It is on disk but wasn't recorded, whether or not it is ignored.
    Untracked,
    /// It is a directory, and no file was recorded there. It may hold files of
    /// any status.
    Directory,
    /// It wasn't recorded, and nothing is there now. The path may lead through a
    /// symlink.
    Absent,
    /// The user may not read the path, so origin doesn't track what is there.
    Withheld,
}

impl PathStatus {
    /// Whether the recorded revision has the file. Always false for
    /// [`Self::Withheld`].
    #[must_use]
    pub fn is_tracked(self) -> bool {
        matches!(
            self,
            Self::Recoverable
                | Self::RecoverableLink
                | Self::Unstored
                | Self::Modified
                | Self::Deleted
        )
    }
}

/// A failure to read a working copy.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No repository was found.
    #[error("not in an origin repository: {} or its parents have no `.origin` directory", .0.display())]
    NotFound(PathBuf),
    /// A workspace's creation never finished.
    #[error(
        "the workspace at {} was never finished: remove it with `origin workspace rm <path>` in \
         another working copy",
        .0.display()
    )]
    Incomplete(PathBuf),
    /// A workspace's repository is gone.
    #[error("this workspace's repository, {}, is gone", .0.display())]
    MissingRepository(PathBuf),
    /// A command is moving the working copy, or a crash cut a move short.
    #[error(
        "a move of the working copy at {} is unfinished: run `origin status` there to finish it, \
         then try again",
        .0.display()
    )]
    Moving(PathBuf),
    /// A command moved the working copy, recorded its edits or changed which paths
    /// the user may read since it was opened.
    #[error("the revision or readable paths of the working copy at {} changed while it was read: try again", .0.display())]
    Moved(PathBuf),
    /// The working copy builds on no acceptance of the target.
    #[error("the working copy builds on no acceptance of target `{0}`")]
    NoBase(TargetName),
    /// The clone lacks history needed to find the base on the target.
    #[error(
        "cannot find the base on target `{target}`, as this clone lacks acceptance {missing}: compare \
         with a revision or an acceptance instead"
    )]
    Shallow {
        /// The target.
        target: TargetName,
        /// An acceptance the clone lacks.
        missing: AcceptanceId,
    },
    /// A file doesn't hold a revision id.
    #[error("{} is not a revision id", path.display())]
    Malformed {
        /// The file.
        path: PathBuf,
        /// Why it doesn't parse.
        source: ParseIdError,
    },
    /// Cached rights or checkout path rules could not be decoded.
    #[error("cannot decode access rules in {}", path.display())]
    MalformedAccess {
        /// The file.
        path: PathBuf,
        /// Why it doesn't parse.
        source: serde_json::Error,
    },
    /// A file or directory cannot be accessed.
    #[error("cannot access {}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The working copy's files cannot be read.
    #[error(transparent)]
    Scan(#[from] ScanError),
    /// The repository's objects cannot be read.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Error {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }

    /// Returns what reading `path` gave, or `None` if there's no such file.
    /// Fails with [`Error::Io`] on any other error.
    fn if_found<T>(path: &Path, read: io::Result<T>) -> Result<Option<T>, Self> {
        match read {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(Self::io(path, source)),
        }
    }
}
