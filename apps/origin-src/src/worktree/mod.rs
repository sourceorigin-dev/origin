//! The files of a working copy: snapshotting them into trees, and checking
//! trees out into them.
//!
//! There is no staging area: a snapshot records tracked files and new files
//! outside the ignore rules. A stat cache remembers each file's metadata
//! and lets snapshots reuse blob ids for unchanged files.
//!
//! Checkouts clone files from the repository's other working copies when
//! their stat caches show the files unmodified, and write the rest from the
//! store. They never overwrite an edit made since the working copy was last
//! snapshotted, and the files they write are durable once they return.

mod scan;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use origin_platform::{CloneError, CloneFile, Platform};
use origin_shared::access::Level;
use origin_shared::object::{DecodeError, Reader};
use origin_shared::{
    EncodedObject, EntryKind, EntryName, InvalidName, ObjectId, Record, RepoPath, Tree, TreeEntry,
    TreeId,
};
use parking_lot::Mutex;

use self::scan::{Listed, Scope};
use crate::store::{Store, StoreError};
use crate::tree::{FileChange, Snapshots};

/// The directory at a working copy's root that holds its metadata.
pub(crate) const META_DIR: &str = ".origin";

/// File metadata that changes whenever the content might have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    kind: EntryKind,
    size: u64,
    /// Modification time, in nanoseconds since the Unix epoch. Tools can set
    /// it back, so on its own it doesn't prove a file is unchanged.
    mtime: i64,
    /// Status change time, in nanoseconds since the Unix epoch. Every write
    /// moves it forward, and nothing can set it back.
    ctime: i64,
    inode: u64,
}

impl Stat {
    /// The metadata of a file, from `lstat`.
    fn new(metadata: &fs::Metadata) -> Self {
        let kind = if metadata.is_symlink() {
            EntryKind::Symlink
        } else if metadata.mode() & 0o111 != 0 {
            EntryKind::Executable
        } else {
            EntryKind::File
        };
        Self {
            kind,
            size: metadata.size(),
            mtime: metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec(),
            ctime: metadata.ctime() * 1_000_000_000 + metadata.ctime_nsec(),
            inode: metadata.ino(),
        }
    }
}

/// A file that a checkout changes, as it found it unedited since the
/// snapshot the checkout starts from: its metadata, or `None` if there was
/// no file. A directory where a file goes counts as none: the checkout first
/// removes the files it holds, then the directory, unless it still holds
/// something (see [`Worktree::remove`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen(Option<Stat>);

impl Seen {
    /// Returns what is at `path`.
    fn at(path: &Path) -> Result<Self, SnapshotError> {
        let file = Self::metadata(path)?.filter(|metadata| !metadata.is_dir());
        Ok(Self(file.as_ref().map(Stat::new)))
    }

    /// Returns metadata without following the last symlink, or none for an absent path.
    fn metadata(path: &Path) -> Result<Option<fs::Metadata>, SnapshotError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(source) => Err(SnapshotError::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }

    /// Fails with [`SnapshotError::Edited`] unless the file at `path` is still
    /// as `seen`. Does nothing if `seen` is `None`.
    fn check(seen: Option<Self>, path: &Path) -> Result<(), SnapshotError> {
        match seen {
            Some(seen) if Self::at(path)? != seen => Err(SnapshotError::Edited(path.to_owned())),
            _ => Ok(()),
        }
    }
}

/// A file that a checkout writes.
struct Write {
    path: PathBuf,
    entry: TreeEntry,
    /// The file there as found unedited, if the checkout checks for edits.
    seen: Option<Seen>,
}

/// Checks that no parent of a path a checkout reaches is a symlink below its
/// root, inspecting each directory once.
struct Dirs<'a> {
    root: &'a Path,
    checked: HashSet<PathBuf>,
}

impl<'a> Dirs<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            checked: HashSet::new(),
        }
    }

    /// Fails with [`SnapshotError::LinkParent`] if a component of `dir` below
    /// the root is a symlink, or with [`SnapshotError::Io`] if one cannot be
    /// inspected. Stops at the first component that is missing.
    fn check(&mut self, dir: &Path) -> Result<(), SnapshotError> {
        let unchecked: Vec<_> = dir
            .ancestors()
            .take_while(|dir| *dir != self.root && !self.checked.contains(*dir))
            .collect();
        for path in unchecked.into_iter().rev() {
            match Seen::metadata(path)? {
                Some(meta) if meta.is_symlink() => {
                    return Err(SnapshotError::LinkParent(path.to_owned()));
                }
                Some(_) => {
                    self.checked.insert(path.to_owned());
                }
                None => break,
            }
        }
        Ok(())
    }
}

/// The files a move removes and their directories, for asking whether a path
/// names one of them.
struct Removed<'c> {
    root: &'c Path,
    changes: &'c [FileChange],
    paths: OnceLock<HashMap<String, Vec<(&'c str, bool)>>>,
    added: OnceLock<HashMap<String, HashSet<&'c str>>>,
}

/// How a path names a file or directory the move removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spelling {
    /// The path the move removes it at.
    Same,
    /// Another spelling of that path, which a case-insensitive volume takes
    /// for it.
    Other,
}

impl<'c> Removed<'c> {
    fn new(root: &'c Path, changes: &'c [FileChange]) -> Self {
        Self {
            root,
            changes,
            paths: OnceLock::new(),
            added: OnceLock::new(),
        }
    }

    /// Returns whether the move also adds a file at or below another
    /// spelling of `prefix`, which a case-insensitive volume can't keep
    /// apart from `prefix`.
    fn respelled(&self, prefix: &str) -> bool {
        let added = self.added.get_or_init(|| {
            let mut added: HashMap<_, HashSet<_>> = HashMap::new();
            for change in self.changes.iter().filter(|change| change.old.is_none()) {
                let path = change.path.as_str();
                let dirs = path.match_indices('/').map(|(index, _)| &path[..index]);
                for spelling in dirs.chain(std::iter::once(path)) {
                    added
                        .entry(spelling.to_lowercase())
                        .or_default()
                        .insert(spelling);
                }
            }
            added
        });
        added
            .get(&prefix.to_lowercase())
            .is_some_and(|spellings| spellings.iter().any(|&spelling| spelling != prefix))
    }

