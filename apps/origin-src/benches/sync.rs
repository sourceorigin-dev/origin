//! Benchmarks sync over HTTP on localhost, through the SDK, on a 20k-file
//! tree. It measures fetching the snapshot a clone needs, fetching a
//! snapshot with 100 files changed since one the client has, and pushing a
//! revision with 100 files edited. It also measures a fetch that brings
//! nothing from a repository with a long history, with and without the
//! remote's event cursor from the last fetch, and fetching the chains a clone
//! needs from one that landed many changes. Each benchmark includes the
//! server's work and the client's durable writes, so run it on a real disk.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use divan::Bencher;
use origin_os::Native;
use origin_shared::api::LandRequest;
use origin_shared::landing::{Landing, Proposal};
use origin_shared::pack::Pack;
use origin_shared::{
    Base, ChangeId, EncodedObject, EntryKind, Kind, NodeKey, Principal, Record, RecordId, Revision,
    Statement, TargetName, Tree, TreeEntry, TreeId, Verdict,
};
use origin_src::auth::{Credentials, StaticTokens};
use origin_src::fixture::FixtureTree;
use origin_src::http::Api;
use origin_src::policy::Policy;
use origin_src::remote::{Remote, RemoteUrl};
use origin_src::server::{Repositories, StaticCatalog};
use origin_src::service::{Caller, Node, OriginService};
use origin_src::store::Store;
use origin_src::sync::{Cursor, Fetched, Sync};
use origin_src::worktree::{StatCache, Worktree};
use tokio::runtime::Runtime;

fn main() {
    divan::main();
}

const TREE: FixtureTree = FixtureTree::LARGE;

/// How many files each edit changes.
const EDITS: usize = 100;

/// How many times to run the benchmarks that each need their own snapshot.
const SAMPLES: u32 = 10;

/// A server whose `main` tip holds the fixture, with snapshots of it with
/// 100 files edited, and a client that holds the tip, with snapshots of its
/// own edits.
struct Setup {
    _dirs: [tempfile::TempDir; 3],
    _server: Runtime,
    url: RemoteUrl,
    node: Node,
    /// The tip of `main`, holding the whole fixture, and its snapshot.
    tip: Base,
    snapshot: TreeId,
    /// Revisions only the server has, each with its own edits.
    theirs: Vec<RecordId>,
    client: Store,
    /// Edited snapshots that only the client has.
    ours: Vec<TreeId>,
}

static SETUP: LazyLock<Setup> = LazyLock::new(|| {
    let [files, server, client] =
        [(); 3].map(|()| tempfile::tempdir().expect("a temporary directory is created"));
    TREE.write(files.path()).expect("the tree is written");
    let node = Node::new(
        "hosted".parse().expect("the text parses"),
        NodeKey::from_bytes(&[7; 32]),
    );
    let policy = Policy::initial(
        &node.name,
        &node.key().expect("the node key is valid").public(),
        None,
    );
    let service = OriginService::create(server.path().join("demo"), node.clone(), &policy)
        .expect("the repository is created");
    let mut cache = StatCache::default();
    let mut snapshot_into = |store: &Store, version: Option<u64>| {
        if let Some(version) = version {
            TREE.edit(files.path(), EDITS, version)
                .expect("the tree is edited");
        }
        let (tree, new) = Worktree::new(files.path(), store)
            .snapshot(&cache)
            .expect("the snapshot is taken");
        cache = new.unwrap_or_default();
        tree
    };
    let snapshot = snapshot_into(service.store(), None);
    let tip = land(&service, &TargetName::MAIN, snapshot);
    let mut records = Vec::new();
    let theirs = (1..=u64::from(SAMPLES))
        .map(|version| {
            let snapshot = snapshot_into(service.store(), Some(version));
            let (description, revision) = revision(tip, snapshot);
            let id = RecordId::Revision(revision.id().into());
            records.extend([description.clone(), revision.clone()]);
            let pack = Pack {
                objects: vec![description, revision],
            };
            service
                .put_records(&Caller::Owner, pack)
                .expect("the records are stored");
            id
        })
        .collect();

    let (runtime, url) = serve(service, &node);

    let store = Store::new(client.path().join(".origin"), Native::default());
    store.init().expect("the store initializes");
    let remote =
        Remote::open(&url, node.clone(), Some("bench".to_owned())).expect("the remote opens");
    let sync = Sync::new(
        &store,
        &remote,
        "laptop".parse().expect("the text parses"),
        bench_user(),
    )
    .expect("the repositories match");
    sync.fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    sync.need(tip.into(), &[]).expect("the records are needed");
    store.write_all(&records).expect("the records are stored");
    let ours = (1..=u64::from(SAMPLES))
        .map(|version| snapshot_into(&store, Some(1_000 + version)))
        .collect();
    Setup {
        _dirs: [files, server, client],
        _server: runtime,
        url,
        node,
        tip,
        snapshot,
        theirs,
        client: store,
        ours,
    }
});

