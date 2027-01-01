//! A working copy and its repository, stored in `.origin/`.
//!
//! ```text
//! .origin/
//!   objects/ targets/ index/   the store, see `store`, `targets` and `index`
//!   oplog/                     what this node applied, see `oplog`
//!   workspaces/                the other workspaces, see `registry`
//!   workspace                  the revision the working copy is
//!   state                      the stat cache of the last snapshot
//!   moving                     the move in progress, if a checkout is
//!   lock                       held by the command working in the working copy
//!   remote, access             the remote, and what it lets the user do
//!   identity                   the repository ID saved when cloning
//! ```
//!
//! A repository can have several working copies, called workspaces, that share
//! its store and op log (see [`registry`]). The working copy is always on a
//! revision of the current change, and every command that reads it snapshots
//! its files first. A working copy can fall behind its change (see [`land`]).
//! A move of the working copy is logged in the op log and finished or taken
//! back after a crash (see `Workspace::finish_move`). The design's "Workspaces
//! and platform code" section describes all of it.

mod access;
mod annotate;
mod land;
mod ops;
mod plan;
mod registry;
mod remote;

pub use annotate::{Annotated, Payload};
pub use plan::{Decision, Operation, OperationPlan};

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use origin_os::{LockMode, LockedFile, Native};
use origin_shared::api::{LogQuery, RevisionEntry, Revisions};
use origin_shared::object::work::{Recipe, Work};
use origin_shared::{
    AcceptanceId, AttachmentId, Base, ChangeId, EncodedObject, Kind, ObjectKind, Principal, Record,
    RecordId, RepoPath, Revision, RevisionId, Source, Statement, StatementId, TargetId, TargetName,
    Tree, TreeId,
};
use origin_workspace::access::SavedAccess;
use origin_workspace::layout::Layout;

use crate::ancestry::Ancestry;
use crate::annotations::{AnnotateError, Annotations};
use crate::config::{ConfigError, UserConfig};
use crate::conflict::Conflicts;
use crate::index::{FindChangeError, FindError, Index};
use crate::oplog::{Actor, Effect, Move, Why};
use crate::output::FileDiff;
use crate::plugin::{Context, Recorded};
use crate::policy::{Policy, PolicyError};
use crate::queue::{LandError, Queue};
use crate::remote::{Remote, RemoteError, RemoteUrl};
use crate::service::{Caller, Node, OriginService, ServiceError};
use crate::store::{Store, StoreError};
use crate::sync::SyncError;
use crate::tree::{FileChange, Merge, Moves, OnConflict};
use crate::worktree::{CloneSource, SnapshotError, StatCache, Worktree};

/// A working copy and its repository.
#[derive(Debug)]
pub struct Workspace {
    root: PathBuf,
    store: Store,
    config: UserConfig,
    /// Cached rights that this working copy has not applied yet.
    pending_access: Option<origin_shared::access::PathAccess>,
    /// The revision the working copy was last recorded as.
    revision: RevisionId,
    /// The path of a `moving` file, left by a crash, that couldn't be read. The
    /// working copy doesn't move while it's there.
    unreadable_move: Option<PathBuf>,
    /// The repository's remote, once opened: see [`Workspace::remote`].
    remote: OnceLock<Option<Remote>>,
    /// Held while the command that opened the working copy works in it, so only one
    /// command at a time does: see [`Workspace::open`].
    lock: Option<LockedFile>,
}

/// The working copy as found by a snapshot.
struct WorkingCopy {
    id: RevisionId,
    revision: Revision,
    /// The revision's unresolved conflicts. The files still have them, unless the
    /// working copy is behind its change.
    conflicts: Conflicts,
    /// The record index as of the snapshot. Once the draft is saved, it has the new
    /// revision.
    index: Index,
    /// The files the snapshot found: the draft. Once recorded, this is the
    /// revision's snapshot.
    files: TreeId,
    /// The stat cache of the snapshot, which tells whether files were edited since.
    cache: StatCache,
    /// Where the change went, if it moved on without the working copy.
    behind: Option<Behind>,
    /// Keeps garbage collection from removing the objects the snapshot found, until
    /// the command that saves the snapshot is done.
    _held: LockedFile,
}

/// Where the working copy's change went after it moved on without the working
/// copy, such as from another workspace. `origin pull` follows it there.
#[derive(Clone, Debug)]
enum Behind {
    /// The change's only head landed, at this position of the target.
    Landed { target: TargetName, seq: u64 },
    /// The landing queue rebased the working copy into this revision, which waits
    /// to land.
    Rebased(RevisionId),
}

/// A move of the working copy in progress, as the `moving` file records it, so
/// the next command can finish it if a crash cuts it short.
#[derive(Debug, PartialEq, Eq)]
struct Moving {
    /// The files the move started from.
    from: TreeId,
    /// The files of `revision`.
    to: TreeId,
    /// The revision the move goes to. If it's new, it is only written once its
    /// files are checked out.
    revision: RevisionId,
    /// Last revision the command must publish before recovery can finish the move.
    through: RevisionId,
    why: Why,
}

impl Moving {
    /// Returns the move that takes this one back, to `revision`, the working copy's
    /// revision.
    fn back(&self, revision: RevisionId) -> Self {
        Self {
            from: self.to,
            to: self.from,
            revision,
            through: revision,
            why: self.why,
        }
    }

    /// Parses `<from> <to> <revision> <through> <why>`. Returns `None` for invalid input.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut fields = str::from_utf8(bytes).ok()?.trim_end().splitn(5, ' ');
        Some(Self {
            from: fields.next()?.parse().ok()?,
            to: fields.next()?.parse().ok()?,
            revision: fields.next()?.parse().ok()?,
            through: fields.next()?.parse().ok()?,
            why: Why::parse(fields.next()?)?,
        })
    }
}

impl fmt::Display for Moving {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            from,
            to,
            revision,
            through,
            why,
        } = self;
        writeln!(f, "{from} {to} {revision} {through} {why}")
    }
}

impl WorkingCopy {
    /// Finds the change `prefix` names: `@` for the working copy's change,
    /// or a unique prefix of its id.
    fn find_change(&self, prefix: &str) -> Result<ChangeId, FindChangeError> {
        if prefix == "@" {
            return Ok(self.revision.change);
        }
        self.index.find_change(prefix)
    }
}

impl Workspace {
    /// The metadata directory at the root of every working copy.
    pub const META_DIR: &str = Layout::DIR;

    /// The file in [`Workspace::META_DIR`] that names the working copy's revision.
    const POINTER: &str = Layout::POINTER;

    /// The file in [`Workspace::META_DIR`] that holds the stat cache.
    const STATE: &str = Layout::STATE;

    /// The file in a workspace's [`Workspace::META_DIR`] that names the main
    /// working copy's, which holds the store.
    const REPOSITORY: &str = Layout::REPOSITORY;

    /// The [`Moving`] file in [`Workspace::META_DIR`] for a pending checkout or save.
    const MOVING: &str = Layout::MOVING;

    /// The file in a workspace's [`Workspace::META_DIR`] that names the
    /// revision `origin workspace new` checks out into it.
    const CREATING: &str = "creating";

    /// The file in [`Workspace::META_DIR`] that the command working in the working
    /// copy holds locked.
    const LOCK: &str = "lock";

    /// `origin init`: creates a repository in `root` with a `policy` target
    /// that makes this node the authority of `policy` and `main`, an empty
    /// `main`, and a first change on top of `main`.
    ///
    /// # Errors
    ///
    /// Fails if `root` already has a repository, the node key cannot be
    /// loaded, or the repository cannot be written.
    pub fn init(root: &Path, config: UserConfig, actor: &Actor) -> Result<Self, WorkspaceError> {
        let root = Self::canonical(root)?;
        let meta = root.join(Self::META_DIR);
        if meta.exists() {
            return Err(WorkspaceError::AlreadyInitialized(root));
        }
        // INVARIANT: First, so a key that cannot be loaded leaves no repository behind.
        let key = config.node_key()?;
        let store = Store::new(meta, Native::default()).with_actor(actor.in_workspace(&root));
        store.init()?;

        let policy = Policy::initial(config.node(), &key.public(), None);
        let main = Queue::new(&store, &key, config.node().clone()).init(&policy)?;
        let empty_tree = Tree::default().encode();
        let empty_description = EncodedObject::attachment(b"");

        let revision = Revision {
            timestamp: store.now(),
            work: Work::Snapshot,
            change: ChangeId::random().map_err(WorkspaceError::Random)?,
            predecessors: Vec::new(),
            base: Base::Acceptance(main),
            deps: Vec::new(),
            snapshot: empty_tree.id().into(),
            description: empty_description.id().into(),
            author: config.user(),
        };
        let encoded = revision.encode();
        let mut workspace = Self::at(root, store, config, encoded.id().into());
        workspace.write(&[vec![empty_description], vec![encoded]])?;
        workspace.publish_pointer(None, workspace.revision, Why::Command)?;
        println!(
            "Initialized a repository in {}: node:{} is the authority of `policy` and `main`",
            workspace.root.display(),
            workspace.config.node()
        );
        println!("Working copy: {}", workspace.headline(&revision)?);
        Ok(workspace)
    }

    /// Opens the working copy that contains `start`, for `actor` to write in.
    ///
    /// # Errors
    ///
    /// Fails if neither `start` nor any of its parents has a repository, or like
    /// [`Workspace::open`].
    pub fn discover(
        start: &Path,
        config: UserConfig,
        actor: &Actor,
    ) -> Result<Self, WorkspaceError> {
        Self::open(Layout::find(start)?.root(), config, actor)
    }

