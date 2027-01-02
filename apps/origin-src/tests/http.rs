//! Tests the HTTP API by calling every SDK method against a real server that
//! hosts its own repositories.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

use origin_os::Native;
use origin_repo::events::EventSink;
use origin_repo::permissions::{Caller, Scope};
use origin_repo::store::Store;
use origin_server::auth::{AuthError, Authenticator};
use origin_server::server::{RepoCatalog, RepoState, Repository};
use origin_server::{HostError, HostFuture};
use origin_shared::access::Token;
use std::collections::BTreeMap;
use std::iter;
use std::slice;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

use origin_client::{Client, Error, Outgoing, Repo, SnapshotError};
use origin_shared::api::{
    ApiError, BrowseQuery, ErrorCode, EventsQuery, Expected, FetchRecords, FetchSnapshot,
    InventoryRequest, LandRequest, List, LogQuery, NewTarget, PromoteRequest, PutQuery, RepoName,
    StatementsQuery, TokenRequest,
};
use origin_shared::event::EventKind;
use origin_shared::landing::{Blocked, Landing, Proposal};
use origin_shared::pack::Pack;
use origin_shared::{
    AcceptanceId, AttachmentId, Base, ChangeId, Digest, EncodedObject, EntryKind, EntryName,
    Inputs, Kind, NodeKey, Period, Record, RecordId, RepoPath, Revision, RevisionId, Source,
    Statement, TargetName, Tree, TreeEntry, TreeId, Verdict,
};
use origin_src::auth::{Credentials, StaticTokens};
use origin_src::http::Api;
use origin_src::policy::Policy;
use origin_src::server::{Repositories, StaticCatalog};
use origin_src::service::{Node, OriginService};

/// A server hosting two repositories: `demo`, whose policy requires nothing,
/// and `team/demo`. In `team/demo`, `main` requires a passing `ci.test` from
/// `user:ci`, only `user:ci` may issue `ci.*` statements, `secrets` is
/// withheld from everyone except `user:ada`, and only `user:ada` may land.
/// The server's node, `hosted`, orders both. `user:ada` and `user:ci` have
/// static tokens.
struct Server {
    dir: tempfile::TempDir,
    /// The server's base URL.
    base: String,
    client: Client,
    /// `demo`, accessed as `user:ada`.
    demo: Repo,
    /// `team/demo`, accessed as `user:ada`.
    strict: Repo,
    /// `team/demo`, accessed as `user:ci`.
    ci: Repo,
    /// `team/demo`, accessed anonymously.
    anonymous: Repo,
}

impl Server {
    const TOKENS: &str = "\"user:ada\" = \"ada-token\"\n\"user:ci\" = \"ci-token\"\n";

    async fn serve(repositories: Repositories) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("`tokio::net::TcpListener::bind()` succeeds");
        let address = listener.local_addr().expect("`local_addr()` succeeds");
        tokio::spawn(async move { axum::serve(listener, Api::router(repositories)).await });
        format!("http://{address}")
    }

    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let node = Node::new(
            "hosted".parse().expect("the text parses"),
            NodeKey::from_bytes(&[7; 32]),
        );
        let open = Policy::initial(
            &node.name,
            &node.key().expect("the node key is valid").public(),
            None,
        );
        let strict = format!(
            "[nodes]\nhosted = \"{}\"\n[targets.policy]\nauthority = \"node:hosted\"\n\
             [targets.main]\nauthority = \"node:hosted\"\n\
             require = [{{ kind = \"ci.test\", verdict = \"pass\", issuer = \"user:ci\" }}]\n\
             [grants]\n\"user:ada\" = [\"land *\", \"annotate review\"]\n\
             \"user:ci\" = [\"annotate ci.*\"]\n\
             [[paths]]\npath = \"/\"\ngrants = {{ all = \"read\", \"user:ada\" = \"write\" }}\n\
             [[paths]]\npath = \"secrets\"\ngrants = {{ all = \"none\", \"user:ada\" = \"write\" }}\n",
            node.key().expect("the node key is valid").public()
        );
        let tokens: StaticTokens = toml::from_str(Self::TOKENS).expect("the TOML parses");
        let credentials = Credentials::new(
            node.key().expect("the node key is valid").public(),
            Box::new(tokens),
        );
        let mut catalog = StaticCatalog::default();
        for (name, policy) in [("demo", open), ("team/demo", strict)] {
            let service = OriginService::create(dir.path().join(name), node.clone(), &policy)
                .expect("`OriginService::create()` succeeds");
            catalog
                .insert(name.parse().expect("`parse()` succeeds"), service)
                .expect("the repository has an identity");
        }

        let base = Self::serve(Repositories::new(catalog, credentials)).await;
        let anonymous = Client::new(&base).expect("the client initializes");
        let client = anonymous.clone().with_token("ada-token");
        let ci = anonymous.clone().with_token("ci-token");
        Self {
            dir,
            base,
            demo: client.repo("demo".parse().expect("the text parses")),
            strict: client.repo("team/demo".parse().expect("the text parses")),
            ci: ci.repo("team/demo".parse().expect("the text parses")),
            anonymous: anonymous.repo("team/demo".parse().expect("the text parses")),
            client,
        }
    }
}

/// A revision of `change` with `files` and a description, made on `base`,
/// with every object it needs, records last.
struct Made {
    id: RevisionId,
    objects: Vec<EncodedObject>,
}