/// Serves `service` over HTTP on localhost as `demo`, on its own runtime.
/// The token `bench` signs in as `user:bench`.
fn serve(service: OriginService, node: &Node) -> (Runtime, RemoteUrl) {
    let runtime = Runtime::new().expect("the runtime starts");
    let tokens: StaticTokens =
        toml::from_str("\"user:bench\" = \"bench\"").expect("the TOML parses");
    let credentials = Credentials::new(
        node.key().expect("the node key is valid").public(),
        Box::new(tokens),
    );
    let mut catalog = StaticCatalog::default();
    catalog
        .insert("team/demo".parse().expect("the text parses"), service)
        .expect("the repository has an identity");
    let base = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the port binds");
        let address = listener.local_addr().expect("the listener has an address");
        tokio::spawn(async move {
            axum::serve(
                listener,
                Api::router(Repositories::new(catalog, credentials)),
            )
            .await
        });
        format!("http://{address}")
    });
    let url = RemoteUrl::Http {
        base,
        repo: "team/demo".parse().expect("the text parses"),
    };
    (runtime, url)
}

/// Lands a change with `snapshot` on `target` and returns the acceptance.
#[expect(clippy::panic, reason = "A benchmark fails by panicking.")]
fn land(service: &OriginService, target: &TargetName, snapshot: TreeId) -> Base {
    let store = service.store();
    let tip = store
        .head(target)
        .expect("the head is readable")
        .expect("the target has a head")
        .acceptance;
    let (description, revision) = revision(Base::Acceptance(tip), snapshot);
    let change = revision
        .decode_as::<Revision>()
        .expect("the revision decodes")
        .change;
    let pack = Pack {
        objects: vec![description, revision],
    };
    service
        .put_records(&Caller::Owner, pack)
        .expect("the records are stored");
    let request = LandRequest {
        proposal: Proposal::Change(change),
        onto: None,
    };
    let landed = service
        .land(&Caller::Owner, &request)
        .expect("the change lands");
    let [Landing::Landed { acceptance, .. }] = landed.landings[..] else {
        panic!("{landed:?}")
    };
    Base::Acceptance(acceptance.acceptance)
}

/// Creates a revision of a new change with `snapshot`, on `base`. Returns
/// the revision and its description.
fn revision(base: Base, snapshot: TreeId) -> (EncodedObject, EncodedObject) {
    let description = EncodedObject::attachment(b"bench");
    let revision = Revision {
        timestamp: origin_shared::Timestamp(0),
        work: origin_shared::object::work::Work::Snapshot,
        change: ChangeId::random().expect("the system has randomness"),
        predecessors: Vec::new(),
        base,
        deps: Vec::new(),
        snapshot,
        description: description.id().into(),
        author: "user:bench".parse().expect("the text parses"),
    }
    .encode();
    (description, revision)
}

impl Setup {
    fn remote(&self) -> Remote {
        Remote::open(&self.url, self.node.clone(), Some("bench".to_owned()))
            .expect("the remote opens")
    }
}

/// Returns an empty repository, as a clone starts with.
fn empty_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("the store initializes");
    (dir, store)
}

/// The user the benchmarks push as.
fn bench_user() -> Principal {
    "user:bench".parse().expect("the text parses")
}

/// Fetches every file of the snapshot into an empty repository, as a clone
/// does.
#[divan::bench(sample_count = 10)]
fn clone_snapshot(bencher: Bencher<'_, '_>) {
    let setup = &*SETUP;
    let remote = setup.remote();
    bencher
        .with_inputs(|| {
            let (dir, store) = empty_store();
            let Base::Acceptance(tip) = setup.tip else {
                unreachable!("the tip is an acceptance")
            };
            store
                .write_all(&[setup
                    .client
                    .read(tip.into())
                    .expect("the records are stored")])
                .expect("the records are stored");
            (dir, store)
        })
        .bench_local_refs(|(_, store)| {
            let sync = Sync::new(
                store,
                &remote,
                "laptop".parse().expect("the text parses"),
                bench_user(),
            )
            .expect("the repositories match");
            assert!(
                sync.need(setup.tip.into(), &[])
                    .expect("the records are needed")
            );
        });
}