    /// Returns how `path`, below the root, names a file the move removes or
    /// one of its directories. Returns `None` if it names neither, or finds a
    /// file where the move removes a directory or the reverse. Another
    /// spelling counts only if it differs in case alone and finds that same
    /// directory, or that same file with a single link. Fails if `path`, or a
    /// removed path that differs from it only in case, cannot be inspected.
    fn spelling(&self, path: &Path) -> Result<Option<Spelling>, SnapshotError> {
        let relative = path.strip_prefix(self.root).unwrap_or(path).to_str();
        let Some(relative) = relative else {
            return Ok(None);
        };
        let Some(removed) = self.paths().get(&relative.to_lowercase()) else {
            return Ok(None);
        };
        let Some(found) = Seen::metadata(path)? else {
            return Ok(None);
        };
        let kin = removed
            .iter()
            .filter(|&&(_, dir)| dir == found.is_dir())
            .map(|&(removed, _)| removed);
        if kin.clone().any(|removed| removed == relative) {
            return Ok(Some(Spelling::Same));
        }
        if !found.is_dir() && found.nlink() > 1 {
            return Ok(None);
        }
        for other in kin {
            if let Some(metadata) = Seen::metadata(&self.root.join(other))?
                && (metadata.dev(), metadata.ino()) == (found.dev(), found.ino())
            {
                return Ok(Some(Spelling::Other));
            }
        }
        Ok(None)
    }

    /// Returns the paths of the files the move removes and of their
    /// directories, by path in lowercase, each with whether it is a directory.
    fn paths(&self) -> &HashMap<String, Vec<(&'c str, bool)>> {
        self.paths.get_or_init(|| {
            let mut paths: HashMap<_, Vec<_>> = HashMap::new();
            let mut listed = HashSet::new();
            for change in self.changes.iter().filter(|change| change.new.is_none()) {
                let path = change.path.as_str();
                let parents = path
                    .match_indices('/')
                    .rev()
                    .map(|(index, _)| &path[..index]);
                let ancestors = parents.map(|parent| (parent, true));
                for (ancestor, dir) in std::iter::once((path, false)).chain(ancestors) {
                    if !listed.insert(ancestor) {
                        break;
                    }
                    paths
                        .entry(ancestor.to_lowercase())
                        .or_default()
                        .push((ancestor, dir));
                }
            }
            paths
        })
    }
}

/// The stat cache: each file's metadata when it was last hashed, and the
/// root tree of that snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatCache {
    /// When the scan that produced the cache started, in nanoseconds since
    /// the Unix epoch.
    scanned_at: i64,
    /// The root tree of that scan. A later scan that finds the same files,
    /// all vouched for by the cache, reuses this tree instead of building
    /// it.
    root: Option<TreeId>,
    /// Each file's metadata and object id, by path. Paths are not validated
    /// when loaded, since they are only looked up.
    files: HashMap<String, (Stat, ObjectId)>,
}

impl StatCache {
    /// Identifies the cache's binary format.
    const MAGIC: &[u8; 4] = b"OST3";

    /// How long before a scan a file must have last changed for its cache
    /// entry to be trusted, in nanoseconds. Some filesystems (FAT) record
    /// times in 2-second ticks, so a file edited again within the same tick
    /// keeps the same metadata.
    const RACY_MARGIN: i64 = 2_000_000_000;

    /// Returns the cached id of the file at `path` if its metadata still
    /// matches `stat`.
    ///
    /// A file that changed shortly before the cached scan started is never
    /// trusted: it may have changed again without its metadata changing.
    /// Such "racy" files are rehashed until they settle.
    fn get(&self, path: &str, stat: &Stat) -> Option<ObjectId> {
        let (cached, id) = self.files.get(path)?;
        (cached == stat && self.settled(stat)).then_some(*id)
    }

    /// Whether a file with this metadata last changed long enough before the
    /// scan for its cache entry to be trusted.
    fn settled(&self, stat: &Stat) -> bool {
        stat.mtime.max(stat.ctime) < self.scanned_at.saturating_sub(Self::RACY_MARGIN)
    }