impl Made {
    fn revision(
        change: ChangeId,
        base: Base,
        predecessors: Vec<RevisionId>,
        files: &[(&str, &str)],
    ) -> Self {
        let mut objects: Vec<_> = files
            .iter()
            .map(|(_, content)| EncodedObject::blob(content.as_bytes()))
            .collect();
        let tree: Tree = files
            .iter()
            .zip(&objects)
            .map(|((name, _), blob)| {
                let entry = TreeEntry {
                    kind: EntryKind::File,
                    id: blob.id(),
                };
                (
                    EntryName::new(*name).expect("`EntryName::new(*name)` succeeds"),
                    entry,
                )
            })
            .collect();
        let tree = tree.encode();
        let description = EncodedObject::attachment(b"A change");
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            change,
            predecessors,
            base,
            deps: Vec::new(),
            snapshot: tree.id().into(),
            description: AttachmentId::from(description.id()),
            author: "user:ada".parse().expect("the text parses"),
        }
        .encode();
        let id = revision.id().into();
        objects.extend([tree, description, revision]);
        Self { id, objects }
    }

    /// Creates a revision whose files may be in directories, such as
    /// `src/lib.rs`.
    fn nested(change: ChangeId, base: Base, files: &[(&str, &str)]) -> Self {
        let mut objects = Vec::new();
        let tree = Self::tree(files, &mut objects);
        let description = EncodedObject::attachment(b"A change");
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            change,
            predecessors: Vec::new(),
            base,
            deps: Vec::new(),
            snapshot: tree,
            description: description.id().into(),
            author: "user:ada".parse().expect("the text parses"),
        }
        .encode();
        let id = revision.id().into();
        objects.extend([description, revision]);
        Self { id, objects }
    }

    /// Builds the tree of `files` and returns its id. Pushes the tree's objects
    /// onto `objects`, children first.
    fn tree(files: &[(&str, &str)], objects: &mut Vec<EncodedObject>) -> TreeId {
        let mut dirs: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
        let mut tree = Tree::default();
        for &(path, content) in files {
            if let Some((dir, rest)) = path.split_once('/') {
                dirs.entry(dir).or_default().push((rest, content));
                continue;
            }
            let blob = EncodedObject::blob(content.as_bytes());
            let entry = TreeEntry {
                kind: EntryKind::File,
                id: blob.id(),
            };
            tree.insert(EntryName::new(path).expect("the name is valid"), entry);
            objects.push(blob);
        }
        for (dir, files) in dirs {
            let entry = TreeEntry {
                kind: EntryKind::Tree,
                id: Self::tree(&files, objects).into(),
            };
            tree.insert(EntryName::new(dir).expect("the name is valid"), entry);
        }
        let encoded = tree.encode();
        let id = encoded.id().into();
        objects.push(encoded);
        id
    }

    fn pack(&self) -> Pack {
        Pack {
            objects: self.objects.clone(),
        }
    }

    fn outgoing(&self) -> Outgoing {
        let pack = self.pack().encode().expect("the pack is encoded");
        Outgoing::new(pack.len() as u64, iter::once(Ok(pack)))
    }
}

/// Returns the tip of `main`, for making revisions on.
async fn main_tip(repo: &Repo) -> Base {
    Base::Acceptance(main_head(repo).await)
}

/// Returns the latest acceptance of `main`.
async fn main_head(repo: &Repo) -> AcceptanceId {
    let targets = repo.targets().await.expect("the server answers");
    let main = targets
        .iter()
        .find(|target| target.name == TargetName::MAIN)
        .expect("the main target exists");
    main.head.acceptance
}

fn ci_test(subject: RevisionId, issuer: &str) -> EncodedObject {
    Statement {
        timestamp: origin_shared::Timestamp(0),
        subject: RecordId::Revision(subject),
        kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
        verdict: Some(Verdict::Pass),
        issuer: issuer.parse().expect("the text parses"),
        inputs: None,
        payload: None,
        supersedes: None,
        promoted_from: None,
    }
    .encode()
}

fn change(seed: u8) -> ChangeId {
    ChangeId::from_bytes([seed; 16])
}

/// Returns the error code of a refused request.
#[expect(clippy::panic, reason = "A test helper fails by panicking.")]
fn code(error: Error) -> ErrorCode {
    match error {
        Error::Api(error) => error.code,
        error => panic!("expected an API error, got {error}"),
    }
}

struct Identity;

impl Authenticator for Identity {
    fn authenticate<'a>(&'a self, token: &'a str) -> HostFuture<'a, Result<Caller, AuthError>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            if token == "offline" {
                return Err(HostError::new("provider offline").into());
            }
            Ok(Caller::Principal {
                principal: "user:ada".parse().expect("the principal parses"),
                scope: Some(Scope {
                    capabilities: ["read /", "land *"]
                        .map(|cap| cap.parse().expect("the capability parses"))
                        .into(),
                    expires: if token == "origin1.external" {
                        Token::now() + 60
                    } else {
                        0
                    },
                }),
            })
        })
    }
}

struct LiveCatalog(watch::Receiver<Option<(RepoName, Repository)>>);

impl RepoCatalog for LiveCatalog {
    fn resolve<'a>(
        &'a self,
        name: &'a RepoName,
        caller: &'a Caller,
    ) -> HostFuture<'a, Result<Option<Repository>, HostError>> {
        Box::pin(async move { Ok(self.list(caller).await?.remove(name)) })
    }

    fn list<'a>(
        &'a self,
        _caller: &'a Caller,
    ) -> HostFuture<'a, Result<BTreeMap<RepoName, Repository>, HostError>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            let entry = self
                .0
                .borrow()
                .clone()
                .ok_or_else(|| HostError::new("catalog offline"))?;
            Ok(BTreeMap::from([entry]))
        })
    }
}

#[derive(Debug)]
struct Wake(watch::Sender<()>);

impl EventSink for Wake {
    fn notify(&self) {
        self.0.send_replace(());
    }
}

