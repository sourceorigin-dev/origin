//! Writing the files of a snapshot a server sent, without a working copy.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};

use origin_shared::api::{FetchRecords, TargetInfo};
use origin_shared::object::DecodeError;
use origin_shared::pack::Pack;
use origin_shared::{
    Acceptance, AcceptanceId, EncodedObject, EntryKind, ObjectId, RepoPath, TargetName, Tree,
    TreeId,
};

use crate::Error;

/// A snapshot a server sent: its trees, and the blobs of the files the
/// caller reads.
#[derive(Clone, Debug)]
pub struct Snapshot {
    root: TreeId,
    objects: HashMap<ObjectId, EncodedObject>,
}

impl Snapshot {
    /// Creates the snapshot whose root tree is `root`, from `pack`, which
    /// holds its trees and blobs.
    #[must_use]
    pub fn new(root: TreeId, pack: Pack) -> Self {
        let objects = pack
            .objects
            .into_iter()
            .map(|object| (object.id(), object))
            .collect();
        Self { root, objects }
    }

    /// The snapshot's root tree.
    #[must_use]
    pub fn root(&self) -> TreeId {
        self.root
    }

    /// Returns the content of the file `name` at the snapshot's root, or
    /// `None` if there is no such file or the server withheld it.
    ///
    /// # Errors
    ///
    /// Fails if the root tree is missing or an object is malformed.
    pub fn file(&self, name: &str) -> Result<Option<Vec<u8>>, SnapshotError> {
        let root = self.root_tree()?;
        root.get(name)
            .and_then(|entry| entry.file())
            .and_then(|file| self.objects.get(&file.id))
            .map(|blob| Ok(Self::content(blob)?.to_vec()))
            .transpose()
    }

    /// Writes the files into `dir`, which it creates. Leaves out the files and
    /// directories the server withheld, and returns their paths.
    ///
    /// # Errors
    ///
    /// Fails if `dir` exists, the root tree is missing, an object is malformed,
    /// or a file cannot be written. What it wrote until then stays.
    pub fn write_to(&self, dir: &Path) -> Result<Vec<RepoPath>, SnapshotError> {
        let mut withheld = Vec::new();
        let mut pending = vec![(RepoPath::root(), self.root_tree()?)];
        while let Some((at, tree)) = pending.pop() {
            let into = dir.join(at.as_str());
            fs::create_dir(&into).map_err(|source| SnapshotError::io(&into, source))?;
            for (name, entry) in &tree {
                let path = at.join(name);
                let Some(object) = self.objects.get(&entry.id) else {
                    withheld.push(path);
                    continue;
                };
                if entry.kind.is_tree() {
                    pending.push((path, Self::tree(object)?));
                    continue;
                }
                let content = Self::content(object)?;
                let file = dir.join(path.as_str());
                Self::write_file(&file, entry.kind, content)
                    .map_err(|source| SnapshotError::io(&file, source))?;
            }
        }
        Ok(withheld)
    }

    /// Creates the file or symlink `path`. Fails if anything is there, so a
    /// name the file system takes for another is never followed or replaced.
    fn write_file(path: &Path, kind: EntryKind, content: &[u8]) -> io::Result<()> {
        if kind == EntryKind::Symlink {
            return symlink(OsStr::from_bytes(content), path);
        }
        let mode = if kind == EntryKind::Executable {
            0o777
        } else {
            0o666
        };
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)?
            .write_all(content)
    }

    fn root_tree(&self) -> Result<Tree, SnapshotError> {
        let root = self
            .objects
            .get(&self.root.into())
            .ok_or(SnapshotError::MissingRoot(self.root))?;
        Self::tree(root)
    }

    fn tree(object: &EncodedObject) -> Result<Tree, SnapshotError> {
        object
            .decode_as()
            .map_err(|source| SnapshotError::decode(object, source))
    }

    fn content(object: &EncodedObject) -> Result<&[u8], SnapshotError> {
        object
            .blob_content()
            .map_err(|source| SnapshotError::decode(object, source))
    }
}

