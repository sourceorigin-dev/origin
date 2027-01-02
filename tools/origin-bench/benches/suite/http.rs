//! Benchmarks every endpoint of the server over HTTP on localhost, through
//! the SDK, and an event long-poll woken by a write. Each is named after its
//! endpoint's operation in `docs/openapi.json`, and one must exist for each.

use std::collections::{BTreeMap, BTreeSet};

use origin_bench::{Bench, FixtureTree, KIB, MIB, suite};
use origin_shared::api::{
    At, BrowseQuery, EventsQuery, FetchRecords, FetchSnapshot, InventoryRequest, LandRequest,
    LogQuery, NewTarget, PromoteRequest, StatementsQuery, TokenRequest,
};
use origin_shared::landing::{Landing, Proposal};
use origin_shared::pack::Pack;
use origin_shared::{
    Base, Digest, EncodedObject, Inputs, Period, Record, RecordId, RepoPath, RevisionId, Statement,
    TargetName,
};
use serde::Deserialize;

use crate::fixtures::{Repository, Served, change_id, content, records, snapshot, statement};

suite!("http":
    openapi_document,
    list_repos,
    identity,
    whoami,
    issue_token,
    put_records[1, 100, 1_000],
    fetch_records[1, 100, 1_000],
    fetch_snapshot[1_000],
    tree[20, 1_000],
    file[4 * KIB, MIB],
    inventory[1, 100],
    revisions,
    statements[10, 100],
    promote,
    targets[1, 100],
    create_target,
    log[1, 100],
    land,
    landings[1, 20],
    events[1, 1_000],
    long_poll_wakeup,
    long_poll_wakeup_behind[10, 100],
    long_poll_wakeup_from_another_process,
);

/// Returns the operation ID of each endpoint, without the `_namespaced` ones,
/// which do the same for repositories with a namespace.
pub fn operations() -> BTreeSet<String> {
    #[derive(Deserialize)]
    struct Document {
        paths: BTreeMap<String, BTreeMap<String, Operation>>,
    }
    #[derive(Deserialize)]
    struct Operation {
        #[serde(rename = "operationId")]
        id: String,
    }
    let document = include_str!("../../../../docs/openapi.json");
    let document: Document = serde_json::from_str(document).expect("the document parses");
    let methods = document.paths.into_values().flatten();
    methods
        .map(|(_, operation)| operation.id.trim_end_matches("_namespaced").to_owned())
        .collect()
}

/// Returns the server's description of its API.
fn openapi_document(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    bench.run(|| served.answer(served.client.openapi()));
}

/// Lists the one repository of a server.
fn list_repos(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    bench.run(|| served.answer(served.client.repos()));
}

/// Returns a repository's ID.
fn identity(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    bench.run(|| served.answer(served.sdk.identity()));
}

/// Returns what the caller may do.
fn whoami(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    bench.run(|| served.answer(served.sdk.whoami()));
}

/// Issues a token that may only read.
fn issue_token(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    let request = TokenRequest {
        scope: vec!["read /".parse().expect("the capability is valid")],
        ttl: Period::from_secs(3_600),
    };
    bench.run(|| served.answer(served.sdk.issue_token(&request)));
}

/// Serves a repository with one revision, and returns it, for statements to be
/// about.
fn serve() -> (Served, RevisionId) {
    let repository = Repository::new();
    let revision = records(1);
    repository
        .store()
        .write_all(&revision)
        .expect("the revision is written");
    (Served::new(repository), revision[0].id().into())
}

/// Returns a generator of packs of `count` new statements about `subject`,
/// each of its own kind, issued by the user `bench`.
fn packs(subject: RevisionId, count: u32) -> impl FnMut() -> Pack {
    let mut next = 0;
    move || {
        let numbers = next..next + count;
        next += count;
        let objects = numbers
            .map(|n| {
                let statement = Statement {
                    issuer: "user:bench".parse().expect("the issuer is valid"),
                    ..statement(subject, &format!("bench.k{n}"))
                };
                statement.encode()
            })
            .collect();
        Pack { objects }
    }
}

/// Puts `count` new statements, durably, in one request.
fn put_records(bench: &mut Bench<'_>, count: u32) {
    let (served, revision) = serve();
    bench.items(count).run_with(packs(revision, count), |pack| {
        served.answer(served.sdk.put_records(pack))
    });
}

/// Fetches `count` statements by id in one request.
fn fetch_records(bench: &mut Bench<'_>, count: u32) {
    let (served, revision) = serve();
    let pack = packs(revision, count)();
    let ids = pack.objects.iter().map(EncodedObject::id).collect();
    let request = FetchRecords { ids };
    served.answer(served.sdk.put_records(&pack));
    bench
        .items(count)
        .run(|| served.answer(served.sdk.fetch_records(&request)));
}

