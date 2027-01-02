//! Benchmarks every `origin` command, each run as a process of its own in a
//! working copy of 5,000 files, as an agent runs it. Each is named after its
//! command, and one must exist for each. The commands that need a remote run
//! in a clone of a server on localhost.

use std::collections::BTreeSet;
use std::fs;

use clap::{Command, CommandFactory};
use origin_bench::{Bench, suite};
use origin_shared::TargetName;
use origin_src::cli::Cli;

use crate::fixtures::{Project, Repository, Served, User, snapshot};

suite!("cli":
    init,
    repo_create,
    status[5_000, 20_000; 100_000],
    status_edited[1, 100],
    diff[1, 100],
    show,
    record[1, 100],
    describe,
    new,
    edit,
    abandon,
    converge,
    resolve,
    undo,
    log,
    evolog,
    op_log,
    index_rebuild,
    annotate,
    statements,
    promote,
    gc,
    land,
    land_on_remote,
    target_new,
    targets,
    workspace_new,
    workspace_list,
    workspace_rm,
    clone,
    export,
    remote,
    fetch,
    fetch_unchanged,
    pull,
    push,
    login,
    whoami,
    permissions,
    token_issue,
);

/// The commands that run until they are stopped, and have no benchmark. The
/// suite `http` measures what they serve and wait for.
const ENDLESS: [&str; 2] = ["serve", "watch"];

/// Returns each command except the [`ENDLESS`] ones, with `_` between its
/// words.
pub fn commands() -> BTreeSet<String> {
    fn add(command: &Command, parents: &str, names: &mut BTreeSet<String>) {
        for child in command.get_subcommands() {
            let name = format!("{parents}{}", child.get_name());
            if child.has_subcommands() {
                add(child, &format!("{name}_"), names);
            } else {
                names.insert(name);
            }
        }
    }
    let mut names = BTreeSet::new();
    add(&Cli::command(), "", &mut names);
    names.retain(|name| !ENDLESS.contains(&name.as_str()));
    names
}

/// The size of most working copies.
const FILES: u32 = 5_000;

/// A file of every working copy.
const FILE: &str = "dir0/sub0/file0.rs";

/// Serves a repository whose `main` holds [`FILES`] files.
fn serve() -> Served {
    let repository = Repository::new();
    repository.land_snapshot(snapshot(repository.store(), Project::tree(FILES)));
    Served::new(repository)
}

/// Lands an edit of one file on the `main` of `served`.
fn land_elsewhere(served: &Served) {
    let repository = &served.repository;
    let content = format!("edit {}\n", repository.next_change());
    let main = repository.state(&TargetName::MAIN);
    repository.land_snapshot(repository.edit(main, FILE, content.as_bytes()));
}

/// Creates a repository.
fn init(bench: &mut Bench<'_>) {
    let user = User::new();
    bench.run_with(
        || tempfile::tempdir().expect("a temporary directory is created"),
        |dir| user.origin(dir.path(), &["init"]),
    );
}

/// Creates a repository for a server to host.
fn repo_create(bench: &mut Bench<'_>) {
    let user = User::new();
    bench.run_with(
        || {
            let dir = tempfile::tempdir().expect("a temporary directory is created");
            fs::write(
                dir.path().join("origin-server.toml"),
                "listen = \"127.0.0.1:0\"\nnode = \"hosted\"\n",
            )
            .expect("the configuration is written");
            dir
        },
        |dir| user.origin(dir.path(), &["repo", "create", "demo"]),
    );
}

/// Shows the status of a working copy of `files` files, none edited.
fn status(bench: &mut Bench<'_>, files: u32) {
    Project::new(files).measure(bench.items(files), &["status"]);
}

/// Shows the status after `count` edits, which it records.
fn status_edited(bench: &mut Bench<'_>, count: u32) {
    let project = Project::new(FILES);
    bench.run_with(|| project.edit(count), |()| project.origin(&["status"]));
}

/// Shows the edits of `count` files, already recorded.
fn diff(bench: &mut Bench<'_>, count: u32) {
    let project = Project::new(FILES);
    project.edit(count);
    project.origin(&["record"]);
    project.measure(bench, &["diff"]);
}

