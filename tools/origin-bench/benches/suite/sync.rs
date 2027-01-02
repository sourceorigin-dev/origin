//! Benchmarks sync over HTTP on localhost: fetching the snapshot a clone
//! needs, fetching and pushing edits of it, a fetch that brings nothing from
//! a repository with a long history, and fetching the chains a clone needs.
//! Each includes the server's work and the client's durable writes.

use origin_bench::{Bench, FixtureTree, suite};
use origin_shared::{Base, Record, RecordId, TargetName, TreeId};
use origin_src::remote::Remote;
use origin_src::service::Caller;
use origin_src::store::Store;
use origin_src::sync::{Cursor, Fetched, Sync};

use crate::fixtures::{Repository, Served, TempStore, User, snapshot, statement};

suite!("sync":
    clone_snapshot[20_000; 100_000],
    fetch_edited[1, 100],
    push_edited[1, 100],
    fetch_unchanged[10_000; 100_000],
    fetch_unchanged_without_cursor[10_000; 100_000],
    clone_chains[100; 1_000],
);

/// Returns the sync of the user `bench`'s `store` with `remote`.
fn sync<'a>(store: &'a Store, remote: &'a Remote) -> Sync<'a> {
    Sync::new(
        store,
        remote,
        "laptop".parse().expect("the name is valid"),
        "user:bench".parse().expect("the name is valid"),
    )
    .expect("the repositories match")
}

/// The tip of `main`.
fn tip(repository: &Repository) -> Base {
    Base::Acceptance(repository.tip(&TargetName::MAIN))
}

/// Serves a repository whose `main` holds `files` files.
fn serve_files(files: u32) -> Served {
    let repository = Repository::new();
    let tree = FixtureTree {
        files: files as usize,
        ..FixtureTree::LARGE
    };
    repository.land_snapshot(snapshot(repository.store(), tree));
    Served::new(repository)
}

/// Returns a store that holds the chains and the tip of `main` of `remote`,
/// as a clone does.
fn clone(served: &Served, remote: &Remote) -> TempStore {
    let store = TempStore::new();
    let sync = sync(&store, remote);
    sync.fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    sync.need(tip(&served.repository).into(), &[])
        .expect("the tip is fetched");
    store
}

/// Edits `count` files of the 20,000 in the snapshot `tree`, spread across
/// its directories, differently for each `version`.
fn edit(repository: &Repository, tree: TreeId, count: u32, version: u32) -> TreeId {
    (0..count).fold(tree, |tree, n| {
        let index = n * (20_000 / count);
        let dir = index / 20;
        let path = format!("dir{}/sub{}/file{index}.rs", dir / 32, dir % 32);
        repository.edit(tree, &path, format!("edit {version}\n").as_bytes())
    })
}

/// Fetches the snapshot of `files` files into an empty repository, as a clone
/// does.
fn clone_snapshot(bench: &mut Bench<'_>, files: u32) {
    let served = serve_files(files);
    let remote = served.remote(User::TOKEN);
    let tip: RecordId = tip(&served.repository).into();
    let record = served
        .repository
        .store()
        .read(served.repository.tip(&TargetName::MAIN).into())
        .expect("the tip is read");
    bench.items(files).run_with(
        || {
            let store = TempStore::new();
            store
                .write_all(std::slice::from_ref(&record))
                .expect("the tip is written");
            store
        },
        |store| {
            let fetched = sync(store, &remote).need(tip, &[]);
            assert!(fetched.expect("the snapshot is fetched"));
        },
    );
}

/// Fetches a snapshot with `count` files of 20,000 changed since the one the
/// client has.
fn fetch_edited(bench: &mut Bench<'_>, count: u32) {
    let served = serve_files(20_000);
    let remote = served.remote(User::TOKEN);
    let client = clone(&served, &remote);
    let repository = &served.repository;
    let main = repository.state(&TargetName::MAIN);
    let mut version = 0;
    bench.items(count).run_with(
        || {
            version += 1;
            let change = repository.put(tip(repository), edit(repository, main, count, version));
            let revision = repository.store().read(change.revision.into());
            client
                .write_all(&[revision.expect("the revision is read")])
                .expect("the revision is written");
            RecordId::Revision(change.revision)
        },
        |revision| {
            let fetched = sync(&client, &remote).need(*revision, &[main]);
            assert!(fetched.expect("the snapshot is fetched"));
        },
    );
}

