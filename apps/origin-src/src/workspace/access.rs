//! What the remote lets the user do: the `whoami`, `permissions` and `token
//! issue` commands, and withholding the paths the user may not read.
//!
//! Every clone and fetch saves the user's rights on the remote in the
//! repository's `.origin/access/`, keyed by who the remote says they are and
//! their token's scope, so workspaces sharing a repository never check their
//! work against each other's rights. Paths the user may not read are withheld
//! (see [`Store::with_withheld`]): their content never reaches the repository
//! or the working copy. A push that changes a path the user may not write
//! fails before sending anything. `docs/design.md` has the rest.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use origin_shared::access::{Capability, Level, PathAccess, Rights};
use origin_shared::api::TokenRequest;
use origin_shared::{Digest, Period, RecordId, RepoPath};

use super::{Workspace, WorkspaceError};
use crate::config::UserConfig;
use crate::store::{Store, StoreError};
use crate::tree::{FileChange, Snapshots};
use crate::worktree::{SnapshotError, Worktree};

impl Workspace {
    /// The directory in the repository's `.origin` that holds what each user who
    /// synced with the remote knows of it. Each user has a directory named by the
    /// hash of the remote's URL and their [holder name](Workspace::holder_name). It
    /// holds `rights`, their rights on the remote as JSON, and the remote's event
    /// cursor as of their last fetch, which skips the events their rights hide.
    /// `tokens/<hash>` holds the holder name of a token, by the hash of the
    /// server base, remote URL and token, so a new token for the same user, with the same
    /// scope, keeps their cursor. `clone/rights` holds the rights of whoever cloned
    /// the repository, for the users who haven't synced yet.
    const ACCESS: &str = "access";

    /// The directory in [`Workspace::ACCESS`] that names the holder of each token.
    const TOKENS: &str = "tokens";

    /// Returns the file in [`Workspace::ACCESS`] that names who the remote at `url`
    /// says the user of `config`, with their token, is.
    fn token_file(store: &Store, url: &str, config: &UserConfig) -> PathBuf {
        if Path::new(url).is_absolute() {
            return Self::token_path(store, &format!("{url}\n"));
        }
        let base = origin_client::Repo::split_url(url).map_or("", |(base, _)| base);
        let token = config.token(base).unwrap_or_default();
        Self::token_path(store, &format!("{base}\n{url}\n{token}"))
    }

    /// Returns the cache path for a token lookup key.
    fn token_path(store: &Store, key: &str) -> PathBuf {
        let token = Digest::of(key.as_bytes());
        let tokens = store.root().join(Self::ACCESS).join(Self::TOKENS);
        tokens.join(token.to_hex())
    }

    /// Returns the name [`Workspace::ACCESS`] gives the user who has `rights`: who
    /// the remote says they are, or `anonymous`, followed by their token's scope,
    /// sorted, if the token is scoped.
    fn holder_name(rights: &Rights) -> String {
        let principal = rights.principal.as_ref();
        let mut name = principal.map_or_else(|| "anonymous".to_owned(), ToString::to_string);
        if let Some(scope) = &rights.scope {
            let mut scope: Vec<_> = scope.iter().map(ToString::to_string).collect();
            scope.sort_unstable();
            scope.dedup();
            name = format!("{name} [{}]", scope.join(", "));
        }
        name
    }

    /// Returns the directory in [`Workspace::ACCESS`] of the user named `name` (see
    /// [`Workspace::holder_name`]), on the remote at `url`.
    fn principal_dir(store: &Store, url: &str, name: &str) -> PathBuf {
        let user = Digest::of(format!("{url}\n{name}").as_bytes());
        store.root().join(Self::ACCESS).join(user.to_hex())
    }

