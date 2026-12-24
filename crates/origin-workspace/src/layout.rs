//! Where a working copy keeps its own state, in its `.origin` directory.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use origin_repo::config::Tokens;
use origin_repo::store::Store;
use origin_shared::RevisionId;
use origin_shared::access::{Level, PathAccess, Rights};

use crate::Error;
use crate::access::SavedAccess;

/// The working copy rooted at a directory: finds and reads the files of its
/// `.origin`. `docs/design.md` lists them under "On disk".
#[derive(Clone, Debug)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    /// The metadata directory at the root of every working copy.
    pub const DIR: &str = ".origin";

    /// The file that names the working copy's revision.
    pub const POINTER: &str = "workspace";

    /// The file that holds the stat cache.
    pub const STATE: &str = "state";

    /// The file in a workspace that shares a repository's store. It names the
    /// `.origin` of the main working copy, which holds the store.
    pub const REPOSITORY: &str = "repository";

    /// The file that exists while a command moves the working copy.
    pub const MOVING: &str = "moving";

    /// The file that holds the path rules the working copy was checked out with.
    pub const READABLE: &str = "readable";

    /// Returns the layout of the working copy rooted at `root`. Reads nothing.
    #[must_use]
    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    /// Finds the working copy that contains `start`, an absolute path.
    ///
    /// # Errors
    ///
    /// Fails if neither `start` nor any of its parents is a working copy.
    pub fn find(start: &Path) -> Result<Self, Error> {
        start
            .ancestors()
            .find(|dir| dir.join(Self::DIR).is_dir())
            .map(|root| Self::at(root.to_owned()))
            .ok_or_else(|| Error::NotFound(start.to_owned()))
    }

    /// The root of the working copy.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path of the file `name` in `.origin`.
    #[must_use]
    pub fn file(&self, name: &str) -> PathBuf {
        self.root.join(Self::DIR).join(name)
    }

    /// Returns the directory of the repository's store: this working copy's
    /// `.origin`, or the one [`Layout::REPOSITORY`] names.
    ///
    /// # Errors
    ///
    /// Fails if that file cannot be read, or the directory it names is gone.
    pub fn store(&self) -> Result<PathBuf, Error> {
        match Self::read_path(&self.file(Self::REPOSITORY)) {
            Ok(store) if store.is_dir() => Ok(store),
            Ok(store) => Err(Error::MissingRepository(store)),
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(self.root.join(Self::DIR))
            }
            Err(error) => Err(error),
        }
    }

    /// Returns the revision the working copy was last recorded as.
    ///
    /// # Errors
    ///
    /// Fails if creating the workspace never finished, or like
    /// [`Layout::revision`].
    pub fn recorded(&self) -> Result<RevisionId, Error> {
        self.revision(Self::POINTER)?
            .ok_or_else(|| Error::Incomplete(self.root.clone()))
    }

    /// Returns the revision that the file `name` in `.origin` names, or `None`
    /// if there's no such file.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or parsed.
    pub fn revision(&self, name: &str) -> Result<Option<RevisionId>, Error> {
        let path = self.file(name);
        Error::if_found(&path, fs::read_to_string(&path))?
            .map(|text| text.trim_end().parse())
            .transpose()
            .map_err(|source| Error::Malformed { path, source })
    }

    /// Returns the path rules the working copy was checked out with: its own, or
    /// else the clone's, or else full read access.
    ///
    /// # Errors
    ///
    /// Fails if a file holding the rules cannot be read or decoded.
    pub fn readable(&self, store: &Store) -> Result<PathAccess, Error> {
        if let Some(paths) = SavedAccess::read(&self.file(Self::READABLE))? {
            return Ok(paths);
        }
        let clone = SavedAccess::clone_dir(store).join(SavedAccess::RIGHTS);
        Ok(SavedAccess::read::<Rights>(&clone)?
            .map_or_else(|| PathAccess::uniform(Level::Read), |rights| rights.paths))
    }

    /// Returns what both the working copy's path rules and the saved rights of
    /// the user with `tokens` let them read. Only the rules apply if they never
    /// synced. Without a remote, that's everything.
    ///
    /// # Errors
    ///
    /// Fails if the remote, the rules or the rights cannot be read.
    pub(crate) fn visible(&self, store: &Store, tokens: &Tokens) -> Result<PathAccess, Error> {
        let Some(url) = SavedAccess::remote(store)? else {
            return Ok(PathAccess::uniform(Level::Read));
        };
        let readable = self.readable(store)?;
        let rights = SavedAccess::new(store, &url).rights(tokens)?;
        Ok(match rights {
            Some(rights) => readable.min(&rights.paths),
            None => readable,
        })
    }

    /// Returns the path that `file` holds, up to the newline that ends it.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read.
    pub fn read_path(file: &Path) -> Result<PathBuf, Error> {
        let bytes = fs::read(file).map_err(|source| Error::io(file, source))?;
        let path = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        Ok(PathBuf::from(OsStr::from_bytes(path)))
    }
}
