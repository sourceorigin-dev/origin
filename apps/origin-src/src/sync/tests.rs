use origin_os::Native;
use origin_repo::test_repo::{Repo, WriteRepo, build, ci_test};
use origin_shared::event::Filter;
use origin_shared::{AcceptanceBody, Kind, NodeKey, Verdict};

use super::*;
use crate::events::Events;
use crate::service::{Node, OriginService};
use crate::tree::Snapshots;

const MAIN_RULES: &str = "[targets.main]\nauthority = \"node:queue\"\n";

/// A node's own empty repository, syncing in-process with the queue's
/// repository of `server`.
struct Client {
    _dir: tempfile::TempDir,
    store: Store,
    remote: Remote,
}

impl Client {
    fn new(server: &Repo) -> Self {
        Self::answered_in_parts(&server.store, Pack::LIMIT)
    }

    /// A client of the node whose store is `server`, which answers in parts of
    /// `limit` bytes.
    fn answered_in_parts(server: &Store, limit: usize) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let node = Node::new(
            "queue".parse().expect("the text parses"),
            NodeKey::from_bytes(&[7; 32]),
        );
        let service = OriginService::new(server.clone(), node).with_pack_limit(limit);
        let remote = Remote::Local(Box::new(service));
        Self {
            _dir: dir,
            store,
            remote,
        }
    }

    fn sync(&self) -> Sync<'_> {
        Sync::new(
            &self.store,
            &self.remote,
            "laptop".parse().expect("the text parses"),
            "user:ada".parse().expect("the text parses"),
        )
        .expect("the repositories match")
    }

    /// Writes a revision of `change` with `files` on `base`, with every object
    /// it needs.
    fn revision(
        &self,
        change: u8,
        predecessors: &[RevisionId],
        base: Base,
        files: &[(&str, &str)],
    ) -> RevisionId {
        let mut objects: Vec<_> = files
            .iter()
            .map(|(_, content)| EncodedObject::blob(content.as_bytes()))
            .collect();
        let description = EncodedObject::attachment(b"work");
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change: ChangeId::from_bytes([change; 16]),
            predecessors: predecessors.to_vec(),
            base,
            deps: Vec::new(),
            snapshot: build(&self.store, files),
            description: description.id().into(),
            author: "user:ada".parse().expect("the text parses"),
        }
        .encode();
        objects.extend([description, revision.clone()]);
        self.store
            .write_all(&objects)
            .expect("the objects are stored");
        revision.id().into()
    }
}

fn main_tip(store: &Store) -> Base {
    Base::Acceptance(
        store
            .head(&TargetName::MAIN)
            .expect("the head is read")
            .expect("the target has a head")
            .acceptance,
    )
}

/// Writes to `store` a snapshot of a `policy.toml` that makes `key` the key
/// of `node:queue`, the authority of `policy`.
fn policy_snapshot(store: &Store, key: &NodeKey) -> TreeId {
    let policy = format!(
        "[nodes]\nqueue = \"{}\"\n[targets.policy]\nauthority = \"node:queue\"\n{MAIN_RULES}",
        key.public()
    );
    let (file, tree) = Policy::snapshot(&policy);
    store
        .write_all(&[file, tree.clone()])
        .expect("the objects are stored");
    tree.id().into()
}

/// Appends to `policy` on `server` an acceptance of the same policy.
fn change_policy(server: &Repo) {
    append_policy(
        server,
        policy_snapshot(&server.store, &NodeKey::from_bytes(&[7; 32])),
    );
}

/// Appends to `policy` on `server` an acceptance of the snapshot `state`.
fn append_policy(server: &Repo, state: TreeId) {
    let tip = server.tip(&TargetName::POLICY);
    let key = NodeKey::from_bytes(&[7; 32]);
    let policy = AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: TargetName::POLICY.id(),
        seq: tip.seq + 1,
        prev: Some(tip.acceptance),
        state,
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: Some(tip.acceptance),
    }
    .sign(&key);
    server
        .store
        .append(&TargetName::POLICY, &policy)
        .expect("the policy is appended");
}

#[test]
fn fetches_verified_chains_and_what_they_landed_but_not_snapshots() {
    let server = Repo::new(MAIN_RULES);
    let landed = server.change_on_main(1, &[("a", "a"), ("b", "b")]);
    let result = server
        .annotations()
        .issue(&ci_test(landed, "node:ci"), None)
        .expect("the annotation is issued");
    server.land(1);
    let client = Client::new(&server);

    let advanced = client
        .sync()
        .fetch_chains(&[])
        .expect("the chains are fetched");
    assert_eq!(advanced.len(), 1, "`policy` is always followed");
    let advanced = client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    assert_eq!(advanced[0].to, server.tip(&TargetName::MAIN));
    assert_eq!(
        client
            .store
            .log(&TargetName::MAIN)
            .expect("the log is read"),
        [server.tip(&TargetName::MAIN).acceptance]
    );
    assert!(
        client
            .store
            .contains(landed.into())
            .expect("the store answers"),
        "what landed comes"
    );
    assert!(
        client
            .store
            .contains(result.into())
            .expect("the store answers"),
        "with the records of its change"
    );
    assert!(Policy::in_force(&client.store).is_ok(), "the policy too");

    let state = client
        .store
        .get(server.tip(&TargetName::MAIN).acceptance)
        .expect("the record is stored")
        .body()
        .state;
    assert!(
        !client
            .store
            .contains(state.into())
            .expect("the store answers"),
        "snapshots are lazy"
    );
    let acceptance = server.tip(&TargetName::MAIN).acceptance;
    let tip = RecordId::Acceptance(acceptance);
    let blob = EncodedObject::blob(b"a").id();
    client
        .sync()
        .need_trees(tip, &[])
        .expect("the tree is fetched");
    assert!(
        client
            .store
            .contains(state.into())
            .expect("the store answers")
    );
    client
        .sync()
        .fetch_paths(tip, vec![RepoPath::new("b").expect("valid path")])
        .expect("one file is fetched");
    assert!(
        client
            .store
            .contains(EncodedObject::blob(b"b").id())
            .expect("the store answers")
    );
    assert!(!client.store.contains(blob).expect("the store answers"));
    assert!(client.sync().need(tip, &[]).expect("the need is computed"));
    assert!(client.store.contains(blob).expect("the store answers"));
    assert!(
        !client.sync().need(tip, &[]).expect("the need is computed"),
        "once"
    );
    assert_eq!(
        client
            .store
            .diff(state, state)
            .expect("the diff is computed"),
        []
    );
    assert_eq!(
        client
            .sync()
            .fetch_chains(&[])
            .expect("the chains are fetched"),
        []
    );
}

