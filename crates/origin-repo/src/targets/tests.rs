use std::thread;

use origin_os::Native;
use origin_shared::{AcceptanceBody, NodeKey, Tree, TreeId};
use parking_lot::Mutex;

use super::*;
use crate::store::tests::{Recorder, Synced};

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    (dir, store)
}

fn key() -> NodeKey {
    NodeKey::from_bytes(&[42; 32])
}

/// Builds an acceptance of `target` that follows `prev`.
fn acceptance(target: &TargetName, prev: Option<Head>) -> Acceptance {
    AcceptanceBody {
        timestamp: origin_shared::Timestamp::now(),
        target: target.id(),
        seq: prev.map_or(0, |prev| prev.seq + 1),
        prev: prev.map(|prev| prev.acceptance),
        state: TreeId::from(Tree::default().encode().id()),
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: Vec::new(),
        evidence: Vec::new(),
        policy: None,
    }
    .sign(&key())
}

/// Appends `count` acceptances to `target`, returning their ids.
fn land<P: Platform>(store: &Store<P>, target: &TargetName, count: usize) -> Vec<AcceptanceId> {
    (0..count)
        .map(|_| {
            let head = store.head(target).expect("`head(target)` succeeds");
            store
                .append(target, &acceptance(target, head))
                .expect("`append(target, &acceptance(target, head))` succeeds")
        })
        .collect()
}

#[test]
fn appending_several_acceptances_creates_the_target() {
    let (_dir, store) = store();
    let main = TargetName::MAIN;
    let first = acceptance(&main, None);
    let second = acceptance(
        &main,
        Some(Head {
            seq: 0,
            acceptance: first.encode().id().into(),
        }),
    );
    store
        .append_all(&main, &[first, second], &[])
        .expect("the records are appended");
    assert_eq!(
        store.targets().expect("the targets are listed"),
        [TargetName::MAIN]
    );
    assert_eq!(
        store
            .head(&main)
            .expect("the head is read")
            .expect("the target has a head")
            .seq,
        1
    );
}

#[test]
fn appends_form_a_chain() {
    let (_dir, store) = store();
    let main = TargetName::MAIN;
    assert_eq!(store.head(&main).expect("`head(&main)` succeeds"), None);
    assert_eq!(
        store.log(&main).expect("`log(&main)` succeeds"),
        Vec::<AcceptanceId>::new()
    );

    let ids = land(&store, &main, 3);
    assert_eq!(
        store.head(&main).expect("`head(&main)` succeeds"),
        Some(Head {
            seq: 2,
            acceptance: ids[2]
        })
    );
    assert_eq!(store.log(&main).expect("`log(&main)` succeeds"), ids);
    for (seq, &id) in (0..).zip(&ids) {
        assert_eq!(
            store
                .acceptance_at(main.id(), seq)
                .expect("`acceptance_at(main.id(), seq)` succeeds"),
            Some(id)
        );
    }
    assert_eq!(
        store
            .acceptance_at(main.id(), 3)
            .expect("the acceptance is read"),
        None
    );
    assert_eq!(
        store.log_since(&main, 1, None).expect("the log is read"),
        ids[1..]
    );
    assert_eq!(
        store.log_since(&main, 0, Some(2)).expect("the log is read"),
        ids[..2]
    );
    assert_eq!(
        store.log_since(&main, 1, Some(9)).expect("the log is read"),
        ids[1..]
    );
    assert_eq!(
        store.log_since(&main, 0, Some(0)).expect("the log is read"),
        []
    );
    assert_eq!(
        store.log_since(&main, 3, None).expect("the log is read"),
        []
    );
    let last = store.get(ids[2]).expect("the record is stored");
    assert_eq!(last.body().prev, Some(ids[1]));
    last.verify(&key().public())
        .expect("`verify(&key().public())` succeeds");
    assert_eq!(store.targets().expect("`targets()` succeeds"), [main]);
}