    /// Before publishing a move, rejects additions blocked by untracked
    /// files at or below the destination or in a parent directory.
    /// Fails if a path cannot be inspected.
    pub(crate) fn check_additions(
        &self,
        root: &Path,
        changes: &[FileChange],
    ) -> Result<(), SnapshotError> {
        let mut checked = HashSet::new();
        let mut emptied = HashSet::new();
        let removed = Removed::new(root, changes);
        for change in changes.iter().filter(|change| change.old.is_none()) {
            let path = change.path.as_str();
            let parents = path.match_indices('/').map(|(index, _)| &path[..index]);
            for prefix in parents.chain(std::iter::once(path)) {
                if self.files.contains_key(prefix) || emptied.contains(prefix) {
                    break;
                }
                if !checked.insert(prefix) {
                    continue;
                }
                let absolute = root.join(prefix);
                let Some(metadata) = Seen::metadata(&absolute)? else {
                    break;
                };
                if !metadata.is_dir() {
                    if removed.spelling(&absolute)?.is_some() && !removed.respelled(prefix) {
                        emptied.insert(prefix);
                        break;
                    }
                    return Err(SnapshotError::Untracked(absolute));
                }
                let recased =
                    prefix != path && removed.spelling(&absolute)? == Some(Spelling::Other);
                if recased && removed.respelled(prefix) {
                    return Err(SnapshotError::Untracked(absolute));
                }
                if prefix == path || recased {
                    Self::check_directory(absolute, &removed)?;
                    emptied.insert(prefix);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Rejects a directory replacement if any entry would survive checkout.
    fn check_directory(path: PathBuf, removed: &Removed<'_>) -> Result<(), SnapshotError> {
        let mut dirs = vec![path];
        while let Some(dir) = dirs.pop() {
            let io_error = |source| SnapshotError::Io {
                path: dir.clone(),
                source,
            };
            for entry in fs::read_dir(&dir).map_err(io_error)? {
                let entry = entry.map_err(io_error)?;
                if removed.spelling(&entry.path())?.is_none() {
                    return Err(SnapshotError::Untracked(entry.path()));
                }
                if entry.file_type().map_err(io_error)?.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Loads the cache from `path`. A missing or unreadable cache loads as
    /// empty, which only means the next scan rehashes every file.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| Self::decode(&bytes).ok())
            .unwrap_or_default()
    }

    /// Saves the cache to `path` atomically, but not durably: losing it
    /// only costs rehashing. Every object it names is already durable.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be written.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let temp = path.with_extension("tmp");
        fs::write(&temp, self.encode())?;
        fs::rename(temp, path)
    }

    /// Encodes the cache as `magic scanned_at:i64 has_root:u8
    /// [root:[u8; 32]]`, then, for each file, `path_len:u32 path kind:u8
    /// size:u64 mtime:i64 ctime:i64 inode:u64 id:[u8; 32]`.
    #[expect(clippy::expect_used, reason = "Paths are shorter than 4 GiB.")]
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + self.files.len() * 96);
        out.extend_from_slice(Self::MAGIC);
        out.extend_from_slice(&self.scanned_at.to_le_bytes());
        match self.root {
            Some(root) => {
                out.push(1);
                out.extend_from_slice(root.as_bytes());
            }
            None => out.push(0),
        }
        for (path, (stat, id)) in &self.files {
            let path_len = u32::try_from(path.len()).expect("paths are shorter than 4 GiB");
            out.extend_from_slice(&path_len.to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.push(stat.kind as u8);
            out.extend_from_slice(&stat.size.to_le_bytes());
            out.extend_from_slice(&stat.mtime.to_le_bytes());
            out.extend_from_slice(&stat.ctime.to_le_bytes());
            out.extend_from_slice(&stat.inode.to_le_bytes());
            out.extend_from_slice(id.as_bytes());
        }
        out
    }

    /// Decodes what [`StatCache::encode`] wrote.
    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(bytes);
        if reader.take(Self::MAGIC.len())? != Self::MAGIC {
            return Err(DecodeError::NonCanonical("stat cache header"));
        }
        let scanned_at = i64::from_le_bytes(reader.array()?);
        let root = reader.option(|reader| reader.array().map(TreeId::from_bytes))?;
        let mut files = HashMap::new();
        while reader.remaining() > 0 {
            let path = reader.prefixed_str()?.to_owned();
            let kind = EntryKind::from_byte(reader.u8()?)?;
            if kind.is_tree() {
                return Err(DecodeError::UnknownTag {
                    field: "file kind",
                    tag: kind as u8,
                });
            }
            let stat = Stat {
                kind,
                size: reader.u64()?,
                mtime: i64::from_le_bytes(reader.array()?),
                ctime: i64::from_le_bytes(reader.array()?),
                inode: reader.u64()?,
            };
            let id = ObjectId::from_bytes(reader.array()?);
            files.insert(path, (stat, id));
        }
        Ok(Self {
            scanned_at,
            root,
            files,
        })
    }
}

/// Everything the walk found.
struct Walk {
    /// Every directory, root first, ordered by depth.
    dirs: Vec<FoundDir>,
    /// The range of `dirs` at each depth.
    depths: Vec<Range<usize>>,
    files: Vec<FoundFile>,
}

/// A directory found by the walk.
struct FoundDir {
    path: RepoPath,
    absolute: PathBuf,
    scope: Scope,
    entries: Vec<(EntryName, Child)>,
}

/// An entry of a [`FoundDir`]: an index into the walk's directories or
/// files.
enum Child {
    Dir(usize),
    File(usize),
}

/// A file found by the walk, not yet examined.
struct FoundFile {
    path: RepoPath,
    absolute: PathBuf,
}

/// What examining a file found.
struct Examined {
    stat: Stat,
    id: ObjectId,
    /// The file's blob, if the file had to be read because the cache could
    /// not vouch for it.
    blob: Option<EncodedObject>,
}

/// The files of the working copy rooted at `root`. Snapshots are written
/// to `store`.
pub struct Worktree<'a, P> {
    root: &'a Path,
    store: &'a Store<P>,
}

impl<'a, P: Platform> Worktree<'a, P> {
    /// Below this many items, work runs on one thread, since threads would
    /// cost more than they save.
    const PARALLEL_THRESHOLD: usize = 64;

    /// From this many files on, a checkout syncs the first half of them while
    /// it writes the second half.
    const EARLY_SYNC: usize = 1024;

    /// Returns the working copy rooted at `root`, storing snapshots in
    /// `store`.
    #[must_use]
    pub fn new(root: &'a Path, store: &'a Store<P>) -> Self {
        Self { root, store }
    }

    /// Returns a tracked path of `snapshot` where checkout to `to` could lose
    /// an edit to a withheld file. This can be a directory whose tracked
    /// names are unavailable, even if ignored, which checkout would drop.
    /// Looks paths up by their tracked names. Fails on errors reading local
    /// trees or file metadata.
    pub(crate) fn withheld_file(
        &self,
        snapshot: TreeId,
        to: TreeId,
    ) -> Result<Option<PathBuf>, SnapshotError> {
        let Some(access) = self.store.read_access() else {
            return Ok(None);
        };
        let mut pending = vec![(RepoPath::root(), snapshot, Some(to))];
        while let Some((dir, id, next)) = pending.pop() {
            if Some(id) == next {
                continue;
            }
            let tree: Tree = self.store.get(id)?;
            let target: Tree = match next.map(|id| self.store.get(id)).transpose() {
                Ok(Some(tree)) => tree,
                Ok(None) | Err(StoreError::NotFound(_)) => Tree::default(),
                Err(error) => return Err(error.into()),
            };
            for (name, entry) in &tree {
                let after = target.get(name.as_str()).copied();
                let path = dir.join(name);
                if after == Some(*entry) || access.everywhere_under(&path, Level::Read) {
                    continue;
                }
                let file = self.root.join(path.as_str());
                let Some(metadata) = Seen::metadata(&file)? else {
                    continue;
                };
                if metadata.is_dir() {
                    if let Some(tree) = entry.subtree() {
                        let next = after.and_then(TreeEntry::subtree);
                        if self.store.contains(entry.id)? {
                            pending.push((path, tree, next));
                        } else if next.is_none() {
                            return Ok(Some(file));
                        }
                    }
                } else if !access.reads(&path) {
                    return Ok(Some(file));
                }
            }
        }
        Ok(None)
    }

    /// Returns where `path` is on disk and its metadata, looked up by its own
    /// spelling, or none if it is the root, missing, or reached through a
    /// symlink or a file. Fails if a component cannot be inspected.
    fn spelled(&self, path: &RepoPath) -> Result<Option<(PathBuf, fs::Metadata)>, SnapshotError> {
        let mut file = self.root.to_path_buf();
        let mut found: Option<fs::Metadata> = None;
        for component in path.components() {
            if found.as_ref().is_some_and(|metadata| !metadata.is_dir()) {
                return Ok(None);
            }
            file.push(component);
            found = Seen::metadata(&file)?;
            if found.is_none() {
                return Ok(None);
            }
        }
        Ok(found.map(|metadata| (file, metadata)))
    }

    /// Returns a file or directory on disk where removing the working copy
    /// would delete something at a path the user may not read, tracked or
    /// not, ignored or not. Names that cannot be tracked count when their
    /// directory is withheld, as does a non-empty directory of `snapshot`
    /// whose tracked names are unavailable. Looks paths up by their names on
    /// disk, by each withheld tracked path of `snapshot`, and by the spelling
    /// of each withheld policy path and withheld directory above a policy
    /// path. Fails on errors reading local trees, directories or file
    /// metadata.
    pub(crate) fn withheld_for_removal(
        &self,
        snapshot: Option<TreeId>,
    ) -> Result<Option<PathBuf>, SnapshotError> {
        let Some(access) = self.store.read_access() else {
            return Ok(None);
        };
        let mut pending = vec![RepoPath::root()];
        let spellings: BTreeSet<RepoPath> = access
            .rules()
            .flat_map(|(path, _)| path.ancestors())
            .filter(|path| !access.everywhere_under(path, Level::Read))
            .collect();
        for path in spellings {
            match self.spelled(&path)? {
                Some((_, metadata)) if metadata.is_dir() => pending.push(path),
                Some((file, _)) if !access.reads(&path) => return Ok(Some(file)),
                _ => {}
            }
        }
        let mut trees: Vec<(RepoPath, TreeId)> = snapshot
            .map(|id| (RepoPath::root(), id))
            .into_iter()
            .collect();
        while let Some((dir, id)) = trees.pop() {
            let tree: Tree = self.store.get(id)?;
            for (name, entry) in &tree {
                let path = dir.join(name);
                if access.everywhere_under(&path, Level::Read) {
                    continue;
                }
                let file = self.root.join(path.as_str());
                match Seen::metadata(&file)? {
                    Some(metadata) if metadata.is_dir() => {}
                    Some(_) if !access.reads(&path) => return Ok(Some(file)),
                    _ => continue,
                }
                match entry.subtree() {
                    Some(tree) if self.store.contains(entry.id)? => {
                        trees.push((path.clone(), tree));
                    }
                    Some(_)
                        if fs::read_dir(&file)
                            .and_then(|mut entries| entries.next().transpose())
                            .map_err(|source| SnapshotError::Io {
                                path: file.clone(),
                                source,
                            })?
                            .is_some() =>
                    {
                        return Ok(Some(file));
                    }
                    _ => {}
                }
                pending.push(path);
            }
        }
        let mut walked = HashSet::new();
        while let Some(dir) = pending.pop() {
            if !walked.insert(dir.clone()) {
                continue;
            }
            let absolute = self.root.join(dir.as_str());
            let io_error = |source| SnapshotError::Io {
                path: absolute.clone(),
                source,
            };
            let entries = match fs::read_dir(&absolute) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(error)),
            };
            for entry in entries {
                let entry = entry.map_err(io_error)?;
                let name = entry.file_name();
                if dir.is_root() && name == META_DIR {
                    continue;
                }
                let Some(name) = name
                    .into_string()
                    .ok()
                    .and_then(|name| EntryName::new(name).ok())
                else {
                    if !access.reads(&dir) {
                        return Ok(Some(entry.path()));
                    }
                    continue;
                };
                let path = dir.join(&name);
                if access.everywhere_under(&path, Level::Read) {
                    continue;
                }
                if entry.file_type().map_err(io_error)?.is_dir() {
                    pending.push(path);
                } else if !access.reads(&path) {
                    return Ok(Some(entry.path()));
                }
            }
        }
        Ok(None)
    }