/// Fetches a snapshot with 100 files changed since the one the client has.
#[divan::bench(sample_count = SAMPLES)]
fn fetch_100_edited(bencher: Bencher<'_, '_>) {
    let setup = &*SETUP;
    let remote = setup.remote();
    let sync = Sync::new(
        &setup.client,
        &remote,
        "laptop".parse().expect("the text parses"),
        bench_user(),
    )
    .expect("the repositories match");
    let next = AtomicUsize::new(0);
    bencher
        .with_inputs(|| setup.theirs[next.fetch_add(1, Ordering::Relaxed) % SAMPLES as usize])
        .bench_local_values(|revision| {
            sync.need(revision, &[setup.snapshot])
                .expect("the records are needed");
        });
}

/// Pushes a new change with 100 files edited on `main`'s tip: its revision,
/// and the trees and blobs it changed.
#[divan::bench(sample_count = SAMPLES)]
fn push_100_edited(bencher: Bencher<'_, '_>) {
    let setup = &*SETUP;
    let remote = setup.remote();
    let sync = Sync::new(
        &setup.client,
        &remote,
        "laptop".parse().expect("the text parses"),
        bench_user(),
    )
    .expect("the repositories match");
    let next = AtomicUsize::new(0);
    bencher
        .with_inputs(|| {
            let snapshot = setup.ours[next.fetch_add(1, Ordering::Relaxed) % SAMPLES as usize];
            let (description, revision) = revision(setup.tip, snapshot);
            let change = revision
                .decode_as::<Revision>()
                .expect("the revision decodes")
                .change;
            setup
                .client
                .write_all(&[description, revision])
                .expect("the records are stored");
            change
        })
        .bench_local_values(|change| {
            let pushed = sync.push(&[change]).expect("the push is accepted");
            assert_eq!(pushed.revisions, 1);
        });
}

/// How many changes the long history has, for the fetch that brings
/// nothing.
const HISTORY: u32 = 10_000;

/// A server whose repository has [`HISTORY`] changes, each with a revision
/// and a statement, and a client that fetched them all and kept the remote's
/// event cursor from then.
struct History {
    _dirs: [tempfile::TempDir; 2],
    _server: Runtime,
    client: Store,
    remote: Remote,
    cursor: Cursor,
}

static HISTORY_SETUP: LazyLock<History> = LazyLock::new(|| {
    let [server, client] =
        [(); 2].map(|()| tempfile::tempdir().expect("a temporary directory is created"));
    let node = Node::new(
        "hosted".parse().expect("the text parses"),
        NodeKey::from_bytes(&[7; 32]),
    );
    let policy = Policy::initial(
        &node.name,
        &node.key().expect("the node key is valid").public(),
        None,
    );
    let service = OriginService::create(server.path().join("demo"), node.clone(), &policy)
        .expect("the repository is created");
    let tip = service
        .store()
        .head(&TargetName::MAIN)
        .expect("the head is readable")
        .expect("the target has a head");
    let state = service
        .store()
        .get(tip.acceptance)
        .expect("the record is stored")
        .body()
        .state;
    let description = EncodedObject::attachment(b"bench");
    let mut objects = vec![description.clone()];
    let mut changes = Vec::new();
    for change in 0..HISTORY {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&change.to_le_bytes());
        let change = ChangeId::from_bytes(bytes);
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change,
            predecessors: Vec::new(),
            base: Base::Acceptance(tip.acceptance),
            deps: Vec::new(),
            snapshot: state,
            description: description.id().into(),
            author: bench_user(),
        }
        .encode();
        let statement = Statement {
            timestamp: origin_shared::Timestamp(0),
            subject: RecordId::Revision(revision.id().into()),
            kind: Kind::new("ci.test").expect("the name is valid"),
            verdict: Some(Verdict::Pass),
            issuer: bench_user(),
            inputs: None,
            payload: None,
            supersedes: None,
            promoted_from: None,
        }
        .encode();
        objects.extend([revision, statement]);
        changes.push(change);
    }
    service
        .put_records(&Caller::Owner, Pack { objects })
        .expect("the records are stored");
    let (runtime, url) = serve(service, &node);

    let store = Store::new(client.path().join(".origin"), Native::default());
    store.init().expect("the store initializes");
    let remote = Remote::open(&url, node, Some("bench".to_owned())).expect("the remote opens");
    let sync = Sync::new(
        &store,
        &remote,
        "laptop".parse().expect("the text parses"),
        bench_user(),
    )
    .expect("the repositories match");
    let fetch = sync
        .fetch(&[TargetName::MAIN], &changes, None)
        .expect("the remote answers");
    assert_eq!(fetch.fetched.revisions, HISTORY as usize);
    let cursor = fetch.cursor;
    History {
        _dirs: [server, client],
        _server: runtime,
        client: store,
        remote,
        cursor,
    }
});

