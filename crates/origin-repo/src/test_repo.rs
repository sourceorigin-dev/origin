//! Test repositories and snapshots. Enable `test-support` in dev-dependencies.

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "Invalid fixtures and failed setup must fail the test."
)]

use std::collections::BTreeMap;

use origin_os::Native;
use origin_shared::landing::Landing;
use origin_shared::{
    AttachmentId, Base, ChangeId, Digest, EncodedObject, EntryKind, EntryName, Head, Inputs, Kind,
    NodeKey, PrincipalName, Record, RecordId, RepoPath, Revision, RevisionId, Statement,
    TargetName, Tree, TreeEntry, TreeId, Verdict,
};

use crate::annotations::Annotations;
use crate::queue::Queue;
use crate::store::Store;

/// A temporary repository where `node:queue` orders the `policy` target.
pub struct Repo {
    _dir: tempfile::TempDir,
    /// The temporary store, removed when the repository is dropped.
    pub store: Store,
    pub(crate) key: NodeKey,
}

impl Repo {
    /// Creates a repository with `extra` appended to `policy.toml`. Panics if setup
    /// fails or the policy doesn't give `node:queue` authority over `policy` and `main`.
    #[must_use]
    pub fn new(extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("`init()` succeeds");
        let key = NodeKey::from_bytes(&[7; 32]);
        let repo = Self {
            _dir: dir,
            store,
            key,
        };
        repo.queue()
            .init(&repo.policy_toml(extra))
            .expect("`init(&repo.policy_toml(extra))` succeeds");
        repo
    }

    /// Returns a `policy.toml` that makes this node the authority of `policy`,
    /// followed by `extra`.
    pub(crate) fn policy_toml(&self, extra: &str) -> String {
        format!(
            "[nodes]\nqueue = \"{}\"\n[targets.policy]\nauthority = \"node:queue\"\n{extra}",
            self.key.public()
        )
    }

    /// Writes a snapshot of `files`, with their contents, and returns its tree.
    pub(crate) fn files(&self, files: &[(&str, &str)]) -> TreeId {
        let blobs: Vec<_> = files
            .iter()
            .map(|(_, content)| EncodedObject::blob(content.as_bytes()))
            .collect();
        self.store
            .write_all(&blobs)
            .expect("`write_all(&blobs)` succeeds");
        build(&self.store, files)
    }

    /// Returns the landing queue for this repository.
    #[must_use]
    pub fn queue(&self) -> Queue<'_> {
        Queue::new(
            &self.store,
            &self.key,
            PrincipalName::new("queue").expect("`PrincipalName::new()` succeeds"),
        )
    }

    /// Returns the head of `target`. Panics if the head is missing or unreadable.
    #[must_use]
    pub fn tip(&self, target: &TargetName) -> Head {
        self.store
            .head(target)
            .expect("`head(target)` succeeds")
            .expect("`head(target)` yields a value")
    }

    pub(crate) fn state(&self, target: &TargetName) -> TreeId {
        self.store
            .get(self.tip(target).acceptance)
            .expect("`get(self.tip(target).acceptance)` succeeds")
            .body()
            .state
    }

    /// Returns the files of `main`'s tip, with their contents.
    pub(crate) fn main_files(&self) -> Vec<(String, String)> {
        let empty = build(&self.store, &[]);
        self.store
            .diff(empty, self.state(&TargetName::MAIN))
            .expect("`diff(empty, self.state(&TargetName::MAIN))` succeeds")
            .into_iter()
            .map(|change| {
                let content = self
                    .store
                    .try_blob(change.new.expect("`new` yields a value").id)
                    .expect("`try_blob(change.new.id)` succeeds")
                    .expect("`try_blob(change.new.id)` yields a value");
                (
                    change.path.as_str().to_owned(),
                    String::from_utf8(content).expect("`String::from_utf8(content)` succeeds"),
                )
            })
            .collect()
    }

    /// Opens the repository's annotations. Panics if the index cannot be opened.
    #[must_use]
    pub fn annotations(&self) -> Annotations<'_> {
        Annotations::open(&self.store).expect("`Annotations::open(&self.store)` succeeds")
    }
}

/// Changes and landings a test can write while readers hold the store open.
pub trait WriteRepo {
    /// Writes a revision of `change` with `files`, made on `base`.
    fn revision(
        &self,
        change: u8,
        predecessors: &[RevisionId],
        base: Base,
        files: &[(&str, &str)],
    ) -> RevisionId;

    /// Writes a revision of the new change `change` on the tip of `main`,
    /// adding `files` to `main`'s files.
    fn change_on_main(&self, change: u8, files: &[(&str, &str)]) -> RevisionId;

