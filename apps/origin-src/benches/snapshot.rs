//! Benchmarks for snapshotting a working copy, which every command that
//! reads the working copy does. Objects are written durably, as the commands
//! write them.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use divan::Bencher;
use divan::counter::ItemsCount;
use origin_os::Native;
use origin_shared::Base;
use origin_shared::access::{Level, PathAccess};
use origin_src::config::{Tokens, UserConfig};
use origin_src::fixture::FixtureTree;
use origin_src::oplog::Actor;
use origin_src::store::Store;
use origin_src::workspace::Workspace;
use origin_src::worktree::{StatCache, Worktree};

fn main() {
    divan::main();
}

const TREE: FixtureTree = FixtureTree {
    files: 5_000,
    ..FixtureTree::LARGE
};

/// An empty store in `dir`.
fn store(dir: &tempfile::TempDir) -> Store {
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    store
}

/// Returns `cache` as if its files had last changed long before its scan, as
/// in a working copy that isn't being edited. Otherwise every file written by
/// the benchmark's setup would be hashed again.
fn settled(cache: Option<StatCache>) -> StatCache {
    StatCache {
        scanned_at: i64::MAX,
        ..cache.expect("the scan makes a cache")
    }
}

/// A fixture working copy with a store inside it.
fn working_copy() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    TREE.write(dir.path())
        .expect("`write(dir.path())` succeeds");
    let store = store(&dir);
    (dir, store)
}

/// Listing the changed paths of a working copy with 100 unrecorded edits,
/// through the `origin-workspace` library.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn library_changed_paths(bencher: Bencher<'_, '_>) {
    let config = tempfile::tempdir().expect("a temporary directory is created");
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    TREE.write(dir.path()).expect("the files are written");
    let user = "bench".parse().expect("the name is valid");
    let config = UserConfig::new(config.path().to_owned(), user);
    Workspace::init(dir.path(), config, &Actor::new("init"))
        .expect("the repository is created")
        .record_draft()
        .expect("the files are recorded");
    TREE.edit(dir.path(), 100, 1).expect("the files are edited");
    let workspace = origin_workspace::Workspace::discover(dir.path(), &Tokens::default())
        .expect("the working copy opens");
    let recorded = Base::Revision(workspace.revision());
    bencher
        .counter(ItemsCount::new(TREE.files))
        .bench_local(|| {
            workspace
                .changed_paths(recorded)
                .expect("the paths are compared")
        });
}

/// The first snapshot: every file is read, hashed, compressed, and written.
#[divan::bench(sample_count = 10, sample_size = 1)]
fn cold(bencher: Bencher<'_, '_>) {
    let (dir, _) = working_copy();
    bencher
        .counter(ItemsCount::new(TREE.files))
        .with_inputs(|| {
            let objects = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
            let store = store(&objects);
            (objects, store)
        })
        .bench_local_refs(|(_, store)| {
            Worktree::new(dir.path(), store)
                .snapshot(&StatCache::default())
                .expect("`snapshot(&StatCache::default())` succeeds")
        });
}

/// An unchanged tree, with and without 20,000 ignored build artifacts.
#[divan::bench(args = [false, true], sample_count = 20, sample_size = 1)]
fn unchanged(bencher: Bencher<'_, '_>, build_output: bool) {
    let (dir, store) = working_copy();
    if build_output {
        fs::write(dir.path().join(".gitignore"), "target/\n*.log\n.env\n")
            .expect("the ignore file is written");
    }
    let worktree = Worktree::new(dir.path(), &store);
    let (base, cache) = worktree
        .snapshot(&StatCache::default())
        .expect("`snapshot(&StatCache::default())` succeeds");
    let cache = settled(cache);
    if build_output {
        FixtureTree::LARGE
            .write(&dir.path().join("target"))
            .expect("the build output is written");
    }
    bencher
        .counter(ItemsCount::new(TREE.files))
        .bench_local(|| {
            worktree
                .snapshot_from(Some(base), &cache)
                .expect("the working copy is snapshotted")
        });
}

/// An unchanged tree in a clone whose path rules withhold one directory, which
/// isn't on disk.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn unchanged_with_path_rules(bencher: Bencher<'_, '_>) {
    let (dir, store) = working_copy();
    let withheld = "dir3";
    fs::remove_dir_all(dir.path().join(withheld)).expect("the directory is removed");
    let rule = (withheld.parse().expect("the path is valid"), Level::None);
    let store = store.with_withheld(PathAccess::new(Level::Read, [rule]));
    let worktree = Worktree::new(dir.path(), &store);
    let (base, cache) = worktree
        .snapshot(&StatCache::default())
        .expect("the working copy is snapshotted");
    let cache = settled(cache);
    bencher.bench_local(|| {
        worktree
            .snapshot_from(Some(base), &cache)
            .expect("the working copy is snapshotted")
    });
}

/// A typical edit: 100 files changed since the last snapshot.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn edited_100(bencher: Bencher<'_, '_>) {
    let (dir, store) = working_copy();
    let worktree = Worktree::new(dir.path(), &store);
    let (_, cache) = worktree
        .snapshot(&StatCache::default())
        .expect("`snapshot(&StatCache::default())` succeeds");
    let cache = settled(cache);
    let version = AtomicU64::new(1);
    bencher
        .counter(ItemsCount::new(TREE.files))
        .with_inputs(|| {
            TREE.edit(dir.path(), 100, version.fetch_add(1, Ordering::Relaxed))
                .expect("`edit()` succeeds");
        })
        .bench_local_values(|()| {
            worktree
                .snapshot(&cache)
                .expect("`snapshot(&cache)` succeeds")
        });
}