#[test]
fn fetched_chains_start_at_the_first_acceptance_fetched() {
    let (_remote_dir, remote) = store();
    let main = TargetName::MAIN;
    let ids = land(&remote, &main, 4);
    let fetched = |seq: usize| remote.get(ids[seq]).expect("the acceptance is stored");
    let (_dir, store) = store();
    let error = store
        .append_all(&main, &[fetched(2)], &[])
        .expect_err("a chain appended to starts at seq 0");
    assert!(matches!(error, StoreError::Conflict { .. }), "{error}");

    store
        .append_fetched(&main, None, &[fetched(2)])
        .expect("a fetched chain starts anywhere");
    let error = store
        .append_fetched(&main, None, &[fetched(3)])
        .expect_err("a chain fetched onto an empty target no longer is");
    assert!(matches!(error, StoreError::Conflict { .. }), "{error}");
    let from = Head {
        seq: 2,
        acceptance: ids[2],
    };
    store
        .append_fetched(&main, Some(from), &[fetched(3)])
        .expect("the next acceptance follows the head it was fetched onto");
    assert_eq!(
        store.held(main.id()).expect("the held range is read"),
        Some(2..=3)
    );
    assert_eq!(store.log(&main).expect("the log is read"), ids[2..]);
    assert_eq!(
        store.log_since(&main, 0, Some(1)).expect("the log is read"),
        ids[2..3]
    );
    assert_eq!(
        store.acceptance_at(main.id(), 1).expect("the log is read"),
        None
    );
    assert_eq!(
        store.acceptance_at(main.id(), 2).expect("the log is read"),
        Some(ids[2])
    );
}

#[test]
fn policy_heads_wait_for_collection() {
    let (_dir, store) = store();
    let collecting = store
        .lock_for_collection()
        .expect("`lock_for_collection()` succeeds");
    land(&store, &TargetName::MAIN, 1);
    let (done, landed) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            done.send(land(&store, &TargetName::POLICY, 1))
                .expect("`send(land(&store, &TargetName::POLICY, 1))` succeeds");
        });
        // wall-clock: long enough for the policy to have landed, were it not waiting.
        thread::sleep(std::time::Duration::from_millis(100));
        assert!(landed.try_recv().is_err(), "the policy waits");
        drop(collecting);
        assert_eq!(landed.recv().expect("`recv()` succeeds").len(), 1);
    });
}

#[test]
fn appends_must_follow_the_latest_acceptance() {
    let (_dir, store) = store();
    let main = TargetName::MAIN;
    let ids = land(&store, &main, 2);
    let latest = store.head(&main).expect("`head(&main)` succeeds");

    let genesis = Head {
        seq: 0,
        acceptance: ids[0],
    };
    for stale in [None, Some(genesis)] {
        let error = store
            .append(&main, &acceptance(&main, stale))
            .expect_err("`append(&main, &acceptance(&main, stale))` fails");
        assert!(
            matches!(error, StoreError::Conflict { actual, .. } if actual == latest),
            "{error}"
        );
    }
    let error = store
        .append(&TargetName::POLICY, &acceptance(&main, None))
        .expect_err("`append()` fails");
    assert!(matches!(error, StoreError::WrongTarget(_)), "{error}");
    assert_eq!(
        store.log(&main).expect("`log(&main)` succeeds"),
        ids,
        "nothing was appended"
    );
}

#[test]
fn concurrent_appends_serialize() {
    let (_dir, store) = store();
    let main = TargetName::MAIN;
    let landed = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..3 {
                    loop {
                        let head = store.head(&main).expect("`head(&main)` succeeds");
                        match store.append(&main, &acceptance(&main, head)) {
                            Ok(id) => break landed.lock().push(id),
                            Err(StoreError::Conflict { .. }) => {}
                            Err(error) => panic!("{error}"),
                        }
                    }
                }
            });
        }
    });
    let log = store.log(&main).expect("`log(&main)` succeeds");
    assert_eq!(log.len(), 24);
    let mut landed = landed.into_inner();
    landed.sort();
    let mut sorted = log.clone();
    sorted.sort();
    assert_eq!(sorted, landed, "every success is in the log once");
    for pair in log.windows(2) {
        assert_eq!(
            store
                .get(pair[1])
                .expect("`get(pair[1])` succeeds")
                .body()
                .prev,
            Some(pair[0])
        );
    }
}

#[test]
fn appends_repair_what_a_crash_left() {
    let (_dir, store) = store();
    let main = TargetName::MAIN;
    let ids = land(&store, &main, 2);
    let files = store.target_files(main.id());

    let unpublished = acceptance(
        &main,
        Some(Head {
            seq: 1,
            acceptance: ids[1],
        }),
    );
    let unpublished_id = AcceptanceId::from(unpublished.encode().id());
    store
        .write_all(&[unpublished.encode()])
        .expect("`write_all(&[unpublished.encode()])` succeeds");
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(files.log())
        .expect("`open(files.log())` succeeds");
    writeln!(log, "{unpublished_id}").expect("the log accepts an appended line");
    log.write_all(b"0123").expect("`write_all()` succeeds");
    assert_eq!(
        store.log(&main).expect("`log(&main)` succeeds"),
        ids,
        "readers go by the head"
    );

    let stale = acceptance(&main, store.head(&main).expect("`head(&main)` succeeds"));
    let error = store
        .append(&main, &stale)
        .expect_err("`append(&main, &stale)` fails");
    let repaired = Head {
        seq: 2,
        acceptance: unpublished_id,
    };
    assert!(
        matches!(error, StoreError::Conflict { actual, .. } if actual == Some(repaired)),
        "{error}"
    );
    assert_eq!(
        store.head(&main).expect("`head(&main)` succeeds"),
        Some(repaired)
    );
    land(&store, &main, 1);
    assert_eq!(store.log(&main).expect("`log(&main)` succeeds").len(), 4);
}