    /// Tries to land the stack ending at `change` on `main`. Returns the outcomes
    /// through the first pending change. Panics on a queue error.
    fn land(&self, change: u8) -> Vec<Landing>;
}

impl WriteRepo for Repo {
    fn revision(
        &self,
        change: u8,
        predecessors: &[RevisionId],
        base: Base,
        files: &[(&str, &str)],
    ) -> RevisionId {
        let encoded = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change: ChangeId::from_bytes([change; 16]),
            predecessors: predecessors.to_vec(),
            base,
            deps: Vec::new(),
            snapshot: self.files(files),
            description: AttachmentId::from(EncodedObject::attachment(b"").id()),
            author: "user:ada".parse().expect("the text parses"),
        }
        .encode();
        self.store
            .write_all(std::slice::from_ref(&encoded))
            .expect("`write_all(std::slice::from_ref(&encoded))` succeeds");
        encoded.id().into()
    }

    fn change_on_main(&self, change: u8, files: &[(&str, &str)]) -> RevisionId {
        let base = Base::Acceptance(self.tip(&TargetName::MAIN).acceptance);
        let mut all = self.main_files();
        all.extend(
            files
                .iter()
                .map(|&(path, content)| (path.to_owned(), content.to_owned())),
        );
        let all: Vec<_> = all.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
        self.revision(change, &[], base, &all)
    }

    fn land(&self, change: u8) -> Vec<Landing> {
        self.queue()
            .land_change(
                &mut self.annotations(),
                ChangeId::from_bytes([change; 16]),
                &TargetName::MAIN,
            )
            .expect("`land_change` succeeds")
    }
}

/// Returns a passing `ci.test` result about `subject` from `issuer`, whose
/// inputs are `src`.
#[must_use]
pub fn ci_test(subject: RevisionId, issuer: &str) -> Statement {
    Statement {
        timestamp: origin_shared::Timestamp(0),
        subject: RecordId::Revision(subject),
        kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
        verdict: Some(Verdict::Pass),
        issuer: issuer.parse().expect("`parse()` succeeds"),
        inputs: Some(Inputs {
            paths: vec![RepoPath::new("src").expect("the path is valid")],
            target_paths: Vec::new(),
            definition: Digest::of(b"cargo test"),
            toolchain: Digest::of(b"rustc"),
            external: false,
        }),
        payload: None,
        supersedes: None,
        promoted_from: None,
    }
}

/// Builds nested trees from files inserted by path.
#[derive(Debug, Default)]
struct TreeBuilder {
    entries: BTreeMap<EntryName, Node>,
}

#[derive(Debug)]
enum Node {
    File(TreeEntry),
    Dir(TreeBuilder),
}

impl TreeBuilder {
    /// Adds a file at `path`, creating parent directories.
    fn insert(&mut self, path: &str, entry: TreeEntry) {
        let (dir, name) = match path.rsplit_once('/') {
            Some((dir, name)) => (Some(dir), name),
            None => (None, path),
        };
        let mut builder = self;
        for component in dir.into_iter().flat_map(|dir| dir.split('/')) {
            let node = builder
                .entries
                .entry(EntryName::new(component).expect("the name is valid"))
                .or_insert_with(|| Node::Dir(Self::default()));
            let Node::Dir(child) = node else {
                panic!("{component} is a file")
            };
            builder = child;
        }
        builder.entries.insert(
            EntryName::new(name).expect("the name is valid"),
            Node::File(entry),
        );
    }

    /// Writes every tree to the store and returns the root's id.
    fn write(self, store: &Store) -> TreeId {
        let tree: Tree = self
            .entries
            .into_iter()
            .map(|(name, node)| {
                let entry = match node {
                    Node::File(entry) => entry,
                    Node::Dir(dir) => TreeEntry {
                        kind: EntryKind::Tree,
                        id: dir.write(store).into(),
                    },
                };
                (name, entry)
            })
            .collect();
        let encoded = tree.encode();
        store
            .write_all(std::slice::from_ref(&encoded))
            .expect("the objects are stored");
        encoded.id().into()
    }
}

pub(crate) fn file(content: &str) -> TreeEntry {
    TreeEntry {
        kind: EntryKind::File,
        id: EncodedObject::blob(content.as_bytes()).id(),
    }
}

/// Writes trees for `(path, content)` pairs and returns the root ID. The caller
/// stores the blobs. Panics on an invalid path component, a file used as a
/// parent directory or a failed write.
#[must_use]
pub fn build(store: &Store, files: &[(&str, &str)]) -> TreeId {
    let mut builder = TreeBuilder::default();
    for (path, content) in files {
        builder.insert(path, file(content));
    }
    builder.write(store)
}
