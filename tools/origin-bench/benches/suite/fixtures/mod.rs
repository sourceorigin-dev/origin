//! What several suites set up: stores, repositories, users, and records like
//! those of a busy repository.

mod project;
mod repository;
mod served;
mod store;
mod user;

use origin_bench::FixtureTree;
use origin_os::Platform;
use origin_shared::{
    Base, ChangeId, EncodedObject, Kind, Record, RecordId, Revision, RevisionId, Statement,
    Timestamp, Tree, TreeId, Verdict,
};
use origin_src::store::Store;
use origin_src::worktree::{StatCache, Worktree};

pub use project::Project;
pub use repository::{Change, Repository};
pub use served::{Served, Traffic};
pub use store::{TempStore, Without};
pub use user::User;

/// Writes the snapshot of `tree` into `store` without syncs, and returns it.
pub fn snapshot<P: Platform>(store: &Store<P>, tree: FixtureTree) -> TreeId {
    let files = tempfile::tempdir().expect("a temporary directory is created");
    tree.write(files.path()).expect("the files are written");
    let store = Store::new(store.root().to_owned(), Without::SYNCS);
    Worktree::new(files.path(), &store)
        .snapshot(&StatCache::default())
        .expect("the files are snapshotted")
        .0
}

/// Returns `cache` as if its files had last changed long before its scan, as
/// in a working copy that isn't being edited.
pub fn settled(cache: StatCache) -> StatCache {
    StatCache {
        scanned_at: i64::MAX,
        ..cache
    }
}

/// Returns `len` bytes of source-code-like content, distinct for each
/// `seed`, which compresses like real files do.
pub fn content(len: u32, seed: u32) -> Vec<u8> {
    let tree = FixtureTree {
        file_size: len as usize,
        ..FixtureTree::LARGE
    };
    let mut content = tree.content(seed as usize, 0).into_bytes();
    content.truncate(len as usize);
    content
}

/// Returns `count` blobs of `len` bytes each.
pub fn blobs(count: u32, len: u32) -> Vec<EncodedObject> {
    (0..count)
        .map(|seed| EncodedObject::blob(&content(len, seed)))
        .collect()
}

/// Returns the id of the `n`th change.
pub fn change_id(n: u32) -> ChangeId {
    let mut id = [0; 16];
    id[..4].copy_from_slice(&n.to_le_bytes());
    ChangeId::from_bytes(id)
}

/// Returns a passing result of `kind` about `subject`.
pub fn statement(subject: RevisionId, kind: &str) -> Statement {
    Statement {
        timestamp: Timestamp(0),
        subject: RecordId::Revision(subject),
        kind: Kind::new(kind).expect("the kind is valid"),
        verdict: Some(Verdict::Pass),
        issuer: "node:ci".parse().expect("the issuer is valid"),
        inputs: None,
        payload: None,
        supersedes: None,
        promoted_from: None,
    }
}

/// Returns a passing result of `kind` about `subject`, issued by the user
/// `bench`, who may put it through a server.
pub fn own_statement(subject: RevisionId, kind: &str) -> EncodedObject {
    let statement = Statement {
        issuer: "user:bench".parse().expect("the issuer is valid"),
        ..statement(subject, kind)
    };
    statement.encode()
}

/// Returns `count` records like a busy repository receives them: every tenth
/// is a revision, and the nine after it are statements about it. Each change
/// gets five revisions, in turn with the other changes, and each evolves from
/// the one before.
pub fn records(count: u32) -> Vec<EncodedObject> {
    let snapshot = Tree::default().encode().id();
    let base = Base::Acceptance(EncodedObject::blob(b"main").id().into());
    let changes = (count / 50).max(1);
    let mut heads = vec![None; changes as usize];
    let mut records = Vec::with_capacity(count as usize);
    for n in 0..count.div_ceil(10) {
        let change = n % changes;
        let head = &mut heads[change as usize];
        let revision = Revision {
            timestamp: Timestamp(0),
            change: change_id(change),
            predecessors: head.take().into_iter().collect(),
            base,
            deps: Vec::new(),
            snapshot: snapshot.into(),
            description: EncodedObject::attachment(&n.to_le_bytes()).id().into(),
            author: "user:bench".parse().expect("the author is valid"),
        }
        .encode();
        let id = RevisionId::from(revision.id());
        *head = Some(id);
        records.push(revision);
        records.extend((0..9).map(|check| statement(id, &format!("ci.check-{check}")).encode()));
    }
    records.truncate(count as usize);
    records
}