/// Pushes a new change with `count` files of 20,000 edited on `main`'s tip:
/// its revision, and the trees and blobs it changed.
fn push_edited(bench: &mut Bench<'_>, count: u32) {
    let served = serve_files(20_000);
    let remote = served.remote(User::TOKEN);
    let client = clone(&served, &remote);
    let client = served.repository.clone_in(client);
    let tip = tip(&served.repository);
    let main = served.repository.state(&TargetName::MAIN);
    let mut version = 0;
    bench.items(count).run_with(
        || {
            version += 1;
            client.put(tip, edit(&client, main, count, version))
        },
        |change| {
            let pushed = sync(client.store(), &remote)
                .push(&[change.id])
                .expect("the push is accepted");
            assert_eq!(pushed.revisions, 1);
        },
    );
}

/// A server whose repository has many changes, each with a revision and a
/// statement, and a client that fetched them all and kept the remote's event
/// cursor from then.
struct History {
    _served: Served,
    remote: Remote,
    client: TempStore,
    cursor: Cursor,
}

impl History {
    fn new(changes: u32) -> Self {
        let repository = Repository::new();
        let state = repository.state(&TargetName::MAIN);
        let changes = repository.put_all(tip(&repository), state, changes);
        let statements: Vec<_> = changes
            .iter()
            .map(|change| statement(change.revision, "ci.test").encode())
            .collect();
        repository
            .without_syncs()
            .write_all(&statements)
            .expect("the statements are written");
        let served = Served::new(repository);
        let remote = served.remote(User::TOKEN);
        let client = TempStore::new();
        let ids: Vec<_> = changes.iter().map(|change| change.id).collect();
        let fetch = sync(&client, &remote)
            .fetch(&[TargetName::MAIN], &ids, None)
            .expect("the changes are fetched");
        assert_eq!(fetch.fetched.revisions, ids.len());
        Self {
            _served: served,
            remote,
            client,
            cursor: fetch.cursor,
        }
    }

    /// Measures a fetch that brings nothing, from `cursor`.
    fn fetch(&self, bench: &mut Bench<'_>, cursor: Option<&Cursor>) {
        let sync = sync(&self.client, &self.remote);
        bench.run(|| {
            let fetch = sync.fetch(&[], &[], cursor).expect("the remote answers");
            assert_eq!(fetch.fetched, Fetched::default());
        });
    }
}

/// Fetches nothing from a remote with `changes` changes, using the remote's
/// event cursor from the last fetch. It costs the same however many changes
/// there are.
fn fetch_unchanged(bench: &mut Bench<'_>, changes: u32) {
    let history = History::new(changes);
    history.fetch(bench, Some(&history.cursor));
}

/// Fetches nothing without a cursor, as when the cursor expired. It compares
/// every change.
fn fetch_unchanged_without_cursor(bench: &mut Bench<'_>, changes: u32) {
    History::new(changes).fetch(bench, None);
}

/// Fetches the chains of `policy` and `main` into an empty repository, as a
/// clone does, from a remote whose `policy` advanced once and whose `main`
/// landed `count` changes. It costs the same however many there are, as a
/// clone fetches only the tip of `main`.
fn clone_chains(bench: &mut Bench<'_>, count: u32) {
    let repository = Repository::new();
    let policy = repository.state(&TargetName::POLICY);
    let edited = repository.edit(policy, "README.md", b"Who may land what.\n");
    let base = Base::Acceptance(repository.tip(&TargetName::POLICY));
    repository.land(&Caller::Owner, repository.put(base, edited));
    for n in 0..count {
        let state = repository.state(&TargetName::MAIN);
        repository.land_snapshot(repository.edit(state, "file", &n.to_le_bytes()));
    }
    let served = Served::new(repository);
    let remote = served.remote(User::TOKEN);
    bench.run_with(TempStore::new, |store| {
        sync(store, &remote)
            .fetch_chains(&[TargetName::MAIN])
            .expect("the chains are fetched");
    });
}
