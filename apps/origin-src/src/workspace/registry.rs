//! Workspaces: working copies that share a repository's store and index, like
//! git worktrees. Each has its own current change and stat cache.
//!
//! The main working copy's `.origin/workspaces/` holds a file for each other
//! workspace, named by the hash of its root and containing that root. Creating
//! one registers it, names the repository in `.origin/repository` and its
//! revision in `.origin/creating`, checks out its files, and only then writes
//! its `.origin/workspace`, so a crash leaves only a workspace that `origin
//! workspace rm` removes, which records its draft first.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{self, Path, PathBuf};

use origin_platform::DurableWrite;
use origin_shared::{ChangeId, Digest, EncodedObject, Record, RecordId, Revision, Tree};

use super::{Workspace, WorkspaceError};
use crate::oplog::Why;
use crate::worktree::Worktree;

impl Workspace {
    /// The directory in the store's `.origin` that holds a file for each workspace.
    const REGISTRY: &str = "workspaces";

    /// `origin workspace new [--change <change>] [<path>]`: creates a workspace at
    /// `path`, by default next to the main working copy, and checks out the
    /// change's head in it. Without a change, it starts a new change on the working
    /// copy's base, next to the working copy's change.
    ///
    /// # Errors
    ///
    /// Fails if `path` is inside a working copy or has files, the change cannot be
    /// found or has diverged, or the workspace cannot be written.
    pub fn add_workspace(
        &mut self,
        change: Option<&str>,
        path: Option<&Path>,
    ) -> Result<(), WorkspaceError> {
        let mut working_copy = self.refresh()?;
        let (id, revision, records) = if let Some(change) = change {
            let change = working_copy.find_change(change)?;
            let head = Self::single_head(&working_copy.index, change)?;
            (head, self.store.get(head)?, Vec::new())
        } else {
            let description = EncodedObject::attachment(b"");
            let base = working_copy.revision.base;
            let revision = Revision {
                timestamp: self.store.now(),
                change: ChangeId::random().map_err(WorkspaceError::Random)?,
                predecessors: Vec::new(),
                base,
                deps: Vec::new(),
                snapshot: self.base_tree(base)?,
                description: description.id().into(),
                author: self.config.user(),
            };
            let encoded = revision.encode();
            let id = encoded.id().into();
            let conflicts = self.base_conflicts(&mut working_copy.index, base)?;
            let layers = self.revision_layers(vec![description], &encoded, &conflicts);
            (id, revision, layers)
        };
        let root = self.new_root(path, revision.change)?;
        self.write(&records)?;
        let store = self.store.clone();
        let store = store.with_actor(self.store.actor().in_workspace(&root));
        let mut workspace = Self::at(root, store, self.config.clone(), id);
        let empty = Tree::default().encode().id().into();
        let changes = workspace.changes(empty, RecordId::Revision(id))?;
        let registered = self.registered(&workspace.root);
        self.write_durably(registered, &Self::path_bytes(&workspace.root))?;
        let repository = Self::path_bytes(self.store.root());
        workspace.write_durably(workspace.meta(Self::REPOSITORY), &repository)?;
        workspace.lock = Some(Self::lock_at(&workspace.root)?);
        workspace.write_durably(workspace.meta(Self::CREATING), format!("{id}\n").as_bytes())?;
        workspace.checkout(&changes, None)?;
        if Self::saved_remote(&workspace.store)?.is_some() {
            workspace.save_readable()?;
        }
        workspace.publish_pointer(None, id, Why::Command)?;
        println!("Created workspace {}", workspace.root.display());
        println!("Working copy: {}", workspace.headline(&revision)?);
        println!("On top of: {}", workspace.describe_base(revision.base)?);
        Ok(())
    }

    /// `origin workspace list`: prints each workspace's root and working copy as of
    /// its last snapshot, marking this one.
    ///
    /// # Errors
    ///
    /// Fails if the workspaces cannot be listed, or the records they point at
    /// cannot be read.
    pub fn list_workspaces(&self) -> Result<(), WorkspaceError> {
        for root in self.workspaces()? {
            let marker = if root == self.root { '@' } else { ' ' };
            let state = if root.is_dir() {
                match Self::read_revision(&root, Self::POINTER)? {
                    Some(id) => self.headline(&self.store.get(id)?)?,
                    None => "(incomplete)".to_owned(),
                }
            } else {
                "(missing)".to_owned()
            };
            println!("{marker} {}: {state}", root.display());
        }
        Ok(())
    }

