//! Benchmarks the CI worker's overhead per check, for a check whose command
//! is `true`, on a server over HTTP on localhost: from a `check.requested`
//! event to the statement issued, which lands the change; a check alone, of a
//! revision no landing waits for; and a check its result already covers. The
//! command's own runtime is measured on its own, and the overhead is the
//! difference.

use std::cell::RefCell;
use std::process::Command;

use origin_bench::{Bench, suite};
use origin_ci::runner::{Outcome, Runner};
use origin_ci::state::State;
use origin_ci::worker::Worker;
use origin_shared::api::{At, LandRequest};
use origin_shared::landing::{Landing, Proposal};
use origin_shared::{Base, Period, RecordId, TargetName};
use origin_src::service::Caller;

use crate::fixtures::{Change, Repository, Served};

suite!("worker":
    answer_request,
    check,
    covered_check,
    command_alone,
);

/// Requires a passing `ci.test` from `user:ci` to land on `main`.
const REQUIREMENT: &str =
    "require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"user:ci\" }]\n";

/// A server whose `main` requires a passing `ci.test` from `user:ci`, with a
/// worker answering it.
struct Checked {
    served: Served,
    _state: tempfile::TempDir,
    worker: RefCell<Worker>,
    /// A separate runner, for checks no landing waits for.
    runner: Runner,
}

impl Checked {
    fn new() -> Self {
        let served = Served::new(Repository::with_policy(REQUIREMENT));
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let state = || State::new(dir.path(), &served.url).expect("the state opens");
        let runner = || {
            let ci = "user:ci".parse().expect("the name is valid");
            Runner::new(served.remote("ci"), ci, state()).expect("the runner is created")
        };
        let worker = Worker::new(runner(), &state()).expect("the worker is created");
        let runner = runner();
        let checked = Self {
            served,
            _state: dir,
            worker: RefCell::new(worker),
            runner,
        };
        let change = checked.put();
        checked.submit(change);
        assert!(matches!(checked.check(change)[..], [Outcome::Ran { .. }]));
        checked.answer();
        checked
    }

    /// Puts a new change of `src/lib.rs` on `main`, with the `checks.toml` that
    /// defines `ci.test`.
    fn put(&self) -> Change {
        let repository = &self.served.repository;
        let main = repository.state(&TargetName::MAIN);
        let checks = b"[checks.test]\ncommand = \"true\"\ninputs = [\"src\"]\n";
        let with_checks = repository.edit(main, "checks.toml", checks);
        let source = format!("fn f{}() {{}}\n", repository.next_change());
        let edited = repository.edit(with_checks, "src/lib.rs", source.as_bytes());
        repository.put(Base::Acceptance(repository.tip(&TargetName::MAIN)), edited)
    }

    /// Lands `change` on `main`, where it waits for its `ci.test`.
    fn submit(&self, change: Change) {
        let request = LandRequest {
            proposal: Proposal::Change(change.id),
            onto: None,
        };
        let service = &self.served.repository.service;
        let landed = service
            .land(&Caller::Owner, &request)
            .expect("the landing runs");
        assert!(matches!(landed.landings[..], [Landing::Pending(_)]));
    }

    /// Checks `change` with the separate runner.
    fn check(&self, change: Change) -> Vec<Outcome> {
        let revision = RecordId::Revision(change.revision);
        let test = "ci.test".parse().expect("the kind is valid");
        self.runner
            .check(revision, &At::Record(revision), Some(&test))
            .expect("the check runs")
    }

    /// Answers the checks requested so far, and returns how many could run.
    fn answer(&self) -> usize {
        let answers = self
            .worker
            .borrow_mut()
            .poll(Period::from_secs(0))
            .expect("the worker polls");
        answers
            .iter()
            .filter(|answer| answer.result.is_ok())
            .count()
    }
}

/// Answers one `check.requested`: reads the event, promotes, checks the
/// revision out, runs `true`, issues the statement, and continues the landing
/// that waits for it.
fn answer_request(bench: &mut Bench<'_>) {
    let checked = Checked::new();
    bench.run_with(
        || checked.submit(checked.put()),
        |()| assert_eq!(checked.answer(), 1),
    );
}

/// Checks a revision alone: promotes, checks it out, runs `true` and issues
/// the statement.
fn check(bench: &mut Bench<'_>) {
    let checked = Checked::new();
    bench.run_with(
        || checked.put(),
        |change| assert!(matches!(checked.check(*change)[..], [Outcome::Ran { .. }])),
    );
}

/// Checks a revision again, which its result already covers. The snapshot is
/// kept from the first check, and no checkout is written.
fn covered_check(bench: &mut Bench<'_>) {
    let checked = Checked::new();
    let change = checked.put();
    assert!(matches!(checked.check(change)[..], [Outcome::Ran { .. }]));
    bench.run(|| {
        assert!(matches!(
            checked.check(change)[..],
            [Outcome::Covered { .. }]
        ));
    });
}

/// Runs the command alone: `sh -c true`, in a directory.
fn command_alone(bench: &mut Bench<'_>) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    bench.run(|| {
        let status = Command::new("sh")
            .args(["-c", "true"])
            .current_dir(dir.path())
            .status()
            .expect("the command runs");
        assert!(status.success());
    });
}