#[tokio::test]
async fn the_catalog_can_rename_and_suspend_an_open_repository() {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let key = NodeKey::from_bytes(&[7; 32]);
    let credentials = Credentials::external(Box::new(Identity));
    let node = Node::new("hosted".parse().expect("the node name parses"), key);
    let policy = Policy::initial(
        &node.name,
        &node.key().expect("the key is loaded").public(),
        None,
    );
    let (wake, reader) = watch::channel(());
    let service = OriginService::create(dir.path().join("store"), node.clone(), &policy)
        .expect("the repository is created")
        .with_event_sink(Wake(wake));
    let identity = service.repository_id().expect("the store has an identity");
    let mut entry = Repository::new("42", identity, RepoState::Active, Arc::new(service))
        .expect("the catalog matches the store");
    let original = RepoName::new("one/demo").expect("the name parses");
    let (catalog, live) = watch::channel(Some((original.clone(), entry.clone())));
    let base = Server::serve(Repositories::new(LiveCatalog(live), credentials)).await;
    let anonymous = Client::new(&base).expect("the client initializes");
    let client = anonymous.clone().with_token("origin1.external");
    let offline = anonymous.clone().with_token("offline");
    assert_eq!(
        code(offline.repos().await.expect_err("the provider is offline")),
        ErrorCode::Unavailable
    );
    let expired = anonymous.with_token("expired");
    assert_eq!(
        code(expired.repos().await.expect_err("the scope expired")),
        ErrorCode::Unauthorized
    );
    let old = client.repo(original);
    let rights = old.whoami().await.expect("the host identifies the caller");
    assert!(!rights.paths.writes(&RepoPath::root()));
    let other = main_head(&old).await;
    let new = client
        .repo(RepoName::new("two/demo").expect("the name parses"))
        .pinned(old.identity().await.expect("the first name resolves"));
    let update =
        |entry: &Repository| catalog.send_replace(Some((new.name().clone(), entry.clone())));
    entry.state = RepoState::ReadOnly;
    update(&entry);
    assert_eq!(
        code(old.targets().await.expect_err("the old route is gone")),
        ErrorCode::NotFound
    );
    assert_eq!(main_head(&new).await, other);
    let limited = new.whoami().await.expect("read-only rights");
    assert_eq!(limited.scope, rights.scope);
    assert!(!limited.may_land(&TargetName::MAIN));
    let target = NewTarget {
        name: "release".parse().expect("the name parses"),
        from: TargetName::MAIN,
    };
    assert_eq!(
        code(
            new.create_target(&target)
                .await
                .expect_err("writes are disabled")
        ),
        ErrorCode::Forbidden
    );
    entry.state = RepoState::Active;
    update(&entry);
    new.create_target(&target)
        .await
        .expect("the same write now succeeds");
    assert!(reader.has_changed().expect("the host is listening"));
    entry.state = RepoState::Suspended;
    update(&entry);
    assert_eq!(client.repos().await.expect("listing succeeds"), []);
    assert_eq!(
        code(new.targets().await.expect_err("suspended")),
        ErrorCode::NotFound
    );
    let replacement = Arc::new(
        OriginService::create(dir.path().join("replacement"), node, &policy)
            .expect("another repository with the same node and policy"),
    );
    assert!(matches!(
        Repository::new("42", identity, RepoState::Active, Arc::clone(&replacement)),
        Err(origin_repo::policy::Unverified::Identity { .. })
    ));
    let replacement_id = replacement.repository_id().expect("the new identity");
    update(
        &Repository::new("43", replacement_id, RepoState::Active, replacement)
            .expect("the name is reassigned"),
    );
    assert_eq!(
        code(
            new.create_target(&target)
                .await
                .expect_err("the old client cannot write to the replacement")
        ),
        ErrorCode::Conflict
    );
    client
        .repo(new.name().clone())
        .pinned(replacement_id)
        .create_target(&target)
        .await
        .expect("the replacement still has no release target");
    catalog.send_replace(None);
    assert_eq!(
        code(new.targets().await.expect_err("offline")),
        ErrorCode::Unavailable
    );
}

#[tokio::test]
async fn hosts_several_repositories() {
    let server = Server::start().await;
    let names: Vec<_> = server.client.repos().await.expect("`repos()` succeeds");
    let names: Vec<_> = names.iter().map(|repo| repo.name.as_str()).collect();
    assert_eq!(names, ["demo", "team/demo"]);

    let missing = server
        .client
        .repo(RepoName::new("team/missing").expect("`RepoName::new()` succeeds"));
    assert_eq!(
        code(missing.targets().await.expect_err("`targets()` fails")),
        ErrorCode::NotFound
    );

    let made = Made::revision(change(1), main_tip(&server.demo).await, vec![], &[]);
    server
        .demo
        .put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    let request = FetchRecords {
        ids: vec![made.id.into()],
    };
    assert!(server.demo.fetch_records(&request).await.is_ok());
    let error = server
        .strict
        .fetch_records(&request)
        .await
        .expect_err("`fetch_records(&request)` fails");
    assert_eq!(code(error), ErrorCode::NotFound);
}

#[tokio::test]
async fn puts_and_fetches_records() {
    let server = Server::start().await;
    let repo = &server.demo;
    let made = Made::revision(
        change(1),
        main_tip(repo).await,
        vec![],
        &[("a.txt", "a"), ("b.txt", "b")],
    );
    let stored = repo
        .put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    assert_eq!(
        stored.new, 5,
        "two blobs, the tree, the description and the revision"
    );
    let again = repo
        .put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    assert_eq!(
        again.new, 0,
        "records are immutable, so putting them again does nothing"
    );

    let [a, _, tree, description, revision] = &made.objects[..] else {
        unreachable!()
    };
    let fetched = repo
        .fetch_records(&FetchRecords {
            ids: vec![revision.id()],
        })
        .await
        .expect("`fetch_records` succeeds");
    assert_eq!(
        fetched.pack.objects,
        [revision.clone(), description.clone()],
        "verified, with the description"
    );
    for content in [a, tree] {
        let error = repo
            .fetch_records(&FetchRecords {
                ids: vec![content.id()],
            })
            .await
            .expect_err("the operation fails");
        assert_eq!(code(error), ErrorCode::BadRequest, "content leaves by path");
    }

    let orphan = Made::revision(change(2), main_tip(repo).await, vec![], &[("c.txt", "c")]);
    let revision_only = Pack {
        objects: vec![
            orphan
                .objects
                .last()
                .expect("`last()` yields a value")
                .clone(),
        ],
    };
    let error = repo
        .put_records(&revision_only)
        .await
        .expect_err("`put_records(&revision_only)` fails");
    assert_eq!(code(error), ErrorCode::BadRequest);
    let log = repo
        .log(&LogQuery {
            target: TargetName::MAIN,
            since: 0,
            limit: None,
        })
        .await
        .expect("`log` succeeds");
    let acceptance = log[0].acceptance.encode();
    let error = repo
        .put_records(&Pack {
            objects: vec![acceptance],
        })
        .await
        .expect_err("the operation fails");
    assert_eq!(
        code(error),
        ErrorCode::BadRequest,
        "only the authority lands"
    );
}

