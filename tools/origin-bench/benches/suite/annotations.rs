//! Benchmarks statements: the input digest of a large snapshot, and the
//! promotion search over many statements, with and without their digests
//! cached in the index.

use std::fs;

use origin_bench::{Bench, suite};
use origin_shared::{
    Base, Digest, Inputs, Record, RecordId, RepoPath, Statement, TargetName, Tree,
};
use origin_src::annotations::Annotations;
use origin_src::fixture::FixtureTree;
use origin_src::index::Index;
use origin_src::tree::Snapshots;

use crate::fixtures::{Change, Repository, snapshot, statement};

suite!("annotations":
    input_digest,
    input_digest_on_target,
    promotions_cached[20_000],
    promotions_uncached[20_000],
);

fn inputs(paths: &[&str], definition: &str) -> Inputs {
    let path = |path: &&str| RepoPath::new(path).expect("the path is valid");
    Inputs {
        paths: paths.iter().map(path).collect(),
        target_paths: Vec::new(),
        definition: Digest::of(definition.as_bytes()),
        toolchain: Digest::of(b"rustc 1.99.0"),
        external: false,
    }
}

/// Creates a repository whose `main` holds the 20,000-file fixture and a
/// `checks.toml`. Also returns the inputs the digests are of: two
/// directories, a file and a missing path.
fn digest_repository() -> (Repository, Inputs) {
    let repository = Repository::new();
    let tree = snapshot(repository.store(), FixtureTree::LARGE);
    let checks = b"[checks.test]\ncommand = \"true\"\n";
    repository.land_snapshot(repository.edit(tree, "checks.toml", checks));
    let inputs = inputs(
        &["dir0", "dir5/sub3", "dir12/sub7/file7820.rs", "missing"],
        "cargo test",
    );
    (repository, inputs)
}

/// Computes the input digest of a snapshot. Each run reads the trees again.
fn input_digest(bench: &mut Bench<'_>) {
    let (repository, inputs) = digest_repository();
    let store = repository.store();
    let trees = store
        .input_trees(RecordId::Snapshot(repository.state(&TargetName::MAIN)))
        .expect("the trees are found")
        .expect("the snapshot has trees");
    bench.run(|| {
        Snapshots::new(store)
            .input_digest(&mut trees.clone(), &inputs)
            .expect("the digest is computed")
            .expect("the inputs have a digest")
    });
}

/// Computes the input digest of a revision three deep in a stack on the tip
/// of `main`, which also reads `checks.toml` from the target. Each run reads
/// the revision, the stack down to the tip, the target's state and the trees
/// again.
fn input_digest_on_target(bench: &mut Bench<'_>) {
    let (repository, inputs) = digest_repository();
    let inputs = Inputs {
        target_paths: vec![RepoPath::new("checks.toml").expect("the path is valid")],
        ..inputs
    };
    let state = repository.state(&TargetName::MAIN);
    let mut base = Base::Acceptance(repository.tip(&TargetName::MAIN));
    for _ in 0..3 {
        base = Base::Revision(repository.put(base, state).revision);
    }
    let store = repository.store();
    bench.run(|| {
        let mut trees = store
            .input_trees(base.into())
            .expect("the trees are found")
            .expect("the revision has trees");
        Snapshots::new(store)
            .input_digest(&mut trees, &inputs)
            .expect("the digest is computed")
            .expect("the inputs have a digest")
    });
}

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

/// Puts a change of a small crate, with version `version` of its sources and
/// version `docs` of its documentation.
fn put_crate(repository: &Repository, version: u32, docs: u32) -> Change {
    let files = [
        ("src/lib.rs", format!("fn v{version}() {{}}")),
        ("tests/a.rs", format!("#[test] fn t{}() {{}}", version / 2)),
        ("benches/a.rs", "fn bench() {}".to_owned()),
        ("docs/guide.md", format!("# Guide {docs}")),
        ("Cargo.toml", "[package]".to_owned()),
        ("README.md", "# Readme".to_owned()),
    ];
    let empty = Tree::default().encode();
    let root = empty.id().into();
    repository
        .store()
        .write_all(&[empty])
        .expect("the empty tree is written");
    let tree = files.iter().fold(root, |tree, (path, content)| {
        repository.edit(tree, path, content.as_bytes())
    });
    let base = Base::Acceptance(repository.tip(&TargetName::MAIN));
    repository.put(base, tree)
}

/// Creates a repository with `count` statements: one revision per version of
/// a small crate, each of its own change and with a passing result of every
/// check. Returns it with one more revision, whose sources match one of the
/// others.
fn promotion_repository(count: u32) -> (Repository, RecordId) {
    let repository = Repository::new();
    let revisions = count / 10;
    let mut statements = Vec::new();
    for version in 0..revisions {
        let change = put_crate(&repository, version, version % 7);
        statements.extend(CHECKS.map(|(kind, paths)| {
            Statement {
                inputs: Some(inputs(paths, kind)),
                ..statement(change.revision, kind)
            }
            .encode()
        }));
    }
    repository
        .store()
        .write_all(&statements)
        .expect("the statements are written");
    let target = put_crate(&repository, revisions / 2, 3).revision;
    (repository, RecordId::Revision(target))
}

/// Measures searching for the statements to promote to a revision.
fn search(
    bench: &mut Bench<'_>,
    repository: &Repository,
    target: RecordId,
    open: impl Fn() -> Index,
) {
    let issuer = "node:queue".parse().expect("the issuer is valid");
    bench.run_with(
        || Annotations::new(repository.store(), open()),
        |annotations| {
            let promotions = annotations
                .promotions(target, &issuer, |_| Ok(true))
                .expect("the promotions are found");
            assert_eq!(promotions.len(), CHECKS.len() - 1);
        },
    );
}

/// Searches `count` statements for those to promote to a revision with every
/// digest already cached: the cost of every search after the first.
fn promotions_cached(bench: &mut Bench<'_>, count: u32) {
    let (repository, target) = promotion_repository(count);
    let mut annotations = Annotations::open(repository.store()).expect("the annotations open");
    let issuer = "node:queue".parse().expect("the issuer is valid");
    annotations
        .promotions(target, &issuer, |_| Ok(true))
        .expect("the promotions are found");
    let index = annotations.into_index();
    search(bench.items(count), &repository, target, || index.clone());
}

/// Searches them for the first time, which computes the digest of each
/// statement from its subject's trees and stores it in the index.
fn promotions_uncached(bench: &mut Bench<'_>, count: u32) {
    let (repository, target) = promotion_repository(count);
    let log = repository.store().root().join("index/log");
    search(bench.items(count), &repository, target, || {
        fs::remove_file(&log).expect("the index is removed");
        Index::open(repository.store()).expect("the index is rebuilt")
    });
}