    /// Snapshots a working copy with no tracked files. Returns the root tree and
    /// the updated stat cache if it changed.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::snapshot_from`].
    pub fn snapshot(
        &self,
        cache: &StatCache,
    ) -> Result<(TreeId, Option<StatCache>), SnapshotError> {
        self.snapshot_from(None, cache)
    }

    /// Snapshots files tracked in `base` and new files outside the ignore
    /// rules into the store. Returns the root tree and the
    /// updated stat cache if it changed.
    ///
    /// It lists directories, examines every file (hashing those the cache
    /// can't vouch for) and builds trees, each in parallel, then writes the new
    /// blobs and trees in one batch, before it returns the cache.
    ///
    /// # Errors
    ///
    /// Fails if the working copy or a required tree in `base` cannot be read,
    /// a file name cannot be tracked, or objects cannot be written.
    pub fn snapshot_from(
        &self,
        base: Option<TreeId>,
        cache: &StatCache,
    ) -> Result<(TreeId, Option<StatCache>), SnapshotError> {
        let scanned_at = Self::now_nanos();
        let Walk {
            dirs,
            depths,
            files,
        } = self.walk(base)?;
        let mut examined = Self::par_map(&files, |file| Self::examine(file, cache))?;
        let unchanged =
            files.len() == cache.files.len() && examined.iter().all(|file| file.blob.is_none());
        if let Some(root) = cache.root.filter(|_| unchanged) {
            return Ok((root, None));
        }

        let mut objects: Vec<EncodedObject> = examined
            .iter_mut()
            .filter_map(|file| file.blob.take())
            .collect();
        let mut trees = vec![None; dirs.len()];
        for depth in depths.into_iter().rev() {
            let built = Self::par_map(&dirs[depth.clone()], |dir| {
                Ok(Self::build_tree(dir, &trees, &examined))
            })?;
            for (slot, tree) in trees[depth].iter_mut().zip(built) {
                *slot = tree.map(|tree| {
                    let id = tree.id().into();
                    objects.push(tree);
                    id
                });
            }
        }
        let root = trees[0].unwrap_or_else(|| {
            let empty = Tree::default().encode();
            let id = empty.id().into();
            objects.push(empty);
            id
        });
        self.store.write_all(&objects)?;

        let next = StatCache {
            scanned_at,
            root: Some(root),
            files: files
                .into_iter()
                .zip(examined)
                .map(|(file, Examined { stat, id, .. })| {
                    (file.path.as_str().to_owned(), (stat, id))
                })
                .collect(),
        };
        Ok((root, Some(next)))
    }