/// Runs a fetch that brings nothing from a remote with a long history,
/// using the remote's event cursor from the last fetch. It costs the same
/// however long the history is.
#[divan::bench(sample_count = 20)]
fn fetch_unchanged(bencher: Bencher<'_, '_>) {
    let history = &*HISTORY_SETUP;
    let sync = Sync::new(
        &history.client,
        &history.remote,
        "laptop".parse().expect("the text parses"),
        bench_user(),
    )
    .expect("the repositories match");
    bencher.bench_local(|| {
        let fetch = sync
            .fetch(&[], &[], Some(&history.cursor))
            .expect("the remote answers");
        assert_eq!(fetch.fetched, Fetched::default());
    });
}

/// Runs the same fetch without a cursor, as when the cursor expired. It
/// compares every change.
#[divan::bench(sample_count = 10)]
fn fetch_unchanged_without_cursor(bencher: Bencher<'_, '_>) {
    let history = &*HISTORY_SETUP;
    let sync = Sync::new(
        &history.client,
        &history.remote,
        "laptop".parse().expect("the text parses"),
        bench_user(),
    )
    .expect("the repositories match");
    bencher.bench_local(|| {
        let fetch = sync.fetch(&[], &[], None).expect("the remote answers");
        assert_eq!(fetch.fetched, Fetched::default());
    });
}

/// How many changes the server of [`clone_chains`] landed on `main`.
const LANDED: u32 = 1_000;

/// A server whose `main` landed [`LANDED`] changes, one at a time.
struct Landed {
    _dir: tempfile::TempDir,
    _server: Runtime,
    remote: Remote,
}

static LANDED_SETUP: LazyLock<Landed> = LazyLock::new(|| {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let node = Node::new(
        "hosted".parse().expect("the text parses"),
        NodeKey::from_bytes(&[7; 32]),
    );
    let policy = Policy::initial(
        &node.name,
        &node.key().expect("the node key is valid").public(),
        None,
    );
    let service = OriginService::create(dir.path().join("demo"), node.clone(), &policy)
        .expect("the repository is created");
    let land_file = |target, name: &str, content: &[u8]| {
        let blob = EncodedObject::blob(content);
        let entry = TreeEntry {
            kind: EntryKind::File,
            id: blob.id(),
        };
        let name = name.parse().expect("the text parses");
        let tree = Tree::from_iter([(name, entry)]).encode();
        service
            .store()
            .write_all(&[blob, tree.clone()])
            .expect("the snapshot is written");
        land(&service, &target, tree.id().into());
    };
    land_file(
        TargetName::POLICY,
        "policy.toml",
        format!("{policy}\n").as_bytes(),
    );
    for landing in 0..LANDED {
        land_file(TargetName::MAIN, "file", &landing.to_le_bytes());
    }
    let (runtime, url) = serve(service, &node);
    Landed {
        _dir: dir,
        _server: runtime,
        remote: Remote::open(&url, node, Some("bench".to_owned())).expect("the remote opens"),
    }
});

/// Fetches the chains of `policy` and `main` into an empty repository, as a
/// clone does, from a remote whose `policy` advanced once and whose `main`
/// landed [`LANDED`] changes.
#[divan::bench(sample_count = 10)]
fn clone_chains(bencher: Bencher<'_, '_>) {
    let landed = &*LANDED_SETUP;
    bencher
        .with_inputs(empty_store)
        .bench_local_refs(|(_, store)| {
            let sync = Sync::new(
                store,
                &landed.remote,
                "laptop".parse().expect("the text parses"),
                bench_user(),
            )
            .expect("the repositories match");
            sync.fetch_chains(&[TargetName::MAIN])
                .expect("the chains are fetched");
        });
}