    /// Opens the working copy at `root`: either the main one, whose `.origin` holds
    /// the store, or another workspace, whose `.origin/repository` names the main
    /// one's. Waits for any command already working in it, then finishes any move
    /// that a crash cut short.
    fn open(root: &Path, config: UserConfig, actor: &Actor) -> Result<Self, WorkspaceError> {
        let root = &Self::canonical(root)?;
        let layout = Layout::at(root.clone());
        let store = Store::open_writable(layout.store()?, Native::default())?;
        // INVARIANT: held until the command is done, so `moving` is only found once its move was cut short.
        let lock = Self::lock_at(root)?;
        let revision = layout.recorded()?;
        let mut workspace = Self {
            lock: Some(lock),
            ..Self::at(root.to_owned(), store, config, revision)
        };
        workspace.load_cached_access()?;
        workspace.finish_move()?;
        workspace.store = workspace.store.with_actor(actor.in_workspace(root));
        Ok(workspace)
    }

    /// Waits for the command working in the working copy at `root`, if any, and
    /// returns the lock that makes others wait.
    fn lock_at(root: &Path) -> Result<LockedFile, WorkspaceError> {
        let path = root.join(Self::META_DIR).join(Self::LOCK);
        let lock = LockedFile::open(&Native::default(), &path, LockMode::Exclusive);
        Ok(lock.map_err(StoreError::from)?)
    }

    /// Returns the working copy at `root`, of the repository in `store`, on
    /// `revision`.
    fn at(root: PathBuf, store: Store, config: UserConfig, revision: RevisionId) -> Self {
        Self {
            root,
            store,
            config,
            revision,
            pending_access: None,
            unreadable_move: None,
            remote: OnceLock::new(),
            lock: None,
        }
    }