    /// Lists the working copy one depth at a time, listing each depth's
    /// directories in parallel.
    fn walk(&self, base: Option<TreeId>) -> Result<Walk, SnapshotError> {
        let snapshots = Mutex::new(Snapshots::new(self.store));
        let mut dirs = vec![FoundDir {
            path: RepoPath::root(),
            absolute: self.root.to_owned(),
            scope: Scope::Discover {
                rules: Vec::new(),
                tree: None,
            },
            entries: Vec::new(),
        }];
        let (mut depths, mut files) = (Vec::new(), Vec::new());
        let mut depth = 0..1;
        while !depth.is_empty() {
            let listings =
                Self::par_map(&dirs[depth.clone()], |dir| self.list(dir, base, &snapshots))?;
            let next = dirs.len();
            for (parent, listing) in depth.clone().zip(listings) {
                for (name, listed) in listing {
                    let path = dirs[parent].path.join(&name);
                    let absolute = dirs[parent].absolute.join(name.as_str());
                    let child = match listed {
                        Listed::Dir(scope) => {
                            dirs.push(FoundDir {
                                path,
                                absolute,
                                scope,
                                entries: Vec::new(),
                            });
                            Child::Dir(dirs.len() - 1)
                        }
                        Listed::File => {
                            files.push(FoundFile { path, absolute });
                            Child::File(files.len() - 1)
                        }
                    };
                    dirs[parent].entries.push((name, child));
                }
            }
            depths.push(depth);
            depth = next..dirs.len();
        }
        Ok(Walk {
            dirs,
            depths,
            files,
        })
    }

    /// Stats a file, and reads and hashes it unless the cache vouches for it.
    fn examine(file: &FoundFile, cache: &StatCache) -> Result<Examined, SnapshotError> {
        let io_error = |source| SnapshotError::Io {
            path: file.absolute.clone(),
            source,
        };
        let stat = Stat::new(&fs::symlink_metadata(&file.absolute).map_err(io_error)?);
        if let Some(id) = cache.get(file.path.as_str(), &stat) {
            return Ok(Examined {
                stat,
                id,
                blob: None,
            });
        }
        let blob = if stat.kind == EntryKind::Symlink {
            let target = fs::read_link(&file.absolute).map_err(io_error)?;
            EncodedObject::blob(target.as_os_str().as_bytes())
        } else {
            let size = usize::try_from(stat.size).unwrap_or(0);
            EncodedObject::read_blob(File::open(&file.absolute).map_err(io_error)?, size)
                .map_err(io_error)?
        };
        Ok(Examined {
            stat,
            id: blob.id(),
            blob: Some(blob),
        })
    }

    /// Builds a directory's tree from the already built trees of its
    /// subdirectories. Returns `None` for a directory with no files, which
    /// is not tracked.
    fn build_tree(
        dir: &FoundDir,
        trees: &[Option<TreeId>],
        examined: &[Examined],
    ) -> Option<EncodedObject> {
        let tree: Tree = dir
            .entries
            .iter()
            .filter_map(|(name, child)| {
                let entry = match *child {
                    Child::Dir(index) => TreeEntry {
                        kind: EntryKind::Tree,
                        id: trees[index]?.into(),
                    },
                    Child::File(index) => TreeEntry {
                        kind: examined[index].stat.kind,
                        id: examined[index].id,
                    },
                };
                Some((name.clone(), entry))
            })
            .collect();
        (!tree.is_empty()).then(|| tree.encode())
    }

    /// Makes the files match a snapshot, given `changes`, how they differ from it,
    /// durably, at the cost of one batch sync. A file one of `sources` has
    /// unmodified is cloned from it, or copied; others come from the store. With
    /// `unchanged`, the stat cache `changes` starts from, a file edited since
    /// changes nothing (see "Workspaces" in `docs/design.md`).
    ///
    /// # Errors
    ///
    /// Fails with [`SnapshotError::LinkParent`] or
    /// [`SnapshotError::LinkCollision`] if a symlink takes a directory's or
    /// file's place, with [`SnapshotError::Edited`] if a file was edited, or
    /// if a file cannot be read from the store, removed, written or synced.
    pub fn checkout(
        &self,
        changes: &[FileChange],
        sources: &[CloneSource],
        unchanged: Option<&StatCache>,
    ) -> Result<(), SnapshotError> {
        if changes.is_empty() {
            return Ok(());
        }
        let removed = Removed::new(self.root, changes);
        let seen = unchanged
            .map(|cache| {
                Self::par_map(changes, |change| {
                    self.check_unchanged(change, cache, &removed)
                })
            })
            .transpose()?;
        self.apply(changes, seen.as_deref(), sources)
    }