#[tokio::test]
async fn puts_refuse_objects_named_as_another_kind() {
    let server = Server::start().await;
    let repo = &server.demo;
    let base = main_tip(repo).await;
    let refused = |objects: Vec<EncodedObject>| async move {
        code(
            repo.put_records(&Pack { objects })
                .await
                .expect_err("the operation fails"),
        )
    };

    let blob = EncodedObject::blob(b"not a tree");
    let description = EncodedObject::attachment(b"A change");
    let revision = Revision {
        timestamp: origin_shared::Timestamp(0),
        change: change(1),
        predecessors: Vec::new(),
        base,
        deps: Vec::new(),
        snapshot: blob.id().into(),
        description: description.id().into(),
        author: "user:ada".parse().expect("the text parses"),
    }
    .encode();
    let objects = vec![blob.clone(), description, revision];
    assert_eq!(refused(objects).await, ErrorCode::BadRequest);

    let made = Made::nested(change(2), base, &[("src/lib.rs", "fn a() {}")]);
    repo.put_records(&made.pack())
        .await
        .expect("the records are stored");
    let src = made.objects[1].id();
    for (kind, id) in [
        (EntryKind::Tree, made.objects[0].id()),
        (EntryKind::File, src),
    ] {
        let tree: Tree = [(
            EntryName::new("x").expect("the name is valid"),
            TreeEntry { kind, id },
        )]
        .into_iter()
        .collect();
        assert_eq!(refused(vec![tree.encode()]).await, ErrorCode::BadRequest);
    }

    let attachment = EncodedObject::attachment(b"stored");
    let blob = made.objects[0].clone();
    repo.put_records(&Pack {
        objects: vec![attachment.clone()],
    })
    .await
    .expect("`put_records` succeeds");
    let both = Revision {
        timestamp: origin_shared::Timestamp(0),
        change: change(3),
        predecessors: Vec::new(),
        base,
        deps: Vec::new(),
        snapshot: attachment.id().into(),
        description: attachment.id().into(),
        author: "user:ada".parse().expect("the text parses"),
    };
    assert_eq!(refused(vec![both.encode()]).await, ErrorCode::BadRequest);
    let entry = |kind| TreeEntry {
        kind,
        id: blob.id(),
    };
    let tree: Tree = [
        (
            EntryName::new("a").expect("`EntryName::new()` succeeds"),
            entry(EntryKind::Tree),
        ),
        (
            EntryName::new("b").expect("`EntryName::new()` succeeds"),
            entry(EntryKind::File),
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(refused(vec![tree.encode()]).await, ErrorCode::BadRequest);
}

#[tokio::test]
async fn pushes_compare_and_swap_the_heads_they_saw() {
    let server = Server::start().await;
    let repo = &server.demo;
    let base = main_tip(repo).await;
    let expect = |heads: &[RevisionId]| PutQuery {
        expect: List(vec![Expected {
            change: change(1),
            heads: heads.to_vec(),
        }]),
    };
    let first = Made::revision(change(1), base, Vec::new(), &[("a", "first")]);
    repo.push_records(first.outgoing(), &expect(&[]))
        .await
        .expect("the server answers");

    let left = Made::revision(change(1), base, vec![first.id], &[("a", "left")]);
    let right = Made::revision(change(1), base, vec![first.id], &[("a", "right")]);
    repo.push_records(left.outgoing(), &expect(&[first.id]))
        .await
        .expect("the server answers");
    let error = repo
        .push_records(right.outgoing(), &expect(&[first.id]))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::Conflict);
    let request = InventoryRequest {
        changes: vec![change(1)],
    };
    assert_eq!(
        repo.inventory(&request).await.expect("the server answers")[0].heads,
        [left.id]
    );
    repo.push_records(right.outgoing(), &expect(&[left.id]))
        .await
        .expect("the server answers");
}

#[tokio::test]
async fn promotions_must_match_their_original() {
    let server = Server::start().await;
    let repo = &server.demo;
    let made = Made::revision(change(1), main_tip(repo).await, vec![], &[("a.txt", "a")]);
    repo.put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    let same = Made::revision(change(3), main_tip(repo).await, vec![], &[("a.txt", "a")]);
    repo.put_records(&same.pack())
        .await
        .expect("`put_records(&same.pack())` succeeds");
    let original = Statement {
        timestamp: origin_shared::Timestamp(0),
        subject: RecordId::Revision(made.id),
        kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
        verdict: Some(Verdict::Pass),
        issuer: "user:ada".parse().expect("the text parses"),
        inputs: Some(Inputs {
            paths: vec!["a.txt".parse().expect("the text parses")],
            target_paths: Vec::new(),
            definition: Digest::of(b"test"),
            toolchain: Digest::of(b"rustc"),
            external: false,
        }),
        payload: None,
        supersedes: None,
        promoted_from: None,
    };
    let promotion = Statement {
        subject: RecordId::Revision(same.id),
        promoted_from: Some(original.encode().id().into()),
        ..original.clone()
    };
    let forged = Statement {
        verdict: Some(Verdict::Fail),
        ..promotion.clone()
    };
    let error = repo
        .put_records(&Pack {
            objects: vec![original.encode(), forged.encode()],
        })
        .await
        .expect_err("the operation fails");
    assert_eq!(code(error), ErrorCode::BadRequest);
    let stored = repo
        .put_records(&Pack {
            objects: vec![promotion.encode(), original.encode()],
        })
        .await
        .expect("`put_records` succeeds");
    assert_eq!(stored.new, 1, "the original was stored with the forgery");
}

#[tokio::test]
async fn fetches_snapshots_by_walking_them() {
    let server = Server::start().await;
    let repo = &server.demo;
    let made = Made::revision(
        change(1),
        main_tip(repo).await,
        vec![],
        &[("a.txt", "a"), ("b.txt", "b")],
    );
    repo.put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    let [a, b, tree, description, _] = &made.objects[..] else {
        unreachable!()
    };

    let snapshot = |have: Vec<TreeId>, paths: &[&str]| FetchSnapshot {
        of: RecordId::Revision(made.id),
        have,
        paths: paths
            .iter()
            .map(|path| RepoPath::new(path).expect("`RepoPath::new(path)` succeeds"))
            .collect(),
    };
    let whole = repo
        .fetch_snapshot(&snapshot(vec![], &[]))
        .await
        .expect("`fetch_snapshot(&snapshot(vec![], &[]))` succeeds")
        .pack()
        .await
        .expect("the objects arrive");
    assert_eq!(whole.objects, [a.clone(), b.clone(), tree.clone()]);
    let only_b = repo
        .fetch_snapshot(&snapshot(vec![], &["b.txt"]))
        .await
        .expect("`fetch_snapshot()` succeeds")
        .pack()
        .await
        .expect("the objects arrive");
    assert_eq!(only_b.objects, [b.clone(), tree.clone()]);
    let edited = Made::revision(
        change(3),
        main_tip(repo).await,
        vec![],
        &[("a.txt", "a"), ("b.txt", "c")],
    );
    repo.put_records(&edited.pack())
        .await
        .expect("`put_records(&edited.pack())` succeeds");
    let changed = repo
        .fetch_snapshot(&FetchSnapshot {
            of: RecordId::Revision(edited.id),
            have: vec![tree.id().into()],
            paths: Vec::new(),
        })
        .await
        .expect("`fetch_snapshot` succeeds")
        .pack()
        .await
        .expect("the objects arrive");
    assert_eq!(
        changed.objects,
        [edited.objects[1].clone(), edited.objects[2].clone()],
        "the edited file and the new tree"
    );
    let subtree = FetchSnapshot {
        of: RecordId::Snapshot(tree.id().into()),
        have: Vec::new(),
        paths: Vec::new(),
    };
    let error = repo
        .fetch_snapshot(&subtree)
        .await
        .expect_err("the request is refused");
    assert_eq!(
        code(error),
        ErrorCode::BadRequest,
        "only a record's snapshot, not a tree within one"
    );
    let missing = FetchSnapshot {
        of: RecordId::Revision(description.id().into()),
        ..subtree
    };
    let error = repo
        .fetch_snapshot(&missing)
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::NotFound);
}