#[test]
fn a_node_that_holds_nothing_of_a_chain_fetches_only_its_tip() {
    let server = Repo::new(MAIN_RULES);
    let first = server.change_on_main(1, &[("a", "a")]);
    server.land(1);
    let previous = server.tip(&TargetName::POLICY).acceptance;
    change_policy(&server);
    let second = server.change_on_main(2, &[("b", "b")]);
    server.land(2);
    let client = Client::new(&server);

    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    for target in [TargetName::POLICY, TargetName::MAIN] {
        let tip = server.tip(&target).acceptance;
        assert_eq!(client.store.log(&target).expect("the log is read"), [tip]);
    }
    assert!(
        client
            .store
            .contains(previous.into())
            .expect("the store answers"),
        "the previous policy is verified and stored outside the tip log"
    );
    let peer = Client::answered_in_parts(&client.store, Pack::LIMIT);
    peer.sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    assert_eq!(
        peer.store.log(&TargetName::MAIN).expect("the log is read"),
        client
            .store
            .log(&TargetName::MAIN)
            .expect("the log is read"),
        "a clone can be cloned from"
    );
    assert!(
        client
            .store
            .contains(second.into())
            .expect("the store answers")
    );
    assert!(
        !client
            .store
            .contains(first.into())
            .expect("the store answers"),
        "what landed before the tip stays on the remote"
    );

    server.change_on_main(3, &[("c", "c")]);
    server.land(3);
    client
        .sync()
        .fetch_chains(&[])
        .expect("the chains are fetched");
    let main = server
        .store
        .log(&TargetName::MAIN)
        .expect("the log is read");
    assert_eq!(
        client
            .store
            .log(&TargetName::MAIN)
            .expect("the log is read"),
        main[2..]
    );
}

#[test]
fn a_promotion_brings_what_it_landed_even_if_held() {
    let feature = TargetName::new("feature").expect("the name is valid");
    let server = Repo::new(&format!(
        "{MAIN_RULES}[targets.feature]\nauthority = \"node:queue\"\n"
    ));
    server
        .queue()
        .create_target(&feature, &TargetName::MAIN)
        .expect("the target is created");
    let base = Base::Acceptance(server.tip(&feature).acceptance);
    let landed = server.revision(1, &[], base, &[("a", "a")]);
    server
        .queue()
        .land_change(
            &mut server.annotations(),
            ChangeId::from_bytes([1; 16]),
            &feature,
        )
        .expect("the change lands");
    let base = Base::Acceptance(server.tip(&feature).acceptance);
    server.revision(2, &[], base, &[("a", "a"), ("b", "b")]);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    client
        .sync()
        .fetch_changes(&[ChangeId::from_bytes([2; 16])])
        .expect("the changes are fetched");
    assert!(
        !client
            .store
            .contains(landed.into())
            .expect("the store answers"),
        "a revision's base comes alone"
    );

    server
        .queue()
        .land_target(&mut server.annotations(), &feature, &TargetName::MAIN)
        .expect("the target lands");
    client
        .sync()
        .fetch_chains(&[])
        .expect("the chains are fetched");
    assert!(
        client
            .store
            .contains(landed.into())
            .expect("the store answers")
    );
}

impl Client {
    /// Fetches `targets`, pulls every held snapshot of `source` and `onto`, and
    /// lands `source` onto `onto` as `node:queue`.
    fn fetch_and_land(
        &self,
        targets: &[TargetName],
        source: &TargetName,
        onto: &TargetName,
    ) -> Result<origin_shared::landing::Landing, crate::queue::LandError> {
        self.sync()
            .fetch_chains(targets)
            .expect("the chains are fetched");
        for target in [onto, source] {
            for id in self.store.log(target).expect("the log is read") {
                self.sync()
                    .need(RecordId::Acceptance(id), &[])
                    .expect("the snapshot is fetched");
            }
        }
        let key = NodeKey::from_bytes(&[7; 32]);
        crate::queue::Queue::new(&self.store, &key, "queue".parse().expect("the text parses"))
            .land_target(
                &mut Annotations::open(&self.store).expect("the annotations open"),
                source,
                onto,
            )
    }
    /// Returns the held sequence range of `target`.
    fn held(&self, target: &TargetName) -> Option<std::ops::RangeInclusive<u64>> {
        self.store
            .held(target.id())
            .expect("the held range is read")
    }

    /// Returns the tip snapshot of `target`.
    fn state_of(&self, target: &TargetName) -> TreeId {
        let head = self
            .store
            .head(target)
            .expect("the head is read")
            .expect("the target exists")
            .acceptance;
        self.store
            .get(head)
            .expect("the record is stored")
            .body()
            .state
    }
}