    /// Makes the files match a snapshot like [`Worktree::checkout`], but only
    /// the files whose content is still what `changes` starts from; it leaves
    /// the others as they are, and keeps a file it would remove that it finds
    /// at one of them under another spelling. So after an interrupted move,
    /// each file ends up on one side or the other, and no edit is lost.
    ///
    /// # Errors
    ///
    /// Fails like [`Worktree::checkout`], and before changing any file if
    /// the content of one it writes cannot be read.
    pub fn restore(&self, changes: &[FileChange]) -> Result<(), SnapshotError> {
        let cache = StatCache::default();
        let unchanged = |changes: &[FileChange], removed: &Removed<'_>| {
            Self::par_map(changes, |change| {
                match self.check_unchanged(change, &cache, removed) {
                    Ok(seen) => Ok(Some((change.clone(), seen))),
                    Err(SnapshotError::Edited(_)) => Ok(None),
                    Err(error) => Err(error),
                }
            })
        };
        let (removals, others): (Vec<_>, Vec<_>) = changes
            .iter()
            .cloned()
            .partition(|change| change.new.is_none());
        let accepted: Vec<_> = unchanged(&removals, &Removed::new(self.root, &[]))?
            .into_iter()
            .flatten()
            .collect();
        let removals: Vec<_> = accepted.iter().map(|(change, _)| change.clone()).collect();
        let checked = unchanged(&others, &Removed::new(self.root, &removals))?;
        let identity = |change: &FileChange| {
            let found = Seen::metadata(&self.absolute(&change.path))?;
            let folded = change.path.as_str().to_lowercase();
            Ok::<_, SnapshotError>(found.map(|metadata| (metadata.dev(), metadata.ino(), folded)))
        };
        let mut skipped = HashSet::new();
        for (change, _) in others
            .iter()
            .zip(&checked)
            .filter(|(_, kept)| kept.is_none())
        {
            skipped.extend(identity(change)?);
        }
        let mut kept = Vec::new();
        for removal in accepted {
            if skipped.is_empty() || !identity(&removal.0)?.is_some_and(|id| skipped.contains(&id))
            {
                kept.push(removal);
            }
        }
        kept.extend(checked.into_iter().flatten());
        let (changes, seen): (Vec<_>, Vec<_>) = kept.into_iter().unzip();
        if changes.is_empty() {
            return Ok(());
        }
        // INVARIANT: Every content it writes can be read before anything changes, so
        // a store that fails it leaves the files as they are.
        Self::par_map(&changes, |change| {
            change
                .new
                .map_or(Ok(()), |entry| Ok(self.store.read(entry.id).map(drop)?))
        })?;
        self.apply(&changes, Some(&seen), &[])
    }

    /// Checks `changes` out, as [`Worktree::checkout`] describes. With `seen`,
    /// the files as found unedited (one per change), it stops at a file edited
    /// since.
    fn apply(
        &self,
        changes: &[FileChange],
        seen: Option<&[Seen]>,
        sources: &[CloneSource],
    ) -> Result<(), SnapshotError> {
        let mut parents = Dirs::new(self.root);
        let seen = |index: usize| seen.map(|seen| seen[index]);
        for (index, change) in changes.iter().enumerate() {
            if change.new.is_some() {
                continue;
            }
            let path = self.absolute(&change.path);
            parents.check(path.parent().unwrap_or(self.root))?;
            Seen::check(seen(index), &path)?;
            Self::remove(&path)?;
            for dir in path.ancestors().skip(1) {
                if dir == self.root || fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
        let (links, writes): (Vec<_>, Vec<_>) = changes
            .iter()
            .enumerate()
            .filter_map(|(index, change)| {
                Some(Write {
                    path: self.absolute(&change.path),
                    entry: change.new?,
                    seen: seen(index),
                })
            })
            .partition(|write| write.entry.kind == EntryKind::Symlink);
        let mut dirs: Vec<_> = writes
            .iter()
            .chain(&links)
            .filter_map(|write| write.path.parent())
            .collect();
        dirs.sort_unstable();
        dirs.dedup();
        for &dir in &dirs {
            parents.check(dir)?;
            fs::create_dir_all(dir).map_err(|source| SnapshotError::Io {
                path: dir.to_owned(),
                source,
            })?;
        }
        let originals = Originals::new(sources, writes.iter().map(|write| &write.entry));
        let half = if writes.len() >= Self::EARLY_SYNC {
            writes.len() / 2
        } else {
            0
        };
        let (first, second) = writes.split_at(half);
        self.write_files(first, &originals)?;
        thread::scope(|scope| {
            let early = (!first.is_empty()).then(|| {
                scope.spawn(|| {
                    self.store
                        .platform
                        .sync_batch(first.iter().map(|write| write.path.as_path()))
                })
            });
            let written = self.write_files(second, &originals);
            let synced = early.map(|early| {
                early
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            });
            written?;
            synced.transpose().map_err(StoreError::from)?;
            Ok::<_, SnapshotError>(())
        })?;
        self.check_links(&links, &dirs, &writes)?;
        self.write_files(&links, &originals)?;
        self.sync(changes, &writes)
    }

    /// Rejects a symlink in `links` that would take the place of a directory in
    /// `dirs`, one of their ancestors or a file in `writes`, under another
    /// spelling of its name. Fails if a path cannot be inspected.
    fn check_links(
        &self,
        links: &[Write],
        dirs: &[&Path],
        writes: &[Write],
    ) -> Result<(), SnapshotError> {
        let mut replaced = HashMap::new();
        for link in links {
            if let Some(meta) = Seen::metadata(&link.path)?
                && !meta.is_symlink()
            {
                replaced.insert((meta.dev(), meta.ino()), &link.path);
            }
        }
        if !replaced.is_empty() {
            let mut listed = HashSet::new();
            let ancestors = dirs
                .iter()
                .flat_map(|dir| dir.ancestors().take_while(|path| *path != self.root))
                .filter(|path| listed.insert(*path));
            for path in ancestors.chain(writes.iter().map(|write| write.path.as_path())) {
                if let Some(meta) = Seen::metadata(path)?
                    && let Some(&link) = replaced.get(&(meta.dev(), meta.ino()))
                {
                    return Err(SnapshotError::LinkCollision(link.clone()));
                }
            }
        }
        Ok(())
    }

    /// Writes `writes`, giving each core a contiguous run of files instead of
    /// one file at a time. Creating a file locks its directory, and a run mostly
    /// stays in its own directories, which is 40% faster.
    fn write_files(
        &self,
        writes: &[Write],
        originals: &Originals<'_>,
    ) -> Result<(), SnapshotError> {
        Store::<P>::on_every_core(writes, |chunk| {
            chunk
                .iter()
                .try_for_each(|write| self.write_file(write, originals))
        })
        .into_iter()
        .collect()
    }

    /// Fails with [`SnapshotError::Edited`] if the file `change` changes was
    /// edited since the snapshot `cache` describes, which `change` starts from.
    /// Returns the file as it found it, or none for a file the move adds where
    /// it finds a file or directory the move removes, under any spelling.
    fn check_unchanged(
        &self,
        change: &FileChange,
        cache: &StatCache,
        removed: &Removed<'_>,
    ) -> Result<Seen, SnapshotError> {
        let path = self.absolute(&change.path);
        let seen = Seen::at(&path)?;
        let unchanged = match (seen.0, change.old) {
            (None, None) => true,
            (Some(_), None) if removed.spelling(&path)?.is_some() => return Ok(Seen(None)),
            (Some(stat), Some(old)) => {
                cache.get(change.path.as_str(), &stat) == Some(old.id)
                    || Self::holds(&change.path, &path, old)?
            }
            _ => false,
        };
        if unchanged {
            Ok(seen)
        } else {
            Err(SnapshotError::Edited(path))
        }
    }

    /// Reads and hashes the file at `absolute` (`path` in the working copy) and
    /// returns whether it has the content and kind of `entry`. Used for files
    /// the cache can't vouch for, such as those edited just before the
    /// snapshot. A socket, FIFO or device never matches.
    fn holds(path: &RepoPath, absolute: &Path, entry: TreeEntry) -> Result<bool, SnapshotError> {
        let tracked = fs::symlink_metadata(absolute)
            .is_ok_and(|metadata| metadata.is_file() || metadata.is_symlink());
        if !tracked {
            return Ok(false);
        }
        let file = FoundFile {
            path: path.clone(),
            absolute: absolute.to_owned(),
        };
        let examined = Self::examine(&file, &StatCache::default())?;
        Ok(examined.id == entry.id && examined.stat.kind == entry.kind)
    }

    /// Makes what a checkout of `changes` wrote durable: syncs `writes`, its
    /// regular files, and every directory up to the root whose entries may
    /// have changed, which holds its symlinks.
    fn sync(&self, changes: &[FileChange], writes: &[Write]) -> Result<(), SnapshotError> {
        let write = self.store.durable_write();
        for file in writes {
            write.sync_with(&file.path);
        }
        let mut dirs = BTreeSet::new();
        for change in changes {
            let path = self.absolute(&change.path);
            for dir in path.ancestors().skip(1) {
                if !dirs.insert(dir.to_owned()) || dir == self.root {
                    break;
                }
            }
        }
        for dir in dirs.into_iter().filter(|dir| dir.is_dir()) {
            write.sync_with(dir);
        }
        write.commit().map_err(StoreError::from)?;
        Ok(())
    }

    fn absolute(&self, path: &RepoPath) -> PathBuf {
        self.root.join(path.as_str())
    }

    /// Removes a file, if there is one. A directory where a checkout writes a
    /// file is removed if it is empty, since the checkout already removed the
    /// files it held. A directory that still holds something holds files no
    /// snapshot tracks, such as a `.git`, a FIFO or a newly created file.
    /// Returns [`SnapshotError::Untracked`] if the directory is still in use.
    fn remove(path: &Path) -> Result<(), SnapshotError> {
        let io_error = |source| SnapshotError::Io {
            path: path.to_owned(),
            source,
        };
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) if path.symlink_metadata().is_ok_and(|found| found.is_dir()) => {
                match fs::remove_dir(path) {
                    Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                        Err(SnapshotError::Untracked(path.to_owned()))
                    }
                    removed => removed.map_err(io_error),
                }
            }
            removed => removed.map_err(io_error),
        }
    }

    /// Writes the file `write` describes, replacing any file there, unless that
    /// file was edited since it was seen. Clones an original if there is one,
    /// and otherwise writes from the store. Its directory must exist.
    fn write_file(&self, write: &Write, originals: &Originals<'_>) -> Result<(), SnapshotError> {
        let Write { path, entry, seen } = write;
        let (path, entry) = (path.as_path(), *entry);
        let io_error = |source| SnapshotError::Io {
            path: path.to_owned(),
            source,
        };
        Seen::check(*seen, path)?;
        Self::remove(path)?;
        if let Some(original) = originals.get(entry) {
            // INVARIANT: A clone has a new file's mode, or on some platforms the
            // original's, whose kind may differ: originals are found by
            // content. Only a regular file from a regular file is right
            // either way.
            match original.clone_to(&self.store.platform, path) {
                Some(EntryKind::File) if entry.kind == EntryKind::File => return Ok(()),
                Some(_) => return Self::set_kind(path, entry.kind).map_err(io_error),
                None => Self::remove(path)?,
            }
        }
        let blob = self.store.read(entry.id)?;
        let content = blob.blob_content().map_err(|source| StoreError::Decode {
            id: entry.id,
            source,
        })?;
        match entry.kind {
            EntryKind::Symlink => symlink(OsStr::from_bytes(content), path).map_err(io_error),
            EntryKind::Executable => fs::write(path, content)
                .and_then(|()| Self::set_kind(path, entry.kind))
                .map_err(io_error),
            EntryKind::File | EntryKind::Tree => fs::write(path, content).map_err(io_error),
        }
    }

    /// Makes a regular file executable, or not.
    fn set_kind(path: &Path, kind: EntryKind) -> io::Result<()> {
        let mode = if kind == EntryKind::Executable {
            0o755
        } else {
            0o644
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    /// Maps `items` in order, on one thread per core when there are at least
    /// `PARALLEL_THRESHOLD` items. Each thread takes the next item when it
    /// finishes one, since some files take much longer than others.
    fn par_map<T: Sync, R: Send>(
        items: &[T],
        map: impl Fn(&T) -> Result<R, SnapshotError> + Sync,
    ) -> Result<Vec<R>, SnapshotError> {
        if items.len() < Self::PARALLEL_THRESHOLD {
            return items.iter().map(map).collect();
        }
        let workers = thread::available_parallelism().map_or(4, usize::from);
        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(items.len()));
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| -> Result<(), SnapshotError> {
                        let mut local = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(item) = items.get(index) else {
                                break;
                            };
                            local.push((index, map(item)?));
                        }
                        results.lock().extend(local);
                        Ok(())
                    })
                })
                .collect();
            handles.into_iter().try_for_each(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            })
        })?;
        let mut results = results.into_inner();
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, result)| result).collect())
    }

    fn now_nanos() -> i64 {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        i64::try_from(since_epoch.as_nanos()).unwrap_or(i64::MAX)
    }
}

