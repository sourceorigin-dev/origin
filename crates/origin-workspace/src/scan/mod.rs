//! Reads the files of a working copy: which ones Origin tracks, and what they
//! hold.

mod cache;
mod list;

use std::fs::{self, File};
use std::io;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use origin_os::Platform;
use origin_repo::store::{Batch, Drafted, Store, StoreError};
use origin_repo::tree::Snapshots;
use origin_shared::object::{ContentHasher, ObjectKind};
use origin_shared::{
    EncodedObject, EntryKind, EntryName, InvalidName, ObjectId, Record, RepoPath, Tree, TreeEntry,
    TreeId,
};
use parking_lot::Mutex;

pub use self::cache::{Stat, StatCache};
use self::list::{Listed, Scope};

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
    read: Option<Drafted>,
}

/// The snapshot of a working copy's files, not yet stored.
pub struct Draft {
    /// The root tree.
    pub root: TreeId,
    /// The trees, which the store may not have yet.
    pub trees: Vec<EncodedObject>,
    /// The blobs of the files that were read, unless they were written.
    pub blobs: Vec<(ObjectId, Drafted)>,
    /// The stat cache to use next, if it changed.
    pub cache: Option<StatCache>,
}

/// Scans the working copy rooted at `root`, whose recorded trees and path
/// rules are in `store`.
pub struct Scanner<'a, P> {
    root: &'a Path,
    store: &'a Store<P>,
}

impl<'a, P: Platform> Scanner<'a, P> {
    /// Below this many items, work runs on one thread, since threads would
    /// cost more than they save.
    pub const PARALLEL_THRESHOLD: usize = 64;

    /// Returns a scanner of the working copy rooted at `root`.
    #[must_use]
    pub fn new(root: &'a Path, store: &'a Store<P>) -> Self {
        Self { root, store }
    }

    /// Returns where `path` is on disk and its metadata, or none if it is the
    /// root, missing, or reached through a symlink or a file. A
    /// case-insensitive volume also finds names that differ in case.
    ///
    /// # Errors
    ///
    /// Fails if a component cannot be inspected.
    pub fn locate(&self, path: &RepoPath) -> Result<Option<(PathBuf, fs::Metadata)>, ScanError> {
        let mut file = self.root.to_path_buf();
        let mut found: Option<fs::Metadata> = None;
        for component in path.components() {
            if found.as_ref().is_some_and(|metadata| !metadata.is_dir()) {
                return Ok(None);
            }
            file.push(component);
            found = Stat::metadata(&file)?;
            if found.is_none() {
                return Ok(None);
            }
        }
        Ok(found.map(|metadata| (file, metadata)))
    }

    /// Whether the directories on the way to `path` list its exact name, even on
    /// a case-insensitive volume.
    ///
    /// # Errors
    ///
    /// Fails if a directory cannot be read.
    pub fn lists(&self, path: &RepoPath) -> Result<bool, ScanError> {
        let mut dir = self.root.to_path_buf();
        for component in path.components() {
            let listed = fs::read_dir(&dir)
                .and_then(|mut entries| {
                    entries
                        .find_map(|entry| match entry {
                            Ok(entry) => (entry.file_name() == component).then_some(Ok(())),
                            Err(error) => Some(Err(error)),
                        })
                        .transpose()
                })
                .map_err(|source| ScanError::Io {
                    path: dir.clone(),
                    source,
                })?;
            if listed.is_none() {
                return Ok(false);
            }
            dir.push(component);
        }
        Ok(true)
    }

    /// Lists the files tracked in `base` that are still on disk, and new files
    /// outside the ignore rules. Leaves out paths the user may not read.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::draft`].
    pub fn paths(&self, base: Option<TreeId>) -> Result<Vec<RepoPath>, ScanError> {
        let files = self.walk(base)?.files;
        Ok(files.into_iter().map(|file| file.path).collect())
    }

    /// Lists the same files as [`Self::paths`] with their kinds and content
    /// ids, reading those `cache` can't vouch for.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::draft`].
    pub fn entries(
        &self,
        base: Option<TreeId>,
        cache: &StatCache,
    ) -> Result<Vec<(RepoPath, TreeEntry)>, ScanError> {
        let files = self.walk(base)?.files;
        let entries = Self::par_map(&files, |file| {
            let Examined { stat, id, .. } = Self::examine(file, cache, None)?;
            Ok::<_, ScanError>(TreeEntry {
                kind: stat.kind,
                id,
            })
        })?;
        Ok(files
            .into_iter()
            .map(|file| file.path)
            .zip(entries)
            .collect())
    }