#[tokio::test]
async fn reads_statements_and_revisions() {
    let server = Server::start().await;
    let repo = &server.demo;
    let base = main_tip(repo).await;
    let first = Made::revision(change(1), base, vec![], &[("a.txt", "1")]);
    let statement = ci_test(first.id, "user:ada");
    let mut pack = first.pack();
    pack.objects.push(statement.clone());
    repo.put_records(&pack)
        .await
        .expect("`put_records(&pack)` succeeds");

    let about_first = StatementsQuery {
        subject: RecordId::Revision(first.id),
    };
    let found = repo
        .statements(&about_first)
        .await
        .expect("`statements(&about_first)` succeeds");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, statement.id().into());
    assert_eq!(found[0].statement.kind.as_str(), "ci.test");
    assert_eq!(found[0].superseded_by, None);

    let left = Made::revision(change(1), base, vec![first.id], &[("a.txt", "2")]);
    let right = Made::revision(change(1), base, vec![first.id], &[("a.txt", "3")]);
    for made in [&left, &right] {
        repo.put_records(&made.pack())
            .await
            .expect("`put_records(&made.pack())` succeeds");
    }
    let revisions = repo
        .revisions(change(1))
        .await
        .expect("`revisions(change(1))` succeeds");
    let ids: Vec<_> = revisions.revisions.iter().map(|entry| entry.id).collect();
    assert_eq!(ids, [first.id, left.id, right.id]);
    assert_eq!(revisions.heads, [left.id, right.id]);
    let mut flagged = Vec::new();
    for head in [left.id, right.id] {
        let query = StatementsQuery {
            subject: RecordId::Revision(head),
        };
        flagged.extend(
            repo.statements(&query)
                .await
                .expect("`statements(&query)` succeeds"),
        );
    }
    assert_eq!(flagged.len(), 1, "one statement names both heads");
    assert_eq!(flagged[0].statement.kind, Kind::DIVERGENT);
    assert_eq!(flagged[0].statement.issuer.to_string(), "node:hosted");

    let error = repo
        .revisions(change(9))
        .await
        .expect_err("`revisions(change(9))` fails");
    assert_eq!(code(error), ErrorCode::NotFound);

    let inventories = repo
        .inventory(&InventoryRequest {
            changes: vec![change(1), change(9)],
        })
        .await
        .expect("the server answers");
    let [known, unknown] = &inventories[..] else {
        panic!("{inventories:?}")
    };
    assert_eq!(known.revisions, ids);
    assert_eq!(known.heads, [left.id, right.id]);
    let mut statements = known.statements.clone();
    statements.sort();
    let mut expected = vec![statement.id().into(), flagged[0].id];
    expected.sort();
    assert_eq!(statements, expected);
    assert!(unknown.revisions.is_empty() && unknown.statements.is_empty());
}