/// Fetches the whole snapshot of `main`, of `files` files of 4 KiB.
fn fetch_snapshot(bench: &mut Bench<'_>, files: u32) {
    let repository = Repository::new();
    let tree = FixtureTree {
        files: files as usize,
        ..FixtureTree::LARGE
    };
    repository.land_snapshot(snapshot(repository.store(), tree));
    let tip = repository.tip(&TargetName::MAIN);
    let request = FetchSnapshot::whole(RecordId::Acceptance(tip));
    let served = Served::new(repository);
    bench
        .items(files)
        .run(|| served.answer(served.sdk.fetch_snapshot(&request)));
}

/// Lists a directory of `entries` files on `main`.
fn tree(bench: &mut Bench<'_>, entries: u32) {
    let repository = Repository::new();
    let tree = FixtureTree {
        files: entries as usize,
        files_per_dir: entries as usize,
        file_size: 64,
    };
    repository.land_snapshot(snapshot(repository.store(), tree));
    let served = Served::new(repository);
    let query = BrowseQuery {
        at: At::Target(TargetName::MAIN),
        path: "dir0/sub0".parse().expect("the path is valid"),
    };
    bench.items(entries).run(|| {
        let listing = served.answer(served.sdk.tree(&query));
        assert_eq!(listing.entries.len(), entries as usize);
    });
}

/// Reads a file of `len` bytes on `main`.
fn file(bench: &mut Bench<'_>, len: u32) {
    let repository = Repository::new();
    let main = repository.state(&TargetName::MAIN);
    repository.land_snapshot(repository.edit(main, "src/lib.rs", &content(len, 0)));
    let served = Served::new(repository);
    let query = BrowseQuery {
        at: At::Target(TargetName::MAIN),
        path: "src/lib.rs".parse().expect("the path is valid"),
    };
    bench
        .bytes(len)
        .run(|| served.answer(served.sdk.file(&query)));
}

/// Serves a repository with `changes` changes, each of 5 revisions with 9
/// statements.
fn serve_changes(changes: u32) -> Served {
    let repository = Repository::new();
    repository
        .store()
        .write_all(&records(changes * 50))
        .expect("the records are written");
    Served::new(repository)
}

/// Lists the records of `count` changes, as a fetch compares them with what
/// it has.
fn inventory(bench: &mut Bench<'_>, count: u32) {
    let served = serve_changes(count);
    let request = InventoryRequest {
        changes: (0..count).map(change_id).collect(),
    };
    bench.items(count).run(|| {
        let inventory = served.answer(served.sdk.inventory(&request));
        assert!(inventory.iter().all(|change| change.statements.len() == 45));
    });
}

/// Returns the 5 revisions of a change.
fn revisions(bench: &mut Bench<'_>) {
    let served = serve_changes(1);
    bench.run(|| {
        let revisions = served.answer(served.sdk.revisions(change_id(0)));
        assert_eq!(revisions.revisions.len(), 5);
    });
}

/// Returns the `count` statements about a revision.
fn statements(bench: &mut Bench<'_>, count: u32) {
    let (served, revision) = serve();
    served.answer(served.sdk.put_records(&packs(revision, count)()));
    let query = StatementsQuery {
        subject: RecordId::Revision(revision),
    };
    bench.items(count).run(|| {
        let statements = served.answer(served.sdk.statements(&query));
        assert_eq!(statements.len(), count as usize);
    });
}

/// Promotes a result to a new revision that leaves its inputs alone.
fn promote(bench: &mut Bench<'_>) {
    let repository = Repository::new();
    let main = TargetName::MAIN;
    let base = Base::Acceptance(repository.tip(&main));
    let sources = repository.edit(repository.state(&main), "src/lib.rs", b"fn f() {}\n");
    let checked = repository.put(base, sources);
    let result = Statement {
        inputs: Some(Inputs {
            paths: vec![RepoPath::new("src").expect("the path is valid")],
            target_paths: Vec::new(),
            definition: Digest::of(b"cargo test"),
            toolchain: Digest::of(b"rustc 1.99.0"),
            external: false,
        }),
        ..statement(checked.revision, "ci.test")
    };
    repository
        .store()
        .write_all(&[result.encode()])
        .expect("the result is written");
    let served = Served::new(repository);
    let repository = &served.repository;
    bench.run_with(
        || {
            let readme = format!("# Version {}\n", repository.next_change());
            let edited = repository.edit(sources, "README.md", readme.as_bytes());
            PromoteRequest {
                subject: RecordId::Revision(repository.put(base, edited).revision),
            }
        },
        |request| assert_eq!(served.answer(served.sdk.promote(request)).len(), 1),
    );
}

/// Returns a generator of requests to create a target at the tip of `main`.
fn new_targets() -> impl FnMut() -> NewTarget {
    let mut next = 0;
    move || {
        next += 1;
        NewTarget {
            name: TargetName::new(format!("release/v{next}")).expect("the name is valid"),
            from: TargetName::MAIN,
        }
    }
}

/// Lists `policy`, `main` and `count` other targets.
fn targets(bench: &mut Bench<'_>, count: u32) {
    let served = Served::new(Repository::new());
    let mut target = new_targets();
    for _ in 0..count {
        served.answer(served.sdk.create_target(&target()));
    }
    bench.items(count).run(|| {
        let targets = served.answer(served.sdk.targets());
        assert_eq!(targets.len(), count as usize + 2);
    });
}

