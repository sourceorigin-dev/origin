//! Benchmarks the landing queue: the latency of one landing, with the change
//! made on the target's tip or rebased onto it, with and without a
//! requirement, in a repository with many records, and of landing one target
//! on another after long histories. Also measures the throughput of several
//! proposers landing different changes on one target at once.

use std::thread;

use origin_bench::{Bench, suite};
use origin_shared::landing::Landing;
use origin_shared::{Base, PrincipalName, Record, TargetName};
use origin_src::annotations::Annotations;
use origin_src::queue::Queue;
use origin_src::service::Caller;

use crate::fixtures::{Change, Repository, records, statement};

suite!("land":
    on_tip,
    rebased,
    with_requirement,
    beside_records[10_000, 200_000; 1_000_000],
    beside_records_as_a_command[10_000, 200_000; 1_000_000],
    target_after_histories[100; 1_000],
    concurrent_proposers[1, 2, 4, 8],
);

/// Makes `hosted` the authority of `feature` too.
const FEATURE: &str = "[targets.feature]\nauthority = \"node:hosted\"\n";

/// Requires a passing `ci.test` from a group to land on `main`.
const REQUIREMENT: &str = r#"
require = [{ kind = "ci.test", verdict = "pass", issuer = "group:runners" }]
[groups]
runners = ["node:ci"]
"#;

impl Repository {
    /// Puts a change made on `base`, an acceptance, that adds a file to the
    /// snapshot `base` is at.
    fn add_file(&self, base: origin_shared::AcceptanceId) -> Change {
        let acceptance = self.store().get(base).expect("the base is read");
        let name = format!("file-{}", self.next_change());
        let state = self.edit(acceptance.body().state, &name, name.as_bytes());
        self.put(Base::Acceptance(base), state)
    }

    fn queue(&self) -> Queue<'_> {
        let key = self.node.key().expect("the node has a key");
        let name = PrincipalName::new("hosted").expect("the name is valid");
        Queue::new(self.store(), key, name)
    }

    /// Lands `change` on `onto` like a process of its own, which opens the
    /// index and takes the queue's lock.
    fn land_alone(&self, change: Change, onto: &TargetName) {
        let mut annotations = Annotations::open(self.store()).expect("the index opens");
        let landings = self
            .queue()
            .land_change(&mut annotations, change.id, onto)
            .expect("the landing runs");
        assert!(
            matches!(landings[..], [Landing::Landed { .. }]),
            "{landings:?}"
        );
    }
}

/// Lands one change made on the tip, with no rebase and no requirement.
fn on_tip(bench: &mut Bench<'_>) {
    let repository = Repository::new();
    bench.run_with(
        || repository.add_file(repository.tip(&TargetName::MAIN)),
        |change| repository.land_alone(*change, &TargetName::MAIN),
    );
}

/// Lands one change made on an older tip, which the queue rebases into a new
/// revision.
fn rebased(bench: &mut Bench<'_>) {
    let repository = Repository::new();
    let first = repository.tip(&TargetName::MAIN);
    repository.land_alone(repository.add_file(first), &TargetName::MAIN);
    bench.run_with(
        || repository.add_file(first),
        |change| repository.land_alone(*change, &TargetName::MAIN),
    );
}

/// Lands one change made on the tip, with the `ci.test` result that `main`
/// requires.
fn with_requirement(bench: &mut Bench<'_>) {
    let repository = Repository::with_policy(REQUIREMENT);
    bench.run_with(
        || {
            let change = repository.add_file(repository.tip(&TargetName::MAIN));
            let result = statement(change.revision, "ci.test").encode();
            repository
                .store()
                .write_all(&[result])
                .expect("the result is written");
            change
        },
        |change| repository.land_alone(*change, &TargetName::MAIN),
    );
}

/// Creates a repository that holds `count` records.
fn repository_with(count: u32) -> Repository {
    let repository = Repository::new();
    let store = repository.without_syncs();
    for batch in records(count).chunks(1_000) {
        store.write_all(batch).expect("the records are written");
    }
    repository
}

/// Lands a change made on the tip in a repository of `count` records, through
/// a service that keeps its index open, as a server does.
fn beside_records(bench: &mut Bench<'_>, count: u32) {
    let repository = repository_with(count);
    bench.run_with(
        || repository.add_file(repository.tip(&TargetName::MAIN)),
        |change| repository.land(&Caller::Owner, *change),
    );
}

/// Lands it after reading the whole index, as a command does.
fn beside_records_as_a_command(bench: &mut Bench<'_>, count: u32) {
    let repository = repository_with(count);
    bench.run_with(
        || repository.add_file(repository.tip(&TargetName::MAIN)),
        |change| repository.land_alone(*change, &TargetName::MAIN),
    );
}

/// Lands the tip of `feature` on `main` after each target landed `count`
/// changes since `feature` forked, and `feature` landed one more. Finding the
/// merge base reads both histories in full.
fn target_after_histories(bench: &mut Bench<'_>, count: u32) {
    let repository = Repository::with_policy(FEATURE);
    let feature = TargetName::new("feature").expect("the name is valid");
    repository
        .queue()
        .create_target(&feature, &TargetName::MAIN)
        .expect("the target is created");
    let land = |target: &TargetName| {
        let change = repository.add_file(repository.tip(target));
        repository.land(&Caller::Owner, change);
    };
    for _ in 0..count {
        land(&TargetName::MAIN);
        land(&feature);
    }
    bench.run_with(
        || land(&feature),
        |()| {
            let mut annotations = Annotations::open(repository.store()).expect("the index opens");
            let landing = repository
                .queue()
                .land_target(&mut annotations, &feature, &TargetName::MAIN)
                .expect("the landing runs");
            assert!(matches!(landing, Landing::Landed { .. }), "{landing:?}");
        },
    );
}

/// Lands 8 changes on `main` from each of `proposers` threads at once. All the
/// changes are made on the first tip of `main`, so all but the first are
/// rebased. Each thread takes the queue's lock as a separate process would.
fn concurrent_proposers(bench: &mut Bench<'_>, proposers: u32) {
    const EACH: u32 = 8;
    bench.items(proposers * EACH).run_with(
        || {
            let repository = Repository::new();
            let first = repository.tip(&TargetName::MAIN);
            let changes: Vec<_> = (0..proposers * EACH)
                .map(|_| repository.add_file(first))
                .collect();
            (repository, changes)
        },
        |(repository, changes)| {
            let repository = &*repository;
            thread::scope(|scope| {
                for changes in changes.chunks(EACH as usize) {
                    scope.spawn(move || {
                        for &change in changes {
                            repository.land_alone(change, &TargetName::MAIN);
                        }
                    });
                }
            });
        },
    );
}