#[test]
fn landing_a_target_merges_when_a_base_is_held_and_refuses_without_one() {
    let feature = TargetName::new("feature").expect("the name is valid");
    let stack = TargetName::new("stack").expect("the name is valid");
    let server = Repo::new(&format!(
        "{MAIN_RULES}[targets.feature]\nauthority = \"node:queue\"\n\
         [targets.stack]\nauthority = \"node:queue\"\n"
    ));
    server.change_on_main(1, &[("keep", "k"), ("delete", "d")]);
    server.land(1);
    let authority = Client::new(&server);
    authority
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");

    let land_on = |change: u8, target: &TargetName, files: &[(&str, &str)]| {
        let base = Base::Acceptance(server.tip(target).acceptance);
        server.revision(change, &[], base, files);
        let id = ChangeId::from_bytes([change; 16]);
        server
            .queue()
            .land_change(&mut server.annotations(), id, target)
            .expect("the change lands");
    };
    server
        .queue()
        .create_target(&feature, &TargetName::MAIN)
        .expect("the target is created");
    server.change_on_main(2, &[("from_main", "m")]);
    server.land(2);
    land_on(3, &feature, &[("keep", "k"), ("delete", "d"), ("new", "n")]);
    server
        .queue()
        .land_target(&mut server.annotations(), &TargetName::MAIN, &feature)
        .expect("the target lands");
    land_on(4, &TargetName::MAIN, &[("keep", "k"), ("from_main", "m")]);
    let feature_files = [
        ("keep", "k"),
        ("delete", "d"),
        ("from_main", "m"),
        ("new", "n"),
        ("new2", "2"),
    ];
    land_on(5, &feature, &feature_files);
    server
        .queue()
        .create_target(&stack, &feature)
        .expect("the target is created");
    land_on(6, &stack, &[("keep", "k"), ("stack", "s")]);

    let landed = authority
        .fetch_and_land(
            &[stack.clone(), feature.clone()],
            &feature,
            &TargetName::MAIN,
        )
        .expect("the target lands");
    assert_eq!(authority.held(&stack), Some(0..=1));
    assert!(
        matches!(landed, origin_shared::landing::Landing::Landed { .. }),
        "{landed:?}"
    );
    let expected = [
        ("keep", "k"),
        ("from_main", "m"),
        ("new", "n"),
        ("new2", "2"),
    ];
    assert_eq!(
        authority.state_of(&TargetName::MAIN),
        build(&authority.store, &expected)
    );

    let late = Client::new(&server);
    let error = late
        .fetch_and_land(
            &[TargetName::MAIN, feature.clone()],
            &feature,
            &TargetName::MAIN,
        )
        .expect_err("landing without a held merge base fails");
    assert!(
        matches!(
            &error,
            crate::queue::LandError::IncompleteHistory { from, onto }
                if *from == feature && *onto == TargetName::MAIN
        ),
        "{error}"
    );

    server
        .queue()
        .land_target(&mut server.annotations(), &TargetName::MAIN, &feature)
        .expect("the target lands");
    let empty = Client::new(&server);
    empty
        .sync()
        .fetch_chains(&[TargetName::MAIN, feature.clone()])
        .expect("the chains are fetched");
    assert_eq!(empty.held(&feature), Some(4..=4));
}

#[test]
fn following_a_target_previously_landed_onto_a_held_target_keeps_its_chain() {
    let release = TargetName::new("release").expect("the name is valid");
    let feature = TargetName::new("feature").expect("the name is valid");
    let server = Repo::new(&format!(
        "{MAIN_RULES}[targets.release]\nauthority = \"node:queue\"\n\
         [targets.feature]\nauthority = \"node:queue\"\n"
    ));
    let authority = Client::new(&server);
    authority
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");

    server
        .queue()
        .create_target(&release, &TargetName::MAIN)
        .expect("the target is created");
    server
        .queue()
        .create_target(&feature, &release)
        .expect("the target is created");
    let base = Base::Acceptance(server.tip(&feature).acceptance);
    server.revision(1, &[], base, &[("f1", "1")]);
    server
        .queue()
        .land_change(
            &mut server.annotations(),
            ChangeId::from_bytes([1; 16]),
            &feature,
        )
        .expect("the change lands");
    server
        .queue()
        .land_target(&mut server.annotations(), &feature, &TargetName::MAIN)
        .expect("the target lands");
    server.change_on_main(2, &[("m2", "2")]);
    server.land(2);
    let base = Base::Acceptance(server.tip(&feature).acceptance);
    server.revision(3, &[], base, &[("f1", "1"), ("f2", "2")]);
    server
        .queue()
        .land_change(
            &mut server.annotations(),
            ChangeId::from_bytes([3; 16]),
            &feature,
        )
        .expect("the change lands");

    let landed = authority
        .fetch_and_land(std::slice::from_ref(&feature), &feature, &TargetName::MAIN)
        .expect("the target lands");
    assert_eq!(
        authority
            .store
            .held(feature.id())
            .expect("the held range is read"),
        Some(1..=2)
    );
    assert!(
        matches!(landed, origin_shared::landing::Landing::Landed { .. }),
        "{landed:?}"
    );
}

