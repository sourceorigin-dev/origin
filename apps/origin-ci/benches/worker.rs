//! Benchmarks the worker's overhead per check, for a check whose command
//! is `true`, on a server over HTTP on localhost. Measures three cases:
//! from a `check.requested` event to the statement issued, which lands the
//! change; a check alone, of a revision no landing waits for, up to the
//! statement issued; and a check its result already covers. The command's
//! own runtime is measured on its own, and the overhead is the difference.
//! Run on a real disk: syncs are much of the cost of a put and a landing.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;

use divan::Bencher;
use origin_ci::runner::{Outcome, Runner};
use origin_ci::state::State;
use origin_ci::worker::Worker;
use origin_shared::api::{At, LandRequest};
use origin_shared::landing::{Landing, Proposal};
use origin_shared::pack::Pack;
use origin_shared::{
    AttachmentId, Base, ChangeId, EncodedObject, EntryKind, EntryName, Kind, NodeKey, Period,
    Principal, Record, RecordId, Revision, RevisionId, TargetName, Tree, TreeEntry,
};
use origin_src::auth::{Credentials, StaticTokens};
use origin_src::http::Api;
use origin_src::remote::{Remote, RemoteUrl};
use origin_src::server::{Repositories, StaticCatalog};
use origin_src::service::{Caller, Node, OriginService};
use tokio::runtime::Runtime;

fn main() {
    divan::main();
}

/// A server whose `main` holds the `checks.toml` defining `ci.test` and
/// requires a passing `ci.test` from `user:ci`, with a worker answering
/// it.
struct Hosted {
    _dir: tempfile::TempDir,
    /// The repository, served in-process, to land changes on.
    service: OriginService,
    _runtime: Runtime,
    worker: Worker,
    /// A separate runner, for checks no landing waits for.
    runner: Runner,
    /// How many changes have been landed.
    changes: u64,
}

impl Hosted {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("the directory is created");
        let node = Node::new(
            "hosted".parse().expect("the text parses"),
            NodeKey::from_bytes(&[7; 32]),
        );
        let policy = format!(
            "[nodes]\nhosted = \"{}\"\n[targets.policy]\nauthority = \"node:hosted\"\n\
             [targets.main]\nauthority = \"node:hosted\"\n\
             require = [{{ kind = \"ci.test\", verdict = \"pass\", issuer = \"user:ci\" }}]\n",
            node.key().expect("the key is read").public()
        );
        let root = dir.path().join("demo");
        let service = OriginService::create(root.clone(), node.clone(), &policy)
            .expect("the repository is created");

        let runtime = Runtime::new().expect("the runtime starts");
        let tokens: StaticTokens =
            toml::from_str("\"user:ci\" = \"ci\"").expect("the tokens parse");
        let credentials = Credentials::new(
            node.key().expect("the key is read").public(),
            Box::new(tokens),
        );
        let mut catalog = StaticCatalog::default();
        catalog
            .insert(
                "team/demo".parse().expect("the text parses"),
                OriginService::open(root, node.clone()).expect("the repository opens"),
            )
            .expect("the repository has an identity");
        let url = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("the port is bound");
            let address = listener.local_addr().expect("the listener has an address");
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    Api::router(Repositories::new(catalog, credentials)),
                )
                .await
            });
            format!("http://{address}/team/demo")
        });
        let url = RemoteUrl::parse(&url).expect("the url parses");
        let state = || State::new(&dir.path().join("state"), &url).expect("the state opens");
        let ci: Principal = "user:ci".parse().expect("the text parses");
        let runner = || {
            let remote =
                Remote::open(&url, node.clone(), Some("ci".to_owned())).expect("the remote opens");
            Runner::new(remote, ci.clone(), state()).expect("the runner is created")
        };
        let worker = Worker::new(runner(), &state()).expect("the worker is created");
        let runner = runner();
        let mut hosted = Self {
            _dir: dir,
            service,
            _runtime: runtime,
            runner,
            worker,
            changes: 0,
        };
        let first = RecordId::Revision(hosted.submit());
        let outcomes = hosted.runner.check(first, &At::Record(first), None);
        assert!(matches!(
            outcomes.expect("the check runs")[..],
            [Outcome::Ran { .. }]
        ));
        hosted
            .worker
            .poll(Period::from_secs(0))
            .expect("the worker polls");
        hosted
    }

    /// Lands a change of `src/lib.rs` on `main`, which waits for its
    /// `ci.test`, and returns its revision.
    fn submit(&mut self) -> RevisionId {
        let (change, revision) = self.put();
        let landed = self
            .service
            .land(
                &Caller::Owner,
                &LandRequest {
                    proposal: Proposal::Change(change),
                    onto: None,
                },
            )
            .expect("the change is put");
        assert!(matches!(landed.landings[..], [Landing::Pending(_)]));
        revision
    }

    /// Puts a revision of a new change of `src/lib.rs` on `main`.
    fn put(&mut self) -> (ChangeId, RevisionId) {
        self.changes += 1;
        let n = self.changes;
        let store = self.service.store();
        let tip = store
            .head(&TargetName::MAIN)
            .expect("main exists")
            .expect("main has a tip")
            .acceptance;
        let checks =
            EncodedObject::blob(b"[checks.test]\ncommand = \"true\"\ninputs = [\"src\"]\n");
        let lib = EncodedObject::blob(format!("fn f{n}() {{}}\n").as_bytes());
        let file = |blob: &EncodedObject| TreeEntry {
            kind: EntryKind::File,
            id: blob.id(),
        };
        let src: Tree = [(
            EntryName::new("lib.rs").expect("the name is valid"),
            file(&lib),
        )]
        .into_iter()
        .collect();
        let src = src.encode();
        let root: Tree = [
            (
                EntryName::new("checks.toml").expect("the name is valid"),
                file(&checks),
            ),
            (
                EntryName::new("src").expect("the name is valid"),
                TreeEntry {
                    kind: EntryKind::Tree,
                    id: src.id(),
                },
            ),
        ]
        .into_iter()
        .collect();
        let root = root.encode();
        let description = EncodedObject::attachment(b"");
        let mut id = [0; 16];
        id[..8].copy_from_slice(&n.to_le_bytes());
        let change = ChangeId::from_bytes(id);
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change,
            predecessors: Vec::new(),
            base: Base::Acceptance(tip),
            deps: Vec::new(),
            snapshot: root.id().into(),
            description: AttachmentId::from(description.id()),
            author: "user:bench".parse().expect("the text parses"),
        }
        .encode();
        let id = revision.id().into();
        let objects = vec![checks, lib, src, root, description, revision];
        self.service
            .put_records(&Caller::Owner, Pack { objects })
            .expect("the records are put");
        (change, id)
    }
}