#[tokio::test]
async fn lands_changes_and_targets() {
    let server = Server::start().await;
    let repo = &server.demo;
    let made = Made::revision(change(1), main_tip(repo).await, vec![], &[("a.txt", "a")]);
    repo.put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");

    let land = LandRequest {
        proposal: Proposal::Change(change(1)),
        onto: None,
    };
    let landed = repo.land(&land).await.expect("`land(&land)` succeeds");
    assert_eq!(landed.onto, TargetName::MAIN, "the target the change is on");
    let [
        Landing::Landed {
            source, acceptance, ..
        },
    ] = landed.landings[..]
    else {
        panic!("expected a landing, got {:?}", landed.landings);
    };
    assert_eq!(
        source,
        Source::Revision(made.id),
        "made on the tip, so not rebased"
    );
    assert_eq!(acceptance.seq, 1);

    let log = repo
        .log(&LogQuery {
            target: TargetName::MAIN,
            since: 1,
            limit: Some(1),
        })
        .await
        .expect("`log` succeeds");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].id, acceptance.acceptance);
    assert_eq!(log[0].acceptance.body().landed, [Source::Revision(made.id)]);

    let release = TargetName::new("release").expect("`TargetName::new()` succeeds");
    let new = NewTarget {
        name: release.clone(),
        from: TargetName::MAIN,
    };
    assert_eq!(
        repo.create_target(&new)
            .await
            .expect("`create_target(&new)` succeeds")
            .seq,
        0
    );
    let error = repo
        .create_target(&new)
        .await
        .expect_err("`create_target(&new)` fails");
    assert_eq!(code(error), ErrorCode::Conflict, "the name is taken");
    let targets = repo.targets().await.expect("`targets()` succeeds");
    let names: Vec<_> = targets.iter().map(|target| target.name.as_str()).collect();
    assert_eq!(names, ["main", "policy", "release"]);
    assert!(
        targets
            .iter()
            .all(|target| target.authority == Some("hosted".parse().expect("`parse()` succeeds")))
    );

    let from_main = LandRequest {
        proposal: Proposal::Target(TargetName::MAIN),
        onto: Some(release),
    };
    let landed = repo
        .land(&from_main)
        .await
        .expect("`land(&from_main)` succeeds");
    assert!(matches!(landed.landings[..], [Landing::Unchanged(_)]));
    let nowhere = LandRequest {
        onto: None,
        ..from_main
    };
    assert_eq!(
        code(
            repo.land(&nowhere)
                .await
                .expect_err("`land(&nowhere)` fails")
        ),
        ErrorCode::BadRequest
    );
    let unknown = LandRequest {
        proposal: Proposal::Change(change(9)),
        onto: None,
    };
    assert_eq!(
        code(
            repo.land(&unknown)
                .await
                .expect_err("`land(&unknown)` fails")
        ),
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn landings_wait_for_evidence() {
    let server = Server::start().await;
    let repo = &server.strict;
    let made = Made::revision(change(1), main_tip(repo).await, vec![], &[("a.txt", "a")]);
    repo.put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    let land = LandRequest {
        proposal: Proposal::Change(change(1)),
        onto: None,
    };

    let landed = repo.land(&land).await.expect("`land(&land)` succeeds");
    let [Landing::Pending(pending)] = &landed.landings[..] else {
        panic!("expected a waiting landing, got {:?}", landed.landings);
    };
    assert_eq!(pending.subject, RecordId::Revision(made.id));
    assert!(matches!(&pending.blocked, Blocked::Evidence(missing) if missing.len() == 1));
    assert_eq!(
        repo.landings().await.expect("`landings()` succeeds"),
        slice::from_ref(pending)
    );

    let query = EventsQuery {
        cursor: Some(0),
        kind: List(vec!["check.requested".parse().expect("`parse()` succeeds")]),
        ..EventsQuery::default()
    };
    let page = repo
        .events(&query)
        .await
        .expect("`events(&query)` succeeds");
    assert!(
        matches!(&page.events[..], [event] if matches!(event.kind,
            EventKind::CheckRequested { subject, .. } if subject == RecordId::Revision(made.id))),
        "{page:?}"
    );

    let forged = Pack {
        objects: vec![ci_test(made.id, "user:ci")],
    };
    assert_eq!(
        code(
            repo.put_records(&forged)
                .await
                .expect_err("the request is refused")
        ),
        ErrorCode::Forbidden
    );
    let own = Pack {
        objects: vec![ci_test(made.id, "user:ada")],
    };
    assert_eq!(
        code(
            repo.put_records(&own)
                .await
                .expect_err("the request is refused")
        ),
        ErrorCode::Forbidden
    );
    let before = main_head(repo).await;
    server
        .ci
        .put_records(&forged)
        .await
        .expect("the records are stored");
    assert_eq!(repo.landings().await.expect("the server answers"), []);
    assert_ne!(main_head(repo).await, before);
    let landed = repo.land(&land).await.expect("the server answers");
    assert!(
        matches!(landed.landings[..], [Landing::Unchanged(_)]),
        "{landed:?}"
    );
}

#[tokio::test]
async fn promotes_results_by_input_digest() {
    let server = Server::start().await;
    let repo = &server.demo;
    let base = main_tip(repo).await;
    let first = Made::revision(change(1), base, vec![], &[("a.txt", "a"), ("doc", "1")]);
    let statement = Statement {
        inputs: Some(Inputs {
            paths: vec![RepoPath::new("a.txt").expect("the name is valid")],
            target_paths: Vec::new(),
            definition: Digest::of(b"test"),
            toolchain: Digest::of(b""),
            external: false,
        }),
        ..ci_test(first.id, "user:ada")
            .decode_as::<Statement>()
            .expect("the statement decodes")
    }
    .encode();
    let mut pack = first.pack();
    pack.objects.push(statement.clone());
    repo.put_records(&pack)
        .await
        .expect("the records are stored");

    let docs_only = Made::revision(change(2), base, vec![], &[("a.txt", "a"), ("doc", "2")]);
    repo.put_records(&docs_only.pack())
        .await
        .expect("the records are stored");
    let request = PromoteRequest {
        subject: RecordId::Revision(docs_only.id),
    };
    let promoted = repo.promote(&request).await.expect("the server answers");
    let [promotion] = &promoted[..] else {
        panic!("{promoted:?}")
    };
    assert_eq!(
        promotion.statement.promoted_from,
        Some(statement.id().into())
    );
    assert_eq!(promotion.statement.issuer.to_string(), "node:hosted");
    assert_eq!(
        repo.promote(&request).await.expect("the server answers"),
        [],
        "already promoted"
    );

    let changed = Made::revision(change(3), base, vec![], &[("a.txt", "b")]);
    repo.put_records(&changed.pack())
        .await
        .expect("the records are stored");
    let request = PromoteRequest {
        subject: RecordId::Revision(changed.id),
    };
    assert_eq!(
        repo.promote(&request).await.expect("the server answers"),
        []
    );
    let anonymous = Client::new(&server.base)
        .expect("the client initializes")
        .repo("demo".parse().expect("the text parses"));
    assert_eq!(
        code(
            anonymous
                .promote(&request)
                .await
                .expect_err("the request is refused")
        ),
        ErrorCode::Forbidden
    );
}

#[tokio::test]
async fn events_long_poll() {
    let server = Server::start().await;
    let repo = server.demo.clone();
    let now = repo
        .events(&EventsQuery::default())
        .await
        .expect("`events(&EventsQuery::default())` succeeds");
    assert!(
        now.events.is_empty(),
        "without a cursor, only new events come"
    );

    let query = EventsQuery {
        cursor: Some(now.next),
        wait: Some(Period::from_secs(30)),
        kind: List(vec![
            "revision.created".parse().expect("`parse()` succeeds"),
        ]),
        ..EventsQuery::default()
    };
    let start = Instant::now();
    let poll = tokio::spawn(async move {
        repo.events(&query)
            .await
            .expect("`events(&query)` succeeds")
    });
    // wall-clock: long enough for the poll to be waiting.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let made = Made::revision(change(1), main_tip(&server.demo).await, vec![], &[]);
    server
        .demo
        .put_records(&made.pack())
        .await
        .expect("`put_records(&made.pack())` succeeds");
    let page = poll.await.expect("`poll` succeeds");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "it answered once a revision came"
    );
    assert!(
        matches!(&page.events[..], [event] if event.kind.record() == RecordId::Revision(made.id)),
        "{page:?}"
    );
    assert!(page.next > now.next);

    let all = server
        .demo
        .events(&EventsQuery {
            cursor: Some(0),
            limit: Some(1),
            ..EventsQuery::default()
        })
        .await
        .expect("`events` succeeds");
    assert!(
        matches!(&all.events[..], [event] if event.kind.name() == "target.advanced"),
        "the first event is `policy`'s first acceptance: {all:?}"
    );
}

/// Lands a change by `user:ada` with `files` on `strict`'s `main`, with the
/// `ci.test` result it requires.
async fn land_on_strict(server: &Server, seed: u8, files: &[(&str, &str)]) -> Made {
    let made = Made::nested(change(seed), main_tip(&server.strict).await, files);
    server
        .strict
        .put_records(&made.pack())
        .await
        .expect("the records are stored");
    server
        .ci
        .put_records(&Pack {
            objects: vec![ci_test(made.id, "user:ci")],
        })
        .await
        .expect("the server answers");
    let land = LandRequest {
        proposal: Proposal::Change(change(seed)),
        onto: None,
    };
    let landed = server.strict.land(&land).await.expect("the server answers");
    assert!(
        matches!(landed.landings[..], [Landing::Landed { .. }]),
        "{landed:?}"
    );
    made
}