#[test]
fn acceptances_that_do_not_verify_are_refused() {
    let server = Repo::new(MAIN_RULES);
    let tip = server.tip(&TargetName::MAIN);
    let state = server
        .store
        .get(tip.acceptance)
        .expect("the record is stored")
        .body()
        .state;
    let forged = AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: TargetName::MAIN.id(),
        seq: 1,
        prev: Some(tip.acceptance),
        state,
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: Some(server.tip(&TargetName::POLICY).acceptance),
    }
    .sign(&NodeKey::from_bytes(&[8; 32]));
    server
        .store
        .append(&TargetName::MAIN, &forged)
        .expect("the record is appended");
    let client = Client::new(&server);

    let error = client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect_err("the fetch is refused");
    assert!(
        matches!(
            &error,
            SyncError::Unverified {
                seq: 1,
                why: Unverified::Signature(_),
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(
        client
            .store
            .head(&TargetName::MAIN)
            .expect("the head is read"),
        None,
        "nothing of the chain was appended"
    );
}

#[test]
fn only_the_chain_of_policy_governs() {
    let server = Repo::new(MAIN_RULES);
    let genesis = server.tip(&TargetName::POLICY).acceptance;
    change_policy(&server);
    change_policy(&server);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let append_main = |policy: AcceptanceId, key: &NodeKey| {
        let tip = server.tip(&TargetName::MAIN);
        let acceptance = AcceptanceBody {
            timestamp: origin_shared::Timestamp::now(),
            target: TargetName::MAIN.id(),
            seq: tip.seq + 1,
            prev: Some(tip.acceptance),
            state: server
                .store
                .get(tip.acceptance)
                .expect("the record is stored")
                .body()
                .state,
            path_changes: origin_shared::object::PathChanges::Unknown,
            landed: Vec::new(),
            evidence: Vec::new(),
            policy: Some(policy),
        }
        .sign(key);
        server
            .store
            .append(&TargetName::MAIN, &acceptance)
            .expect("the record is appended");
        tip
    };
    append_main(genesis, &NodeKey::from_bytes(&[7; 32]));
    client
        .sync()
        .fetch_chains(&[])
        .expect("the chains are fetched");
    assert_eq!(
        client
            .store
            .head(&TargetName::MAIN)
            .expect("the head is read"),
        Some(server.tip(&TargetName::MAIN)),
        "a policy the chain of `policy` leads back to governs"
    );
    let attacker = NodeKey::from_bytes(&[8; 32]);
    let fake = AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: TargetName::POLICY.id(),
        seq: 0,
        prev: None,
        state: policy_snapshot(&server.store, &attacker),
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: None,
    }
    .sign(&attacker);
    let fake_id: AcceptanceId = fake.encode().id().into();
    server
        .store
        .write_all(&[fake.encode()])
        .expect("the objects are stored");
    server.revision(9, &[], Base::Acceptance(fake_id), &[("a", "a")]);
    client
        .sync()
        .fetch_changes(&[ChangeId::from_bytes([9; 16])])
        .expect("the changes are fetched");
    assert!(
        client
            .store
            .contains(fake_id.into())
            .expect("the store answers")
    );

    let tip = append_main(fake_id, &attacker);
    let error = client
        .sync()
        .fetch_chains(&[])
        .expect_err("the fetch is refused");
    assert!(
        matches!(
            error,
            SyncError::Unverified { why: Unverified::OffChain(id), .. } if id == fake_id
        ),
        "{error}"
    );
    assert_eq!(
        client
            .store
            .head(&TargetName::MAIN)
            .expect("the head is read"),
        Some(tip)
    );
}

#[test]
fn a_policy_advance_needs_a_usable_policy_snapshot() {
    let server = Repo::new(MAIN_RULES);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[])
        .expect("the policy is fetched");
    let policy = TargetName::POLICY;
    let before = server.tip(&policy);
    append_policy(&server, build(&server.store, &[]));
    let error = client
        .sync()
        .fetch_chains(&[])
        .expect_err("the snapshot has no policy");
    assert!(
        matches!(
            error,
            SyncError::Unverified {
                why: Unverified::NoPolicy,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(
        client.store.head(&policy).expect("the head is read"),
        Some(before)
    );
}

#[test]
fn each_acceptance_of_policy_is_governed_by_the_one_before() {
    let extended_by_the_old_key = |names_genesis: bool| {
        let server = Repo::new(MAIN_RULES);
        let client = Client::new(&server);
        client
            .sync()
            .fetch_chains(&[])
            .expect("the chains are fetched");
        let genesis = server.tip(&TargetName::POLICY).acceptance;
        let old = NodeKey::from_bytes(&[7; 32]);
        let rotation = AcceptanceBody {
            timestamp: origin_shared::Timestamp::now(),
            target: TargetName::POLICY.id(),
            seq: 1,
            prev: Some(genesis),
            state: policy_snapshot(&server.store, &NodeKey::from_bytes(&[8; 32])),
            path_changes: origin_shared::object::PathChanges::Unknown,
            landed: Vec::new(),
            evidence: Vec::new(),
            policy: Some(genesis),
        }
        .sign(&old);
        server
            .store
            .append(&TargetName::POLICY, &rotation)
            .expect("the record is appended");
        client
            .sync()
            .fetch_chains(&[])
            .expect("the chains are fetched");
        let rotation: AcceptanceId = rotation.encode().id().into();
        let reverted = AcceptanceBody {
            timestamp: origin_shared::Timestamp::now(),
            target: TargetName::POLICY.id(),
            seq: 2,
            prev: Some(rotation),
            state: build(&server.store, &[]),
            path_changes: origin_shared::object::PathChanges::Unknown,
            landed: Vec::new(),
            evidence: Vec::new(),
            policy: Some(if names_genesis { genesis } else { rotation }),
        }
        .sign(&old);
        server
            .store
            .append(&TargetName::POLICY, &reverted)
            .expect("the record is appended");
        client
            .sync()
            .fetch_chains(&[])
            .expect_err("the fetch is refused")
    };
    let error = extended_by_the_old_key(true);
    assert!(
        matches!(
            error,
            SyncError::Unverified {
                seq: 2,
                why: Unverified::Policy(PolicyError::NotPredecessor(2)),
                ..
            }
        ),
        "{error}"
    );
    let error = extended_by_the_old_key(false);
    assert!(
        matches!(
            error,
            SyncError::Unverified {
                seq: 2,
                why: Unverified::Signature(_),
                ..
            }
        ),
        "{error}"
    );
}

#[test]
fn the_log_must_reach_and_agree_with_the_advertised_tip() {
    let policy = TargetName::POLICY;
    let log = Repo::new(MAIN_RULES);
    let advertised = Repo::new(MAIN_RULES);
    change_policy(&log);
    let [at_one, at_two] = [Client::new(&log), Client::new(&log)];
    for client in [&at_one, &at_two] {
        client
            .sync()
            .fetch_chains(&[])
            .expect("the chains are fetched");
    }
    let held = log.tip(&policy);
    change_policy(&log);
    at_two
        .sync()
        .fetch_chains(&[])
        .expect("the chains are fetched");
    let conflicts = [(); 2].map(|()| {
        append_policy(
            &advertised,
            policy_snapshot(&advertised.store, &NodeKey::from_bytes(&[8; 32])),
        );
        advertised.tip(&policy)
    });
    let ahead = Repo::new(MAIN_RULES);
    for _ in 0..3 {
        change_policy(&ahead);
    }
    let ahead = ahead.tip(&policy);
    let fresh = Client::new(&log);
    let fetch = |client: &Client, theirs| {
        let sync = client.sync();
        let chain = sync.chain(policy.clone(), theirs, false)?;
        sync.verify(chain.as_slice())?;
        Ok::<_, SyncError>(chain.map(|chain| chain.to.seq))
    };
    assert_eq!(
        fetch(&fresh, held).expect("a remote that advanced since is followed"),
        Some(2)
    );
    for client in [&at_one, &at_two] {
        let error = fetch(client, conflicts[0]).expect_err("the tip isn't on the chain here");
        assert!(matches!(error, SyncError::Diverged(_)), "{error}");
    }
    let error = fetch(&at_one, conflicts[1]).expect_err("the log disagrees with the tip");
    assert!(
        matches!(
            error,
            SyncError::Unverified {
                seq: 2,
                why: Unverified::Id(_),
                ..
            }
        ),
        "{error}"
    );
    for client in [&at_one, &fresh] {
        let error = fetch(client, ahead).expect_err("the log stops before the tip");
        assert!(
            matches!(
                error,
                SyncError::Unverified {
                    why: Unverified::Order,
                    ..
                }
            ),
            "{error}"
        );
    }
}

#[test]
fn acceptances_fetched_before_their_chain_advance_it_once_appended() {
    let server = Repo::new(MAIN_RULES);
    server.change_on_main(1, &[("a", "a")]);
    server.land(1);
    let release = TargetName::new("release").expect("the name is valid");
    server
        .queue()
        .create_target(&release, &TargetName::MAIN)
        .expect("the target is created");
    let main_tip = server.tip(&TargetName::MAIN).acceptance;
    let client = Client::new(&server);
    let events = Events::new(&client.store);

    client
        .sync()
        .fetch_chains(&[release])
        .expect("the chains are fetched");
    assert!(
        client
            .store
            .contains(main_tip.into())
            .expect("the store answers")
    );
    let advanced = |cursor| {
        let page = events
            .after(cursor, &Filter::default(), usize::MAX)
            .expect("the events are read");
        let main: Vec<u64> = page
            .events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::TargetAdvanced { target, seq, .. } if *target == TargetName::MAIN => {
                    Some(*seq)
                }
                _ => None,
            })
            .collect();
        (main, page.next)
    };
    let (main, cursor) = advanced(0);
    assert!(main.is_empty(), "not followed, so nothing advanced");

    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    assert_eq!(
        advanced(cursor).0,
        [1],
        "the acceptance held before advances `main` too, once appended"
    );
}

#[test]
fn fetches_the_records_of_changes() {
    let server = Repo::new(MAIN_RULES);
    let first = server.change_on_main(1, &[("a", "a")]);
    let annotations = server.annotations();
    annotations
        .issue(&ci_test(first, "node:ci"), None)
        .expect("the annotation is issued");
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");

    let fetched = client
        .sync()
        .fetch_changes(&[ChangeId::from_bytes([1; 16])])
        .expect("the changes are fetched");
    assert_eq!(
        fetched,
        Fetched {
            revisions: 1,
            statements: 1
        }
    );
    assert!(
        client
            .store
            .contains(first.into())
            .expect("the store answers")
    );
    let again = client
        .sync()
        .fetch_changes(&[ChangeId::from_bytes([1; 16])])
        .expect("the changes are fetched");
    assert_eq!(again, Fetched::default());
}

#[test]
fn pushes_revisions_snapshots_and_statements() {
    let server = Repo::new(MAIN_RULES);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let base = main_tip(&client.store);
    let first = client.revision(1, &[], base, &[("a", "1"), ("b", "1")]);
    let second = client.revision(1, &[first], base, &[("a", "2"), ("b", "1")]);
    let statement = ci_test(second, "user:ada").encode();
    client
        .store
        .write_all(std::slice::from_ref(&statement))
        .expect("the objects are stored");

    let change = ChangeId::from_bytes([1; 16]);
    let pushed = client.sync().push(&[change]).expect("the push is accepted");
    assert_eq!((pushed.revisions, pushed.statements), (2, 1), "{pushed:?}");
    assert_eq!(
        pushed.objects,
        2 + 1 + 1 + 2 + 2,
        "the revisions, their description, the statement, two trees and two blobs"
    );
    for id in [first.into(), second.into(), statement.id()] {
        assert!(server.store.contains(id).expect("the store answers"));
    }
    assert_eq!(
        client.sync().push(&[change]).expect("the push is accepted"),
        Pushed::default()
    );
}

#[test]
fn pushes_statements_after_those_they_need() {
    let server = Repo::new(MAIN_RULES);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let base = main_tip(&client.store);
    let first = client.revision(1, &[], base, &[("a", "1")]);
    let second = client.revision(1, &[first], base, &[("a", "2")]);
    let pass = ci_test(first, "user:ada");
    let fail = Statement {
        subject: RecordId::Revision(second),
        verdict: Some(Verdict::Fail),
        supersedes: Some(pass.encode().id().into()),
        ..pass.clone()
    };
    client
        .store
        .write_all(&[fail.encode(), pass.encode()])
        .expect("the objects are stored");

    let change = ChangeId::from_bytes([1; 16]);
    let pushed = client.sync().push(&[change]).expect("the push is accepted");
    assert_eq!((pushed.statements, &pushed.unsent[..]), (2, &[][..]));
    for statement in [&pass, &fail] {
        assert!(
            server
                .store
                .contains(statement.encode().id())
                .expect("the store answers")
        );
    }

    let other = client.revision(2, &[], base, &[("b", "1")]);
    let old = ci_test(other, "user:ada");
    let newer = Statement {
        supersedes: Some(old.encode().id().into()),
        ..fail.clone()
    };
    client
        .store
        .write_all(&[old.encode(), newer.encode()])
        .expect("the objects are stored");
    let pushed = client.sync().push(&[change]).expect("the push is accepted");
    assert_eq!(pushed.statements, 0);
    assert_eq!(pushed.unsent, [StatementId::from(newer.encode().id())]);

    client
        .sync()
        .push(&[ChangeId::from_bytes([2; 16])])
        .expect("the push is accepted");
    let pushed = client.sync().push(&[change]).expect("the push is accepted");
    assert_eq!((pushed.statements, &pushed.unsent[..]), (1, &[][..]));
    assert!(
        server
            .store
            .contains(newer.encode().id())
            .expect("the store answers")
    );
}

#[test]
fn a_push_never_sends_a_result_without_its_replacement() {
    let server = Repo::new(MAIN_RULES);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let base = main_tip(&client.store);
    let revision = client.revision(1, &[], base, &[("a", "1")]);
    let pass = ci_test(revision, "user:ada");
    let other = client.revision(2, &[], base, &[("b", "1")]);
    let original = Statement {
        verdict: Some(Verdict::Fail),
        ..ci_test(other, "user:ada")
    };
    let fail = Statement {
        subject: RecordId::Revision(revision),
        supersedes: Some(pass.encode().id().into()),
        promoted_from: Some(original.encode().id().into()),
        ..original.clone()
    };
    client
        .store
        .write_all(&[pass.encode(), original.encode(), fail.encode()])
        .expect("the objects are stored");

    let change = ChangeId::from_bytes([1; 16]);
    let pushed = client.sync().push(&[change]).expect("the push is accepted");
    assert_eq!(pushed.statements, 0, "{pushed:?}");
    let mut unsent = pushed.unsent;
    unsent.sort_unstable();
    let mut held: Vec<StatementId> = [&fail, &pass]
        .map(|statement| statement.encode().id().into())
        .into();
    held.sort_unstable();
    assert_eq!(unsent, held);
    assert!(
        !server
            .store
            .contains(pass.encode().id())
            .expect("the store answers")
    );
}

#[test]
fn transfers_go_in_parts_in_dependency_order() {
    let server = Repo::new(MAIN_RULES);
    let limit = 200;
    let client = Client::answered_in_parts(&server.store, limit);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let base = main_tip(&client.store);
    let files: Vec<(String, String)> = (0..20)
        .map(|i| (format!("src/{}/{i}", i % 3), format!("content {i}")))
        .collect();
    let files: Vec<_> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let first = client.revision(1, &[], base, &files);
    let second = client.revision(1, &[first], base, &files[1..]);
    let statement = ci_test(second, "user:ada").encode();
    client
        .store
        .write_all(std::slice::from_ref(&statement))
        .expect("the objects are stored");
    let change = ChangeId::from_bytes([1; 16]);
    let pushed = client
        .sync()
        .with_pack_limit(limit)
        .push(&[change])
        .expect("the push is accepted");
    assert_eq!((pushed.revisions, pushed.statements), (2, 1));

    let other = Client::answered_in_parts(&server.store, limit);
    other
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let fetched = other
        .sync()
        .fetch_changes(&[change])
        .expect("the changes are fetched");
    assert_eq!(
        fetched,
        Fetched {
            revisions: 2,
            statements: 1
        }
    );
    let record = RecordId::Revision(first);
    let request = FetchSnapshot::whole(record);
    let part = other
        .remote
        .snapshot(&request)
        .expect("the snapshot is taken");
    assert!(part.more && part.pack.objects.len() < 10, "{part:?}");
    assert!(
        other
            .sync()
            .need(record, &[])
            .expect("the need is computed")
    );
    let snapshot = other
        .store
        .snapshot_of(record)
        .expect("the snapshot is stored")
        .expect("the snapshot exists");
    let empty = build(&other.store, &[]);
    assert_eq!(
        other
            .store
            .diff(empty, snapshot)
            .expect("the diff is computed")
            .len(),
        20
    );
}

#[test]
fn fetched_revisions_are_written_after_what_they_need() {
    let server = Repo::new(MAIN_RULES);
    let first = server.change_on_main(1, &[("a", "a")]);
    let revision = server
        .store
        .read(first.into())
        .expect("the object is stored");
    let records = [
        revision,
        ci_test(first, "node:ci").encode(),
        EncodedObject::blob(b"x"),
    ];
    let layers = Sync::layers(records.to_vec())
        .map(|layer| layer.iter().map(EncodedObject::id).collect::<Vec<_>>());
    let [revision, statement, needed] = records.map(|record| vec![record.id()]);
    assert_eq!(layers, [needed, statement, revision]);
}

#[test]
fn interrupted_snapshot_fetches_are_fetched_again() {
    let server = Repo::new(MAIN_RULES);
    let revision = server.change_on_main(1, &[("src/a", "a")]);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    client
        .sync()
        .fetch_changes(&[ChangeId::from_bytes([1; 16])])
        .expect("the changes are fetched");
    let record = RecordId::Revision(revision);
    let snapshot = client
        .store
        .snapshot_of(record)
        .expect("the snapshot is stored")
        .expect("the snapshot exists");
    let empty = build(&client.store, &[]);

    let batch = client.store.batch();
    let fetching = client
        .store
        .fetching(snapshot, &batch)
        .expect("the snapshot is fetched");
    batch
        .stage_all(&[server
            .store
            .read(snapshot.into())
            .expect("the object is stored")])
        .expect("the object is staged");
    batch.commit().expect("the commit is made");
    drop(fetching);
    assert!(!client.store.holds(snapshot).expect("the lease is held"));
    assert!(
        client
            .sync()
            .need(record, &[])
            .expect("the need is computed"),
        "fetched again"
    );
    assert!(client.store.holds(snapshot).expect("the lease is held"));
    assert_eq!(
        client
            .store
            .diff(empty, snapshot)
            .expect("the diff is computed")
            .len(),
        1
    );
    let src = Snapshots::new(&client.store)
        .entry_at(snapshot, &RepoPath::new("src").expect("the path is valid"))
        .expect("the snapshot reads")
        .expect("the entry exists");
    client
        .store
        .remove(&[src.id])
        .expect("the entry is removed");
    assert!(client.store.diff(empty, snapshot).is_err());
    client.sync().repair(record).expect("the sync answers");
    assert_eq!(
        client
            .store
            .diff(empty, snapshot)
            .expect("the diff is computed")
            .len(),
        1
    );
}

#[test]
fn the_remote_events_say_which_changes_moved() {
    let server = Repo::new(MAIN_RULES);
    let first = server.change_on_main(1, &[("a", "a")]);
    let second = server.change_on_main(2, &[("b", "b")]);
    let client = Client::new(&server);
    let both = [1, 2].map(|change| ChangeId::from_bytes([change; 16]));
    client
        .sync()
        .fetch_changes(&both)
        .expect("the changes are fetched");
    let moved = client.sync().moved(None).expect("the sync answers");
    assert_eq!(moved.changes, None, "without a cursor, any change may have");
    let cursor = moved.cursor;
    let nothing = client
        .sync()
        .moved(Some(&cursor))
        .expect("the sync answers");
    assert_eq!(nothing.changes, Some(HashSet::new()));
    assert_eq!(nothing.cursor, cursor);

    let annotations = server.annotations();
    let result = annotations
        .issue(&ci_test(second, "node:ci"), None)
        .expect("the annotation is issued");
    let flaky = Statement {
        subject: RecordId::Statement(result),
        kind: "flaky".parse().expect("the text parses"),
        verdict: None,
        inputs: None,
        ..ci_test(second, "user:ada")
    };
    annotations
        .issue(&flaky, None)
        .expect("the annotation is issued");
    let tip = main_tip(&server.store);
    server.revision(1, &[first], tip, &[("a", "again")]);
    let moved = client
        .sync()
        .moved(Some(&cursor))
        .expect("the sync answers");
    assert_eq!(moved.changes, Some(HashSet::from(both)));
    assert!(moved.cursor.next > cursor.next);
}

#[test]
fn pushes_refuse_stale_changes_and_bases_the_remote_lacks() {
    let server = Repo::new(MAIN_RULES);
    let shared = server.change_on_main(1, &[("a", "a")]);
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    let change = ChangeId::from_bytes([1; 16]);
    client
        .sync()
        .fetch_changes(&[change])
        .expect("the changes are fetched");

    let base = main_tip(&client.store);
    let ours = client.revision(1, &[shared], base, &[("a", "ours")]);
    let theirs = server.revision(1, &[shared], base, &[("a", "theirs")]);
    let error = client
        .sync()
        .push(&[change])
        .expect_err("the push is refused");
    assert!(
        matches!(error, SyncError::Stale { change: c, head } if c == change && head == theirs),
        "{error}"
    );
    assert!(
        !server
            .store
            .contains(ours.into())
            .expect("the store answers"),
        "nothing was sent"
    );

    let local = TargetName::new("local").expect("the name is valid");
    let key = NodeKey::from_bytes(&[9; 32]);
    let genesis = AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: local.id(),
        seq: 0,
        prev: None,
        state: build(&client.store, &[]),
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: None,
    }
    .sign(&key);
    client
        .store
        .append(&local, &genesis)
        .expect("the record is appended");
    let on_local = Base::Acceptance(genesis.encode().id().into());
    client.revision(2, &[], on_local, &[("b", "b")]);
    let error = client
        .sync()
        .push(&[ChangeId::from_bytes([2; 16])])
        .expect_err("the push is refused");
    assert!(
        matches!(&error, SyncError::Unshared { target: Some(target), .. } if *target == local),
        "{error}"
    );
}