    /// Returns the directory in [`Workspace::ACCESS`] of the user of `config`, for
    /// the remote at `url`, once the remote said who they are.
    fn user_dir(
        store: &Store,
        url: &str,
        config: &UserConfig,
    ) -> Result<Option<PathBuf>, WorkspaceError> {
        let path = Self::token_file(store, url, config);
        match fs::read_to_string(&path) {
            Ok(name) => Ok(Some(Self::principal_dir(store, url, name.trim_end()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(WorkspaceError::io(&path, source)),
        }
    }

    /// Returns the file named `name` in the [`Workspace::ACCESS`] directory of the
    /// user of `config`, if the repository has a remote and the user synced with
    /// it.
    pub(super) fn user_file(
        store: &Store,
        config: &UserConfig,
        name: &str,
    ) -> Result<Option<PathBuf>, WorkspaceError> {
        let Some(url) = Self::saved_remote(store)? else {
            return Ok(None);
        };
        Ok(Self::user_dir(store, &url, config)?.map(|dir| dir.join(name)))
    }

    /// Reads the cached rights or path rules at `path`. Returns `None` if missing.
    /// Fails if the file cannot be read or decoded.
    fn read_access<T: serde::de::DeserializeOwned>(
        path: &Path,
    ) -> Result<Option<T>, WorkspaceError> {
        let content = match fs::read(path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(WorkspaceError::io(path, source)),
        };
        serde_json::from_slice(&content)
            .map(Some)
            .map_err(|source| WorkspaceError::MalformedAccess {
                path: path.to_owned(),
                source,
            })
    }

    /// Returns the rights of the user of `config` on the remote, as of their last
    /// sync, if they synced with it.
    pub(super) fn own_access(
        store: &Store,
        config: &UserConfig,
    ) -> Result<Option<Rights>, WorkspaceError> {
        match Self::user_file(store, config, "rights")? {
            Some(file) => Self::read_access(&file),
            None => Ok(None),
        }
    }

    /// Signs in with the cached principal, if known, and limits snapshots to
    /// paths both the credential and the checkout can read.
    pub(super) fn load_cached_access(&mut self) -> Result<(), WorkspaceError> {
        if Self::saved_remote(&self.store)?.is_none() {
            return Ok(());
        }
        let mut visible = self.readable()?;
        if let Some(rights) = Self::own_access(&self.store, &self.config)? {
            self.config.sign_in(rights.principal);
            if visible != rights.paths && !(visible.reads_all() && rights.paths.reads_all()) {
                visible = visible.min(&rights.paths);
                self.pending_access = Some(rights.paths);
            }
        }
        self.store = self.store.clone().with_withheld(visible);
        Ok(())
    }

    /// Returns this checkout's path rules, falling back to the clone's rules or
    /// full read access. Fails if a cache file is unreadable or malformed.
    fn readable(&self) -> Result<PathAccess, WorkspaceError> {
        if let Some(paths) = Self::read_access(&self.meta("readable"))? {
            return Ok(paths);
        }
        let clone = self.store.root().join(Self::ACCESS).join("clone/rights");
        Ok(Self::read_access::<Rights>(&clone)?
            .map_or_else(|| PathAccess::uniform(Level::Read), |rights| rights.paths))
    }

    #[expect(
        clippy::expect_used,
        reason = "Rights and path rules always serialize to JSON."
    )]
    fn encode_access(value: &impl serde::Serialize) -> Vec<u8> {
        serde_json::to_vec_pretty(value).expect("access rules serialize to JSON")
    }

    /// Saves the store's current path rules for this workspace. Fails if the
    /// rules cannot be written durably.
    pub(super) fn save_readable(&self) -> Result<(), WorkspaceError> {
        let paths = self
            .store
            .read_access()
            .cloned()
            .unwrap_or_else(|| PathAccess::uniform(Level::Read));
        self.write_durably(self.meta("readable"), &Self::encode_access(&paths))
    }

    /// Returns the user's rights on the remote that a push is checked against: as
    /// of their last sync, or, if they never synced, as the remote says now. Never
    /// the clone's rights, since another user may have made the clone.
    pub(super) fn push_access(&mut self) -> Result<Option<Rights>, WorkspaceError> {
        if self.borrows_access()? {
            self.refresh_access()?;
        }
        Self::own_access(&self.store, &self.config)
    }

    /// Returns whether the store has a remote but no rights of this user's
    /// own, so the cached rights may be another user's. Fails if the saved
    /// remote or rights cannot be read.
    pub(super) fn borrows_access(&self) -> Result<bool, WorkspaceError> {
        Ok(Self::saved_remote(&self.store)?.is_some()
            && Self::own_access(&self.store, &self.config)?.is_none())
    }

    /// Saves the rights of the user of `config` on the remote at `url` in `store`,
    /// and also as the clone's rights if `cloning`.
    pub(super) fn save_access(
        store: &Store,
        url: &str,
        config: &UserConfig,
        rights: &Rights,
        cloning: bool,
    ) -> Result<(), WorkspaceError> {
        let json = Self::encode_access(rights);
        let name = Self::holder_name(rights);
        let write = store.durable_write();
        let mut dirs = vec![Self::principal_dir(store, url, &name)];
        if cloning {
            dirs.push(store.root().join(Self::ACCESS).join("clone"));
        }
        dirs.into_iter()
            .try_for_each(|dir| write.stage(dir.join("rights"), &json))
            .and_then(|()| {
                let file = Self::token_file(store, url, config);
                write.stage(file, format!("{name}\n").as_bytes())
            })
            .and_then(|()| write.commit())
            .map_err(StoreError::from)?;
        Ok(())
    }

    /// Returns whether recording asks the remote for the user's rights first:
    /// the user isn't signed in but has a token for the remote. Fails if the
    /// saved remote cannot be read.
    pub(super) fn refreshes_access(&self) -> Result<bool, WorkspaceError> {
        Ok(!self.config.is_signed_in()
            && Self::remote_url(&self.store)?.is_some_and(|url| url.token(&self.config).is_some()))
    }

    /// Returns the store with the rights removing a workspace is checked
    /// against: the user's rights from the remote if
    /// [`Self::refreshes_access`] or [`Self::borrows_access`], otherwise
    /// rights saved but not yet applied here. Changes nothing on disk. Fails
    /// if the remote or its rights cannot be read.
    pub(super) fn removal_access(&self) -> Result<Store, WorkspaceError> {
        let paths = if self.refreshes_access()? || self.borrows_access()? {
            Some(self.require_remote()?.whoami()?.paths)
        } else {
            self.pending_access.clone()
        };
        Ok(paths.map_or_else(
            || self.store.clone(),
            |paths| self.store.clone().with_withheld(paths),
        ))
    }

    /// Saves the user's rights on the remote, and withholds what they may not read
    /// from now on. Restores the working copy's files that they can read now but
    /// couldn't before.
    pub(super) fn refresh_access(&mut self) -> Result<(), WorkspaceError> {
        self.may_move()?;
        let rights = self.require_remote()?.whoami()?;
        self.update_access(&rights)
    }

    fn update_access(&mut self, rights: &Rights) -> Result<(), WorkspaceError> {
        self.config.sign_in(rights.principal.clone());
        let url = Self::saved_remote(&self.store)?.ok_or(WorkspaceError::NoRemote)?;
        let name = Self::holder_name(rights);
        let dir = Self::principal_dir(&self.store, &url, &name);
        let saved = Self::read_access::<Rights>(&dir.join("rights"))?;
        let known = Self::user_dir(&self.store, &url, &self.config)?.as_ref() == Some(&dir);
        if !known || saved.as_ref() != Some(rights) {
            Self::save_access(&self.store, &url, &self.config, rights, false)?;
            if saved.as_ref() != Some(rights) {
                self.forget_cursor()?;
            }
        }
        self.apply_paths(&rights.paths, true)
    }

    /// Applies `now` to this workspace and restores newly readable files.
    /// Fetches missing objects if `fetch` is set, otherwise keeps the paths
    /// withheld. Fails if a pending move is unreadable, the path rules cannot
    /// be read or saved, or restoration fails.
    pub(super) fn apply_paths(
        &mut self,
        now: &PathAccess,
        fetch: bool,
    ) -> Result<(), WorkspaceError> {
        let before = self.readable()?;
        let store = self.store.clone().with_withheld(now.clone());
        self.pending_access = None;
        if &before == now || (before.reads_all() && now.reads_all()) {
            self.store = store;
            return Ok(());
        }
        self.may_move()?;
        let mut paths: Vec<RepoPath> = before
            .rules()
            .chain(now.rules())
            .map(|(path, _)| path.clone())
            .filter(|path| now.reads(path) && !before.reads(path))
            .collect();
        paths.sort_unstable();
        paths.dedup_by(|inner, outer| inner.starts_with(outer));
        if !paths.is_empty() {
            let files = || self.readable_files(&store, &before, &paths);
            let restored = match files() {
                Err(StoreError::NotFound(_)) => {
                    if !fetch {
                        return Ok(());
                    }
                    self.sync_with(&store, self.require_remote()?)
                        .repair_checkout(RecordId::Revision(self.revision), &paths, || {
                            files().map(|_| true)
                        })?;
                    files()
                }
                result => result,
            };
            restored
                .map_err(SnapshotError::Store)
                .and_then(|changes| Worktree::new(&self.root, &store).restore(&changes))
                .map_err(|source| WorkspaceError::RestoreReadable {
                    revision: self.revision,
                    paths,
                    source: Box::new(source),
                })?;
        }
        self.store = store;
        self.save_readable()
    }

    /// Lists files under `paths` that `before` withheld. Fails if the store
    /// cannot read the revision, its base or the objects needed for diff.
    fn readable_files(
        &self,
        store: &Store,
        before: &PathAccess,
        paths: &[RepoPath],
    ) -> Result<Vec<FileChange>, StoreError> {
        let revision = store.get(self.revision)?;
        let snapshot = revision.snapshot;
        let base = store.base_snapshot(revision.base)?;
        if let Some(placed) = store.missing_changes(base, snapshot, paths)?.first() {
            return Err(StoreError::NotFound(placed.entry.id));
        }
        let mut restored = Vec::new();
        let mut snapshots = Snapshots::new(store);
        for path in paths {
            let at = snapshots.entry_at(snapshot, path)?;
            let (tree, file) = match at {
                Some(entry) => (entry.subtree(), entry.file()),
                None => continue,
            };
            if let Some(file) = file {
                restored.push(FileChange {
                    path: path.clone(),
                    old: None,
                    new: Some(file),
                });
            }
            restored.extend(store.diff_at(path, None, tree)?);
        }
        restored.retain(|change| !before.reads(&change.path));
        for change in &restored {
            if let Some(file) = change.new
                && !store.contains(file.id)?
            {
                return Err(StoreError::NotFound(file.id));
            }
        }
        Ok(restored)
    }

    /// Signs in with the configured token. For a local draft, copies its stack
    /// under the authenticated principal and switches to the copy. The original
    /// revisions stay local. Holds a shared lock against garbage collection
    /// while checking and copying the stack.
    ///
    /// # Errors
    ///
    /// Fails if the remote cannot identify the caller or the draft stack
    /// has been shared, contains records that cannot be copied, or depends
    /// on records outside the stack.
    pub fn login(&mut self) -> Result<(), WorkspaceError> {
        self.may_move()?;
        let remote = self.require_remote()?;
        let rights = remote.whoami()?;
        let author = rights.principal.clone().ok_or(WorkspaceError::Anonymous)?;
        let _held = self.store.hold_objects()?;
        let adoption =
            self.sync(remote)
                .adopt(self.revision, &self.config.local_user(), &author)?;
        self.update_access(&rights)?;
        if let Some(copy) = adoption {
            self.write(&[copy.statements, copy.revisions])?;
            let mut annotations = crate::annotations::Annotations::open(&self.store)?;
            for change in copy.changes {
                annotations.flag_divergence(change, self.node_principal())?;
            }
            self.point_at(copy.head, crate::oplog::Why::Command)?;
        }
        println!("Signed in as {author}");
        Ok(())
    }

    /// `origin whoami`: prints who the remote says the user is.
    ///
    /// # Errors
    ///
    /// Fails if the remote cannot be reached.
    pub fn whoami(&self) -> Result<(), WorkspaceError> {
        let Some(remote) = self.remote()? else {
            println!("{}, the owner of this repository", self.config.user());
            return Ok(());
        };
        let rights = remote.whoami()?;
        match &rights.principal {
            None if rights.paths.writes_all() => {
                println!("The owner: the remote is a local repository.");
            }
            None => println!("Anonymous: set a token for the remote to sign in."),
            Some(principal) if rights.groups.is_empty() => println!("{principal}"),
            Some(principal) => {
                let groups: Vec<_> = rights.groups.iter().map(ToString::to_string).collect();
                println!("{principal} (groups: {})", groups.join(", "));
            }
        }
        if let Some(scope) = &rights.scope {
            let scope: Vec<_> = scope.iter().map(ToString::to_string).collect();
            println!("Token scope: {}", scope.join(", "));
        }
        Ok(())
    }

    /// `origin permissions`: prints what the user may do on the remote.
    ///
    /// # Errors
    ///
    /// Fails if the remote cannot be reached.
    pub fn permissions(&self) -> Result<(), WorkspaceError> {
        let rights = match self.remote()? {
            Some(remote) => remote.whoami()?,
            None => Rights::all(),
        };
        for (path, level) in rights.paths.rules() {
            println!("{level:<5} {path}");
        }
        let list = |items: Vec<String>| {
            if items.is_empty() {
                "nothing".to_owned()
            } else {
                items.join(", ")
            }
        };
        println!(
            "annotate: {}",
            list(rights.annotate.iter().map(ToString::to_string).collect())
        );
        println!(
            "land: {}",
            list(rights.land.iter().map(ToString::to_string).collect())
        );
        println!("admin: {}", if rights.admin { "yes" } else { "no" });
        Ok(())
    }

    /// `origin token issue`: asks the remote for a token that acts for the user,
    /// with `scope`, valid for `ttl`, and prints it.
    ///
    /// # Errors
    ///
    /// Fails if there's no remote, it cannot be reached, or it refuses: the scope
    /// must be within the user's rights.
    pub fn issue_token(&self, scope: Vec<Capability>, ttl: Period) -> Result<(), WorkspaceError> {
        let issued = self
            .require_remote()?
            .issue_token(&TokenRequest { scope, ttl })?;
        let left = Duration::from_secs(issued.expires).saturating_sub(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
        );
        println!("{}", issued.token);
        eprintln!(
            "Acts for {} for {} minutes: send it as ORIGIN_TOKEN, or add it to [tokens] in \
             config.toml",
            issued.principal,
            left.as_secs().div_ceil(60)
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use origin_shared::access::Level;

    use super::*;

    #[test]
    fn rights_round_trip_through_the_access_file() {
        let rights = Rights {
            paths: PathAccess::new(
                Level::Read,
                [(
                    RepoPath::new("secrets").expect("the path is valid"),
                    Level::None,
                )],
            ),
            ..Rights::all()
        };
        let json = serde_json::to_vec(&rights).expect("the rights encode");
        assert_eq!(
            serde_json::from_slice::<Rights>(&json).expect("the rights parse"),
            rights
        );
    }
}