#[tokio::test]
async fn exports_only_the_acceptance_selected_and_only_whole() {
    let server = Server::start().await;
    let old = [("README.md", "old"), ("src/lib.rs", "fn lib() {}")];
    let landed = land_on_strict(&server, 1, &old).await;
    let token = server
        .strict
        .issue_token(&TokenRequest {
            scope: vec!["read /".parse().expect("the capability parses")],
            ttl: "1h".parse::<Period>().expect("the period parses"),
        })
        .await
        .expect("the token is issued");
    let identity = server.strict.identity().await.expect("the server answers");
    let named = Client::new(&server.base)
        .expect("the client initializes")
        .with_token(token.token)
        .repo("team/demo".parse().expect("the text parses"));
    let reader = named.clone().pinned(identity);
    let main = TargetName::MAIN;
    let fetched = reader.export(&main, None).await.expect("the tip exports");
    let old_state = fetched.acceptance.body().state;

    land_on_strict(
        &server,
        2,
        &[
            ("README.md", "new"),
            ("secrets/key", "shared"),
            ("src/key", "shared"),
        ],
    )
    .await;
    let again = reader
        .export(&main, Some(fetched.id))
        .await
        .expect("the older acceptance exports");
    let tip = reader.export(&main, None).await.expect("the tip exports");
    let out = tempfile::tempdir().expect("a temporary directory is created");
    let read = |path: &str| std::fs::read_to_string(out.path().join(path)).ok();
    for (name, export) in [("fetched", fetched), ("again", again)] {
        export
            .write_to(&out.path().join(name))
            .expect("the files are written");
        for (path, content) in old {
            assert_eq!(read(&format!("{name}/{path}")).as_deref(), Some(content));
        }
    }
    tip.write_to(&out.path().join("tip"))
        .expect("the files are written");
    assert_eq!(read("tip/README.md").as_deref(), Some("new"));
    assert_eq!(read("tip/src/lib.rs"), None);

    let error = server.anonymous.export(&main, None).await;
    assert!(
        matches!(&error, Err(Error::Snapshot(SnapshotError::Withheld(path))) if path.as_str() == "secrets"),
        "{error:?}"
    );

    let error = reader.export(&TargetName::POLICY, Some(tip.id)).await;
    assert!(matches!(error, Err(Error::NotLanded { .. })), "{error:?}");
    let mut failed = tip.acceptance.body().clone();
    failed.state = old_state;
    let failed = failed.sign(&NodeKey::from_bytes(&[7; 32])).encode();
    let unpublished = AcceptanceId::from(failed.id());
    Store::new(server.dir.path().join("team/demo"), Native::default())
        .write_all(&[failed])
        .expect("the acceptance is stored");
    let error = reader.export(&main, Some(unpublished)).await;
    assert!(matches!(error, Err(Error::NotLanded { .. })), "{error:?}");
    let revision = landed.id.to_string().parse().expect("the ID parses");
    let error = reader.export(&main, Some(revision)).await;
    assert!(
        matches!(error, Err(Error::NotAnAcceptance { .. })),
        "{error:?}"
    );
    let error = named.pinned(tip.id).export(&main, None).await;
    let error = error.expect_err("another repository is refused");
    assert_eq!(code(error), ErrorCode::Conflict);
}

#[tokio::test]
async fn tells_callers_what_they_may_do_and_issues_narrower_tokens() {
    let server = Server::start().await;
    let path = |path: &str| RepoPath::new(path).expect("the name is valid");
    let ada = server.strict.whoami().await.expect("the server answers");
    assert_eq!(
        ada.principal,
        Some("user:ada".parse().expect("the text parses"))
    );
    assert!(ada.paths.writes(&path("secrets/key")) && ada.may_land(&TargetName::MAIN));
    let anonymous = server.anonymous.whoami().await.expect("the server answers");
    assert_eq!(anonymous.principal, None);
    assert!(anonymous.paths.reads(&path("README.md")));
    assert!(!anonymous.paths.reads(&path("secrets/key")));
    let stranger = Client::new(&server.base)
        .expect("the client initializes")
        .with_token("nope");
    assert_eq!(
        code(stranger.repos().await.expect_err("the request is refused")),
        ErrorCode::Unauthorized
    );

    let scope = |scope: &[&str]| TokenRequest {
        scope: scope
            .iter()
            .map(|capability| capability.parse().expect("the text parses"))
            .collect(),
        ttl: Period::from_secs(60 * 60),
    };
    let issued = server
        .strict
        .issue_token(&scope(&["write src"]))
        .await
        .expect("the server answers");
    assert_eq!(
        issued.principal,
        "user:ada".parse().expect("the text parses")
    );
    let agent = Client::new(&server.base)
        .expect("the client initializes")
        .with_token(issued.token)
        .repo("team/demo".parse().expect("the text parses"));
    let rights = agent.whoami().await.expect("the server answers");
    assert!(rights.paths.writes(&path("src/lib.rs")));
    assert!(!rights.paths.reads(&path("README.md")));
    assert!(rights.land.is_empty() && !rights.admin);
    for wider in [&["write /"][..], &["land main"], &["read secrets"]] {
        let error = agent
            .issue_token(&scope(wider))
            .await
            .expect_err("the request is refused");
        assert_eq!(code(error), ErrorCode::Forbidden, "{wider:?}");
    }
    assert!(agent.issue_token(&scope(&["write src/net"])).await.is_ok());
    let error = server
        .anonymous
        .issue_token(&scope(&["read /"]))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::Forbidden);

    let base = main_tip(&server.strict).await;
    let in_src = Made::nested(change(1), base, &[("src/lib.rs", "fn a() {}")]);
    agent
        .put_records(&in_src.pack())
        .await
        .expect("the records are stored");
    let outside = Made::nested(change(2), base, &[("README.md", "hi")]);
    let error = agent
        .put_records(&outside.pack())
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::Forbidden);
    let land = LandRequest {
        proposal: Proposal::Change(change(1)),
        onto: None,
    };
    assert_eq!(
        code(agent.land(&land).await.expect_err("the request is refused")),
        ErrorCode::Forbidden
    );
    let error = server
        .anonymous
        .put_records(&in_src.pack())
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::Forbidden);
}