#[test]
fn each_part_of_a_push_expects_the_heads_the_parts_before_left() {
    let change = ChangeId::from_bytes([1; 16]);
    let [r0, r1, r2] = [1, 2, 3].map(|n| RevisionId::from(ObjectId::from_bytes([n; 32])));
    let mut transfer = Transfer {
        heads: HashMap::from([(change, vec![r0])]),
        revisions: HashMap::from([
            (r1.into(), (change, vec![r0])),
            (r2.into(), (change, vec![r1])),
        ]),
        ..Transfer::default()
    };
    let expected = |heads: Vec<RevisionId>| vec![Expected { change, heads }];
    assert_eq!(transfer.expect(&[r1.into()]), expected(vec![r0]));
    assert_eq!(transfer.expect(&[r2.into()]), expected(vec![r1]));
    assert_eq!(transfer.expect(&[]), []);
}

#[test]
fn revisions_go_with_their_reserved_statements() {
    let [first, second] = [1, 2].map(|n| RevisionId::from(ObjectId::from_bytes([n; 32])));
    let revision = |change| Revision {
        timestamp: origin_shared::Timestamp(0),
        work: origin_shared::object::work::Work::Snapshot,
        change: ChangeId::from_bytes([change; 16]),
        predecessors: Vec::new(),
        base: Base::Revision(first),
        deps: Vec::new(),
        snapshot: TreeId::from(ObjectId::from_bytes([3; 32])),
        description: ObjectId::from_bytes([4; 32]).into(),
        author: "user:ada".parse().expect("the text parses"),
    };
    let conflict = Statement {
        kind: Kind::CONFLICT,
        ..ci_test(first, "user:ada")
    };
    let result = ci_test(first, "user:ada");
    let abandon = Statement {
        kind: Kind::ABANDON,
        ..ci_test(second, "user:ada")
    };
    let listing = Statement {
        supersedes: Some(conflict.encode().id().into()),
        ..Statement {
            kind: Kind::CONFLICT,
            ..ci_test(second, "user:ada")
        }
    };
    let statements: Vec<_> = [conflict, result, abandon, listing]
        .into_iter()
        .map(|statement| (statement.encode().id().into(), statement))
        .collect();
    let [conflict, result, abandon, listing] =
        [0, 1, 2, 3].map(|at| ObjectId::from(statements[at].0));
    let mut transfer = Transfer::default();
    let others = transfer.add_revisions(&[(first, revision(1)), (second, revision(2))], statements);
    assert_eq!(
        others
            .iter()
            .map(|&(id, _)| id.into())
            .collect::<Vec<ObjectId>>(),
        [result]
    );
    assert_eq!(
        transfer.ids,
        [first.into(), second.into(), conflict, abandon, listing]
    );
    assert_eq!(
        transfer.joined,
        HashSet::from([second.into(), conflict, abandon, listing])
    );
    let alone = |statement: Statement| (statement.encode().id().into(), statement);
    let statements = vec![
        alone(Statement {
            kind: Kind::ABANDON,
            ..ci_test(first, "user:ada")
        }),
        alone(Statement {
            kind: Kind::DIVERGENT,
            ..ci_test(second, "user:ada")
        }),
    ];
    let [abandon, divergent] = [0, 1].map(|at| ObjectId::from(statements[at].0));
    let mut transfer = Transfer::default();
    transfer.add_revisions(&[(first, revision(1)), (second, revision(2))], statements);
    assert_eq!(
        transfer.ids,
        [first.into(), abandon, second.into(), divergent]
    );
    assert_eq!(transfer.joined, HashSet::from([abandon, divergent]));
}

