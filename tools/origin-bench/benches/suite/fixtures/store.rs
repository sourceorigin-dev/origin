use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::Path;

use origin_os::{
    CloneError, CloneFile, Durability, Error, FileLock, FileSystem, FsKind, Native, Platform,
    ReadAt,
};
use origin_src::store::Store;

/// An initialized store in a temporary directory, removed when dropped.
pub struct TempStore<P = Native> {
    dir: tempfile::TempDir,
    store: Store<P>,
}

impl TempStore {
    pub fn new() -> Self {
        Self::on(Native::default())
    }
}

impl<P: Platform> TempStore<P> {
    pub fn on(platform: P) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), platform);
        store.init().expect("the store initializes");
        Self { dir, store }
    }

    /// Returns the same store on the native platform, to measure what a setup
    /// that skipped its syncs wrote.
    pub fn native(self) -> TempStore {
        let store = Store::new(self.store.root().to_owned(), Native::default());
        TempStore {
            dir: self.dir,
            store,
        }
    }
}

impl TempStore {
    /// Returns the directory to keep while the store is used, and the store.
    pub fn into_parts(self) -> (tempfile::TempDir, Store) {
        (self.dir, self.store)
    }
}

impl<P> Deref for TempStore<P> {
    type Target = Store<P>;

    fn deref(&self) -> &Store<P> {
        &self.store
    }
}

/// The native platform without one of its features.
#[derive(Clone, Copy, Debug)]
pub struct Without {
    syncs: bool,
    clones: bool,
}

impl Without {
    /// Skips every sync, to measure what syncs cost, or to set up faster.
    pub const SYNCS: Self = Self {
        syncs: false,
        clones: true,
    };

    /// Clones no files, as on a file system that can't.
    pub const CLONES: Self = Self {
        syncs: true,
        clones: false,
    };
}

impl Durability for Without {
    fn sync_file(&self, file: &File) -> io::Result<()> {
        if self.syncs {
            Native::default().sync_file(file)?;
        }
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.syncs {
            Native::default().sync_dir(dir)?;
        }
        Ok(())
    }

    fn sync_batch<'f>(&self, files: impl IntoIterator<Item = &'f Path>) -> Result<(), Error> {
        if self.syncs {
            Native::default().sync_batch(files)?;
        }
        Ok(())
    }
}

impl FileLock for Without {}

impl ReadAt for Without {}

impl CloneFile for Without {
    fn cannot_clone(&self, error: &io::Error) -> bool {
        !self.clones || Native::default().cannot_clone(error)
    }

    fn clone_file(&self, from: &Path, to: &Path) -> Result<(), CloneError> {
        if self.clones {
            return Native::default().clone_file(from, to);
        }
        Err(CloneError::Unsupported {
            from: from.to_owned(),
            to: to.to_owned(),
            source: io::ErrorKind::Unsupported.into(),
        })
    }
}

impl FileSystem for Without {
    fn file_system(&self, path: &Path) -> io::Result<FsKind> {
        Native::default().file_system(path)
    }
}