/// Shows the working copy's change, which edits one file.
fn show(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    project.edit(1);
    project.origin(&["record"]);
    project.measure(bench, &["show"]);
}

/// Records `count` edits.
fn record(bench: &mut Bench<'_>, count: u32) {
    let project = Project::new(FILES);
    bench.run_with(|| project.edit(count), |()| project.origin(&["record"]));
}

/// Describes the working copy's change.
fn describe(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    let mut version = 0;
    bench.run_with(
        || {
            version += 1;
            format!("Version {version}")
        },
        |description| project.origin(&["describe", description]),
    );
}

/// Starts a change on top of one on `main`.
fn new(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(|| project.start(), |()| project.origin(&["new", "Next"]));
}

/// Switches between two changes that edit the same 100 files differently.
fn edit(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    let mut changes = [(); 2].map(|()| {
        project.start();
        project.edit(100);
        project.origin(&["record"]);
        project.change()
    });
    bench.run(|| {
        project.origin(&["edit", &changes[0]]);
        changes.reverse();
    });
}

/// Abandons the working copy's change, which edits one file.
fn abandon(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(
        || {
            project.start();
            project.edit(1);
            project.origin(&["record"]);
        },
        |()| project.origin(&["abandon", "--reason", "Unneeded"]),
    );
}

/// Converges a change with two heads, which conflict in one file.
fn converge(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(
        || project.diverge(),
        |()| project.origin(&["converge", "@"]),
    );
}

/// Marks the one conflicted file as resolved.
fn resolve(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(
        || {
            project.diverge();
            project.origin(&["converge", "@"]);
        },
        |()| project.origin(&["resolve", "shared"]),
    );
}

/// Undoes starting a change.
fn undo(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(|| project.start(), |()| project.origin(&["undo"]));
}

/// Shows a working copy's stack and the history of `main`.
fn log(bench: &mut Bench<'_>) {
    Project::new(FILES).measure(bench, &["log"]);
}

/// Shows the revisions of the working copy's change.
fn evolog(bench: &mut Bench<'_>) {
    Project::new(FILES).measure(bench, &["evolog"]);
}

/// Shows the operations so far.
fn op_log(bench: &mut Bench<'_>) {
    Project::new(FILES).measure(bench, &["op", "log"]);
}

/// Rebuilds the index of a small history.
fn index_rebuild(bench: &mut Bench<'_>) {
    Project::new(FILES).measure(bench, &["index", "rebuild"]);
}

/// Issues a result about the working copy's revision, which supersedes the
/// one before.
fn annotate(bench: &mut Bench<'_>) {
    Project::new(FILES).measure(
        bench,
        &["annotate", "@", "ci.test", "--pass", "--inputs", "dir0"],
    );
}

/// Shows the one statement about the working copy's revision.
fn statements(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    project.origin(&["annotate", "@", "ci.test", "--pass"]);
    project.measure(bench, &["statements"]);
}

/// Promotes a result to a revision that leaves its inputs alone.
fn promote(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    project.origin(&["annotate", "@", "ci.test", "--pass", "--inputs", "dir1"]);
    bench.run_with(
        || {
            project.edit(1);
            project.origin(&["record"]);
        },
        |()| project.origin(&["promote"]),
    );
}

/// Collects garbage after 100 files were edited, packing their objects.
fn gc(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(
        || {
            project.edit(100);
            project.origin(&["record"]);
        },
        |()| project.origin(&["gc"]),
    );
}

/// Lands a change that edits one file.
fn land(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(
        || {
            project.start();
            project.edit(1);
            project.origin(&["record"]);
        },
        |()| project.origin(&["land"]),
    );
}

/// Pushes a change that edits one file to a server, which lands it.
fn land_on_remote(bench: &mut Bench<'_>) {
    let served = serve();
    let project = Project::clone_of(&served, FILES);
    bench.run_with(
        || {
            project.start();
            project.edit(1);
            project.origin(&["record"]);
        },
        |()| project.origin(&["land"]),
    );
}