/// Another working copy of the repository. A checkout clones its files
/// instead of writing them from the store, when its stat cache shows them
/// unmodified.
#[derive(Debug)]
pub struct CloneSource {
    root: PathBuf,
    /// Its stat cache, read from `cache_path` the first time a checkout looks
    /// for a file in it.
    cache: OnceLock<StatCache>,
    cache_path: PathBuf,
    /// Cleared once its file system refuses a clone; files are copied from then
    /// on.
    clones: AtomicBool,
}

impl CloneSource {
    /// The working copy at `root`, whose stat cache is `cache`.
    #[must_use]
    pub fn new(root: PathBuf, cache: StatCache) -> Self {
        Self {
            root,
            cache: OnceLock::from(cache),
            cache_path: PathBuf::new(),
            clones: AtomicBool::new(true),
        }
    }

    /// The working copy at `root`, whose stat cache is saved at `cache_path`.
    /// The cache is only read if a checkout needs it.
    #[must_use]
    pub fn saved(root: PathBuf, cache_path: PathBuf) -> Self {
        Self {
            root,
            cache: OnceLock::new(),
            cache_path,
            clones: AtomicBool::new(true),
        }
    }

    fn cache(&self) -> &StatCache {
        self.cache.get_or_init(|| StatCache::load(&self.cache_path))
    }
}

