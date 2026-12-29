//! Benchmarks for statements: the input digest of a large snapshot, and
//! the promotion search over many statements, with and without their
//! digests cached in the index.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

use std::fs;

use divan::Bencher;
use divan::counter::ItemsCount;
use origin_os::Native;
use origin_shared::{
    AcceptanceBody, Base, ChangeId, Digest, EncodedObject, EntryKind, EntryName, Inputs, Kind,
    NodeKey, Principal, Record, RecordId, RepoPath, Revision, RevisionId, Statement, TargetName,
    Tree, TreeEntry, TreeId, Verdict,
};
use origin_src::annotations::Annotations;
use origin_src::fixture::FixtureTree;
use origin_src::index::Index;
use origin_src::store::Store;
use origin_src::tree::Snapshots;
use origin_src::worktree::{StatCache, Worktree};

fn main() {
    divan::main();
}

/// An initialized store in a new temporary directory.
fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    (dir, store)
}

fn inputs(paths: &[&str], definition: &str) -> Inputs {
    Inputs {
        paths: paths
            .iter()
            .map(|path| RepoPath::new(path).expect("`RepoPath::new(path)` succeeds"))
            .collect(),
        target_paths: Vec::new(),
        definition: Digest::of(definition.as_bytes()),
        toolchain: Digest::of(b"rustc 1.99.0"),
        external: false,
    }
}

/// Creates a store holding the snapshot of the 20k-file fixture, with a
/// `checks.toml`. Also returns the inputs the digest benchmarks declare: two
/// directories, a file and a missing path.
fn digest_store() -> (tempfile::TempDir, Store, TreeId, Inputs) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    FixtureTree::LARGE
        .write(dir.path())
        .expect("the tree is written");
    fs::write(
        dir.path().join("checks.toml"),
        "[checks.test]\ncommand = \"true\"\n",
    )
    .expect("the file is written");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    let (snapshot, _) = Worktree::new(dir.path(), &store)
        .snapshot(&StatCache::default())
        .expect("`snapshot(&StatCache::default())` succeeds");
    let inputs = inputs(
        &["dir0", "dir5/sub3", "dir12/sub7/file7820.rs", "missing"],
        "cargo test",
    );
    (dir, store, snapshot, inputs)
}

/// Computes the input digest of the fixture's snapshot. Each run reads the
/// trees again.
#[divan::bench(sample_count = 50)]
fn input_digest(bencher: Bencher<'_, '_>) {
    let (_dir, store, snapshot, inputs) = digest_store();
    let trees = store
        .input_trees(RecordId::Snapshot(snapshot))
        .expect("the snapshot's trees are stored");
    bencher.bench(|| {
        Snapshots::new(&store)
            .input_digest(&mut trees.expect("the snapshot has trees"), &inputs)
            .expect("the digest is computed")
    });
}

/// Computes the input digest of a revision three deep in a stack on an
/// acceptance of the fixture, which also reads `checks.toml` from the
/// target. Each run reads the revision, the stack down to the acceptance,
/// the target's state and the trees again.
#[divan::bench(sample_count = 50)]
fn input_digest_on_target(bencher: Bencher<'_, '_>) {
    let (_dir, store, snapshot, inputs) = digest_store();
    let inputs = Inputs {
        target_paths: vec![RepoPath::new("checks.toml").expect("the name is valid")],
        ..inputs
    };
    let acceptance = AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: TargetName::MAIN.id(),
        seq: 0,
        prev: None,
        state: snapshot,
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: None,
    }
    .sign(&NodeKey::from_bytes(&[1; 32]))
    .encode();
    store
        .write_all(std::slice::from_ref(&acceptance))
        .expect("the records are stored");
    let mut base = Base::Acceptance(acceptance.id().into());
    let mut top = None;
    for change in 0..3 {
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change: ChangeId::from_bytes([change; 16]),
            predecessors: Vec::new(),
            base,
            deps: Vec::new(),
            snapshot,
            description: EncodedObject::blob(b"").id().into(),
            author: "user:bench".parse().expect("the text parses"),
        }
        .encode();
        store
            .write_all(std::slice::from_ref(&revision))
            .expect("the records are stored");
        let id = RevisionId::from(revision.id());
        (base, top) = (Base::Revision(id), Some(id));
    }
    let subject = RecordId::Revision(top.expect("a revision was made"));
    bencher.bench(|| {
        let mut trees = store
            .input_trees(subject)
            .expect("the revision's trees are stored")
            .expect("the revision has trees");
        Snapshots::new(&store)
            .input_digest(&mut trees, &inputs)
            .expect("the digest is computed")
            .expect("the inputs have a digest")
    });
}

/// How many statements the promotion search runs over.
const STATEMENTS: usize = 20_000;

/// The checks each revision has results of, with the inputs they declare.
const CHECKS: [(&str, &[&str]); 10] = [
    ("ci.lint", &["src", "Cargo.toml"]),
    ("ci.build", &["src", "Cargo.toml"]),
    ("ci.test", &["src", "tests", "Cargo.toml"]),
    ("ci.docs", &["src", "docs"]),
    ("ci.links", &["docs"]),
    ("ci.fmt", &["src", "tests"]),
    ("ci.bench", &["src", "benches", "Cargo.toml"]),
    ("ci.audit", &["Cargo.toml"]),
    ("ci.spell", &["docs", "README.md"]),
    ("ci.unit", &["src"]),
];