/// Creates a target at the tip of `main`.
fn target_new(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    let mut version = 0;
    bench.run_with(
        || {
            version += 1;
            format!("release/v{version}")
        },
        |name| project.origin(&["target", "new", name, "--from", "main"]),
    );
}

/// Lists the targets `policy` and `main`.
fn targets(bench: &mut Bench<'_>) {
    Project::new(FILES).measure(bench, &["targets"]);
}

/// Creates a workspace, with all the files of `main`.
fn workspace_new(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    let mut last: Option<String> = None;
    bench.run_with(
        || {
            let path = project.sibling();
            if let Some(last) = last.replace(path.clone()) {
                project.origin(&["workspace", "rm", &last]);
            }
            path
        },
        |path| project.origin(&["workspace", "new", path]),
    );
}

/// Lists 4 workspaces.
fn workspace_list(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    for _ in 0..3 {
        project.origin(&["workspace", "new", &project.sibling()]);
    }
    project.measure(bench, &["workspace", "list"]);
}

/// Removes a workspace, and its files.
fn workspace_rm(bench: &mut Bench<'_>) {
    let project = Project::new(FILES);
    bench.run_with(
        || {
            let path = project.sibling();
            project.origin(&["workspace", "new", &path]);
            path
        },
        |path| project.origin(&["workspace", "rm", path]),
    );
}

/// Clones a repository.
fn clone(bench: &mut Bench<'_>) {
    let served = serve();
    let user = User::new();
    bench.items(FILES).run_with(
        || tempfile::tempdir().expect("a temporary directory is created"),
        |dir| user.origin(dir.path(), &["clone", &served.url.to_string(), "."]),
    );
}

/// Exports the files of `main`.
fn export(bench: &mut Bench<'_>) {
    let served = serve();
    let user = User::new();
    bench.items(FILES).run_with(
        || tempfile::tempdir().expect("a temporary directory is created"),
        |dir| user.origin(dir.path(), &["export", &served.url.to_string(), "files"]),
    );
}

/// Shows the address of the remote.
fn remote(bench: &mut Bench<'_>) {
    Project::clone_of(&serve(), FILES).measure(bench, &["remote"]);
}

/// Fetches one landing.
fn fetch(bench: &mut Bench<'_>) {
    let served = serve();
    let project = Project::clone_of(&served, FILES);
    bench.run_with(|| land_elsewhere(&served), |()| project.origin(&["fetch"]));
}

/// Fetches nothing.
fn fetch_unchanged(bench: &mut Bench<'_>) {
    let served = serve();
    let project = Project::clone_of(&served, FILES);
    project.origin(&["fetch"]);
    project.measure(bench, &["fetch"]);
}

/// Fetches one landing, and moves the working copy onto it.
fn pull(bench: &mut Bench<'_>) {
    let served = serve();
    let project = Project::clone_of(&served, FILES);
    bench.run_with(|| land_elsewhere(&served), |()| project.origin(&["pull"]));
}

/// Pushes an edit of one file.
fn push(bench: &mut Bench<'_>) {
    let served = serve();
    let project = Project::clone_of(&served, FILES);
    bench.run_with(
        || {
            project.edit(1);
            project.origin(&["record"]);
        },
        |()| project.origin(&["push"]),
    );
}

/// Signs in again.
fn login(bench: &mut Bench<'_>) {
    let served = serve();
    Project::clone_of(&served, FILES).measure(bench, &["login"]);
}

/// Shows the user the remote knows.
fn whoami(bench: &mut Bench<'_>) {
    let served = serve();
    Project::clone_of(&served, FILES).measure(bench, &["whoami"]);
}

/// Shows what the remote allows.
fn permissions(bench: &mut Bench<'_>) {
    let served = serve();
    Project::clone_of(&served, FILES).measure(bench, &["permissions"]);
}

/// Has the remote issue a token that may only read.
fn token_issue(bench: &mut Bench<'_>) {
    let served = serve();
    let args = ["token", "issue", "--scope", "read /"];
    Project::clone_of(&served, FILES).measure(bench, &args);
}
