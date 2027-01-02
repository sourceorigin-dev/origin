//! Benchmarks what should stay fast as a repository ages and as work piles
//! up in it: commands beside a long history of records, on a tall stack, and
//! about a change with many revisions, and dropping old results' payloads.

use std::time::{Duration, SystemTime};

use origin_bench::{Bench, suite};
use origin_shared::{Base, EncodedObject, Record, Revision, RevisionId, Timestamp, Tree};
use origin_src::annotations::Annotations;
use origin_src::policy::Policy;
use origin_src::store::{Store, StoreError};

use crate::fixtures::{Project, TempStore, User, Without, change_id, records, statement};

suite!("growth":
    status_beside_records[1_000, 10_000, 100_000; 1_000_000],
    log_beside_records[1_000, 10_000, 100_000; 1_000_000],
    status_on_stack[1, 10, 100],
    land_stack[1, 10; 100],
    evolog[10, 100, 1_000],
    drop_expired_payloads[1_000, 10_000; 100_000],
);

/// The number of files in each working copy.
const FILES: u32 = 20;

impl Project {
    /// Adds `objects` to the repository.
    fn fill(&self, objects: &[EncodedObject]) {
        let store = Store::new(self.store().root().to_owned(), Without::SYNCS);
        for batch in objects.chunks(1_000) {
            store.write_all(batch).expect("the objects are written");
        }
    }

    /// Puts `height` changes that edit one file each on top of each other.
    fn stack(&self, height: u32) {
        self.start();
        for n in 0..height {
            if n > 0 {
                self.origin(&["new"]);
            }
            self.edit(1);
        }
        self.origin(&["record"]);
    }
}

/// Shows the status in a repository of `count` records.
fn status_beside_records(bench: &mut Bench<'_>, count: u32) {
    let project = Project::new(FILES);
    project.fill(&records(count));
    project.measure(bench.items(count), &["status"]);
}

/// Shows the working copy's stack and the history of `main` in a repository of
/// `count` records.
fn log_beside_records(bench: &mut Bench<'_>, count: u32) {
    let project = Project::new(FILES);
    project.fill(&records(count));
    project.measure(bench.items(count), &["log"]);
}

/// Shows the status at the top of `height` changes.
fn status_on_stack(bench: &mut Bench<'_>, height: u32) {
    let project = Project::new(FILES);
    project.stack(height);
    User::settle(&project.root());
    project.measure(bench.items(height), &["status"]);
}

/// Lands a stack of `height` changes at once.
fn land_stack(bench: &mut Bench<'_>, height: u32) {
    let project = Project::new(FILES);
    bench
        .items(height)
        .run_with(|| project.stack(height), |()| project.origin(&["land"]));
}

/// Shows the history of a change with `count` revisions.
fn evolog(bench: &mut Bench<'_>, count: u32) {
    let project = Project::new(FILES);
    let tree = Tree::default().encode();
    let change = change_id(0);
    let mut last: Option<RevisionId> = None;
    let mut objects = vec![tree.clone()];
    for n in 0..count {
        let description = EncodedObject::attachment(&n.to_le_bytes());
        let revision = Revision {
            timestamp: Timestamp(0),
            change,
            predecessors: last.into_iter().collect(),
            base: Base::Acceptance(EncodedObject::blob(b"main").id().into()),
            deps: Vec::new(),
            snapshot: tree.id().into(),
            description: description.id().into(),
            author: "user:bench".parse().expect("the author is valid"),
        }
        .encode();
        last = Some(revision.id().into());
        objects.extend([description, revision]);
    }
    project.fill(&objects);
    let change = change.to_string();
    project.measure(bench.items(count), &["evolog", &change]);
}

/// Drops the payloads, such as logs, of `count` results past their
/// retention.
fn drop_expired_payloads(bench: &mut Bench<'_>, count: u32) {
    let revision = records(1);
    let subject = revision[0].id().into();
    let objects: Vec<_> = (0..count)
        .flat_map(|n| {
            let log = EncodedObject::attachment(format!("log {n}\n").as_bytes());
            let mut result = statement(subject, &format!("ci.check-{n}"));
            result.payload = Some(log.id().into());
            [log, result.encode()]
        })
        .chain(revision)
        .collect();
    let policy: Policy =
        toml::from_str("[retention]\n\"ci.*\" = \"1d\"\n").expect("the policy is valid");
    let later = SystemTime::now() + Duration::from_hours(48);
    bench.items(count).run_with(
        || {
            let store = TempStore::on(Without::SYNCS);
            for batch in objects.chunks(1_000) {
                store.write_all(batch).expect("the objects are written");
            }
            store.native()
        },
        |store| {
            let retention = || Ok::<_, StoreError>(policy.retention.clone());
            let dropped = Annotations::open(store)
                .expect("the index opens")
                .drop_expired_payloads(retention, later)
                .expect("the payloads are dropped");
            assert_eq!(dropped.payloads, count as usize);
        },
    );
}