#[test]
fn statements_about_one_record_go_in_one_request() {
    let [first, second] = [1, 2].map(|n| RevisionId::from(ObjectId::from_bytes([n; 32])));
    let pass = ci_test(first, "user:ada");
    let pass_id = StatementId::from(pass.encode().id());
    let fail = Statement {
        verdict: Some(Verdict::Fail),
        supersedes: Some(pass_id),
        ..pass.clone()
    };
    let other = ci_test(second, "user:ada");
    let flaky = Statement {
        subject: RecordId::Statement(pass_id),
        kind: "flaky".parse().expect("the text parses"),
        ..other.clone()
    };
    let statements: Vec<_> = [pass, other, fail, flaky]
        .into_iter()
        .map(|statement| (statement.encode().id().into(), statement))
        .collect();
    let mut transfer = Transfer::default();
    transfer.add_statements(&statements);
    let [pass, other, fail, flaky] = [0, 1, 2, 3].map(|at| ObjectId::from(statements[at].0));
    assert_eq!(transfer.ids, [pass, fail, flaky, other]);
    assert_eq!(transfer.joined, HashSet::from([fail, flaky]));
}

#[test]
fn a_push_in_parts_never_lands_a_result_its_replacement_follows() {
    let server = Repo::new(
        "[targets.main]\nauthority = \"node:queue\"\n\
             require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"user:ada\" }]\n",
    );
    let revision = server.change_on_main(1, &[("src/a", "a")]);
    let change = ChangeId::from_bytes([1; 16]);
    let waits = server.land(1);
    assert!(matches!(
        waits[..],
        [origin_shared::landing::Landing::Pending(_)]
    ));
    let client = Client::new(&server);
    client
        .sync()
        .fetch_chains(&[TargetName::MAIN])
        .expect("the chains are fetched");
    client
        .sync()
        .fetch_changes(&[change])
        .expect("the changes are fetched");
    let pass = ci_test(revision, "user:ada");
    let fail = Statement {
        verdict: Some(Verdict::Fail),
        supersedes: Some(pass.encode().id().into()),
        ..pass.clone()
    };
    client
        .store
        .write_all(&[pass.encode(), fail.encode()])
        .expect("the objects are stored");
    let tip = server.tip(&TargetName::MAIN);
    let pushed = client
        .sync()
        .with_pack_limit(1)
        .push(&[change])
        .expect("the push is accepted");
    assert_eq!(pushed.statements, 2);
    assert_eq!(server.tip(&TargetName::MAIN), tip);
}

