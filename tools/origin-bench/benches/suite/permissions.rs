//! Benchmarks permission checks on a 20,000-file tree: walking `main`'s tip
//! for a clone, and landing a change that edits one file. Each runs as the
//! owner, who isn't checked, as a user under a policy without path rules,
//! and as a user whom path rules withhold one directory from and keep from
//! writing another.

use origin_bench::{Bench, FixtureTree, suite};
use origin_shared::api::FetchSnapshot;
use origin_shared::{Base, RecordId, TargetName};
use origin_src::service::Caller;

use crate::fixtures::{Repository, snapshot};

suite!("permissions":
    walk[Who::Owner, Who::NoRules, Who::Rules],
    walk_ids[Who::Owner, Who::Rules],
    walk_under_rules[1, 100, 1_000],
    land_one_edit[Who::Owner, Who::NoRules, Who::Rules],
);

/// Rules that withhold `dir3` and make `dir5/sub1` read-only for everyone
/// except `user:ada`. They leave `dir0`, where the benchmark edits, alone.
const RULES: &str = r#"
[[paths]]
path = "dir3"
grants = { all = "none", "user:ada" = "write" }

[[paths]]
path = "dir5/sub1"
grants = { all = "read", "user:ada" = "write" }
"#;

/// Who makes the calls.
#[derive(Clone, Copy, Debug)]
enum Who {
    /// The node's own user.
    Owner,
    /// A user, under a policy without path rules.
    NoRules,
    /// A user, under [`RULES`].
    Rules,
}

impl Who {
    /// Returns the caller, and a repository whose `main` holds the fixture,
    /// under the policy for them.
    fn setup(self) -> (Caller, Repository) {
        let user = || Caller::Principal {
            principal: "user:bench".parse().expect("the name is valid"),
            scope: None,
        };
        let (caller, rules) = match self {
            Self::Owner => (Caller::Owner, ""),
            Self::NoRules => (user(), ""),
            Self::Rules => (user(), RULES),
        };
        let repository = Repository::with_policy(rules);
        repository.land_snapshot(snapshot(repository.store(), FixtureTree::LARGE));
        (caller, repository)
    }
}

/// Walks the whole snapshot of `main`'s tip, as a clone fetches it.
fn walk(bench: &mut Bench<'_>, who: Who) {
    let (caller, repository) = who.setup();
    let tip = repository.tip(&TargetName::MAIN);
    let request = FetchSnapshot::whole(RecordId::Acceptance(tip));
    bench.run(|| {
        repository
            .service
            .snapshot(&caller, &request)
            .expect("the snapshot is taken")
    });
}

/// Walks the snapshot under a policy with a rule for each of `count` of its
/// 1,000 directories.
fn walk_under_rules(bench: &mut Bench<'_>, count: u32) {
    let rules: Vec<_> = (0..count)
        .map(|n| {
            let path = format!("dir{}/sub{}", n / 32, n % 32);
            format!("[[paths]]\npath = \"{path}\"\ngrants = {{ all = \"read\" }}\n")
        })
        .collect();
    let repository = Repository::with_policy(&rules.concat());
    repository.land_snapshot(snapshot(repository.store(), FixtureTree::LARGE));
    let caller = Caller::Principal {
        principal: "user:bench".parse().expect("the name is valid"),
        scope: None,
    };
    let tip = repository.tip(&TargetName::MAIN);
    let request = FetchSnapshot::whole(RecordId::Acceptance(tip));
    bench.run(|| {
        repository
            .service
            .snapshot(&caller, &request)
            .expect("the snapshot is taken")
    });
}

/// Lists the ids of the snapshot's objects, reading only its trees, filtered
/// by what the caller may read unless it is the owner.
fn walk_ids(bench: &mut Bench<'_>, who: Who) {
    let (caller, repository) = who.setup();
    let state = repository.state(&TargetName::MAIN);
    let rights = repository
        .service
        .rights(&caller)
        .expect("the caller has rights");
    let access = matches!(who, Who::Rules).then_some(&rights.paths);
    bench.run(|| {
        repository
            .store()
            .added(state, &[], &[], access)
            .expect("the ids are listed")
    });
}

/// Lands a change made on the tip that edits one file.
fn land_one_edit(bench: &mut Bench<'_>, who: Who) {
    let (caller, repository) = who.setup();
    let mut version = 0_u32;
    bench.run_with(
        || {
            version += 1;
            let state = repository.state(&TargetName::MAIN);
            let edited = repository.edit(state, "dir0/sub0/file0.rs", &version.to_le_bytes());
            let base = Base::Acceptance(repository.tip(&TargetName::MAIN));
            repository.put(base, edited)
        },
        |change| repository.land(&caller, *change),
    );
}