/// Builds the objects of a small crate's snapshot, with version `version`
/// of its sources and version `docs` of its documentation. The root tree
/// comes last.
fn snapshot(version: usize, docs: usize) -> Vec<EncodedObject> {
    let file = |content: String| {
        let blob = EncodedObject::blob(content.as_bytes());
        let entry = TreeEntry {
            kind: EntryKind::File,
            id: blob.id(),
        };
        (blob, entry)
    };
    let mut objects = Vec::new();
    let mut root = Vec::new();
    for (dir, content) in [
        ("src", format!("fn v{version}() {{}}")),
        ("tests", format!("#[test] fn t{}() {{}}", version / 2)),
        ("benches", "fn bench() {}".to_owned()),
        ("docs", format!("# Guide {docs}")),
    ] {
        let (blob, entry) = file(content);
        let tree: Tree = [(
            EntryName::new("a").expect("`EntryName::new()` succeeds"),
            entry,
        )]
        .into_iter()
        .collect();
        let tree = tree.encode();
        root.push((
            EntryName::new(dir).expect("`EntryName::new(dir)` succeeds"),
            TreeEntry {
                kind: EntryKind::Tree,
                id: tree.id(),
            },
        ));
        objects.extend([blob, tree]);
    }
    for (name, content) in [("Cargo.toml", "[package]"), ("README.md", "# Readme")] {
        let (blob, entry) = file(content.to_owned());
        root.push((
            EntryName::new(name).expect("`EntryName::new(name)` succeeds"),
            entry,
        ));
        objects.push(blob);
    }
    objects.push(root.into_iter().collect::<Tree>().encode());
    objects
}

/// Builds a store with one revision per version, each of its own change
/// and with a passing result of every check: 20k statements in all. Returns
/// it with one more revision, whose sources match one of the others.
fn promotion_store() -> (tempfile::TempDir, Store, RevisionId) {
    let (dir, store) = store();
    let main = AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: TargetName::MAIN.id(),
        seq: 0,
        prev: None,
        state: Tree::default().encode().id().into(),
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: None,
    }
    .sign(&NodeKey::from_bytes(&[1; 32]))
    .encode();
    store
        .write_all(std::slice::from_ref(&main))
        .expect("the records are stored");
    let revision = |store: &Store, change: usize, version: usize, docs: usize| {
        let objects = snapshot(version, docs);
        let root = TreeId::from(objects.last().expect("`last()` yields a value").id());
        store
            .write_all(&objects)
            .expect("`write_all(&objects)` succeeds");
        let mut id = [0; 16];
        id[..8].copy_from_slice(&(change as u64).to_le_bytes());
        let encoded = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change: ChangeId::from_bytes(id),
            predecessors: Vec::new(),
            base: Base::Acceptance(main.id().into()),
            deps: Vec::new(),
            snapshot: root,
            description: EncodedObject::blob(b"").id().into(),
            author: "user:bench".parse().expect("`parse()` succeeds"),
        }
        .encode();
        store
            .write_all(std::slice::from_ref(&encoded))
            .expect("`write_all(std::slice::from_ref(&encoded))` succeeds");
        RevisionId::from(encoded.id())
    };
    let revisions = STATEMENTS / CHECKS.len();
    let mut statements = Vec::new();
    for version in 0..revisions {
        let revision = revision(&store, version, version, version % 7);
        statements.extend(CHECKS.map(|(kind, paths)| {
            Statement {
                timestamp: origin_shared::Timestamp(0),
                subject: RecordId::Revision(revision),
                kind: Kind::new(kind).expect("`Kind::new(kind)` succeeds"),
                verdict: Some(Verdict::Pass),
                issuer: "node:ci-1".parse().expect("`parse()` succeeds"),
                inputs: Some(inputs(paths, kind)),
                payload: None,
                supersedes: None,
                promoted_from: None,
            }
            .encode()
        }));
    }
    store
        .write_all(&statements)
        .expect("`write_all(&statements)` succeeds");
    let target = revision(&store, revisions, 1000, 3);
    (dir, store, target)
}

/// Benchmarks searching 20k statements for those to promote to a
/// revision, with every digest already cached: the cost of every search
/// after the first.
#[divan::bench(sample_count = 20)]
fn promotions_cached(bencher: Bencher<'_, '_>) {
    let (_dir, store, target) = promotion_store();
    let issuer: Principal = "node:queue".parse().expect("`parse()` succeeds");
    let mut annotations = Annotations::open(&store).expect("`Annotations::open(&store)` succeeds");
    assert_eq!(
        annotations
            .promotions(RecordId::Revision(target), &issuer, |_| Ok(true))
            .expect("the promotions are read")
            .len(),
        9
    );
    let index = Index::open(&store).expect("`Index::open(&store)` succeeds");
    bencher
        .counter(ItemsCount::new(STATEMENTS))
        .with_inputs(|| Annotations::new(&store, index.clone()))
        .bench_local_refs(|annotations| {
            annotations
                .promotions(RecordId::Revision(target), &issuer, |_| Ok(true))
                .expect("the promotions are read")
        });
}

/// Benchmarks the first search, which computes the digest of each of the
/// 20k statements from its subject's trees and stores it in the index.
#[divan::bench(sample_count = 10, sample_size = 1)]
fn promotions_uncached(bencher: Bencher<'_, '_>) {
    let (dir, store, target) = promotion_store();
    let issuer: Principal = "node:queue".parse().expect("`parse()` succeeds");
    let log = dir.path().join(".origin/index/log");
    bencher
        .counter(ItemsCount::new(STATEMENTS))
        .with_inputs(|| {
            fs::remove_file(&log).expect("`fs::remove_file(&log)` succeeds");
            Annotations::open(&store).expect("`Annotations::open(&store)` succeeds")
        })
        .bench_local_refs(|annotations| {
            annotations
                .promotions(RecordId::Revision(target), &issuer, |_| Ok(true))
                .expect("the promotions are read")
        });
}
