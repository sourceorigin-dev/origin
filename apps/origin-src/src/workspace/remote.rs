//! The sync commands: `clone`, `remote`, `fetch`, `pull` and `push`, and
//! fetching the snapshots a lazy clone lacks.
//!
//! A repository has at most one remote, named in `.origin/remote` and shared by
//! its workspaces. A clone holds only the snapshots it read, and fetches the
//! others when a command needs them. The remote's event cursor as of each
//! user's last fetch, with its op log's generation, is kept with their rights
//! ([`Workspace::own_access`]), so their next fetch only compares the changes that
//! moved since ([`Sync::moved`]). The design's "Sync" section describes both.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::OnceLock;

use origin_platform::Native;
use origin_shared::{
    Base, ChangeId, EncodedObject, Record, RecordId, Revision, RevisionId, TargetName, Tree,
};

use super::{Workspace, WorkspaceError};
use crate::config::UserConfig;
use crate::index::Index;
use crate::oplog::{Actor, Why};
use crate::remote::{Remote, RemoteError, RemoteUrl};
use crate::store::Store;
use crate::sync::{Advanced, Cursor, Fetch, Pushed, Sync, SyncError};

impl Workspace {
    /// The file in the repository's `.origin` that names its remote.
    const REMOTE: &str = "remote";

    /// `origin clone <url> [<path>] [--target <target>]`: creates a repository in
    /// `path`, which defaults to the last component of `url`. The clone follows
    /// `policy` and `target` and starts a change on the target's tip. Only that
    /// tip and the policy history are fetched.
    ///
    /// # Errors
    ///
    /// Fails if `path` has files or another clone claimed it first, the remote
    /// cannot be reached or has no such target, or the repository cannot be
    /// written. A failed clone leaves nothing behind but the empty directory it was
    /// made in.
    pub fn clone(
        url: &str,
        path: Option<&Path>,
        target: &TargetName,
        config: UserConfig,
        actor: &Actor,
    ) -> Result<Self, WorkspaceError> {
        let url = RemoteUrl::parse(url)?;
        let path = match path {
            Some(path) => path.to_owned(),
            None => PathBuf::from(url.name().ok_or(WorkspaceError::Unnamed)?),
        };
        let root = Self::canonical(&path)?;
        if fs::read_dir(&root).is_ok_and(|mut entries| entries.next().is_some()) {
            return Err(WorkspaceError::NotEmpty(root));
        }
        let created = root
            .ancestors()
            .take_while(|dir| dir.symlink_metadata().is_err())
            .last()
            .map(Path::to_owned);
        Self::claim(&root)?;
        let cloned = Self::open_remote(&url, &config)
            .and_then(|remote| Self::clone_into(root.clone(), &url, remote, target, config, actor));
        if cloned.is_err() {
            let _ = Self::undo_clone(&root, created.as_deref());
        }
        cloned
    }