#[tokio::test]
async fn browses_snapshots_without_their_history() {
    let server = Server::start().await;
    let made = land_on_strict(
        &server,
        1,
        &[
            ("README.md", "hello"),
            ("secrets/key", "hunter2"),
            ("src/lib.rs", "fn a() {}"),
        ],
    )
    .await;
    let at = |at: &str, path: &str| BrowseQuery {
        at: at.parse().expect("the text parses"),
        path: RepoPath::new(path).expect("the name is valid"),
    };
    let root = server
        .strict
        .tree(&at("main", "/"))
        .await
        .expect("the server answers");
    let names: Vec<_> = root
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind, entry.withheld))
        .collect();
    assert_eq!(
        names,
        [
            ("README.md", EntryKind::File, false),
            ("secrets", EntryKind::Tree, false),
            ("src", EntryKind::Tree, false),
        ]
    );
    let revision = format!("revision:{}", made.id);
    assert_eq!(
        server
            .strict
            .file(&at(&revision, "secrets/key"))
            .await
            .expect("the server answers"),
        b"hunter2"
    );

    let anonymous = &server.anonymous;
    let root = anonymous
        .tree(&at("main", ""))
        .await
        .expect("the server answers");
    assert!(root.entries[1].withheld, "{root:?}");
    assert_eq!(
        anonymous
            .file(&at("main", "README.md"))
            .await
            .expect("the server answers"),
        b"hello"
    );
    for path in ["secrets/key", "secrets"] {
        let error = anonymous
            .file(&at("main", path))
            .await
            .expect_err("the request is refused");
        assert_eq!(code(error), ErrorCode::Forbidden, "{path}");
    }
    let error = anonymous
        .tree(&at("main", "secrets"))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::Forbidden);
    let error = anonymous
        .tree(&at("main", "README.md"))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::BadRequest);
    let error = anonymous
        .file(&at("main", "missing"))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::NotFound);
    let error = anonymous
        .tree(&at("nowhere", ""))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::NotFound);
}

#[tokio::test]
async fn reads_only_what_the_caller_may() {
    let server = Server::start().await;
    let public = land_on_strict(
        &server,
        1,
        &[("README.md", "hello"), ("secrets/key", "hunter2")],
    )
    .await;
    let secret = Made::nested(
        change(2),
        main_tip(&server.strict).await,
        &[("README.md", "hello"), ("secrets/key", "rotated")],
    );
    server
        .strict
        .put_records(&secret.pack())
        .await
        .expect("the records are stored");
    let anonymous = &server.anonymous;

    let walked = anonymous
        .fetch_snapshot(&FetchSnapshot {
            of: RecordId::Revision(public.id),
            have: Vec::new(),
            paths: Vec::new(),
        })
        .await
        .expect("the server answers")
        .pack()
        .await
        .expect("the objects arrive");
    let ids: Vec<_> = walked.objects.iter().map(EncodedObject::id).collect();
    let hunter2 = EncodedObject::blob(b"hunter2").id();
    assert!(!ids.contains(&hunter2), "the secret's content is withheld");
    assert_eq!(ids.len(), 2, "README.md and the root, not `secrets`'s tree");
    let root: Tree = walked.objects[1].decode_as().expect("the tree decodes");
    assert!(root.get("secrets").is_some());

    let records = anonymous
        .fetch_records(&FetchRecords {
            ids: vec![public.id.into(), secret.id.into()],
        })
        .await
        .expect("the server answers");
    assert_eq!(records.pack.objects[0].id(), public.id.into());
    assert!(
        records
            .pack
            .objects
            .iter()
            .all(|object| object.id() != secret.id.into())
    );
    let error = anonymous
        .revisions(change(2))
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::NotFound);
    let query = StatementsQuery {
        subject: RecordId::Revision(secret.id),
    };
    server
        .strict
        .put_records(&Pack {
            objects: vec![review(secret.id)],
        })
        .await
        .expect("the server answers");
    assert_eq!(
        server
            .strict
            .statements(&query)
            .await
            .expect("the server answers")
            .len(),
        1
    );
    assert_eq!(
        anonymous
            .statements(&query)
            .await
            .expect("the server answers"),
        []
    );
    let error = anonymous
        .fetch_snapshot(&FetchSnapshot {
            of: RecordId::Revision(secret.id),
            have: Vec::new(),
            paths: Vec::new(),
        })
        .await
        .expect_err("the request is refused");
    assert_eq!(code(error), ErrorCode::NotFound);
    let everything = EventsQuery {
        cursor: Some(0),
        ..EventsQuery::default()
    };
    let hidden = |page: &origin_shared::event::Page| {
        page.events.iter().any(|event| {
            matches!(event.kind,
                EventKind::RevisionCreated { revision, .. } if revision == secret.id)
                || matches!(event.kind,
                    EventKind::StatementIssued { subject, .. } if subject == RecordId::Revision(secret.id))
        })
    };
    assert!(hidden(
        &server
            .strict
            .events(&everything)
            .await
            .expect("the server answers")
    ));
    assert!(!hidden(
        &anonymous
            .events(&everything)
            .await
            .expect("the server answers")
    ));
}

/// Creates a passing review by `user:ada` about `subject`.
fn review(subject: RevisionId) -> EncodedObject {
    Statement {
        kind: Kind::new("review").expect("the name is valid"),
        issuer: "user:ada".parse().expect("the text parses"),
        ..ci_test(subject, "user:ada")
            .decode_as()
            .expect("the statement decodes")
    }
    .encode()
}

/// Checks that requests axum's extractors refuse, for a malformed query or
/// body, fail with an `ApiError`, like every other failure.
#[tokio::test]
async fn refuses_malformed_requests_as_api_errors() {
    let server = Server::start().await;
    let http = reqwest::Client::new();
    let repo = format!("{}/api/v1/repos/demo", server.base);
    for request in [
        http.get(format!("{}/api/v1/repos/team%2Fdemo/targets", server.base)),
        http.get(format!("{repo}/events?wait=soon")),
        http.post(format!("{repo}/changes/inventory"))
            .header("content-type", "application/json")
            .body("{"),
    ] {
        let response = request.send().await.expect("the server answers");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let error: ApiError = response.json().await.expect("the body is JSON");
        assert_eq!(error.code, ErrorCode::BadRequest, "{error}");
    }
}

#[tokio::test]
async fn serves_its_openapi_document() {
    let server = Server::start().await;
    let document = server.client.openapi().await.expect("`openapi()` succeeds");
    assert_eq!(
        document,
        serde_json::to_value(Api::openapi())
            .expect("`serde_json::to_value(Api::openapi())` succeeds")
    );
}

/// Checks that `docs/openapi.json`, which documents the API for other
/// languages, is current. Run `just openapi` to rewrite it after changing the
/// API.
#[test]
fn checked_in_openapi_document_is_current() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/openapi.json");
    let document = format!(
        "{}\n",
        Api::openapi()
            .to_pretty_json()
            .expect("`to_pretty_json()` succeeds")
    );
    if std::env::var_os("UPDATE_OPENAPI").is_some() {
        std::fs::write(path, document).expect("`std::fs::write(path, document)` succeeds");
    } else {
        let checked_in =
            std::fs::read_to_string(path).expect("`std::fs::read_to_string(path)` succeeds");
        assert!(
            checked_in == document,
            "docs/openapi.json is stale: run `just openapi`"
        );
    }
}