#[test]
fn a_push_in_parts_never_lands_an_abandoned_revision() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for fill in [false, true] {
        let server = Repo::new(MAIN_RULES);
        let client = Client::new(&server);
        client
            .sync()
            .fetch_chains(&[TargetName::MAIN])
            .expect("the chains are fetched");
        let revision = if fill {
            let mut revision = Revision {
                timestamp: origin_shared::Timestamp(0),
                work: origin_shared::object::work::Work::Snapshot,
                change: ChangeId::from_bytes([1; 16]),
                predecessors: Vec::new(),
                base: main_tip(&client.store),
                deps: Vec::new(),
                snapshot: build(&client.store, &[("a", "gone")]),
                description: EncodedObject::attachment(b"").id().into(),
                author: "user:ada".parse().expect("the text parses"),
            };
            client
                .store
                .write_all(&[EncodedObject::blob(b"gone")])
                .expect("the objects are stored");
            let wire = |objects: Vec<EncodedObject>| Pack { objects }.encode().len();
            let content = client
                .store
                .added(revision.snapshot, &[], &[], None)
                .expect("the paths are added")
                .iter()
                .map(|placed| {
                    client
                        .store
                        .read(placed.entry.id)
                        .expect("the object is stored")
                })
                .collect();
            let room = Pack::LIMIT
                - wire(content)
                - wire(vec![revision.encode(), EncodedObject::attachment(b"")]);
            let description = EncodedObject::attachment(&vec![b'x'; room]);
            revision.description = description.id().into();
            let revision = revision.encode();
            client
                .store
                .write_all(&[description, revision.clone()])
                .expect("the objects are stored");
            revision.id().into()
        } else {
            client.revision(1, &[], main_tip(&client.store), &[("a", "gone")])
        };
        let abandonment = Statement {
            kind: Kind::ABANDON,
            verdict: None,
            ..ci_test(revision, "user:ada")
        }
        .encode();
        client
            .store
            .write_all(std::slice::from_ref(&abandonment))
            .expect("the objects are stored");
        let hex = abandonment.id().to_hex();
        let shard = server.store.root().join("objects/loose").join(&hex[..2]);
        std::fs::create_dir_all(&shard).expect("the directory is created");
        let root = std::fs::metadata(&shard)
            .expect("the metadata is read")
            .uid()
            == 0;
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o555))
            .expect("the permissions are set");
        let limit = if fill { Pack::LIMIT } else { 1 };
        let pushed = client
            .sync()
            .with_pack_limit(limit)
            .push(&[ChangeId::from_bytes([1; 16])]);
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o755))
            .expect("the permissions are set");
        if !root {
            assert!(pushed.is_err(), "{pushed:?}");
            assert!(
                !server
                    .store
                    .contains(revision.into())
                    .expect("the store answers")
            );
        }
        let change = ChangeId::from_bytes([1; 16]);
        client
            .sync()
            .with_pack_limit(limit)
            .push(&[change])
            .expect("the push is accepted");
        let landed =
            server
                .queue()
                .land_change(&mut server.annotations(), change, &TargetName::MAIN);
        assert!(
            matches!(landed, Err(crate::queue::LandError::Abandoned(_))),
            "{landed:?}"
        );
    }
}