    /// Claims `root` for a clone by creating its `.origin`, and `root` and its
    /// parents if missing. Fails if anything got there first, such as another clone
    /// into it, so a clone only ever cleans up a directory it claimed.
    fn claim(root: &Path) -> Result<(), WorkspaceError> {
        fs::create_dir_all(root).map_err(|source| WorkspaceError::io(root, source))?;
        let meta = root.join(Self::META_DIR);
        match fs::create_dir(&meta) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(WorkspaceError::NotEmpty(root.to_owned()))
            }
            claimed => claimed.map_err(|source| WorkspaceError::io(&meta, source)),
        }
    }

    /// Removes what a failed clone into `root`, which it claimed, left: the topmost
    /// directory it `created`, if it created any, or else everything in `root`,
    /// which was empty.
    fn undo_clone(root: &Path, created: Option<&Path>) -> io::Result<()> {
        if let Some(created) = created {
            return fs::remove_dir_all(created);
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn clone_into(
        root: PathBuf,
        url: &RemoteUrl,
        remote: Remote,
        target: &TargetName,
        mut config: UserConfig,
        actor: &Actor,
    ) -> Result<Self, WorkspaceError> {
        let meta = root.join(Self::META_DIR);
        let store = Store::new(meta, Native::default()).with_actor(actor.in_workspace(&root));
        store.init()?;
        let identity = remote.identity()?;
        let remote = remote.pinned(identity)?;
        let rights = remote.whoami()?;
        Self::save_access(&store, &url.to_string(), &config, &rights, true)?;
        config.sign_in(rights.principal);
        let store = store.with_withheld(rights.paths);
        let sync = Sync::new(&store, &remote, config.node().clone(), config.user())?;
        let cursor = sync.moved(None)?.cursor;
        sync.fetch_chains(slice::from_ref(target))?;
        let tip = store
            .head(target)?
            .ok_or_else(|| WorkspaceError::UnknownTarget(target.clone()))?;
        let state = store.get(tip.acceptance)?.body().state;
        sync.need(RecordId::Acceptance(tip.acceptance), &[])?;

        let empty_tree = Tree::default().encode();
        let empty_description = EncodedObject::attachment(b"");
        let revision = Revision {
            timestamp: store.now(),
            change: ChangeId::random().map_err(WorkspaceError::Random)?,
            predecessors: Vec::new(),
            base: Base::Acceptance(tip.acceptance),
            deps: Vec::new(),
            snapshot: state,
            description: empty_description.id().into(),
            author: config.user(),
        };
        let encoded = revision.encode();
        let id: RevisionId = encoded.id().into();
        let mut workspace = Self::at(root, store, config, id);
        workspace.write(&[vec![empty_tree.clone(), empty_description], vec![encoded]])?;
        let actual = workspace.store.repository_id().map_err(RemoteError::from)?;
        crate::policy::Unverified::check_identity(identity, actual).map_err(RemoteError::from)?;
        workspace.write_durably(
            workspace.store.root().join(Self::REMOTE),
            format!("{url}\n").as_bytes(),
        )?;
        workspace.save_cursor(&cursor)?;
        workspace.remote = OnceLock::from(Some(remote));
        let changes =
            workspace.changes(empty_tree.id().into(), RecordId::Acceptance(tip.acceptance))?;
        workspace.checkout(&changes, None)?;
        workspace.publish_pointer(None, id, Why::Command)?;
        println!(
            "Cloned {url} into {}, following `{target}` at #{}",
            workspace.root.display(),
            tip.seq
        );
        println!("Working copy: {}", workspace.headline(&revision)?);
        println!("On top of: {}", workspace.describe_base(revision.base)?);
        Ok(workspace)
    }

    /// Returns the remote's event cursor as of the user's last fetch, if any,
    /// written `<generation> <next>`. A cursor that cannot be read is forgotten, so
    /// the next fetch compares every change.
    fn cursor(&self) -> Option<Cursor> {
        let path = Self::user_file(&self.store, &self.config, "cursor").ok()??;
        let text = fs::read_to_string(path).ok()?;
        let (generation, next) = text.trim_end().split_once(' ')?;
        Some(Cursor {
            generation: generation.to_owned(),
            next: next.parse().ok()?,
        })
    }

    /// Saves the remote's event cursor, without syncing it to disk. That is safe:
    /// an older cursor, or none, only makes the next fetch slower, and a cursor
    /// torn by a crash either doesn't parse or reads from earlier.
    fn save_cursor(&self, cursor: &Cursor) -> Result<(), WorkspaceError> {
        let Some(path) = Self::user_file(&self.store, &self.config, "cursor")? else {
            return Ok(());
        };
        let text = format!("{} {}\n", cursor.generation, cursor.next);
        fs::write(&path, text).map_err(|source| WorkspaceError::io(&path, source))
    }

    /// Removes the user's fetch cursor, if present, so the next fetch compares
    /// every known change. Fails if the cursor path cannot be determined or
    /// an existing cursor cannot be removed.
    pub(super) fn forget_cursor(&self) -> Result<(), WorkspaceError> {
        let Some(path) = Self::user_file(&self.store, &self.config, "cursor")? else {
            return Ok(());
        };
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(WorkspaceError::io(&path, error))
            }
            _ => Ok(()),
        }
    }

    /// Returns the URL of the remote of the repository in `store`, if it has one.
    pub(super) fn remote_url(store: &Store) -> Result<Option<RemoteUrl>, WorkspaceError> {
        Self::saved_remote(store)?
            .map(|url| RemoteUrl::parse(&url).map_err(WorkspaceError::from))
            .transpose()
    }

    /// Returns the stored remote address without parsing it, or `None` if
    /// absent. Fails if the file cannot be read.
    pub(super) fn saved_remote(store: &Store) -> Result<Option<String>, WorkspaceError> {
        let path = store.root().join(Self::REMOTE);
        match fs::read_to_string(&path) {
            Ok(url) => Ok(Some(url.trim_end().to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(WorkspaceError::io(&path, source)),
        }
    }

    /// Returns the repository's remote, if it has one, opening it the first time
    /// it's needed.
    pub(super) fn remote(&self) -> Result<Option<&Remote>, WorkspaceError> {
        if let Some(remote) = self.remote.get() {
            return Ok(remote.as_ref());
        }
        let remote = match Self::remote_url(&self.store)? {
            Some(url) => {
                let id = self.store.repository_id().map_err(RemoteError::from)?;
                Some(Self::open_remote(&url, &self.config)?.pinned(id)?)
            }
            None => None,
        };
        Ok(self.remote.get_or_init(|| remote).as_ref())
    }

    /// Opens the remote at `url` for the user of `config`. Refuses a repository on
    /// a local path that has a remote of its own, such as a clone: it only holds
    /// the snapshots it read, but syncing needs a remote that holds the snapshot of
    /// every record.
    fn open_remote(url: &RemoteUrl, config: &UserConfig) -> Result<Remote, WorkspaceError> {
        let remote = Remote::open_for(url, config)?;
        if let Remote::Local(service) = &remote
            && Self::saved_remote(service.store())?.is_some()
        {
            return Err(WorkspaceError::RemoteWithRemote(url.clone()));
        }
        Ok(remote)
    }

    /// Returns a sync with `remote`, as this node, for its user.
    pub(super) fn sync<'s>(&'s self, remote: &'s Remote) -> Sync<'s> {
        self.sync_with(&self.store, remote)
    }

    /// Returns a sync between `store` and `remote` for this node and user.
    pub(super) fn sync_with<'s>(&self, store: &'s Store, remote: &'s Remote) -> Sync<'s> {
        Sync::connected(
            store,
            remote,
            self.config.node().clone(),
            self.config.user(),
        )
    }

    /// Returns the repository's remote, or fails if it has none, for the commands
    /// that need one.
    pub(super) fn require_remote(&self) -> Result<&Remote, WorkspaceError> {
        self.remote()?.ok_or(WorkspaceError::NoRemote)
    }

    /// `origin remote [<url>]`: prints the repository's remote, or sets it to
    /// `url`.
    ///
    /// # Errors
    ///
    /// Fails if the URL is invalid, or the file naming the remote cannot be read or
    /// written.
    pub fn set_remote(&self, url: Option<&str>) -> Result<(), WorkspaceError> {
        let Some(url) = url else {
            match Self::saved_remote(&self.store)? {
                Some(url) => println!("{url}"),
                None => println!("No remote: set one with `origin remote <url>`."),
            }
            return Ok(());
        };
        let url = RemoteUrl::parse(url)?;
        self.forget_cursor()?;
        self.write_durably(
            self.store.root().join(Self::REMOTE),
            format!("{url}\n").as_bytes(),
        )?;
        println!("Remote: {url}");
        Ok(())
    }

    /// `origin fetch [--target <target>]... [--change <change>]...`: fetches the
    /// chains of the targets this repository follows and of `targets`, then the
    /// records of `changes` and of the changes it knows that moved since the last
    /// fetch (see [`Sync::fetch`]). Changes no files in the working copy.
    ///
    /// # Errors
    ///
    /// Fails if there's no remote, the remote lacks a target or change asked for,
    /// or the remote or the store fails.
    pub fn fetch(
        &mut self,
        targets: &[TargetName],
        changes: &[ChangeId],
    ) -> Result<(), WorkspaceError> {
        self.refresh_access()?;
        let remote = self.require_remote()?;
        for target in targets {
            if self.store.head(target)?.is_none() {
                self.forget_cursor()?;
                break;
            }
        }
        let since = self.cursor();
        let result = self.sync(remote).fetch(targets, changes, since.as_ref());
        if matches!(result, Err(SyncError::Store(_)))
            && let Err(error) = self.forget_cursor()
        {
            eprintln!("warning: cannot reset the fetch cursor: {error}");
        }
        let Fetch {
            advanced,
            fetched,
            cursor,
        } = result?;
        if since.as_ref() != Some(&cursor) {
            self.save_cursor(&cursor)?;
        }
        if !changes.is_empty() {
            let index = Index::open(&self.store)?;
            if let Some(&missing) = changes
                .iter()
                .find(|&&change| index.revisions(change).is_empty())
            {
                return Err(WorkspaceError::UnknownChange(missing));
            }
        }
        for Advanced { target, from, to } in &advanced {
            match from {
                Some(from) => println!("`{target}`: #{} -> #{}", from.seq, to.seq),
                None => println!("`{target}`: now followed, at #{}", to.seq),
            }
        }
        if fetched.revisions + fetched.statements > 0 {
            println!(
                "Fetched {} revisions and {} statements",
                fetched.revisions, fetched.statements
            );
        }
        if advanced.is_empty() && fetched.revisions + fetched.statements == 0 {
            println!("Already up to date.");
        }
        Ok(())
    }

    /// `origin push [<change>]...`: sends the changes, by default the working
    /// copy's, with the changes below them, to the remote: their revisions,
    /// snapshots and statements. Lands nothing.
    ///
    /// # Errors
    ///
    /// Fails if there's no remote, a change cannot be found, is stale or is on a
    /// target the remote lacks, or the remote or the store fails.
    pub fn push(&mut self, changes: &[String]) -> Result<(), WorkspaceError> {
        let rights = self.push_access()?;
        let working_copy = self.refresh()?;
        let changes = if changes.is_empty() {
            vec![working_copy.revision.change]
        } else {
            changes
                .iter()
                .map(|change| working_copy.find_change(change))
                .collect::<Result<_, _>>()?
        };
        let mut sync = self.sync(self.require_remote()?);
        if let Some(rights) = rights {
            sync = sync.writing(rights.paths);
        }
        let pushed = sync.push(&changes)?;
        Self::print_unsent(&pushed);
        if pushed.objects == 0 {
            println!("Everything up to date.");
        } else {
            println!(
                "Pushed {} revisions and {} statements ({} objects)",
                pushed.revisions, pushed.statements, pushed.objects
            );
        }
        Ok(())
    }

    /// Prints which of the user's statements `pushed` didn't send, keeping them
    /// here.
    pub(super) fn print_unsent(pushed: &Pushed) {
        for statement in &pushed.unsent {
            println!(
                "Statement {} stays here: it, or one replacing it, needs a statement the remote \
                 doesn't have",
                statement.short()
            );
        }
    }

    /// Fetches the snapshots of `records`, revisions and acceptances, that the
    /// repository lacks, if it has a remote, since a clone only holds the snapshots
    /// it read. Skips what the working copy's revision and its base already hold.
    /// Without a remote, it does nothing, and reading a missing snapshot fails
    /// later.
    pub(super) fn need(&self, records: &[RecordId]) -> Result<(), WorkspaceError> {
        let mut lacking = Vec::new();
        for &record in records {
            if let Some(snapshot) = self.store.snapshot_of(record)?
                && !self.store.holds(snapshot)?
            {
                lacking.push(record);
            }
        }
        if lacking.is_empty() {
            return Ok(());
        }
        let Some(remote) = self.remote()? else {
            return Ok(());
        };
        let current = self.store.get(self.revision)?;
        let base = self.store.base_snapshot(current.base)?;
        let sync = self.sync(remote);
        for record in lacking {
            sync.need(record, &[current.snapshot, base])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_clone_claims_a_directory() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let root = dir.path().join("clone");
        Workspace::claim(&root).expect("the claim is made");
        fs::write(root.join(".origin/remote"), "elsewhere\n").expect("the file is written");
        let error = Workspace::claim(&root).expect_err("the claim is refused");
        assert!(matches!(error, WorkspaceError::NotEmpty(_)), "{error}");
        assert!(root.join(".origin/remote").exists());
    }

    #[test]
    fn a_failed_clone_empties_the_directory_it_found_empty() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        fs::create_dir_all(dir.path().join(".origin/objects")).expect("the directory is created");
        fs::create_dir(dir.path().join("src")).expect("the directory is created");
        fs::write(dir.path().join("src/lib.rs"), "fn lib() {}\n").expect("the file is written");
        fs::write(dir.path().join("README.md"), "hello\n").expect("the file is written");
        Workspace::undo_clone(dir.path(), None).expect("the clone is undone");
        assert!(dir.path().is_dir());
        assert!(
            fs::read_dir(dir.path())
                .expect("the directory is read")
                .next()
                .is_none()
        );
    }
}