/// An acceptance and the files it holds, ready to be written to a directory.
/// [`Repo::export`](crate::Repo::export) fetches one.
#[derive(Clone, Debug)]
pub struct Export {
    /// The acceptance's id: what to record as built, and to export the same
    /// files again.
    pub id: AcceptanceId,
    /// The acceptance.
    pub acceptance: Acceptance,
    snapshot: Snapshot,
}

impl Export {
    /// Returns the tip of `target`, given every target of the repository.
    ///
    /// # Errors
    ///
    /// Fails if `targets` doesn't list the target.
    pub fn tip(targets: &[TargetInfo], target: &TargetName) -> Result<AcceptanceId, Error> {
        TargetInfo::tip(targets, target).ok_or_else(|| Error::UnknownTarget(target.clone()))
    }

    /// Returns the request for the record of the acceptance `id`, whose
    /// response [`Export::new`] takes.
    #[must_use]
    pub fn record(id: AcceptanceId) -> FetchRecords {
        FetchRecords {
            ids: vec![id.into()],
        }
    }

    /// Creates the export of the acceptance `id` of `target` from `record`, the
    /// response to [`Export::record`], and `contents`, its whole snapshot.
    ///
    /// # Errors
    ///
    /// Fails if `record` doesn't hold the acceptance, or it is malformed or of
    /// another target.
    pub fn new(
        target: &TargetName,
        id: AcceptanceId,
        record: &Pack,
        contents: Pack,
    ) -> Result<Self, Error> {
        let acceptance: Acceptance = record
            .objects
            .iter()
            .find(|object| object.id() == id.into())
            .ok_or(Error::UnknownAcceptance(id))?
            .decode_as()
            .map_err(|source| Error::NotAnAcceptance { id, source })?;
        if acceptance.body().target != target.id() {
            return Err(Error::OtherTarget {
                id,
                target: target.clone(),
            });
        }
        Ok(Self {
            id,
            snapshot: Snapshot::new(acceptance.body().state, contents),
            acceptance,
        })
    }

    /// Writes the files into `dir`, which must not exist, in a directory that
    /// does. `dir` appears once every file is written, so a failure or a crash
    /// of the process leaves nothing there. The files aren't synced to disk:
    /// after a power loss, export again. Blocks on the file system.
    ///
    /// # Errors
    ///
    /// Fails if `dir` exists, the server withheld a file the caller may not
    /// read, an object is malformed, or a file cannot be written.
    pub fn write_to(&self, dir: &Path) -> Result<(), SnapshotError> {
        if dir.symlink_metadata().is_ok() {
            return Err(SnapshotError::Exists(dir.to_owned()));
        }
        let parent = match dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let staging = tempfile::Builder::new()
            .prefix(".origin-export-")
            .tempdir_in(parent)
            .map_err(|source| SnapshotError::io(parent, source))?;
        let files = staging.path().join("files");
        let withheld = self.snapshot.write_to(&files)?;
        if let Some(path) = withheld.first() {
            return Err(SnapshotError::Withheld {
                path: path.clone(),
                count: withheld.len(),
            });
        }
        fs::rename(&files, dir).map_err(|source| SnapshotError::io(dir, source))
    }
}

/// A failure to read or write the files of a snapshot.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// A file or directory cannot be written.
    #[error("cannot write {}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// Something is already where an export goes.
    #[error("{} already exists: export into a new directory", .0.display())]
    Exists(PathBuf),
    /// The snapshot has content the server didn't send, so an export would lack
    /// files.
    #[error("the server withheld `{path}` ({count} withheld in all): use a token that may read it")]
    Withheld {
        /// The first file or directory withheld.
        path: RepoPath,
        /// How many files and directories were withheld.
        count: usize,
    },
    /// The snapshot's root tree is missing from what the server sent.
    #[error("the server sent no root tree {0}")]
    MissingRoot(TreeId),
    /// A tree or blob is malformed.
    #[error("object {id} is malformed")]
    Decode {
        /// The object.
        id: ObjectId,
        /// What is wrong.
        source: DecodeError,
    },
}

impl SnapshotError {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }

    fn decode(object: &EncodedObject, source: DecodeError) -> Self {
        Self::Decode {
            id: object.id(),
            source,
        }
    }
}
