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

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use origin_os::{LockMode, LockedFile, Native};
use origin_shared::api::{LogQuery, RevisionEntry, Revisions};
use origin_shared::object::work::{Recipe, Step, Transfer, Work};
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
use crate::tree::{FileChange, Merge, Resolution, ResolutionOrigins, ResolutionReplay, Snapshots};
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

/// The common input and the upstream state used to compare divergent heads.
#[derive(Default)]
struct Convergence {
    fork: Option<RevisionId>,
    renames: bool,
    tree: Option<TreeId>,
    inherited: Conflicts,
    origins: ResolutionOrigins,
    replay: HashSet<RepoPath>,
    renamed: HashMap<RepoPath, RepoPath>,
    branches: HashMap<RevisionId, ResolutionReplay>,
    input: Option<Base>,
    tip: Option<AcceptanceId>,
    movers: HashSet<RevisionId>,
}

impl Convergence {
    /// Collect both endpoints of each move, including names used before a pull.
    fn record_moves(
        plan: &Recipe,
        paths: &mut HashSet<RepoPath>,
        mut visit: impl FnMut(&Transfer),
    ) {
        for step in &plan.steps {
            if let Step::Move(t) = step {
                for pair in std::iter::once(&t.paths).chain(&t.original) {
                    paths.extend([pair.from.clone(), pair.to.clone()]);
                }
                visit(t);
            }
        }
    }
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
                work: self.snapshot_work(&mut working_copy)?,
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
    /// through `index`.
    fn conflicts(
        &self,
        index: &mut Index,
        id: RevisionId,
        revision: &Revision,
    ) -> Result<Conflicts, WorkspaceError> {
        let annotations = Annotations::new(&self.store, mem::take(index));
        let claims = annotations.claims(RecordId::Revision(id));
        *index = annotations.into_index();
        Ok(Conflicts::of(&self.store, &claims?, revision)?)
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
    /// before they write `moving`, so a failed fetch moves nothing.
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
    /// Fails if the change cannot be found or diverged, or the working copy
    /// cannot be snapshotted or checked out.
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

    /// Merges two snapshots and their conflicts against `base`, writes the
    /// resulting objects and returns the merge with its unresolved conflicts.
    /// Pass the left revision and right acceptance as `replay` to follow
    /// recorded transfers from a clean, unchanged left snapshot.
    /// An inherited block stays a unit even when one side accepted it after
    /// editing it. Only an intact copy of that version inherits the resolution.
    /// Fails if a required object cannot be read, decoded or written.
    fn merge_work(
        &self,
        base: Option<TreeId>,
        inherited: &Conflicts,
        share_resolutions: bool,
        replay: Option<(&Revision, AcceptanceId)>,
        sides: [(TreeId, Conflicts); 2],
        labels: [&str; 2],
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
        let conflicts = [inherited, &a, &b];
        let mut merge = match (base, replay) {
            (Some(tree), Some((revision, target))) => {
                self.store
                    .replay_transfers(tree, revision, theirs, Some(target), || {
                        crate::tree::OnConflict::Mark(labels, conflicts)
                    })?
            }
            _ => self
                .store
                .merge_marked(base, ours, theirs, labels, conflicts)?,
        };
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

    /// `origin converge <change>`: ends a change's divergence with a revision that
    /// evolves from all its heads. It keeps the working copy's description
    /// if it is a head, otherwise the newest head's. When the heads track
    /// one target, it brings their edits to the newest tip any head saw
    /// before merging them. Unresolved paths get a `core.conflict`.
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
        let common = self.merge_base(&heads, &mut working_copy.index)?;
        let mut prepare = |id| self.converge_head(&mut working_copy.index, id, &common);
        let (_, kept_revision, mut conflicts) = prepare(kept)?;
        let mut others = heads
            .iter()
            .copied()
            .filter(|&head| head != kept)
            .map(prepare)
            .collect::<Result<Vec<_>, _>>()?;
        let share_resolutions = common.input == Some(kept_revision.base)
            && others.iter().all(|(_, r, _)| r.base == kept_revision.base);
        let mut snapshot = kept_revision.snapshot;
        for (merged_heads, (head, revision, theirs)) in others.iter_mut().enumerate() {
            let ours = if merged_heads == 0 {
                kept.short()
            } else {
                "merged heads".to_owned()
            };
            let merge = self.merge_work(
                common.tree,
                &common.inherited,
                share_resolutions,
                None,
                [
                    (snapshot, conflicts),
                    (revision.snapshot, std::mem::take(theirs)),
                ],
                [&ours, &head.short()],
            )?;
            (snapshot, conflicts) = (merge.tree, merge.conflicts);
        }
        if let Some(tree) = common.tree {
            let branches = std::iter::once((kept, &kept_revision))
                .chain(others.iter().map(|(id, r, _)| (*id, r)));
            let checked = self.store.converging_moves(
                [tree, snapshot],
                branches,
                common.fork.filter(|_| common.renames),
                &common.movers,
                &conflicts,
                self.replay_files([tree, snapshot]),
            )?;
            if !checked.objects.is_empty() {
                self.write(std::slice::from_ref(&checked.objects))?;
            }
            snapshot = checked.tree;
            conflicts = checked.conflicts.with(conflicts);
        }
        let revision = Revision {
            timestamp: self.store.now(),
            work: Work::Snapshot,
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

    /// Find the most recent tip observed on a single target. An older
    /// head will replay its edits from its own base to this tip.
    fn convergence_tip(
        &self,
        heads: &[RevisionId],
    ) -> Result<Option<AcceptanceId>, WorkspaceError> {
        let mut tips = Vec::new();
        for &head in heads {
            let Base::Acceptance(id) = self.store.get(head)?.base else {
                return Ok(None);
            };
            let acceptance = self.store.get(id)?;
            let body = acceptance.body();
            tips.push((body.seq, body.target, id));
        }
        let Some(&(_, target, tip)) = tips.iter().max_by_key(|t| t.0) else {
            return Ok(None);
        };
        if tips.iter().any(|t| t.2 != tip) {
            for (position, name, accepted) in tips {
                if name != target || self.store.acceptance_at(name, position)? != Some(accepted) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(tip))
    }

    /// Find the last save before the first pull that carried a branch's
    /// move. Later pulls can carry private edits to the moved lines.
    fn before_pull(
        &self,
        mut head: RevisionId,
        tip: AcceptanceId,
        shared: &HashSet<RevisionId>,
        moved: impl Fn(RevisionId) -> bool,
    ) -> Result<RevisionId, WorkspaceError> {
        let mut base = Base::Acceptance(tip);
        let mut last = None;
        let mut input = None;
        while !shared.contains(&head) {
            let revision = self.store.get(head)?;
            if revision.base != base {
                last = Some(head);
                base = revision.base;
            }
            if moved(head) {
                input = last;
            }
            let Some(parent) = self.store.plan_parent(&revision)? else {
                break;
            };
            head = parent;
        }
        Ok(input.or(last).unwrap_or(head))
    }

    /// Bring one head to the common tip without publishing an intermediate revision.
    fn converge_head(
        &self,
        index: &mut Index,
        id: RevisionId,
        common: &Convergence,
    ) -> Result<(RevisionId, Revision, Conflicts), WorkspaceError> {
        let mut revision = self.store.get(id)?;
        let mut conflicts = self.conflicts(index, id, &revision)?;
        let empty = ResolutionReplay::default();
        let branch = common.branches.get(&id).unwrap_or(&empty);
        if let Some(tip) = common.tip
            && (revision.base != Base::Acceptance(tip)
                || common.replay.iter().any(|p| branch.pending(p)))
        {
            let current = revision.base == Base::Acceptance(tip);
            let base = self.base_tree(revision.base)?;
            let state = self.base_tree(Base::Acceptance(tip))?;
            self.need_replay(id, &revision, tip, [base, state])?;
            let mut inputs = [base, state];
            let mut incoming = Conflicts::default();
            if !common.replay.is_empty()
                && let (Some(fork), Some(tree), Base::Acceptance(previous)) =
                    (common.fork, common.tree, revision.base)
            {
                let draft = self.store.get(fork)?;
                let mut paths = common.replay.clone();
                paths.retain(|p| branch.pending(p) || !current && !branch.settled.contains(p));
                let prior = if current {
                    base
                } else if draft.base == revision.base {
                    draft.snapshot
                } else {
                    for path in common.inherited.paths() {
                        if !branch.pending(&path) {
                            paths.remove(&path);
                        }
                    }
                    let replay = self.replay_base(fork, &draft, previous)?;
                    for path in replay.conflicts.paths() {
                        if branch.pending(&path) {
                            continue;
                        }
                        paths.remove(&path);
                        if let Some(name) = common.renamed.get(&path) {
                            paths.remove(name);
                        }
                    }
                    replay.tree
                };
                if let Some([left, right]) = self.store.convergence_inputs(
                    [base, revision.snapshot, state],
                    [prior, tree],
                    &paths,
                    (&common.inherited, &common.origins),
                    branch,
                    &common.renamed,
                )? {
                    self.write(&[left.objects, right.objects])?;
                    inputs = [left.tree, right.tree];
                    incoming = right.conflicts;
                }
            }
            let [base, state] = inputs;
            let merged = self.merge_work(
                Some(base),
                &Conflicts::default(),
                false,
                Some((&revision, tip)),
                [(revision.snapshot, conflicts), (state, incoming)],
                ["working copy", &self.describe_acceptance(tip)?],
            )?;
            if !current && merged.conflicts.is_empty() {
                revision.work = self.store.rebased_work(&revision, [base, state], &merged)?;
            }
            revision.base = Base::Acceptance(tip);
            revision.snapshot = merged.tree;
            conflicts = merged.conflicts;
        }
        Ok((id, revision, conflicts))
    }

    /// Replay the common work onto the shared upstream state as a pull
    /// would, keeping the draft lines within unresolved regions.
    fn replay_base(
        &self,
        id: RevisionId,
        draft: &Revision,
        tip: AcceptanceId,
    ) -> Result<Merge, WorkspaceError> {
        let base = self.base_tree(draft.base)?;
        let state = self.base_tree(Base::Acceptance(tip))?;
        self.need_replay(id, draft, tip, [base, state])?;
        let merged = self
            .store
            .replay_transfers(base, draft, state, Some(tip), || {
                crate::tree::OnConflict::KeepLines
            })?;
        self.write(std::slice::from_ref(&merged.objects))?;
        Ok(merged)
    }

    /// Follow renames and project the choice to the newest tip any branch has seen.
    fn project_resolution(
        &self,
        (parent, mut marked): (RevisionId, Revision),
        (id, mut resolved): (RevisionId, Revision),
        pulls: &[(RevisionId, RevisionId)],
        tip: AcceptanceId,
        names: &mut [RepoPath],
    ) -> Result<TreeId, WorkspaceError> {
        for base in pulls
            .iter()
            .rev()
            .map(|(pull, _)| self.store.get(*pull).map(|r| r.base))
            .chain([Ok(Base::Acceptance(tip))])
        {
            let Base::Acceptance(target) = base? else {
                continue;
            };
            if resolved.base == Base::Acceptance(target) && target != tip {
                continue;
            }
            let before = self.replay_base(parent, &marked, target)?;
            let after = self.replay_base(id, &resolved, target)?;
            for name in &mut *names {
                if let Some(to) = before.destination(name).or_else(|| after.destination(name)) {
                    *name = to.clone();
                }
            }

            for (state, tree) in [(&mut marked, before.tree), (&mut resolved, after.tree)] {
                state.snapshot = tree;
                state.work = Work::Snapshot;
                state.base = Base::Acceptance(target);
            }
            if target == tip {
                break;
            }
        }
        Ok(resolved.snapshot)
    }

    /// Compare the saves where each branch settled a dispute, including
    /// clean pulls that already contained the incoming change.
    fn resolutions(
        &self,
        heads: &[RevisionId],
        shared: &HashSet<RevisionId>,
        index: &mut Index,
        tip: AcceptanceId,
        disputed: &[RepoPath],
        common: &mut Convergence,
    ) -> Result<HashMap<RepoPath, Vec<Resolution>>, WorkspaceError> {
        let mut choices = HashMap::<_, Vec<Resolution>>::new();
        let mut incoming = ResolutionOrigins::default();
        let mut names = HashSet::new();
        let mut branches = Vec::new();
        for &head in heads {
            let lagging = self.store.get(head)?.base != Base::Acceptance(tip);
            let mut settled = HashSet::new();
            let mut pulls = Vec::new();
            let mut visited = HashSet::new();
            let mut next = vec![head];
            while let Some(id) = next.pop() {
                if shared.contains(&id) || !visited.insert(id) {
                    continue;
                }
                let save = self.store.get(id)?;
                let Some(parent) = self.store.plan_parent(&save)? else {
                    next.extend(save.predecessors);
                    continue;
                };
                next.push(parent);
                let prior = self.store.get(parent)?;
                if prior.base != save.base {
                    if !settled.is_empty() {
                        for (path, hunks) in self.conflicts(index, id, &save)?.hunks() {
                            let tree = self.base_tree(prior.base)?;
                            let source = self.base_tree(save.base)?;
                            for hunk in hunks {
                                incoming.record(hunk.id, source, path, hunk.theirs);
                                common.origins.record(hunk.id, tree, path, hunk.base);
                            }
                        }
                    }
                    pulls.push((id, parent));
                    continue;
                }
                self.need(&[RecordId::Revision(parent)])?;
                let before = self.conflicts(index, parent, &prior)?;
                if before.is_empty() {
                    continue;
                }
                let mut checked = HashMap::<_, Vec<_>>::new();
                if let Work::Plan(recipe) = &save.work {
                    for step in &recipe.steps {
                        if let Step::Resolve(choice) = step {
                            checked
                                .entry(choice.path.clone())
                                .or_default()
                                .push(choice.clone());
                        }
                    }
                }
                let after = self.conflicts(index, id, &save)?;
                let pending: HashSet<_> = after
                    .hunks()
                    .flat_map(|(_, hunks)| hunks.iter().map(|h| h.id))
                    .collect();
                let mut resolved = HashMap::new();
                for (path, hunks) in before.hunks() {
                    let done: Vec<_> = hunks
                        .iter()
                        .copied()
                        .filter(|h| !pending.contains(&h.id))
                        .collect();
                    if !done.is_empty() {
                        resolved.insert(path, done);
                    }
                }
                let mut paths = before.paths();
                let remaining = after.paths();
                paths.retain(|p| remaining.binary_search(p).is_err() || resolved.contains_key(p));
                if paths.is_empty() {
                    continue;
                }
                let mut names_at_tip = paths.clone();
                let tree = self.project_resolution(
                    (parent, prior.clone()),
                    (id, save.clone()),
                    &pulls,
                    tip,
                    &mut names_at_tip,
                )?;
                for (path, name) in paths.into_iter().zip(names_at_tip) {
                    if path != name {
                        common.renamed.insert(path.clone(), name.clone());
                    }
                    if path != name && disputed.contains(&path) && settled.insert(path.clone()) {
                        let target = self.base_tree(Base::Acceptance(tip))?;
                        choices.entry(path.clone()).or_insert_with(|| {
                            vec![Resolution {
                                head,
                                later_pulls: pulls.len() + usize::from(lagging),
                                tree: target,
                                marked: None,
                                source: target,
                                path: path.clone(),
                                hunks: Vec::new(),
                                checked: Vec::new(),
                            }]
                        });
                    }
                    settled.insert(name.clone());
                    let checked = checked.remove(&path).unwrap_or_default();
                    let hunks = resolved.remove(&path).unwrap_or_default();
                    names.insert((path.clone(), name.clone()));
                    choices.entry(name).or_default().push(Resolution {
                        checked,
                        head,
                        later_pulls: pulls.len() + usize::from(lagging),
                        tree,
                        marked: Some([prior.snapshot, save.snapshot]),
                        source: self.base_tree(prior.base)?,
                        path,
                        hunks,
                    });
                }
            }
            branches.push((head, lagging, pulls, settled));
        }
        let mut snapshots = Snapshots::new(&self.store);
        for choice in choices.values_mut().flatten() {
            snapshots.locate_incoming(choice, &incoming)?;
        }
        let mut additional = HashMap::<_, Vec<Resolution>>::new();
        for (path, name) in &common.renamed {
            if let Some(previous) = choices.get(path) {
                additional
                    .entry(name.clone())
                    .or_default()
                    .extend(previous.iter().filter(|d| !d.hunks.is_empty()).cloned());
            }
        }
        for (head, lagging, pulls, mut settled) in branches {
            let branch = common.branches.entry(head).or_default();
            let history = lagging.then_some((head, head)).into_iter().chain(pulls);
            for (later_pulls, (id, parent)) in history.enumerate() {
                if names.is_empty() {
                    break;
                }
                let prior = self.store.get(parent)?;
                let saved = self.store.get(id)?;
                let replay = self.replay_base(id, &saved, tip)?;
                if lagging && later_pulls == 0 && !common.renamed.is_empty() {
                    for file in self
                        .store
                        .diff(self.base_tree(saved.base)?, saved.snapshot)?
                    {
                        if let Some(to) = replay.destination(&file.path) {
                            branch.sources.insert(to.clone(), file.path);
                        }
                    }
                }
                let unresolved = self
                    .conflicts(index, id, &saved)?
                    .with(replay.conflicts)
                    .paths();
                if lagging && later_pulls == 0 && unresolved.iter().all(|p| disputed.contains(p)) {
                    branch.transfers = true;
                }
                for (path, name) in &names {
                    let decisions = &choices[name];
                    let local = snapshots.entry_at(prior.snapshot, path)?;
                    let old = snapshots.entry_at(self.base_tree(prior.base)?, path)?;
                    let matched = snapshots.clean_choices(
                        head,
                        later_pulls,
                        replay.tree,
                        [old, local],
                        decisions,
                    )?;
                    if !matched.is_empty() {
                        settled.insert(name.clone());
                        additional.entry(name.clone()).or_default().extend(matched);
                    }
                    if settled.contains(name)
                        || unresolved.contains(path)
                        || unresolved.contains(name)
                        || !disputed.contains(path)
                            && (local == old || decisions.iter().any(|d| !d.hunks.is_empty()))
                    {
                        continue;
                    }
                    settled.insert(name.clone());
                    additional
                        .entry(name.clone())
                        .or_default()
                        .push(Resolution {
                            head,
                            later_pulls,
                            tree: replay.tree,
                            marked: None,
                            source: prior.snapshot,
                            path: path.clone(),
                            hunks: Vec::new(),
                            checked: Vec::new(),
                        });
                }
            }
            branch.settled = settled;
            for (path, name) in &names {
                if !branch.settled.contains(name)
                    && !disputed.contains(name)
                    && !disputed.contains(path)
                {
                    branch.untouched.extend([path.clone(), name.clone()]);
                }
            }
        }
        for (name, matched) in additional {
            let decisions = choices.entry(name).or_default();
            decisions.extend(matched);
            decisions.sort_by_key(|decision| decision.later_pulls);
        }
        choices.retain(|path, decisions| {
            disputed.contains(path)
                || decisions.iter().any(|d| d.head != decisions[0].head)
                || decisions.iter().any(|d| disputed.contains(&d.path))
        });
        Ok(choices)
    }

    /// Keep only moves shared by all branches and still present at pull time.
    /// Compare each occurrence and its files independently of private saves.
    fn shared_pull_moves(
        &self,
        parents: &[RevisionId],
        shared: &HashSet<RevisionId>,
        [fork, base]: [TreeId; 2],
        tip: AcceptanceId,
    ) -> Result<Option<TreeId>, WorkspaceError> {
        let mut first = None;
        let mut common = None;
        let mut pending = parents.to_vec();
        let mut seen = HashSet::new();
        'branch: while let Some(parent) = pending.pop() {
            if !seen.insert(parent) {
                continue;
            }
            let mut moves = Vec::new();
            let mut paths = HashSet::new();
            let mut id = parent;
            while !shared.contains(&id) {
                let revision = self.store.get(id)?;
                let Some(prior) = self.store.plan_parent(&revision)? else {
                    if !moves.is_empty() || revision.predecessors.is_empty() {
                        return Ok(None);
                    }
                    let snapshot = self.store.get(parent)?.snapshot;
                    for head in revision.predecessors {
                        if self.store.get(head)?.snapshot != snapshot {
                            return Ok(None);
                        }
                        pending.push(head);
                    }
                    continue 'branch;
                };
                if let Work::Plan(plan) = &revision.work {
                    let mut steps = Vec::new();
                    Convergence::record_moves(plan, &mut paths, |t| steps.push(t.clone()));
                    if !steps.is_empty() {
                        self.need_move_input(&revision)?;
                        moves.push((id, (plan.input, steps)));
                    }
                }
                id = prior;
            }
            moves.reverse();
            moves.dedup_by(|a, b| a.1 == b.1);
            let Some(&(last, _)) = moves.last() else {
                return Ok(None);
            };
            let changes = |snapshot| -> Result<Vec<_>, WorkspaceError> {
                Ok(self
                    .store
                    .diff(fork, snapshot)?
                    .into_iter()
                    .filter(|file| paths.contains(&file.path))
                    .collect())
            };
            let saved = self.store.get(last)?;
            let edits = changes(self.base_tree(Base::Revision(last))?)?;
            if edits.is_empty()
                || parent != last && changes(self.base_tree(Base::Revision(parent))?)? != edits
            {
                return Ok(None);
            }
            let mut sequence = Vec::new();
            for (_, (input, steps)) in moves {
                sequence.push((changes(input)?, steps));
            }
            let signature = (saved.base, edits, sequence);
            if first
                .as_ref()
                .is_some_and(|expected| *expected != signature)
            {
                return Ok(None);
            }
            first = Some(signature);
            let replay = self.replay_base(last, &saved, tip)?;
            let Some(projected) = replay.move_base(&self.store, base, paths)? else {
                return Ok(None);
            };
            if common.is_some_and(|tree| tree != projected.tree) {
                return Ok(None);
            }
            if common.is_none() {
                self.write(&[projected.objects])?;
                common = Some(projected.tree);
            }
        }
        Ok(common)
    }

    /// Find the fork, replay its snapshot onto the latest observed tip
    /// and collect moves made since the fork. Multiple common ancestors
    /// use their merged snapshot. Fetches missing snapshots as needed.
    /// Fails if a required object cannot be read or merged.
    fn merge_base(
        &self,
        heads: &[RevisionId],
        index: &mut Index,
    ) -> Result<Convergence, WorkspaceError> {
        let mut renames = Vec::new();
        let mut transfers = HashMap::new();
        let ancestry = Ancestry::walk(heads, |id| {
            let revision: Revision = self.store.get(id)?;
            if let Work::Plan(plan) = &revision.work
                && plan
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::Rename(_) | Step::WriteFrom(_)))
            {
                renames.push(id);
            }
            if let Work::Plan(plan) = &revision.work
                && plan.steps.iter().any(|step| matches!(step, Step::Move(_)))
            {
                transfers.insert(
                    id,
                    (
                        (plan.input, plan.digest),
                        self.store.plan_parent(&revision)?,
                    ),
                );
            }
            Ok::<_, StoreError>((revision.predecessors, revision.snapshot))
        })?;
        let groups: Vec<_> = heads.iter().map(std::slice::from_ref).collect();
        let bases = ancestry.best_common(&groups);
        let mut shared = ancestry.reachable(bases.iter().copied());
        let mut common = Convergence::default();
        if let [id] = bases[..] {
            common.renames = renames.iter().any(|id| !shared.contains(id));
            let draft = self.store.get(id)?;
            let base = Base::Revision(id);
            let mut tree = self.base_tree(base)?;
            let mut conflicts = self.base_conflicts(index, base)?;
            let mut input = draft.base;
            if conflicts.is_empty()
                && let Some(tip) = self.convergence_tip(heads)?
                && draft.base != Base::Acceptance(tip)
            {
                common.tip = Some(tip);
                let merged = self.replay_base(id, &draft, tip)?;
                let parents = if transfers.is_empty() {
                    Vec::new()
                } else {
                    heads
                        .iter()
                        .map(|&head| {
                            self.before_pull(head, tip, &shared, |id| transfers.contains_key(&id))
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                if !parents.is_empty()
                    && let Some(moved) =
                        self.shared_pull_moves(&parents, &shared, [tree, merged.tree], tip)?
                {
                    tree = moved;
                    shared.extend(ancestry.reachable(parents));
                } else {
                    tree = merged.tree;
                }
                if merged.conflicts.is_empty() {
                    input = Base::Acceptance(tip);
                }
                let disputed = merged.conflicts.paths();
                let choices =
                    self.resolutions(heads, &shared, index, tip, &disputed, &mut common)?;
                for &head in heads {
                    let revision = self.store.get(head)?;
                    if revision.base == Base::Acceptance(tip) {
                        common.replay.extend(
                            self.conflicts(index, head, &revision)?
                                .paths()
                                .into_iter()
                                .filter(|p| disputed.contains(p) && !choices.contains_key(p)),
                        );
                    }
                }
                if !choices.is_empty() {
                    let clean = Conflicts::default();
                    let target = self.base_tree(Base::Acceptance(tip))?;
                    let marked = self.store.replay_transfers(
                        self.base_tree(draft.base)?,
                        &draft,
                        target,
                        Some(tip),
                        || crate::tree::OnConflict::Mark(["draft", "target"], [&clean; 3]),
                    )?;
                    self.write(std::slice::from_ref(&marked.objects))?;
                    let all = disputed.iter().all(|p| choices.contains_key(p));
                    if let Some(resolved) = marked.resolution_base(
                        &self.store,
                        [tree, target],
                        choices,
                        &mut common.origins,
                        &mut common.replay,
                        &mut common.branches,
                    )? {
                        self.write(&[resolved.objects])?;
                        tree = resolved.tree;
                        conflicts = resolved.conflicts.intact(&self.store, tree)?;
                        common.replay.extend(conflicts.paths());
                        if all {
                            input = Base::Acceptance(tip);
                        }
                    }
                }
            }
            common.fork = Some(id);
            common.tree = Some(tree);
            common.inherited = conflicts;
            common.input = Some(input);
        }
        let mut carried = HashMap::new();
        let mut inherited = Vec::new();
        for (&id, &(plan, parent)) in &transfers {
            if shared.contains(&id) {
                inherited.push(id);
            } else if let Some(mut prior) = parent {
                let pulled = self.store.get(prior)?.base != self.store.get(id)?.base;
                while pulled && !transfers.contains_key(&prior) {
                    let revision = self.store.get(prior)?;
                    if revision.snapshot == plan.0 {
                        break;
                    }
                    let Some(next) = self.store.plan_parent(&revision)? else {
                        break;
                    };
                    prior = next;
                }
                if transfers
                    .get(&prior)
                    .is_some_and(|(previous, _)| *previous == plan)
                {
                    carried.entry(prior).or_insert_with(Vec::new).push(id);
                }
            }
        }
        while let Some(id) = inherited.pop() {
            transfers.remove(&id);
            if let Some(children) = carried.remove(&id) {
                inherited.extend(children);
            }
        }
        let mut fetched = HashSet::new();
        let mut endpoints = HashMap::new();
        for (&id, &(plan, _)) in &transfers {
            if fetched.insert(plan) {
                let revision = self.store.get(id)?;
                self.need_move_input(&revision)?;
                if !common.replay.is_empty()
                    && let Work::Plan(recipe) = &revision.work
                {
                    Convergence::record_moves(recipe, endpoints.entry(plan).or_default(), |_| {});
                }
            }
            common.movers.insert(id);
        }
        if !endpoints.is_empty() {
            for &head in heads {
                for ancestor in ancestry.reachable([head]) {
                    if let Some((plan, _)) = transfers.get(&ancestor)
                        && let Some(paths) = endpoints.get(plan)
                    {
                        common
                            .branches
                            .entry(head)
                            .or_default()
                            .moved
                            .extend(paths.iter().cloned());
                    }
                }
            }
        }
        if common.fork.is_none() {
            common.tree = ancestry.merge_base(&self.store, heads, |id| {
                self.need(&[RecordId::Revision(id)])
            })?;
        }
        Ok(common)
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
            for source in &body.landed {
                match *source {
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
    /// A structured pull requires a current, conflict-free revision.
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
        kind: Kind,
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