    /// Returns the snapshot of the same files as [`Self::paths`], reading those
    /// `cache` can't vouch for. Writes their blobs in `batch`, if given, and
    /// nothing else.
    ///
    /// # Errors
    ///
    /// Fails if the working copy or a required tree in `base` cannot be read,
    /// a file name cannot be tracked, or a blob cannot be written.
    pub fn draft(
        &self,
        base: Option<TreeId>,
        cache: &StatCache,
        batch: Option<&Batch<'_, P>>,
    ) -> Result<Draft, ScanError> {
        let scanned_at = Self::now_nanos();
        let Walk {
            dirs,
            depths,
            files,
        } = self.walk(base)?;
        let mut examined = Self::par_map(&files, |file| Self::examine(file, cache, batch))?;
        let unchanged =
            files.len() == cache.files.len() && examined.iter().all(|file| file.read.is_none());
        if let Some(root) = cache.root.filter(|_| unchanged) {
            return Ok(Draft {
                root,
                trees: Vec::new(),
                blobs: Vec::new(),
                cache: None,
            });
        }

        let blobs = if batch.is_none() {
            examined
                .iter_mut()
                .filter_map(|file| Some((file.id, file.read.take()?)))
                .collect()
        } else {
            Vec::new()
        };
        let mut objects = Vec::new();
        let mut trees = vec![None; dirs.len()];
        for depth in depths.into_iter().rev() {
            let built = Self::par_map(&dirs[depth.clone()], |dir| {
                Ok::<_, ScanError>(Self::build_tree(dir, &trees, &examined))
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
        Ok(Draft {
            root,
            trees: objects,
            blobs,
            cache: Some(next),
        })
    }

    /// Lists the working copy one depth at a time, listing each depth's
    /// directories in parallel.
    fn walk(&self, base: Option<TreeId>) -> Result<Walk, ScanError> {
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
    /// Writes the blob of a file it read in `batch`, if given.
    fn examine(
        file: &FoundFile,
        cache: &StatCache,
        batch: Option<&Batch<'_, P>>,
    ) -> Result<Examined, ScanError> {
        let io_error = |source| ScanError::Io {
            path: file.absolute.clone(),
            source,
        };
        let stat = Stat::new(&fs::symlink_metadata(&file.absolute).map_err(io_error)?);
        if let Some(id) = cache.get(file.path.as_str(), &stat) {
            return Ok(Examined {
                stat,
                id,
                read: None,
            });
        }
        let (id, read) = if stat.kind == EntryKind::Symlink {
            let target = fs::read_link(&file.absolute).map_err(io_error)?;
            let blob = EncodedObject::blob(target.as_os_str().as_bytes());
            if let Some(batch) = batch {
                batch.write(&blob)?;
            }
            (blob.id(), Drafted::Object(blob))
        } else {
            let id = if let Some(batch) = batch {
                batch.write_file(&file.absolute, stat.size)?
            } else {
                let mut hasher = ContentHasher::new(ObjectKind::Blob);
                File::open(&file.absolute)
                    .and_then(|content| hasher.read(content))
                    .map_err(io_error)?;
                hasher.id()
            };
            (id, Drafted::File(file.absolute.clone()))
        };
        Ok(Examined {
            stat,
            id,
            read: Some(read),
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

    /// Reads and hashes the file at `absolute` (`path` in the working copy) and
    /// returns whether it has the content and kind of `entry`. A socket, FIFO or
    /// device never matches.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read.
    pub fn holds(path: &RepoPath, absolute: &Path, entry: TreeEntry) -> Result<bool, ScanError> {
        let tracked = fs::symlink_metadata(absolute)
            .is_ok_and(|metadata| metadata.is_file() || metadata.is_symlink());
        if !tracked {
            return Ok(false);
        }
        let file = FoundFile {
            path: path.clone(),
            absolute: absolute.to_owned(),
        };
        let examined = Self::examine(&file, &StatCache::default(), None)?;
        Ok(examined.id == entry.id && examined.stat.kind == entry.kind)
    }

    /// Maps `items` in order, on one thread per core when there are at least
    /// `PARALLEL_THRESHOLD` items. Each thread takes the next item when it
    /// finishes one, since some files take much longer than others.
    ///
    /// # Errors
    ///
    /// Fails if `map` fails on an item.
    pub fn par_map<T: Sync, R: Send, E: Send>(
        items: &[T],
        map: impl Fn(&T) -> Result<R, E> + Sync,
    ) -> Result<Vec<R>, E> {
        if items.len() < Self::PARALLEL_THRESHOLD {
            return items.iter().map(map).collect();
        }
        let workers = thread::available_parallelism().map_or(4, usize::from);
        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(items.len()));
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| -> Result<(), E> {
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

/// A failure to read the files of a working copy.
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    /// A file or directory cannot be read.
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
    /// The recorded trees cannot be read.
    #[error(transparent)]
    Store(#[from] StoreError),
}
