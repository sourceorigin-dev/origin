//! Writing the files of a snapshot a server sent, without a working copy.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};

use origin_shared::access::{Level, PathAccess, Rights};
use origin_shared::api::{FetchRecords, TargetInfo};
use origin_shared::object::DecodeError;
use origin_shared::pack::Pack;
use origin_shared::{
    Acceptance, AcceptanceId, EncodedObject, EntryKind, ObjectId, RepoPath, TargetName, Tree,
    TreeEntry, TreeId,
};

use crate::Error;

/// A snapshot a server sent: the trees and blobs the caller may read.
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
        self.tree(&RepoPath::root(), self.root)?
            .get(name)
            .and_then(|entry| entry.file())
            .and_then(|file| self.objects.get(&file.id))
            .map(|blob| Ok(Self::content(blob)?.to_vec()))
            .transpose()
    }

    /// Writes the files into `dir`, which it creates. Leaves out the files the
    /// server withheld.
    ///
    /// # Errors
    ///
    /// Fails if `dir` exists, the server withheld a whole directory, an object
    /// is malformed, or a file cannot be written. What it wrote until then
    /// stays.
    pub fn write_to(&self, dir: &Path) -> Result<(), SnapshotError> {
        for (path, entry) in self.entries()? {
            let to = dir.join(path.as_str());
            let written = if entry.kind.is_tree() {
                fs::create_dir(&to)
            } else if let Some(blob) = self.objects.get(&entry.id) {
                Self::write_file(&to, entry.kind, Self::content(blob)?)
            } else {
                Ok(())
            };
            written.map_err(|source| SnapshotError::io(&to, source))?;
        }
        Ok(())
    }

    /// Lists the root, then every file and directory, each after the directory
    /// it is in. Fails if a tree is missing or malformed.
    fn entries(&self) -> Result<Vec<(RepoPath, TreeEntry)>, SnapshotError> {
        let root = TreeEntry {
            kind: EntryKind::Tree,
            id: self.root.into(),
        };
        let mut entries = vec![(RepoPath::root(), root)];
        let mut next = 0;
        while let Some((dir, entry)) = entries.get(next).cloned() {
            next += 1;
            if let Some(tree) = entry.subtree() {
                let tree = self.tree(&dir, tree)?;
                entries.extend(tree.iter().map(|(name, &entry)| (dir.join(name), entry)));
            }
        }
        Ok(entries)
    }

    /// Creates the file or symlink `path`. Fails if anything is there, without
    /// following or replacing it.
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

    /// Returns the tree `id`, the directory `path`.
    fn tree(&self, path: &RepoPath, id: TreeId) -> Result<Tree, SnapshotError> {
        let object = self
            .objects
            .get(&id.into())
            .ok_or_else(|| SnapshotError::Withheld(path.clone()))?;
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
    /// The acceptance's id. Pass it to [`Repo::export`](crate::Repo::export) to
    /// fetch the same files again.
    pub id: AcceptanceId,
    /// The acceptance.
    pub acceptance: Acceptance,
    snapshot: Snapshot,
    /// What the caller may read of the snapshot.
    access: PathAccess,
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
    /// response to [`Export::record`], `contents`, its whole snapshot, and the
    /// caller's `rights`. Whoever sees a repository reads all of its policy.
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
        rights: Rights,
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
            access: if *target == TargetName::POLICY {
                PathAccess::uniform(Level::Read)
            } else {
                rights.paths
            },
        })
    }

    /// Writes the files into `dir`, which must not exist, in a directory that
    /// does. An empty `dir` made meanwhile is replaced. `dir` appears once every file is written, so a failure leaves nothing
    /// there. A killed process can leave a `.origin-export-*` directory beside it,
    /// which is safe to delete. The files aren't synced to disk, so a power loss
    /// can damage them. Blocks on the file system.
    ///
    /// # Errors
    ///
    /// Fails if `dir` exists, the caller may not read a file or directory, an
    /// object is malformed, or a file cannot be written.
    pub fn write_to(&self, dir: &Path) -> Result<(), SnapshotError> {
        if dir.symlink_metadata().is_ok() {
            return Err(SnapshotError::Exists(dir.to_owned()));
        }
        let withheld = self.snapshot.entries()?.into_iter().find(|(path, entry)| {
            !self.access.reads_entry(path, entry) || !self.snapshot.objects.contains_key(&entry.id)
        });
        if let Some((path, _)) = withheld {
            return Err(SnapshotError::Withheld(path));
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
        self.snapshot.write_to(&files)?;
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
    /// The caller may not read this file or directory of the snapshot, or the
    /// server didn't send it.
    #[error("the server withheld `{0}`: use a token that may read it")]
    Withheld(RepoPath),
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