/// A file of a [`CloneSource`] that its stat cache vouches for.
struct Original<'s> {
    source: &'s CloneSource,
    path: &'s str,
    id: ObjectId,
}

impl Original<'_> {
    /// Clones the file to `to`, which must not exist, or copies it where the
    /// file system cannot clone. Returns the original's kind, or `None` if the
    /// original changed since its cache was saved or cannot be read; whatever
    /// it made at `to` is left there.
    fn clone_to(&self, platform: &impl CloneFile, to: &Path) -> Option<EntryKind> {
        let from = self.source.root.join(self.path);
        let made = if self.source.clones.load(Ordering::Relaxed) {
            match platform.clone_file(&from, to) {
                Ok(()) => true,
                Err(CloneError::Unsupported { .. }) => {
                    self.source.clones.store(false, Ordering::Relaxed);
                    fs::copy(&from, to).is_ok()
                }
                Err(CloneError::Io { .. }) => false,
            }
        } else {
            fs::copy(&from, to).is_ok()
        };
        // INVARIANT: Every write moves a file's ctime forward, past the time its entry
        // settled at, so an original still matching its entry now was
        // unmodified during the clone.
        let stat = Stat::new(&fs::symlink_metadata(&from).ok()?);
        (made && self.source.cache().get(self.path, &stat) == Some(self.id)).then_some(stat.kind)
    }
}

/// The settled regular files of some [`CloneSource`]s, by blob id.
struct Originals<'s>(HashMap<ObjectId, (&'s CloneSource, &'s str)>);

impl<'s> Originals<'s> {
    /// Finds originals for the regular files among `entries`, taking each from
    /// the first of `sources` that has it. A source's stat cache is only read
    /// while some file still has no original.
    fn new<'e>(sources: &'s [CloneSource], entries: impl Iterator<Item = &'e TreeEntry>) -> Self {
        let mut originals = HashMap::new();
        if sources.is_empty() {
            return Self(originals);
        }
        let mut wanted: HashSet<ObjectId> = entries
            .filter(|entry| Self::regular(entry))
            .map(|entry| entry.id)
            .collect();
        for source in sources {
            if wanted.is_empty() {
                break;
            }
            let cache = source.cache();
            for (path, (stat, id)) in &cache.files {
                let regular = stat.kind != EntryKind::Symlink;
                if regular && cache.settled(stat) && wanted.remove(id) {
                    originals.insert(*id, (source, path.as_str()));
                }
            }
        }
        Self(originals)
    }

    /// Returns the original of a regular file. Symlinks are never cloned, even
    /// when their blob is also a file's content.
    fn get(&self, entry: TreeEntry) -> Option<Original<'s>> {
        if !Self::regular(&entry) {
            return None;
        }
        let &(source, path) = self.0.get(&entry.id)?;
        Some(Original {
            source,
            path,
            id: entry.id,
        })
    }

    fn regular(entry: &TreeEntry) -> bool {
        matches!(entry.kind, EntryKind::File | EntryKind::Executable)
    }
}

/// A failure to snapshot or check out the working copy.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// A file or directory cannot be read or written.
    #[error("cannot access {}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A file name is not UTF-8.
    #[error("cannot track {}: its name is not UTF-8", .0.display())]
    NonUtf8Name(PathBuf),
    /// A file name cannot appear in a tree.
    #[error("cannot track {}", path.display())]
    UntrackableName {
        /// The file.
        path: PathBuf,
        /// Why its name can't appear in a tree.
        source: InvalidName,
    },
    /// A checkout needs a directory where a symlink is.
    #[error("checkout needs a directory where {} is a symlink", .0.display())]
    LinkParent(PathBuf),
    /// A checkout would write a symlink whose name the file system takes for
    /// that of another file or directory it writes.
    #[error(
        "the symlink {} would take the place of another file or directory of the \
         checkout, which the file system gives the same name",
        .0.display()
    )]
    LinkCollision(PathBuf),
    /// A checkout found a file edited since the snapshot it starts from, and
    /// changed nothing.
    #[error(
        "{} changed while origin was moving the working copy, which stays where it was: run the command again",
        .0.display()
    )]
    Edited(PathBuf),
    /// A checkout would overwrite untracked files.
    #[error("untracked files block checkout at {}: move them aside and try again", .0.display())]
    Untracked(PathBuf),
    /// Objects cannot be read or stored.
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests;