/// Answers one `check.requested`: reads the event, checks the revision
/// out, runs `true`, issues the statement, and continues the
/// landing it was waiting on.
#[divan::bench(sample_size = 1, sample_count = 200)]
fn check_requested_to_statement(bencher: Bencher) {
    let hosted = RefCell::new(Hosted::new());
    bencher
        .with_inputs(|| {
            hosted.borrow_mut().submit();
        })
        .bench_local_values(|()| {
            let answers = hosted
                .borrow_mut()
                .worker
                .poll(Period::from_secs(0))
                .expect("the worker polls");
            assert!(matches!(&answers[..], [answer] if answer.result.is_ok()));
        });
}

/// Checks a revision alone: checks it out, runs `true` and issues
/// the statement.
#[divan::bench(sample_size = 1, sample_count = 200)]
fn check_to_statement(bencher: Bencher) {
    let hosted = RefCell::new(Hosted::new());
    let test = Kind::new("ci.test").expect("the kind is valid");
    bencher
        .with_inputs(|| hosted.borrow_mut().put().1)
        .bench_local_values(|revision| {
            let hosted = hosted.borrow();
            let revision = RecordId::Revision(revision);
            let outcomes = hosted
                .runner
                .check(revision, &At::Record(revision), Some(&test));
            assert!(matches!(
                outcomes.expect("the check runs")[..],
                [Outcome::Ran { .. }]
            ));
        });
}

/// Checks a revision again, which its result already covers. The snapshot
/// is kept from the first check, and no checkout is written.
#[divan::bench(sample_size = 1, sample_count = 200)]
fn covered_check(bencher: Bencher) {
    let hosted = RefCell::new(Hosted::new());
    let test = Kind::new("ci.test").expect("the kind is valid");
    let check = |revision| {
        let revision = RecordId::Revision(revision);
        let hosted = hosted.borrow();
        hosted
            .runner
            .check(revision, &At::Record(revision), Some(&test))
            .expect("the check runs")
    };
    bencher
        .with_inputs(|| {
            let revision = hosted.borrow_mut().put().1;
            assert!(matches!(check(revision)[..], [Outcome::Ran { .. }]));
            revision
        })
        .bench_local_values(|revision| {
            assert!(matches!(check(revision)[..], [Outcome::Covered { .. }]));
        });
}

/// Runs the command alone: `sh -c true`, in a directory.
#[divan::bench(sample_size = 1, sample_count = 200)]
fn command_alone(bencher: Bencher) {
    let dir: PathBuf = tempfile::tempdir()
        .expect("the directory is created")
        .keep();
    bencher.bench(|| {
        let status = Command::new("sh")
            .args(["-c", "true"])
            .current_dir(&dir)
            .status()
            .expect("the command runs");
        assert!(status.success());
    });
    let _ = std::fs::remove_dir_all(dir);
}