#[test]
fn repairs_advance_the_target_to_every_acceptance_left_unpublished() {
    let (_dir, store) = store();
    let main = TargetName::MAIN;
    let ids = land(&store, &main, 1);
    let before = store.oplog().last_seq().expect("the sequence is read");
    let files = store.target_files(main.id());
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(files.log())
        .expect("the store opens");
    let mut head = Head {
        seq: 0,
        acceptance: ids[0],
    };
    for _ in 0..3 {
        let next = acceptance(&main, Some(head)).encode();
        store
            .write_all(slice::from_ref(&next))
            .expect("the objects are stored");
        head = Head {
            seq: head.seq + 1,
            acceptance: next.id().into(),
        };
        writeln!(log, "{}", head.acceptance).expect("the log is written");
    }

    let stale = acceptance(&main, store.head(&main).expect("the head is read"));
    assert!(store.append(&main, &stale).is_err(), "repaired first");
    let advanced: Vec<_> = store
        .oplog()
        .after(before)
        .expect("the events are read")
        .entries
        .into_iter()
        .filter_map(|entry| match entry.effect {
            Effect::Advanced { seq, .. } => Some(seq),
            _ => None,
        })
        .collect();
    assert_eq!(advanced, [1, 2, 3], "one event per acceptance");
    assert_eq!(store.head(&main).expect("the head is read"), Some(head));
}

#[test]
fn repairs_sync_the_log_before_publishing_it() {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let store = Store::new(dir.path().join(".origin"), Recorder::default());
    store.init().expect("`init()` succeeds");
    let main = TargetName::MAIN;
    let ids = land(&store, &main, 1);
    let unsynced = acceptance(
        &main,
        Some(Head {
            seq: 0,
            acceptance: ids[0],
        }),
    );
    store
        .write_all(&[unsynced.encode()])
        .expect("`write_all(&[unsynced.encode()])` succeeds");
    let log = store.target_files(main.id()).log();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(log)
        .expect("`open(log)` succeeds");
    writeln!(file, "{}", unsynced.encode().id()).expect("the log accepts an appended line");
    store.platform.0.lock().clear();

    assert!(store.append(&main, &unsynced).is_err(), "it's there now");
    let targets = store.targets_dir();
    let target = targets.join(main.id().to_hex());
    let shard = &unsynced.encode().id().to_hex()[..2];
    assert_eq!(
        store.platform.0.into_inner(),
        [
            Synced::Batch(0),
            Synced::Dir(dir.path().join(".origin/objects/loose").join(shard)),
            Synced::File,
            Synced::Batch(2),
            Synced::Dir(targets),
            Synced::Dir(target),
        ],
        "the log, then the head, with its op log entry"
    );
}

#[test]
fn targets_are_named_before_their_first_head() {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let store = Store::new(dir.path().join(".origin"), Recorder::default());
    store.init().expect("the repository initializes");
    let main = TargetName::MAIN;
    store.platform.0.lock().clear();

    store
        .append(&main, &acceptance(&main, None))
        .expect("the record is appended");
    let targets = Synced::Dir(store.targets_dir());
    let synced = store.platform.0.into_inner();
    let named = synced.iter().position(|synced| *synced == targets);
    let published = synced
        .iter()
        .rposition(|synced| *synced == Synced::Batch(2));
    assert!(
        named.expect("the name is synced") < published.expect("the batch is synced"),
        "{synced:?}"
    );
}

#[test]
fn acceptances_are_durable_before_the_log_refers_to_them() {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let store = Store::new(dir.path().join(".origin"), Recorder::default());
    store.init().expect("`init()` succeeds");
    let main = TargetName::MAIN;
    land(&store, &main, 1);
    store.platform.0.lock().clear();

    let id = land(&store, &main, 1)[0];
    let hex = id.to_hex();
    let targets = store.targets_dir();
    let target = targets.join(main.id().to_hex());
    assert_eq!(
        store.platform.0.into_inner(),
        [
            Synced::Batch(2),
            Synced::Dir(dir.path().join(".origin/objects/loose")),
            Synced::Dir(dir.path().join(".origin/objects/loose").join(&hex[..2])),
            Synced::File,
            Synced::Batch(2),
            Synced::Dir(targets),
            Synced::Dir(target),
        ],
        "the acceptance and its shard, then the log, then the head"
    );
}