/// Creates a target at the tip of `main`.
fn create_target(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    bench.run_with(new_targets(), |target| {
        served.answer(served.sdk.create_target(target))
    });
}

/// Returns the last `count` acceptances of `main`, which landed 100 changes.
fn log(bench: &mut Bench<'_>, count: u32) {
    const LANDED: u32 = 100;
    let repository = Repository::new();
    let state = repository.state(&TargetName::MAIN);
    for n in 0..LANDED {
        repository.land_snapshot(repository.edit(state, "file", &n.to_le_bytes()));
    }
    let served = Served::new(repository);
    let query = LogQuery {
        target: TargetName::MAIN,
        since: u64::from(LANDED - count) + 1,
        limit: None,
    };
    bench.items(count).run(|| {
        let log = served.answer(served.sdk.log(&query));
        assert_eq!(log.len(), count as usize);
    });
}

/// Returns a request to land a new change that edits a file, made on the tip
/// of `main`.
fn proposal(repository: &Repository) -> LandRequest {
    let main = TargetName::MAIN;
    let content = repository.next_change().to_le_bytes();
    let edited = repository.edit(repository.state(&main), "file", &content);
    let change = repository.put(Base::Acceptance(repository.tip(&main)), edited);
    LandRequest {
        proposal: Proposal::Change(change.id),
        onto: None,
    }
}

/// Lands a change that edits a file, made on the tip of `main`.
fn land(bench: &mut Bench<'_>) {
    let served = Served::new(Repository::new());
    bench.run_with(
        || proposal(&served.repository),
        |request| {
            let landed = served.answer(served.sdk.land(request)).landings;
            assert!(matches!(landed[..], [Landing::Landed { .. }]), "{landed:?}");
        },
    );
}

/// Lists the `count` landings that wait for a result.
fn landings(bench: &mut Bench<'_>, count: u32) {
    let requirement =
        "require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"node:ci\" }]\n";
    let served = Served::new(Repository::with_policy(requirement));
    for _ in 0..count {
        let request = proposal(&served.repository);
        let landed = served.answer(served.sdk.land(&request)).landings;
        assert!(matches!(landed[..], [Landing::Pending(_)]), "{landed:?}");
    }
    bench.items(count).run(|| {
        let pending = served.answer(served.sdk.landings());
        assert_eq!(pending.len(), count as usize);
    });
}

/// Returns a page of the oldest `count` events, and the rest of the write the
/// last one is from.
fn events(bench: &mut Bench<'_>, count: u32) {
    let (served, revision) = serve();
    served.answer(served.sdk.put_records(&packs(revision, count)()));
    let query = EventsQuery {
        cursor: Some(0),
        limit: Some(count),
        ..EventsQuery::default()
    };
    bench.items(count).run(|| {
        let page = served.answer(served.sdk.events(&query));
        assert!(page.events.len() >= count as usize);
    });
}

/// Wakes an idle long-poll by putting a statement, from the start of the put
/// to the poll's answer.
fn long_poll_wakeup(bench: &mut Bench<'_>) {
    let (served, revision) = serve();
    wake(bench, &served, packs(revision, 1));
}

/// Measures putting a statement from `pack` until a long-poll returns it.
fn wake(bench: &mut Bench<'_>, served: &Served, mut pack: impl FnMut() -> Pack) {
    bench.run_with(
        || (served.poll("statement.issued"), pack()),
        |(poll, pack)| {
            let page = served.runtime.block_on(async {
                let put = served.sdk.put_records(pack).await;
                put.expect("the record is put");
                poll.await.expect("the poll ends")
            });
            assert_eq!(page.events.len(), 1);
        },
    );
}

/// Wakes a long-poll like `long_poll_wakeup`, one that started after `idle`
/// others that wait for something else.
fn long_poll_wakeup_behind(bench: &mut Bench<'_>, idle: u32) {
    let (served, revision) = serve();
    let idle: Vec<_> = (0..idle).map(|_| served.poll("idle.*")).collect();
    wake(bench, &served, packs(revision, 1));
    let end = Statement {
        issuer: "user:bench".parse().expect("the issuer is valid"),
        ..statement(revision, "idle.end")
    };
    let objects = vec![end.encode()];
    served.answer(served.sdk.put_records(&Pack { objects }));
    for poll in idle {
        served.runtime.block_on(poll).expect("the poll ends");
    }
}

/// Wakes an idle long-poll by a statement that another process writes. The
/// server sees it only at its next read of the op log, which happens every
/// 50 ms.
fn long_poll_wakeup_from_another_process(bench: &mut Bench<'_>) {
    let (served, revision) = serve();
    let mut pack = packs(revision, 1);
    bench.run_with(
        || (served.poll("statement.issued"), pack()),
        |(poll, pack)| {
            served
                .repository
                .store()
                .write_all(&pack.objects)
                .expect("the record is written");
            let page = served.runtime.block_on(poll).expect("the poll ends");
            assert_eq!(page.events.len(), 1);
        },
    );
}