#[test]
fn queue_rebases_and_pushes_never_make_a_change_diverge() {
    let server = Repo::new(MAIN_RULES);
    server.change_on_main(1, &[("a", "a")]);
    let original = server.change_on_main(2, &[("b", "b")]);
    server.land(1);
    let change = ChangeId::from_bytes([2; 16]);
    let pushing = server.store.lock_pushes().expect("the push lock is taken");
    let description = EncodedObject::blob(b"concurrent edit");
    let successor = Revision {
        predecessors: vec![original],
        description: description.id().into(),
        ..server.store.get(original).expect("the record is stored")
    }
    .encode();
    let landed = std::thread::scope(|scope| {
        let landing = scope.spawn(|| {
            server
                .queue()
                .land_change(&mut server.annotations(), change, &TargetName::MAIN)
        });
        // wall-clock: long enough for the landing to be waiting for the lock, which nothing signals.
        std::thread::sleep(std::time::Duration::from_millis(100));
        server
            .store
            .write_all(&[description, successor.clone()])
            .expect("the objects are stored");
        drop(pushing);
        landing.join().expect("the task finishes")
    });
    let heads = Index::open(&server.store)
        .expect("the store opens")
        .heads(change);
    assert_eq!(heads.len(), 1, "{landed:?}");
    assert!(
        matches!(landed, Err(crate::queue::LandError::Moved(moved)) if moved == change)
            || landed.is_ok(),
        "{landed:?}"
    );
}

#[test]
fn cursors_of_another_op_log_read_everything() {
    let server = Repo::new(MAIN_RULES);
    let first = server.change_on_main(1, &[("a", "a")]);
    let change = ChangeId::from_bytes([1; 16]);
    let client = Client::new(&server);
    let fetch = client
        .sync()
        .fetch(&[TargetName::MAIN], &[change], None)
        .expect("the sync answers");
    let cursor = Cursor {
        generation: "restored".to_owned(),
        next: fetch.cursor.next + 10_000,
    };
    let newer = server.revision(1, &[first], main_tip(&server.store), &[("a", "new")]);
    let fetch = client
        .sync()
        .fetch(&[], &[], Some(&cursor))
        .expect("the sync answers");
    assert!(
        client
            .store
            .contains(newer.into())
            .expect("the store answers")
    );
    assert_ne!(fetch.cursor.generation, cursor.generation);
}
