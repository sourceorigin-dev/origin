use std::sync::atomic::{AtomicU32, Ordering};

use origin_shared::api::LandRequest;
use origin_shared::landing::{Landing, Proposal};
use origin_shared::pack::Pack;
use origin_shared::{
    AcceptanceId, Base, ChangeId, EncodedObject, EntryKind, NodeKey, Record, Revision, RevisionId,
    TargetName, Timestamp, Tree, TreeEntry, TreeId,
};
use origin_src::policy::Policy;
use origin_src::service::{Caller, Node, OriginService};
use origin_src::store::Store;

use super::{TempStore, Without, change_id};

/// A repository as a server hosts it, whose node `hosted` is the authority of
/// its targets. Removed when dropped.
pub struct Repository {
    _dir: tempfile::TempDir,
    pub node: Node,
    pub service: OriginService,
    /// The number of its next change.
    changes: AtomicU32,
}

/// A change with one revision.
#[derive(Clone, Copy, Debug)]
pub struct Change {
    pub id: ChangeId,
    pub revision: RevisionId,
}

impl Repository {
    /// The number of a repository's first change, past those of
    /// [`records`](super::records).
    const FIRST_CHANGE: u32 = 1 << 30;
    /// The number of a clone's first change, past those of its repository.
    const FIRST_CHANGE_OF_CLONE: u32 = 1 << 31;

    pub fn new() -> Self {
        Self::with_policy("")
    }

    /// Creates a repository whose `policy.toml` ends with `extra`, which
    /// continues the table `[targets.main]`.
    pub fn with_policy(extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let node = Node::new(
            "hosted".parse().expect("the name is valid"),
            NodeKey::from_bytes(&[7; 32]),
        );
        let key = node.key().expect("the node has a key").public();
        let policy = format!("{}{extra}", Policy::initial(&node.name, &key, None));
        let service = OriginService::create(dir.path().join("demo"), node.clone(), &policy)
            .expect("the repository is created");
        Self {
            _dir: dir,
            node,
            service,
            changes: AtomicU32::new(Self::FIRST_CHANGE),
        }
    }

    /// Returns a clone of the repository that holds `store`, on the same node.
    /// The changes it makes differ from the repository's own.
    pub fn clone_in(&self, store: TempStore) -> Self {
        let (dir, store) = store.into_parts();
        Self {
            _dir: dir,
            node: self.node.clone(),
            service: OriginService::new(store, self.node.clone()),
            changes: AtomicU32::new(Self::FIRST_CHANGE_OF_CLONE),
        }
    }

    /// Opens the repository again, as another process would.
    pub fn reopen(&self) -> OriginService {
        let root = self.store().root().to_owned();
        OriginService::open(root, self.node.clone()).expect("the repository opens")
    }

    /// Returns the number of its next change, for content no other change has.
    pub fn next_change(&self) -> u32 {
        self.changes.load(Ordering::Relaxed)
    }

    /// Returns its store, which skips syncs, to set up faster.
    pub fn without_syncs(&self) -> Store<Without> {
        Store::new(self.store().root().to_owned(), Without::SYNCS)
    }

    pub fn store(&self) -> &Store {
        self.service.store()
    }

    /// Returns the tip of `target`.
    pub fn tip(&self, target: &TargetName) -> AcceptanceId {
        self.store()
            .head(target)
            .expect("the head is read")
            .expect("the target has a head")
            .acceptance
    }

    /// Returns the snapshot `target` is at.
    pub fn state(&self, target: &TargetName) -> TreeId {
        let tip = self.store().get(self.tip(target));
        tip.expect("the tip is read").body().state
    }

    /// Writes `content` to the file at `path` in the snapshot `tree`, and
    /// returns the new snapshot. Creates missing directories.
    pub fn edit(&self, tree: TreeId, path: &str, content: &[u8]) -> TreeId {
        let content = EncodedObject::blob(content);
        let file = TreeEntry {
            kind: EntryKind::File,
            id: content.id(),
        };
        let mut objects = vec![content];
        let tree = self.replace(Some(tree), path, file, &mut objects);
        self.store()
            .write_all(&objects)
            .expect("the edit is written");
        tree
    }

    /// Returns `tree`, or an empty one, with `file` at `path`, adding the
    /// trees it makes to `objects`.
    fn replace(
        &self,
        tree: Option<TreeId>,
        path: &str,
        file: TreeEntry,
        objects: &mut Vec<EncodedObject>,
    ) -> TreeId {
        let mut tree = tree.map_or_else(Tree::default, |tree| {
            self.store().get(tree).expect("the tree is read")
        });
        let (name, entry) = match path.split_once('/') {
            None => (path, file),
            Some((name, rest)) => {
                let subtree = tree.get(name).and_then(|entry| entry.subtree());
                let id = self.replace(subtree, rest, file, objects).into();
                let kind = EntryKind::Tree;
                (name, TreeEntry { kind, id })
            }
        };
        tree.insert(name.parse().expect("the name is valid"), entry);
        let tree = tree.encode();
        let id = tree.id().into();
        objects.push(tree);
        id
    }

    /// Makes a new change with `snapshot`, made on `base`, and the objects that
    /// hold it.
    pub fn change(&self, base: Base, snapshot: TreeId) -> (Change, [EncodedObject; 2]) {
        let description = EncodedObject::attachment(b"bench");
        let id = change_id(self.changes.fetch_add(1, Ordering::Relaxed));
        let revision = Revision {
            timestamp: Timestamp(0),
            change: id,
            predecessors: Vec::new(),
            base,
            deps: Vec::new(),
            snapshot,
            description: description.id().into(),
            author: "user:bench".parse().expect("the author is valid"),
        }
        .encode();
        let change = Change {
            id,
            revision: revision.id().into(),
        };
        (change, [description, revision])
    }

    /// Puts a new change with `snapshot`, made on `base`.
    pub fn put(&self, base: Base, snapshot: TreeId) -> Change {
        self.put_all(base, snapshot, 1)[0]
    }

    /// Puts `count` new changes with `snapshot`, made on `base`.
    pub fn put_all(&self, base: Base, snapshot: TreeId, count: u32) -> Vec<Change> {
        let (changes, objects): (Vec<_>, Vec<_>) =
            (0..count).map(|_| self.change(base, snapshot)).unzip();
        let objects = objects.into_iter().flatten().collect();
        self.service
            .put_records(&Caller::Owner, Pack { objects })
            .expect("the changes are put");
        changes
    }

    /// Lands `snapshot` as a new change on `main`.
    pub fn land_snapshot(&self, snapshot: TreeId) {
        let base = Base::Acceptance(self.tip(&TargetName::MAIN));
        let change = self.put(base, snapshot);
        self.land(&Caller::Owner, change);
    }

    /// Lands `change` on the target it is on, as `caller`.
    pub fn land(&self, caller: &Caller, change: Change) {
        let request = LandRequest {
            proposal: Proposal::Change(change.id),
            onto: None,
        };
        let landed = self
            .service
            .land(caller, &request)
            .expect("the landing runs");
        assert!(
            matches!(landed.landings[..], [Landing::Landed { .. }]),
            "{landed:?}"
        );
    }
}
