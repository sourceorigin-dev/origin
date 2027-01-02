//! What several suites set up: stores, platforms that lack a feature, and
//! records like those of a busy repository.

use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::Path;

use origin_os::{
    CloneError, CloneFile, Durability, Error, FileLock, FileSystem, FsKind, Native, Platform,
    ReadAt,
};
use origin_shared::{
    Base, ChangeId, EncodedObject, Kind, Record, RecordId, Revision, RevisionId, Statement,
    Timestamp, Tree, Verdict,
};
use origin_src::fixture::FixtureTree;
use origin_src::store::Store;

/// An initialized store in a temporary directory, removed when dropped.
pub struct TempStore<P = Native> {
    dir: tempfile::TempDir,
    store: Store<P>,
}

impl TempStore {
    pub fn new() -> Self {
        Self::on(Native::default())
    }
}

impl<P: Platform> TempStore<P> {
    pub fn on(platform: P) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), platform);
        store.init().expect("the store initializes");
        Self { dir, store }
    }

    /// Returns the same store on the native platform, to measure what a setup
    /// that skipped its syncs wrote.
    pub fn native(self) -> TempStore {
        let store = Store::new(self.store.root().to_owned(), Native::default());
        TempStore {
            dir: self.dir,
            store,
        }
    }
}

impl<P> Deref for TempStore<P> {
    type Target = Store<P>;

    fn deref(&self) -> &Store<P> {
        &self.store
    }
}

/// The native platform without one of its features.
#[derive(Clone, Copy, Debug)]
pub struct Without {
    syncs: bool,
    clones: bool,
}

impl Without {
    /// Skips every sync, to measure what syncs cost, or to set up faster.
    pub const SYNCS: Self = Self {
        syncs: false,
        clones: true,
    };
}

impl Durability for Without {
    fn sync_file(&self, file: &File) -> io::Result<()> {
        if self.syncs {
            Native::default().sync_file(file)?;
        }
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.syncs {
            Native::default().sync_dir(dir)?;
        }
        Ok(())
    }

    fn sync_batch<'f>(&self, files: impl IntoIterator<Item = &'f Path>) -> Result<(), Error> {
        if self.syncs {
            Native::default().sync_batch(files)?;
        }
        Ok(())
    }
}

impl FileLock for Without {}

impl ReadAt for Without {}

impl CloneFile for Without {
    fn cannot_clone(&self, error: &io::Error) -> bool {
        !self.clones || Native::default().cannot_clone(error)
    }

    fn clone_file(&self, from: &Path, to: &Path) -> Result<(), CloneError> {
        if self.clones {
            return Native::default().clone_file(from, to);
        }
        Err(CloneError::Unsupported {
            from: from.to_owned(),
            to: to.to_owned(),
            source: io::ErrorKind::Unsupported.into(),
        })
    }
}

impl FileSystem for Without {
    fn file_system(&self, path: &Path) -> io::Result<FsKind> {
        Native::default().file_system(path)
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
