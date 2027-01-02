//! Benchmarks reading and writing a working copy: the snapshot that most
//! commands take, and the checkout that fills a new workspace. Objects and
//! files are written durably, as the commands write them.
//!
//! Workspaces are created in the temporary directory, so set `TMPDIR` to a
//! directory on Btrfs, XFS or APFS to measure real clones. Elsewhere,
//! `check_out_cloned` copies the files once its first clone fails.

use std::fs;

use origin_bench::{Bench, suite};
use origin_os::{Native, Platform};
use origin_shared::access::{Level, PathAccess};
use origin_shared::{Base, Record, Tree, TreeId};
use origin_src::config::Tokens;
use origin_src::fixture::FixtureTree;
use origin_src::store::Store;
use origin_src::worktree::{CloneSource, StatCache, Worktree};

use crate::fixtures::{TempStore, User, Without, settled};

suite!("worktree":
    first_snapshot[5_000, 20_000; 100_000],
    unchanged[5_000, 20_000; 100_000],
    unchanged_beside_build_output[5_000],
    unchanged_with_path_rules[5_000],
    edited[1, 100],
    changed_paths[5_000],
    check_out_from_store[20_000],
    check_out_copied[20_000],
    check_out_cloned[20_000],
);

/// The fixture with `files` files.
fn tree(files: u32) -> FixtureTree {
    FixtureTree {
        files: files as usize,
        ..FixtureTree::LARGE
    }
}

/// A directory of files, and a store that holds their snapshot.
struct WorkingCopy {
    dir: tempfile::TempDir,
    store: TempStore,
    snapshot: TreeId,
    /// A stat cache that vouches for every file.
    cache: StatCache,
}

impl WorkingCopy {
    fn new(tree: FixtureTree) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        tree.write(dir.path()).expect("the files are written");
        Self::of(dir)
    }

    /// Snapshots the files in `dir`.
    fn of(dir: tempfile::TempDir) -> Self {
        let store = TempStore::on(Without::SYNCS);
        let (snapshot, cache) = Worktree::new(dir.path(), &store)
            .snapshot(&StatCache::default())
            .expect("the files are snapshotted");
        Self {
            dir,
            store: store.native(),
            snapshot,
            cache: settled(cache.expect("the first snapshot makes a cache")),
        }
    }

    /// Measures snapshotting the files again.
    fn snapshot_again(&self, bench: &mut Bench<'_>, store: &Store) {
        let worktree = Worktree::new(self.dir.path(), store);
        bench.run(|| {
            worktree
                .snapshot_from(Some(self.snapshot), &self.cache)
                .expect("the files are snapshotted")
        });
    }
}

/// Takes the first snapshot of `files` files: each is read, hashed,
/// compressed and written.
fn first_snapshot(bench: &mut Bench<'_>, files: u32) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    tree(files)
        .write(dir.path())
        .expect("the files are written");
    bench.items(files).run_with(TempStore::new, |store| {
        Worktree::new(dir.path(), store)
            .snapshot(&StatCache::default())
            .expect("the files are snapshotted")
    });
}

/// Snapshots `files` files of which none changed.
fn unchanged(bench: &mut Bench<'_>, files: u32) {
    let copy = WorkingCopy::new(tree(files));
    copy.snapshot_again(bench.items(files), &copy.store);
}

/// Snapshots `files` unchanged files beside 20,000 ignored build artifacts.
fn unchanged_beside_build_output(bench: &mut Bench<'_>, files: u32) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    tree(files)
        .write(dir.path())
        .expect("the files are written");
    fs::write(dir.path().join(".gitignore"), "target/\n*.log\n.env\n")
        .expect("the ignore file is written");
    let copy = WorkingCopy::of(dir);
    FixtureTree::LARGE
        .write(&copy.dir.path().join("target"))
        .expect("the build output is written");
    copy.snapshot_again(bench.items(files), &copy.store);
}

/// Snapshots `files` unchanged files in a clone whose path rules withhold one
/// directory, which isn't on disk.
fn unchanged_with_path_rules(bench: &mut Bench<'_>, files: u32) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    tree(files)
        .write(dir.path())
        .expect("the files are written");
    let withheld = "dir3";
    fs::remove_dir_all(dir.path().join(withheld)).expect("the directory is removed");
    let copy = WorkingCopy::of(dir);
    let rule = (withheld.parse().expect("the path is valid"), Level::None);
    let store = Store::new(copy.store.root().to_owned(), Native::default())
        .with_withheld(PathAccess::new(Level::Read, [rule]));
    copy.snapshot_again(bench.items(files), &store);
}

/// Snapshots 5,000 files of which `count` changed since the last snapshot.
fn edited(bench: &mut Bench<'_>, count: u32) {
    let tree = tree(5_000);
    let copy = WorkingCopy::new(tree);
    let worktree = Worktree::new(copy.dir.path(), &copy.store);
    let mut version = 0;
    bench.items(count).run_with(
        || {
            version += 1;
            tree.edit(copy.dir.path(), count as usize, version)
                .expect("the files are edited");
        },
        |()| {
            worktree
                .snapshot_from(Some(copy.snapshot), &copy.cache)
                .expect("the files are snapshotted")
        },
    );
}

/// Lists the changed paths of a working copy of `files` files with 100
/// unrecorded edits, through the `origin-workspace` library.
fn changed_paths(bench: &mut Bench<'_>, files: u32) {
    let user = User::new();
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let tree = tree(files);
    user.origin(dir.path(), &["init"]);
    tree.write(dir.path()).expect("the files are written");
    user.origin(dir.path(), &["record"]);
    User::settle(dir.path());
    tree.edit(dir.path(), 100, 1).expect("the files are edited");
    let workspace = origin_workspace::Workspace::discover(dir.path(), &Tokens::default())
        .expect("the working copy opens");
    let recorded = Base::Revision(workspace.revision());
    bench.items(files).run(|| {
        workspace
            .changed_paths(recorded)
            .expect("the paths are compared")
    });
}

/// Measures checking `files` files out into an empty directory with
/// `platform`, taking them from another working copy if `from_files`.
fn check_out(bench: &mut Bench<'_>, files: u32, platform: impl Platform, from_files: bool) {
    let copy = WorkingCopy::new(tree(files));
    let empty = Tree::default().encode();
    let root = empty.id().into();
    copy.store
        .write_all(&[empty])
        .expect("the empty tree is written");
    let changes = copy
        .store
        .diff(root, copy.snapshot)
        .expect("the trees are compared");
    let store = Store::new(copy.store.root().to_owned(), platform);
    let sources = || {
        let source = CloneSource::new(copy.dir.path().to_owned(), copy.cache.clone());
        from_files.then_some(source).into_iter().collect::<Vec<_>>()
    };
    bench.items(files).run_with(
        || {
            let workspace = tempfile::tempdir().expect("a temporary directory is created");
            (workspace, sources())
        },
        |(workspace, sources)| {
            Worktree::new(workspace.path(), &store)
                .checkout(&changes, sources, None)
                .expect("the files are checked out");
        },
    );
}

/// Checks files out by reading each from the store, decompressing and
/// verifying it, and writing it.
fn check_out_from_store(bench: &mut Bench<'_>, files: u32) {
    check_out(bench, files, Native::default(), false);
}

/// Checks files out by copying each from another working copy.
fn check_out_copied(bench: &mut Bench<'_>, files: u32) {
    check_out(bench, files, Without::CLONES, true);
}

/// Checks files out by cloning each from another working copy, where the file
/// system supports it.
fn check_out_cloned(bench: &mut Bench<'_>, files: u32) {
    check_out(bench, files, Native::default(), true);
}