    /// Finishes the move that `moving` records, if a crash cut it short. It only
    /// touches the files the move changes whose content still matches one side of
    /// the move. If `moving.through` was written, recovery checks out `moving.to`
    /// and points the working copy at `moving.revision`. Otherwise it restores
    /// `moving.from`. Files that match neither side stay as they are.
    /// If `moving` cannot be parsed, or the move cannot be finished,
    /// every file stays as it is, so a lasting error doesn't fail every command. If
    /// `moving` cannot be read, it is kept and reported.
    fn finish_move(&mut self) -> Result<(), WorkspaceError> {
        let path = self.meta(Self::MOVING);
        let moving = match fs::read(&path) {
            Ok(moving) => moving,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                eprintln!(
                    "warning: cannot read {}, the marker of a move of the working copy a crash \
                     cut short ({error}): its files stay as they are, and the working copy \
                     doesn't move until it's removed",
                    path.display()
                );
                self.unreadable_move = Some(path);
                return Ok(());
            }
        };
        let Some(moving) = Moving::parse(&moving) else {
            self.moved()?;
            eprintln!(
                "Found a move of the working copy a crash cut short: its files stay as they are"
            );
            return Ok(());
        };
        let written = self.store.contains(moving.through.into())?;
        let (from, to) = if written {
            (moving.from, moving.to)
        } else {
            (moving.to, moving.from)
        };
        if let Err(error) = self.restore(from, to) {
            self.moved()?;
            eprintln!(
                "Cannot finish a move of the working copy a crash cut short, so its files stay as they are: {:#}",
                anyhow::Error::from(error)
            );
            return Ok(());
        }
        if !written {
            self.moved()?;
            eprintln!(
                "Took back a move of the working copy a crash cut short, before its last revision was written"
            );
            return Ok(());
        }
        if self.revision != moving.revision {
            let recovery = Actor::new("(recover interrupted move)").in_workspace(&self.root);
            self.store = self.store.clone().with_actor(recovery);
            self.point_at(moving.revision, moving.why)?;
        }
        self.moved()?;
        let revision = self.store.get(moving.revision)?;
        eprintln!(
            "Finished moving the working copy to {}, which a crash cut short",
            self.headline(&revision)?
        );
        Ok(())
    }

    fn meta(&self, name: &str) -> PathBuf {
        self.root.join(Self::META_DIR).join(name)
    }

    /// The root of the working copy.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns this repository's service, run by this node. The commands that the
    /// API also offers go through it. It finds records through `index` if the
    /// command already read it, or else reads the index when needed. It loads the
    /// node's key only once a call signs.
    fn service(&self, index: Option<Index>) -> OriginService {
        let service = OriginService::new(self.store.clone(), Node::of(&self.config));
        match index {
            Some(index) => service.with_index(index),
            None => service,
        }
    }

    /// Records the draft, and returns the working copy's revision and the
    /// principal that authors records in it.
    ///
    /// # Errors
    ///
    /// Fails if the working copy is behind its change or cannot be
    /// snapshotted, or if the remote doesn't say who holds a new token.
    pub fn record_draft(&mut self) -> Result<Recorded, WorkspaceError> {
        self.refresh()?;
        Ok(Recorded {
            revision: self.revision,
            principal: self.config.user(),
        })
    }

    /// Returns what a plugin that the executable `origin` runs in this working
    /// copy learns of it. Records nothing.
    ///
    /// # Errors
    ///
    /// Fails if the remote's URL cannot be read.
    pub fn plugin_context(&self, origin: PathBuf) -> Result<Context, WorkspaceError> {
        Ok(Context {
            origin,
            repository: self.store.root().to_owned(),
            revision: self.revision,
            remote: Self::remote_url(&self.store)?,
        })
    }

    /// Snapshots the working copy into a draft without recording it, for
    /// commands that only read the working copy.
    fn snapshot(&mut self) -> Result<WorkingCopy, WorkspaceError> {
        let held = self.store.hold_objects()?;
        let revision: Revision = self.store.get(self.revision)?;
        let path = self.meta(Self::STATE);
        let loaded = StatCache::load(&path);
        let (found, cache) = Worktree::new(&self.root, &self.store)
            .snapshot_from(Some(revision.snapshot), &loaded)?;
        let cache = match cache {
            Some(cache) => {
                cache
                    .save(&path)
                    .map_err(|source| WorkspaceError::io(&path, source))?;
                cache
            }
            None => loaded,
        };
        let (files, trees) = self.store.keep_withheld(found, revision.snapshot)?;
        if !trees.is_empty() {
            self.store.write_all(&trees)?;
        }
        let mut index = Index::open(&self.store)?;
        let behind = self.behind(&index, self.revision, &revision)?;
        let mut conflicts = self.conflicts(&mut index, self.revision, &revision)?;
        if behind.is_none() {
            conflicts = conflicts.after_edit(&self.store, files)?;
        }
        Ok(WorkingCopy {
            id: self.revision,
            revision,
            conflicts,
            index,
            files,
            cache,
            behind,
            _held: held,
        })
    }

    /// Returns a snapshot holding a shared collection lock. Saves changed
    /// files as a draft unless the working copy is behind its change.
    /// Propagates snapshot and save errors.
    fn record(&mut self) -> Result<WorkingCopy, WorkspaceError> {
        let copy = self.snapshot_for_edit()?;
        self.record_snapshot(copy)
    }

    fn snapshot_for_edit(&mut self) -> Result<WorkingCopy, WorkspaceError> {
        if self.refreshes_access()? {
            self.refresh_access()?;
        } else if let Some(paths) = self.pending_access.take() {
            self.apply_paths(&paths, false)?;
        }
        self.snapshot()
    }

    fn record_snapshot(
        &mut self,
        mut working_copy: WorkingCopy,
    ) -> Result<WorkingCopy, WorkspaceError> {
        if working_copy.files != working_copy.revision.snapshot && working_copy.behind.is_none() {
            let revision = Revision {
                timestamp: self.store.now(),
                work: self.snapshot_work(&working_copy)?,
                predecessors: vec![working_copy.id],
                snapshot: working_copy.files,
                author: self.config.user(),
                ..working_copy.revision.clone()
            };
            working_copy.id = self.save(&mut working_copy, &revision, Vec::new(), Why::Draft)?;
            working_copy.revision = revision;
        }
        Ok(working_copy)
    }

    /// Returns where the working copy's change went without the working copy, whose
    /// ID is `id`, if it did: either the change's only head landed, or the landing
    /// queue made a rebase of the working copy. The queue's rebases are made by
    /// the target authority, and evolve from the working copy, each from the one before.
    fn behind(
        &self,
        index: &Index,
        id: RevisionId,
        revision: &Revision,
    ) -> Result<Option<Behind>, WorkspaceError> {
        let [head] = index.heads(revision.change)[..] else {
            return Ok(None);
        };
        if let Some(landing) = self.store.landing(head, &self.store.get(head)?)? {
            let body = landing.body();
            return Ok(Some(Behind::Landed {
                target: self.target_name(body.target)?,
                seq: body.seq,
            }));
        }
        Ok((head != id && self.rebase_of(head, id)?).then_some(Behind::Rebased(head)))
    }

    /// Whether `head` is `id`, or a rebase of it by the landing queue: reached
    /// from `head` through revisions by the target's authority, each on a tip.
    fn rebase_of(&self, head: RevisionId, id: RevisionId) -> Result<bool, WorkspaceError> {
        let mut at = head;
        let mut newest: Revision = self.store.get(head)?;
        while at != id {
            let (Principal::Node(node), Base::Acceptance(base), [predecessor]) =
                (&newest.author, newest.base, newest.predecessors.as_slice())
            else {
                break;
            };
            let previous = self.store.get(*predecessor)?;
            if newest.base == previous.base || newest.description != previous.description {
                break;
            }
            let tip = self.store.get(base)?;
            let target = self.target_name(tip.body().target)?;
            let first = if target == TargetName::POLICY {
                base
            } else {
                Policy::governing(base, tip.body())?
            };
            let (mut current, mut policy) = Policy::in_force(&self.store)?;
            if current != first {
                let governing = match self.store.get(first) {
                    Err(StoreError::NotFound(_)) => return Ok(false),
                    result => result?,
                };
                if governing.body().seq >= self.store.get(current)?.body().seq {
                    return Ok(false);
                }
            }
            while policy.authority(&target) != Some(node) {
                if current == first {
                    return Ok(false);
                }
                let Some(previous) = self.store.get(current)?.body().prev else {
                    return Ok(false);
                };
                current = previous;
                let state = self.store.get(current)?.body().state;
                policy = Policy::of_snapshot(&self.store, state)?.ok_or(PolicyError::Missing)?;
            }
            at = *predecessor;
            newest = previous;
        }
        Ok(at == id)
    }

    /// Describes where the working copy's change went, in words.
    fn describe_behind(&self, change: ChangeId, behind: &Behind) -> Result<String, WorkspaceError> {
        Ok(match behind {
            Behind::Landed { target, seq } => {
                format!("change {} landed on {target} #{seq}", change.short())
            }
            Behind::Rebased(rebased) => format!(
                "the landing queue rebased change {} onto {}, as revision {}",
                change.short(),
                self.describe_base(self.store.get(*rebased)?.base)?,
                rebased.short()
            ),
        })
    }

    /// Prints where the change went, if the working copy is behind it, and how to
    /// follow it.
    fn print_behind(&self, working_copy: &WorkingCopy) -> Result<(), WorkspaceError> {
        if let Some(behind) = &working_copy.behind {
            let edits = if working_copy.files == working_copy.revision.snapshot {
                ""
            } else {
                ", with the edits made since"
            };
            println!(
                "Behind: {}. Run `origin pull` to follow it{edits}.",
                self.describe_behind(working_copy.revision.change, behind)?
            );
        }
        Ok(())
    }

    /// Returns the unresolved conflicts of `revision`, whose ID is `id`, found
    /// through `index`. Asks the remote for their list if this repository lacks it.
    fn conflicts(
        &self,
        index: &mut Index,
        id: RevisionId,
        revision: &Revision,
    ) -> Result<Conflicts, WorkspaceError> {
        let annotations = Annotations::new(&self.store, mem::take(index));
        let claims = annotations.claims(RecordId::Revision(id));
        *index = annotations.into_index();
        let claims = claims?;
        let listed = Conflicts::of(&self.store, &claims, revision);
        if let Err(StoreError::WithheldConflicts(_)) = listed
            && let Some(remote) = self.remote()?
            && let Some(list) = claims.iter().rfind(|claim| {
                let statement = claim.statement();
                statement.kind == Kind::CONFLICT && statement.issuer == revision.author
            })
        {
            self.sync(remote).fetch_again(list.id().into())?;
            return Ok(Conflicts::of(&self.store, &claims, revision)?);
        }
        Ok(listed?)
    }

    /// Returns the unresolved conflicts a new change on `base` starts with: those
    /// of the revision `base` is, or none if `base` is an acceptance.
    fn base_conflicts(&self, index: &mut Index, base: Base) -> Result<Conflicts, WorkspaceError> {
        match base {
            Base::Revision(id) => self.conflicts(index, id, &self.store.get(id)?),
            Base::Acceptance(_) => Ok(Conflicts::default()),
        }
    }

    /// Returns the layers of objects that write `revision`, a new revision, in
    /// order: `first`, with the objects it refers to, then the statements about it,
    /// then the revision itself. If `conflicts` isn't empty, the statements include
    /// a `core.conflict` statement listing them (see
    /// [`conflict`](crate::conflict)). Callers may add statements to the second
    /// layer. Written in this order, the revision is never found without its
    /// statements, even after an error or a crash.
    fn revision_layers(
        &self,
        mut first: Vec<EncodedObject>,
        revision: &EncodedObject,
        conflicts: &Conflicts,
    ) -> Vec<Vec<EncodedObject>> {
        let mut statements = Vec::new();
        if !conflicts.is_empty() {
            let subject = RecordId::Revision(revision.id().into());
            let (payload, statement) =
                conflicts.statement(self.store.now(), subject, self.config.user(), None);
            first.push(payload);
            statements.push(statement.encode());
        }
        vec![first, statements, vec![revision.clone()]]
    }

    /// Returns the snapshot and shared collection lock from [`Self::record`].
    /// Flags a divergent change under the supersession lock even if the draft
    /// was already saved. Propagates recording and flagging errors.
    fn save_draft(&mut self) -> Result<WorkingCopy, WorkspaceError> {
        let working_copy = self.record()?;
        self.flag_divergence(&working_copy.index, working_copy.revision.change)?;
        Ok(working_copy)
    }

    /// Snapshots the working copy like [`Workspace::save_draft`], for the commands
    /// that build on it. Fails if the working copy is behind its change.
    fn refresh(&mut self) -> Result<WorkingCopy, WorkspaceError> {
        let working_copy = self.save_draft()?;
        self.following(working_copy)
    }

    /// Returns `working_copy`, or fails if it's behind its change.
    fn following(&self, working_copy: WorkingCopy) -> Result<WorkingCopy, WorkspaceError> {
        match &working_copy.behind {
            None => Ok(working_copy),
            Some(behind) => Err(WorkspaceError::Behind(
                self.describe_behind(working_copy.revision.change, behind)?,
            )),
        }
    }

    /// Saves `revision` and its attachments and conflicts under the push lock.
    /// Moves to the revision and returns its ID. Commands flag divergence
    /// under the supersession lock. The move can fail, and indexing or
    /// flagging divergence can fail after the move.
    fn save(
        &mut self,
        working_copy: &mut WorkingCopy,
        revision: &Revision,
        attachments: Vec<EncodedObject>,
        why: Why,
    ) -> Result<RevisionId, WorkspaceError> {
        let encoded = revision.encode();
        let id = encoded.id().into();
        let layers = self.revision_layers(attachments, &encoded, &working_copy.conflicts);
        self.switch_to(working_copy, id, revision, &layers, why)?;
        working_copy.index.add(layers.iter().flatten())?;
        if why == Why::Command {
            self.flag_divergence(&working_copy.index, revision.change)?;
        }
        Ok(id)
    }

    /// Writes `layers` of objects in order, each durable before the next, so
    /// objects may refer to those of earlier layers. Revisions are written holding
    /// the lock that every publication of revisions takes (see
    /// [`Workspace::publishing`]).
    fn write(&self, layers: &[Vec<EncodedObject>]) -> Result<(), WorkspaceError> {
        let _publishing = self.publishing(layers.iter().flatten())?;
        for layer in layers.iter().filter(|layer| !layer.is_empty()) {
            self.store.write_all(layer)?;
        }
        Ok(())
    }

    /// Takes the lock that every publication of revisions takes (see
    /// [`Store::lock_pushes`]) if `objects` hold a revision, and returns it. Fails
    /// if one of those revisions evolves from one the landing queue rebased since
    /// the command looked, other than one of `objects` the store doesn't have yet.
    /// The queue checks a change's heads under the same lock before it publishes
    /// a rebase, so the change never diverges.
    fn publishing<'o>(
        &self,
        objects: impl IntoIterator<Item = &'o EncodedObject>,
    ) -> Result<Option<LockedFile>, WorkspaceError> {
        let mut revisions = Vec::new();
        for object in objects {
            if object.kind().ok() == Some(ObjectKind::Revision) {
                let revision: Revision =
                    object.decode_as().map_err(|source| StoreError::Decode {
                        id: object.id(),
                        source,
                    })?;
                revisions.push((object.id().into(), revision));
            }
        }
        if revisions.is_empty() {
            return Ok(None);
        }
        let lock = self.store.lock_pushes()?;
        let index = Index::open(&self.store)?;
        let written: HashSet<RevisionId> = revisions.iter().map(|(id, _)| *id).collect();
        for (_, revision) in &revisions {
            for &predecessor in &revision.predecessors {
                if written.contains(&predecessor) && !self.store.contains(predecessor.into())? {
                    continue;
                }
                let before: Revision = self.store.get(predecessor)?;
                let [head] = index.heads(before.change)[..] else {
                    continue;
                };
                if head != predecessor && self.rebase_of(head, predecessor)? {
                    let behind = self.describe_behind(revision.change, &Behind::Rebased(head))?;
                    return Err(WorkspaceError::Behind(behind));
                }
            }
        }
        Ok(Some(lock))
    }

    /// Durably records that the working copy is `revision`, whose files it already
    /// has, and logs the move.
    fn point_at(&mut self, revision: RevisionId, why: Why) -> Result<(), WorkspaceError> {
        self.publish_pointer(Some(self.revision), revision, why)
    }

    /// Fails if a `moving` file that couldn't be read is there: the working copy
    /// must not move until it's removed.
    fn may_move(&self) -> Result<(), WorkspaceError> {
        match &self.unreadable_move {
            Some(marker) => Err(WorkspaceError::UnreadableMove(marker.clone())),
            None => Ok(()),
        }
    }

    /// Durably records that the working copy moved from `from`, or was created, to
    /// `to`. Takes the op log's append lock and holds the entry until the log
    /// and pointer are durable. Fails if the move marker is unreadable or
    /// either write fails.
    fn publish_pointer(
        &mut self,
        from: Option<RevisionId>,
        to: RevisionId,
        why: Why,
    ) -> Result<(), WorkspaceError> {
        self.may_move()?;
        let write = self.store.durable_write();
        write
            .stage(self.meta(Self::POINTER), format!("{to}\n").as_bytes())
            .map_err(StoreError::from)?;
        self.store
            .commit_logged(write, &[Effect::Moved(Move { from, to, why })])?;
        self.revision = to;
        Ok(())
    }

    /// Moves the working copy, whose files `working_copy` found, to `revision`,
    /// whose ID is `to`: checks out its files, then writes `unwritten`, the layers
    /// that write the revision if it's new, and makes it the working copy. It
    /// writes `moving` first, so if a crash cuts the move short, the next command
    /// finishes it, or takes it back if the revision wasn't written. If the
    /// checkout fails, for example because a file was edited since the snapshot,
    /// nothing is written: it puts back the files it changed as best it can, as a
    /// move of its own, and the working copy and its change stay where they were.
    fn switch_to(
        &mut self,
        working_copy: &WorkingCopy,
        to: RevisionId,
        revision: &Revision,
        unwritten: &[Vec<EncodedObject>],
        why: Why,
    ) -> Result<(), WorkspaceError> {
        let publish = (!unwritten.is_empty()).then_some(|ws: &Self| ws.write(unwritten));
        self.switch_with(working_copy, to, revision, to, publish, why)
    }

    fn switch_with(
        &mut self,
        working_copy: &WorkingCopy,
        to: RevisionId,
        revision: &Revision,
        through: RevisionId,
        publish: Option<impl FnOnce(&Self) -> Result<(), WorkspaceError>>,
        why: Why,
    ) -> Result<(), WorkspaceError> {
        self.may_move()?;
        let changes = if publish.is_none() {
            self.changes(working_copy.files, RecordId::Revision(to))?
        } else {
            self.store.diff(working_copy.files, revision.snapshot)?
        };
        let worktree = Worktree::new(&self.root, &self.store);
        if let Some(file) = worktree.withheld_file(working_copy.files, revision.snapshot)? {
            return Err(WorkspaceError::WithheldFile(file));
        }
        if changes.is_empty() && publish.is_none() {
            return self.point_at(to, why);
        }
        worktree.check_additions(&working_copy.cache, &changes)?;
        let moving = Moving {
            from: working_copy.files,
            to: revision.snapshot,
            revision: to,
            through,
            why,
        };
        self.publish_moving(&moving)?;
        let checkout = self.checkout(&changes, Some(&working_copy.cache));
        if let Err(error) = checkout.and_then(|()| publish.map_or(Ok(()), |write| write(self))) {
            // INVARIANT: So a crash finishes taking the files back, not the move, whose
            // revision may exist. Best effort: the error says what went
            // wrong, and whichever move is left behind, the next command
            // finishes.
            let back = moving.back(working_copy.id);
            let _ = self
                .publish_moving(&back)
                .and_then(|()| self.restore(back.from, back.to))
                .and_then(|()| self.moved());
            return Err(error);
        }
        self.point_at(to, why)?;
        self.moved()
    }

    /// Persists `moving` before checkout or revision publication. Propagates
    /// write and sync errors.
    fn publish_moving(&self, moving: &Moving) -> Result<(), WorkspaceError> {
        self.write_durably(self.meta(Self::MOVING), moving.to_string().as_bytes())
    }

    /// Removes `moving`, durably, once its move is done.
    fn moved(&self) -> Result<(), WorkspaceError> {
        let path = self.meta(Self::MOVING);
        fs::remove_file(&path).map_err(|source| WorkspaceError::io(&path, source))?;
        Ok(self.store.sync_dir(&self.root.join(Self::META_DIR))?)
    }

    /// Durably replaces a metadata file.
    fn write_durably(&self, path: PathBuf, contents: &[u8]) -> Result<(), WorkspaceError> {
        let write = self.store.durable_write();
        write
            .stage(path, contents)
            .and_then(|()| write.commit())
            .map_err(StoreError::from)?;
        Ok(())
    }

    /// Makes the files that still match `from` match `to`, durably. Files edited
    /// since are left as they are.
    fn restore(&self, from: TreeId, to: TreeId) -> Result<(), WorkspaceError> {
        let changes = self.store.diff(from, to)?;
        Ok(Worktree::new(&self.root, &self.store).restore(&changes)?)
    }

    /// Returns the changes that turn the files of `from` into those of the snapshot
    /// of `to`, a revision or an acceptance, after fetching what the repository
    /// lacks of it. Paths the remote withholds stay as they are. Moves call it
    /// before they write `moving`, so a failed fetch moves nothing. Fails if `to` has
    /// conflicts the user can't read, which nobody could carry forward.
    fn changes(&self, from: TreeId, to: RecordId) -> Result<Vec<FileChange>, WorkspaceError> {
        self.need(&[to])?;
        let tree = self
            .store
            .snapshot_of(to)?
            .ok_or(SyncError::NoSnapshot(to))?;
        let remote = SavedAccess::remote(&self.store)?.is_some();
        let scan = || -> Result<_, StoreError> {
            let changes = self.store.diff(from, tree)?;
            let mut missing = Vec::new();
            if remote && let RecordId::Revision(id) = to {
                let base = self.store.base_snapshot(self.store.get(id)?.base)?;
                if self.store.holds(base)? {
                    for placed in self.store.missing_changes(base, tree, &[])? {
                        missing.push(placed.path);
                    }
                }
            }
            if remote {
                for change in &changes {
                    if let Some(new) = change.new
                        && !self.store.contains(new.id)?
                    {
                        missing.push(change.path.clone());
                    }
                }
            }
            Ok((changes, missing))
        };
        let (changes, mut missing) = match scan() {
            Err(StoreError::NotFound(_)) if remote => {
                self.sync(self.require_remote()?)
                    .repair_checkout(to, &[], || scan().map(|_| true))?;
                scan()?
            }
            result => result?,
        };
        if !missing.is_empty() {
            missing.sort_unstable();
            missing.dedup();
            self.sync(self.require_remote()?)
                .repair_checkout(to, &missing, || {
                    scan().map(|(_, missing)| missing.is_empty())
                })?;
        }
        if let RecordId::Revision(id) = to {
            let revision = self.store.get(id)?;
            let conflicts = self.conflicts(&mut Index::open(&self.store)?, id, &revision)?;
            if let Some(access) = self.store.read_access()
                && conflicts.paths().iter().any(|path| !access.reads(path))
            {
                return Err(StoreError::WithheldConflicts(to).into());
            }
        }
        Ok(changes)
    }

    /// Makes the files match a snapshot, given `changes`, how they differ from it,
    /// durably, cloning the files other workspaces already have. With `unchanged`,
    /// the stat cache of the snapshot `changes` start from, it changes nothing if a
    /// file it would change was edited since.
    fn checkout(
        &self,
        changes: &[FileChange],
        unchanged: Option<&StatCache>,
    ) -> Result<(), WorkspaceError> {
        if changes.is_empty() {
            return Ok(());
        }
        let sources: Vec<_> = self
            .workspaces()?
            .into_iter()
            .filter(|root| *root != self.root)
            .map(|root| {
                let cache = root.join(Self::META_DIR).join(Self::STATE);
                CloneSource::saved(root, cache)
            })
            .collect();
        Ok(Worktree::new(&self.root, &self.store).checkout(changes, &sources, unchanged)?)
    }

    /// `origin status`: prints the working copy's change, what it is on
    /// top of, whether it diverged, and the files it changes.
    ///
    /// # Errors
    ///
    /// Fails if the working copy cannot be snapshotted, or the records it
    /// refers to cannot be read.
    pub fn status(&mut self) -> Result<(), WorkspaceError> {
        let working_copy = self.snapshot()?;
        let revision = &working_copy.revision;
        let index = &working_copy.index;
        println!(
            "Working copy: {}{}",
            self.headline(revision)?,
            self.flags(index, revision.change)?
        );
        println!("On top of: {}", self.describe_base(revision.base)?);
        self.print_behind(&working_copy)?;
        Self::print_divergence(index, revision.change);
        if !working_copy.conflicts.is_empty() {
            Self::print_conflicts(&working_copy.conflicts);
        }
        let changes = self
            .store
            .diff(self.base_tree(revision.base)?, working_copy.files)?;
        if changes.is_empty() {
            println!("No changes.");
        }
        for change in changes {
            let marker = match (change.old, change.new) {
                (None, _) => 'A',
                (_, None) => 'D',
                _ => 'M',
            };
            println!("{marker} {}", change.path);
        }
        Ok(())
    }

    /// `origin diff`: prints the working copy's changes, line by line.
    ///
    /// # Errors
    ///
    /// Fails like [`Workspace::status`], or if a changed file's content
    /// cannot be read.
    pub fn diff(&mut self) -> Result<(), WorkspaceError> {
        let working_copy = self.snapshot()?;
        self.print_diff(
            working_copy.id,
            working_copy.revision.base,
            working_copy.files,
        )
    }

    /// `origin show [<change>]`: prints a change's head (or each head, if it
    /// diverged) and its diff. Shows the working copy's change by default.
    ///
    /// # Errors
    ///
    /// Fails if the change cannot be found, or like [`Workspace::diff`].
    pub fn show(&mut self, change: Option<&str>) -> Result<(), WorkspaceError> {
        let working_copy = self.snapshot()?;
        let index = &working_copy.index;
        let revisions = match change {
            None => vec![(working_copy.id, Some(working_copy.files))],
            Some(change) => index
                .heads(working_copy.find_change(change)?)
                .into_iter()
                .map(|head| (head, None))
                .collect(),
        };
        for (position, (id, files)) in revisions.into_iter().enumerate() {
            if position > 0 {
                println!();
            }
            let revision: Revision = self.store.get(id)?;
            let files = files.unwrap_or(revision.snapshot);
            println!(
                "Change {}{}",
                revision.change,
                self.flags(index, revision.change)?
            );
            let edited = if files == revision.snapshot {
                ""
            } else {
                ", with unrecorded edits"
            };
            println!("Revision {} by {}{edited}", id.short(), revision.author);
            println!("On top of: {}", self.describe_base(revision.base)?);
            for (issuer, reason) in self.abandonments(index, id)? {
                println!("Abandoned by {issuer}: {reason}");
            }
            println!();
            let description = self.description(&revision)?;
            if description.trim().is_empty() {
                println!("    (no description)");
            }
            for line in description.lines() {
                println!("    {line}");
            }
            println!();
            self.print_diff(id, revision.base, files)?;
        }
        Ok(())
    }

    /// Prints the changes `snapshot`, of the revision `id`, makes to `base`, line
    /// by line.
    fn print_diff(
        &self,
        id: RevisionId,
        base: Base,
        snapshot: TreeId,
    ) -> Result<(), WorkspaceError> {
        let base = self.base_tree(base)?;
        self.need(&[RecordId::Revision(id)])?;
        for change in self.store.diff(base, snapshot)? {
            print!("{}", FileDiff::new(&self.store, &change)?);
        }
        Ok(())
    }

    /// `origin new [description]`: finishes the current change, and starts
    /// a new one on top of it.
    ///
    /// # Errors
    ///
    /// Fails if the working copy cannot be snapshotted or the new change
    /// cannot be written.
    pub fn new_change(&mut self, description: &str) -> Result<(), WorkspaceError> {
        let mut working_copy = self.refresh()?;
        let description = EncodedObject::attachment(description.as_bytes());
        let revision = Revision {
            timestamp: self.store.now(),
            work: Work::Snapshot,
            change: ChangeId::random().map_err(WorkspaceError::Random)?,
            predecessors: Vec::new(),
            base: Base::Revision(working_copy.id),
            deps: Vec::new(),
            snapshot: working_copy.revision.snapshot,
            description: description.id().into(),
            author: self.config.user(),
        };
        self.save(
            &mut working_copy,
            &revision,
            vec![description],
            Why::Command,
        )?;
        println!("Working copy: {}", self.headline(&revision)?);
        println!("On top of: {}", self.headline(&working_copy.revision)?);
        Ok(())
    }

    /// `origin describe <description>`: replaces the current change's
    /// description by saving a new revision.
    ///
    /// # Errors
    ///
    /// Fails if the working copy cannot be snapshotted or the revision
    /// cannot be written.
    pub fn describe(&mut self, description: &str) -> Result<(), WorkspaceError> {
        let draft = self.record()?;
        let mut working_copy = self.following(draft)?;
        let description = EncodedObject::attachment(description.as_bytes());
        let revision = Revision {
            work: self.store.work_of(&working_copy.revision)?,
            timestamp: self.store.now(),
            predecessors: vec![working_copy.id],
            description: description.id().into(),
            author: self.config.user(),
            ..working_copy.revision.clone()
        };
        self.save(
            &mut working_copy,
            &revision,
            vec![description],
            Why::Command,
        )?;
        println!("Working copy: {}", self.headline(&revision)?);
        Ok(())
    }

    /// `origin resolve <path>...`: marks the conflicts of the files at `paths` as
    /// resolved, keeping the files as they are, with a new revision of the change
    /// that keeps the other conflicts. Paths without a conflict are skipped.
    ///
    /// # Errors
    ///
    /// Fails if the working copy cannot be snapshotted or the revision cannot be
    /// written.
    pub fn resolve(&mut self, paths: &[RepoPath]) -> Result<(), WorkspaceError> {
        let mut working_copy = self.refresh()?;
        let resolved = working_copy.conflicts.resolve(paths);
        if resolved.is_empty() {
            println!("No conflict to resolve there.");
            return Ok(());
        }
        let revision = Revision {
            work: self.store.work_of(&working_copy.revision)?,
            timestamp: self.store.now(),
            predecessors: vec![working_copy.id],
            author: self.config.user(),
            ..working_copy.revision.clone()
        };
        self.save(&mut working_copy, &revision, Vec::new(), Why::Command)?;
        println!("Resolved {}", Self::list_paths(&resolved));
        if !working_copy.conflicts.is_empty() {
            Self::print_conflicts(&working_copy.conflicts);
        }
        Ok(())
    }

    /// `origin edit <change>`: switches the working copy to the change's
    /// head.
    ///
    /// # Errors
    ///
    /// Fails if the change cannot be found, diverged or has conflicts the user can't
    /// read, or the working copy cannot be snapshotted or checked out.
    pub fn edit(&mut self, change: &str) -> Result<(), WorkspaceError> {
        let working_copy = self.refresh()?;
        let index = &working_copy.index;
        let change = working_copy.find_change(change)?;
        let head = Self::single_head(index, change)?;
        let revision: Revision = self.store.get(head)?;
        if head != working_copy.id {
            self.switch_to(&working_copy, head, &revision, &[], Why::Command)?;
        }
        println!("Working copy: {}", self.headline(&revision)?);
        Ok(())
    }

    /// `origin abandon [<change>] --reason <reason>`: records that the change was
    /// given up, and why, with a `core.abandon` statement on its head. Abandoning
    /// the current change starts a new change where it started, and restores those
    /// files.
    ///
    /// # Errors
    ///
    /// Fails if the change cannot be found or has diverged, the user neither
    /// created it nor is an `admin` (readers would ignore the statement), or the
    /// records cannot be written. Then no abandonment is written and nothing is
    /// checked out.
    pub fn abandon(&mut self, change: Option<&str>, reason: &str) -> Result<(), WorkspaceError> {
        let mut working_copy = self.refresh()?;
        let index = &working_copy.index;
        let change = match change {
            Some(change) => working_copy.find_change(change)?,
            None => working_copy.revision.change,
        };
        let head = Self::single_head(index, change)?;
        let reason = EncodedObject::attachment(reason.as_bytes());
        let statement = Statement {
            timestamp: self.store.now(),
            subject: RecordId::Revision(head),
            kind: Kind::ABANDON,
            verdict: None,
            issuer: self.config.user(),
            inputs: None,
            payload: Some(reason.id().into()),
            supersedes: None,
            promoted_from: None,
        };
        if !Policy::load(&self.store)?.authorizes(&self.store, &statement)? {
            return Err(AnnotateError::Reserved {
                kind: statement.kind,
                issuer: statement.issuer,
            }
            .into());
        }
        let statement = statement.encode();
        if change != working_copy.revision.change {
            self.write(&[vec![reason], vec![statement]])?;
            println!("Abandoned change {}", change.short());
            return Ok(());
        }

        let abandoned: Revision = self.store.get(head)?;
        let empty = EncodedObject::attachment(b"");
        let revision = Revision {
            timestamp: self.store.now(),
            work: Work::Snapshot,
            change: ChangeId::random().map_err(WorkspaceError::Random)?,
            predecessors: Vec::new(),
            base: abandoned.base,
            deps: abandoned.deps,
            snapshot: self.base_tree(abandoned.base)?,
            description: empty.id().into(),
            author: self.config.user(),
        };
        let encoded = revision.encode();
        let conflicts = self.base_conflicts(&mut working_copy.index, revision.base)?;
        let mut layers = self.revision_layers(vec![reason, empty], &encoded, &conflicts);
        // INVARIANT: Published before the revision that replaces the change.
        layers[1].push(statement);
        let id = encoded.id().into();
        self.switch_to(&working_copy, id, &revision, &layers, Why::Command)?;
        println!("Abandoned change {}", change.short());
        println!("Working copy: {}", self.headline(&revision)?);
        println!("On top of: {}", self.describe_base(revision.base)?);
        Ok(())
    }

    /// Merges two snapshots with their conflicts, calling `merge` with the
    /// snapshots and how to mark overlaps. Writes the resulting objects and
    /// returns the merge with every unresolved conflict. An inherited block
    /// stays a unit even when one side accepted it after editing it. With
    /// `share_resolutions`, an intact copy of that version inherits the resolution.
    /// Fails if a required object cannot be read, decoded or written.
    fn merge_work(
        &self,
        inherited: &Conflicts,
        share_resolutions: bool,
        sides: [(TreeId, Conflicts); 2],
        labels: [&str; 2],
        merge: impl FnOnce([TreeId; 2], OnConflict<'_>) -> Result<Merge, WorkspaceError>,
    ) -> Result<Merge, WorkspaceError> {
        let [(ours, left), (theirs, right)] = sides;
        let prepare = |tree, conflicts: &Conflicts| -> Result<_, WorkspaceError> {
            let mut accepted = inherited.clone().after_edit(&self.store, tree)?;
            accepted.remove(conflicts);
            let blocks = conflicts.clone().with(accepted.clone());
            Ok((blocks, accepted))
        };
        let (a, accepted_left) = prepare(ours, &left)?;
        let (b, accepted_right) = prepare(theirs, &right)?;
        let mode = OnConflict::Mark(labels, [inherited, &a, &b]);
        let mut merge = merge([ours, theirs], mode)?;
        self.write(std::slice::from_ref(&merge.objects))?;
        let shared = if share_resolutions {
            inherited
        } else {
            &Conflicts::default()
        };
        let carry = |side: Conflicts| side.carry(&self.store, &merge, shared);
        let mut conflicts = carry(left)?.with(carry(right)?);
        if share_resolutions {
            for accepted in [accepted_left, accepted_right] {
                conflicts.remove(&accepted.intact(&self.store, merge.tree)?);
            }
        }
        merge.conflicts = conflicts.with(merge.conflicts);
        Ok(merge)
    }

    /// `origin converge <change>`: ends a change's divergence with a revision
    /// that evolves from all its heads. It merges their files from the latest
    /// revision they all evolve from. If one of them is based directly on a
    /// target and the others on it or a stack on it, it first rebases them onto
    /// the newest of their bases. It keeps the description, and otherwise the
    /// base, of the working copy if it is one of the heads, or else of the
    /// newest head. Unresolved paths get a [`conflict`](crate::conflict).
    ///
    /// # Errors
    ///
    /// Fails if the change cannot be found or hasn't diverged, or the revision
    /// cannot be written.
    pub fn converge(&mut self, change: &str) -> Result<(), WorkspaceError> {
        let mut working_copy = self.refresh()?;
        let change = working_copy.find_change(change)?;
        let heads = working_copy.index.heads(change);
        if heads.len() < 2 {
            return Err(WorkspaceError::NotDivergent(change));
        }
        let kept = if heads.contains(&working_copy.id) {
            working_copy.id
        } else {
            heads[heads.len() - 1]
        };
        let records: Vec<_> = heads.iter().copied().map(RecordId::Revision).collect();
        self.need(&records)?;
        let index = &mut working_copy.index;
        let (mut base, inherited, fork) = self.merge_base(&heads, index)?;
        let mut revisions = vec![(kept, self.store.get(kept)?)];
        for &head in heads.iter().filter(|&&head| head != kept) {
            revisions.push((head, self.store.get(head)?));
        }
        let bases = revisions
            .iter()
            .map(|(_, r)| r)
            .chain(&fork)
            .map(|r| r.base);
        let tip = self.newest(bases)?;
        let level = |index: &mut Index, revision: Revision, conflicts| match tip {
            Some(tip) if revision.base != Base::Acceptance(tip) => {
                self.rebase_revision(index, revision, conflicts, tip, None)
            }
            _ => Ok((revision, conflicts, Moves::default())),
        };
        let shared = base;
        let (fork, inherited, below) = match fork {
            Some(fork) => {
                let (fork, inherited, below) = level(index, fork, inherited)?;
                base = Some(fork.snapshot);
                (Some(fork), inherited, below)
            }
            None => (None, inherited, Moves::default()),
        };
        let mut sides = Vec::new();
        for (head, revision) in revisions {
            let conflicts = self.conflicts(index, head, &revision)?;
            let (revision, conflicts, _) = level(index, revision, conflicts)?;
            let mut moves = self.moves_since(base, fork.as_ref(), &revision)?;
            if let (Some(shared), Some(base), true) = (shared, base, moves.is_empty()) {
                let direct = self.store.moves_of(&revision, shared)?;
                if !direct.is_empty() {
                    let trees = [revision.snapshot, shared, base];
                    moves = self
                        .store
                        .follow_first(trees, &direct.inverse(), &below)?
                        .inverse();
                }
            }
            sides.push((head, revision, conflicts, moves));
        }
        let (_, kept_revision, mut conflicts, mut moves) = sides.remove(0);
        let share_resolutions = fork.as_ref().map(|fork| fork.base) == Some(kept_revision.base)
            && sides.iter().all(|(_, r, ..)| r.base == kept_revision.base);
        let mut snapshot = kept_revision.snapshot;
        for (merged_heads, (head, revision, theirs, incoming)) in sides.into_iter().enumerate() {
            let ours = if merged_heads == 0 {
                kept.short()
            } else {
                "merged heads".to_owned()
            };
            let merge = self.merge_work(
                &inherited,
                share_resolutions,
                [(snapshot, conflicts), (revision.snapshot, theirs)],
                [&ours, &head.short()],
                |sides, mode| {
                    let moves = [&moves, &incoming];
                    Ok(self.store.merge_moved(base, sides, moves, mode)?)
                },
            )?;
            moves = match base {
                Some(base) => self.store.follow_moves(
                    [base, snapshot, merge.tree],
                    &moves,
                    &merge.moves[1],
                )?,
                None => Moves::default(),
            };
            (snapshot, conflicts) = (merge.tree, merge.conflicts);
        }
        let input = self.base_tree(kept_revision.base)?;
        if let Some(base) = base {
            let before = fork
                .map(|fork| self.store.moves_of(&fork, input))
                .transpose()?;
            let trees = [input, base, snapshot];
            moves = self
                .store
                .follow_moves(trees, &before.unwrap_or_default(), &moves)?;
        }
        let revision = Revision {
            timestamp: self.store.now(),
            work: self.store.work(
                [input, snapshot],
                &[],
                &moves.widened(&conflicts),
                Recipe::snapshot_digest(snapshot),
            )?,
            predecessors: heads.clone(),
            snapshot,
            author: self.config.user(),
            ..kept_revision
        };
        let encoded = revision.encode();
        let id = encoded.id().into();
        let layers = self.revision_layers(Vec::new(), &encoded, &conflicts);
        if change == working_copy.revision.change {
            self.switch_to(&working_copy, id, &revision, &layers, Why::Command)?;
        } else {
            self.write(&layers)?;
        }
        println!(
            "Converged change {}: revision {} evolves from {}, merging their files",
            change.short(),
            id.short(),
            Self::list(&heads),
        );
        if !conflicts.is_empty() {
            Self::print_conflicts(&conflicts);
        }
        Ok(())
    }

    /// Returns the newest of `bases`, or `None` if they are on different targets
    /// or all are revisions. A revision counts as the acceptance its stack is on.
    fn newest(
        &self,
        bases: impl Iterator<Item = Base>,
    ) -> Result<Option<AcceptanceId>, WorkspaceError> {
        let mut newest: Option<(u64, AcceptanceId, TargetId)> = None;
        let mut direct = false;
        for mut base in bases {
            direct |= matches!(base, Base::Acceptance(_));
            let id = loop {
                match base {
                    Base::Acceptance(id) => break id,
                    Base::Revision(id) => base = self.store.get(id)?.base,
                }
            };
            let acceptance = self.store.get(id)?;
            let (seq, target) = (acceptance.body().seq, acceptance.body().target);
            if newest.is_some_and(|(_, _, other)| other != target) {
                return Ok(None);
            }
            newest = newest.max(Some((seq, id, target)));
        }
        Ok(newest.filter(|_| direct).map(|(_, id, _)| id))
    }

    /// Returns what moved from `start`, the snapshot of `fork` if there is one,
    /// to `head`. Empty without `start` or if the bases of `fork` and `head`
    /// differ.
    fn moves_since(
        &self,
        start: Option<TreeId>,
        fork: Option<&Revision>,
        head: &Revision,
    ) -> Result<Moves, WorkspaceError> {
        let Some(start) = start.filter(|_| fork.is_none_or(|fork| fork.base == head.base)) else {
            return Ok(Moves::default());
        };
        let base = self.base_tree(head.base)?;
        let before = fork
            .map(|fork| self.store.moves_of(fork, base))
            .transpose()?;
        let before = before.map(Moves::inverse);
        Ok(self.store.follow_moves(
            [start, base, head.snapshot],
            &before.unwrap_or_default(),
            &self.store.moves_of(head, base)?,
        )?)
    }

    /// Prints a revision's unresolved conflicts and how to resolve them.
    fn print_conflicts(conflicts: &Conflicts) {
        println!(
            "Conflicts: {}. {}",
            Self::list_paths(&conflicts.paths()),
            Conflicts::GUIDANCE
        );
        for (path, hunks) in conflicts.hunks() {
            if hunks
                .iter()
                .any(|h| h.projection.is_some_and(|p| p.span.is_none()))
            {
                println!("    {path}  provisional ranges unavailable, inspect the entire file");
            }
            for hunk in hunks {
                if let Some(block) = hunk.marked.or_else(|| hunk.projection?.span) {
                    println!(
                        "    {path}:{}  ours {}, theirs {}, base {}",
                        block.start, hunk.ours, hunk.theirs, hunk.base
                    );
                }
            }
        }
    }

    /// Returns `paths` joined with commas.
    fn list_paths(paths: &[RepoPath]) -> String {
        let paths: Vec<_> = paths.iter().map(ToString::to_string).collect();
        paths.join(", ")
    }

    /// Returns the snapshot to merge `heads`, revisions of one change, from: the
    /// snapshot of the newest revision they all evolve from. If several such
    /// revisions exist and none evolves from another, returns their
    /// [merge](Ancestry::merge_base). Returns a single best common ancestor and
    /// its recorded conflicts too, and neither a tree nor conflicts
    /// if the heads share no revision. Fetches missing snapshots as needed.
    /// Fails if a revision, snapshot or conflict record cannot be read or
    /// the merge fails.
    fn merge_base(
        &self,
        heads: &[RevisionId],
        index: &mut Index,
    ) -> Result<(Option<TreeId>, Conflicts, Option<Revision>), WorkspaceError> {
        let ancestry = Ancestry::walk(heads, |id| {
            let revision: Revision = self.store.get(id)?;
            Ok::<_, StoreError>((revision.predecessors, revision.snapshot))
        })?;
        let groups: Vec<_> = heads.iter().map(std::slice::from_ref).collect();
        if let [id] = ancestry.best_common(&groups)[..] {
            self.need(&[RecordId::Revision(id)])?;
            let fork = self.store.get(id)?;
            let conflicts = self.conflicts(index, id, &fork)?;
            return Ok((Some(fork.snapshot), conflicts, Some(fork)));
        }
        let tree = ancestry.merge_base(&self.store, heads, |id| {
            self.need(&[RecordId::Revision(id)])
        })?;
        Ok((tree, Conflicts::default(), None))
    }

    /// `origin log [<target>]`: prints the working copy's stack of changes
    /// down to the target it's on, then that target's acceptances, newest
    /// first. Given a target, prints that target's acceptances instead,
    /// under the stack only if the stack is on that target. `limit` caps
    /// the number of acceptances.
    ///
    /// # Errors
    ///
    /// Fails if the target doesn't exist or a record cannot be read.
    pub fn log(
        &mut self,
        target: Option<TargetName>,
        limit: Option<usize>,
    ) -> Result<(), WorkspaceError> {
        let working_copy = self.snapshot()?;
        let index = &working_copy.index;
        let mut next = working_copy.revision.base;
        let mut stack = vec![(working_copy.id, working_copy.revision.clone())];
        let acceptance = loop {
            match next {
                Base::Revision(id) => {
                    let revision: Revision = self.store.get(id)?;
                    next = revision.base;
                    stack.push((id, revision));
                }
                Base::Acceptance(id) => break id,
            }
        };
        let on = self.store.get(acceptance)?.body().target;
        let target = match target {
            Some(target) => target,
            None => self.target_name(on)?,
        };
        let since = self.store.held(target.id())?.map_or(0, |held| {
            let start = *held.start();
            limit.map_or(start, |n| {
                (held.end() + 1).saturating_sub(n as u64).max(start)
            })
        });
        let query = LogQuery {
            target: target.clone(),
            since,
            limit: limit.map(|limit| u64::try_from(limit).unwrap_or(u64::MAX)),
        };
        let log = self.service(None).log(&Caller::Owner, &query)?;
        if target.id() == on {
            for (id, revision) in &stack {
                let marker = if *id == working_copy.id { '@' } else { '○' };
                println!(
                    "{marker} {}{}",
                    self.headline(revision)?,
                    self.flags(index, revision.change)?
                );
            }
        }
        for entry in log.iter().rev() {
            let body = entry.acceptance.body();
            println!("◆ {target} #{} {}", body.seq, entry.id.short());
            let merge = matches!(body.landed[..], [Source::Target(_), ..]);
            for source in &body.landed {
                match *source {
                    Source::Revision(_) if merge => {}
                    Source::Revision(id) => {
                        let revision = self.store.get(id)?;
                        println!(
                            "    {}{}",
                            self.headline(&revision)?,
                            self.flags(index, revision.change)?
                        );
                    }
                    Source::Target(id) => {
                        println!("    {}", self.describe_acceptance(id)?);
                    }
                }
            }
        }
        self.print_behind(&working_copy)
    }

    /// `origin evolog <change>`: prints every revision of a change, newest
    /// first, marking its heads.
    ///
    /// # Errors
    ///
    /// Fails if the change cannot be found, or a record cannot be read.
    pub fn evolog(&mut self, change: &str) -> Result<(), WorkspaceError> {
        let mut working_copy = self.snapshot()?;
        let change = working_copy.find_change(change)?;
        let flags = self.flags(&working_copy.index, change)?;
        let Revisions { revisions, heads } = self
            .service(Some(mem::take(&mut working_copy.index)))
            .revisions(&Caller::Owner, change)?;
        println!("Change {}{flags}", change.short());
        for RevisionEntry { id, revision } in revisions.iter().rev() {
            let id = *id;
            let marker = if id == working_copy.id { '@' } else { '○' };
            let head = if heads.contains(&id) { " (head)" } else { "" };
            println!("{marker} {} {}{head}", id.short(), self.summary(revision)?);
            if revision.predecessors.len() > 1 {
                println!("    converges {}", Self::list(&revision.predecessors));
            }
        }
        Ok(())
    }

    /// `origin index rebuild`: rebuilds the index from the store.
    ///
    /// # Errors
    ///
    /// Fails if the store cannot be read or the index written.
    pub fn rebuild_index(&self) -> Result<(), WorkspaceError> {
        let index = Index::rebuild(&self.store)?.index;
        println!("Rebuilt the index of {} records", index.arrivals().len());
        Ok(())
    }

    /// Returns the head of a change, or an error if the change diverged.
    fn single_head(index: &Index, change: ChangeId) -> Result<RevisionId, WorkspaceError> {
        match index.heads(change)[..] {
            [head] => Ok(head),
            ref heads => Err(WorkspaceError::Divergent {
                change,
                heads: heads.to_vec(),
            }),
        }
    }

    /// The description of a revision.
    fn description(&self, revision: &Revision) -> Result<String, WorkspaceError> {
        self.text(revision.description)
    }

    /// Returns an attachment's content, as text.
    fn text(&self, attachment: AttachmentId) -> Result<String, WorkspaceError> {
        let content = self
            .store
            .try_attachment(attachment)?
            .ok_or(StoreError::NotFound(attachment.into()))?;
        Ok(String::from_utf8_lossy(&content).into_owned())
    }

    /// The first line of a revision's description.
    fn summary(&self, revision: &Revision) -> Result<String, WorkspaceError> {
        let description = self.description(revision)?;
        Ok(match description.lines().next() {
            Some(line) if !line.trim().is_empty() => line.to_owned(),
            _ => "(no description)".to_owned(),
        })
    }

    /// A revision's change and summary, on one line.
    fn headline(&self, revision: &Revision) -> Result<String, WorkspaceError> {
        Ok(format!(
            "{} {}",
            revision.change.short(),
            self.summary(revision)?
        ))
    }

    /// Returns the marks for a change, ` (divergent)` and ` (abandoned)`,
    /// or an empty string if neither applies.
    fn flags(&self, index: &Index, change: ChangeId) -> Result<String, WorkspaceError> {
        let heads = index.heads(change);
        let mut flags = String::new();
        if heads.len() > 1 {
            flags.push_str(" (divergent)");
        }
        for head in heads {
            if !self.abandonments(index, head)?.is_empty() {
                flags.push_str(" (abandoned)");
                break;
            }
        }
        Ok(flags)
    }

    /// Returns who abandoned a revision, and why. Counts only those who may, as
    /// [`Policy::authorizes`] says, the way the landing queue counts them.
    fn abandonments(
        &self,
        index: &Index,
        revision: RevisionId,
    ) -> Result<Vec<(Principal, String)>, WorkspaceError> {
        let mut abandonments = Vec::new();
        let mut policy = None;
        for &id in index.statements(RecordId::Revision(revision)) {
            let statement = self.store.get(id)?;
            if statement.kind != Kind::ABANDON {
                continue;
            }
            let policy = match &policy {
                Some(policy) => policy,
                None => policy.insert(Policy::load(&self.store)?),
            };
            if policy.authorizes(&self.store, &statement)? {
                let reason = match statement.payload {
                    Some(payload) => self.text(payload)?,
                    None => String::new(),
                };
                abandonments.push((statement.issuer, reason));
            }
        }
        Ok(abandonments)
    }

    /// Prints a divergent change's heads and how to converge them. Prints
    /// nothing if the change has one head.
    fn print_divergence(index: &Index, change: ChangeId) {
        let heads = index.heads(change);
        if heads.len() > 1 {
            println!(
                "Divergent: change {} has {} heads, {}. Run `origin converge {}`.",
                change.short(),
                heads.len(),
                Self::list(&heads),
                change.short()
            );
        }
    }

    fn list(revisions: &[RevisionId]) -> String {
        let shorts: Vec<_> = revisions.iter().map(RevisionId::short).collect();
        shorts.join(", ")
    }

    /// Returns the snapshot a revision was made on top of, fetching it if the
    /// repository lacks it.
    fn base_tree(&self, base: Base) -> Result<TreeId, WorkspaceError> {
        self.need(&[base.into()])?;
        Ok(self.store.base_snapshot(base)?)
    }

    fn describe_base(&self, base: Base) -> Result<String, WorkspaceError> {
        match base {
            Base::Acceptance(id) => self.describe_acceptance(id),
            Base::Revision(id) => self.headline(&self.store.get(id)?),
        }
    }

    /// Describes an acceptance by its target and position, such as `main #3`.
    fn describe_acceptance(&self, id: AcceptanceId) -> Result<String, WorkspaceError> {
        let acceptance = self.store.get(id)?;
        let body = acceptance.body();
        Ok(format!("{} #{}", self.target_name(body.target)?, body.seq))
    }

    fn target_name(&self, id: TargetId) -> Result<TargetName, WorkspaceError> {
        self.store
            .target_name(id)?
            .ok_or(WorkspaceError::UnknownTargetId(id))
    }
}