    /// `origin workspace rm <path>`: waits for any command working in a workspace,
    /// `origin workspace new` included, and snapshots it, so its work stays a
    /// revision of its change, then deletes it.
    ///
    /// # Errors
    ///
    /// Fails if `path` is the main working copy or isn't a workspace, if the
    /// workspace is behind its change and has edits, which no revision would then
    /// hold, if a file on disk is withheld from the draft, or if the workspace
    /// cannot be snapshotted or deleted.
    pub fn remove_workspace(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        self.lock = None;
        let root = Self::canonical(path)?;
        if root == self.main_root() {
            return Err(WorkspaceError::RemoveMain(root));
        }
        let registered = self.registered(&root);
        if !registered.exists() {
            return Err(WorkspaceError::UnknownWorkspace(root));
        }
        if root.join(Self::META_DIR).is_dir() {
            drop(Self::lock_at(&root)?);
        }
        if Self::read_revision(&root, Self::POINTER)?.is_some() {
            let mut workspace = Self::open(&root, self.config.clone(), self.store.actor())?;
            if workspace.borrows_access()? {
                workspace.refresh_access()?;
            }
            let working_copy = workspace.save_draft()?;
            if let Some(file) = Worktree::new(&root, &workspace.store)
                .withheld_for_removal(Some(working_copy.revision.snapshot))?
            {
                return Err(WorkspaceError::WithheldFile(file));
            }
            let working_copy = if working_copy.files == working_copy.revision.snapshot {
                working_copy
            } else {
                workspace.following(working_copy)?
            };
            println!(
                "Kept its working copy: {}",
                workspace.headline(&working_copy.revision)?
            );
        } else {
            let snapshot = Self::read_revision(&root, Self::CREATING)?
                .map(|id| self.store.get(id).map(|revision| revision.snapshot))
                .transpose()?;
            if let Some(file) =
                Worktree::new(&root, &self.removal_access()?).withheld_for_removal(snapshot)?
            {
                return Err(WorkspaceError::WithheldFile(file));
            }
        }
        match fs::remove_dir_all(&root) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(WorkspaceError::io(&root, error));
            }
            _ => {}
        }
        fs::remove_file(&registered).map_err(|source| WorkspaceError::io(&registered, source))?;
        self.store
            .sync_dir(&self.store.root().join(Self::REGISTRY))?;
        println!("Removed workspace {}", root.display());
        Ok(())
    }

    /// Returns where to create a workspace for `change`: `path`, or by default a
    /// directory next to the main working copy. It must be empty, and not inside a
    /// working copy.
    fn new_root(&self, path: Option<&Path>, change: ChangeId) -> Result<PathBuf, WorkspaceError> {
        let root = if let Some(path) = path {
            Self::canonical(path)?
        } else {
            let main = self.main_root();
            let mut name = main.file_name().unwrap_or("workspace".as_ref()).to_owned();
            name.push(format!("-{}", change.short()));
            main.with_file_name(name)
        };
        if root
            .ancestors()
            .any(|dir| dir.join(Self::META_DIR).exists())
        {
            return Err(WorkspaceError::Nested(root));
        }
        match fs::read_dir(&root).map(|mut entries| entries.next().is_some()) {
            Ok(true) => Err(WorkspaceError::NotEmpty(root)),
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(WorkspaceError::io(&root, error))
            }
            _ => Ok(root),
        }
    }

    /// Returns the roots of every workspace: the main working copy's first, then
    /// the others' in order.
    pub(super) fn workspaces(&self) -> Result<Vec<PathBuf>, WorkspaceError> {
        let dir = self.store.root().join(Self::REGISTRY);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(vec![self.main_root().to_owned()]);
            }
            Err(source) => return Err(WorkspaceError::io(&dir, source)),
        };
        let mut roots = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| WorkspaceError::io(&dir, source))?;
            if DurableWrite::<()>::is_temporary(&entry.file_name()) {
                continue;
            }
            roots.push(Self::read_path(&entry.path())?);
        }
        roots.sort();
        roots.insert(0, self.main_root().to_owned());
        Ok(roots)
    }

    /// Returns the root of the main working copy, whose `.origin` holds the store.
    fn main_root(&self) -> &Path {
        self.store.root().parent().unwrap_or(Path::new("/"))
    }

    /// Returns the registry file of the workspace at `root`.
    fn registered(&self, root: &Path) -> PathBuf {
        let name = Digest::of(root.as_os_str().as_bytes()).to_hex();
        self.store.root().join(Self::REGISTRY).join(name)
    }

    /// Encodes a path as a line of a file, which [`Workspace::read_path`] reads.
    fn path_bytes(path: &Path) -> Vec<u8> {
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.push(b'\n');
        bytes
    }

    /// Returns the path in a file written with [`Workspace::path_bytes`].
    pub(super) fn read_path(file: &Path) -> Result<PathBuf, WorkspaceError> {
        let bytes = fs::read(file).map_err(|source| WorkspaceError::io(file, source))?;
        let path = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        Ok(PathBuf::from(OsStr::from_bytes(path)))
    }

    /// Returns `path` made absolute: its nearest existing ancestor resolved,
    /// without symlinks or `..`, then the components that don't exist yet, as
    /// given. A dangling symlink counts as not existing, so it stays as given too,
    /// and creating anything under it fails. Creates nothing.
    pub(super) fn canonical(path: &Path) -> Result<PathBuf, WorkspaceError> {
        let absolute = path::absolute(path).map_err(|source| WorkspaceError::io(path, source))?;
        let mut missing = Vec::new();
        let mut existing = absolute.as_path();
        loop {
            match fs::canonicalize(existing) {
                Ok(resolved) => {
                    return Ok(missing
                        .iter()
                        .rev()
                        .fold(resolved, |resolved, name| resolved.join(name)));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let (Some(parent), Some(name)) = (existing.parent(), existing.file_name())
                    else {
                        return Err(WorkspaceError::io(path, error));
                    };
                    missing.push(name);
                    existing = parent;
                }
                Err(source) => return Err(WorkspaceError::io(existing, source)),
            }
        }
    }
}