/// A failure to operate on a working copy.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    /// The remote did not identify this caller.
    #[error("login needs an authenticated remote token")]
    Anonymous,
    /// A selected stack no longer consists of unlanded, unique heads.
    #[error("expected the current unlanded head of change {0}")]
    StackChanged(ChangeId),
    /// A structured pull found the change behind, conflicted or not based
    /// directly on a target.
    #[error("structured pull requires a current, conflict-free change based directly on a target")]
    StructuredPull,
    /// `init` found an existing repository.
    #[error("{} already has a repository", .0.display())]
    AlreadyInitialized(PathBuf),
    /// The change has several heads, and the command needs one.
    #[error(
        "change {} is divergent: its heads are {}. Run `origin converge {}` first",
        change.short(),
        Workspace::list(heads),
        change.short()
    )]
    Divergent {
        /// The change.
        change: ChangeId,
        /// The change's heads.
        heads: Vec<RevisionId>,
    },
    /// The working copy is behind its change, and the command would build on it.
    #[error("{0}: run `origin pull` to follow it first")]
    Behind(String),
    /// `converge` was given a change with a single head.
    #[error("change {} is not divergent", .0.short())]
    NotDivergent(ChangeId),
    /// No target has this name.
    #[error("no target is named `{0}`")]
    UnknownTarget(TargetName),
    /// No revision of the change is known.
    #[error("change {} has no revisions", .0.short())]
    UnknownChange(ChangeId),
    /// A command needs a remote, and the repository has none.
    #[error("this repository has no remote: set one with `origin remote <url>`")]
    NoRemote,
    /// The remote is a repository on a local path that has a remote of its own,
    /// such as a clone: it only holds the snapshots it read, but syncing needs a
    /// remote that holds them all.
    #[error(
        "{0} has a remote of its own, so it lacks the snapshots it never read: use that remote \
         instead"
    )]
    RemoteWithRemote(RemoteUrl),
    /// `clone` was given no path, and the URL names no directory.
    #[error("cannot tell the repository's name from its URL: pass a path")]
    Unnamed,
    /// An acceptance belongs to a target this repository doesn't have.
    #[error("no target has the id {0}")]
    UnknownTargetId(TargetId),
    /// A change id prefix doesn't name one change.
    #[error(transparent)]
    FindChange(#[from] FindChangeError),
    /// The working copy cannot be found or its metadata read.
    #[error(transparent)]
    Read(#[from] origin_workspace::Error),
    /// Newly readable files could not be restored.
    #[error("cannot restore {paths:?} for revision {revision}")]
    RestoreReadable {
        /// The checked-out revision.
        revision: RevisionId,
        /// The newly readable paths to restore.
        paths: Vec<RepoPath>,
        /// Why restoring the files failed.
        source: Box<SnapshotError>,
    },
    /// `workspace new` was given a path inside a working copy.
    #[error("{} is inside a working copy", .0.display())]
    Nested(PathBuf),
    /// `workspace new` was given a directory with files in it.
    #[error("{} is not empty", .0.display())]
    NotEmpty(PathBuf),
    /// `workspace rm` was given a path that isn't another workspace.
    #[error("{} is not a workspace of this repository", .0.display())]
    UnknownWorkspace(PathBuf),
    /// `workspace rm` was given the main working copy, which holds the store.
    #[error("{} is the main working copy, which holds the repository", .0.display())]
    RemoveMain(PathBuf),
    /// A move or removal could lose a withheld edit at or under this path.
    #[error(
        "{0} is withheld from the draft. Fetch with read access or move the file or directory first"
    )]
    WithheldFile(PathBuf),
    /// A metadata file cannot be accessed.
    #[error("cannot access {}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The operating system cannot supply randomness for a change id.
    #[error("cannot generate a change id")]
    Random(#[source] getrandom::Error),
    /// The user's configuration is unusable.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Objects cannot be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The working copy cannot be snapshotted or checked out.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// A revision id prefix doesn't name one revision.
    #[error(transparent)]
    FindRevision(#[from] FindError<RevisionId>),
    /// A statement id prefix doesn't name one statement.
    #[error(transparent)]
    FindStatement(#[from] FindError<StatementId>),
    /// A prefix names both a change and a revision other than the change's
    /// head.
    #[error(
        "`{prefix}` names both change {} and revision {}: give more of either id",
        change.short(),
        revision.short()
    )]
    AmbiguousRevision {
        /// The prefix.
        prefix: String,
        /// The change it names.
        change: ChangeId,
        /// The revision it names.
        revision: RevisionId,
    },
    /// A move would replace the `moving` file of a move a crash cut short, which no
    /// command could read.
    #[error(
        "{} holds a move of the working copy a crash cut short, which cannot be read: \
         check the files, then remove it",
        .0.display()
    )]
    UnreadableMove(PathBuf),
    /// `annotate --withdraw` found only a promotion of the user's statement.
    /// The user must withdraw the original, on the revision it is about.
    #[error(
        "your `{kind}` result about revision {} is promoted from statement {}, about revision {}: \
         withdraw it there, with `origin annotate {} {kind} --withdraw`",
        revision.short(),
        original.short(),
        from.short(),
        from.short()
    )]
    WithdrawPromoted {
        /// The kind.
        kind: Box<Kind>,
        /// The revision the statement was promoted to.
        revision: RevisionId,
        /// The user's original statement.
        original: StatementId,
        /// The revision the original statement is about.
        from: RevisionId,
    },
    /// Statements of `core.` kinds are issued only by origin itself.
    #[error("`{0}` is a reserved kind: only origin itself issues `core.` statements")]
    ReservedKind(Kind),
    /// A statement cannot be issued.
    #[error(transparent)]
    Annotate(#[from] AnnotateError),
    /// The policy cannot be read.
    #[error(transparent)]
    Policy(#[from] PolicyError),
    /// A landing failed.
    #[error(transparent)]
    Land(#[from] LandError),
    /// The repository's service refused a call.
    #[error(transparent)]
    Service(#[from] ServiceError),
    /// The remote cannot be opened, or refused a call.
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// Syncing with the remote failed.
    #[error(transparent)]
    Sync(#[from] SyncError),
    /// `undo` found no operation of this workspace to take back.
    #[error("nothing to undo: no operation moved this workspace's working copy")]
    NothingToUndo,
    /// `undo` reached the operation that created the workspace.
    #[error(
        "nothing to undo but the creation of {}: remove it with `origin workspace rm`",
        .0.display()
    )]
    UndoCreation(PathBuf),
}

impl WorkspaceError {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use super::*;

    fn rebase(workspace: &Workspace, head: RevisionId) -> EncodedObject {
        let tip = workspace
            .store
            .head(&TargetName::MAIN)
            .expect("the tip is read")
            .expect("main exists");
        Revision {
            predecessors: vec![head],
            author: workspace.node_principal(),
            base: Base::Acceptance(tip.acceptance),
            ..workspace.store.get(head).expect("the revision exists")
        }
        .encode()
    }

    /// A write's later layers hold revisions too: here `e` follows `d`, which the
    /// queue rebased as `q` before the write, so publishing `e` would make the
    /// change diverge.
    #[test]
    fn every_layer_of_a_write_is_checked_for_rebased_predecessors() {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let config = tempfile::tempdir().expect("a temporary directory is created");
        let config = UserConfig::new(
            config.path().to_owned(),
            "ada".parse().expect("the text parses"),
        );
        let mut workspace = Workspace::init(root.path(), config, &Actor::new("test"))
            .expect("the repository initializes");
        workspace
            .new_change("Stacked")
            .expect("the stack is created");
        let draft: Revision = workspace
            .store
            .get(workspace.revision)
            .expect("the record is stored");
        let revision = |predecessor: RevisionId, description: &[u8]| {
            Revision {
                predecessors: vec![predecessor],
                description: EncodedObject::blob(description).id().into(),
                ..draft.clone()
            }
            .encode()
        };
        let d = revision(workspace.revision, b"d");
        workspace
            .store
            .write_all(slice::from_ref(&d))
            .expect("the objects are stored");
        let q = rebase(&workspace, d.id().into());
        workspace
            .store
            .write_all(slice::from_ref(&q))
            .expect("the objects are stored");
        let e = revision(d.id().into(), b"e");
        let error = workspace
            .write(&[vec![d], vec![e]])
            .expect_err("the write is refused");
        assert!(matches!(error, WorkspaceError::Behind(_)), "{error}");
    }

    /// A move whose write is refused after its checkout changed the files takes
    /// the files back, and leaves no move to finish.
    #[test]
    fn a_move_whose_write_is_refused_takes_its_files_back() {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let config = tempfile::tempdir().expect("a temporary directory is created");
        let config = UserConfig::new(
            config.path().to_owned(),
            "ada".parse().expect("the text parses"),
        );
        let mut workspace = Workspace::init(root.path(), config, &Actor::new("test"))
            .expect("the repository initializes");
        workspace
            .new_change("Stacked")
            .expect("the stack is created");
        let working_copy = workspace.snapshot().expect("the files are snapshotted");
        let blob = EncodedObject::blob(b"a\n");
        let entry = origin_shared::TreeEntry {
            kind: origin_shared::EntryKind::File,
            id: blob.id(),
        };
        let tree: origin_shared::Tree = [(
            origin_shared::EntryName::new("a").expect("the name is valid"),
            entry,
        )]
        .into_iter()
        .collect();
        let tree = tree.encode();
        workspace
            .store
            .write_all(&[blob, tree.clone()])
            .expect("the objects are stored");
        let draft = working_copy.revision.clone();
        let revision = |predecessor: RevisionId, snapshot: TreeId| Revision {
            work: Work::Snapshot,
            predecessors: vec![predecessor],
            snapshot,
            ..draft.clone()
        };
        let d = revision(working_copy.id, draft.snapshot).encode();
        workspace
            .store
            .write_all(slice::from_ref(&d))
            .expect("the objects are stored");
        let q = rebase(&workspace, d.id().into());
        workspace
            .store
            .write_all(slice::from_ref(&q))
            .expect("the objects are stored");
        let e = revision(d.id().into(), tree.id().into());
        let error = workspace
            .switch_to(
                &working_copy,
                e.encode().id().into(),
                &e,
                &[vec![d], vec![e.encode()]],
                Why::Command,
            )
            .expect_err("the call is refused");
        assert!(matches!(error, WorkspaceError::Behind(_)), "{error}");
        assert!(!root.path().join("a").exists());
        assert!(!workspace.meta(Workspace::MOVING).exists());
    }
}
