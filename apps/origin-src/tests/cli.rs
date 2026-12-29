//! End-to-end tests of the change workflow and workspaces, driving the real
//! `origin` binary.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

mod common;
#[path = "common/operations.rs"]
mod operations;

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::slice;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::Repo;
use origin_os::Native;
use origin_shared::{
    ChangeId, EncodedObject, Kind, Record, Revision, RevisionId, Statement, StatementId, Verdict,
};
use origin_src::store::Store;

#[test]
fn the_working_copy_is_a_revision_of_the_current_change() {
    let repo = Repo::new();
    let first = repo.change();
    assert_eq!(
        repo.ok(&["status"]),
        format!("Working copy: {first} (no description)\nOn top of: main #0\nNo changes.\n")
    );

    repo.write("README.md", "hello\n");
    repo.write("src/lib.rs", "fn a() {}\n");
    repo.write("src/old.rs", "old\n");
    repo.ok(&["describe", "Add the library"]);
    assert_eq!(
        repo.ok(&["status"]),
        format!(
            "Working copy: {first} Add the library\nOn top of: main #0\n\
             A README.md\nA src/lib.rs\nA src/old.rs\n"
        )
    );

    let new = repo.ok(&["new", "Rework it"]);
    let second = repo.change();
    assert_ne!(second, first);
    assert_eq!(
        new,
        format!("Working copy: {second} Rework it\nOn top of: {first} Add the library\n")
    );
    repo.write("README.md", "hello, world\n");
    fs::remove_file(repo.path("src/old.rs")).expect("`fs::remove_file()` succeeds");
    repo.write("src/new.rs", "new\n");
    assert!(
        repo.ok(&["status"])
            .ends_with("M README.md\nA src/new.rs\nD src/old.rs\n")
    );

    let log = repo.ok(&["log"]);
    assert!(
        log.starts_with(&format!(
            "@ {second} Rework it\n○ {first} Add the library\n◆ main #0 "
        )),
        "{log}"
    );
    let evolog = repo.ok(&["evolog", &first]);
    let revisions: Vec<_> = evolog.lines().skip(1).collect();
    assert_eq!(revisions.len(), 3, "{evolog}");
    assert!(
        revisions[0].ends_with(" Add the library (head)"),
        "{evolog}"
    );
    assert!(revisions[2].ends_with(" (no description)"), "{evolog}");
}

#[test]
fn ignore_rules_skip_new_files_but_keep_edits_to_recorded_files() {
    let repo = Repo::new();
    repo.write("target/manifest", "original\n");
    repo.write("target/old", "obsolete\n");
    repo.ok(&["new"]);
    repo.write(".env", "local\n");
    assert!(repo.ok(&["status"]).contains("A .env\n"));

    repo.write(".gitignore", ".env\ntarget/\n!target/debug/app\n");
    repo.write(".originignore", "*.map\n");
    repo.write("web/.gitignore", "!keep.map\n*.js\n");
    repo.write("web/.originignore", "!app.js\n");
    repo.write("web/keep.map", "source\n");
    repo.write("web/app.js", "source\n");
    repo.write("web/bundle.js", "generated\n");
    repo.write("target/debug/app", "generated\n");
    repo.write("target/manifest", "changed\n");
    fs::remove_file(repo.path("target/old")).expect("the file is removed");

    let status = repo.ok(&["status"]);
    assert!(
        status.ends_with(
            "A .gitignore\nA .originignore\nM target/manifest\nD target/old\n\
             A web/.gitignore\nA web/.originignore\nA web/app.js\nA web/keep.map\n"
        ),
        "{status}"
    );
}

#[test]
fn diff_shows_line_changes() {
    let repo = Repo::new();
    repo.write("file.txt", "one\ntwo\nthree\n");
    repo.ok(&["new"]);
    repo.write("file.txt", "one\n2\nthree\n");
    repo.write("binary", "\0\u{1}");

    let diff = repo.ok(&["diff"]);
    assert!(diff.contains("Binary file binary differs\n"), "{diff}");
    assert!(diff.contains("--- a/file.txt\n+++ b/file.txt\n"), "{diff}");
    assert!(diff.contains("-two\n+2\n"), "{diff}");
    assert!(repo.ok(&["show"]).ends_with(&diff));
}

#[test]
fn only_commands_that_build_on_the_working_copy_record_it() {
    let repo = Repo::new();
    let change = repo.change();
    let revisions = || repo.ok(&["evolog", &change]).lines().count() - 1;
    repo.write("file", "draft\n");

    assert!(repo.ok(&["status"]).ends_with("A file\n"));
    assert!(repo.ok(&["diff"]).contains("+draft\n"));
    assert!(repo.ok(&["show"]).contains(", with unrecorded edits\n"));
    assert_eq!(revisions(), 1);

    repo.ok(&["new"]);
    assert_eq!(revisions(), 2);
    assert!(repo.ok(&["show", &change]).contains("+draft\n"));
}

#[test]
fn edit_switches_the_files_to_another_change() {
    let repo = Repo::new();
    repo.write("shared", "first\n");
    repo.write("run.sh", "#!/bin/sh\n");
    fs::set_permissions(repo.path("run.sh"), fs::Permissions::from_mode(0o755))
        .expect("`fs::set_permissions()` succeeds");
    let first = repo.change();
    repo.ok(&["new"]);
    let second = repo.change();
    repo.write("shared", "second\n");
    repo.write("dir/added", "added\n");
    fs::remove_file(repo.path("run.sh")).expect("`fs::remove_file()` succeeds");

    repo.ok(&["edit", &first[..6]]);
    assert_eq!(repo.read("shared"), "first\n");
    assert!(!repo.path("dir").exists());
    let mode = fs::metadata(repo.path("run.sh"))
        .expect("`fs::metadata()` succeeds")
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "still executable");
    assert!(repo.ok(&["status"]).ends_with("A run.sh\nA shared\n"));

    repo.ok(&["edit", &second]);
    assert_eq!(repo.read("dir/added"), "added\n");
    assert!(!repo.path("run.sh").exists());
    assert!(
        repo.ok(&["status"])
            .ends_with("A dir/added\nD run.sh\nM shared\n")
    );
    assert!(repo.fails(&["edit", "zz"]).contains("is not a change id"));
}

#[test]
fn a_refused_checkout_keeps_an_ignored_file_identical_to_the_destination() {
    let repo = Repo::new();
    repo.write(".env", "same\n");
    repo.ok(&["describe", "Tracked"]);
    let tracked = repo.change();
    repo.ok(&["new"]);
    fs::remove_file(repo.path(".env")).expect("the file is removed");
    repo.write(".gitignore", ".env\n");
    repo.ok(&["describe", "Ignored"]);
    repo.write(".env", "same\n");

    let refused = repo.fails(&["edit", &tracked]);
    assert!(
        refused.contains("untracked files block checkout"),
        "{refused}"
    );
    assert_eq!(repo.read(".env"), "same\n");
}

#[test]
fn edit_switches_between_names_that_differ_only_in_case() {
    let repo = Repo::new();
    repo.write("README", "readme\n");
    repo.write("Src/main", "code\n");
    repo.ok(&["describe", "Upper"]);
    let upper = repo.change();
    repo.ok(&["new"]);
    for (from, to) in [("README", "readme"), ("Src", "src")] {
        fs::rename(repo.path(from), repo.path("renaming")).expect("the entry is renamed");
        fs::rename(repo.path("renaming"), repo.path(to)).expect("the entry is renamed");
    }
    repo.ok(&["describe", "Lower"]);
    let lower = repo.change();
    let names = || {
        let mut names: Vec<_> = fs::read_dir(repo.path(""))
            .expect("the working copy is listed")
            .map(|entry| entry.expect("an entry is listed").file_name())
            .filter(|name| name != ".origin")
            .collect();
        names.sort_unstable();
        names
    };

    repo.ok(&["edit", &upper]);
    assert_eq!(names(), ["README", "Src"]);
    assert_eq!(repo.read("Src/main"), "code\n");
    repo.ok(&["edit", &lower]);
    assert_eq!(names(), ["readme", "src"]);
    assert_eq!(repo.read("readme"), "readme\n");
}

#[test]
fn a_directory_holding_untracked_files_refuses_to_become_a_file() {
    let repo = Repo::new();
    repo.write("a", "a file\n");
    repo.ok(&["describe", "File"]);
    let file = repo.change();
    repo.ok(&["new", "Directory"]);
    fs::remove_file(repo.path("a")).expect("`fs::remove_file()` succeeds");
    repo.write("a/b", "in a directory\n");
    repo.ok(&["describe", "Directory"]);
    let pointer = repo.path(".origin/workspace");
    let revision = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.write("a/.git/HEAD", "ref\n");
    let inode = || fs::metadata(repo.path("a/b")).expect("a/b exists").ino();
    let before = inode();

    let refused = repo.fails(&["edit", &file]);
    assert!(
        refused.contains("untracked files block checkout"),
        "{refused}"
    );
    assert_eq!(inode(), before);
    assert_eq!(repo.read("a/b"), "in a directory\n");
    assert_eq!(repo.read("a/.git/HEAD"), "ref\n");
    assert!(!repo.path(".origin/moving").exists());
    let status = repo.ok(&["status"]);
    assert!(status.contains(" Directory\n"), "{status}");
    assert_eq!(
        fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds"),
        revision
    );
}

#[test]
fn divergence_shows_until_converged() {
    let repo = Repo::new();
    repo.write("file", "base\n");
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.write("file", "left\n");
    repo.ok(&["describe", "Shared work"]);
    fs::write(&pointer, started).expect("`fs::write(&pointer, started)` succeeds");
    repo.write("file", "right\n");
    repo.ok(&["describe", "Shared work"]);

    let status = repo.ok(&["status"]);
    assert!(
        status.starts_with(&format!("Working copy: {change} Shared work (divergent)\n")),
        "{status}"
    );
    assert!(
        status.contains(&format!("Run `origin converge {change}`")),
        "{status}"
    );
    assert!(
        repo.ok(&["log"])
            .starts_with(&format!("@ {change} Shared work (divergent)\n"))
    );
    assert!(repo.fails(&["edit", &change]).contains("is divergent"));
    assert_eq!(repo.ok(&["show", &change]).matches("Revision ").count(), 2);
    let evolog = repo.ok(&["evolog", &change]);
    let flagged: usize = evolog
        .lines()
        .filter(|line| line.ends_with(" (head)"))
        .map(|line| {
            let revision = line.split(' ').nth(1).expect("`nth(1)` yields a value");
            repo.ok(&["statements", revision])
                .matches(" core.divergent by node:ada")
                .count()
        })
        .sum();
    assert_eq!(flagged, 1, "{evolog}");

    let converged = repo.ok(&["converge", &change]);
    assert!(
        converged.starts_with(&format!("Converged change {change}")),
        "{converged}"
    );
    assert!(converged.contains("Conflicts: file."), "{converged}");
    let file = repo.read("file");
    assert!(file.starts_with("<<<<<<< "), "{file}");
    assert!(file.contains("\nright\n=======\nleft\n>>>>>>> "), "{file}");
    let status = repo.ok(&["status"]);
    assert!(!status.contains("divergent"), "{status}");
    assert!(status.contains("Conflicts: file."), "{status}");
    assert!(repo.ok(&["evolog"]).contains("    converges "));

    repo.ok(&["describe", "Shared work, converged"]);
    let refused = repo.fails(&["land"]);
    assert!(
        refused.contains("unresolved conflicts in file. Replace the marked blocks"),
        "{refused}"
    );
    repo.write("file", "Heading\n=======\nboth\n");
    assert!(!repo.ok(&["status"]).contains("Conflicts"));
    assert!(repo.ok(&["land"]).starts_with("Landed change"));
    assert!(
        repo.fails(&["converge", &change])
            .contains("is not divergent")
    );
}

#[test]
fn binary_conflicts_resolve_only_when_accepted() {
    let repo = Repo::new();
    repo.write("image", "base\0");
    repo.write("text", "base\n");
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.write("image", "left\0");
    repo.write("text", "left\n");
    repo.ok(&["describe", "Shared work"]);
    fs::write(&pointer, started).expect("`fs::write(&pointer, started)` succeeds");
    repo.write("image", "right\0");
    repo.write("text", "right\n");
    repo.ok(&["converge", &change]);
    assert_eq!(repo.read("image"), "right\0", "the working copy's side");

    repo.write("unrelated", "docs\n");
    assert!(repo.fails(&["land"]).contains("unresolved conflicts"));
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let other = dir.path().join("other");
    repo.workspace(&other, &["--change", &change]);
    let resolved = repo.ok(&["resolve", "image", "unrelated"]);
    assert!(resolved.starts_with("Resolved image\n"), "{resolved}");
    assert!(resolved.contains("Conflicts: text."), "{resolved}");
    let status = repo.ok(&["status"]);
    assert!(status.contains("\nConflicts: text."), "{status}");
    repo.ok(&["resolve", "text"]);
    repo.write("image", "chosen\0");
    assert!(repo.ok(&["land"]).starts_with("Landed change"));
    let pulled = repo.ok_in(&other, &["pull"]);
    assert!(!pulled.contains("Conflicts:"), "{pulled}");
    assert_eq!(fs::read(other.join("image")).expect("image"), b"chosen\0");
}

#[test]
fn a_revision_is_published_only_after_its_conflicts() {
    use origin_shared::RecordId;
    use origin_src::oplog::Effect;

    let repo = Repo::new();
    repo.write("file", "base\n");
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.write("file", "left\n");
    repo.ok(&["describe", "Shared work"]);
    fs::write(&pointer, started).expect("`fs::write(&pointer, started)` succeeds");
    repo.write("file", "right\n");
    repo.ok(&["converge", &change]);

    let store = Store::new(repo.path(".origin"), origin_os::Native::default());
    let oplog = store.oplog();
    let before = oplog.last_seq().expect("the sequence is read");
    repo.ok(&["describe", "Described"]);
    let described = revision_of(&repo);
    let entries = oplog
        .after(before)
        .expect("the publication is logged")
        .entries;
    let records: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.effect {
            Effect::Wrote(records) if !records.is_empty() => {
                let [record] = records.as_slice() else {
                    panic!("expected separate publication of the conflict and revision");
                };
                Some(record.record())
            }
            _ => None,
        })
        .collect();
    let [RecordId::Statement(conflict), RecordId::Revision(revision)] = records[..] else {
        panic!("expected conflicts before the revision, found {records:?}");
    };
    assert_eq!(revision, described);
    let statement = store.get(conflict).expect("the conflict is stored");
    assert_eq!(statement.kind, Kind::CONFLICT);
    assert_eq!(statement.subject, RecordId::Revision(described));
    let refused = repo.fails(&["land"]);
    assert!(refused.contains("unresolved conflicts"), "{refused}");
}

#[test]
fn abandoning_the_current_change_restores_its_base() {
    let repo = Repo::new();
    repo.write("kept", "kept\n");
    repo.ok(&["new", "Try a cache"]);
    let abandoned = repo.change();
    repo.write("kept", "changed\n");
    repo.write("cache.rs", "cache\n");

    let output = repo.ok(&["abandon", "--reason", "Too slow"]);
    assert!(
        output.starts_with(&format!("Abandoned change {abandoned}\n")),
        "{output}"
    );
    assert_eq!(repo.read("kept"), "kept\n");
    assert!(!repo.path("cache.rs").exists());
    assert_ne!(repo.change(), abandoned);
    assert!(repo.ok(&["status"]).ends_with("No changes.\n"));

    let show = repo.ok(&["show", &abandoned]);
    assert!(show.contains(" (abandoned)\n"), "{show}");
    assert!(show.contains("Abandoned by user:ada: Too slow\n"), "{show}");
    assert!(show.contains("+cache\n"), "the attempt is kept: {show}");
}

/// The working copy's full revision id.
fn revision_of(repo: &Repo) -> RevisionId {
    repo.revision().parse().expect("`parse()` succeeds")
}

#[test]
fn at_names_the_working_copy_s_own_revision() {
    let repo = Repo::new();
    repo.write("file", "base\n");
    repo.ok(&["describe", "Shared work"]);
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.ok(&["describe", "Elsewhere"]);
    fs::write(&pointer, &started).expect("`fs::write(&pointer, &started)` succeeds");
    repo.write("file", "here\n");
    repo.ok(&["describe", "Shared work"]);
    let ours = revision_of(&repo);
    let issued = repo.ok(&["annotate", "@", "review", "--pass"]);
    assert!(
        issued.contains(&format!("about revision {}", ours.short())),
        "{issued}"
    );
}

#[test]
fn a_prefix_naming_a_change_and_another_revision_is_ambiguous() {
    let repo = Repo::new();
    repo.write("file", "file\n");
    repo.ok(&["describe", "Ours"]);
    let ours = revision_of(&repo);
    let store = Store::new(repo.path(".origin"), Native::default());
    let mut change = [0; 16];
    change[..4].copy_from_slice(&ours.as_bytes()[..4]);
    let revision: Revision = store.get(ours).expect("`get(ours)` succeeds");
    let other = Revision {
        timestamp: origin_shared::Timestamp(0),
        change: ChangeId::from_bytes(change),
        predecessors: Vec::new(),
        ..revision
    }
    .encode();
    store
        .write_all(slice::from_ref(&other))
        .expect("`write_all(slice::from_ref(&other))` succeeds");

    let hex = ours.to_string();
    let refused = repo.fails(&["statements", &hex[..8]]);
    assert!(refused.contains("names both change"), "{refused}");
    assert!(repo.ok(&["statements", &hex[..12]]).contains(&ours.short()));
}

#[test]
fn a_promotion_lists_without_its_original() {
    let repo = Repo::new();
    repo.ok(&["describe", "Ours"]);
    let missing = StatementId::from(EncodedObject::blob(b"elsewhere").id());
    let promotion = Statement {
        timestamp: origin_shared::Timestamp(0),
        subject: origin_shared::RecordId::Revision(revision_of(&repo)),
        kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
        verdict: Some(Verdict::Pass),
        issuer: "node:ada".parse().expect("`parse()` succeeds"),
        inputs: None,
        payload: None,
        supersedes: None,
        promoted_from: Some(missing),
    }
    .encode();
    let store = Store::new(repo.path(".origin"), Native::default());
    store
        .write_all(slice::from_ref(&promotion))
        .expect("`write_all(slice::from_ref(&promotion))` succeeds");
    let listed = repo.ok(&["statements"]);
    assert!(
        listed.contains(&format!(
            "promoted from statement {} by an issuer not in this repository",
            missing.short()
        )),
        "{listed}"
    );
}

#[test]
fn edits_recorded_on_a_stale_revision_flag_divergence() {
    let repo = Repo::new();
    repo.write("file", "base\n");
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.ok(&["describe", "Moved on"]);
    fs::write(&pointer, &started).expect("`fs::write(&pointer, &started)` succeeds");
    repo.write("file", "stale\n");
    repo.ok(&["new", "Next"]);
    let evolog = repo.ok(&["evolog", &change]);
    let flagged: usize = evolog
        .lines()
        .filter(|line| line.ends_with(" (head)"))
        .map(|line| {
            let revision = line.split(' ').nth(1).expect("`nth(1)` yields a value");
            repo.ok(&["statements", revision])
                .matches(" core.divergent by node:ada")
                .count()
        })
        .sum();
    assert_eq!(flagged, 1, "{evolog}");
}

#[test]
fn a_statement_takes_its_details_as_text_or_from_stdin() {
    let repo = Repo::new();
    repo.ok(&["annotate", "@", "review", "--pass", "-m", "Looks good"]);
    let statements = repo.ok(&["statements", "@"]);
    assert!(
        statements.contains("    payload: Looks good\n"),
        "{statements}"
    );

    let mut piped = Command::new(env!("CARGO_BIN_EXE_origin"))
        .args(["annotate", "@", "ci.test", "--fail", "--payload", "-"])
        .current_dir(repo.root())
        .env("ORIGIN_CONFIG_DIR", repo.config())
        .stdin(Stdio::piped())
        .spawn()
        .expect("`spawn()` succeeds");
    piped
        .stdin
        .take()
        .expect("`take()` succeeds")
        .write_all(b"1 test failed\n")
        .expect("`write_all()` succeeds");
    assert!(piped.wait().expect("`wait()` succeeds").success());
    let statements = repo.ok(&["statements", "@"]);
    assert!(
        statements.contains("    payload: 1 test failed\n"),
        "{statements}"
    );

    let both = repo.fails(&[
        "annotate",
        "@",
        "review",
        "--pass",
        "-m",
        "x",
        "--payload",
        "-",
    ]);
    assert!(both.contains("cannot be used with"), "{both}");
}

#[test]
fn unknown_layouts_are_never_reinitialized() {
    let repo = Repo::new();
    let marker = ".origin/layout";
    assert_eq!(repo.read(marker), "1\n");
    for version in ["2\n", "0\n", "1", "broken"] {
        repo.write(marker, version);
        assert!(
            repo.fails(&["status"])
                .contains("unsupported repository layout")
        );
        assert_eq!(repo.read(marker), version);
    }
    fs::remove_file(repo.path(marker)).expect("the marker is removed");
    assert!(repo.fails(&["status"]).contains("unversioned"));
    assert!(!repo.path(marker).exists());
}

#[test]
fn init_with_a_malformed_key_leaves_no_repository() {
    let repo = Repo::new();
    fs::write(repo.config().join("node.key"), b"short").expect("the file is written");
    let other = tempfile::tempdir().expect("a temporary directory is created");
    assert!(!repo.run(other.path(), &["init"]).status.success());
    assert!(!other.path().join(".origin").exists());
}

#[test]
fn only_commands_that_sign_load_the_node_key() {
    let repo = Repo::new();
    let key = repo.config().join("node.key");
    fs::remove_file(&key).expect("the file is removed");
    repo.ok(&["targets"]);
    assert!(!key.exists(), "reading created a key");
    fs::write(&key, b"short").expect("the file is written");
    repo.ok(&["targets"]);
    repo.ok(&["log", "main"]);
    let refused = repo.fails(&["land"]);
    assert!(refused.contains("is not a node key"), "{refused}");
}

#[test]
fn only_the_creator_of_a_change_or_admins_abandon_it() {
    let repo = Repo::new();
    repo.write("file", "ada's\n");
    repo.ok(&["describe", "Ada's change"]);
    let change = repo.change();
    let config = repo.config().join("config.toml");
    fs::write(&config, "user = \"eve\"\n").expect("the file is written");
    repo.write("file", "eve's\n");
    repo.ok(&["describe", "Eve's now"]);
    let pointer = repo.read(".origin/workspace");
    let statements = repo.ok(&["statements"]);

    let refused = repo.fails(&["abandon", "--reason", "Not mine"]);
    assert!(
        refused.contains("may not issue `core.abandon`"),
        "{refused}"
    );
    assert_eq!(repo.read(".origin/workspace"), pointer);
    assert_eq!(repo.read("file"), "eve's\n");
    assert_eq!(repo.ok(&["statements"]), statements);
    fs::write(&config, "user = \"ada\"\n").expect("`fs::write()` succeeds");
    assert!(!repo.ok(&["show", &change]).contains("bandoned"));

    repo.ok(&["new", "--on", "policy"]);
    let policy = repo
        .read("policy.toml")
        .replace("\n# [grants]\n", "\n[grants]\n\"user:eve\" = [\"admin\"]\n");
    repo.write("policy.toml", &policy);
    repo.ok(&["land"]);
    fs::write(&config, "user = \"eve\"\n").expect("the file is written");
    repo.ok(&["abandon", &change, "--reason", "Not mine"]);
    fs::write(&config, "user = \"ada\"\n").expect("the file is written");
    let show = repo.ok(&["show", &change]);
    assert!(show.contains("Abandoned by user:eve: Not mine\n"), "{show}");
}

#[test]
fn init_creates_policy_and_main_with_one_node_key() {
    let repo = Repo::new();
    let policy = repo.ok(&["log", "policy"]);
    assert!(policy.starts_with("◆ policy #0 "), "{policy}");
    assert_eq!(policy.lines().count(), 1, "the stack is on main: {policy}");
    assert!(
        repo.fails(&["log", "nope"])
            .contains("no target is named `nope`")
    );
    assert!(repo.fails(&["init"]).contains("already has a repository"));

    let key = repo.config().join("node.key");
    let mode = fs::metadata(&key)
        .expect("the file is readable")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let before = fs::read(&key).expect("`fs::read(&key)` succeeds");
    let other = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    assert!(repo.run(other.path(), &["init"]).status.success());
    assert_eq!(
        fs::read(&key).expect("`fs::read(&key)` succeeds"),
        before,
        "every repository shares it"
    );
}

#[test]
fn a_lost_index_is_rebuilt() {
    let repo = Repo::new();
    repo.write("file", "content\n");
    let change = repo.change();
    repo.ok(&["new"]);
    fs::remove_file(repo.path(".origin/index/log")).expect("`fs::remove_file()` succeeds");
    assert_eq!(repo.ok(&["evolog", &change]).lines().count(), 3);
    assert!(
        repo.ok(&["index", "rebuild"])
            .starts_with("Rebuilt the index of ")
    );
}

#[test]
fn commands_find_the_repository_from_subdirectories() {
    let repo = Repo::new();
    repo.write("deep/nested/file", "content");
    let output = repo.run(&repo.path("deep/nested"), &["status"]);
    let status =
        String::from_utf8(output.stdout).expect("`String::from_utf8(output.stdout)` succeeds");
    assert!(status.ends_with("A deep/nested/file\n"), "{status}");
}

#[test]
fn commands_outside_a_repository_fail() {
    let repo = Repo::new();
    let outside = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let output = repo.run(outside.path(), &["status"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not in an origin repository"));
}

#[test]
fn a_closed_output_pipe_ends_quietly() {
    let repo = Repo::new();
    let (reader, writer) = std::io::pipe().expect("`std::io::pipe()` succeeds");
    drop(reader);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_origin"))
        .arg("status")
        .current_dir(repo.root())
        .env("ORIGIN_CONFIG_DIR", repo.config())
        .stdout(writer)
        .output()
        .expect("`output()` succeeds");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// The id of the statement an `annotate` issued, parsed from its output.
fn issued(output: &str) -> String {
    let rest = output
        .split("statement ")
        .nth(1)
        .expect("`nth(1)` yields a value");
    rest.split(':')
        .next()
        .expect("`next()` yields a value")
        .to_owned()
}

#[test]
fn withdrawing_takes_a_statement_back() {
    let repo = Repo::new();
    repo.ok(&["describe", "Ours"]);
    let passed = issued(&repo.ok(&["annotate", "@", "review", "--pass"]));
    let withdrew = repo.ok(&["annotate", "@", "review", "--withdraw", "-m", "Too hasty"]);
    assert!(
        withdrew.starts_with(&format!("Withdrew statement {passed} with statement ")),
        "{withdrew}"
    );
    let revision = revision_of(&repo).short();
    assert!(
        withdrew.ends_with(&format!(": review about revision {revision}\n")),
        "{withdrew}"
    );
    let listed = repo.ok(&["statements"]);
    assert!(
        listed.contains(&format!("{passed} review pass by user:ada (superseded by ")),
        "{listed}"
    );
    assert!(
        listed.contains(" review withdrawn by user:ada\n    payload: Too hasty\n"),
        "{listed}"
    );
}

#[test]
fn withdrawing_needs_a_statement_to_take_back() {
    let repo = Repo::new();
    repo.ok(&["describe", "Ours"]);
    let nothing = "no `review` statement about revision";
    assert!(
        repo.fails(&["annotate", "@", "review", "--withdraw"])
            .contains(nothing)
    );
    repo.ok(&["annotate", "@", "review", "--fail"]);
    repo.ok(&["annotate", "@", "review", "--withdraw"]);
    assert!(
        repo.fails(&["annotate", "@", "review", "--withdraw"])
            .contains(nothing)
    );
    let inputs = repo.fails(&["annotate", "@", "ci.test", "--withdraw", "--inputs", "src"]);
    assert!(inputs.contains("cannot be used with"), "{inputs}");
}

#[test]
fn a_promoted_result_is_withdrawn_where_it_ran() {
    let repo = Repo::new();
    repo.write("src/lib.rs", "fn a() {}\n");
    repo.ok(&["annotate", "@", "ci.test", "--pass", "--inputs", "src"]);
    let ran = revision_of(&repo).short();
    repo.ok(&["new"]);
    repo.write("docs.md", "docs\n");
    assert!(repo.ok(&["promote"]).contains("Promoted ci.test pass"));
    let refused = repo.fails(&["annotate", "@", "ci.test", "--withdraw"]);
    assert!(
        refused.contains(&format!(
            "withdraw it there, with `origin annotate {ran} ci.test --withdraw`"
        )),
        "{refused}"
    );
}

#[test]
fn statements_about_statements_show_under_them() {
    let repo = Repo::new();
    let failed = issued(&repo.ok(&["annotate", "@", "ci.test", "--fail"]));
    let on = |args: &[&str]| repo.ok(&[&["annotate", "--on", &failed[..8]], args].concat());
    let marked = on(&["flaky", "--neutral", "-m", "Timeout on CI"]);
    assert!(
        marked.contains(&format!(": flaky neutral about statement {failed}\n")),
        "{marked}"
    );
    let flaky = issued(&marked);
    let listed = repo.ok(&["statements"]);
    assert!(
        listed.ends_with(&format!(
            "{failed} ci.test fail by user:ada\n    {flaky} flaky neutral by user:ada\n        \
             payload: Timeout on CI\n"
        )),
        "{listed}"
    );

    let withdrew = on(&["flaky", "--withdraw"]);
    assert!(
        withdrew.starts_with(&format!("Withdrew statement {flaky} with statement ")),
        "{withdrew}"
    );
    assert!(withdrew.ends_with(&format!(": flaky about statement {failed}\n")));
    let listed = repo.ok(&["statements"]);
    assert!(listed.contains("\n    "), "{listed}");
    assert!(
        listed.contains(" flaky withdrawn by user:ada\n"),
        "{listed}"
    );
}

#[test]
fn a_payload_the_repository_lacks_is_unavailable() {
    let repo = Repo::new();
    repo.ok(&["annotate", "@", "review", "--pass", "-m", "Looks good"]);
    let hex = EncodedObject::attachment(b"Looks good").id().to_hex();
    fs::remove_file(repo.path(&format!(
        ".origin/objects/loose/{}/{}",
        &hex[..2],
        &hex[2..]
    )))
    .expect("the annotation payload exists to remove");
    let listed = repo.ok(&["statements"]);
    assert!(
        listed.contains("    payload: unavailable here\n"),
        "{listed}"
    );
}

#[test]
fn annotating_a_statement_needs_one_and_no_inputs() {
    let repo = Repo::new();
    let mut ids = Vec::new();
    for kind in 0..17 {
        let kind = format!("check.k{kind}");
        ids.push(issued(&repo.ok(&["annotate", "@", &kind, "--pass"])));
    }
    let digit = (0..16)
        .map(|digit| format!("{digit:x}"))
        .find(|digit| {
            ids.iter()
                .filter(|id| id.starts_with(digit.as_str()))
                .count()
                > 1
        })
        .expect("two of seventeen statement ids share a first hex digit");
    let ambiguous = repo.fails(&["annotate", "--on", &digit, "flaky", "--neutral"]);
    assert!(
        ambiguous.contains("could be any of the statements"),
        "{ambiguous}"
    );
    let unknown = repo.fails(&["annotate", "--on", "0000000000", "flaky", "--neutral"]);
    assert!(
        unknown.contains("no statement has an id starting with"),
        "{unknown}"
    );
    let invalid = repo.fails(&["annotate", "--on", "", "flaky", "--neutral"]);
    assert!(invalid.contains("is not a statement id"), "{invalid}");
    for declared in [
        &["--inputs", "src"][..],
        &["--definition", "x"],
        &["--toolchain", "x"],
        &["--external"],
    ] {
        for verdict in [
            &["--on", &ids[0], "flaky", "--pass"][..],
            &["@", "flaky", "--withdraw"],
        ] {
            let args = [&["annotate"][..], verdict, declared].concat();
            let refused = repo.fails(&args);
            assert!(
                refused.contains("cannot be used with"),
                "{args:?}: {refused}"
            );
        }
    }
    let both = repo.fails(&["annotate", "--on", &ids[0], "@", "flaky", "--pass"]);
    assert!(both.contains("with --on, give the kind alone"), "{both}");
    let outside = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let bad = repo.run(outside.path(), &["annotate", "@", "Bad Kind!", "--pass"]);
    assert_eq!(bad.status.code(), Some(2));
    let error = String::from_utf8_lossy(&bad.stderr);
    assert!(
        error.starts_with("error: invalid kind `Bad Kind!`"),
        "{error}"
    );
    assert!(error.contains("\nUsage: origin annotate "), "{error}");
}

#[test]
fn an_argument_that_is_not_utf8_is_no_panic() {
    use std::os::unix::ffi::OsStrExt;
    let repo = Repo::new();
    let path = std::ffi::OsStr::from_bytes(b"gone\xff");
    let output = repo
        .command(repo.root(), &["workspace", "rm"])
        .arg(path)
        .output()
        .expect("`output()` succeeds");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("error: "), "{stderr}");
}

#[test]
fn a_repository_is_one_working_copy_however_init_spells_it() {
    let repo = Repo::new();
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    fs::create_dir(dir.path().join("real")).expect("`fs::create_dir()` succeeds");
    std::os::unix::fs::symlink("real", dir.path().join("link"))
        .expect("`std::os::unix::fs::symlink()` succeeds");
    for path in ["repo", "a/b/repo"] {
        let init = repo
            .command(dir.path(), &["init", &format!("link/{path}")])
            .output()
            .expect("`output()` succeeds");
        assert!(init.status.success(), "{init:?}");
        let real = fs::canonicalize(dir.path().join("real").join(path))
            .expect("`fs::canonicalize()` succeeds");
        let undo = repo
            .command(&real, &["undo"])
            .output()
            .expect("`output()` succeeds");
        let error = String::from_utf8_lossy(&undo.stderr);
        assert!(
            error.contains("nothing to undo but the creation of"),
            "{error}"
        );
    }
}

#[test]
fn other_commands_run_plugins_from_the_path() {
    let repo = Repo::new();
    repo.write("file", "edited\n");
    let plugins = tempfile::tempdir().expect("a temporary directory is created");
    let plugin = plugins.path().join("origin-hello");
    fs::write(
        &plugin,
        "#!/bin/sh\necho \"$@\"\necho \"$ORIGIN_REPOSITORY $ORIGIN_REVISION $ORIGIN_REMOTE\"\n\
         [ -z \"$ORIGIN_REPOSITORY\" ] || \"$ORIGIN_BIN\" record\nexit 7\n",
    )
    .expect("the file is written");
    fs::set_permissions(&plugin, fs::Permissions::from_mode(0o755))
        .expect("the permissions are set");
    let run = |cwd: &std::path::Path, args: &[&str]| {
        let mut path = std::ffi::OsString::from(plugins.path());
        path.push(":");
        path.push(common::path_with_plugins());
        repo.user()
            .command(cwd, args)
            .env("PATH", path)
            .output()
            .expect("the command runs")
    };

    let saved = repo.revision();
    let output = run(repo.root(), &["hello", "--loud", "world"]);
    assert_eq!(output.status.code(), Some(7), "the plugin's exit code");
    let stdout = String::from_utf8(output.stdout).expect("the output is UTF-8");
    let recorded = repo.revision();
    assert_ne!(saved, recorded, "`origin record` recorded the edits");
    assert_eq!(
        stdout,
        format!(
            "--loud world\n{} {saved} \n{recorded} user:ada\n",
            fs::canonicalize(repo.path(".origin"))
                .expect("the path resolves")
                .display()
        ),
        "the last recorded revision and no remote, then the draft's"
    );
    assert!(repo.ok(&["status"]).ends_with("A file\n"));

    let outside = tempfile::tempdir().expect("a temporary directory is created");
    let output = run(outside.path(), &["hello"]);
    assert_eq!(
        String::from_utf8(output.stdout).expect("the output is UTF-8"),
        "\n  \n"
    );
    let error = repo.fails(&["nosuch"]);
    assert!(
        error.contains("`nosuch` is not an origin command, and no `origin-nosuch` is on PATH"),
        "{error}"
    );
}

#[test]
fn a_move_marker_that_cannot_be_read_is_kept_and_stops_moves() {
    let repo = Repo::new();
    repo.write("a", "a\n");
    repo.ok(&["describe", "First"]);
    let first = repo.change();
    repo.ok(&["new", "Second"]);
    let second = repo.change();
    repo.write("b", "b\n");
    repo.ok(&["describe", "Second"]);
    let marker = repo.path(".origin/moving");
    fs::create_dir(&marker).expect("`fs::create_dir(&marker)` succeeds");

    let status = repo.run(repo.root(), &["status"]);
    let warning = String::from_utf8_lossy(&status.stderr);
    assert!(status.status.success(), "{warning}");
    assert!(warning.starts_with("warning: cannot read "), "{warning}");
    assert!(marker.is_dir(), "kept");
    let pointer = repo.read(".origin/workspace");
    let refused = repo.fails(&["describe", "Second, still"]);
    assert!(
        refused.contains("cannot be read: check the files"),
        "{refused}"
    );
    assert_eq!(repo.read(".origin/workspace"), pointer);
    let refused = repo.fails(&["edit", &first]);
    assert!(
        refused.contains("cannot be read: check the files"),
        "{refused}"
    );
    assert_eq!(repo.read("b"), "b\n");
    fs::remove_dir(&marker).expect("`fs::remove_dir(&marker)` succeeds");
    let evolog = repo.ok(&["evolog", &second]);
    assert!(!evolog.contains("Second, still"), "{evolog}");
    repo.ok(&["describe", "Second, at last"]);
    assert!(!repo.ok(&["status"]).contains("divergent"));
    repo.ok(&["edit", &first]);
}

#[test]
fn statements_are_promoted_where_their_inputs_are_unchanged() {
    let repo = Repo::new();
    repo.write("src/lib.rs", "fn a() {}\n");
    repo.write("docs/guide.md", "# Guide\n");
    repo.write("lint.log", "all clean\n");
    let lint = repo.ok(&[
        "annotate",
        "@",
        "ci.lint",
        "--pass",
        "--inputs",
        "src",
        "--definition",
        "cargo clippy",
        "--payload",
        "lint.log",
    ]);
    assert!(lint.contains(": ci.lint pass about revision "), "{lint}");
    assert!(lint.contains("\nInput digest: "), "{lint}");
    repo.ok(&[
        "annotate",
        "@",
        "docs.test",
        "--fail",
        "--inputs",
        "src",
        "docs",
    ]);
    let rerun = repo.ok(&[
        "annotate",
        "@",
        "docs.test",
        "--pass",
        "--inputs",
        "src",
        "docs",
    ]);
    assert!(rerun.contains("\nSupersedes statement "), "{rerun}");
    repo.ok(&[
        "annotate",
        "@",
        "links",
        "--pass",
        "--inputs",
        "docs",
        "--external",
    ]);
    repo.ok(&["annotate", "@", "review", "--neutral"]);

    let statements = repo.ok(&["statements"]);
    assert_eq!(
        statements.matches(" by user:ada").count(),
        5,
        "{statements}"
    );
    assert!(
        statements.contains("docs.test fail by user:ada (superseded by "),
        "{statements}"
    );
    assert!(
        statements.contains("    inputs: docs, and external\n"),
        "{statements}"
    );
    assert!(
        statements.contains("    payload: all clean\n"),
        "{statements}"
    );

    repo.ok(&["new", "Document more"]);
    repo.write("docs/guide.md", "# Guide\nMore.\n");
    let promoted = repo.ok(&["promote"]);
    assert!(
        promoted.starts_with("Promoted ci.lint pass by user:ada as statement "),
        "{promoted}"
    );
    assert_eq!(promoted.lines().count(), 1, "{promoted}");
    assert!(repo.ok(&["promote"]).starts_with("Nothing to promote"));
    let statements = repo.ok(&["statements", "@"]);
    assert!(
        statements.contains(" ci.lint pass by node:ada\n"),
        "{statements}"
    );
    assert!(
        statements.contains("    promoted from statement "),
        "{statements}"
    );
    assert!(
        statements.contains("    payload: all clean\n"),
        "{statements}"
    );

    assert!(
        repo.fails(&["annotate", "@", "core.conflict", "--fail"])
            .contains("is a reserved kind")
    );
    assert!(repo.fails(&["annotate", "@", "ci.lint"]).contains("--pass"));
    assert!(
        repo.ok(&["gc"])
            .starts_with("Dropped 0 payloads past their retention")
    );
}

#[test]
fn workspaces_share_the_repository_with_changes_of_their_own() {
    let repo = Repo::new();
    repo.write("shared", "base\n");
    repo.write("dir/run.sh", "#!/bin/sh\n");
    fs::set_permissions(repo.path("dir/run.sh"), fs::Permissions::from_mode(0o755))
        .expect("`fs::set_permissions()` succeeds");
    repo.ok(&["describe", "Base"]);
    repo.ok(&["new", "Main work"]);
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let ws = others.path().join("ws");

    let change = repo.workspace(&ws, &[]);
    assert_eq!(
        fs::read_to_string(ws.join("shared")).expect("`fs::read_to_string()` succeeds"),
        "base\n"
    );
    let mode = fs::metadata(ws.join("dir/run.sh"))
        .expect("`fs::metadata()` succeeds")
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "still executable");
    fs::write(ws.join("shared"), "agent\n").expect("`fs::write()` succeeds");
    repo.ok_in(&ws.join("dir"), &["describe", "Agent work"]);
    let status = repo.ok_in(&ws, &["status"]);
    assert!(
        status.starts_with(&format!("Working copy: {change} Agent work\nOn top of: ")),
        "{status}"
    );
    assert!(status.ends_with("M shared\n"), "{status}");

    assert_eq!(repo.read("shared"), "base\n");
    assert!(repo.ok(&["show", &change]).contains("+agent\n"));
    let list = repo.ok(&["workspace", "list"]);
    let lines: Vec<_> = list.lines().collect();
    assert_eq!(lines.len(), 2, "{list}");
    assert!(lines[0].starts_with("@ ") && lines[0].ends_with(" Main work"));
    assert!(lines[1].starts_with("  ") && lines[1].ends_with(" Agent work"));

    let same = others.path().join("same");
    assert_eq!(repo.workspace(&same, &["--change", &change]), change);
    assert_eq!(
        fs::read_to_string(same.join("shared")).expect("`fs::read_to_string()` succeeds"),
        "agent\n"
    );
}

#[test]
fn a_move_that_fails_takes_its_files_back() {
    let repo = Repo::new();
    repo.write("ro/keep", "keep\n");
    repo.write("ro/new", "new\n");
    let first = repo.change();
    repo.ok(&["new"]);
    let second = repo.change();
    fs::remove_file(repo.path("ro/new")).expect("`fs::remove_file()` succeeds");
    repo.write("extra", "extra\n");
    if fs::metadata(repo.path("extra"))
        .expect("`fs::metadata()` succeeds")
        .uid()
        == 0
    {
        return;
    }
    fs::set_permissions(repo.path("ro"), fs::Permissions::from_mode(0o555))
        .expect("`fs::set_permissions()` succeeds");
    let refused = repo.fails(&["edit", &first]);
    fs::set_permissions(repo.path("ro"), fs::Permissions::from_mode(0o755))
        .expect("`fs::set_permissions()` succeeds");
    assert!(refused.contains("ro/new"), "{refused}");
    assert_eq!(repo.read("extra"), "extra\n", "taken back");
    assert_eq!(repo.change(), second);
    let status = repo.ok(&["status"]);
    assert!(status.ends_with("A extra\nD ro/new\n"), "{status}");
}

#[test]
fn a_clean_workspace_behind_its_change_is_removed() {
    let repo = Repo::new();
    repo.write("shared", "base\n");
    repo.ok(&["describe", "Shared"]);
    let change = repo.change();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let (clean, edited) = (others.path().join("clean"), others.path().join("edited"));
    repo.workspace(&clean, &["--change", &change]);
    repo.workspace(&edited, &["--change", &change]);
    assert!(repo.ok(&["land"]).contains(" on main #1\n"));

    repo.ok(&[
        "workspace",
        "rm",
        clean.to_str().expect("`to_str()` yields a value"),
    ]);
    assert!(!clean.exists());
    fs::write(edited.join("notes"), "mine\n").expect("`fs::write()` succeeds");
    let refused = repo.fails(&[
        "workspace",
        "rm",
        edited.to_str().expect("`to_str()` yields a value"),
    ]);
    assert!(refused.contains("`origin pull`"), "{refused}");
    assert!(edited.join("notes").exists());
}

#[test]
fn removing_a_workspace_keeps_its_work() {
    let repo = Repo::new();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let ws = others.path().join("ws");
    let change = repo.workspace(&ws, &[]);
    fs::write(ws.join("unsaved"), "not snapshotted yet\n").expect("`fs::write()` succeeds");

    let removed = repo.ok(&[
        "workspace",
        "rm",
        ws.to_str().expect("`to_str()` yields a value"),
    ]);
    assert!(removed.starts_with(&format!("Kept its working copy: {change} ")));
    assert!(!ws.exists());
    assert_eq!(repo.ok(&["workspace", "list"]).lines().count(), 1);
    assert!(
        repo.ok(&["show", &change])
            .contains("+not snapshotted yet\n")
    );

    let own = others.path().join("own");
    let change = repo.workspace(&own, &[]);
    let removed = repo.ok_in(&own, &["workspace", "rm", "."]);
    assert!(removed.starts_with(&format!("Kept its working copy: {change} ")));
    assert!(!own.exists());

    assert!(
        repo.fails(&["workspace", "rm", "."])
            .contains("is the main working copy")
    );
    assert!(
        repo.fails(&[
            "workspace",
            "rm",
            ws.to_str().expect("`to_str()` yields a value")
        ])
        .contains("is not a workspace of this repository")
    );
    assert!(
        repo.fails(&["workspace", "new", "nested"])
            .contains("is inside a working copy")
    );
    fs::write(others.path().join("file"), "").expect("`fs::write()` succeeds");
    assert!(
        repo.fails(&[
            "workspace",
            "new",
            others.path().to_str().expect("`to_str()` yields a value")
        ])
        .contains("is not empty")
    );
}

#[test]
fn landing_moves_the_working_copy_onto_the_target() {
    let repo = Repo::new();
    repo.write("a", "a\n");
    repo.ok(&["describe", "Add a"]);
    let first = repo.change();
    repo.ok(&["new", "Add b"]);
    let second = repo.change();
    repo.write("b", "b\n");
    repo.ok(&["new"]);
    let empty = repo.change();

    let land = repo.ok(&["land"]);
    let lines: Vec<_> = land.lines().collect();
    assert!(
        lines[0].starts_with(&format!("Landed change {first}, revision ")),
        "{land}"
    );
    assert!(lines[0].ends_with(", on main #1"), "{land}");
    assert!(
        lines[1].starts_with(&format!("Landed change {second}, ")),
        "{land}"
    );
    assert_eq!(
        lines[2],
        format!("Landing change {empty} would change nothing on `main`")
    );
    assert!(
        repo.ok(&["status"])
            .contains("On top of: main #2\nNo changes.\n")
    );

    repo.write("c", "c\n");
    let land = repo.ok(&["land"]);
    assert!(land.contains(" on main #3\nWorking copy: "), "{land}");
    assert_ne!(repo.change(), empty);
    assert!(
        repo.ok(&["status"])
            .ends_with("On top of: main #3\nNo changes.\n")
    );
    assert_eq!(repo.read("c"), "c\n");

    let targets = repo.ok(&["targets"]);
    assert!(targets.starts_with("main #3 "), "{targets}");
    assert!(targets.contains("(node:ada)\npolicy #0 "), "{targets}");
}

#[test]
fn a_change_the_target_already_has_moves_onto_its_tip() {
    let repo = Repo::new();
    repo.write("f", "f\n");
    let ours = repo.change();
    repo.ok(&["new", "--on", "main", "The same file"]);
    repo.write("f", "f\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &ours]);
    let land = repo.ok(&["land"]);
    assert!(land.contains(" would change nothing on `main`\n"), "{land}");

    fs::remove_file(repo.path("f")).expect("`fs::remove_file()` succeeds");
    let land = repo.ok(&["land"]);
    assert!(land.starts_with("Landed change "), "{land}");
    assert!(!repo.path("f").exists());
}

#[test]
fn targets_fork_and_land_on_each_other() {
    let repo = Repo::new();
    repo.ok(&["target", "new", "overhaul", "--from", "main"]);
    assert!(
        repo.fails(&["target", "new", "overhaul", "--from", "main"])
            .contains("already named `overhaul`")
    );
    repo.ok(&["new", "--on", "overhaul", "Rework"]);
    repo.write("rework", "new\n");
    let land = repo.ok(&["land"]);
    assert!(
        land.contains(" on overhaul #1\n"),
        "lands where it's made: {land}"
    );

    let land = repo.ok(&["land", "--from", "overhaul", "--onto", "main"]);
    assert_eq!(land, "Landed `overhaul` on main #1\n");
    assert!(repo.ok(&["log", "main"]).starts_with("◆ main #1 "));
    assert!(repo.ok(&["log", "main"]).contains("\n    overhaul #1\n"));
}

#[test]
fn results_there_count_over_promoted_ones() {
    let repo = Repo::new();
    repo.require_tests();
    repo.ok(&["new", "--on", "main", "Library"]);
    repo.write("src/lib.rs", "fn a() {}\n");
    repo.ok(&["annotate", "@", "ci.test", "--pass", "--inputs", "src"]);
    assert!(repo.ok(&["land"]).contains(" on main #1\n"));
    let promoted = |description: &str| {
        repo.ok(&["new", "--on", "main", description]);
        repo.write(&format!("{description}.md"), "docs\n");
        assert!(repo.ok(&["promote"]).contains("Promoted ci.test pass"));
    };
    let waits = || {
        let landing = repo.ok(&["land"]);
        assert!(landing.starts_with("The landing of change "), "{landing}");
    };
    promoted("withdrawn");
    repo.ok(&["annotate", "@", "ci.test", "--pass", "--inputs", "src"]);
    repo.ok(&["annotate", "@", "ci.test", "--withdraw"]);
    waits();
    promoted("failed");
    repo.ok(&["annotate", "@", "ci.test", "--fail", "--inputs", "src"]);
    waits();
}

#[test]
fn landings_wait_for_the_evidence_policy_requires() {
    let repo = Repo::new();
    repo.require_tests();
    assert!(
        repo.ok(&["targets"])
            .contains("    requires ci.test pass from group:runners\n")
    );

    repo.ok(&["new", "--on", "main", "Feature"]);
    let change = repo.change();
    repo.write("src/lib.rs", "fn a() {}\n");
    let waiting = repo.ok(&["land"]);
    assert!(
        waiting.starts_with(&format!(
            "The landing of change {change} on `main` waits for ci.test pass from group:runners\n"
        )),
        "{waiting}"
    );
    assert_eq!(repo.ok(&["land", "--status"]), waiting);
    repo.ok(&["annotate", "@", "ci.test", "--fail", "--inputs", "src"]);
    repo.ok(&["annotate", "@", "ci.test", "--withdraw"]);
    assert_eq!(repo.ok(&["land", "--status"]), waiting);
    repo.ok(&["annotate", "@", "ci.test", "--pass", "--inputs", "src"]);
    assert_eq!(repo.ok(&["land", "--status"]), "No landing waits.\n");
    assert!(repo.ok(&["log", "main"]).contains("main #1 "));
    repo.ok(&["pull"]);

    repo.ok(&["new", "--on", "policy"]);
    let policy = repo.read("policy.toml").replace(
        "[targets.main]\nauthority = \"node:ada\"",
        "[targets.main]\nauthority = \"node:hosted\"",
    );
    let key = policy
        .lines()
        .find_map(|line| line.strip_prefix("\"ada\" = "))
        .expect("`find_map()` succeeds");
    repo.write(
        "policy.toml",
        &policy.replace("[nodes]\n", &format!("[nodes]\nhosted = {key}\n")),
    );
    repo.ok(&["land"]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("x", "x\n");
    assert!(
        repo.fails(&["land"])
            .contains("node:hosted is the authority of `main`")
    );
}

#[test]
fn conflicting_landings_are_flagged_and_wait() {
    let repo = Repo::new();
    repo.ok(&["describe", "One"]);
    repo.write("shared", "one\n");
    let one = repo.change();
    repo.ok(&["new", "--on", "main", "Two"]);
    repo.write("shared", "two\n");
    let two = repo.change();
    repo.ok(&["land", &one]);

    let conflict = repo.ok(&["land"]);
    assert!(
        conflict.starts_with(&format!(
            "The landing of change {two} on `main` conflicts in shared\n"
        )),
        "{conflict}"
    );
    assert!(
        repo.ok(&["statements"])
            .contains(" core.blocked by node:ada\n")
    );
    assert_eq!(repo.ok(&["land", "--status"]), conflict);

    repo.ok(&["pull"]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "updated\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &two]);
    let nested = repo.ok(&["pull"]);
    assert!(
        nested.contains("shared:1 ") && nested.contains("shared:2 "),
        "{nested}"
    );
    assert!(repo.fails(&["land"]).contains("unresolved conflicts"));
}

#[test]
fn converge_keeps_edits_outside_new_and_inherited_conflict_blocks() {
    let repo = Repo::new();
    repo.write("shared", "base\n");
    repo.ok(&["land"]);
    repo.write("shared", "upstream\n");
    let upstream = repo.change();
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "local\n");
    repo.ok(&["describe", "Work"]);
    let change = repo.change();
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let other = dir.path().join("other");
    repo.workspace(&other, &["--change", &change]);
    repo.ok(&["land", &upstream]);
    repo.ok(&["pull"]);
    let marked = repo.read("shared");

    fs::write(other.join("shared"), "local\nextra\n").expect("`fs::write()` succeeds");
    repo.ok_in(&other, &["describe", "Work"]);
    repo.ok_in(&other, &["converge", &change]);
    assert_eq!(
        fs::read_to_string(other.join("shared")).expect("`fs::read_to_string()` succeeds"),
        format!("{marked}extra\n")
    );
    assert!(
        repo.fails_in(&other, &["land"])
            .contains("unresolved conflicts")
    );

    let third = dir.path().join("third");
    repo.workspace(&third, &["--change", &change]);
    fs::write(other.join("shared"), format!("before\n{marked}extra\n"))
        .expect("`fs::write()` succeeds");
    repo.ok_in(&other, &["describe", "Insert before the block"]);
    fs::write(third.join("shared"), format!("{marked}after\n")).expect("`fs::write()` succeeds");
    repo.ok_in(&third, &["describe", "Edit after the block"]);
    let result = repo.ok_in(&third, &["converge", &change]);
    assert_eq!(
        fs::read_to_string(third.join("shared")).expect("`fs::read_to_string()` succeeds"),
        format!("before\n{marked}after\n")
    );
    assert!(result.contains("shared:2 "), "{result}");
}

#[test]
fn converge_merges_the_files_of_every_head() {
    let repo = Repo::new();
    for path in ["a", "b", "c"] {
        repo.write(path, "base\n");
    }
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    for changed in ["a", "b", "c"] {
        fs::write(&pointer, &started).expect("`fs::write(&pointer, &started)` succeeds");
        for path in ["a", "b", "c"] {
            repo.write(
                path,
                if path == changed {
                    "changed\n"
                } else {
                    "base\n"
                },
            );
        }
        repo.ok(&["describe", "Shared work"]);
    }
    let converged = repo.ok(&["converge", &change]);
    assert!(
        converged.ends_with(", merging their files\n"),
        "{converged}"
    );
    for path in ["a", "b", "c"] {
        assert_eq!(repo.read(path), "changed\n", "{path}");
    }
}

#[test]
fn converge_labels_the_side_holding_merged_heads() {
    let repo = Repo::new();
    repo.write("file", "base\n");
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    for side in ["one", "two", "three"] {
        fs::write(&pointer, &started).expect("`fs::write(&pointer, &started)` succeeds");
        repo.write("file", &format!("{side}\n"));
        repo.ok(&["describe", "Shared work"]);
    }
    repo.ok(&["converge", &change]);
    let file = repo.read("file");
    assert!(
        file.starts_with("<<<<<<< merged heads [origin:") && file.contains("]\n<<<<<<< "),
        "{file}"
    );
}

#[test]
fn commands_in_different_workspaces_run_concurrently() {
    const WORKSPACES: usize = 4;
    const EDITS: usize = 5;
    let repo = Repo::new();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let workspaces: Vec<_> = (0..WORKSPACES)
        .map(|i| {
            let root = others.path().join(format!("ws{i}"));
            let change = repo.workspace(&root, &[]);
            (root, change)
        })
        .collect();

    std::thread::scope(|scope| {
        for (root, _) in &workspaces {
            let repo = &repo;
            scope.spawn(move || {
                for edit in 0..EDITS {
                    fs::write(root.join("file"), edit.to_string()).expect("`fs::write()` succeeds");
                    repo.ok_in(root, &["describe", "Edit"]);
                }
            });
        }
    });

    let revisions = |change: &str| repo.ok(&["evolog", change]).lines().count() - 1;
    for (_, change) in &workspaces {
        assert_eq!(revisions(change), 1 + 2 * EDITS);
    }
    repo.ok(&["index", "rebuild"]);
    for (_, change) in &workspaces {
        assert_eq!(revisions(change), 1 + 2 * EDITS);
    }
}

#[test]
fn commands_in_one_workspace_wait_for_each_other() {
    let repo = Repo::new();
    let lock = fs::File::create(repo.path(".origin/lock")).expect("the file is created");
    lock.lock().expect("the lock is taken");
    let (mut status, _) = repo.spawn(&["status"]);
    // wall-clock: long enough for the command to have finished, were it not waiting.
    thread::sleep(Duration::from_millis(500));
    assert!(
        status
            .try_wait()
            .expect("the process status is readable")
            .is_none(),
        "it waits"
    );
    drop(lock);
    assert!(status.wait().expect("the process exits").success());
}

#[test]
fn workspaces_land_their_own_changes() {
    let repo = Repo::new();
    repo.write("unlanded", "main's own work\n");
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let (one, two) = (others.path().join("one"), others.path().join("two"));
    let first = repo.workspace(&one, &[]);
    let second = repo.workspace(&two, &[]);
    fs::write(one.join("a"), "a\n").expect("`fs::write()` succeeds");
    fs::write(two.join("b"), "b\n").expect("`fs::write()` succeeds");

    let land = repo.ok_in(&one, &["land"]);
    assert!(
        land.starts_with(&format!("Landed change {first}, revision ")),
        "{land}"
    );
    assert!(land.contains(" on main #1\nWorking copy: "), "{land}");
    let land = repo.ok_in(&two, &["land"]);
    assert!(land.contains(" on main #2\nWorking copy: "), "{land}");
    assert!(repo.ok(&["show", &first]).contains(" by user:ada\n"));
    assert!(repo.ok(&["show", &second]).contains(" by node:ada\n"));

    let status = repo.ok_in(&two, &["status"]);
    assert!(
        status.ends_with("On top of: main #2\nNo changes.\n"),
        "{status}"
    );
    assert_eq!(
        fs::read_to_string(two.join("a")).expect("`fs::read_to_string()` succeeds"),
        "a\n"
    );
    let status = repo.ok_in(&one, &["status"]);
    assert!(
        status.ends_with("On top of: main #1\nNo changes.\n"),
        "{status}"
    );
    assert!(!one.join("b").exists());
    let status = repo.ok(&["status"]);
    assert!(
        status.ends_with("On top of: main #0\nA unlanded\n"),
        "{status}"
    );
    assert!(!repo.path("a").exists());
}

#[test]
fn pull_follows_a_rebase_waiting_to_land() {
    let repo = Repo::new();
    repo.write("own", "own\n");
    repo.ok(&["describe", "Feature"]);
    let change = repo.change();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let other = others.path().join("other");
    repo.workspace(&other, &["--change", &change]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("upstream", "upstream\n");
    repo.ok(&["land"]);
    repo.ok(&["new", "--on", "policy"]);
    let policy = repo
        .read("policy.toml")
        .replace("# [groups]", "[groups]")
        .replace("# runners", "runners")
        .replace("# require", "require");
    repo.write("policy.toml", &policy);
    repo.ok(&["land"]);
    repo.ok(&["edit", &change]);
    assert!(repo.ok(&["land"]).contains("waits for ci.test"));

    fs::write(other.join("own"), "edited\n").expect("`fs::write()` succeeds");
    let status = repo.ok_in(&other, &["status"]);
    assert!(
        status.contains(&format!(
            "Behind: the landing queue rebased change {change} onto main #1"
        )),
        "{status}"
    );
    repo.ok_in(&other, &["pull"]);
    assert_eq!(
        fs::read_to_string(other.join("upstream")).expect("`fs::read_to_string()` succeeds"),
        "upstream\n"
    );
    assert_eq!(
        fs::read_to_string(other.join("own")).expect("`fs::read_to_string()` succeeds"),
        "edited\n"
    );
    let status = repo.ok_in(&other, &["status"]);
    assert!(status.contains("On top of: main #1\n"), "{status}");
    assert!(
        !status.contains("divergent") && !status.contains("Behind"),
        "{status}"
    );
}

#[test]
fn a_workspace_follows_its_change_once_it_lands_elsewhere() {
    let repo = Repo::new();
    repo.write("shared", "base\n");
    repo.ok(&["describe", "Shared"]);
    let change = repo.change();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let (clean, conflicting) = (
        others.path().join("clean"),
        others.path().join("conflicting"),
    );
    repo.workspace(&clean, &["--change", &change]);
    repo.workspace(&conflicting, &["--change", &change]);
    let pointer = clean.join(".origin/workspace");
    let before = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");

    assert!(repo.ok(&["land"]).contains(" on main #1\n"));
    repo.write("shared", "main\n");
    assert!(repo.ok(&["land"]).contains(" on main #2\n"));

    fs::write(clean.join("notes"), "mine\n").expect("`fs::write()` succeeds");
    let status = repo.ok_in(&clean, &["status"]);
    assert!(
        status.contains(&format!(
            "Behind: change {change} landed on main #1. Run `origin pull` to follow it, \
             with the edits made since.\n"
        )),
        "{status}"
    );
    assert!(status.contains("A notes\n"), "{status}");
    assert_eq!(
        fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds"),
        before,
        "left alone"
    );
    assert_eq!(
        fs::read_to_string(clean.join("shared")).expect("`fs::read_to_string()` succeeds"),
        "base\n"
    );
    let refused = repo.fails_in(&clean, &["describe", "More"]);
    assert!(
        refused.contains("run `origin pull` to follow it first"),
        "{refused}"
    );

    let pulled = repo.ok_in(&clean, &["pull"]);
    assert!(pulled.contains("On top of: main #2\n"), "{pulled}");
    assert_eq!(
        fs::read_to_string(clean.join("shared")).expect("`fs::read_to_string()` succeeds"),
        "main\n"
    );
    assert!(
        repo.ok_in(&clean, &["status"])
            .ends_with("On top of: main #2\nA notes\n")
    );

    fs::write(conflicting.join("shared"), "mine\n").expect("`fs::write()` succeeds");
    let pulled = repo.ok_in(&conflicting, &["pull"]);
    assert!(pulled.contains("Conflicts: shared."), "{pulled}");
    let shared =
        fs::read_to_string(conflicting.join("shared")).expect("`fs::read_to_string()` succeeds");
    assert!(
        shared.contains("mine\n") && shared.contains("main\n") && shared.contains("<<<<<<<"),
        "{shared}"
    );
    let refused = repo.fails_in(&conflicting, &["land"]);
    assert!(refused.contains("shared"), "{refused}");
    repo.write("other", "main\n");
    assert!(repo.ok(&["land"]).contains(" on main #3\n"));
    let pulled = repo.ok_in(&conflicting, &["pull"]);
    assert!(pulled.contains("On top of: main #3\n"), "{pulled}");
    assert!(pulled.contains("Conflicts: shared."), "{pulled}");
    assert!(repo.fails_in(&conflicting, &["land"]).contains("shared"));
    fs::write(conflicting.join("shared"), "resolved\n").expect("`fs::write()` succeeds");
    assert!(
        repo.ok_in(&conflicting, &["land"])
            .contains(" on main #4\n")
    );
}

#[test]
fn a_refused_pull_writes_nothing() {
    let repo = Repo::new();
    repo.write("own", "own\n");
    repo.ok(&["describe", "Feature"]);
    let change = repo.change();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let other = others.path().join("other");
    repo.workspace(&other, &["--change", &change]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("upstream", "upstream\n");
    assert!(repo.ok(&["land"]).contains(" on main #1\n"));

    fs::write(other.join("own"), "edited\n").expect("`fs::write()` succeeds");
    let socket = std::os::unix::net::UnixListener::bind(other.join("upstream"))
        .expect("`std::os::unix::net::UnixListener::bind()` succeeds");
    repo.ok_in(&other, &["describe", "Feature"]);
    let evolog = repo.ok_in(&other, &["evolog", &change]);
    let refused = repo.fails_in(&other, &["pull"]);
    assert!(
        refused.contains("untracked files block checkout"),
        "{refused}"
    );
    assert_eq!(repo.ok_in(&other, &["evolog", &change]), evolog);
    assert_eq!(
        fs::read_to_string(other.join("own")).expect("`fs::read_to_string()` succeeds"),
        "edited\n"
    );

    drop(socket);
    fs::remove_file(other.join("upstream")).expect("`fs::remove_file()` succeeds");
    let pulled = repo.ok_in(&other, &["pull"]);
    assert!(pulled.contains("On top of: main #1\n"), "{pulled}");
    let status = repo.ok_in(&other, &["status"]);
    assert!(!status.contains("divergent"), "{status}");
}

#[test]
fn undo_moves_the_working_copy_back_one_operation_at_a_time() {
    let repo = Repo::new();
    let first = repo.change();
    repo.write("a", "a\n");
    repo.ok(&["describe", "Add a"]);
    repo.ok(&["new", "Second"]);
    assert_ne!(repo.change(), first);

    let undone = repo.ok(&["undo"]);
    assert!(undone.starts_with("Undid #"), "{undone}");
    assert!(undone.contains(": origin new Second\n"), "{undone}");
    assert_eq!(repo.change(), first);

    repo.ok(&["describe", "Renamed"]);
    repo.ok(&["undo"]);
    let status = repo.ok(&["status"]);
    assert!(
        status.starts_with(&format!("Working copy: {first} Add a\n")),
        "{status}"
    );
    assert!(!repo.ok(&["evolog", &first]).contains("divergent"));

    repo.ok(&["undo"]);
    let status = repo.ok(&["status"]);
    assert!(status.starts_with(&format!("Working copy: {first} (no description)\n")));
    assert!(status.ends_with("A a\n"), "the edits stay: {status}");
    assert!(
        repo.fails(&["undo"])
            .contains("nothing to undo but the creation")
    );
}

#[test]
fn undoing_a_resolution_restores_the_conflict() {
    let repo = Repo::new();
    repo.write("image", "base\0");
    repo.ok(&["describe", "Shared work"]);
    let change = repo.change();
    let pointer = repo.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("`fs::read_to_string(&pointer)` succeeds");
    repo.write("image", "left\0");
    repo.ok(&["describe", "Shared work"]);
    fs::write(&pointer, started).expect("`fs::write(&pointer, started)` succeeds");
    repo.write("image", "right\0");
    repo.ok(&["converge", &change]);
    repo.ok(&["resolve", "image"]);
    assert!(!repo.ok(&["status"]).contains("Conflicts"));

    repo.ok(&["undo"]);
    assert!(repo.ok(&["status"]).contains("Conflicts: image."));
    assert!(repo.fails(&["land"]).contains("unresolved conflicts"));
}

#[test]
fn undo_moves_only_its_own_workspace() {
    let repo = Repo::new();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let ws = others.path().join("ws");
    repo.workspace(&ws, &[]);
    repo.ok_in(&ws, &["new", "Agent work"]);
    repo.ok(&["new", "Main work"]);
    let main = repo.change();

    let agent = repo.ok_in(&ws, &["undo"]);
    assert!(agent.contains(": origin new Agent work\n"), "{agent}");
    assert_eq!(repo.change(), main);

    let log = repo.ok(&["op", "log"]);
    let headers: Vec<_> = log
        .lines()
        .filter(|line| !line.starts_with("    "))
        .collect();
    assert!(
        headers[0].starts_with("○ #") && headers[0].ends_with(": origin undo"),
        "{log}"
    );
    assert!(headers[1].starts_with("@ #") && headers[1].ends_with(": origin new Main work"));
    assert!(headers[1].contains(&repo.root().display().to_string()));
    assert!(log.contains("    undid #"), "{log}");
    assert_eq!(
        repo.ok(&["op", "log", "-n", "1"]).lines().count(),
        2,
        "the undo, and its move"
    );
}

#[test]
fn undo_keeps_the_recovered_description_and_later_edits() {
    let repo = Repo::new();
    let before = repo.read(".origin/workspace");
    repo.ok(&["describe", "Recovered"]);
    let saved = revision_of(&repo);
    let store = Store::new(repo.path(".origin"), Native::default());
    let revision: Revision = store.get(saved).expect("the revision was published");
    let tree = revision.snapshot;
    repo.write(".origin/workspace", &before);
    repo.write(
        ".origin/moving",
        &format!("{tree} {tree} {saved} {saved} command\n"),
    );
    repo.write("notes", "after the crash\n");

    repo.ok(&["new", "Next"]);
    repo.ok(&["undo"]);
    assert_eq!(repo.read("notes"), "after the crash\n");
    assert!(repo.ok(&["status"]).contains(" Recovered\n"));
}

#[test]
fn a_move_cut_short_is_finished_without_losing_edits() {
    let repo = Repo::new();
    repo.write("a", "a\n");
    repo.write("keep", "keep\n");
    repo.write("ro/b", "b\n");
    repo.ok(&["describe", "First"]);
    let first = repo.change();
    let revision = repo.revision();
    repo.ok(&["new", "Second"]);
    repo.write("a", "changed\n");
    fs::remove_file(repo.path("ro/b")).expect("`fs::remove_file()` succeeds");

    repo.crash_reading(repo.root(), b"b\n", &["edit", &first], || {
        fs::read_to_string(repo.path("a")).is_ok_and(|a| a == "a\n")
    });
    assert!(repo.path(".origin/moving").exists());
    repo.write("notes", "mine\n");
    repo.write("keep", "edited\n");

    let [status, notice] = repo.ok_with_errors(repo.root(), &["status"]);
    assert!(
        notice.starts_with("Finished moving the working copy to "),
        "{notice}"
    );
    assert!(
        status.contains("Working copy: ") && status.contains("A notes\n"),
        "{status}"
    );
    assert_eq!(repo.read("ro/b"), "b\n");
    assert_eq!(repo.read("keep"), "edited\n");
    assert_eq!(repo.read("notes"), "mine\n");
    assert!(!repo.path(".origin/moving").exists());
    assert_eq!(repo.revision(), revision);
    let evolog = repo.ok(&["evolog", &first]);
    assert!(evolog.contains(&revision[..12]), "{evolog}");
}

#[test]
fn a_move_cut_short_before_its_revision_is_written_is_taken_back() {
    let repo = Repo::new();
    repo.write("own", "own\n");
    repo.ok(&["describe", "Feature"]);
    let change = repo.change();
    let others = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let other = others.path().join("other");
    repo.workspace(&other, &["--change", &change]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("upstream", "upstream\n");
    repo.write("ro/b", "b\n");
    assert!(repo.ok(&["land"]).contains(" on main #1\n"));

    fs::remove_file(repo.path("upstream")).expect("`fs::remove_file()` succeeds");
    let evolog = repo.ok_in(&other, &["evolog", &change]);
    repo.crash_reading(&other, b"upstream\n", &["pull"], || {
        fs::read_to_string(other.join("ro/b")).is_ok_and(|b| b == "b\n")
    });
    assert!(other.join(".origin/moving").exists());
    fs::write(other.join("own"), "edited\n").expect("`fs::write()` succeeds");

    let [_, notice] = repo.ok_with_errors(&other, &["status"]);
    assert!(notice.starts_with("Took back a move"), "{notice}");
    assert!(!other.join("ro/b").exists());
    assert!(!other.join("upstream").exists());
    assert_eq!(
        fs::read_to_string(other.join("own")).expect("`fs::read_to_string()` succeeds"),
        "edited\n"
    );
    assert!(!other.join(".origin/moving").exists());
    assert_eq!(repo.ok_in(&other, &["evolog", &change]), evolog);
    let pulled = repo.ok_in(&other, &["pull"]);
    assert!(pulled.contains("On top of: main #1\n"), "{pulled}");
}

#[test]
fn an_unreadable_move_marker_leaves_the_files() {
    let repo = Repo::new();
    repo.write("a", "a\n");
    repo.ok(&["describe", "First"]);
    let first = repo.revision();
    fs::write(repo.path(".origin/moving"), b"").expect("`fs::write()` succeeds");
    repo.write("a", "half checked out\n");
    let [_, notice] = repo.ok_with_errors(repo.root(), &["status"]);
    assert!(
        notice.starts_with("Found a move of the working copy a crash cut short"),
        "{notice}"
    );
    assert_eq!(repo.read("a"), "half checked out\n");
    assert_eq!(repo.revision(), first, "the draft has it");
    assert!(!repo.path(".origin/moving").exists());
    assert_eq!(
        fs::read_dir(repo.path(".origin/oplog/writers"))
            .expect("`fs::read_dir()` succeeds")
            .count(),
        0,
        "every write is done, and durable"
    );
}

/// Makes the stored object holding `content` unreadable, or readable again.
/// Writers still skip writing it, because the store already has it.
fn unreadable_object(repo: &Repo, content: &[u8], unreadable: bool) {
    let stored = repo.stored_object(content);
    let mode = if unreadable { 0o000 } else { 0o444 };
    fs::set_permissions(stored, fs::Permissions::from_mode(mode))
        .expect("`fs::set_permissions()` succeeds");
}

#[test]
fn a_refused_move_cut_short_is_taken_back() {
    let repo = Repo::new();
    repo.write("a", "a file\n");
    repo.ok(&["describe", "File"]);
    let file = repo.change();
    repo.ok(&["new", "Directory"]);
    fs::remove_file(repo.path("a")).expect("`fs::remove_file()` succeeds");
    repo.write("a/b", "in a directory\n");
    repo.write("only here", "only here\n");
    repo.ok(&["describe", "Directory"]);
    let revision = repo.revision();

    unreadable_object(&repo, b"a file\n", true);
    unreadable_object(&repo, b"only here\n", true);
    repo.fails(&["edit", &file]);
    assert!(repo.path(".origin/moving").exists());
    unreadable_object(&repo, b"a file\n", false);
    unreadable_object(&repo, b"only here\n", false);

    let status = repo.ok(&["status"]);
    assert!(status.contains(" Directory\n"), "{status}");
    assert_eq!(repo.read("only here"), "only here\n");
    assert_eq!(repo.read("a/b"), "in a directory\n");
    assert_eq!(repo.revision(), revision);
    assert!(!repo.path(".origin/moving").exists());
}

#[test]
fn a_move_that_cannot_be_finished_leaves_the_files() {
    let repo = Repo::new();
    repo.write("a", "a\n");
    repo.write("ro/b", "b\n");
    repo.ok(&["describe", "First"]);
    let first = repo.change();
    repo.ok(&["new", "Second"]);
    repo.write("a", "changed\n");
    fs::remove_file(repo.path("ro/b")).expect("`fs::remove_file()` succeeds");
    repo.ok(&["status"]);

    repo.crash_reading(repo.root(), b"b\n", &["edit", &first], || {
        fs::read_to_string(repo.path("a")).is_ok_and(|a| a == "a\n")
    });
    assert!(repo.path(".origin/moving").exists());
    unreadable_object(&repo, b"b\n", true);

    let [status, notice] = repo.ok_with_errors(repo.root(), &["status"]);
    assert!(
        notice.starts_with("Cannot finish a move of the working copy a crash cut short"),
        "{notice}"
    );
    assert!(status.contains(" Second\n"), "{status}");
    assert_eq!(repo.read("a"), "a\n");
    assert!(!repo.path(".origin/moving").exists());
    repo.ok(&["log"]);
}

#[test]
fn watch_prints_events_from_a_cursor_or_as_they_happen() {
    let repo = Repo::new();
    let line = |receive: &mpsc::Receiver<String>| {
        receive
            .recv_timeout(Duration::from_secs(20))
            .expect("`recv_timeout(Duration::from_secs(20))` succeeds")
    };
    let (mut all, receive) = repo.spawn(&["watch", "--since", "0"]);
    let policy = line(&receive);
    assert!(
        policy.contains(" target.advanced target=policy seq=0 "),
        "{policy}"
    );
    all.kill().expect("`kill()` succeeds");

    let (mut checks, receive) = repo.spawn(&["watch", "--kind", "ci.*"]);
    // wall-clock: the command reads the log in the background, which nothing signals.
    thread::sleep(Duration::from_millis(500));
    repo.ok(&["describe", "Work"]);
    repo.ok(&["annotate", "@", "ci.test", "--pass"]);
    let issued = line(&receive);
    checks.kill().expect("`kill()` succeeds");
    let fields: Vec<_> = issued.split(' ').collect();
    assert!(fields[0].parse::<u64>().is_ok(), "a cursor first: {issued}");
    assert_eq!(fields[1], "statement.issued");
    assert!(
        issued.contains(" kind=ci.test verdict=pass issuer=user:ada"),
        "{issued}"
    );
}

fn rebase_on_main(store: &Store, head: RevisionId) -> Revision {
    let tip = store
        .head(&origin_shared::TargetName::MAIN)
        .expect("the tip is read")
        .expect("main exists");
    Revision {
        predecessors: vec![head],
        author: "node:ada".parse().expect("the text parses"),
        base: origin_shared::Base::Acceptance(tip.acceptance),
        ..store.get(head).expect("the record is stored")
    }
}

/// The queue's rebase of the working copy lands while `describe` waits to
/// publish: the change has moved on, so a revision on the old one would make
/// it diverge.
#[test]
fn revisions_never_follow_one_the_queue_rebased_and_landed() {
    let repo = Repo::new();
    repo.ok(&["new", "Stacked"]);
    repo.write("file", "work\n");
    repo.ok(&["describe", "Work"]);
    let head: RevisionId = repo.revision().parse().expect("the text parses");
    let store = Store::new(repo.path(".origin"), Native::default());
    let publishing = store.lock_pushes().expect("the lock is taken");
    let describe = repo
        .command(repo.root(), &["describe", "Edited"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    // wall-clock: `describe` reads the change before it waits for the lock.
    thread::sleep(Duration::from_millis(500));
    let rebased = rebase_on_main(&store, head);
    let encoded = rebased.encode();
    store
        .write_all(slice::from_ref(&encoded))
        .expect("the records are stored");
    let origin_shared::Base::Acceptance(base) = rebased.base else {
        panic!("the working copy is based on an acceptance");
    };
    let before: origin_shared::Acceptance = store.get(base).expect("the record is stored");
    let landed = origin_shared::AcceptanceBody {
        timestamp: before.body().timestamp,
        target: before.body().target,
        seq: before.body().seq + 1,
        prev: Some(base),
        state: rebased.snapshot,
        path_changes: origin_shared::object::PathChanges::Unknown,
        landed: vec![origin_shared::Source::Revision(encoded.id().into())],
        evidence: Vec::new(),
        policy: None,
    }
    .sign(&origin_shared::NodeKey::from_bytes(&[42; 32]));
    store
        .append(&origin_shared::TargetName::MAIN, &landed)
        .expect("the acceptance is appended");
    drop(publishing);
    let described = describe.wait_with_output().expect("the process exits");
    let error = String::from_utf8_lossy(&described.stderr);
    assert!(!described.status.success(), "{error}");
    assert!(error.contains("rebased"), "{error}");
    let status = repo.ok(&["status"]);
    assert!(!status.contains("divergent"), "{status}");
}

#[test]
fn revisions_never_follow_one_the_queue_rebased_meanwhile() {
    let repo = Repo::new();
    repo.ok(&["new", "Stacked"]);
    repo.write("file", "work\n");
    repo.ok(&["describe", "Work"]);
    let head: RevisionId = repo.revision().parse().expect("the text parses");
    let store = Store::new(repo.path(".origin"), Native::default());
    let publishing = store.lock_pushes().expect("the lock is taken");
    let describe = repo
        .command(repo.root(), &["describe", "Edited"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    // wall-clock: `describe` reads the change before it waits for the lock, which nothing signals.
    thread::sleep(Duration::from_millis(500));
    let rebased = rebase_on_main(&store, head);
    store
        .write_all(&[rebased.encode()])
        .expect("the records are stored");
    drop(publishing);
    let described = describe.wait_with_output().expect("the process exits");
    let error = String::from_utf8_lossy(&described.stderr);
    assert!(!described.status.success(), "{error}");
    assert!(error.contains("rebased"), "{error}");
    let status = repo.ok(&["status"]);
    assert!(!status.contains("divergent"), "{status}");
}

#[test]
fn landing_combines_adjacent_edits_and_stores_the_result() {
    let repo = Repo::new();
    repo.write("shared", "one\r\ntwo\r\nthree");
    repo.ok(&["land"]);
    let first = repo.change();
    repo.write("shared", "ONE\r\ntwo\r\nthree");
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "one\r\nTWO\r\nthree");
    repo.ok(&["land", &first]);
    assert!(repo.ok(&["land"]).starts_with("Landed change"));
    assert_eq!(repo.read("shared"), "ONE\r\nTWO\r\nthree");
}

#[test]
fn resolving_one_overlap_keeps_the_other_and_both_sides_clean_edits() {
    let repo = Repo::new();
    repo.write("shared", "top\na\nb\nc\nd\ne\nend\n");
    repo.ok(&["land"]);
    let first = repo.change();
    repo.write("shared", "TOP\na\nleft\nc\nleft\ne\nend\n");
    repo.ok(&["new", "--on", "main"]);
    let ours = "top\na\nright\nc\nright\ne\nEND\n";
    repo.write("shared", ours);
    repo.ok(&["land", &first]);
    let blocked = repo.ok(&["land"]);
    assert_eq!(repo.read("shared"), ours);
    assert_eq!(repo.ok(&["land", "--status"]), blocked);
    assert!(
        blocked.contains("source line 3, main line 3, base line 3"),
        "{blocked}"
    );
    assert!(
        blocked.contains("source line 5, main line 5, base line 5"),
        "{blocked}"
    );
    repo.ok(&["pull"]);
    let marked = repo.read("shared");
    let (block, second) = marked
        .strip_prefix("TOP\na\n")
        .expect("expected marked file layout")
        .strip_suffix("e\nEND\n")
        .expect("expected marked file layout")
        .split_once("\nc\n")
        .expect("expected marked file layout");
    let first = format!("{block}\n");
    let block = first.as_str();
    assert_ne!(block, second);
    for text in [block, second] {
        assert!(text.starts_with("<<<<<<< working copy [origin:"));
        assert!(text.contains("]\nright\n=======\nleft\n>>>>>>> main #2 [origin:"));
    }
    let partial = marked
        .replacen(block, "first\n", 1)
        .replace("right\n", "draft\nright\n");
    repo.write("shared", &partial);
    let status = repo.ok(&["status"]);
    assert!(status.contains("shared:5  ours line 5"), "{status}");
    assert!(!status.contains("shared:3 "), "{status}");
    assert!(repo.fails(&["land"]).contains("unresolved conflicts"));
    repo.write("shared", &second.replace('\n', "\r\n"));
    assert!(repo.ok(&["status"]).contains("shared:1 "));
    assert!(repo.fails(&["land"]).contains("unresolved conflicts"));
    repo.write(
        "shared",
        &marked
            .replacen(block, "first\n", 1)
            .replace(second, "second\n"),
    );
    assert!(repo.ok(&["land"]).starts_with("Landed change"));
    assert_eq!(repo.read("shared"), "TOP\na\nfirst\nc\nsecond\ne\nEND\n");
}

#[test]
fn a_whole_file_conflict_invalidates_earlier_block_decisions() {
    let repo = Repo::new();
    repo.write("shared", "base\n");
    repo.ok(&["land"]);
    let first = repo.change();
    repo.write("shared", "theirs\n");
    repo.ok(&["new", "--on", "main"]);
    let ours = repo.change();
    repo.write("shared", "ours\n");
    repo.ok(&["land", &first]);
    repo.ok(&["pull"]);
    let mut plan: Vec<serde_json::Value> =
        serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
    plan[0]["replacement"] = "chosen\n".into();
    let file = repo.config().join("decisions.json");
    fs::write(&file, serde_json::to_vec(&plan).expect("plan")).expect("write plan");
    let dir = tempfile::tempdir().expect("temporary workspace");
    let peer = dir.path().join("peer");
    repo.workspace(&peer, &["--change", &ours]);
    let marked = repo.read("shared");
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "binary\0");
    repo.ok(&["land"]);
    repo.ok(&["edit", &ours]);
    repo.ok(&["pull"]);
    assert_eq!(repo.ok(&["conflicts", "--json"]).trim(), "[]");
    assert!(
        repo.fails(&["resolve", "--plan", file.to_str().expect("path")])
            .contains("unknown")
    );
    assert!(repo.fails(&["land"]).contains("unresolved"));

    fs::write(peer.join("shared"), format!("{marked}extra\n")).expect("append after conflict");
    repo.ok_in(&peer, &["describe", "Keep both sides"]);
    repo.ok(&["converge", &ours]);
    assert_eq!(repo.read("shared"), format!("{marked}extra\n"));
    assert!(
        repo.fails(&["resolve", "--plan", file.to_str().expect("path")])
            .contains("unknown")
    );
    assert!(
        repo.fails(&["land"])
            .contains("unresolved conflicts in shared")
    );

    let other = dir.path().join("other");
    repo.workspace(&other, &["--change", &ours]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "new binary\0");
    repo.ok(&["land"]);
    repo.ok(&["edit", &ours]);
    repo.ok_in(&other, &["resolve", "shared"]);
    repo.ok(&["pull"]);
    repo.ok(&["converge", &ours]);
    assert!(
        repo.fails(&["land"])
            .contains("unresolved conflicts in shared")
    );
}

#[test]
fn replaying_decisions_checks_the_exact_block_and_survives_undo() {
    let repo = Repo::new();
    repo.write("shared", "a\ngap\nb\n");
    repo.ok(&["land"]);
    let first = repo.change();
    repo.write("shared", "x\ngap\nx\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "y\ngap\ny\n");
    repo.ok(&["land", &first]);
    repo.ok(&["pull"]);
    let original = repo.read("shared");
    let mut plan: Vec<serde_json::Value> =
        serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
    assert_eq!(plan.len(), 2);
    repo.write("shared", original.split_once('\n').expect("opening tag").1);
    let remaining = repo.ok(&["conflicts", "--json"]);
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(&remaining).expect("intact block"),
        plan[1..]
    );
    repo.write("shared", &original);
    let file = repo.config().join("decisions.json");
    let args = ["resolve", "--plan", file.to_str().expect("path")];
    let write = |choices: &[serde_json::Value]| {
        fs::write(&file, serde_json::to_vec(choices).expect("encode plan")).expect("write plan");
    };
    plan[0]["replacement"] = "chosen\n".into();
    write(&[plan[0].clone(), plan[0].clone()]);
    assert!(repo.fails(&args).contains("duplicate"));
    write(&plan);
    let id = repo.ok(&args);
    let from = format!("rev:{}", repo.revision());
    repo.ok(&["undo"]);
    fs::remove_file(repo.path(&format!(".origin/resolutions/{}", id.trim())))
        .expect("remove local plan");
    assert_eq!(repo.ok(&["resolve", "--plan", &from]), id);
    assert!(repo.read("shared").starts_with("chosen\ngap\n<<<<<<<"));
    assert!(repo.fails(&["land"]).contains("unresolved"));
    repo.ok(&["undo"]);
    assert_eq!(repo.read("shared"), original);
    let stale = original.replacen("\ny\n", "\ndraft\n", 1);
    repo.write("shared", &stale);
    assert!(
        repo.fails(&["resolve", "--plan", id.trim()])
            .contains("stale")
    );
    assert_eq!(repo.read("shared"), stale);
    repo.write("shared", &format!("intro\n{original}"));
    assert_eq!(repo.ok(&["resolve", "--plan", id.trim()]), id);
    assert!(
        repo.read("shared")
            .starts_with("intro\nchosen\ngap\n<<<<<<<")
    );
    plan[1]["replacement"] = "".into();
    write(&plan[1..]);
    repo.ok(&args);
    assert_eq!(repo.read("shared"), "intro\nchosen\ngap\n");
    repo.ok(&["land"]);
}

#[test]
fn plans_move_concurrent_edits_and_replay_with_the_same_id() {
    let repo = Repo::new();
    repo.write("parser.rs", "header\nold\nfooter\n");
    repo.write("name", "original\n");
    let mut plan: serde_json::Value =
        serde_json::from_str(&repo.ok(&["operations"])).expect("plan");
    let file = repo.config().join("operations.json");
    let args = ["apply", file.to_str().expect("path"), "--rebase"];
    let write = |p: &serde_json::Value| {
        fs::write(&file, serde_json::to_vec(p).expect("plan")).expect("write plan");
    };
    plan["operations"] = serde_json::json!([
        {"op":"move","from":"parser.rs","range":{"start":2,"count":1},"to":"src/syntax.rs","before":1},
        {"op":"rename","from":"name","to":"src/name"}
    ]);
    write(&plan);
    repo.write("parser.rs", "header\nfixed\nmore\nfooter\n");
    repo.write("name", "also fixed\n");
    assert!(repo.fails(&args[..2]).contains("stale"));
    let digest = repo.ok(&args);
    let review: serde_json::Value =
        serde_json::from_str(&repo.ok(&["show", "--operations", "--json"])).expect("review");
    assert_eq!(review["recorded"][0]["op"], "move");
    assert_eq!(review["recorded"][0]["count"], 2);
    assert_eq!(review["recorded"][1]["op"], "rename");
    assert_eq!(repo.read("parser.rs"), "header\nfooter\n");
    assert_eq!(repo.read("src/syntax.rs"), "fixed\nmore\n");
    assert_eq!(repo.read("src/name"), "also fixed\n");
    assert!(!repo.path("name").exists());
    repo.ok(&["undo"]);
    assert_eq!(repo.read("parser.rs"), "header\nfixed\nmore\nfooter\n");
    assert_eq!(repo.ok(&["apply", digest.trim(), "--rebase"]), digest);
    repo.ok(&["land"]);
}

#[test]
fn invalid_operation_batches_leave_every_file_untouched() {
    let repo = Repo::new();
    repo.write("a", "one\r\ntwo\n");
    repo.write("b", "taken\n");
    let mut plan: serde_json::Value =
        serde_json::from_str(&repo.ok(&["operations"])).expect("plan");
    let file = repo.config().join("edits.json");
    let args = ["apply", file.to_str().expect("path")];
    let write = |p: &serde_json::Value| {
        fs::write(&file, serde_json::to_vec(p).expect("plan")).expect("write plan");
    };
    let insert = serde_json::json!({"op":"replace","path":"a","range":{"start":2,"count":0},"text":"inserted\n"});
    for bad in [
        serde_json::json!({"op":"rename","from":"a","to":"b"}),
        serde_json::json!({"op":"replace","path":"a","range":{"start":0,"count":1},"text":""}),
        serde_json::json!({"op":"replace","path":"a","range":{"start":1,"count":usize::MAX},"text":""}),
        serde_json::json!({"op":"move","from":"a","range":{"start":1,"count":1},"to":"b","before":8}),
        serde_json::json!({"op":"rename","from":"a","to":"../outside"}),
    ] {
        plan["operations"] = serde_json::json!([insert, bad]);
        write(&plan);
        repo.fails(&args);
        assert_eq!(repo.read("a"), "one\r\ntwo\n");
        assert_eq!(repo.read("b"), "taken\n");
    }
    plan["operations"] = serde_json::json!([insert,{"op":"replace","path":"a","range":{"start":3,"count":1},"text":""}]);
    write(&plan);
    repo.ok(&args);
    assert_eq!(repo.read("a"), "one\r\ninserted\n");
}

#[test]
fn independent_repositories_replay_the_same_decisions_and_tree() {
    let a = "    pub x: u8,\n";
    let b = "    pub y: u16,\n";
    let model = |fields: &str| format!("pub struct Item {{\n    pub n: u32,\n{fields}}}\n");
    let pair = |left: &str, right: &str| {
        let repo = Repo::new();
        repo.write("lib.rs", &model(""));
        repo.write("shared", "a\ngap\nb\n");
        repo.ok(&["land"]);
        let first = repo.change();
        repo.write("lib.rs", &model(left));
        repo.write("shared", "x\ngap\nx\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("lib.rs", &model(right));
        repo.write("shared", "y\ngap\ny\n");
        repo.ok(&["land", &first]);
        repo.ok(&["pull"]);
        assert_eq!(repo.read("lib.rs"), model(&format!("{a}{b}")));
        repo
    };
    let one = pair(a, b);
    let two = pair(b, a);
    let decisions = one.ok(&["conflicts", "--json"]);
    assert_eq!(decisions, two.ok(&["conflicts", "--json"]));
    let mut choices: Vec<serde_json::Value> = serde_json::from_str(&decisions).expect("plan");
    assert_eq!(choices.len(), 2);
    choices[0]["replacement"] = "first\n".into();
    choices[1]["replacement"] = "second\n".into();
    let apply = |repo: &Repo, plan: &[serde_json::Value]| {
        let file = repo.config().join("choices.json");
        fs::write(&file, serde_json::to_vec(plan).expect("encode plan")).expect("write plan");
        let digest = repo.ok(&["resolve", "--plan", file.to_str().expect("path")]);
        assert_eq!(repo.read("shared"), "first\ngap\nsecond\n");
        let tree = repo.ok(&["operations"]);
        repo.ok(&["land"]);
        (digest, tree)
    };
    let result = apply(&one, &choices);
    choices.reverse();
    assert_eq!(result, apply(&two, &choices));
}

fn rename_file(repo: &Repo, from: &str, to: &str) {
    repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
}

fn resolve_other(repo: &Repo, update: impl FnOnce()) {
    let change = repo.change();
    repo.write("other", "mine\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("other", "target\n");
    update();
    repo.ok(&["land"]);
    repo.ok(&["edit", &change]);
    assert!(repo.ok(&["pull"]).contains("Conflicts: other"));
    repo.write("other", "resolved\n");
    repo.ok(&["resolve", "other"]);
}

#[test]
fn renaming_a_file_cannot_undo_a_concurrent_deletion() {
    for (directory, occupant) in [
        (false, None),
        (true, None),
        (false, Some("previous occupant\n")),
        (false, Some("original\n")),
    ] {
        let repo = Repo::new();
        repo.write("src", "original\n");
        if let Some(contents) = occupant {
            repo.write("dst", contents);
        }
        repo.ok(&["land"]);
        let deletion = repo.change();
        fs::remove_file(repo.path("src")).expect("delete source");
        repo.write("note", "edited\n");
        if directory {
            repo.write("src/inside", "replacement\n");
        }
        repo.ok(&["new", "--on", "main"]);
        let rename = repo.change();
        if occupant.is_some() {
            fs::remove_file(repo.path("dst")).expect("vacate destination");
            repo.ok(&["record"]);
        } else {
            repo.write("src", "edited\n");
        }
        rename_file(&repo, "src", "dst");
        if occupant.is_some() {
            repo.ok(&["land"]);
            assert!(repo.ok(&["land", &deletion]).contains("conflicts in src"));
            continue;
        }
        repo.ok(&["new", "--on", "main"]);
        let error = repo.fails(&["combine", &deletion, &rename]);
        if !directory {
            assert!(error.contains("competing transfer and deletion at src"));
        }
        repo.ok(&["land", &deletion]);
        assert!(repo.ok(&["land", &rename]).contains("conflicts in dst"));
    }
}

#[test]
fn renaming_a_file_cannot_make_a_deletion_look_like_a_matching_edit() {
    enum Extra {
        Move,
        Rename,
    }
    for (destination, extra) in [
        (None, None),
        (None, Some(Extra::Move)),
        (None, Some(Extra::Rename)),
        (Some("original\n"), None),
        (Some("edited\n"), None),
    ] {
        let repo = Repo::new();
        let transfer = matches!(extra, Some(Extra::Move));
        repo.write("src", "original\n");
        if extra.is_some() {
            repo.write("from", "first\nsecond\n");
            repo.write("to", "last\n");
        }
        repo.ok(&["land"]);
        let deletion = repo.change();
        fs::remove_file(repo.path("src")).expect("remove original");
        repo.write("note", "peer\n");
        repo.ok(&["record"]);
        if let Some(contents) = destination {
            repo.write("dst", contents);
        }
        repo.ok(&["new", "--on", "main"]);
        if transfer {
            repo.move_second_line("from", "to", 1);
        }
        rename_file(&repo, "src", "dst");
        if matches!(extra, Some(Extra::Rename)) {
            resolve_other(&repo, || {});
        }
        if let Some(contents) = destination {
            repo.write("dst", contents);
        } else {
            fs::remove_file(repo.path("dst")).expect("delete renamed file");
        }
        repo.write("local", "draft\n");
        repo.ok(&["record"]);
        if matches!(extra, Some(Extra::Rename)) {
            rename_file(&repo, "from", "new");
        }
        repo.ok(&["land", &deletion]);
        let result = repo.ok(&["land"]);
        if destination.is_some() {
            assert!(result.contains("conflicts in dst"), "{result}");
        } else {
            assert!(result.contains("Landed"), "{result}");
            assert!(!repo.path("dst").exists());
            if transfer {
                assert_eq!(repo.read("to"), "second\nlast\n");
            }
        }
    }
}

#[test]
fn renaming_a_file_cannot_hide_a_deletion_after_other_edits() {
    for (edited, together) in [("b", false), ("tmp", false), ("z", false), ("z", true)] {
        let repo = Repo::new();
        repo.write("a", "first\n");
        repo.write("b", "second\n");
        repo.ok(&["land"]);
        let deletion = repo.change();
        fs::remove_file(repo.path("b")).expect("remove source");
        repo.write("note", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        let remove = || {
            fs::remove_file(repo.path("a")).expect("remove matching file");
            repo.ok(&["record"]);
        };
        if together {
            repo.write("a", "changed\n");
            repo.ok(&["record"]);
        } else if edited == "tmp" {
            remove();
        }
        if edited != "b" {
            rename_file(&repo, "b", edited);
        }
        repo.write(edited, "first\n");
        if !together {
            repo.ok(&["record"]);
        }
        if edited != "tmp" {
            remove();
        }
        if edited != "z" {
            rename_file(&repo, edited, "z");
        }
        repo.ok(&["land", &deletion]);
        assert!(repo.ok(&["land"]).contains("conflicts in z"));
    }
}

fn identical_files() -> Repo {
    let repo = Repo::new();
    repo.write("a", "same\n");
    repo.write("b", "same\n");
    repo.ok(&["land"]);
    repo
}

#[test]
fn renaming_a_file_cannot_lose_its_origin_when_identical_files_trade_places() {
    enum After {
        Pull,
        Resolve,
        Rename,
        Move,
    }
    for after in [After::Pull, After::Resolve, After::Rename, After::Move] {
        let repo = identical_files();
        if matches!(after, After::Move) {
            repo.write("from", "first\nsecond\n");
            repo.write("to", "last\n");
            repo.ok(&["land"]);
        }
        let peer = repo.change();
        repo.write("a", "edited\n");
        repo.write("note", "peer\n");
        repo.ok(&["new", "--on", "main"]);
        let draft = repo.change();
        rename_file(&repo, "b", "tmp");
        rename_file(&repo, "a", "b");
        rename_file(&repo, "tmp", "a");
        if matches!(after, After::Pull) {
            repo.write("local", "draft\n");
            repo.ok(&["new", "--on", "main"]);
            repo.write("other", "target\n");
            repo.ok(&["land"]);
            repo.ok(&["edit", &draft]);
            assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        } else {
            resolve_other(&repo, || {});
            match after {
                After::Rename => rename_file(&repo, "b", "x"),
                After::Move => repo.move_second_line("from", "to", 1),
                _ => {}
            }
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &peer]).contains("conflicts in a"));
    }
}

#[test]
fn renaming_a_file_cannot_redirect_an_edit_after_resolution() {
    for (matching_rename, refill) in [(false, false), (true, false), (true, true)] {
        let repo = identical_files();
        let peer = repo.change();
        repo.write("a", "edited\n");
        if matching_rename {
            repo.ok(&["record"]);
            rename_file(&repo, "a", "x");
        }
        repo.ok(&["new", "--on", "main"]);
        rename_file(&repo, "a", "x");
        rename_file(&repo, "b", "a");
        if refill {
            repo.write("b", "replacement\n");
        }
        resolve_other(&repo, || {});
        rename_file(&repo, "a", "y");
        repo.ok(&["land", &peer]);
        assert!(repo.ok(&["land"]).contains("Landed"));
        assert_eq!(repo.read("x"), "edited\n");
        assert_eq!(repo.read("y"), "same\n");
    }
}

#[test]
fn renaming_a_file_cannot_replay_a_shared_swap_after_both_names_change() {
    for before_pull in [false, true] {
        let repo = identical_files();
        let swap = || {
            rename_file(&repo, "a", "tmp");
            rename_file(&repo, "b", "a");
            rename_file(&repo, "tmp", "b");
        };
        let rename = || {
            rename_file(&repo, "a", "x");
            rename_file(&repo, "b", "y");
        };
        let draft = repo.change();
        swap();
        if before_pull {
            rename();
            repo.write("other", "mine\n");
            repo.ok(&["new", "--on", "main"]);
            swap();
            repo.write("other", "target\n");
            repo.ok(&["land"]);
            repo.ok(&["edit", &draft]);
            let result = repo.ok(&["pull"]);
            assert!(result.contains("Conflicts: a, other, x, y"), "{result}");
            repo.write("other", "resolved\n");
            repo.ok(&["resolve", "a", "other", "x", "y"]);
        } else {
            resolve_other(&repo, swap);
            rename();
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "edited\n");
        repo.ok(&["land"]);
        repo.ok(&["edit", &draft]);
        assert!(repo.ok(&["land"]).contains("Landed"));
        assert_eq!(repo.read("x"), "edited\n");
        assert_eq!(repo.read("y"), "same\n");
    }
}

#[test]
fn renaming_a_file_cannot_override_the_choice_after_two_different_renames() {
    for keep in ["x", "b", "both"] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.ok(&["land"]);
        let draft = repo.change();
        rename_file(&repo, "a", "x");
        repo.write("local", "draft\n");
        repo.ok(&["new", "--on", "main"]);
        rename_file(&repo, "a", "b");
        repo.ok(&["land"]);
        let peer = repo.change();
        if keep == "both" {
            rename_file(&repo, "b", "y");
        } else {
            fs::remove_file(repo.path("b")).expect("delete target file");
        }
        repo.write("note", "peer\n");
        repo.ok(&["edit", &draft]);
        assert!(repo.ok(&["pull"]).contains("Conflicts: b, x"));
        if keep != "both" {
            let discard = if keep == "x" { "b" } else { "x" };
            fs::remove_file(repo.path(discard)).expect("discard one name");
        }
        repo.ok(&["resolve", "b", "x"]);
        if keep == "both" {
            rename_file(&repo, "b", "y");
        }
        repo.ok(&["land", &peer]);
        let result = repo.ok(&["land"]);
        if keep == "x" {
            assert!(result.contains("conflicts in x"), "{result}");
        } else {
            assert!(result.contains("Landed"), "{result}");
            assert!(!repo.path("b").exists());
            if keep == "both" {
                assert_eq!(repo.read("x"), "original\n");
                assert_eq!(repo.read("y"), "original\n");
            }
        }
    }
}

#[test]
fn renaming_a_file_cannot_take_an_edit_to_a_replacement_with_the_same_contents() {
    for separate_landings in [false, true] {
        let repo = identical_files();
        let draft = repo.change();
        rename_file(&repo, "a", "x");
        repo.write("other", "mine\n");
        repo.ok(&["new", "--on", "main"]);
        fs::remove_file(repo.path("a")).expect("remove original");
        if separate_landings {
            repo.write("other", "first\n");
            repo.ok(&["land"]);
            repo.write("a", "same\n");
        } else {
            repo.ok(&["record"]);
            rename_file(&repo, "b", "a");
        }
        repo.write("other", "target\n");
        repo.ok(&["land"]);
        let peer = repo.change();
        repo.write("a", "edited\n");
        repo.ok(&["edit", &draft]);
        let result = repo.ok(&["pull"]);
        assert!(result.contains("Conflicts: a, other"), "{result}");
        repo.write("a", "same\n");
        repo.write("x", "same\n");
        repo.write("other", "resolved\n");
        repo.ok(&["resolve", "a", "other", "x"]);
        fs::remove_file(repo.path("a")).expect("delete replacement");
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &peer]);
        assert!(result.contains("conflicts in a"), "{result}");
        assert_eq!(repo.read("x"), "same\n");
    }
}

#[test]
fn renaming_a_file_cannot_claim_a_new_file_added_on_the_next_pull() {
    let repo = Repo::new();
    repo.write("a", "original\n");
    repo.ok(&["land"]);
    rename_file(&repo, "a", "x");
    let draft = repo.change();
    repo.ok(&["new", "--on", "main"]);
    fs::remove_file(repo.path("a")).expect("remove original");
    repo.ok(&["land"]);
    repo.ok(&["edit", &draft]);
    repo.ok(&["pull"]);
    repo.write("x", "original\n");
    repo.ok(&["resolve", "a", "x"]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "replacement\n");
    repo.ok(&["land"]);
    let peer = repo.change();
    rename_file(&repo, "a", "w");
    repo.ok(&["edit", &draft]);
    repo.ok(&["pull"]);
    rename_file(&repo, "x", "w");
    fs::remove_file(repo.path("a")).expect("remove replacement");
    repo.ok(&["land", &peer]);
    let result = repo.ok(&["land"]);
    assert!(result.contains("conflicts in w"), "{result}");
}

#[test]
fn renaming_a_file_cannot_take_the_name_of_a_copy_after_a_pull() {
    for refilled in [false, true] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.ok(&["land"]);
        rename_file(&repo, "a", "x");
        let draft = repo.change();
        repo.write("x", "edited\n");
        if refilled {
            repo.write("a", "new file\n");
            repo.ok(&["record"]);
        }
        resolve_other(&repo, || {
            if !refilled {
                rename_file(&repo, "a", "tmp");
                repo.ok(&["land"]);
                repo.ok(&["new", "--on", "main"]);
                rename_file(&repo, "tmp", "a");
            }
        });
        repo.write("a", "original\n");
        repo.ok(&["record"]);
        rename_file(&repo, "a", "z");
        fs::remove_file(repo.path("z")).expect("remove copy");
        repo.ok(&["new", "--on", "main"]);
        fs::remove_file(repo.path("a")).expect("remove original");
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &draft]);
        assert!(result.contains("conflicts in x"), "{result}");
    }
}

#[test]
fn renaming_a_file_cannot_redirect_an_edit_on_a_clean_pull() {
    let repo = Repo::new();
    repo.write("a", "original\n");
    repo.ok(&["land"]);
    rename_file(&repo, "a", "x");
    let draft = repo.change();
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "updated\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &draft]);
    assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
    assert_eq!(repo.read("x"), "updated\n");
    repo.write("a", "updated\n");
    repo.ok(&["record"]);
    rename_file(&repo, "a", "z");
    repo.ok(&["new", "--on", "main"]);
    rename_file(&repo, "a", "x");
    repo.ok(&["land"]);
    let result = repo.ok(&["land", &draft]);
    assert!(result.contains("Landed"), "{result}");
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("x"), "updated\n");
    assert_eq!(repo.read("z"), "updated\n");
}

#[test]
fn renaming_a_file_cannot_redirect_an_edit_to_a_previous_occupant() {
    for split in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\n");
        repo.write("b", "second\n");
        repo.ok(&["land"]);
        let draft = repo.change();
        rename_file(&repo, "a", "x");
        repo.write("other", "mine\n");
        repo.ok(&["new", "--on", "main"]);
        rename_file(&repo, "a", "y");
        rename_file(&repo, "b", "a");
        repo.write("other", "target\n");
        repo.ok(&["land"]);
        let peer = repo.change();
        if split {
            fs::remove_file(repo.path("a")).expect("delete target file");
        } else {
            repo.write("a", "edited\n");
        }
        repo.ok(&["edit", &draft]);
        let result = repo.ok(&["pull"]);
        assert!(result.contains("Conflicts: a, other, x"), "{result}");
        repo.write("other", "resolved\n");
        if split {
            repo.ok(&["resolve", "other"]);
        }
        repo.write("a", "second\n");
        repo.write("x", "first\n");
        repo.ok(&["resolve", "a", "other", "x"]);
        rename_file(&repo, "a", "z");
        repo.write("other", "final\n");
        repo.ok(&["land", &peer]);
        let result = repo.ok(&["land"]);
        if split {
            assert!(result.contains("conflicts in z"), "{result}");
        } else {
            assert!(result.contains("Landed"), "{result}");
            assert_eq!(repo.read("z"), "edited\n");
        }
        assert_eq!(repo.read("x"), "first\n");
    }
}

#[test]
fn renaming_a_file_cannot_override_a_rotation_chosen_during_resolution() {
    #[derive(Debug)]
    enum Choice {
        Target,
        Draft,
        DraftAfterCopy,
        MixedSwap,
        EditedSwap,
        DeletedSwap,
        PartialThenSwap,
        ChainedSwaps,
        TemporaryCopy,
        SkippedResolve,
        MixedDraft,
        MixedRefill,
        MixedPull,
        SwapBack,
        EarlierConflict,
        SharedEntry,
        RestoreShared,
        RefillAfterPull,
        CopyAfterDraft,
        SequentialCopies,
        PartialSwap,
        TargetAfterPull { partial: bool },
        DraftAfterPull,
        RecreateDraft { pull_first: bool },
        RestoreAfterPull { draft: bool },
        UndoRotation,
        TargetAfterSave(usize),
        DeleteThenTarget,
        EditAfterResolution { edit_source: bool },
        RenameToTarget,
        Replacement { copy: bool },
        RestoreAfterEdit,
        RenameDuringRestore,
        StructuredDraft,
        Structured,
        Swap,
        StructuredSwap,
        SwapLast,
        StructuredSwapLast,
    }
    for choice in [
        Choice::Target,
        Choice::Draft,
        Choice::DraftAfterCopy,
        Choice::MixedSwap,
        Choice::EditedSwap,
        Choice::DeletedSwap,
        Choice::PartialThenSwap,
        Choice::ChainedSwaps,
        Choice::TemporaryCopy,
        Choice::SkippedResolve,
        Choice::MixedDraft,
        Choice::MixedRefill,
        Choice::MixedPull,
        Choice::SwapBack,
        Choice::EarlierConflict,
        Choice::SharedEntry,
        Choice::RestoreShared,
        Choice::RefillAfterPull,
        Choice::CopyAfterDraft,
        Choice::SequentialCopies,
        Choice::PartialSwap,
        Choice::TargetAfterPull { partial: false },
        Choice::TargetAfterPull { partial: true },
        Choice::DraftAfterPull,
        Choice::RecreateDraft { pull_first: true },
        Choice::RecreateDraft { pull_first: false },
        Choice::RestoreAfterPull { draft: false },
        Choice::RestoreAfterPull { draft: true },
        Choice::UndoRotation,
        Choice::TargetAfterSave(1),
        Choice::TargetAfterSave(3),
        Choice::DeleteThenTarget,
        Choice::EditAfterResolution { edit_source: false },
        Choice::EditAfterResolution { edit_source: true },
        Choice::RenameToTarget,
        Choice::Replacement { copy: false },
        Choice::Replacement { copy: true },
        Choice::RestoreAfterEdit,
        Choice::RenameDuringRestore,
        Choice::StructuredDraft,
        Choice::Structured,
        Choice::Swap,
        Choice::StructuredSwap,
        Choice::SwapLast,
        Choice::StructuredSwapLast,
    ] {
        let last = matches!(choice, Choice::SwapLast | Choice::StructuredSwapLast);
        let swap = last || matches!(choice, Choice::Swap | Choice::StructuredSwap);
        let unrelated = matches!(
            choice,
            Choice::EditAfterResolution { .. } | Choice::MixedSwap | Choice::EarlierConflict
        );
        let shared = matches!(choice, Choice::SharedEntry | Choice::RestoreShared);
        let manual_swap = matches!(
            choice,
            Choice::MixedSwap
                | Choice::EditedSwap
                | Choice::DeletedSwap
                | Choice::PartialThenSwap
                | Choice::ChainedSwaps
                | Choice::SkippedResolve
        );
        let delete_b = manual_swap && !matches!(choice, Choice::ChainedSwaps)
            || shared
            || matches!(
                choice,
                Choice::CopyAfterDraft
                    | Choice::MixedDraft
                    | Choice::TemporaryCopy
                    | Choice::RefillAfterPull
                    | Choice::RecreateDraft { .. }
                    | Choice::RestoreAfterPull { draft: true }
            );
        let repo = Repo::new();
        if unrelated {
            repo.write("d", "original\n");
        }
        for path in ["a", "b", "c"] {
            repo.write(path, &format!("{path}\n"));
        }
        if shared {
            repo.write("b", "a\n");
        }
        repo.ok(&["land"]);
        let draft = repo.change();
        rotate_files(&repo, &["c", "b"]);
        if matches!(choice, Choice::MixedDraft) {
            repo.write("local", "edited\n");
            repo.ok(&["record"]);
        }
        if unrelated {
            repo.write("d", "draft\n");
        }
        repo.ok(&["new", "--on", "main"]);
        if unrelated {
            repo.write("d", "c\n");
        }
        if matches!(choice, Choice::EarlierConflict) {
            repo.ok(&["land"]);
            repo.ok(&["edit", &draft]);
            assert!(repo.ok(&["pull"]).contains("Conflicts: d."));
            repo.ok(&["new", "--on", "main"]);
        }
        rotate_files(&repo, if swap { &["b"] } else { &["b", "c"] });
        let target = ["a", "b", "c"].map(|path| repo.read(path));
        repo.ok(&["land"]);
        let peer = repo.change();
        if matches!(choice, Choice::Replacement { .. }) {
            rename_file(&repo, "a", "x");
        } else {
            let deleted = if last || matches!(choice, Choice::MixedRefill) {
                "c"
            } else if delete_b {
                "b"
            } else {
                "a"
            };
            fs::remove_file(repo.path(deleted)).expect("delete peer file");
        }
        repo.ok(&["edit", &draft]);
        let conflicts: &[&str] = if swap {
            &["a"]
        } else if shared {
            &["a", "b"]
        } else if unrelated {
            &["a", "b", "c", "d"]
        } else {
            &["a", "b", "c"]
        };
        let result = if matches!(
            choice,
            Choice::Structured
                | Choice::StructuredSwap
                | Choice::StructuredDraft
                | Choice::StructuredSwapLast
        ) {
            repo.ok(&["pull", "--structured"])
        } else {
            repo.ok(&["pull"])
        };
        assert!(
            result.contains(&format!("Conflicts: {}.", conflicts.join(", "))),
            "{result}"
        );
        let draft_files = ["c\n", "a\n", if shared { "a\n" } else { "b\n" }].map(String::from);
        let restore = |files: &[String]| {
            for (path, contents) in ["a", "b", "c"].into_iter().zip(files) {
                repo.write(path, contents);
            }
        };
        if let Choice::TargetAfterSave(count) = choice {
            restore(&draft_files[..count]);
            repo.ok(&["record"]);
        }
        let pull_again = |name| {
            repo.ok(&["new", "--on", "main"]);
            repo.write(name, "unrelated\n");
            repo.ok(&["land"]);
            repo.ok(&["edit", &draft]);
            let result = repo.ok(&["pull"]);
            assert_eq!(
                result.contains("Conflicts:"),
                !matches!(
                    choice,
                    Choice::RefillAfterPull
                        | Choice::RestoreAfterPull { .. }
                        | Choice::RecreateDraft { .. }
                        | Choice::MixedPull
                ),
                "{result}"
            );
        };
        if matches!(
            choice,
            Choice::PartialSwap
                | Choice::EarlierConflict
                | Choice::TargetAfterPull { partial: true }
        ) {
            repo.write("a", "c\n");
            repo.write("b", "b\n");
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::TargetAfterPull { .. }) {
            pull_again("unrelated");
        }
        if matches!(choice, Choice::PartialThenSwap) {
            restore(&target[..2]);
            repo.ok(&["record"]);
            restore(&[target[1].clone(), target[0].clone()]);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::RecreateDraft { .. } | Choice::TemporaryCopy) {
            restore(&target);
            repo.ok(&["record"]);
            if matches!(choice, Choice::RecreateDraft { pull_first: true }) {
                pull_again("unrelated");
            }
            fs::remove_file(repo.path("a")).expect("remove tentative resolution");
            repo.ok(&["record"]);
            if matches!(choice, Choice::TemporaryCopy) {
                restore(&draft_files[..1]);
                repo.ok(&["record"]);
            }
        }
        if let Choice::RestoreAfterPull { draft } = choice {
            restore(&target);
            if !draft {
                repo.write("a", &target[1]);
                repo.write("b", &target[0]);
            }
            repo.ok(&["record"]);
            pull_again("unrelated");
            if draft {
                restore(&draft_files[..1]);
                repo.ok(&["record"]);
            }
        }
        if matches!(choice, Choice::RestoreAfterEdit) {
            restore(&draft_files);
            repo.ok(&["record"]);
            repo.write("b", "b\n");
            repo.write("c", "edited\n");
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::RenameDuringRestore) {
            restore(&[target[0].clone(), target[2].clone(), target[1].clone()]);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::MixedDraft) {
            restore(&target);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::DeleteThenTarget | Choice::MixedRefill) {
            for path in conflicts {
                fs::remove_file(repo.path(path)).expect("remove conflicted file");
            }
            repo.ok(&["record"]);
        }
        if matches!(
            choice,
            Choice::DraftAfterCopy | Choice::SharedEntry | Choice::DraftAfterPull
        ) {
            restore(&target[..2]);
            repo.ok(&["record"]);
            if matches!(choice, Choice::DraftAfterPull) {
                pull_again("first");
            }
            restore(&draft_files[..1]);
            repo.ok(&["record"]);
            if matches!(choice, Choice::DraftAfterPull) {
                pull_again("second");
            }
        }
        if matches!(choice, Choice::CopyAfterDraft) {
            restore(&target[..2]);
            repo.ok(&["record"]);
        }
        if matches!(
            choice,
            Choice::StructuredDraft
                | Choice::RestoreShared
                | Choice::RefillAfterPull
                | Choice::StructuredSwapLast
        ) {
            restore(&target[..1]);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::SwapBack) {
            restore(&target);
            repo.ok(&["record"]);
            repo.write("a", &target[1]);
            repo.write("b", &target[0]);
            repo.ok(&["record"]);
        }
        if unrelated && !matches!(choice, Choice::EarlierConflict) {
            repo.write("d", "draft\n");
        }
        let draft_chosen = matches!(
            choice,
            Choice::Draft
                | Choice::MixedDraft
                | Choice::MixedRefill
                | Choice::DraftAfterCopy
                | Choice::DraftAfterPull
                | Choice::RecreateDraft { .. }
                | Choice::TemporaryCopy
                | Choice::RestoreAfterPull { draft: true }
                | Choice::StructuredDraft
                | Choice::SharedEntry
                | Choice::RestoreShared
                | Choice::RefillAfterPull
                | Choice::CopyAfterDraft
        );
        restore(
            if draft_chosen || matches!(choice, Choice::RenameToTarget) {
                &draft_files
            } else {
                &target
            },
        );
        if matches!(choice, Choice::RenameDuringRestore) {
            fs::rename(repo.path("a"), repo.path("x")).expect("rename during resolution");
        }
        if matches!(choice, Choice::MixedDraft) {
            repo.write("b", "edited\n");
        }
        if matches!(
            choice,
            Choice::EditedSwap | Choice::MixedRefill | Choice::MixedPull
        ) {
            repo.write("c", "edited\n");
        }
        if matches!(choice, Choice::DeletedSwap) {
            fs::remove_file(repo.path("c")).expect("delete third file");
        }
        if matches!(choice, Choice::EarlierConflict) {
            repo.ok(&["resolve", "a", "b", "c"]);
            repo.write("d", "draft\n");
            repo.ok(&["resolve", "d"]);
        } else {
            repo.ok(&[&["resolve"][..], conflicts].concat());
        }
        if matches!(
            choice,
            Choice::RecreateDraft { pull_first: false } | Choice::MixedPull
        ) {
            pull_again("unrelated");
        }
        if matches!(choice, Choice::DraftAfterCopy) {
            for (path, text) in [("a", "edited\n"), ("b", "edited b\n"), ("a", "c\n")] {
                repo.write(path, text);
                repo.ok(&["record"]);
            }
        }
        if manual_swap {
            repo.write("a", &target[1]);
            repo.write("b", &target[0]);
            if matches!(choice, Choice::SkippedResolve) {
                assert!(repo.ok(&["resolve", "c"]).contains("No conflict"));
            } else {
                repo.ok(&["record"]);
            }
            if matches!(choice, Choice::ChainedSwaps) {
                restore(&draft_files);
                repo.ok(&["record"]);
            }
        }
        if matches!(choice, Choice::RefillAfterPull) {
            fs::remove_file(repo.path("c")).expect("remove restored file");
            repo.ok(&["record"]);
            pull_again("unrelated");
            repo.write("c", "replacement\n");
            repo.ok(&["record"]);
        }
        if shared {
            let path = if matches!(choice, Choice::RestoreShared) {
                "b"
            } else {
                "a"
            };
            repo.write(path, "edited file\n");
            repo.write("c", "edited c\n");
            repo.ok(&["record"]);
            repo.write("c", &draft_files[2]);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::CopyAfterDraft) {
            repo.write("c", &target[2]);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::SequentialCopies) {
            for count in [1, 2] {
                restore(&draft_files[..count]);
                repo.ok(&["record"]);
            }
        }
        if matches!(choice, Choice::UndoRotation) {
            for files in [&draft_files, &target] {
                restore(files);
                repo.ok(&["record"]);
            }
        }
        if matches!(choice, Choice::RenameToTarget) {
            rotate_files(&repo, &["c", "b"]);
        }
        if let Choice::Replacement { copy } = choice {
            fs::remove_file(repo.path("a")).expect("remove restored file");
            repo.ok(&["record"]);
            repo.write("a", if copy { &target[1] } else { "new file\n" });
            repo.ok(&["record"]);
        }
        if let Choice::EditAfterResolution { edit_source } = choice {
            if edit_source {
                repo.write("b", "edited\n");
                repo.ok(&["record"]);
            }
            restore(&draft_files[..1]);
            repo.ok(&["record"]);
        }
        if matches!(choice, Choice::RenameDuringRestore) {
            repo.write("x", "edited\n");
        } else if matches!(choice, Choice::TemporaryCopy) {
            fs::rename(repo.path("a"), repo.path("x")).expect("move restored draft");
        } else if last || matches!(choice, Choice::ChainedSwaps) {
            rename_file(&repo, "c", "x");
            fs::remove_file(repo.path("a")).expect("delete a");
        } else {
            rename_file(&repo, "a", "x");
        }
        if !swap || last {
            fs::remove_file(repo.path("b")).expect("delete b");
        }
        if !last && !matches!(choice, Choice::DeletedSwap | Choice::ChainedSwaps) {
            fs::remove_file(repo.path("c")).expect("delete c");
        }
        repo.ok(&["land", &peer]);
        let result = repo.ok(&["land"]);
        if draft_chosen && !delete_b {
            assert!(result.contains("Landed"), "{result}");
            assert_eq!(repo.read("x"), "c\n");
        } else {
            assert!(result.contains("conflicts in"), "{choice:?} {result}");
        }
    }
}

fn rotate_files(repo: &Repo, paths: &[&str]) {
    let mut vacant = "a";
    rename_file(repo, vacant, "tmp");
    for path in paths {
        rename_file(repo, path, vacant);
        vacant = path;
    }
    rename_file(repo, "tmp", vacant);
}

#[test]
fn renaming_a_file_cannot_hide_a_deletion_after_a_partial_rotation() {
    #[derive(Debug)]
    enum CopyHistory {
        Saved,
        Edited,
        Deleted,
        Renamed,
        EditedAfterPull,
        Resolved,
        DuringResolution,
        New,
        Refilled,
    }
    #[derive(Debug)]
    enum Save {
        TemporaryName,
        Shift,
        Overwrite,
        RefillAndSwap,
        OpenConflict,
        PartialSwap,
        MixedSwap,
        Copy(CopyHistory),
        DraftAfterEdit,
        HandEdited,
        Structured,
        OtherRename,
        SharedFile,
        DeletedFile,
        PulledEdit,
    }
    for (save, deleted, moved) in [
        (Save::TemporaryName, "c", "b"),
        (Save::Shift, "b", "a"),
        (Save::Overwrite, "b", "a"),
        (Save::RefillAndSwap, "a", "b"),
        (Save::OpenConflict, "a", "a"),
        (Save::PartialSwap, "a", "a"),
        (Save::MixedSwap, "a", "a"),
        (Save::Copy(CopyHistory::Saved), "a", "a"),
        (Save::Copy(CopyHistory::Edited), "a", "a"),
        (Save::Copy(CopyHistory::Deleted), "a", "a"),
        (Save::Copy(CopyHistory::Renamed), "a", "a"),
        (Save::Copy(CopyHistory::EditedAfterPull), "a", "a"),
        (Save::Copy(CopyHistory::Resolved), "a", "a"),
        (Save::Copy(CopyHistory::DuringResolution), "a", "a"),
        (Save::Copy(CopyHistory::New), "a", "a"),
        (Save::Copy(CopyHistory::Refilled), "a", "a"),
        (Save::DraftAfterEdit, "b", "a"),
        (Save::HandEdited, "a", "a"),
        (Save::Structured, "a", "a"),
        (Save::OtherRename, "b", "a"),
        (Save::SharedFile, "c", "b"),
        (Save::DeletedFile, "b", "a"),
        (Save::PulledEdit, "b", "a"),
    ] {
        let repo = Repo::new();
        let write = |files: &[&str]| {
            for (path, text) in ["a", "b", "c"].into_iter().zip(files) {
                repo.write(path, text);
            }
        };
        let remove = |path| fs::remove_file(repo.path(path)).expect("delete file");
        let rename = |from, to| fs::rename(repo.path(from), repo.path(to)).expect("move file");
        let record = || repo.ok(&["record"]);
        let operations = || repo.ok(&["show", "--operations"]);
        write(&["a\n", "b\n", "c\n"]);
        let deleted_copy = matches!(save, Save::Copy(CopyHistory::Deleted));
        let renamed_copy = matches!(save, Save::Copy(CopyHistory::Renamed));
        if deleted_copy {
            repo.write("copy", "old\n");
        } else if renamed_copy {
            repo.write("z", "old\n");
        }
        repo.ok(&["land"]);
        let draft = repo.change();
        rotate_files(&repo, &["c", "b"]);
        if renamed_copy {
            rename_file(&repo, "z", "copy");
            repo.write("copy", "b\n");
        }
        if matches!(
            save,
            Save::Copy(CopyHistory::Saved | CopyHistory::Edited | CopyHistory::Deleted)
        ) {
            repo.write("copy", &repo.read("c"));
            if matches!(save, Save::Copy(CopyHistory::Edited)) {
                record();
                repo.write("c", "edited\n");
            }
        }
        repo.ok(&["new", "--on", "main"]);
        if deleted_copy {
            remove("copy");
            record();
        }
        let shared = matches!(save, Save::SharedFile);
        rotate_files(&repo, if shared { &["c"] } else { &["b", "c"] });
        repo.ok(&["land"]);
        let target = ["b\n", "c\n", "a\n"];
        repo.ok(&["edit", &draft]);
        if matches!(
            save,
            Save::Structured
                | Save::Copy(
                    CopyHistory::Deleted
                        | CopyHistory::EditedAfterPull
                        | CopyHistory::DuringResolution
                )
        ) {
            repo.ok(&["pull", "--structured"]);
        } else {
            assert!(repo.ok(&["pull"]).contains("Conflicts:"));
        }
        if matches!(save, Save::PulledEdit) {
            write(&target);
            record();
        }
        repo.ok(&["new", "--on", "main"]);
        if matches!(save, Save::PulledEdit) {
            repo.write("a", "b\nupdated\n");
            repo.ok(&["land"]);
        }
        let peer = repo.change();
        let copy = matches!(save, Save::Copy(_));
        if copy {
            repo.write("a", "updated\n");
        } else {
            remove(deleted);
        }
        repo.ok(&["edit", &draft]);
        let resolve = || repo.ok(&["resolve", "a", "b", "c"]);
        match &save {
            Save::Copy(history) => {
                if deleted_copy || matches!(history, CopyHistory::DuringResolution) {
                    repo.write("copy", "b\n");
                }
                if deleted_copy {
                    repo.ok(&["resolve", "copy"]);
                }
                if matches!(history, CopyHistory::Refilled) {
                    write(&["c\n", "a\n", "b\n"]);
                    record();
                    repo.write("copy", "b\n");
                }
                if renamed_copy {
                    repo.write("z", "replacement\n");
                }
                if matches!(history, CopyHistory::EditedAfterPull) {
                    write(&["d\n", "e\n", "a\n"]);
                    repo.write("copy", "c\n");
                } else {
                    write(&["d\n", "c\n", "a\n"]);
                }
                resolve();
                if matches!(history, CopyHistory::Resolved) {
                    repo.write("copy", &repo.read("a"));
                    record();
                }
                if matches!(
                    history,
                    CopyHistory::New | CopyHistory::EditedAfterPull | CopyHistory::Resolved
                ) {
                    repo.write("b", "c\n");
                    repo.write("copy", "b\n");
                    record();
                }
                if matches!(history, CopyHistory::Refilled) {
                    rename_file(&repo, "a", "z");
                    repo.write("a", "b\n");
                    record();
                    remove("z");
                }
                write(&["c\n", "d\n", "a\n"]);
                resolve();
            }
            Save::MixedSwap => {
                for files in [
                    ["b\n", "e\n", "f\n"],
                    ["d\n", "e\n", "f\n"],
                    ["d\n", "b\n", "e\n"],
                    ["b\n", "d\n", "e\n"],
                ] {
                    write(&files);
                    record();
                }
                assert!(!operations().contains(" from "));
                write(&target);
                resolve();
            }
            Save::PulledEdit => {
                repo.ok(&["pull"]);
                assert_eq!(repo.read("a"), "b\nupdated\n");
                write(&["c\n", "a\n", "b\n"]);
                resolve();
            }
            Save::SharedFile => {
                write(&["c\n", "b\n", "a\n"]);
                record();
                write(&["c\n", "a\n", "edited\n"]);
                repo.ok(&["resolve", "b", "c"]);
            }
            Save::DeletedFile => {
                write(&target);
                record();
                remove("b");
                record();
                write(&["c\n", "a\n"]);
                remove("c");
                resolve();
            }
            Save::OtherRename => {
                write(&target);
                record();
                repo.write("u", "unrelated\n");
                record();
                rename("u", "z");
                record();
                write(&["c\n", "a\n", "b\n"]);
                resolve();
            }
            Save::DraftAfterEdit => {
                write(&target);
                record();
                write(&["edited\n"]);
                record();
                write(&["c\n", "b\n"]);
                resolve();
            }
            Save::PartialSwap => {
                for files in [
                    ["b\n", "d\n", "e\n"],
                    ["c\n", "b\n", "e\n"],
                    ["b\n", "c\n", "e\n"],
                ] {
                    write(&files);
                    record();
                }
                write(&target);
                resolve();
            }
            Save::HandEdited => {
                for files in [
                    ["c\n", "a\n", "b\n"],
                    ["d\n", "e\n", "f\n"],
                    ["c\n", "b\n", "e\n"],
                ] {
                    write(&files);
                    record();
                }
                write(&target);
                resolve();
            }
            Save::Structured => {
                repo.ok(&["resolve", "a", "b"]);
                write(&["a\n", "c\n"]);
                record();
                write(&target);
                repo.ok(&["resolve", "c"]);
            }
            Save::OpenConflict => {
                for files in [&target[..2], &["edited\n", "c\n"], &["c\n", "edited\n"]] {
                    write(files);
                    record();
                }
                assert!(!operations().contains(" from "));
                write(&target);
                resolve();
            }
            Save::RefillAndSwap => {
                write(&target[..2]);
                remove("c");
                resolve();
                write(&["c\n", "b\n", "replacement\n"]);
                record();
            }
            Save::TemporaryName => {
                write(&target);
                resolve();
                rename("a", "tmp");
                record();
                rename("b", "a");
                rename("c", "b");
                rename("tmp", "c");
                record();
                assert!(operations().contains("write b from c"));
            }
            Save::Shift | Save::Overwrite => {
                write(&target);
                resolve();
                rename("b", "a");
                if matches!(save, Save::Shift) {
                    rename("c", "b");
                } else {
                    remove("c");
                }
                record();
                let ops = operations();
                assert!(ops.contains("write a from b"), "{ops}");
                if matches!(save, Save::Shift) {
                    assert!(ops.contains("write b from c"), "{ops}");
                }
                repo.write("a", "b\n");
                record();
            }
        }
        rename(moved, "x");
        for path in ["a", "b", "c"] {
            if repo.path(path).exists() {
                remove(path);
            }
        }
        record();
        repo.ok(&["land", &peer]);
        let result = repo.ok(&["land"]);
        let path = if copy { "a" } else { "x" };
        assert!(
            result.contains(&format!("conflicts in {path}")),
            "{save:?} {result}"
        );
    }
}

#[test]
fn editing_one_of_two_possible_renames_does_not_identify_the_other() {
    for (save, edited) in [
        ("record", false),
        ("record", true),
        ("land", false),
        ("land", true),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "first\nupdated\n");
        repo.ok(&["new", "--on", "main"]);
        let original = repo.read("a");
        if edited {
            repo.write("a", "earlier\nend\n");
            repo.ok(&["land"]);
        }
        repo.write("copy", &original);
        repo.write("sub/copy", &original);
        fs::remove_file(repo.path("a")).expect("remove original");
        repo.ok(&[save]);
        repo.write("sub/copy", "local\nend\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &edit]).contains("conflicts in a"));
        assert_eq!(repo.read("copy"), "first\nend\n");
        assert_eq!(repo.read("sub/copy"), "local\nend\n");
    }
}

#[test]
fn a_saved_backup_does_not_turn_separate_writes_into_a_rename_chain() {
    for separate in [false, true] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("b", "previous\n");
        repo.ok(&["land"]);
        for (from, to) in [("b", "backup"), ("a", "b")] {
            repo.write(to, &repo.read(from));
            if separate {
                repo.ok(&["record"]);
            }
        }
        fs::remove_file(repo.path("a")).expect("delete original");
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &edit]);
        assert_eq!(result.contains("conflicts in a"), separate, "{result}");
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(
            repo.read("b"),
            if separate { "original\n" } else { "edited\n" }
        );
        assert_eq!(repo.read("backup"), "previous\n");
    }
}

#[test]
fn swapping_a_copy_with_a_resolved_file_cannot_hide_a_deletion() {
    let repo = Repo::new();
    repo.write("other", "base\n");
    repo.ok(&["land"]);
    let draft = repo.change();
    resolve_other(&repo, || {});
    repo.write("copy", &repo.read("other"));
    repo.ok(&["record"]);
    repo.write("copy", "target\n");
    repo.ok(&["record"]);
    repo.write("other", "target\n");
    repo.write("copy", "resolved\n");
    repo.ok(&["record"]);
    repo.ok(&["new", "--on", "main"]);
    fs::remove_file(repo.path("other")).expect("delete source");
    repo.ok(&["land"]);
    let result = repo.ok(&["land", &draft]);
    assert!(result.contains("conflicts in other"), "{result}");
}

#[test]
fn convergence_keeps_swaps_distinct_from_separate_overwrites() {
    for fork_first in [false, true] {
        for swap in [false, true] {
            let repo = Repo::new();
            let first = "first\nmiddle\nend\n";
            let second = "second\nmiddle\nend\n";
            repo.write("a", first);
            repo.write("b", second);
            repo.write("other", "unrelated\n");
            repo.ok(&["land"]);
            let edit = repo.change();
            repo.write("a", "first\nmiddle\nedited\n");
            repo.ok(&["new", "--on", "main"]);
            let draft = repo.change();
            let dir = tempfile::tempdir().expect("workspace directory");
            let other = dir.path().join("other");
            let fork = || repo.workspace(&other, &["--change", &draft]);
            if fork_first {
                fork();
            }
            if swap {
                repo.apply_operations(swap_files());
            } else {
                repo.write("a", second);
                repo.ok(&["record"]);
                repo.write("b", first);
                repo.ok(&["record"]);
            }
            if !fork_first {
                fork();
            }
            repo.ok_in(&other, &["describe", "Other workspace"]);
            repo.ok(&["describe", "Local workspace"]);
            repo.ok(&["converge", &draft]);
            if !swap {
                rename_file(&repo, "other", "renamed");
            }
            repo.ok(&["land"]);
            if !swap {
                fs::remove_file(repo.path("a")).expect("delete overwritten file");
                fs::rename(repo.path("b"), repo.path("x")).expect("move other file");
                repo.ok(&["land"]);
            }
            assert!(repo.ok(&["land", &edit]).contains("conflicts in a"));
        }
    }
}

fn converge_draft(repo: &Repo, save: impl FnOnce(&std::path::Path)) -> String {
    let draft = repo.change();
    let dir = tempfile::tempdir().expect("workspace directory");
    let other = dir.path().join("other");
    repo.workspace(&other, &["--change", &draft]);
    save(&other);
    repo.ok_in(&other, &["describe", "Other workspace"]);
    repo.ok(&["describe", "Local workspace"]);
    repo.ok(&["converge", &draft]);
    draft
}

#[test]
fn convergence_distinguishes_a_rename_from_a_copy_on_another_head() {
    enum Case {
        Rename,
        SeparateCopy,
        CompetingRenames,
    }
    use Case::{CompetingRenames, Rename, SeparateCopy};
    for case in [Rename, SeparateCopy, CompetingRenames] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        let draft = converge_draft(&repo, |other| match case {
            Rename => rename_file(&repo, "a", "copy"),
            SeparateCopy => {
                repo.write("copy", &repo.read("a"));
                fs::remove_file(other.join("a")).expect("delete original");
            }
            CompetingRenames => {
                rename_file(&repo, "a", "copy");
                fs::rename(other.join("a"), other.join("second")).expect("second rename");
            }
        });
        repo.write("notes", "unrelated save\n");
        repo.ok(&["record"]);
        if matches!(case, CompetingRenames) {
            assert!(repo.fails(&["land"]).contains("unresolved"));
            repo.ok(&["resolve", "copy", "second"]);
        }
        if matches!(case, Rename) {
            repo.ok(&["new", "--on", "main"]);
            repo.ok(&["combine", &draft]);
        }
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &edit]);
        let rename = matches!(case, Rename);
        assert_eq!(result.contains("conflicts in a"), !rename, "{result}");
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(
            repo.read("copy"),
            if rename { "edited\n" } else { "original\n" }
        );
        if matches!(case, CompetingRenames) {
            assert_eq!(repo.read("second"), "original\n");
        }
    }
}

#[test]
fn convergence_traces_competing_renames_through_private_saves() {
    for refill in [false, true] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.ok(&["land"]);
        converge_draft(&repo, |other| {
            repo.write("private", "mine\n");
            repo.ok(&["record"]);
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"a","to":"x"},
                {"op":"replace","path":"x","range":{"start":1,"count":1},"text":"edited\n"}
            ]));
            if refill {
                repo.write("a", "replacement\n");
            }
            fs::rename(other.join("a"), other.join("z")).expect("rename on peer");
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        repo.ok(&["resolve", "x", "z"]);
        assert_eq!(repo.read("x"), "edited\n");
    }
}

#[test]
fn staged_convergence_keeps_a_rename_recorded_after_a_pull() {
    let repo = Repo::new();
    repo.write("a", "initial\n");
    repo.ok(&["land"]);
    let upstream = repo.change();
    repo.write("added", "main\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("draft", "shared\n");
    repo.ok(&["record"]);
    let draft = repo.full_change();
    let third = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
    third.ok(&["fetch", "--change", &draft]);
    third.ok(&["edit", &draft]);
    converge_draft(&repo, |other| {
        repo.ok(&["land", &upstream]);
        repo.ok(&["pull"]);
        repo.ok_in(other, &["pull"]);
        rename_file(&repo, "a", "x");
        repo.write("x", "edited\n");
    });
    fs::remove_file(third.path("a")).expect("delete the original file");
    third.ok(&["record"]);
    third.ok(&["fetch", "--change", &draft]);
    let result = third.ok(&["converge", &draft]);
    assert!(result.contains("Conflicts: x"), "{result}");
}

#[test]
fn convergence_protects_a_replacement_with_identical_contents() {
    let repo = Repo::new();
    repo.write("a", "same\n");
    repo.write("b", "same\n");
    repo.ok(&["land"]);
    converge_draft(&repo, |other| {
        fs::remove_file(repo.path("a")).expect("remove original");
        repo.ok(&["record"]);
        rename_file(&repo, "b", "a");
        fs::remove_file(other.join("a")).expect("delete on peer");
    });
    assert!(repo.fails(&["land"]).contains("unresolved"));
    repo.ok(&["resolve", "a"]);
}

#[test]
fn convergence_tracks_a_rename_from_the_name_both_workspaces_pulled() {
    let repo = Repo::new();
    repo.write("a", "original\n");
    repo.ok(&["land"]);
    let upstream = repo.change();
    rename_file(&repo, "a", "x");
    repo.ok(&["new", "--on", "main"]);
    repo.write("d", "draft\n");
    repo.ok(&["record"]);
    converge_draft(&repo, |other| {
        rename_file(&repo, "a", "x");
        repo.ok(&["land", &upstream]);
        repo.ok(&["pull"]);
        repo.ok_in(other, &["pull"]);
        rename_file(&repo, "x", "y");
        repo.write("x", "replacement\n");
        fs::rename(other.join("x"), other.join("z")).expect("rename on peer");
    });
    assert!(repo.fails(&["land"]).contains("unresolved"));
    repo.ok(&["resolve", "y", "z"]);
    assert!(!repo.ok(&["status"]).contains("Conflicts:"));
}

#[test]
fn convergence_protects_the_source_and_destination_of_a_rename() {
    for delete in [true, false] {
        let repo = Repo::new();
        repo.write("a", "same\n");
        repo.write("b", "same\n");
        repo.ok(&["land"]);
        converge_draft(&repo, |other| {
            rename_file(&repo, "a", "x");
            if delete {
                fs::remove_file(other.join("a")).expect("delete source");
            } else {
                fs::rename(other.join("b"), other.join("x")).expect("rename second file");
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        repo.ok(&["resolve", "x"]);
        assert_eq!(repo.read("x"), "same\n");
    }
}

#[test]
fn convergence_keeps_a_saved_deletion_until_the_original_is_restored() {
    for (before_fork, renamed, restore) in [
        (false, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let repo = Repo::new();
        let original = "first\ncall\nend\n";
        repo.write("a", original);
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "first\ncall\nedited\n");
        repo.ok(&["new", "--on", "main"]);
        let path = if renamed { "x" } else { "a" };
        let delete = || {
            if renamed {
                rename_file(&repo, "a", path);
            }
            fs::remove_file(repo.path(path)).expect("delete file");
            repo.ok(&["record"]);
        };
        if before_fork {
            delete();
        }
        let draft = converge_draft(&repo, |other| {
            if !before_fork {
                delete();
            }
            repo.write(
                path,
                if restore {
                    original
                } else {
                    "new\ncall\nend\n"
                },
            );
            fs::write(other.join("notes"), "other work\n").expect("save unrelated work");
        });
        repo.ok(&["new", "--on", "main"]);
        assert!(
            repo.fails(&["combine", &draft])
                .contains("without losing intermediate edits")
        );
        repo.ok(&["land", &draft]);
        let result = repo.ok(&["land", &edit]);
        assert_eq!(
            result.contains("conflicts in a"),
            renamed || !restore,
            "{result}"
        );
    }
}

fn repo_with_matching_calls() -> Repo {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\n");
    repo.write("c", "third\ncall\nend\n");
    repo
}

#[test]
fn convergence_keeps_a_rename_after_a_pull_across_later_saves() {
    let repo = Repo::new();
    repo.write("a", "initial\n");
    repo.ok(&["land"]);
    let edit = repo.change();
    repo.write("a", "edited\n");
    repo.ok(&["new", "--on", "main"]);
    let upstream = repo.change();
    rename_file(&repo, "a", "b");
    repo.ok(&["new", "--on", "main"]);
    converge_draft(&repo, |_| {
        repo.ok(&["land", &upstream]);
        repo.ok(&["pull"]);
        rename_file(&repo, "b", "c");
    });
    repo.write("notes", "unrelated\n");
    repo.ok(&["land"]);
    let result = repo.ok(&["land", &edit]);
    assert!(result.contains("Landed"), "{result}");
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("c"), "edited\n");
}

#[test]
fn convergence_keeps_a_deletion_after_both_workspaces_pull() {
    for (twice, edit_between, delete_first) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let repo = Repo::new();
        repo.write("a", "initial\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("added", "new on main\n");
        repo.ok(&["new", "--on", "main"]);
        let later = repo.change();
        repo.write("later", "next update\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("draft", "shared\n");
        repo.ok(&["record"]);
        converge_draft(&repo, |other| {
            let pull = |change: &str| {
                repo.ok(&["land", change]);
                repo.ok(&["pull"]);
                repo.ok_in(other, &["pull"]);
            };
            pull(&upstream);
            if edit_between {
                repo.write("local", "private edit\n");
                repo.ok(&["record"]);
            }
            if twice && !delete_first {
                pull(&later);
            } else if !twice {
                repo.ok(&["describe", "Temporary"]);
                repo.ok(&["undo"]);
            }
            if edit_between {
                fs::remove_file(repo.path("later")).expect("remove the second addition");
            }
            fs::remove_file(repo.path("added")).expect("remove the pulled file");
            repo.ok(&["record"]);
            if delete_first {
                pull(&later);
            }
        });
        assert!(!repo.path("added").exists());
        assert_eq!(repo.path("later").exists(), twice && !edit_between);
        assert_eq!(repo.read("draft"), "shared\n");
    }
}

#[test]
fn convergence_keeps_edits_relative_to_the_tip_each_workspace_saw() {
    for revert in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\n");
        repo.ok(&["land"]);
        let draft = repo.change();
        repo.write("shared", "draft\n");
        repo.ok(&["record"]);
        let dir = tempfile::tempdir().expect("workspaces");
        let peer = dir.path().join("peer");
        let main = dir.path().join("main");
        repo.workspace(&peer, &["--change", &draft]);
        repo.workspace(&main, &[]);
        repo.ok_in(&main, &["new", "--on", "main"]);
        fs::write(main.join("a"), "middle\n").expect("first update");
        repo.ok_in(&main, &["land"]);
        repo.ok(&["pull"]);
        fs::write(main.join("a"), "last\n").expect("second update");
        fs::write(main.join("added"), "late\n").expect("new file");
        repo.ok_in(&main, &["land"]);
        repo.ok_in(&peer, &["pull"]);
        fs::remove_file(peer.join("added")).expect("delete pulled file");
        if revert {
            fs::write(peer.join("a"), "middle\n").expect("revert new upstream value");
            repo.write("a", "private\n");
            repo.ok(&["record"]);
        }
        repo.ok_in(&peer, &["record"]);
        let result = repo.ok(&["converge", &draft]);
        if revert {
            assert!(result.contains("Conflicts: a"), "{result}");
        } else {
            repo.ok(&["land"]);
            repo.ok(&["new", "--on", "main"]);
            assert!(!repo.path("added").exists());
            assert_eq!(repo.read("a"), "last\n");
        }
    }
}

#[test]
fn convergence_keeps_a_pulled_line_independent_of_an_earlier_conflict() {
    for (agreed, lagging) in [(true, false), (true, true), (false, false), (false, true)] {
        let repo = Repo::new();
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "upstream\nend\n");
        repo.ok(&["new", "--on", "main"]);
        let later = repo.change();
        repo.write("a", "first\nend\nadded\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "draft\nend\n");
        repo.ok(&["record"]);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            for dir in [repo.root(), other] {
                repo.ok_in(dir, &["pull"]);
                let choice = if agreed || dir == repo.root() {
                    "resolved"
                } else {
                    "draft"
                };
                fs::write(dir.join("a"), format!("{choice}\nend\n")).expect("resolve first line");
                repo.ok_in(dir, &["resolve", "a"]);
            }
            repo.ok(&["land", &later]);
            for dir in [repo.root(), other] {
                if lagging && dir == repo.root() {
                    continue;
                }
                repo.ok_in(dir, &["pull"]);
                assert!(
                    fs::read_to_string(dir.join("a"))
                        .expect("pulled file")
                        .ends_with("end\nadded\n")
                );
            }
            if agreed {
                repo.write("a", "draft\nend\n");
            }
        });
        if agreed {
            repo.ok(&["land"]);
            let expected = if lagging {
                "draft\nend\nadded\n"
            } else {
                "draft\nend\n"
            };
            assert_eq!(repo.read("a"), expected);
        } else {
            assert!(repo.fails(&["land"]).contains("unresolved"));
        }
    }
}

#[test]
fn convergence_distinguishes_a_clean_pull_from_a_peer_yet_to_pull() {
    for (pulled, local, peer, expected) in [
        (
            true,
            "upstream\nend\nmine\n",
            "upstream\nend\nmore\n",
            Some("upstream\nend\nmine\n"),
        ),
        (
            false,
            "resolved\nend\nmore\n",
            "draft\nend\ntheirs\n",
            Some("resolved\nend\ntheirs\n"),
        ),
        (
            false,
            "resolved\nend\nmore\n",
            "upstream\nend\nmore\n",
            None,
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\nend\nmore\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "upstream\nend\nmore\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "draft\nend\nmore\n");
        repo.ok(&["record"]);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            repo.ok(&["pull"]);
            repo.write("a", local);
            repo.ok(&["resolve", "a"]);
            fs::write(other.join("a"), peer).expect("edit peer file");
            if pulled {
                repo.ok_in(other, &["record"]);
                assert!(!repo.ok_in(other, &["pull"]).contains("Conflicts:"));
            }
        });
        if let Some(expected) = expected {
            repo.ok(&["land"]);
            assert_eq!(repo.read("a"), expected);
        } else {
            assert!(repo.fails(&["land"]).contains("unresolved"));
        }
    }
}

#[test]
fn convergence_compares_choices_after_a_rename_and_after_private_edits() {
    for (rename, clean) in [(false, false), (false, true), (true, false), (true, true)] {
        let repo = Repo::new();
        repo.write("a", "first\nend\nmore\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "upstream\nend\nmore\n");
        repo.ok(&["new"]);
        let later = repo.change();
        rename_file(&repo, "a", "x");
        let prepend = (rename && !clean).then(|| {
            repo.ok(&["new"]);
            repo.write("x", "top\nupstream\nend\nmore\n");
            repo.change()
        });
        repo.ok(&["new", "--on", "main"]);
        repo.write("shared", "draft\n");
        if rename {
            repo.write("a", "draft\nend\nmore\n");
        }
        repo.ok(&["record"]);
        converge_draft(&repo, |other| {
            let third = repo.config().join("third");
            if !rename && !clean {
                repo.workspace(&third, &["--change", &repo.change()]);
                fs::write(third.join("z"), "independent\n").expect("third workspace");
                repo.ok_in(&third, &["record"]);
            }
            repo.ok(&["land", &upstream]);
            for dir in [repo.root(), other] {
                if !rename {
                    let top = if dir == other { "peer" } else { "draft" };
                    fs::write(dir.join("a"), format!("{top}\nend\nmore\n")).expect("private edit");
                    repo.ok_in(dir, &["record"]);
                }
                if clean && dir == other {
                    fs::write(dir.join("a"), "upstream\nend\nmore\n").expect("match the target");
                    repo.ok_in(dir, &["record"]);
                    assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
                    continue;
                }
                let pull: &[_] = if rename {
                    &["pull"]
                } else {
                    &["pull", "--structured"]
                };
                assert!(repo.ok_in(dir, pull).contains("Conflicts: a"));
                let choice = if dir == other { "upstream" } else { "resolved" };
                fs::write(dir.join("a"), format!("{choice}\nend\nmore\n")).expect("choose a side");
                repo.ok_in(dir, &["resolve", "a"]);
            }
            if !rename && !clean {
                repo.ok_in(&third, &["pull"]);
            }
            if rename {
                repo.ok(&["land", &later]);
                for dir in [repo.root(), other] {
                    assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
                }
                if let Some(prepend) = prepend {
                    repo.ok(&["land", &prepend]);
                    for dir in [repo.root(), other] {
                        assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
                    }
                }
            }
        });
        let name = if rename { "x" } else { "a" };
        let status = repo.ok(&["status"]);
        assert!(status.contains(&format!("Conflicts: {name}")), "{status}");
        assert_eq!(repo.read(name).matches("<<<<<<<").count(), 1);
        assert!(repo.fails(&["land"]).contains("unresolved"));
    }
}

impl Repo {
    fn fork_for_pulls<const N: usize>(&self, base: &str, pulls: [&str; N]) -> [String; N] {
        self.write("a", base);
        self.ok(&["land"]);
        let changes = std::array::from_fn(|i| {
            if i > 0 {
                self.ok(&["new"]);
            }
            self.write("a", pulls[i]);
            self.change()
        });
        self.fork_for_choices(base);
        changes
    }

    fn fork_for_choices(&self, shared: &str) {
        self.ok(&["new", "--on", "main"]);
        self.write("shared", "draft\n");
        self.write("a", shared);
        self.ok(&["record"]);
    }

    fn choose_checked(&self, dir: &std::path::Path, draft: &str, answers: &[&str]) {
        fs::write(dir.join("a"), draft).expect("private edits");
        self.ok_in(dir, &["record"]);
        assert!(self.ok_in(dir, &["pull"]).contains("Conflicts: a"));
        let plan: Vec<serde_json::Value> =
            serde_json::from_str(&self.ok_in(dir, &["conflicts", "--json"])).expect("plan");
        assert_eq!(plan.len(), answers.len());
        let file = self.config().join("decisions.json");
        for (mut block, &answer) in plan.into_iter().zip(answers) {
            block["replacement"] = answer.into();
            fs::write(&file, serde_json::to_vec(&[block]).expect("plan")).expect("write plan");
            self.ok_in(dir, &["resolve", "--plan", file.to_str().expect("path")]);
        }
    }

    fn choose_lines(&self, dir: &std::path::Path, draft: &str, choice: &str) {
        self.choose_with(dir, &["pull"], draft, choice);
    }

    fn choose_with(&self, dir: &std::path::Path, pull: &[&str], draft: &str, choice: &str) {
        fs::write(dir.join("a"), draft).expect("private edits");
        self.ok_in(dir, &["record"]);
        self.resolve_pull(dir, pull, choice);
    }

    fn resolve_pull(&self, dir: &std::path::Path, pull: &[&str], choice: &str) {
        assert!(self.ok_in(dir, pull).contains("Conflicts: a"));
        fs::write(dir.join("a"), choice).expect("resolve disputed lines");
        self.ok_in(dir, &["resolve", "a"]);
    }
}

#[test]
fn convergence_compares_only_the_blocks_each_workspace_resolved() {
    for (shared, peer, third, separate) in [
        ("first", "first\nmid\nP3\n", false, true),
        ("first", "first\nmid\nP3\n", true, true),
        ("D1", "D1\nmid\nP3\n", false, false),
        ("first", "P1\nmid\nU3\n", false, false),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\nmid\nlast\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nmid\nU3\n");
        repo.fork_for_choices(&format!("{shared}\nmid\nlast\n"));
        converge_draft(&repo, |other| {
            let dir = repo.config().join("third");
            if third {
                repo.workspace(&dir, &["--change", &repo.change()]);
            }
            repo.ok(&["land", &upstream]);
            if separate {
                repo.choose_lines(repo.root(), "D1\nmid\nlast\n", "R1\nmid\nU3\n");
                repo.choose_lines(other, peer, "U1\nmid\nR3\n");
            } else {
                repo.choose_lines(repo.root(), "D1\nmid\nD3\n", "R1\nmid\nR3\n");
                repo.choose_lines(other, peer, "R1\nmid\nU3\n");
            }
            if third {
                repo.choose_lines(&dir, "P1\nmid\nP3\n", "R1\nmid\nR3\n");
            }
        });
        if separate {
            repo.ok(&["land"]);
            assert_eq!(repo.read("a"), "R1\nmid\nR3\n");
        } else {
            assert!(repo.fails(&["land"]).contains("unresolved"));
            assert!(repo.read("a").starts_with("R1\nmid\n<<<<<<<"));
        }
    }
}

#[test]
fn convergence_replays_transfers_without_copying_disputed_blocks() {
    enum Transfer {
        Move,
        Rename,
        DisputedRename,
    }
    use Transfer::{DisputedRename, Move, Rename};
    for transfer in [Move, Rename, DisputedRename] {
        let repo = Repo::new();
        repo.write("a", "first\nmid\nlast\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nmid\nU3\n");
        repo.fork_for_choices("first\nmid\nlast\n");
        converge_draft(&repo, |other| {
            let third = repo.config().join("third");
            repo.workspace(&third, &["--change", &repo.change()]);
            repo.ok(&["land", &upstream]);
            repo.choose_lines(repo.root(), "D1\nmid\nlast\n", "R1\nmid\nU3\n");
            let answer = match transfer {
                DisputedRename => "U1\nmid\nU3\n",
                Move | Rename => "R1\nmid\nU3\n",
            };
            repo.choose_lines(other, "P1\nmid\nlast\n", answer);
            if matches!(transfer, Move) {
                repo.ok_in(&third, &["pull"]);
                repo.move_line_in(&third, "a", 3, "b", 1);
            } else {
                if matches!(transfer, Rename) {
                    repo.choose_lines(&third, "first\nmid\nP3\n", "U1\nmid\nR3\n");
                }
                repo.apply_operations_in(
                    &third,
                    serde_json::json!([{"op":"rename","from":"a","to":"b"}]),
                );
            }
        });
        match transfer {
            Move => {
                repo.ok(&["land"]);
                assert_eq!(repo.read("a"), "R1\nmid\n");
                assert_eq!(repo.read("b"), "U3\n");
            }
            Rename => {
                repo.ok(&["land"]);
                assert!(!repo.path("a").exists());
                assert_eq!(repo.read("b"), "R1\nmid\nR3\n");
            }
            DisputedRename => {
                assert!(repo.fails(&["land"]).contains("unresolved"));
                assert_eq!(repo.read("b"), "U1\nmid\nU3\n");
            }
        }
    }
}

#[test]
fn convergence_replays_a_lagging_resolution_against_the_new_target() {
    for (update, matched) in [
        (Some("U1\nmid\nV3\n"), false),
        (Some("U1\nmid\n"), false),
        (None, false),
        (None, true),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\nmid\nlast\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nmid\nU3\n");
        repo.ok(&["new"]);
        let later = repo.change();
        if let Some(text) = update {
            repo.write("a", text);
        } else {
            rename_file(&repo, "a", if matched { "y" } else { "b" });
        }
        repo.fork_for_choices("first\nmid\nlast\n");
        converge_draft(&repo, |other| {
            let third = repo.config().join("third");
            repo.workspace(&third, &["--change", &repo.change()]);
            repo.ok(&["land", &upstream]);
            let draft = if matched {
                "D1\nmid\nD3\n"
            } else {
                "D1\nmid\nlast\n"
            };
            repo.choose_lines(repo.root(), draft, "R1\nmid\nU3\n");
            repo.choose_lines(other, "P1\nmid\nlast\n", "R1\nmid\nU3\n");
            if matched {
                fs::write(third.join("a"), "first\nmid\nU3\n").expect("match the incoming edit");
                assert!(!repo.ok_in(&third, &["pull"]).contains("Conflicts:"));
            } else {
                repo.choose_lines(&third, "first\nmid\nD3\n", "U1\nmid\nR3\n");
            }
            repo.ok(&["land", &later]);
            if update.is_none() && !matched {
                assert!(!repo.ok_in(&third, &["pull"]).contains("Conflicts:"));
                let advance = repo.config().join("advance");
                repo.workspace(&advance, &[]);
                repo.ok_in(&advance, &["new", "--on", "main"]);
                repo.apply_operations_in(
                    &advance,
                    serde_json::json!([{"op":"rename","from":"b","to":"y"}]),
                );
                assert!(!repo.ok_in(&advance, &["land"]).contains("conflicts"));
            }
            for dir in [repo.root(), other] {
                assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
            }
        });
        if update.is_some() {
            assert!(repo.fails(&["land"]).contains("unresolved"));
            let text = repo.read("a");
            assert!(
                text.starts_with("R1\nmid\n<<<<<<<") && text.contains("\nR3\n"),
                "{text}"
            );
        } else {
            repo.ok(&["land"]);
            let expected = if matched {
                "R1\nmid\nU3\n"
            } else {
                "R1\nmid\nR3\n"
            };
            assert_eq!(repo.read("y"), expected);
        }
    }
}

#[test]
fn convergence_compares_the_entire_answer_before_merging_a_neighbor() {
    for (answer, agreed) in [("R1\n", true), ("R1\nextra\n", false)] {
        let repo = Repo::new();
        repo.write("a", "first\nmid\nlast\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nmid\nlast\n");
        repo.fork_for_choices("first\nmid\nlast\n");
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            repo.choose_lines(repo.root(), "D1\nmid\nlast\n", "R1\nmid\nlast\n");
            repo.choose_lines(other, "P1\nM\nlast\n", &format!("{answer}M\nlast\n"));
        });
        if agreed {
            repo.ok(&["land"]);
            assert_eq!(repo.read("a"), "R1\nM\nlast\n");
        } else {
            assert!(repo.fails(&["land"]).contains("unresolved"));
            assert!(repo.read("a").contains("\nextra\n"));
        }
    }
}

#[test]
fn convergence_respects_checked_replacements_that_repeat_a_neighbor() {
    for (ours, theirs, later) in [
        ("U1\n", "U1\nextra\n", None),
        ("R1\n", "R1\nmid\n", None),
        ("R1\n", "R1\nmid\n", Some("P0")),
        ("R1\n", "R1\nmid\n", Some("zero")),
        ("R1\n", "R1\nmid\nextra\n", Some("P0")),
        ("R1\nM\n", "R1\nM\n", None),
    ] {
        let repo = Repo::new();
        repo.write("a", "zero\nfirst\nmid\nlast\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U0\nU1\nmid\nlast\n");
        repo.fork_for_choices("zero\nfirst\nmid\nlast\n");
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            repo.choose_checked(
                repo.root(),
                "D0\nD1\nmid\nlast\n",
                &[&format!("U0\n{ours}")],
            );
            if let Some(first) = later {
                let draft = format!("{first}\nP1\nmid\nlast\n");
                let whole = format!("U0\n{theirs}");
                repo.choose_checked(
                    other,
                    &draft,
                    &[if first == "zero" { theirs } else { &whole }],
                );
                fs::write(other.join("a"), format!("U0\n{theirs}M\nlast\n"))
                    .expect("edit neighbor");
                repo.ok_in(other, &["record"]);
            } else {
                repo.choose_checked(other, "P0\nP1\nM\nlast\n", &[&format!("U0\n{theirs}")]);
            }
        });
        if ours == theirs {
            repo.ok(&["land"]);
            assert_eq!(repo.read("a"), "U0\nR1\nM\nM\nlast\n");
        } else {
            assert!(repo.fails(&["land"]).contains("unresolved"));
            assert!(repo.read("a").contains(theirs));
        }
    }
}

#[test]
fn convergence_keeps_a_delete_against_an_edit_next_to_an_agreed_answer() {
    let repo = Repo::new();
    let [first, later] = repo.fork_for_pulls(
        "top\nsep\nthird\npad\ntail\n",
        ["top\nsep\nU2\npad\ntail\n", "top\nsep\nU2\npad\nUT\n"],
    );
    converge_draft(&repo, |other| {
        repo.ok(&["land", &first]);
        for dir in [repo.root(), other] {
            repo.choose_checked(dir, "top\nsep\nD2\npad\ntail\n", &["Z\n"]);
        }
        for (dir, lines) in [(repo.root(), "Z"), (other, "M\nZ"), (other, "M\nN\nP")] {
            fs::write(dir.join("a"), format!("top\n{lines}\npad\ntail\n")).expect("edit");
            repo.ok_in(dir, &["record"]);
        }
        repo.ok(&["land", &later]);
        repo.choose_checked(repo.root(), "top\nZ\npad\nDT\n", &["RT\n"]);
        repo.choose_checked(other, "top\nM\nN\nP\npad\nDT\n", &["RT\n"]);
    });
    let text = repo.read("a");
    assert!(
        text.contains("\nZ\n") && text.contains("\nM\nN\nP\n"),
        "{text}"
    );
    assert!(text.ends_with("pad\nRT\n"), "{text}");
    assert!(repo.fails(&["land"]).contains("unresolved"));
}

#[test]
fn convergence_keeps_a_longer_answer_when_the_next_line_was_removed() {
    for (gap, short, long, ours, theirs) in [
        ("", "A\n", "A\nB\n", "A\nZ\n", "A\nB\n"),
        ("mid\n", "A\nB\n", "A\nB\nK\n", "A\nB\nZ\n", "A\nB\nK\n"),
        ("mid\n", "A\n", "A\nB\n", "A\nB\nZ\n", "A\nB\nC\n"),
    ] {
        let repo = Repo::new();
        let file = |left: &str, right: &str| format!("{left}\n{gap}{right}\npad\ntail\n");
        let [first, second, last] = repo.fork_for_pulls(
            &file("first", "second"),
            [
                &file("first", "U2"),
                &file("U1", "U2"),
                &format!("U1\n{gap}U2\npad\nUT\n"),
            ],
        );
        converge_draft(&repo, |other| {
            repo.ok(&["land", &first]);
            for dir in [repo.root(), other] {
                repo.choose_checked(dir, &file("first", "D2"), &["Z\n"]);
            }
            repo.ok(&["land", &second]);
            for (dir, answer) in [(repo.root(), short), (other, long)] {
                repo.choose_checked(dir, &file("D1", "Z"), &[answer]);
            }
            for (dir, lines) in [(repo.root(), ours), (other, theirs)] {
                if dir == repo.root() && gap.is_empty() {
                    continue;
                }
                fs::write(dir.join("a"), format!("{lines}pad\ntail\n"))
                    .expect("edit neighboring lines");
                repo.ok_in(dir, &["record"]);
            }
            repo.ok(&["land", &last]);
            for (dir, lines) in [(repo.root(), ours), (other, theirs)] {
                repo.choose_checked(dir, &format!("{lines}pad\nDT\n"), &["RT\n"]);
            }
        });
        let text = repo.read("a");
        assert!(
            text.contains(&format!("\n{ours}=======\n{theirs}")),
            "{text}"
        );
        assert!(text.ends_with("pad\nRT\n"), "{text}");
        assert!(repo.fails(&["land"]).contains("unresolved"));
    }
}

#[test]
fn convergence_cannot_align_a_disputed_answer_across_an_edited_line() {
    for (original, target, before_pull, second) in [
        ("mid", "mid\n", false, None),
        ("mid", "mid\n", true, None),
        ("third", "third\n", false, None),
        ("third", "U2\n", false, Some(("D2", "mid\n", "M"))),
        ("third", "", false, Some(("D2", "mid\n", "M"))),
        (
            "third\nmid",
            "mid\n",
            false,
            Some(("D2\nmid", "sep\n", "sep\nM")),
        ),
    ] {
        let repo = Repo::new();
        let base = format!("first\nsecond\n{original}\npad\nlast\n");
        repo.write("a", &base);
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", &format!("U1\nsecond\n{target}pad\nlast\n"));
        let later = (second.is_none() && !before_pull).then(|| {
            repo.ok(&["new"]);
            repo.write("a", &format!("U1\nsecond\n{target}pad\nUT\n"));
            repo.change()
        });
        repo.fork_for_choices(&base);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            for (dir, answer, next) in [(repo.root(), "R1\n", "mid"), (other, "R1\nmid\n", "M")] {
                if before_pull {
                    repo.choose_checked(
                        dir,
                        &format!("D1\nchanged\n{next}\npad\nlast\n"),
                        &[answer],
                    );
                } else {
                    if let Some((draft, agreed, edited)) = second {
                        repo.choose_checked(
                            dir,
                            &format!("D1\nsecond\n{draft}\npad\nlast\n"),
                            &[answer, agreed],
                        );
                        if dir == other {
                            fs::write(
                                dir.join("a"),
                                format!("{answer}second\n{edited}\npad\nlast\n"),
                            )
                            .expect("edit repeated line");
                            repo.ok_in(dir, &["record"]);
                        }
                    } else {
                        repo.choose_checked(dir, "D1\nsecond\nmid\npad\nlast\n", &[answer]);
                    }
                    fs::write(dir.join("a"), format!("{answer}{next}\npad\nlast\n"))
                        .expect("remove second line");
                    repo.ok_in(dir, &["record"]);
                }
            }
            if let Some(later) = later {
                repo.ok(&["land", &later]);
                repo.choose_checked(repo.root(), "R1\nmid\npad\nDT\n", &["RT\n"]);
                repo.choose_checked(other, "R1\nmid\nM\npad\nDT\n", &["RT\n"]);
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        let retained = if before_pull {
            "R1\nmid\nchanged\nM\n"
        } else {
            "R1\nmid\nM\n"
        };
        assert!(repo.read("a").contains(retained));
    }
}

#[test]
fn convergence_inserts_an_agreed_function_once_between_repeated_braces() {
    let repo = Repo::new();
    let base = "void f()\n{\nbefore();\n}\n";
    repo.write("a", base);
    repo.ok(&["land"]);
    let upstream = repo.change();
    repo.write("a", &base.replace("before", "target"));
    repo.fork_for_choices(base);
    converge_draft(&repo, |other| {
        repo.ok(&["land", &upstream]);
        let answer = ["}\nvoid g()\n{\n"];
        repo.choose_checked(repo.root(), &base.replace("before", "ours"), &answer);
        repo.choose_checked(other, "void f()\n{ /* note */\ntheirs();\n}\n", &answer);
    });
    repo.ok(&["land"]);
    assert_eq!(
        repo.read("a"),
        "void f()\n{ /* note */\n}\nvoid g()\n{\n}\n"
    );
}

#[test]
fn convergence_checks_the_entire_vote_on_part_of_a_larger_dispute() {
    for (whole, draft, partial, retained) in [
        (
            "U1\nR2\nU3\n",
            "D1\ntwo\nthree\ntail\n",
            &["U1\nextra\n"][..],
            Some("\nextra\n"),
        ),
        (
            "R1\nR2\n",
            "D1\ntwo\nthree\ntail\n",
            &[""],
            Some("\nU2\nU3\n"),
        ),
        (
            "U1\nU2\nU3\n",
            "D1\ntwo\nD3\ntail\n",
            &["extra\nU1\n", "U3\n"],
            Some("extra\nU1\n"),
        ),
        (
            "U1\nX\nU2\nU3\n",
            "D1\ntwo\nD3\ntail\n",
            &["U1\nX\n", "Y\nU3\n"],
            Some("U1\nX\nU2\nY\nU3\n"),
        ),
        (
            "U1\nU2\nextra\nU3\n",
            "D1\ntwo\nD3\ntail\n",
            &["U1\n", "U3\n"],
            None,
        ),
    ] {
        let repo = Repo::new();
        let base = "one\ntwo\nthree\ntail\n";
        repo.write("a", base);
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nU2\nU3\ntail\n");
        repo.fork_for_choices(base);
        converge_draft(&repo, |other| {
            let third = repo.config().join("third");
            repo.workspace(&third, &["--change", &repo.change()]);
            repo.ok(&["land", &upstream]);
            let answer = [whole];
            repo.choose_checked(repo.root(), "A1\nA2\nA3\ntail\n", &answer);
            repo.choose_checked(other, "B1\nB2\nB3\ntail\n", &answer);
            repo.choose_checked(&third, draft, partial);
        });
        if let Some(text) = retained {
            assert!(repo.fails(&["land"]).contains("unresolved"));
            assert!(repo.read("a").contains(text));
        } else {
            repo.ok(&["land"]);
            assert_eq!(repo.read("a"), format!("{whole}tail\n"));
        }
    }
}

#[test]
fn convergence_checks_outer_insertions_across_successive_pulls() {
    for width in 1..=3 {
        let repo = Repo::new();
        let base = "one\ntwo\nthree\ntail\n";
        let (target, draft, answer) = match width {
            1 => (
                "U1\ntwo\nthree\ntail\n",
                "D1\ntwo\nthree\ntail\n",
                "extra\nU1\n",
            ),
            2 => (
                "U1\nU2\nthree\ntail\n",
                "D1\nD2\nthree\ntail\n",
                "extra\nU1\nU2\n",
            ),
            _ => (
                "U1\nU2\nU3\ntail\n",
                "D1\nD2\nD3\ntail\n",
                "extra\nU1\nR2\nU3\n",
            ),
        };
        let [first, second] = repo.fork_for_pulls(base, [target, "U1\nV\nU3\ntail\n"]);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &first]);
            repo.choose_checked(other, draft, &[answer]);
            repo.ok(&["land", &second]);
            if width == 3 {
                repo.choose_checked(other, "extra\nU1\nR2\nU3\ntail\n", &["V\n"]);
            } else {
                repo.choose_checked(other, "extra\nU1\nD2\nD3\ntail\n", &["V\nU3\n"]);
            }
            repo.choose_checked(repo.root(), "A1\nA2\nA3\ntail\n", &["U1\nV\nU3\n"]);
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        assert!(repo.read("a").contains("extra\nU1\nV\nU3\n"));
    }
}

#[test]
fn convergence_preserves_a_disputed_insertion_when_a_later_pull_shrinks_the_block() {
    for rest in ["", "U3\n"] {
        let repo = Repo::new();
        let base = "one\ntwo\nthree\nsep\ntail\n";
        let [first, second, third] = repo.fork_for_pulls(
            base,
            [
                &format!("U1\nU2\n{rest}sep\ntail\n"),
                &format!("V\n{rest}sep\ntail\n"),
                &format!("V\n{rest}sep\nUT\n"),
            ],
        );
        converge_draft(&repo, |other| {
            let peers = [(repo.root(), ""), (other, "extra\n")];
            repo.ok(&["land", &first]);
            for (dir, prefix) in peers {
                repo.choose_checked(
                    dir,
                    "D1\nD2\nD3\nsep\ntail\n",
                    &[&format!("{prefix}U1\nR2\n{rest}")],
                );
            }
            repo.ok(&["land", &second]);
            for (dir, prefix) in peers {
                repo.choose_checked(dir, &format!("{prefix}U1\nR2\n{rest}sep\ntail\n"), &["V\n"]);
            }
            repo.ok(&["land", &third]);
            for (dir, prefix) in peers {
                repo.choose_checked(dir, &format!("{prefix}V\n{rest}sep\nDT\n"), &["RT\n"]);
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        let text = repo.read("a");
        assert!(
            text.contains("\nextra\nV\n") && text.ends_with("sep\nRT\n"),
            "{text}"
        );
    }
}

#[test]
fn convergence_keeps_checked_ranges_after_another_resolution_or_pull() {
    enum Case {
        PlanThenPull,
        ManualThenPull,
        TwoBlocks,
        SeparateSaves,
        EditAlongside(&'static str),
    }

    for case in [
        Case::PlanThenPull,
        Case::ManualThenPull,
        Case::TwoBlocks,
        Case::SeparateSaves,
        Case::EditAlongside("mid\nU3\nLAST\n"),
        Case::EditAlongside("MID\nU3\nlast\n"),
    ] {
        let repo = Repo::new();
        let base = "first\nmid\nthird\nlast\n";
        repo.write("a", base);
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nmid\nU3\nlast\n");
        let later = matches!(case, Case::PlanThenPull | Case::ManualThenPull).then(|| {
            repo.ok(&["new"]);
            repo.write("a", "U1\nmid\nU3\nnew\n");
            repo.change()
        });
        repo.fork_for_choices(base);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            for (dir, answer) in [(repo.root(), "U1\n"), (other, "U1\nextra\n")] {
                let draft = "D1\nmid\nD3\nlast\n";
                match case {
                    Case::EditAlongside(suffix) => {
                        let rest = if dir == other {
                            suffix
                        } else {
                            "mid\nU3\nlast\n"
                        };
                        repo.choose_lines(
                            dir,
                            "D1\nmid\nthird\nlast\n",
                            &format!("{answer}{rest}"),
                        );
                    }
                    Case::SeparateSaves if dir == repo.root() => {
                        repo.write("a", draft);
                        repo.ok(&["record"]);
                        assert!(repo.ok(&["pull"]).contains("Conflicts: a"));
                        let marked = repo.read("a");
                        let (_, rest) = marked.split_once("\nmid\n").expect("independent blocks");
                        repo.write("a", &format!("{answer}mid\n{rest}"));
                        repo.ok(&["record"]);
                        repo.write("a", &format!("{answer}mid\nR3\nlast\n"));
                        repo.ok(&["resolve", "a"]);
                    }
                    Case::TwoBlocks | Case::SeparateSaves => {
                        repo.choose_checked(dir, draft, &[answer, "R3\n"]);
                    }
                    Case::ManualThenPull => {
                        repo.choose_lines(dir, draft, &format!("{answer}mid\nR3\nlast\n"));
                    }
                    Case::PlanThenPull => {
                        repo.choose_checked(dir, "D1\nmid\nthird\nlast\n", &[answer]);
                    }
                }
            }
            if let Some(id) = later {
                repo.ok(&["land", &id]);
                for dir in [repo.root(), other] {
                    assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
                }
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        assert!(repo.read("a").contains("\nextra\n"));
    }
}

#[test]
fn convergence_fills_only_the_missing_choice_after_editing_an_earlier_one() {
    let repo = Repo::new();
    let [first, later] = repo.fork_for_pulls(
        "first\npad1\nmid\npad2\nlast\n",
        ["U1\npad1\nmid\npad2\nlast\n", "U1\npad1\nUM\npad2\nUL\n"],
    );
    converge_draft(&repo, |other| {
        let third = repo.config().join("third");
        repo.workspace(&third, &["--change", &repo.change()]);
        repo.ok(&["land", &first]);
        for dir in [repo.root(), other, &third] {
            repo.choose_checked(dir, "D1\npad1\nmid\npad2\nlast\n", &["R1\n"]);
        }
        repo.ok(&["land", &later]);
        repo.choose_checked(repo.root(), "edited\npad1\nmid\npad2\nDL\n", &["RL\n"]);
        for dir in [other, &third] {
            repo.choose_checked(dir, "R1\npad1\nDM\npad2\nDL\n", &["RM\n", "RL\n"]);
        }
    });
    assert_eq!(repo.read("a"), "edited\npad1\nRM\npad2\nRL\n");
}

#[test]
fn convergence_keeps_the_lines_of_a_workspace_between_two_pulls() {
    let repo = Repo::new();
    let [first, later] = repo.fork_for_pulls(
        "top\nx0\na1\ntail\n",
        ["top\na0\na1\nb0\nb1\ntail\n", "top\nV1\nV2\nV3\nV4\ntail\n"],
    );
    converge_draft(&repo, |other| {
        let third = repo.config().join("third");
        repo.workspace(&third, &["--change", &repo.change()]);
        repo.ok(&["land", &first]);
        let peers = [
            (repo.root(), "L1\nL2\nL3\nL4\n"),
            (other, "R1\nR2\nR3\nR4\n"),
        ];
        for (dir, answer) in peers {
            repo.choose_checked(dir, "top\nD0\nD1\nD2\ntail\n", &[answer]);
        }
        repo.ok_in(&third, &["pull"]);
        fs::write(third.join("a"), "top\nedited\na1\nb0\nb1\ntail\n").expect("edit first line");
        repo.ok_in(&third, &["record"]);
        repo.ok(&["land", &later]);
        for (dir, answer) in peers {
            repo.choose_checked(
                dir,
                &format!("top\n{answer}tail\n"),
                &[&answer.replace('\n', "x\n")],
            );
        }
    });
    let text = repo.read("a");
    assert!(text.contains("\nedited\na1\nb0\nb1\n"), "{text}");
    assert_eq!(text.matches("<<<<<<<").count(), 2, "{text}");
}

#[test]
fn convergence_includes_a_neighbor_absorbed_by_a_later_pull() {
    let repo = Repo::new();
    let [first, later] = repo.fork_for_pulls("a\nb\nc\nz\n", ["a\nb\nU1\nz\n", "a\nU1\nz\n"]);
    converge_draft(&repo, |other| {
        let third = repo.config().join("third");
        repo.workspace(&third, &["--change", &repo.change()]);
        let peers = [(repo.root(), "left\n"), (other, "right\n")];
        repo.ok(&["land", &first]);
        for (dir, answer) in peers {
            repo.choose_checked(dir, "a\nb\ndraft\nz\n", &[answer]);
        }
        repo.ok(&["land", &later]);
        for (dir, answer) in peers {
            repo.choose_checked(dir, "a\ncombined\nz\n", &[answer]);
        }
        fs::write(third.join("a"), "a\nboth\nz\n").expect("replace both lines");
        repo.ok_in(&third, &["record"]);
    });
    let text = repo.read("a");
    assert!(text.contains("\n=======\nboth\n>>>>>>>"), "{text}");
    assert_eq!(text.matches("<<<<<<<").count(), 2, "{text}");
}

#[test]
fn convergence_keeps_the_older_lines_of_a_third_workspaces_alternative() {
    for agreed_first in [false, true] {
        let repo = Repo::new();
        let base = if agreed_first {
            "first\nsecond\nthird\nfourth\nlast\n"
        } else {
            "first\nthird\nfourth\nlast\n"
        };
        let (target, draft) = if agreed_first {
            ("U1\nthird\nfourth\nlast\n", "D1\nthird\nfourth\nlast\n")
        } else {
            ("first\nU2\nlast\n", "first\nD2\nlast\n")
        };
        let [upstream, later] = repo.fork_for_pulls(base, [target, "U1\nU2\nlast\n"]);
        converge_draft(&repo, |other| {
            let third = repo.config().join("third");
            repo.workspace(&third, &["--change", &repo.change()]);
            repo.ok(&["land", &upstream]);
            let peers = [(repo.root(), "left\n"), (other, "right\n")];
            for (dir, answer) in peers {
                repo.choose_checked(dir, draft, &[if agreed_first { "R1\n" } else { answer }]);
            }
            repo.ok(&["land", &later]);
            for (dir, answer) in peers {
                if agreed_first {
                    repo.choose_checked(dir, "R1\nD2\nlast\n", &[answer]);
                } else {
                    repo.choose_checked(dir, &format!("D1\n{answer}last\n"), &["R1\n"]);
                }
            }
            fs::write(third.join("a"), base.replace("fourth", "left")).expect("edit fourth line");
            repo.ok_in(&third, &["record"]);
        });
        let text = repo.read("a");
        if agreed_first {
            assert!(text.contains("\nfirst\nsecond\nthird\nleft\n"), "{text}");
        } else {
            assert!(
                text.starts_with("R1\n<<<<<<<") && text.contains("\nthird\nleft\n"),
                "{text}"
            );
        }
        assert!(repo.fails(&["land"]).contains("unresolved"));
    }
}

#[test]
fn convergence_protects_agreed_lines_from_a_third_workspaces_edit() {
    for rename in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\nmid\nlast\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        let incoming = if rename {
            "U1\nmid\nlast\n"
        } else {
            "U1\nmid\nU3\n"
        };
        repo.write("a", incoming);
        let later = rename.then(|| {
            repo.ok(&["new"]);
            rename_file(&repo, "a", "y");
            repo.change()
        });
        repo.fork_for_choices("first\nmid\nlast\n");
        converge_draft(&repo, |other| {
            let third = repo.config().join("third");
            repo.workspace(&third, &["--change", &repo.change()]);
            repo.ok(&["land", &upstream]);
            let agreed = incoming.replace("U1", "R1");
            repo.choose_lines(repo.root(), "D1\nmid\nlast\n", &agreed);
            repo.choose_lines(other, "P1\nmid\nlast\n", &agreed);
            if let Some(later) = later {
                assert!(!repo.ok_in(&third, &["pull"]).contains("Conflicts:"));
                fs::write(third.join("a"), "private\nmid\nlast\n").expect("competing edit");
                repo.ok_in(&third, &["record"]);
                repo.ok(&["land", &later]);
                for dir in [repo.root(), other] {
                    assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
                }
            } else {
                repo.choose_lines(&third, "first\nmid\nD3\n", "private\nmid\nR3\n");
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        let text = repo.read(if rename { "y" } else { "a" });
        assert!(
            text.contains("\nR1\n") && text.contains("\nprivate\n"),
            "{text}"
        );
        assert!(
            text.ends_with(if rename { "mid\nlast\n" } else { "mid\nR3\n" }),
            "{text}"
        );
    }
}

#[test]
fn convergence_keeps_the_mode_of_a_lagging_edit_through_a_disputed_rename() {
    let repo = Repo::new();
    repo.write("a", "first\nmid\nlast\n");
    repo.ok(&["land"]);
    let upstream = repo.change();
    repo.write("a", "U1\nmid\nU3\n");
    repo.ok(&["new"]);
    let later = repo.change();
    rename_file(&repo, "a", "y");
    repo.fork_for_choices("first\nmid\nlast\n");
    converge_draft(&repo, |other| {
        let third = repo.config().join("third");
        repo.workspace(&third, &["--change", &repo.change()]);
        repo.ok(&["land", &upstream]);
        repo.choose_lines(repo.root(), "D1\nmid\nD3\n", "R1\nmid\nours\n");
        repo.choose_lines(other, "P1\nmid\nP3\n", "R1\nmid\ntheirs\n");
        repo.choose_lines(&third, "Q1\nmid\nlast\n", "R1\nmid\nU3\n");
        let file = third.join("a");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).expect("make executable");
        fs::write(file, "R1\nmid\nlocal\n").expect("private edit");
        repo.ok_in(&third, &["record"]);
        repo.ok(&["land", &later]);
        for dir in [repo.root(), other] {
            assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
        }
    });
    assert!(repo.fails(&["land"]).contains("unresolved"));
    assert!(repo.read("y").contains("\nlocal\n"));
    let mode = fs::metadata(repo.path("y"))
        .expect("renamed file")
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0);
}

#[test]
fn convergence_keeps_adjacent_structured_answers_separate() {
    let repo = Repo::new();
    let [upstream, later] = repo.fork_for_pulls(
        "first\nsecond\nlast\n",
        ["U1\nsecond\nlast\n", "U1\nU2\nlast\n"],
    );
    let choose = |dir: &std::path::Path, draft: &str, answer: &str| {
        repo.choose_with(dir, &["pull", "--structured"], draft, answer);
    };
    let expected = "R1\nR2\nextra\nlast\n";
    converge_draft(&repo, |other| {
        let third = repo.config().join("third");
        repo.workspace(&third, &["--change", &repo.change()]);
        repo.ok(&["land", &upstream]);
        for (dir, draft) in [(repo.root(), "D"), (other, "P"), (&third, "Q")] {
            choose(
                dir,
                &format!("{draft}\nsecond\nlast\n"),
                "R1\nsecond\nlast\n",
            );
        }
        repo.ok(&["land", &later]);
        choose(repo.root(), "R1\nD\nlast\n", expected);
        choose(other, "R1\nP\nlast\n", expected);
        repo.ok_in(&third, &["pull"]);
    });
    repo.ok(&["land"]);
    assert_eq!(repo.read("a"), expected);
}

#[test]
fn convergence_preserves_a_disagreement_across_a_later_pull() {
    let repo = Repo::new();
    let [upstream, later] =
        repo.fork_for_pulls("first\nmid\nlast\n", ["U1\nmid\nlast\n", "U1\nmid\nU3\n"]);
    converge_draft(&repo, |other| {
        repo.ok(&["land", &upstream]);
        repo.choose_lines(repo.root(), "D1\nmid\nD3\n", "R1\nmid\nD3\n");
        repo.choose_lines(other, "P1\nmid\nP3\n", "U1\nmid\nP3\n");
        repo.ok(&["land", &later]);
        repo.resolve_pull(repo.root(), &["pull"], "R1\nmid\nR3\n");
        repo.resolve_pull(other, &["pull"], "U1\nmid\nR3\n");
    });
    assert!(repo.fails(&["land"]).contains("unresolved"));
    assert!(repo.read("a").ends_with("mid\nR3\n"));
}

#[test]
fn convergence_counts_a_partial_match_before_and_after_pulling() {
    for (earlier, pull) in [(false, false), (true, false), (true, true)] {
        let repo = Repo::new();
        repo.write("a", "one\ntwo\ntail\n");
        repo.ok(&["land"]);
        let unrelated = repo.change();
        repo.write("other", "unrelated\n");
        repo.ok(&["new"]);
        let upstream = repo.change();
        repo.write("a", "U1\nU2\ntail\n");
        repo.fork_for_choices("one\ntwo\ntail\n");
        converge_draft(&repo, |other| {
            repo.ok(&["land", &unrelated]);
            if earlier {
                repo.ok_in(other, &["pull"]);
            }
            repo.ok(&["land", &upstream]);
            repo.choose_lines(repo.root(), "a\nb\ntail\n", "R1\nU2\ntail\n");
            fs::write(other.join("a"), "U1\ntwo\ntail\n").expect("match the first line");
            repo.ok_in(other, &["record"]);
            if pull {
                assert!(!repo.ok_in(other, &["pull"]).contains("Conflicts:"));
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        let text = repo.read("a");
        assert_eq!(text.matches("<<<<<<<").count(), 1, "{text}");
        assert!(
            text.contains("\nR1\nU2\n") && text.contains("\nU1\nU2\n"),
            "{text}"
        );
    }
}

#[test]
fn convergence_uses_the_latest_choice_even_when_the_pull_was_clean() {
    for pull in [false, true] {
        let repo = Repo::new();
        let [upstream, later] = repo.fork_for_pulls("first\n", ["upstream\n", "later\n"]);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            for dir in [repo.root(), other] {
                repo.choose_lines(dir, "private\n", "agreed\n");
            }
            repo.ok(&["land", &later]);
            repo.resolve_pull(repo.root(), &["pull"], "agreed\n");
            fs::write(other.join("a"), "later\n").expect("match the new target");
            repo.ok_in(other, &["record"]);
            if pull {
                assert!(!repo.ok_in(other, &["pull"]).contains("Conflicts:"));
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        assert_eq!(repo.read("a").matches("<<<<<<<").count(), 1);
    }
}

#[test]
fn convergence_keeps_a_clean_choice_when_neighboring_lines_change() {
    for (initial, incoming, peer, replace_neighbors) in [
        ("a\nx\nb\n", "a\nU\nb\n", "A\nU\nb\n", false),
        ("a\nb\n", "a\nU\nb\n", "a\nU\nB\n", false),
        ("a\nx\nb\n", "a\nb\n", "a\nb\n", true),
    ] {
        let repo = Repo::new();
        repo.write("a", initial);
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", incoming);
        let later = replace_neighbors.then(|| {
            repo.ok(&["new"]);
            repo.write("a", "A\nB\n");
            repo.change()
        });
        repo.fork_for_choices(initial);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            fs::write(other.join("a"), peer).expect("match the incoming edit");
            assert!(!repo.ok_in(other, &["pull"]).contains("Conflicts:"));
            repo.write("a", "a\nours\nb\n");
            repo.resolve_pull(repo.root(), &["pull"], "a\nR\nb\n");
            if let Some(later) = later {
                repo.ok(&["land", &later]);
                assert!(repo.ok(&["pull"]).contains("Conflicts: a"));
                repo.write("a", "A\nR\nB\n");
                repo.ok(&["resolve", "a"]);
                repo.ok_in(other, &["pull"]);
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
    }
}

#[test]
fn convergence_keeps_incompatible_answers_when_one_workspace_pulls_the_shared_draft() {
    for lagging in [false, true] {
        let repo = Repo::new();
        repo.write("a", "one\ntwo\nthree\nfour\nfive\nsep\nseven\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "U1\nU2\nU3\nU4\nU5\nsep\nU7\n");
        repo.fork_for_choices("D1\ntwo\nthree\nfour\nfive\nsep\nD7\n");
        converge_draft(&repo, |other| {
            if lagging {
                let third = repo.config().join("third");
                repo.workspace(&third, &["--change", &repo.change()]);
                fs::write(third.join("a"), "D1\ntwo\nlocal\nfour\nfive\nsep\nD7\n")
                    .expect("edit inside the disputed block");
                repo.ok_in(&third, &["record"]);
            }
            repo.ok(&["land", &upstream]);
            repo.resolve_pull(repo.root(), &["pull"], "U1\nU2\nR3\nU4\nU5\nsep\nR7\n");
            repo.choose_lines(
                other,
                "D1\nb2\nb3\nb4\nb5\nsep\nD7\n",
                "U1\nU2\nU3\nP4\nU5\nsep\nR7\n",
            );
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        let text = repo.read("a");
        assert!(text.contains("\nR3\n") && text.contains("\nP4\n"), "{text}");
        assert_eq!(text.contains("\nlocal\n"), lagging, "{text}");
        assert!(!text.contains(">>>>>>> target"), "{text}");
        assert!(text.ends_with("sep\nR7\n"), "{text}");
    }
}

#[test]
fn convergence_keeps_a_multiline_choice_together() {
    for (shared, later_pull) in [
        ("a\nb\nc", false),
        ("a\ntwo\nthree", false),
        ("one\ntwo\nthree", true),
    ] {
        let repo = Repo::new();
        repo.write("a", "top\none\ntwo\nthree\ntail\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("a", "top\nA\nB\nC\ntail\nU\n");
        let later = later_pull.then(|| {
            repo.ok(&["new"]);
            repo.write("a", "top\nnew\nB\nC\ntail\nU\n");
            repo.change()
        });
        repo.fork_for_choices(&format!("top\n{shared}\ntail\n"));
        let private = shared != "a\nb\nc";
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            for dir in [repo.root(), other] {
                if private {
                    let draft = if dir == other { "x\ny\nz" } else { "a\nb\nc" };
                    fs::write(dir.join("a"), format!("top\n{draft}\ntail\nprivate\n"))
                        .expect("private edits");
                    repo.ok_in(dir, &["record"]);
                }
                assert!(repo.ok_in(dir, &["pull"]).contains("Conflicts: a"));
                let choice = match (private, dir == other) {
                    (false, false) => "a\nb\nc",
                    (false, true) => "a\nchanged\nc",
                    (true, false) => "A\nchanged\nC",
                    (true, true) => "A\nB\nother",
                };
                fs::write(dir.join("a"), format!("top\n{choice}\ntail\nagreed\n"))
                    .expect("resolve the entire block");
                repo.ok_in(dir, &["resolve", "a"]);
            }
            if let Some(later) = later {
                repo.ok(&["land", &later]);
                for dir in [repo.root(), other] {
                    assert!(!repo.ok_in(dir, &["pull"]).contains("Conflicts:"));
                }
            }
        });
        assert!(repo.fails(&["land"]).contains("unresolved"));
        let text = repo.read("a");
        assert!(
            text.starts_with("top\n<<<<<<<") && text.ends_with("tail\nagreed\n"),
            "{text}"
        );
    }
}

#[test]
fn convergence_checks_a_move_even_when_another_file_conflicts() {
    for source in [false, true] {
        let repo = repo_with_matching_calls();
        let path = if source { "a" } else { "unrelated" };
        repo.write(path, "base\ncall\nend\n");
        repo.write("c", "third\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write(path, "upstream\ncall\nend\n");
        repo.ok(&["record"]);
        repo.move_line_in(repo.root(), "a", 2, "c", 1);
        repo.ok(&["new", "--on", "main"]);
        repo.write(path, "draft\ncall\nend\n");
        repo.ok(&["record"]);
        converge_draft(&repo, |other| {
            repo.move_line_in(repo.root(), "a", 2, "b", 1);
            repo.ok(&["land", &upstream]);
            repo.ok_in(other, &["pull"]);
            if !source {
                fs::write(other.join(path), "resolved\n").expect("resolve shared file");
                repo.ok_in(other, &["resolve", path]);
            }
        });
        if source {
            repo.write(path, "resolved\nend\n");
            repo.ok(&["resolve", path]);
        }
        assert!(repo.fails(&["land"]).contains("unresolved"));
    }
}

#[test]
fn convergence_keeps_competing_binary_resolutions_unresolved() {
    let repo = Repo::new();
    repo.write("a", "\0original");
    repo.ok(&["land"]);
    let upstream = repo.change();
    repo.write("a", "\0upstream");
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "\0draft");
    repo.ok(&["record"]);
    converge_draft(&repo, |other| {
        repo.ok(&["land", &upstream]);
        for dir in [repo.root(), other] {
            repo.ok_in(dir, &["pull"]);
            if dir == other {
                fs::write(dir.join("a"), "\0different").expect("choose other contents");
            }
            repo.ok_in(dir, &["resolve", "a"]);
        }
    });
    assert!(repo.fails(&["land"]).contains("unresolved"));
    repo.ok(&["resolve", "a"]);
}

#[test]
fn convergence_fetches_intermediate_saves_of_a_pulled_change() {
    let repo = Repo::new();
    repo.write("a", "initial\n");
    repo.ok(&["land"]);
    let upstream = repo.change();
    repo.write("b", "first save\n");
    repo.ok(&["record"]);
    repo.write("b", "second save\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("draft", "shared\n");
    repo.ok(&["record"]);
    let draft = repo.full_change();
    let dir = tempfile::tempdir().expect("workspace directory");
    let other = dir.path().join("other");
    repo.workspace(&other, &["--change", &draft]);
    repo.ok(&["land", &upstream]);
    for (root, path) in [(repo.root(), "one"), (other.as_path(), "two")] {
        repo.ok_in(root, &["pull"]);
        fs::write(root.join(path), path).expect("record private work");
        repo.ok_in(root, &["record"]);
    }
    let fresh = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
    fresh.ok(&["fetch", "--change", &draft]);
    fresh.ok(&["converge", &draft]);
    fresh.ok(&["edit", &draft]);
    assert_eq!(fresh.read("b"), "second save\n");
    assert_eq!(fresh.read("one"), "one");
    assert_eq!(fresh.read("two"), "two");
}

#[test]
fn staged_convergence_keeps_a_pulled_file_deleted_unless_a_peer_edits_it() {
    for (edit, lagging) in [(false, false), (true, false), (true, true)] {
        let repo = Repo::new();
        repo.write("a", "initial\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("added", "new on main\n");
        repo.ok(&["new", "--on", "main"]);
        let later = repo.change();
        repo.write("later", "next update\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("draft", "shared\n");
        repo.ok(&["record"]);
        let draft = repo.full_change();
        let third = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
        third.ok(&["fetch", "--change", &draft]);
        third.ok(&["edit", &draft]);
        converge_draft(&repo, |other| {
            repo.ok(&["land", &upstream]);
            if !lagging {
                repo.ok(&["pull"]);
            }
            if !edit || lagging {
                repo.ok_in(other, &["pull"]);
            }
            repo.ok(&["land", &later]);
            third.ok(&["fetch"]);
            third.ok(&["pull"]);
            fs::write(other.join("other"), "other work").expect("write local file");
            repo.ok_in(other, &["record"]);
        });
        fs::remove_file(repo.path("added")).expect("remove the pulled file");
        repo.ok(&["record"]);
        third.write(if edit { "added" } else { "local" }, "changed\n");
        third.ok(&["record"]);
        third.ok(&["fetch", "--change", &draft]);
        let result = third.ok(&["converge", &draft]);
        assert_eq!(result.contains("Conflicts: added"), edit, "{result}");
        if !edit {
            assert!(!third.path("added").exists());
            assert_eq!(third.read("later"), "next update\n");
            assert_eq!(third.read("local"), "changed\n");
        }
    }
}

#[test]
fn convergence_checks_where_identical_calls_came_from() {
    for (source, line) in [("a", 2), ("c", 2), ("a", 3)] {
        let repo = repo_with_matching_calls();
        if line == 3 {
            repo.write("a", "first\ncall\ncall\nend\n");
        }
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("notes", "new on main\n");
        repo.ok(&["new", "--on", "main"]);
        converge_draft(&repo, |other| {
            if line == 2 && source == "a" {
                repo.write("private", "mine\n");
                repo.ok(&["record"]);
            }
            repo.move_second_line("a", "b", 1);
            repo.move_line_in(other, source, line, "b", 1);
            if source == "a" {
                repo.ok(&["land", &upstream]);
                repo.ok(&["pull"]);
                repo.ok_in(other, &["pull"]);
            }
            if source == "a" && line == 2 {
                repo.write("b", "CALL\nsecond\n");
                repo.ok(&["record"]);
            }
        });
        if source == "a" && line == 2 {
            repo.ok(&["land"]);
            assert_eq!(repo.read("b"), "CALL\nsecond\n");
            assert_eq!(repo.read("private"), "mine\n");
        } else {
            assert!(repo.fails(&["land"]).contains("unresolved"));
        }
    }
}

#[test]
fn convergence_keeps_edits_around_an_inherited_move_after_a_pull() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    let upstream = repo.change();
    repo.write("notes", "new on main\n");
    repo.ok(&["new", "--on", "main"]);
    repo.move_second_line("a", "b", 1);
    converge_draft(&repo, |other| {
        repo.write("a", "first\nend\nfooter\n");
        repo.write("b", "call\nsecond\nfooter\n");
        repo.ok(&["record"]);
        repo.ok(&["land", &upstream]);
        repo.ok(&["pull"]);
        fs::write(other.join("b"), "second\n").expect("delete inherited call");
        repo.ok_in(other, &["record"]);
    });
    repo.ok(&["land"]);
    assert_eq!(repo.read("b"), "second\nfooter\n");
}

#[test]
fn convergence_replays_only_moves_that_survived_until_the_shared_pull() {
    for restored in [true, false] {
        let repo = repo_with_matching_calls();
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("added", "new on main\n");
        if !restored {
            repo.write("a", "first\nfresh\nend\n");
        }
        repo.ok(&["new", "--on", "main"]);
        converge_draft(&repo, |other| {
            for dir in [repo.root(), other] {
                repo.move_line_in(dir, "a", 2, "b", 1);
                if restored {
                    fs::write(dir.join("a"), "first\ncall\nend\n").expect("restore source");
                    fs::write(dir.join("b"), "second\n").expect("restore destination");
                    repo.ok_in(dir, &["record"]);
                }
            }
            repo.ok(&["land", &upstream]);
            repo.ok(&["pull"]);
            repo.ok_in(other, &["pull"]);
            if restored {
                repo.write("a", "first\nend\n");
            }
            fs::remove_file(repo.path("added")).expect("delete pulled file");
            repo.ok(&["record"]);
        });
        repo.ok(&["land"]);
        assert_eq!(repo.read("a"), "first\nend\n");
        assert_eq!(
            repo.read("b"),
            if restored {
                "second\n"
            } else {
                "fresh\nsecond\n"
            }
        );
        assert!(!repo.path("added").exists());
    }
}

#[test]
fn convergence_follows_a_move_endpoint_renamed_by_the_other_workspace() {
    for (from, to) in [("b", "y"), ("a", "x")] {
        let repo = repo_with_matching_calls();
        repo.ok(&["land"]);
        converge_draft(&repo, |other| {
            repo.move_line_in(other, "a", 2, "b", 1);
            fs::write(other.join("b"), "call\nsecond\nfooter\n").expect("append a footer");
            repo.ok_in(other, &["record"]);
            rename_file(&repo, from, to);
        });
        repo.ok(&["land"]);
        assert_eq!(
            repo.read(if from == "b" { to } else { "b" }),
            "call\nsecond\nfooter\n"
        );
        assert_eq!(
            repo.read(if from == "a" { to } else { "a" }),
            "first\nend\n"
        );
    }
}

#[test]
fn renaming_a_destination_does_not_hide_a_disputed_move() {
    for separate in [false, true] {
        let repo = repo_with_matching_calls();
        repo.ok(&["land"]);
        let draft = repo.change();
        let dir = tempfile::tempdir().expect("third workspace");
        let third = dir.path().join("third");
        if separate {
            repo.workspace(&third, &["--change", &draft]);
        }
        converge_draft(&repo, |other| {
            repo.move_line_in(other, "a", 2, "b", 1);
            rename_file(&repo, "b", "y");
            let editor = if separate { &third } else { repo.root() };
            fs::write(editor.join("a"), "first\nend\n").expect("delete the moved line");
            repo.ok_in(editor, &["record"]);
        });
        let error = repo.fails(&["land"]);
        assert!(error.contains("unresolved conflicts in y"), "{error}");
        assert_eq!(repo.read("y"), "call\nsecond\n");
    }
}

#[test]
fn rewriting_both_moved_calls_does_not_make_them_one() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    let rewrite = |source| {
        repo.move_second_line(source, "b", 1);
        repo.apply_operations(serde_json::json!([
            {"op":"replace","path":"b","range":{"start":1,"count":1},"text":"CALL\n"}
        ]));
    };
    let pending = repo.change();
    rewrite("a");
    repo.ok(&["new", "--on", "main"]);
    rewrite("c");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
}

#[test]
fn deleting_the_next_line_before_a_shared_move_keeps_one_copy() {
    for converge in [false, true] {
        let repo = repo_with_matching_calls();
        repo.write("b", "second\nlast\n");
        repo.ok(&["land"]);
        let move_after_deletion = || {
            repo.write("b", "last\n");
            repo.ok(&["record"]);
            repo.move_second_line("a", "b", 1);
        };
        if converge {
            converge_draft(&repo, |other| {
                repo.move_line_in(other, "a", 2, "b", 1);
                move_after_deletion();
            });
            repo.ok(&["land"]);
        } else {
            let pending = repo.change();
            move_after_deletion();
            repo.ok(&["new", "--on", "main"]);
            repo.write("a", "header\nfirst\ncall\nend\n");
            repo.ok(&["record"]);
            repo.move_line_in(repo.root(), "a", 3, "b", 1);
            repo.ok(&["land"]);
            repo.ok(&["land", &pending]);
        }
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("b"), "call\nlast\n");
    }
}

#[test]
fn convergence_carries_an_edit_landed_before_the_move() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    repo.move_second_line("a", "b", 1);
    let draft = converge_draft(&repo, |_| {});
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "first\nchanged\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["land", &draft]);
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("a"), "first\nend\n");
    assert_eq!(repo.read("b"), "changed\nsecond\n");
}

#[test]
fn convergence_fetches_the_original_lines_before_checking_a_deletion() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    repo.write("draft", "shared\n");
    repo.ok(&["record"]);
    let draft = repo.full_change();
    let peer = Repo::clone(
        repo.user(),
        repo.root().to_str().expect("UTF-8 path"),
        &["-t", "main"],
    );
    peer.ok(&["fetch", "--change", &draft]);
    peer.ok(&["edit", &draft]);
    peer.write("a", "first\nend\n");
    peer.ok(&["record"]);
    repo.write("a", "intro\nnotes\nfirst\ncall\nend\n");
    repo.ok(&["record"]);
    repo.move_line_in(repo.root(), "a", 4, "b", 1);
    peer.ok(&["fetch", "--change", &draft]);
    let result = peer.ok(&["converge", &draft]);
    assert!(result.contains("Conflicts:"), "{result}");
}

#[test]
fn convergence_preserves_a_move_across_pull_and_destination_rename() {
    #[derive(Debug, PartialEq)]
    enum Rename {
        BeforeConvergence,
        OnMain,
        AfterPull,
    }
    use Rename::{AfterPull, BeforeConvergence, OnMain};
    for rename in [BeforeConvergence, OnMain, AfterPull] {
        let repo = repo_with_matching_calls();
        repo.ok(&["land"]);
        let upstream = repo.change();
        if rename == OnMain {
            rename_file(&repo, "b", "y");
        } else {
            repo.write("notes", "fresh\n");
        }
        repo.ok(&["new", "--on", "main"]);
        repo.move_second_line("a", "b", 1);
        if rename == BeforeConvergence {
            rename_file(&repo, "b", "y");
        }
        let mover = converge_draft(&repo, |_| {});
        repo.ok(&["land", &upstream]);
        repo.ok(&["pull"]);
        if rename == AfterPull {
            rename_file(&repo, "b", "y");
        }
        repo.ok(&["new", "--on", "main"]);
        if rename != OnMain {
            rename_file(&repo, "b", "y");
        }
        repo.move_second_line("c", "y", 1);
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &mover]);
        assert!(result.contains("conflicts in"), "{rename:?} {result}");
    }
}

#[test]
fn convergence_keeps_the_plan_input_for_combine_after_a_pull() {
    enum Save {
        None,
        Move,
        Rename,
    }
    for save in [Save::None, Save::Move, Save::Rename] {
        let repo = repo_with_matching_calls();
        repo.write("d", "fourth\n");
        repo.ok(&["land"]);
        let upstream = repo.change();
        repo.write("notes", "fresh\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("b", "second\nmore\n");
        repo.ok(&["record"]);
        repo.move_second_line("a", "b", 1);
        let mover = converge_draft(&repo, |other| {
            if matches!(save, Save::Rename) {
                rename_file(&repo, "c", "renamed");
            } else if matches!(save, Save::Move) {
                repo.move_second_line("c", "d", 1);
            }
            fs::write(other.join("local"), "other work").expect("write local file");
            repo.ok_in(other, &["record"]);
        });
        repo.ok(&["land", &upstream]);
        repo.ok(&["pull"]);
        repo.ok(&["new", "--on", "main"]);
        repo.ok(&["combine", &mover]);
        if matches!(save, Save::Rename) {
            assert!(!repo.path("c").exists());
            assert_eq!(repo.read("renamed"), "third\ncall\nend\n");
        } else if matches!(save, Save::Move) {
            assert_eq!(repo.read("c"), "third\nend\n");
            assert_eq!(repo.read("d"), "call\nfourth\n");
        }
        assert_eq!(repo.read("local"), "other work");
        assert_eq!(repo.read("b"), "call\nsecond\nmore\n");
    }
}

#[test]
fn convergence_keeps_the_input_of_a_move_through_a_rename() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    let deletion = repo.change();
    repo.write("a", "first\nend\n");
    repo.write("peer", "other work\n");
    repo.ok(&["new", "--on", "main"]);
    converge_draft(&repo, |_| {
        repo.write("a", "intro\nnotes\nfirst\ncall\nend\n");
        repo.ok(&["record"]);
        repo.move_line_in(repo.root(), "a", 4, "b", 1);
        rename_file(&repo, "b", "y");
    });
    repo.ok(&["land"]);
    let result = repo.ok(&["land", &deletion]);
    assert!(result.contains("conflicts in"), "{result}");
    assert_eq!(repo.read("y"), "call\nsecond\n");
}

#[test]
fn repeating_an_undone_move_after_the_fork_disputes_a_deletion() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    repo.move_second_line("a", "b", 1);
    repo.ok(&["undo"]);
    converge_draft(&repo, |other| {
        repo.move_second_line("a", "b", 1);
        fs::write(other.join("a"), "first\nend\n").expect("delete the moved line");
        repo.ok_in(other, &["record"]);
    });
    assert!(repo.fails(&["land"]).contains("unresolved"));
}

#[test]
fn convergence_does_not_replay_a_move_undone_after_the_fork() {
    let repo = repo_with_matching_calls();
    repo.ok(&["land"]);
    let deletion = repo.change();
    repo.write("a", "first\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.move_second_line("a", "b", 1);
    converge_draft(&repo, |_| {
        repo.ok(&["undo"]);
        repo.write("unrelated", "new work\n");
        repo.ok(&["record"]);
    });
    repo.ok(&["land"]);
    repo.ok(&["land", &deletion]);
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("a"), "first\nend\n");
    assert_eq!(repo.read("b"), "second\n");
}

#[test]
fn convergence_keeps_a_moved_line_deleted_when_both_authors_remove_it() {
    for shared_move in [true, false] {
        let repo = repo_with_matching_calls();
        repo.ok(&["land"]);
        let peer = repo.change();
        repo.write("a", "first\nend\n");
        repo.ok(&["new", "--on", "main"]);
        if shared_move {
            repo.move_second_line("a", "b", 1);
        }
        converge_draft(&repo, |_| {
            if !shared_move {
                repo.move_second_line("a", "b", 1);
            }
            repo.write("b", "second\n");
            repo.ok(&["record"]);
        });
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &peer]);
        assert!(result.contains("would change nothing"), "{result}");
    }
}

#[test]
fn convergence_preserves_the_move_input_for_lazy_pull() {
    for converge_first in [true, false] {
        let repo = repo_with_matching_calls();
        repo.ok(&["land"]);
        repo.move_second_line("a", "b", 1);
        let draft = repo.change();
        if converge_first {
            converge_draft(&repo, |_| {});
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("notes", "fresh\n");
        repo.ok(&["land"]);
        repo.ok(&["edit", &draft]);
        repo.ok(&["pull"]);
        if !converge_first {
            converge_draft(&repo, |_| {});
        }
        let peer = Repo::clone(
            repo.user(),
            repo.root().to_str().expect("UTF-8 path"),
            &["-t", "main"],
        );
        peer.move_second_line("c", "b", 1);
        repo.ok(&["land"]);
        assert!(peer.ok(&["pull"]).contains("Conflicts: c"));
    }
}

#[test]
fn convergence_keeps_distinct_calls_moved_to_the_same_gap() {
    enum Save {
        Shared,
        OnOneSide,
        TwoMoves,
        Renamed,
    }
    use Save::{OnOneSide, Renamed, Shared, TwoMoves};
    for save in [Shared, OnOneSide, TwoMoves, Renamed] {
        let repo = repo_with_matching_calls();
        if matches!(save, TwoMoves) {
            repo.write("d", "fourth\nseparate\nend\n");
            repo.write("e", "fifth\n");
        }
        repo.ok(&["land"]);
        let first = repo.change();
        let destination = if matches!(save, Renamed) {
            rename_file(&repo, "b", "y");
            "y"
        } else {
            "b"
        };
        repo.move_second_line("a", destination, 1);
        repo.ok(&["new", "--on", "main"]);
        if matches!(save, Shared) {
            repo.move_second_line("c", "b", 1);
        }
        let second = converge_draft(&repo, |_| {
            if !matches!(save, Shared) {
                repo.move_second_line("c", "b", 1);
            }
            if matches!(save, Renamed) {
                rename_file(&repo, "b", "y");
            }
            if matches!(save, TwoMoves) {
                repo.move_second_line("d", "e", 1);
            }
        });
        repo.ok(&["land", &first]);
        assert!(repo.ok(&["land", &second]).contains("conflicts in c"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("c"), "third\ncall\nend\n");
    }
}

#[test]
fn convergence_replays_only_the_swap_that_survived_undo() {
    for repeat in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("b", "second\ncall\nend\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "first\ncall\nedited\n");
        repo.ok(&["new", "--on", "main"]);
        repo.apply_operations(swap_files());
        converge_draft(&repo, |_| {
            repo.ok(&["undo"]);
            if repeat {
                repo.apply_operations(swap_files());
            } else {
                repo.write("notes", "unrelated\n");
                repo.ok(&["record"]);
            }
        });
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &edit]);
        assert_eq!(result.contains("conflicts in a"), repeat, "{result}");
        repo.ok(&["new", "--on", "main"]);
        let expected = if repeat {
            "second\ncall\nend\n"
        } else {
            "first\ncall\nedited\n"
        };
        assert_eq!(repo.read("a"), expected);
    }
}

#[test]
fn undoing_a_rename_keeps_a_later_copy_separate() {
    for diverged in [false, true] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        let dir = tempfile::tempdir().expect("workspace directory");
        let other = dir.path().join("other");
        if diverged {
            repo.workspace(&other, &["--change", &repo.change()]);
        }
        rename_file(&repo, "a", "copy");
        if diverged {
            repo.ok_in(&other, &["describe", "Other workspace"]);
        }
        repo.ok(&["undo"]);
        repo.write("copy", &repo.read("a"));
        repo.ok(&["record"]);
        fs::remove_file(repo.path("a")).expect("delete original");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &edit]).contains("conflicts in a"));
        assert_eq!(repo.read("copy"), "original\n");
    }
}

#[test]
fn a_lazy_clone_can_pull_a_draft_that_already_pulled() {
    let repo = Repo::new();
    repo.write("a", "original\n");
    repo.ok(&["land"]);
    let draft = repo.full_change();
    repo.write("a", "edited\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("other", "first\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &draft]);
    repo.ok(&["pull"]);
    repo.write("notes", "later save\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("other", "second\n");
    repo.ok(&["land"]);
    let peer = Repo::clone(
        repo.user(),
        repo.root().to_str().expect("UTF-8 path"),
        &["-t", "main"],
    );
    peer.ok(&["fetch", "--change", &draft]);
    peer.ok(&["edit", &draft]);
    peer.ok(&["pull"]);
    assert_eq!(peer.read("a"), "edited\n");
    assert_eq!(peer.read("other"), "second\n");
    assert_eq!(peer.read("notes"), "later save\n");
}

#[test]
fn a_lazy_clone_loads_intermediate_saves_for_record_and_combine() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\nend\n");
    repo.ok(&["land"]);
    repo.write("notes", "earlier save\n");
    repo.ok(&["record"]);
    repo.move_second_line("a", "b", 2);
    let draft = repo.full_change();
    for combine in [false, true] {
        let clone = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
        clone.ok(&["fetch", "--change", &draft]);
        if combine {
            clone.ok(&["combine", &draft]);
        } else {
            clone.ok(&["edit", &draft]);
            clone.write("local", "new work\n");
            clone.ok(&["record"]);
            assert_eq!(clone.read("local"), "new work\n");
        }
        assert_eq!(clone.read("notes"), "earlier save\n");
        assert_eq!(clone.read("b"), "second\ncall\nend\n");
    }
}

#[test]
fn two_separate_overwrites_do_not_swap_files() {
    for (rename, planned, pull) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        for edit_first in [false, true] {
            let repo = Repo::new();
            let first = "first\nmiddle\nend\n";
            let second = "second\nmiddle\nend\n";
            repo.write("a", first);
            repo.write("b", second);
            repo.write("other", "unrelated\n");
            repo.ok(&["land"]);
            let edit = repo.change();
            repo.write("a", "first\nmiddle\nedited\n");
            repo.ok(&["new", "--on", "main"]);
            if planned {
                repo.apply_operations(serde_json::json!([
                    {"op":"replace","path":"a","range":{"start":1,"count":1},"text":"second\n"}
                ]));
            } else {
                repo.write("a", second);
                repo.ok(&["record"]);
            }
            repo.write("b", first);
            repo.ok(&["record"]);
            if pull {
                let draft = repo.change();
                repo.ok(&["new", "--on", "main"]);
                repo.write("target", "unrelated target change\n");
                repo.ok(&["land"]);
                repo.ok(&["edit", &draft]);
                repo.ok(&["pull"]);
                repo.write("extra", "saved after the pull\n");
                repo.ok(&["record"]);
            }
            if rename {
                rename_file(&repo, "other", "renamed");
            }
            if edit_first {
                repo.ok(&["land", &edit]);
                assert!(repo.ok(&["land"]).contains("Landed"));
                repo.ok(&["new", "--on", "main"]);
                assert_eq!(repo.read("a"), "second\nmiddle\nedited\n");
                assert_eq!(repo.read("b"), first);
            } else {
                repo.ok(&["land"]);
                fs::remove_file(repo.path("a")).expect("delete overwritten file");
                fs::rename(repo.path("b"), repo.path("x")).expect("move other file");
                repo.ok(&["land"]);
                assert!(repo.ok(&["land", &edit]).contains("conflicts in a"));
                repo.ok(&["new", "--on", "main"]);
                assert_eq!(repo.read("x"), first);
            }
        }
    }
}

#[test]
fn pulling_a_deletion_leaves_a_separately_saved_copy_alone() {
    for (duplicates, restore) in [(false, false), (true, false), (false, true)] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        let twins = ["sub/b", "sub/c"];
        if duplicates {
            for path in twins {
                repo.write(path, &repo.read("a"));
            }
        }
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        if restore {
            repo.write("copy", &repo.read("a"));
            repo.ok(&["land"]);
            repo.write("copy", "changed\n");
            repo.ok(&["land"]);
        }
        let copy = repo.change();
        repo.write("copy", &repo.read("a"));
        if duplicates {
            for path in twins {
                fs::remove_file(repo.path(path)).expect("delete matching file");
            }
        }
        repo.ok(&["new", "--on", "main"]);
        let deletion = repo.change();
        fs::remove_file(repo.path("a")).expect("delete original");
        repo.ok(&["new", "--on", "main"]);
        assert!(
            repo.fails(&["combine", &copy, &deletion])
                .contains("without losing intermediate edits")
        );
        repo.ok(&["land", &copy]);
        repo.ok(&["land", &deletion]);
        repo.ok(&["edit", &edit]);
        assert!(repo.ok(&["pull"]).contains("Conflicts: a"));
        assert_eq!(repo.read("copy"), "original\n");
    }
}

#[test]
fn pulling_an_edit_through_a_rename_also_merges_other_files() {
    for transfer in [false, true] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.write("other", "first\nmiddle\nlast\n");
        repo.write("out", "tail\n");
        repo.ok(&["land"]);
        let peer = repo.change();
        repo.write("a", "updated\n");
        repo.write("other", "first\nmiddle\npeer\n");
        repo.ok(&["new", "--on", "main"]);
        rename_file(&repo, "a", "sub/x");
        let (other, out) = if transfer {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":"other","range":{"start":1,"count":1},"to":"out","before":1}
            ]));
            ("middle\npeer\n", "first\ntail\n")
        } else {
            repo.write("other", "draft\nmiddle\nlast\n");
            ("draft\nmiddle\npeer\n", "tail\n")
        };
        repo.ok(&["land", &peer]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        assert_eq!(repo.read("sub/x"), "updated\n");
        assert_eq!(repo.read("other"), other);
        assert_eq!(repo.read("out"), out);
        assert!(!repo.path("a").exists());
    }
}

#[test]
fn an_edit_follows_a_rename_even_with_a_saved_copy() {
    for (destination, edited) in [("x", false), ("sub/x", false), ("x", true)] {
        let repo = Repo::new();
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("a", "first\nupdated\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("copy", &repo.read("a"));
        repo.ok(&["record"]);
        rename_file(&repo, "a", destination);
        if edited {
            repo.write(destination, "local\nend\n");
            repo.ok(&["record"]);
            repo.ok(&["land", &edit]);
            assert!(repo.ok(&["land"]).contains("conflicts in a"));
        } else {
            repo.ok(&["land"]);
            assert!(repo.ok(&["land", &edit]).contains("Landed"));
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read(destination), "first\nupdated\n");
            assert_eq!(repo.read("copy"), "first\nend\n");
        }
    }
}

#[test]
fn renaming_a_file_cannot_replay_a_swap_across_an_earlier_conflict() {
    let repo = Repo::new();
    repo.write("a", "base\n");
    repo.write("b", "other\n");
    repo.ok(&["land"]);
    let draft = repo.change();
    repo.write("a", "draft\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "target\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &draft]);
    assert!(repo.ok(&["pull"]).contains("Conflicts: a"));
    let swap = |a, b| {
        repo.write("a", a);
        repo.write("b", b);
    };
    repo.ok(&["new", "--on", "main"]);
    swap("other\n", "target\n");
    repo.ok(&["land"]);
    let peer = repo.change();
    fs::remove_file(repo.path("a")).expect("delete target file");
    repo.ok(&["edit", &draft]);
    assert!(repo.ok(&["pull"]).contains("Conflicts:"));
    swap("target\n", "other\n");
    repo.ok(&["record"]);
    swap("other\n", "target\n");
    repo.ok(&["resolve", "a", "b"]);
    fs::rename(repo.path("a"), repo.path("x")).expect("move target file");
    fs::remove_file(repo.path("b")).expect("remove b");
    repo.ok(&["land", &peer]);
    assert!(repo.ok(&["land"]).contains("conflicts in"));
}

#[test]
fn renaming_a_file_cannot_lose_an_open_rename_after_trying_the_target() {
    enum Choice {
        Target,
        DraftAfterPull,
        DraftAfterDeletion,
    }
    for choice in [
        Choice::Target,
        Choice::DraftAfterPull,
        Choice::DraftAfterDeletion,
    ] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.write("b", "other\n");
        repo.ok(&["land"]);
        let draft = repo.change();
        fs::rename(repo.path("a"), repo.path("b")).expect("replace b");
        repo.ok(&["record"]);
        if matches!(choice, Choice::Target) {
            repo.write("local", "unrelated");
            repo.ok(&["record"]);
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("b", "target\n");
        repo.ok(&["land"]);
        let peer = repo.change();
        let keep_target = matches!(choice, Choice::Target);
        fs::remove_file(repo.path(if keep_target { "b" } else { "a" })).expect("delete source");
        repo.ok(&["edit", &draft]);
        assert!(repo.ok(&["pull"]).contains("Conflicts: b"));
        repo.write("b", "target\n");
        if !keep_target {
            repo.ok(&["record"]);
            if matches!(choice, Choice::DraftAfterPull) {
                repo.ok(&["new", "--on", "main"]);
                repo.write("other", "unrelated");
                repo.ok(&["land"]);
                repo.ok(&["edit", &draft]);
                repo.ok(&["pull"]);
            } else {
                fs::remove_file(repo.path("b")).expect("remove tentative resolution");
                repo.ok(&["record"]);
            }
            repo.write("b", "original\n");
        }
        repo.ok(&["resolve", "b"]);
        rename_file(&repo, "b", "x");
        repo.ok(&["land", &peer]);
        assert!(repo.ok(&["land"]).contains("conflicts in"));
    }
}

#[test]
fn renaming_a_file_cannot_redirect_peer_edits_after_a_manual_merge() {
    for delete in [false, true] {
        let repo = Repo::new();
        let write_pair = |value| {
            for path in ["a", "b"] {
                repo.write(path, &format!("{path} {value}\nmid\nend\n"));
            }
        };
        write_pair("base");
        repo.ok(&["land"]);
        let draft = repo.change();
        write_pair("draft");
        repo.ok(&["new", "--on", "main"]);
        write_pair("target");
        repo.ok(&["land"]);
        let peer = repo.change();
        if delete {
            fs::remove_file(repo.path("a")).expect("delete a");
        } else {
            repo.write("a", "a target\nmid\npeer\n");
        }
        repo.ok(&["edit", &draft]);
        assert!(repo.ok(&["pull"]).contains("Conflicts: a, b"));
        write_pair("merged");
        repo.ok(&["resolve", "a", "b"]);
        let a = repo.read("a");
        repo.write("a", &repo.read("b"));
        repo.write("b", &a);
        if delete {
            repo.ok(&["record"]);
            fs::remove_file(repo.path("a")).expect("delete swapped file");
        } else {
            assert!(repo.ok(&["resolve", "a", "b"]).contains("No conflict"));
        }
        repo.ok(&["land", &peer]);
        assert!(repo.ok(&["land"]).contains("conflicts in"));
    }
}

fn pull_refilled_source(repo: &Repo) -> String {
    rename_file(repo, "a", "old");
    repo.write("spare", "replacement\n");
    repo.ok(&["land"]);
    let draft = repo.change();
    rename_file(repo, "old", "a");
    repo.write("a", "draft\n");
    repo.write("other", "mine\n");
    repo.ok(&["new", "--on", "main"]);
    rename_file(repo, "old", "a");
    rename_file(repo, "spare", "old");
    repo.write("other", "target\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &draft]);
    let result = repo.ok(&["pull"]);
    assert!(result.contains("Conflicts: a, old, other"), "{result}");
    repo.write("old", "replacement\n");
    repo.write("other", "resolved\n");
    repo.write("a", "draft\n");
    repo.ok(&["resolve", "a", "old", "other"]);
    repo.write("a", "same\n");
    repo.ok(&["record"]);
    repo.ok(&["new", "--on", "main"]);
    draft
}

#[test]
fn renaming_a_file_cannot_hide_a_deletion_after_refilling_its_name() {
    enum Refill {
        Rename,
        Resolve,
        Copy { pulled: bool },
    }
    for refill in [
        Refill::Rename,
        Refill::Resolve,
        Refill::Copy { pulled: false },
        Refill::Copy { pulled: true },
    ] {
        let repo = identical_files();
        let pulled = if matches!(refill, Refill::Copy { pulled: true }) {
            let draft = pull_refilled_source(&repo);
            Some(draft)
        } else {
            None
        };
        let peer = repo.change();
        fs::remove_file(repo.path("a")).expect("delete source");
        repo.write("note", "peer\n");
        if let Some(draft) = pulled {
            repo.ok(&["edit", &draft]);
        } else {
            repo.ok(&["new", "--on", "main"]);
        }
        let conflict = match refill {
            Refill::Copy { .. } => {
                rename_file(&repo, "a", "tmp");
                repo.write("a", "same\n");
                repo.ok(&["record"]);
                fs::remove_file(repo.path("b")).expect("delete other file");
                repo.ok(&["record"]);
                rename_file(&repo, "a", "x");
                "tmp"
            }
            Refill::Rename | Refill::Resolve => {
                rename_file(&repo, "b", "tmp");
                rename_file(&repo, "a", "b");
                if matches!(refill, Refill::Resolve) {
                    resolve_other(&repo, || {});
                }
                fs::remove_file(repo.path("tmp")).expect("delete previous occupant");
                repo.ok(&["record"]);
                if matches!(refill, Refill::Rename) {
                    rename_file(&repo, "b", "x");
                    "x"
                } else {
                    "a"
                }
            }
        };
        repo.ok(&["land"]);
        assert!(
            repo.ok(&["land", &peer])
                .contains(&format!("conflicts in {conflict}"))
        );
    }
}

#[test]
fn renaming_a_file_cannot_lose_its_origin_after_resolving_another_conflict() {
    for via in [None, Some("tmp"), Some("b"), Some("z")] {
        let repo = Repo::new();
        repo.write("a", "first\n");
        repo.write("b", "second\n");
        repo.write("c", "third\n");
        repo.ok(&["land"]);
        let deletion = repo.change();
        fs::remove_file(repo.path("c")).expect("remove source");
        repo.write("note", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        let (from, to, conflict) = if via == Some("z") {
            rename_file(&repo, "b", "z");
            fs::remove_file(repo.path("z")).expect("delete first occupant");
            repo.ok(&["record"]);
            ("c", "z", "z")
        } else if let Some(name) = via {
            let mut steps = Vec::new();
            if name == "b" {
                steps.push(serde_json::json!({"op":"rename","from":"b","to":"d"}));
            }
            steps.push(serde_json::json!({"op":"rename","from":"c","to":name}));
            repo.apply_operations(steps.into());
            fs::remove_file(repo.path("a")).expect("vacate destination");
            repo.ok(&["record"]);
            (name, "a", "c")
        } else {
            ("c", "z", "z")
        };
        rename_file(&repo, from, to);
        resolve_other(&repo, || {});
        repo.ok(&["land", &deletion]);
        assert!(
            repo.ok(&["land"])
                .contains(&format!("conflicts in {conflict}"))
        );
    }
}

#[test]
fn a_swap_cannot_hide_a_replacement_after_the_same_swap_on_another_target() {
    for (replace, older) in [(false, false), (true, false), (false, true)] {
        let repo = Repo::new();
        repo.write("a", "same\nshared\nend\n");
        repo.write("b", "same\nshared\nend\n");
        repo.write("c", "third\nshared\nend\n");
        repo.ok(&["land"]);
        let swap = |target: &str, a: &str, b: &str| {
            repo.ok(&["new", "--on", target]);
            repo.apply_operations(serde_json::json!([{"op":"rename","from":a,"to":"tmp"}]));
            repo.ok(&["land", "--onto", target]);
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":b,"to":a},
                {"op":"rename","from":"tmp","to":b}
            ]));
            repo.ok(&["land", "--onto", target]);
        };
        if older {
            repo.ok(&["target", "new", "side", "--from", "main"]);
            repo.ok(&["new", "--on", "side"]);
            repo.write("note", "extra\n");
            repo.ok(&["land", "--onto", "side"]);
            swap("main", "a", "b");
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            swap("feature", "a", "b");
        } else {
            for name in ["other", "side"] {
                repo.ok(&["target", "new", name, "--from", "main"]);
                swap(name, "a", "b");
            }
            for name in ["other", "side"] {
                repo.ok(&["land", "--from", name, "--onto", "main"]);
            }
            swap("side", "b", "c");
            repo.ok(&["land", "--from", "side", "--onto", "main"]);
            repo.ok(&["target", "new", "feature", "--from", "other"]);
            swap("feature", "b", "c");
        }
        repo.ok(&["land", "--from", "side", "--onto", "feature"]);
        if replace {
            repo.ok(&["new", "--on", "feature"]);
            fs::remove_file(repo.path("b")).expect("remove original");
            repo.ok(&["land", "--onto", "feature"]);
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"c","to":"b"}]));
            repo.ok(&["land", "--onto", "feature"]);
        }
        repo.ok(&["new", "--on", "main"]);
        let change = repo.change();
        let path = if older {
            "a"
        } else if replace {
            "b"
        } else {
            "c"
        };
        repo.write(path, &repo.read(path).replace("end", "edited"));
        repo.ok(&["status"]);
        repo.ok(&["land", "--from", "feature", "--onto", "main"]);
        assert_eq!(
            repo.ok(&["land", &change]).contains("conflicts in"),
            replace || older
        );
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(
            repo.read(path),
            if replace || older {
                "same\nshared\nend\n"
            } else {
                "same\nshared\nedited\n"
            }
        );
    }
}

fn swap_files() -> serde_json::Value {
    serde_json::json!([
        {"op":"rename","from":"a","to":"tmp"},
        {"op":"rename","from":"b","to":"a"},
        {"op":"rename","from":"tmp","to":"b"}
    ])
}

#[test]
fn renaming_a_file_cannot_revive_a_swap_undone_after_a_pull() {
    for manual in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\n");
        repo.write("b", "second\n");
        repo.ok(&["land"]);
        let draft = repo.change();
        repo.apply_operations(swap_files());
        repo.write("local", "mine\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("other", "unrelated\n");
        repo.ok(&["land"]);
        let peer = repo.change();
        repo.write("a", "edited\n");
        repo.ok(&["edit", &draft]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        if manual {
            repo.write("a", "first\n");
            repo.write("b", "second\n");
            repo.ok(&["record"]);
        } else {
            repo.apply_operations(swap_files());
        }
        repo.ok(&["land", &peer]);
        assert!(repo.ok(&["land"]).contains("Landed"));
        assert_eq!(repo.read("a"), "edited\n");
        assert_eq!(repo.read("b"), "second\n");
    }
}

#[test]
fn renaming_a_file_cannot_lose_the_base_of_a_swap_in_a_lazy_clone() {
    let repo = Repo::new();
    repo.write("a", "first\n");
    repo.write("b", "second\n");
    repo.write("dir/old", "old\n");
    repo.ok(&["land"]);
    repo.apply_operations(swap_files());
    resolve_other(&repo, || {
        fs::remove_file(repo.path("dir/old")).expect("delete old file");
    });
    let peer = Repo::clone(
        repo.user(),
        repo.root().to_str().expect("UTF-8 path"),
        &["-t", "main"],
    );
    peer.write("a", "edited\n");
    repo.ok(&["land"]);
    assert!(peer.ok(&["pull"]).contains("Conflicts: a"));
}

#[test]
fn renaming_a_file_cannot_repeat_a_rename_already_pulled() {
    for shared in [true, false] {
        let repo = Repo::new();
        for path in ["a", "b", "c", "z", "other"] {
            repo.write(path, &format!("{path}\nshared\nend\n"));
        }
        repo.ok(&["land"]);
        let replace = || {
            fs::remove_file(repo.path("z")).expect("vacate z");
            repo.ok(&["record"]);
            rename_file(&repo, "a", "z");
        };
        let first = repo.change();
        replace();
        repo.write("z", "head\nshared\nend\n");
        repo.write("other", "mine\n");
        repo.ok(&["new", "--on", "main"]);
        if shared {
            replace();
        } else {
            rename_file(&repo, "a", "elsewhere");
        }
        rename_file(&repo, "b", "a");
        repo.write("other", "target\n");
        repo.ok(&["land"]);
        let second = repo.change();
        replace();
        rename_file(&repo, "c", "a");
        repo.write("z", "second\nshared\nend\n");
        repo.write("other", "second\n");
        repo.ok(&["edit", &first]);
        let first_pull = repo.ok(&["pull"]);
        let conflicts = if shared { "a, other, z" } else { "a, other" };
        assert!(
            first_pull.contains(&format!("Conflicts: {conflicts}")),
            "{first_pull}"
        );
        repo.write("a", "b\nshared\nend\n");
        repo.write("other", "resolved\n");
        repo.write("z", "head\nshared\nend\n");
        if shared {
            repo.ok(&["resolve", "a", "other", "z"]);
        } else {
            repo.ok(&["resolve", "a", "other"]);
        }
        repo.ok(&["land"]);
        let peer = repo.change();
        repo.write("z", "head\nshared\nedited\n");
        repo.ok(&["edit", &second]);
        let result = repo.ok(&["pull"]);
        assert!(result.contains("Conflicts: other, z"), "{result}");
        repo.write("other", "resolved again\n");
        repo.write("z", "second\nshared\nend\n");
        repo.ok(&["resolve", "other", "z"]);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &peer]).contains("conflicts in z"));
    }
}

#[test]
fn renaming_a_file_cannot_reuse_a_deletion_from_an_earlier_pull() {
    let repo = Repo::new();
    repo.write("a", "old\n");
    repo.ok(&["land"]);
    resolve_other(&repo, || {
        fs::remove_file(repo.path("a")).expect("delete original");
    });
    resolve_other(&repo, || {
        repo.write("a", "new\n");
        repo.write("other", "updated\n");
    });
    let draft = repo.change();
    rename_file(&repo, "a", "tmp");
    repo.write("a", "new\n");
    repo.ok(&["record"]);
    fs::remove_file(repo.path("tmp")).expect("delete renamed file");
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "edited\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &draft]).contains("conflicts in a"));
}

#[test]
fn a_swap_cannot_leave_an_edit_on_the_other_file() {
    enum Restore {
        Original,
        Rebased,
        Edited { conflict: Option<&'static str> },
        Renamed(&'static str, Option<&'static str>),
        EditedAfterRename { from_peer: bool },
        EditedAfterResolution { absorbed: bool },
        EditedAfterRefill,
        EditedAfterSwap { absorbed: bool },
        RenameThenOverwrite,
        OverwriteThenRename,
        CopyBeforeDelete { landed: bool },
        RenameSavedCopy { edit: bool },
        TrimCopy,
        RenameCopy,
        RenameAndWrite,
        OverwriteBeforeDelete { separate: bool },
        DeleteTemporary { resolve: bool },
        DeleteRefilled,
        RenameAfter { edit_first: bool },
        RenameBefore { partial: bool },
        MoveIntoVacancy,
        RefillSource,
        Split,
    }
    enum Replacement {
        Swap,
        RenameAway,
        Copy { together: bool },
        Move { together: bool },
        MoveTwice,
    }
    let operations = swap_files();
    let setup = || {
        let repo = Repo::new();
        repo.write("a", "first\nshared\nend\n");
        repo.write("b", "second\nshared\nend\n");
        repo.ok(&["land"]);
        repo
    };
    let swap = |repo: &Repo, target: &str| {
        repo.ok(&["new", "--on", target]);
        repo.apply_operations(operations.clone());
        repo.ok(&["land", "--onto", target]);
    };
    for (shared, restore) in [(false, false), (true, false), (false, true)] {
        let repo = setup();
        let target = if shared { "shared" } else { "main" };
        let pending = repo.change();
        if shared {
            repo.ok(&["target", "new", target, "--from", "main"]);
        } else {
            repo.write("a", "first\nshared\nedited\n");
        }
        repo.ok(&["new", "--on", target]);
        fs::rename(repo.path("b"), repo.path("a")).expect("overwrite a");
        if restore {
            repo.ok(&["record"]);
            repo.write("b", "second\nshared\nend\n");
        }
        repo.ok(&["land", "--onto", target]);
        let result = if shared {
            repo.ok(&["new", "--on", target]);
            repo.write("a", "second\nshared\nedited\n");
            repo.ok(&["land", "--onto", "main"])
        } else {
            repo.ok(&["land", &pending])
        };
        assert!(result.contains("conflicts in a"));
    }
    for replacement in [
        Replacement::Swap,
        Replacement::RenameAway,
        Replacement::Copy { together: false },
        Replacement::Copy { together: true },
        Replacement::Move { together: false },
        Replacement::Move { together: true },
        Replacement::MoveTwice,
    ] {
        let repo = setup();
        repo.ok(&["target", "new", "shared", "--from", "main"]);
        if matches!(replacement, Replacement::Swap) {
            swap(&repo, "shared");
        } else {
            repo.ok(&["new", "--on", "shared"]);
            let away = matches!(replacement, Replacement::RenameAway);
            if away {
                repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"tmp"}]));
            } else {
                fs::remove_file(repo.path("a")).expect("remove original");
            }
            if matches!(
                replacement,
                Replacement::Move { together: true }
                    | Replacement::Copy { together: true }
                    | Replacement::MoveTwice
            ) {
                repo.ok(&["record"]);
            } else {
                repo.ok(&["land", "--onto", "shared"]);
            }
            if matches!(
                replacement,
                Replacement::Move { .. } | Replacement::MoveTwice
            ) {
                repo.apply_operations(serde_json::json!([
                    {"op":"move","from":"b","to":"a","range":{"start":1,"count":3},"before":1}
                ]));
                if matches!(replacement, Replacement::MoveTwice) {
                    repo.apply_operations(serde_json::json!([
                        {"op":"move","from":"a","to":"c","range":{"start":1,"count":1},"before":1}
                    ]));
                }
            } else {
                repo.write("a", "second\nshared\nend\n");
            }
            repo.ok(&["land", "--onto", "shared"]);
            if away {
                fs::remove_file(repo.path("tmp")).expect("remove original");
                repo.ok(&["land", "--onto", "shared"]);
            }
        }
        if matches!(replacement, Replacement::Copy { .. }) {
            repo.ok(&["new", "--on", "main"]);
            repo.write("a", "first\nshared\nedited\n");
            assert!(
                repo.ok(&["land", "--onto", "shared"])
                    .contains("conflicts in a")
            );
        }
        repo.ok(&["new", "--on", "shared"]);
        let edited = repo.read("a").replace("end\n", "edited\n");
        repo.write("a", &edited);
        assert!(
            repo.ok(&["land", "--onto", "main"])
                .contains("conflicts in a")
        );
    }

    let repo = setup();
    let addition = repo.change();
    let contents = repo.read("a");
    repo.write("new", &contents);
    repo.ok(&["new", "--on", "main"]);
    fs::remove_file(repo.path("a")).expect("remove original");
    repo.ok(&["record"]);
    repo.write("new", &contents);
    repo.ok(&["record"]);
    repo.ok(&["land", &addition]);
    assert!(repo.ok(&["land"]).contains("Landed"));
    assert!(!repo.path("a").exists());
    assert_eq!(repo.read("new"), contents);

    for (refill, resolve) in [(false, false), (true, false), (true, true)] {
        let repo = setup();
        let pending = repo.change();
        repo.write("a", "first\nshared\nedited\n");
        repo.ok(&["new", "--on", "main"]);
        repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"tmp"}]));
        if refill {
            repo.write("a", &contents);
            repo.ok(&["record"]);
            if resolve {
                resolve_other(&repo, || {});
                fs::remove_file(repo.path("tmp")).expect("remove original");
                repo.ok(&["record"]);
            }
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"z"}]));
            repo.ok(&["land", &pending]);
            assert!(repo.ok(&["land"]).contains("conflicts in a"));
        } else {
            resolve_other(&repo, || {});
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"tmp","to":"a"}]));
            repo.ok(&["land"]);
            assert!(repo.ok(&["land", &pending]).contains("Landed"));
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read("a"), "first\nshared\nedited\n");
        }
    }

    for round_trip in [false, true] {
        let repo = setup();
        let pending = repo.change();
        repo.write("a", "first\nshared\nedited\n");
        repo.ok(&["new", "--on", "main"]);
        let draft = repo.change();
        fs::remove_file(repo.path("b")).expect("remove unrelated file");
        repo.ok(&["record"]);
        repo.write("b", "new\n");
        repo.ok(&["record"]);
        let rename = serde_json::json!([{"op":"rename","from":"a","to":"z"}]);
        repo.apply_operations(rename.clone());
        if round_trip {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"z","to":"a"}]));
        }
        repo.ok(&["new", "--on", "main"]);
        if round_trip {
            repo.write("other", "unrelated\n");
        } else {
            repo.apply_operations(rename.clone());
        }
        repo.ok(&["land"]);
        repo.ok(&["edit", &draft]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        assert!(!repo.ok(&["show", "--operations"]).contains("rename"));
        repo.ok(&["land"]);
        if round_trip {
            repo.apply_operations(rename);
            repo.ok(&["land"]);
        }
        assert!(repo.ok(&["land", &pending]).contains("Landed"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("z"), "first\nshared\nedited\n");
        assert_eq!(repo.read("b"), "new\n");
    }

    for restore in [
        Restore::Original,
        Restore::Rebased,
        Restore::Edited { conflict: None },
        Restore::Edited {
            conflict: Some("other"),
        },
        Restore::Edited {
            conflict: Some("a"),
        },
        Restore::Renamed("tmp", None),
        Restore::Renamed("tmp", Some("other")),
        Restore::Renamed("b", Some("other")),
        Restore::EditedAfterRename { from_peer: false },
        Restore::EditedAfterRename { from_peer: true },
        Restore::EditedAfterResolution { absorbed: false },
        Restore::EditedAfterResolution { absorbed: true },
        Restore::EditedAfterRefill,
        Restore::EditedAfterSwap { absorbed: false },
        Restore::EditedAfterSwap { absorbed: true },
        Restore::RenameThenOverwrite,
        Restore::OverwriteThenRename,
        Restore::CopyBeforeDelete { landed: false },
        Restore::CopyBeforeDelete { landed: true },
        Restore::RenameSavedCopy { edit: false },
        Restore::RenameSavedCopy { edit: true },
        Restore::TrimCopy,
        Restore::RenameCopy,
        Restore::RenameAndWrite,
        Restore::OverwriteBeforeDelete { separate: true },
        Restore::OverwriteBeforeDelete { separate: false },
        Restore::DeleteTemporary { resolve: false },
        Restore::DeleteTemporary { resolve: true },
        Restore::DeleteRefilled,
        Restore::RenameAfter { edit_first: false },
        Restore::RenameAfter { edit_first: true },
        Restore::RenameBefore { partial: false },
        Restore::RenameBefore { partial: true },
        Restore::MoveIntoVacancy,
        Restore::RefillSource,
        Restore::Split,
    ] {
        let repo = setup();
        if matches!(restore, Restore::MoveIntoVacancy) {
            repo.write("b", "top\nfirst\nshared\nend\nfooter\n");
            repo.ok(&["land"]);
        }
        if matches!(restore, Restore::EditedAfterSwap { .. }) {
            repo.write("z", &contents);
            repo.ok(&["land"]);
        }
        let split = matches!(restore, Restore::Split);
        if split || matches!(restore, Restore::EditedAfterRename { from_peer: true }) {
            repo.ok(&["target", "new", "peer", "--from", "main"]);
        }
        let mut pending = repo.change();
        let rebase = matches!(
            restore,
            Restore::Rebased
                | Restore::EditedAfterRename { .. }
                | Restore::EditedAfterResolution { .. }
                | Restore::EditedAfterRefill
                | Restore::EditedAfterSwap { .. }
        );
        if !rebase {
            repo.write("a", "first\nshared\nedited\n");
        }
        repo.ok(&["new", "--on", "main"]);
        let draft = repo.change();
        let rename = |from: &str| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":"z"}]));
        };
        if matches!(
            restore,
            Restore::RenameThenOverwrite | Restore::OverwriteBeforeDelete { .. }
        ) {
            rename("b");
            if let Restore::OverwriteBeforeDelete { separate } = restore {
                repo.write("z", &contents);
                if separate {
                    repo.ok(&["record"]);
                }
            }
        } else if let Restore::CopyBeforeDelete { landed } = restore {
            repo.write("z", &contents);
            repo.ok(&[if landed { "land" } else { "record" }]);
        } else if let Restore::RenameSavedCopy { edit } = restore {
            repo.write("tmp", &contents);
            repo.ok(&["record"]);
            if edit {
                repo.write("a", "changed\nshared\nend\n");
                repo.ok(&["record"]);
            }
            fs::rename(repo.path("tmp"), repo.path("z")).expect("rename saved copy");
            if edit {
                repo.ok(&["record"]);
            }
        }
        let path = if matches!(
            restore,
            Restore::DeleteTemporary { .. } | Restore::DeleteRefilled
        ) {
            repo.write("z", &contents);
            repo.ok(&["record"]);
            let mut steps = vec![serde_json::json!({"op":"rename","from":"a","to":"tmp"})];
            if matches!(restore, Restore::DeleteRefilled) {
                steps.push(serde_json::json!({"op":"rename","from":"b","to":"a"}));
            }
            repo.apply_operations(steps.into());
            if matches!(restore, Restore::DeleteTemporary { resolve: true }) {
                resolve_other(&repo, || {});
            } else {
                repo.write("tmp", "changed\n");
                repo.ok(&["record"]);
            }
            "tmp"
        } else if matches!(
            restore,
            Restore::Split
                | Restore::RenameBefore { .. }
                | Restore::MoveIntoVacancy
                | Restore::RefillSource
        ) {
            rename("a");
            if matches!(restore, Restore::RefillSource) {
                repo.write("a", "first\nshared\nend\n");
                repo.ok(&["record"]);
            }
            "z"
        } else {
            "a"
        };
        fs::remove_file(repo.path(path)).expect("remove original");
        repo.ok(&[if split { "land" } else { "record" }]);
        match restore {
            Restore::RenameCopy | Restore::RenameAndWrite => {
                repo.write("tmp", "temporary\n");
                repo.ok(&["record"]);
                let mut operations = Vec::new();
                if matches!(restore, Restore::RenameCopy) {
                    rename("tmp");
                } else {
                    operations.push(serde_json::json!({"op":"rename","from":"tmp","to":"z"}));
                }
                operations.push(serde_json::json!({"op":"replace","path":"z","range":{"start":1,"count":1},"text":contents}));
                repo.apply_operations(operations.into());
            }
            Restore::TrimCopy => {
                repo.write("z", &format!("temporary\n{contents}"));
                repo.ok(&["record"]);
                repo.write("z", &contents);
                repo.ok(&["record"]);
            }
            Restore::RenameThenOverwrite => repo.write("z", &contents),
            Restore::OverwriteThenRename => {
                repo.write("b", &contents);
                repo.ok(&["record"]);
                rename("b");
            }
            Restore::Renamed(..)
            | Restore::RenameSavedCopy { .. }
            | Restore::CopyBeforeDelete { .. }
            | Restore::OverwriteBeforeDelete { .. }
            | Restore::DeleteTemporary { .. } => {}
            Restore::DeleteRefilled => {
                repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"c"}]));
            }
            Restore::MoveIntoVacancy => repo.apply_operations(serde_json::json!([
                {"op":"move","from":"b","to":"z","range":{"start":2,"count":3},"before":1}
            ])),
            Restore::RefillSource => repo.write("note", "independent\n"),
            _ => {
                if matches!(restore, Restore::RenameBefore { partial: true }) {
                    repo.write(path, "partial\nshared\nend\n");
                    repo.ok(&["record"]);
                }
                repo.write(path, "first\nshared\nend\n");
                repo.ok(&["record"]);
            }
        }
        match restore {
            Restore::Original | Restore::Rebased => {
                repo.write("b", "independent\n");
                if rebase {
                    repo.ok(&["new", "--on", "main"]);
                    repo.write("a", "head\nshared\nend\n");
                    repo.ok(&["land"]);
                    pending = repo.change();
                    repo.write("a", "head\nshared\nedited\n");
                    repo.ok(&["edit", &draft]);
                    assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
                }
                repo.ok(&["land"]);
                assert!(repo.ok(&["land", &pending]).contains("Landed"));
                repo.ok(&["new", "--on", "main"]);
                let first = if rebase { "head" } else { "first" };
                assert_eq!(repo.read("a"), format!("{first}\nshared\nedited\n"));
                assert_eq!(repo.read("b"), "independent\n");
                continue;
            }
            Restore::EditedAfterRename { .. }
            | Restore::EditedAfterResolution { .. }
            | Restore::EditedAfterRefill
            | Restore::EditedAfterSwap { .. } => {
                repo.write("note", "independent\n");
                let peer = matches!(restore, Restore::EditedAfterRename { from_peer: true });
                let target = if peer { "peer" } else { "main" };
                repo.ok(&["new", "--on", target]);
                if let Restore::EditedAfterSwap { absorbed } = restore {
                    let steps = serde_json::json!([
                        {"op":"rename","from":"a","to":"tmp"},
                        {"op":"rename","from":"z","to":"a"},
                        {"op":"rename","from":"tmp","to":"z"},
                        {"op":"rename","from":"b","to":"t"}
                    ]);
                    let other = repo.change();
                    if absorbed {
                        repo.apply_operations(steps.clone());
                        repo.write("another", "extra\n");
                        repo.ok(&["new", "--on", target]);
                    }
                    repo.apply_operations(steps);
                    repo.ok(&["land"]);
                    if absorbed {
                        repo.ok(&["edit", &other]);
                        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
                        repo.ok(&["land"]);
                    }
                } else {
                    rename("a");
                    if matches!(restore, Restore::EditedAfterRefill) {
                        let other = repo.change();
                        repo.write("z", "head\nshared\nend\n");
                        repo.write("other", "mine\n");
                        repo.ok(&["new", "--on", target]);
                        rename("a");
                        rename_file(&repo, "b", "a");
                        repo.write("other", "target\n");
                        repo.ok(&["land"]);
                        repo.ok(&["edit", &other]);
                        let result = repo.ok(&["pull"]);
                        assert!(result.contains("Conflicts: a, other, z"), "{result}");
                        repo.write("a", "second\nshared\nend\n");
                        repo.write("other", "resolved\n");
                        repo.write("z", "head\nshared\nend\n");
                        repo.ok(&["resolve", "a", "other", "z"]);
                    } else if let Restore::EditedAfterResolution { absorbed } = restore {
                        if absorbed {
                            repo.write("z", "head\nshared\nend\n");
                        }
                        resolve_other(&repo, || {
                            if absorbed {
                                rename("a");
                            }
                        });
                    } else {
                        repo.ok(&["land", "--onto", target]);
                    }
                    if peer {
                        repo.ok(&["land", "--from", "peer", "--onto", "main"]);
                        repo.ok(&["new", "--on", "main"]);
                    }
                    repo.write("z", "head\nshared\nend\n");
                    repo.ok(&["land"]);
                }
                pending = repo.change();
                repo.write("z", &repo.read("z").replace("end", "edited"));
                repo.ok(&["edit", &draft]);
                assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
                repo.write("z", "replacement\nshared\nend\n");
                repo.ok(&["land"]);
                assert!(repo.ok(&["land", &pending]).contains("conflicts in z"));
                continue;
            }
            Restore::Edited { conflict } | Restore::Renamed(_, conflict) => {
                let source = if let Restore::Renamed(from, _) = restore {
                    from
                } else {
                    "a"
                };
                let peer = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
                peer.write("a", "first\nshared\nedited\n");
                repo.write(source, "replacement\nshared\nend\n");
                repo.ok(&["record"]);
                if source == "a" {
                    for (from, to) in [("b", "z"), ("z", "b")] {
                        repo.apply_operations(
                            serde_json::json!([{"op":"rename","from":from,"to":to}]),
                        );
                    }
                } else {
                    repo.apply_operations(
                        serde_json::json!([{"op":"rename","from":source,"to":"a"}]),
                    );
                }
                if conflict == Some("other") {
                    repo.write("other", "mine\n");
                }
                repo.ok(&["new", "--on", "main"]);
                repo.write(conflict.unwrap_or("other"), "target\nshared\nend\n");
                repo.ok(&["land"]);
                repo.ok(&["edit", &draft]);
                let result = repo.ok(&["pull"]);
                if let Some(path) = conflict {
                    assert!(result.contains(&format!("Conflicts: {path}")));
                    let mut plan: Vec<serde_json::Value> =
                        serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
                    assert_eq!(plan.len(), 1);
                    assert_eq!(plan[0]["path"], path);
                    plan[0]["replacement"] = "replacement\n".into();
                    let file = repo.config().join("choices");
                    fs::write(&file, serde_json::to_vec(&plan).expect("plan"))
                        .expect("write choices");
                    repo.ok(&["resolve", "--plan", file.to_str().expect("path")]);
                } else {
                    assert!(!result.contains("Conflicts:"));
                }
                repo.ok(&["land"]);
                assert!(
                    peer.ok(&["pull"]).contains("Conflicts: a"),
                    "{source} {conflict:?}"
                );
                assert_eq!(peer.read("a"), "replacement\nshared\nedited\n");
                assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
                continue;
            }
            Restore::RenameAfter { .. } => rename("a"),
            Restore::RenameBefore { .. }
            | Restore::RenameThenOverwrite
            | Restore::TrimCopy
            | Restore::RenameCopy
            | Restore::RenameAndWrite
            | Restore::OverwriteBeforeDelete { .. }
            | Restore::DeleteTemporary { .. }
            | Restore::DeleteRefilled
            | Restore::OverwriteThenRename
            | Restore::RenameSavedCopy { .. }
            | Restore::CopyBeforeDelete { .. }
            | Restore::MoveIntoVacancy
            | Restore::RefillSource => {}
            Restore::Split => {
                repo.ok(&["land"]);
                repo.ok(&["land", &pending, "--onto", "peer"]);
                assert!(
                    repo.ok(&["land", "--from", "peer", "--onto", "main"])
                        .contains("conflicts in a")
                );
                continue;
            }
        }
        let result = if matches!(
            restore,
            Restore::RenameAfter { edit_first: true }
                | Restore::RenameCopy
                | Restore::MoveIntoVacancy
                | Restore::RefillSource
        ) {
            repo.ok(&["land", &pending]);
            repo.ok(&["land"])
        } else {
            repo.ok(&["land"]);
            repo.ok(&["land", &pending])
        };
        assert!(result.contains("conflicts in a"));
    }

    let repo = setup();
    repo.ok(&["target", "new", "shared", "--from", "main"]);
    fs::remove_file(repo.path("a")).expect("remove original");
    repo.ok(&["land"]);
    repo.write("a", "first\nshared\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["new", "--on", "shared"]);
    repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"z"}]));
    repo.ok(&["land"]);
    repo.write("z", "first\nshared\nedited\n");
    assert!(
        repo.ok(&["land", "--onto", "main"])
            .contains("conflicts in z")
    );

    let repo = setup();
    repo.write("helper", "start\nold\nend\n");
    repo.write("other", "start\nline\nend\n");
    repo.write("x", "x\nshared\nend\n");
    repo.write("y", "y\nshared\nend\n");
    repo.ok(&["land"]);
    let pending = repo.change();
    repo.write("y", "y\nshared\nedited\n");
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"rename","from":"x","to":"tmp"},
        {"op":"rename","from":"y","to":"x"},
        {"op":"rename","from":"tmp","to":"y"}
    ]));
    repo.move_second_line("other", "dst", 1);
    fs::rename(repo.path("a"), repo.path("tmp")).expect("save a");
    fs::rename(repo.path("b"), repo.path("a")).expect("move b");
    fs::rename(repo.path("tmp"), repo.path("b")).expect("restore a");
    repo.write("helper", "start\nnew\nend\n");
    repo.ok(&["record"]);
    repo.move_second_line("helper", "new", 1);
    repo.write("x", "header\ny\nshared\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
    assert_eq!(repo.read("y"), "x\nshared\nend\n");

    for (identical, rewrite) in [(false, false), (true, false), (false, true)] {
        let repo = setup();
        if identical {
            repo.write("a", "second\nshared\nend\n");
            repo.write("note", "original\n");
            repo.ok(&["land"]);
        }
        let exchange = |target: &str| {
            if !identical {
                return swap(&repo, target);
            }
            repo.ok(&["new", "--on", target]);
            let mut steps = operations.clone();
            let text = if target == "side" {
                "original\n"
            } else {
                "swapped\n"
            };
            steps.as_array_mut().expect("swap").push(serde_json::json!({
                "op":"replace","path":"note","range":{"start":1,"count":1},"text":text
            }));
            repo.apply_operations(steps);
            repo.ok(&["land", "--onto", target]);
        };
        repo.ok(&["target", "new", "shared", "--from", "main"]);
        exchange("shared");
        repo.ok(&["new", "--on", "shared"]);
        let edit = repo.change();
        repo.write("a", "second\nshared\nedited\n");
        exchange("main");
        repo.ok(&["target", "new", "side", "--from", "main"]);
        exchange("side");
        if rewrite {
            repo.write("a", "second\nshared\nend\n");
            repo.write("b", "first\nshared\nend\n");
            repo.write("note", "edited\n");
            repo.ok(&["land", "--onto", "side"]);
        }
        for target in ["shared", "side"] {
            assert!(
                repo.ok(&["land", "--from", target, "--onto", "main"])
                    .contains("Landed")
            );
        }
        assert!(
            repo.ok(&["land", &edit, "--onto", "main"])
                .contains("conflicts in a")
        );
    }
    for (reswap, merged_side) in [(false, false), (true, false), (false, true), (true, true)] {
        let repo = setup();
        if merged_side {
            swap(&repo, "main");
            repo.ok(&["target", "new", "side", "--from", "main"]);
            repo.ok(&["new", "--on", "side"]);
            repo.write("side", "side\n");
            repo.ok(&["land", "--onto", "side"]);
            swap(&repo, "main");
            repo.ok(&["land", "--from", "side", "--onto", "main"]);
            repo.ok(&["new", "--on", "main"]);
        }
        let pending = repo.change();
        repo.write("a", "first\nshared\nedited\n");
        let from = if merged_side {
            "side"
        } else {
            swap(&repo, "main");
            "main"
        };
        repo.ok(&["target", "new", "feature", "--from", from]);
        swap(&repo, "feature");
        if merged_side {
            repo.write("extra", "extra\n");
            repo.ok(&["land", "--onto", "feature"]);
        } else {
            swap(&repo, "main");
            swap(&repo, "main");
        }
        repo.ok(&["land", "--from", "feature", "--onto", "main"]);
        if reswap {
            swap(&repo, "main");
        }
        let result = repo.ok(&["land", &pending]);
        assert_eq!(result.contains("conflicts in a"), reswap);
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(
            repo.read("a"),
            if reswap {
                "second\nshared\nend\n"
            } else {
                "first\nshared\nedited\n"
            }
        );
    }
    for undo in [false, true] {
        let repo = setup();
        repo.ok(&["target", "new", "other", "--from", "main"]);
        repo.ok(&["new", "--on", "other"]);
        repo.write("note", "other\n");
        repo.ok(&["land", "--onto", "other"]);
        swap(&repo, "main");
        repo.ok(&["target", "new", "feature", "--from", "other"]);
        swap(&repo, "feature");
        repo.ok(&["land", "--from", "main", "--onto", "feature"]);
        if undo {
            swap(&repo, "feature");
        }
        repo.ok(&["land", "--from", "other", "--onto", "main"]);
        repo.ok(&["new", "--on", "main"]);
        let edit = repo.change();
        repo.write("a", "second\nshared\nedited\n");
        repo.ok(&["land", "--from", "feature", "--onto", "main"]);
        assert_eq!(repo.ok(&["land", &edit]).contains("conflicts in a"), undo);
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(
            repo.read("a"),
            if undo {
                "first\nshared\nend\n"
            } else {
                "second\nshared\nedited\n"
            }
        );
    }
    let repo = setup();
    repo.ok(&["target", "new", "side", "--from", "main"]);
    repo.ok(&["new", "--on", "side"]);
    repo.apply_operations(operations.clone());
    repo.ok(&["land", "--onto", "side"]);
    repo.ok(&["target", "new", "other", "--from", "main"]);
    repo.ok(&["new", "--on", "other"]);
    repo.write("note", "other\n");
    repo.ok(&["land", "--onto", "other"]);
    for target in ["side", "other"] {
        repo.ok(&["land", "--from", target, "--onto", "main"]);
    }
    repo.ok(&["new", "--on", "main"]);
    let pending = repo.change();
    repo.write("a", "second\nshared\nedited\n");
    repo.ok(&["target", "new", "feature", "--from", "other"]);
    repo.ok(&["land", "--from", "side", "--onto", "feature"]);
    repo.ok(&["new", "--on", "feature"]);
    repo.apply_operations(operations.clone());
    repo.ok(&["land", "--onto", "feature"]);
    repo.ok(&["land", "--from", "feature", "--onto", "main"]);
    assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("a"), "first\nshared\nend\n");
    for (swap_first, peer, undo_on_main) in [
        (true, None, false),
        (false, None, false),
        (true, Some("feature"), false),
        (true, Some("feature"), true),
        (false, Some("feature"), false),
        (true, Some("side"), false),
    ] {
        let repo = setup();
        let swap = repo.change();
        if peer.is_some() {
            repo.write("main-note", "main\n");
        }
        repo.apply_operations(operations.clone());
        repo.ok(&["new", "--on", "main"]);
        let edit = repo.change();
        repo.write("a", "first\nshared\nedited\n");
        repo.ok(&["new", "--on", "main"]);
        let [first, second] = if swap_first {
            [swap, edit]
        } else {
            [edit, swap]
        };
        if let Some(target) = peer {
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            if target != "feature" {
                repo.ok(&["target", "new", target, "--from", "feature"]);
            }
            repo.ok(&["new", "--on", target]);
            repo.write("feature-note", "feature\n");
            repo.apply_operations(operations.clone());
            repo.ok(&["land", "--onto", target]);
            if target != "feature" {
                repo.ok(&["land", "--from", target, "--onto", "feature"]);
            }
            repo.ok(&["new", "--on", "main"]);
        }
        repo.ok(&["land", &first]);
        if undo_on_main {
            repo.ok(&["new", "--on", "main"]);
            repo.apply_operations(operations.clone());
            repo.ok(&["land"]);
        }
        if peer.is_some() {
            let merged = repo.ok(&["land", "--from", "feature", "--onto", "main"]);
            if !swap_first {
                assert!(merged.contains("conflicts in a"));
                continue;
            }
            assert!(merged.contains("Landed"));
        }
        assert!(repo.ok(&["land", &second]).contains("conflicts in a"));
        repo.ok(&["new", "--on", "main"]);
        let expected = if swap_first {
            "second\nshared\nend\n"
        } else {
            "first\nshared\nedited\n"
        };
        assert_eq!(repo.read("a"), expected);
        if peer.is_some() {
            repo.ok(&["new", "--on", "feature"]);
            repo.write("a", "second\nshared\nupdated\n");
            repo.ok(&["land", "--onto", "feature"]);
            assert!(
                repo.ok(&["land", "--from", "feature", "--onto", "main"])
                    .contains("Landed")
            );
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read("a"), "second\nshared\nupdated\n");
        }
    }
}

#[test]
fn filling_a_renamed_path_cannot_redirect_an_edit() {
    let repo = Repo::new();
    repo.write("a", "first\nshared\nend\n");
    repo.write("b", "second\nshared\nend\nkeep\n");
    repo.ok(&["land"]);
    let rename = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"rename","from":"a","to":"c"},
        {"op":"move","from":"b","range":{"start":1,"count":3},"to":"a","before":1}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let edit = repo.change();
    repo.write("a", "first\nshared\nedited\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &rename, &edit])
            .contains("competing transfers at a")
    );
    repo.ok(&["land", &edit]);
    assert!(repo.ok(&["land", &rename]).contains("conflicts in a"));
}

#[test]
fn matching_renames_can_land_alongside_another_empty_file() {
    for text in ["", "edited\n"] {
        let repo = Repo::new();
        repo.write("a", "");
        repo.ok(&["land"]);
        let rename = |path| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"c"}]));
            repo.write(path, "");
        };
        let pending = repo.change();
        rename("note");
        if !text.is_empty() {
            repo.write("c", text);
            repo.ok(&["record"]);
        }
        repo.ok(&["new", "--on", "main"]);
        rename("other");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("Landed"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("c"), text);
        assert_eq!(repo.read("note"), "");
        assert_eq!(repo.read("other"), "");
    }
}

#[test]
fn matching_renames_can_distinguish_identical_files_saved_separately() {
    let pairs = [
        ("c", "z", Some("z")),
        ("a", "x", Some("x, z")),
        ("a", "z", None),
    ];
    for (via, (from, to, conflict)) in [None, Some("b"), Some("m")]
        .into_iter()
        .flat_map(|via| pairs.map(|p| (via, p)))
    {
        let repo = Repo::new();
        let edit = via == Some("m");
        repo.write("a", if edit { "original\n" } else { "same\n" });
        repo.write("c", "same\n");
        let b = if via == Some("b") {
            "different\n"
        } else {
            "same\n"
        };
        repo.write("b", b);
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "peer", "--from", "main"]);
        for (target, source, dest) in [("peer", from, to), ("main", "a", "z")] {
            repo.ok(&["new", "--on", target]);
            let rename = |old: &str, new: &str| {
                repo.apply_operations(serde_json::json!([{"op":"rename","from":old,"to":new}]));
            };
            rename("b", "t");
            if let Some(tmp) = via {
                rename(source, tmp);
                if edit && source == "a" {
                    repo.write(tmp, "same\n");
                    repo.ok(&["record"]);
                }
                rename(tmp, dest);
            } else {
                rename(source, dest);
            }
            if !edit && conflict.is_none() && target == "peer" {
                repo.write("z", "edited\n");
            }
            repo.ok(&["land", "--onto", target]);
        }
        let result = repo.ok(&["land", "--from", "peer", "--onto", "main"]);
        if let Some(paths) = conflict {
            assert!(
                result.contains(&format!("conflicts in {paths}")),
                "{result}"
            );
        } else {
            assert!(result.contains("Landed"), "{result}");
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read("z"), if edit { "same\n" } else { "edited\n" });
            assert_eq!(repo.read("t"), b);
        }
    }
}

#[test]
fn a_deleted_rename_destination_can_receive_another_file() {
    let repo = Repo::new();
    repo.write("a", "first\nshared\nend\n");
    repo.write("b", "second\nshared\nend\n");
    repo.ok(&["land"]);
    let pending = repo.change();
    let rename = |from: &str| {
        repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":"c"}]));
    };
    rename("b");
    repo.ok(&["new", "--on", "main"]);
    rename("a");
    repo.ok(&["land"]);
    let stale = repo.change();
    repo.write("c", "first\nshared\nupdated\n");
    repo.ok(&["new", "--on", "main"]);
    fs::remove_file(repo.path("c")).expect("remove first file");
    repo.write("b", "edited\nshared\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &pending]).contains("Landed"));
    repo.ok(&["new", "--on", "main"]);
    assert!(repo.ok(&["land", &stale]).contains("conflicts in c"));
    assert_eq!(repo.read("c"), "edited\nshared\nend\n");
}

#[test]
fn a_new_file_cannot_inherit_an_edit_to_the_previous_occupant() {
    for (vacate, replacement, manual) in [
        (false, "c", false),
        (true, "c", false),
        (true, "b", false),
        (true, "b", true),
        (true, "c", true),
    ] {
        let repo = Repo::new();
        repo.write("b", "first\nshared\nend\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("b", "first\nshared\nupdated\n");
        repo.ok(&["new", "--on", "main"]);
        if vacate {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"b","to":"c"}]));
            repo.ok(&["land"]);
            let original = if manual && replacement == "b" {
                repo.write("b", &repo.read("c"));
                repo.apply_operations(serde_json::json!([{"op":"rename","from":"c","to":"d"}]));
                repo.ok(&["land"]);
                "d"
            } else {
                "c"
            };
            fs::remove_file(repo.path(original)).expect("delete the renamed file");
            repo.ok(&["land"]);
        }
        repo.write(replacement, "second\nshared\nend\n");
        if replacement == "c" {
            repo.ok(&["land"]);
            if !vacate {
                fs::remove_file(repo.path("b")).expect("vacate the destination");
            }
            if manual {
                fs::rename(repo.path("c"), repo.path("b")).expect("return by hand");
            } else {
                repo.apply_operations(serde_json::json!([{"op":"rename","from":"c","to":"b"}]));
            }
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &edit]).contains("conflicts in b"));
        assert_eq!(repo.read("b"), "second\nshared\nend\n");
    }
}

#[test]
fn an_edit_follows_a_rename_after_a_manual_return() {
    let repo = Repo::new();
    repo.write("a", "first\nend\n");
    repo.ok(&["land"]);
    let edit = repo.change();
    repo.write("a", "first\nupdated\n");
    repo.ok(&["new", "--on", "main"]);
    for to in ["temporary", "final"] {
        repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":to}]));
        repo.ok(&["land"]);
        if to == "temporary" {
            fs::rename(repo.path(to), repo.path("a")).expect("return by hand");
            repo.ok(&["land"]);
        }
    }
    assert!(repo.ok(&["land", &edit]).contains("on main #5"));
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("final"), "first\nupdated\n");
}

#[test]
fn pulling_an_unrelated_change_keeps_the_middle_of_a_rename_chain() {
    for replace in [false, true] {
        let repo = Repo::new();
        for path in ["a", "b", "c"] {
            repo.write(path, "same\n");
        }
        repo.ok(&["land"]);
        let chain = repo.change();
        if replace {
            rename_file(&repo, "c", "d");
            fs::remove_file(repo.path("b")).expect("vacate b");
            repo.ok(&["record"]);
            rename_file(&repo, "a", "b");
        } else {
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"c","to":"d"},
                {"op":"rename","from":"b","to":"c"},
                {"op":"rename","from":"a","to":"b"}
            ]));
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("other", "unrelated\n");
        repo.ok(&["land"]);
        repo.ok(&["edit", &chain]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        repo.ok(&["new", "--on", "main"]);
        fs::remove_file(repo.path("b")).expect("delete middle source");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &chain]).contains("conflicts in b"));
        assert_eq!(repo.read("a"), "same\n");
    }
}

#[test]
fn editing_a_file_renamed_after_a_pull_still_checks_the_source() {
    for (resolve, delete) in [(false, true), (true, true), (true, false)] {
        let repo = Repo::new();
        repo.write("a", "original\n");
        repo.write("other", "base\n");
        repo.ok(&["land"]);
        let draft = repo.change();
        repo.write("other", "draft\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write(if resolve { "other" } else { "unrelated" }, "target\n");
        repo.ok(&["land"]);
        repo.ok(&["edit", &draft]);
        let pull = repo.ok(&["pull"]);
        assert_eq!(pull.contains("Conflicts: other"), resolve, "{pull}");
        if resolve {
            repo.write("other", "resolved\n");
            repo.ok(&["resolve", "other"]);
        }
        rename_file(&repo, "a", "x");
        if resolve {
            repo.write("x", "target\n");
            repo.ok(&["record"]);
        }
        repo.write("x", "edited\n");
        repo.ok(&["new", "--on", "main"]);
        if delete {
            fs::remove_file(repo.path("a")).expect("delete source");
        } else {
            rename_file(&repo, "a", "x");
        }
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &draft]);
        if delete {
            assert!(result.contains("conflicts in x"), "{result}");
        } else {
            assert!(result.contains("Landed"), "{result}");
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read("x"), "edited\n");
        }
    }
}

#[test]
fn combining_a_rename_through_a_temporary_path_checks_both_ends() {
    let repo = Repo::new();
    for path in ["a", "b"] {
        repo.write(path, "same\n");
    }
    repo.write("existing", "different\n");
    repo.ok(&["land"]);
    let staged = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"rename","from":"a","to":"tmp"},
        {"op":"rename","from":"tmp","to":"dst"}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let deletion = repo.change();
    fs::remove_file(repo.path("a")).expect("delete source");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &staged, &deletion])
            .contains("competing transfer and deletion")
    );
    for (paths, rename_twin) in [
        (&["dst"][..], false),
        (&["dst"][..], true),
        (&["existing", "dst"], false),
        (&["tmp", "dst"], false),
        (&["tmp", "middle", "dst"], false),
    ] {
        let copied = repo.change();
        repo.write(paths[0], &repo.read("a"));
        repo.ok(&["record"]);
        for pair in paths.windows(2) {
            rename_file(&repo, pair[0], pair[1]);
        }
        if rename_twin {
            rename_file(&repo, "b", "other");
        }
        repo.ok(&["new", "--on", "main"]);
        assert!(
            repo.fails(&["combine", &copied, &deletion])
                .contains("without losing intermediate edits")
        );
        assert_eq!(repo.read("a"), "same\n");
        assert!(!repo.path("dst").exists());
    }
    let manual = repo.change();
    repo.write("dst", "same\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &staged, &manual])
            .contains("competing transfers at dst")
    );
    let rotation = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"rename","from":"b","to":"dst"},
        {"op":"rename","from":"a","to":"b"}
    ]));
    repo.ok(&["new", "--on", "main"]);
    for path in ["b", "a"] {
        let direct = repo.change();
        repo.apply_operations(serde_json::json!([{"op":"rename","from":path,"to":"dst"}]));
        repo.ok(&["new", "--on", "main"]);
        let combine = ["combine", &staged, &direct];
        if path == "b" {
            assert!(repo.fails(&combine).contains("competing transfers"));
            assert!(
                repo.fails(&["combine", &rotation, &direct])
                    .contains("competing transfers")
            );
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            repo.ok(&["land", &direct, "--onto", "feature"]);
            assert!(
                repo.ok(&["land", &rotation, "--onto", "feature"])
                    .contains("conflicts in b")
            );
            assert!(
                repo.ok(&["land", &staged, "--onto", "feature"])
                    .contains("conflicts in dst")
            );
            assert_eq!(repo.read("a"), "same\n");
        } else {
            repo.ok(&combine);
            assert_eq!(repo.read("dst"), "same\n");
        }
        assert_eq!(repo.read("b"), "same\n");
    }
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([{"op":"rename","from":"a","to":"other"}]));
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &staged]).contains("conflicts in dst"));
    assert!(repo.ok(&["land", &rotation]).contains("conflicts in a"));
    assert_eq!(repo.read("other"), "same\n");
}

#[test]
fn inserting_beside_a_move_keeps_the_line_in_the_source_in_either_order() {
    for move_first in [false, true] {
        let repo = Repo::new();
        repo.write("a", "header\nmoved\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.move_second_line("a", "b", 1);
        repo.ok(&["new", "--on", "main"]);
        let appender = repo.change();
        repo.write("a", "header\nmoved\nadded\n");
        let order = if move_first {
            [mover, appender]
        } else {
            [appender, mover]
        };
        for change in order {
            repo.ok(&["land", &change]);
        }
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("a"), "header\nadded\n");
        assert_eq!(repo.read("b"), "moved\n");
    }
}

#[test]
fn merging_another_file_cannot_restore_deleted_lines_via_a_move() {
    let repo = Repo::new();
    repo.write("parser", "header\nbody\nfooter\n");
    repo.write("notes", "one\ntwo\nthree\n");
    repo.ok(&["land"]);
    let first = repo.change();
    repo.write("parser", "header\nfooter\n");
    repo.write("notes", "ONE\ntwo\nthree\n");
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"parser","range":{"start":2,"count":1},"to":"syntax","before":1},
        {"op":"replace","path":"notes","range":{"start":3,"count":1},"text":"three!\n"},
        {"op":"replace","path":"notes","range":{"start":3,"count":1},"text":"THREE\n"}
    ]));
    repo.ok(&["land", &first]);
    assert!(repo.ok(&["land"]).contains("conflicts in syntax"));
    repo.ok(&["pull"]);
    assert_eq!(repo.read("notes"), "ONE\ntwo\nTHREE\n");
    assert!(
        repo.fails(&["land"])
            .contains("unresolved conflicts in syntax")
    );
}

#[test]
fn a_move_waiting_for_checks_still_conflicts_with_a_later_deletion() {
    let repo = Repo::new();
    repo.write("src", "one\ntwo\nthree\nfour\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.move_second_line("src", "dst", 1);
    repo.require_tests();
    for src in [
        "one\nTWO\nthree\nfour\n",
        "one\nTWO\nfour\n",
        "one\nthree\nTWO\nfour\n",
    ] {
        repo.ok(&["new", "--on", "main"]);
        repo.write("src", src);
        repo.ok(&["annotate", "@", "ci.test", "--pass"]);
        repo.ok(&["land"]);
        repo.ok(&["edit", &mover]);
        assert!(repo.ok(&["land"]).contains("waits for ci.test"));
        assert_eq!(repo.read("dst"), "TWO\n");
    }
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "one\nthree\nfour\n");
    repo.ok(&["annotate", "@", "ci.test", "--pass"]);
    assert!(repo.ok(&["land"]).contains("on main #5"));
    assert!(repo.ok(&["land", &mover]).contains("conflicts in dst"));
}

#[test]
fn a_move_follows_both_renames_and_still_disputes_a_deletion() {
    for obsolete in ["", "obsolete\n"] {
        let repo = Repo::new();
        repo.write("src", "one\ntwo\nnext\nthree\n");
        repo.write("dst", &format!("start\n{obsolete}two\nnext\nexisting\n"));
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.write("dst", "start\nexisting\n");
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":2,"count":2},"to":"dst","before":2}
        ]));
        repo.ok(&["new", "--on", "main"]);
        repo.apply_operations(serde_json::json!([
            {"op":"rename","from":"src","to":"source"},
            {"op":"rename","from":"dst","to":"destination"}
        ]));
        repo.ok(&["land"]);
        repo.ok(&["edit", &mover]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts"));
        assert_eq!(repo.read("source"), "one\nthree\n");
        assert_eq!(repo.read("destination"), "start\ntwo\nnext\nexisting\n");
        repo.ok(&["new", "--on", "main"]);
        if obsolete.is_empty() {
            let competing = repo.change();
            repo.write("destination", "two\ntwo\nstart\nnext\nexisting\n");
            repo.ok(&["new", "--on", "main"]);
            assert!(
                repo.fails(&["combine", &mover, &competing])
                    .contains("competing move and insertion at destination")
            );
        }
        repo.write("source", "one\nthree\n");
        repo.write("destination", "start\ntwo\nnext\nexisting\n");
        repo.ok(&["land"]);
        assert!(
            repo.ok(&["land", &mover])
                .contains("conflicts in destination")
        );
    }
}

#[test]
fn a_move_follows_a_rename_even_when_its_source_tree_is_unchanged() {
    let repo = Repo::new();
    repo.write("lib/src", "start\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.write("lib/src", "start\ncall();\nend\n");
    repo.move_second_line("lib/src", "dst", 1);
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"rename","from":"lib/src","to":"lib/renamed"}
    ]));
    repo.ok(&["land"]);
    repo.ok(&["edit", &mover]);
    assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
    repo.ok(&["new", "--on", "main"]);
    repo.write("lib/renamed", "start\ncall();\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &mover]);
    assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
    repo.ok(&["new", "--on", "main"]);
    repo.write("lib/renamed", "start\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &mover]).contains("conflicts in dst"));
}

#[test]
fn a_rebased_move_keeps_the_original_location_of_the_moved_line() {
    for (call, duplicate) in [("    call();\n", ""), ("call();\n", "call();\n")] {
        let repo = Repo::new();
        repo.write("src", &format!("init\nsetup\nstart\n{call}end\n"));
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.write("src", "init\nsetup\nstart\ncall();\nend\n");
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":4,"count":1},"to":"dst","before":1}
        ]));
        let copy = format!("init\nsetup\nstart\n{duplicate}end\n");
        for prefix in ["init\nsetup\n", ""] {
            repo.ok(&["new", "--on", "main"]);
            repo.write("src", &format!("{prefix}start\n{call}end\n{copy}"));
            repo.ok(&["land"]);
            repo.ok(&["edit", &mover]);
            assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
            assert_eq!(repo.read("src"), format!("{prefix}start\nend\n{copy}"));
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("src", &format!("start\nend\n{copy}"));
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in dst"));
    }
}

#[test]
fn a_reordered_helper_or_an_extra_copy_cannot_hide_a_deletion_at_the_source() {
    for (base, draft, before, merged) in [
        (
            "helper\nobsolete\ncall\nend\n",
            "helper\nend\nextra\ncall\nend\n",
            2,
            "helper\ncall\nend\nextra\ncall\nend\n",
        ),
        (
            "helper\ncall\nend\na\nb\nc\nd\n",
            "a\nb\nc\nd\nhelper\nend\n",
            6,
            "a\nb\nc\nd\nhelper\ncall\nend\n",
        ),
    ] {
        let repo = Repo::new();
        repo.write("src", "start\ncall\nend\n");
        repo.write("dst", base);
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.write("dst", draft);
        repo.write("notes", "move call into helper\n");
        repo.move_second_line("src", "dst", before);
        repo.ok(&["new", "--on", "main"]);
        repo.write("src", "start\nend\n");
        repo.write("dst", merged);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in dst"));
    }
}

#[test]
fn carrying_an_edit_does_not_clear_a_competing_deletion() {
    let repo = Repo::new();
    for path in ["a", "b", "dst"] {
        repo.write(path, "start\ncall(1)\nend\n");
    }
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.write("dst", "");
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":1,"count":3},"to":"dst","before":1}
    ]));
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "start\ncall(2)\nend\n");
    repo.write("b", "");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &mover]).contains("conflicts in a"));
}

#[test]
fn extracting_a_nested_block_can_hide_a_competing_move() {
    let block = "    if ready {\n        setup\n        call\n        finish\n    }\n";
    let original = format!("helper\n{block}other\n    begin\n    end\n");
    for (header, destination, preceding, compact, intro) in [
        ("helper", "dst", false, false, ""),
        ("helper", "dst", true, false, ""),
        ("pub helper", "dst", false, false, ""),
        ("pub helper", "dst", true, false, ""),
        ("pub(crate) helper", "dst", true, false, "intro\n"),
        ("pub(crate) helper", "tmp", false, true, ""),
        ("helper", "tmp", false, false, ""),
        ("nested", "tmp", false, false, ""),
        ("sibling", "tmp", false, false, ""),
        ("helper", "tmp", true, false, ""),
    ] {
        let original = if header == "sibling" {
            original.replace("if ready", "if check(orig)")
        } else {
            original.clone()
        };
        let repo = Repo::new();
        repo.write("a", "a\n        new\n");
        repo.write("b", "b\n    old\n");
        repo.write("dst", &original);
        repo.write("tmp", "staging\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.write("dst", &original.replace("        call\n", ""));
        repo.move_second_line("a", "dst", 4);
        repo.ok(&["new", "--on", "main"]);
        repo.move_second_line("b", destination, if destination == "tmp" { 2 } else { 9 });
        repo.ok(&["land"]);
        if destination == "tmp" {
            fs::remove_file(repo.path("tmp")).expect("remove staging file");
        }
        let current = if header == "sibling" {
            original.replace("check(orig)", "check(new)")
        } else {
            original.replace("helper", header)
        };
        let interim = if header == "sibling" {
            let legacy = block.replace("if ready", "if check(legacy)");
            format!(
                "helper\n{legacy}    if check(orig) {{\n        edited\n    }}\nother\n    begin\n    end\n"
            )
        } else if header == "nested" {
            let inner = block.replace("    ", "        ");
            current.replace(block, &format!("    edited\n    legacy\n{inner}"))
        } else if preceding {
            let extracted = block.replace("finish", "old_finish");
            format!(
                "legacy\n{extracted}{}",
                current.replace(block, "    edited\n")
            )
        } else {
            current.replace(block, &format!("    edited\nlegacy\n{block}"))
        };
        let mut interim = interim.replace("pub(crate)", "pub");
        if compact {
            interim = interim.replace("other\n    begin\n    end\n", "other\n");
        }
        repo.write("dst", &interim);
        repo.ok(&["land"]);
        repo.write("dst", &format!("{intro}{current}"));
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
    }
}

#[test]
fn editing_or_reordering_a_landed_move_cannot_hide_a_second_move() {
    let helper = "helper\n";
    let public = "pub helper\n";
    let other = "unrelated\n1\n2\n3\n4\n";
    let decoy = "decoy\ncall\n";
    let repeated = "call\nend\n";
    let copied = "decoy\nold\nother\ncall\n";
    let both = format!("{other}{decoy}");
    let wrapped = "helper\nif\nold\nend\n";
    let setup = "helper\nif\nold\nend\nsetup\n";
    let inside = "helper\nif\nold\nsetup\nend\n";
    let restored = "helper\nsetup\n";
    let prefix = "helper\nprep\nsetup\n";
    let split = "helper\nsetup\nprep\nother\n";
    let extracted = "helper\nsetup\nprep\nother\nbefore\n";
    let copied_prefix = "helper\nold\nmore\nprep\nsetup\n";
    let replaced = ("new", "old", "", "");
    let edited = ("call", "old", "", "");
    let same = ("call", "call", "", "");
    for ((ours, theirs, extra, tail), pending_dst, suffix, final_prefix, dst) in [
        (edited, helper, "", helper, "dst"),
        (("new", "call", "", ""), helper, "", helper, "dst"),
        (edited, helper, "call\n", wrapped, "dst"),
        (replaced, helper, "call\n", wrapped, "dst"),
        (edited, helper, "setup\ncall\n", setup, "dst"),
        (replaced, helper, "setup\ncall\n", setup, "dst"),
        (replaced, helper, "setup\ncall\n", inside, "dst"),
        (replaced, helper, "setup\ncall\n", restored, "dst"),
        (
            replaced,
            prefix,
            "prep\nsetup\ncall\n",
            copied_prefix,
            "dst",
        ),
        (
            ("call", "old", "note\n", ""),
            prefix,
            "prep\nsetup\ncall\n",
            copied_prefix,
            "dst",
        ),
        (
            ("call", "old", copied, copied),
            helper,
            "other\ncall\n",
            helper,
            "dst",
        ),
        (edited, helper, other, &format!("{other}{helper}"), "dst"),
        (edited, helper, other, &format!("{helper}{other}"), "dst"),
        (
            edited,
            helper,
            other,
            &format!("{helper}setup\n{other}"),
            "dst",
        ),
        (same, helper, decoy, &format!("{decoy}{helper}"), "dst"),
        (
            same,
            helper,
            &both,
            &format!("{decoy}{other}{helper}"),
            "dst",
        ),
        (edited, public, other, &format!("{other}{public}"), "dst"),
        (
            same,
            public,
            &both,
            &format!("pub {decoy}{other}{public}"),
            "dst",
        ),
        (edited, helper, "", helper, "renamed"),
        (edited, helper, "", helper, "tmp"),
        (edited, helper, "", helper, "manual"),
        (edited, helper, "", "helper\nflush\n", "overwrite"),
        (replaced, helper, "note\n", "header\nhelper\n", "scratch"),
        (replaced, public, "", "header\npub helper\n", "staged"),
        (replaced, public, "", "header\npub helper\n", "rotate"),
        (
            replaced,
            public,
            "",
            "header\npub helper\n",
            "rotate-edited",
        ),
        (replaced, public, "", "header\npub helper\n", "swap"),
        (replaced, public, "", public, "swap"),
        (replaced, helper, "", "header\nhelper\n", "park"),
        (
            ("new", "call", "", ""),
            public,
            "",
            "header\npub helper\n",
            "copy",
        ),
        (
            ("new", "old", "other\nold\n", "other\nold\n"),
            public,
            "",
            "header\npub helper\n",
            "carry",
        ),
        (
            ("new", "old", "finish\n", "finish\n"),
            restored,
            "",
            "header\nhelper\nsetup\n",
            "extract",
        ),
        (replaced, helper, "", "helper\nflush\n", "backup"),
        (
            ("new", "old", "finish\n", "finish\n"),
            split,
            "setup\nprep\nother\ncall\nfinish\n",
            split,
            "dst",
        ),
        (
            ("new", "old", "finish\n", "finish\n"),
            extracted,
            "setup\nprep\nother\nbefore\ncall\nfinish\n",
            extracted,
            "dst",
        ),
        (("    call", "call", "", ""), helper, "", helper, "dst"),
        (("    call", "call", decoy, ""), helper, "", helper, "dst"),
        (
            ("call", "call", "call\nend\ndecoy\ncall\nend\n", repeated),
            helper,
            repeated,
            helper,
            "dst",
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", &format!("a\n{ours}\n"));
        repo.write("b", &format!("b\n{theirs}\n"));
        let helper = if dst == "extract" { "staged\n" } else { helper };
        if matches!(dst, "backup" | "staged" | "carry" | "copy" | "extract") {
            repo.write(dst, helper);
        } else if dst == "scratch" {
            repo.write(dst, &format!("{helper}{suffix}"));
        } else if matches!(dst, "rotate" | "rotate-edited" | "park") {
            repo.write("staging", "unrelated\n");
        }
        repo.write("dst", &format!("{pending_dst}call\n{tail}"));
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.write("dst", &format!("{pending_dst}{extra}"));
        repo.move_second_line("a", "dst", pending_dst.lines().count() + 1);
        repo.ok(&["new", "--on", "main"]);
        if dst == "manual" {
            fs::rename(repo.path("dst"), repo.path(dst)).expect("move aside");
            repo.ok(&["land"]);
        } else if matches!(dst, "tmp" | "renamed") {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":dst}]));
            repo.ok(&["land"]);
        }
        let park = dst == "park";
        let dst = if park { "dst" } else { dst };
        repo.write(dst, &format!("{helper}{suffix}"));
        repo.move_second_line("b", dst, 2);
        repo.ok(&["land"]);
        let dst = if matches!(dst, "rotate" | "rotate-edited") {
            fs::remove_file(repo.path("dst")).expect("vacate destination");
            repo.write(dst, &format!("{final_prefix}call\n"));
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":dst,"to":"dst"},
                {"op":"rename","from":"staging","to":dst}
            ]));
            if dst == "rotate-edited" {
                repo.write("extra", "unrelated edit\n");
            }
            let rotation = repo.change();
            repo.ok(&["new", "--on", "main"]);
            if dst == "rotate-edited" {
                repo.write("dst", &format!("{pending_dst}call\nfooter\n"));
                repo.ok(&["land"]);
                assert!(repo.ok(&["land", &rotation]).contains("conflicts in dst"));
                assert_eq!(repo.read("dst"), format!("{pending_dst}call\nfooter\n"));
                continue;
            }
            repo.write("note", "other change\n");
            repo.ok(&["land"]);
            repo.ok(&["edit", &rotation]);
            "dst"
        } else if dst == "swap" {
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"dst","to":"temp"},
                {"op":"rename","from":dst,"to":"dst"},
                {"op":"rename","from":"temp","to":dst},
                {"op":"replace","path":"dst","range":{"start":1,"count":2},
                 "text":format!("{final_prefix}call\n")}
            ]));
            "dst"
        } else if dst == "copy" {
            fs::remove_file(repo.path(dst)).expect("remove original");
            repo.write("dst", "helper\ncall\nnote\n");
            repo.ok(&["land"]);
            "dst"
        } else if dst == "carry" {
            repo.write(dst, helper);
            repo.write("dst", &format!("{pending_dst}old\n{tail}"));
            repo.ok(&["land"]);
            "dst"
        } else if dst == "extract" {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":dst,"to":"renamed"}]));
            repo.ok(&["land"]);
            let dst = "renamed";
            repo.write(dst, &format!("{helper}edited\n"));
            repo.ok(&["land"]);
            repo.write(dst, helper);
            repo.write("dst", "helper\nedited\nlegacy\nsetup\ncall\nfinish\n");
            repo.ok(&["land"]);
            "dst"
        } else if matches!(dst, "manual" | "overwrite" | "staged" | "scratch") {
            fs::rename(repo.path(dst), repo.path("dst")).expect("restore destination");
            if matches!(dst, "manual" | "staged") {
                repo.write("dst", "helper\nold\nflush\n");
                repo.ok(&["land"]);
            }
            if dst == "staged" {
                repo.write("dst", "header\npub helper\nold\n");
                repo.ok(&["land"]);
            }
            "dst"
        } else if dst == "backup" {
            fs::remove_file(repo.path("dst")).expect("remove original");
            repo.ok(&["land"]);
            repo.apply_operations(serde_json::json!([{"op":"rename","from":dst,"to":"dst"}]));
            repo.ok(&["land"]);
            repo.write(dst, "helper\nold\n");
            "dst"
        } else if dst == "tmp" {
            repo.write("dst", "placeholder\n");
            repo.write("staging", "helper\nold\n");
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"tmp","to":"tmp2"}]));
            repo.ok(&["land"]);
            repo.write("x", "x\nflush\n");
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"dst","to":"archive"},
                {"op":"rename","from":"tmp2","to":"dst"},
                {"op":"move","from":"x","range":{"start":2,"count":1},"to":"dst","before":3},
                {"op":"rename","from":"staging","to":"tmp2"}
            ]));
            repo.ok(&["land"]);
            "dst"
        } else {
            dst
        };
        if final_prefix == extracted {
            repo.write(dst, &repo.read(dst).replace("old", "edited"));
            repo.ok(&["land"]);
            repo.write(
                dst,
                "helper\nnoop\nsetup\nprep\nother\nchanged\nlegacy\nbefore\ncall\nfinish\n",
            );
            repo.ok(&["land"]);
        } else if final_prefix == split {
            repo.write(dst, &format!("{split}old\nlegacy\ncall\nfinish\n"));
            repo.ok(&["land"]);
        } else if final_prefix == restored || final_prefix == copied_prefix {
            repo.write(dst, "helper\nold\n");
            repo.ok(&["land"]);
            if final_prefix == restored || ours == "call" {
                repo.write(dst, "helper\ncall\n");
                repo.ok(&["land"]);
            }
        }
        repo.write(dst, &format!("{final_prefix}call\n{tail}"));
        repo.ok(&["land"]);
        if park {
            fs::rename(repo.path("dst"), repo.path("park")).expect("park destination");
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"park","to":"dst"},
                {"op":"rename","from":"staging","to":"park"}
            ]));
            repo.ok(&["land"]);
        }
        assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
    }
}

#[test]
fn copying_a_block_cannot_hide_a_competing_move() {
    for (prefix, removed, tail, with_copy, ours) in [
        (
            "helper\n",
            "setup\n",
            "finish\nend\n",
            "end\ndecoy\nsetup\ncall\nfinish\nend\n",
            "new",
        ),
        (
            "helper\n",
            "call\n",
            "end\nz\nt\nend\nunused\nwork\nend\n",
            "end\ndecoy\ncall\ncall\nend\nz\nt\nend\n",
            "call",
        ),
        (
            "helper\ncall\n",
            "\n",
            "end\n",
            "end\ndecoy\n\ncall\n\nend\n",
            "call",
        ),
        (
            "prep\nend\nif cond\n",
            "setup\n",
            "end\n",
            "end\nif cond\nsetup\ncall\nend\n",
            "call",
        ),
        (
            "helper\n",
            "call\nsetup\n",
            "finish\nend\n",
            "finish\nend\ndecoy\nsetup\ncall\nfinish\nend\n",
            "    call",
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", &format!("a\n{ours}\n"));
        repo.write("b", "b\ncall\n");
        repo.write("dst", &format!("{prefix}{removed}call\n{tail}"));
        repo.ok(&["land"]);
        let pending = repo.change();
        let insert = |from: &str, before: &str, after: &str| {
            repo.write("dst", &format!("{before}{after}"));
            repo.move_second_line(from, "dst", before.lines().count() + 1);
        };
        insert("a", prefix, with_copy);
        repo.ok(&["new", "--on", "main"]);
        insert("b", &format!("{prefix}{removed}"), tail);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
    }
}

#[test]
fn a_move_from_another_target_still_counts_after_a_temporary_name_is_reused() {
    for (shared_move, reuse_together, aux) in [
        (false, false, "aux\n"),
        (true, false, "aux\n"),
        (true, true, "aux\n"),
        (true, true, "helper\nold\n"),
    ] {
        let repo = Repo::new();
        repo.write("a", "a\ncall\n");
        repo.write("b", "b\nold\n");
        repo.write("x", "x\nflush\n");
        repo.write("dst", "helper\ncall\n");
        repo.write("aux", aux);
        repo.write("staging", "unrelated\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.write("dst", "helper\n");
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
            {"op":"move","from":"x","range":{"start":2,"count":1},"to":"aux","before":2}
        ]));
        let rename = |from: &str, to: &str| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
            repo.ok(&["land"]);
        };
        repo.ok(&["new", "--on", "main"]);
        rename("dst", "tmp");
        let fork = || {
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            repo.ok(&["new", "--on", "feature"]);
        };
        let merge = || {
            repo.ok(&["land", "--from", "feature", "--onto", "main"]);
            repo.ok(&["new", "--on", "main"]);
        };
        if !shared_move {
            fork();
        }
        repo.write("tmp", "helper\n");
        repo.move_second_line("b", "tmp", 2);
        if shared_move {
            repo.ok(&["land"]);
            fork();
            repo.write("notes", "documentation\n");
        }
        repo.ok(&["land", "--onto", "feature"]);
        repo.ok(&["new", "--on", "main"]);
        if reuse_together {
            repo.write("dst", "helper\nold\n");
            repo.ok(&["land"]);
            fs::remove_file(repo.path("dst")).expect("replace the identical destination");
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"tmp","to":"dst"},
                {"op":"rename","from":"aux","to":"tmp"}
            ]));
            repo.ok(&["land"]);
        } else if shared_move {
            fs::rename(repo.path("tmp"), repo.path("staging")).expect("rename in draft");
            rename("staging", "dst");
        } else {
            rename("tmp", "dst");
        }
        if !shared_move {
            merge();
        }
        repo.write("dst", "helper\ncall\nextra\n");
        repo.ok(&["land"]);
        if shared_move {
            merge();
        }
        if !reuse_together {
            rename("aux", "tmp");
        }
        assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
    }
}

#[test]
fn independent_moves_can_land_after_adding_and_using_a_parameter() {
    for signature in ["helper(x: u8)", "helper(x: (u8, u8))"] {
        let repo = Repo::new();
        let dst = "fn helper() {\n    setup();\n    trace();\n    finish();\n}\n";
        repo.write("a", "a\n    new_call();\n");
        repo.write("b", "b\n    old_call();\n");
        repo.write("dst", dst);
        repo.write("tmp", "staging\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.write("dst", &dst.replace("    trace();\n", ""));
        repo.move_second_line("a", "dst", 3);
        repo.ok(&["new", "--on", "main"]);
        repo.move_second_line("b", "tmp", 2);
        repo.ok(&["land"]);
        repo.write("tmp", "staging\n");
        let current = format!("{dst}footer\n");
        repo.write("dst", &current);
        repo.ok(&["land"]);
        let updated = current
            .replace("helper()", signature)
            .replace("finish();", "finish();\n    use_x(x);");
        repo.write("dst", &updated);
        repo.ok(&["land"]);
        repo.ok(&["land", &pending]);
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("dst"), updated.replace("trace()", "new_call()"));
        assert_eq!(repo.read("a"), "a\n");
    }
}

#[test]
fn independent_moves_survive_renames_and_edits_to_other_helpers() {
    for (other, header) in [
        ("other", false),
        ("other", true),
        ("dst", false),
        ("temporary", false),
        ("duplicate", false),
        ("reword", false),
        ("renamed", false),
    ] {
        let repo = Repo::new();
        repo.write("a", "a\nfirst\n");
        repo.write("b", "b\nif ready {\nsecond\n}\nlog\n");
        let body = if other == "temporary" {
            "import\nhelper\ntodo\n}\n"
        } else if other == "duplicate" {
            "import\nhelper\ntodo\n}\nunrelated\nif ready {\nsecond\n}\nlog\n"
        } else {
            "import\nhelper\ntodo\n}\nlog\n"
        };
        let tail = if other == "dst" {
            "setup\nother\nfinish\n}\n"
        } else if header || other == "duplicate" {
            "header\nother\nfinish\n}\n"
        } else {
            "import\nother\nfinish\n}\n"
        };
        if other == "dst" {
            repo.write("dst", &format!("{body}{tail}"));
        } else {
            repo.write("dst", body);
            if other != "temporary" {
                repo.write(other, tail);
            }
        }
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.write("dst", &repo.read("dst").replace("todo\n", ""));
        repo.move_second_line("a", "dst", 3);
        repo.ok(&["new", "--on", "main"]);
        if other == "temporary" {
            repo.write(other, tail);
        }
        let before = if other == "dst" { 8 } else { 3 };
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"b","range":{"start":2,"count":4},"to":other,"before":before}
        ]));
        repo.ok(&["land"]);
        let renamed = other == "renamed";
        let other = if renamed {
            repo.apply_operations(
                serde_json::json!([{"op":"rename","from":other,"to":"renamed-file"}]),
            );
            repo.ok(&["land"]);
            "renamed-file"
        } else {
            other
        };
        if header {
            repo.write(other, &repo.read(other).replace("finish", "finish2"));
            repo.write("dst", &format!("header\n{body}footer\n"));
            repo.ok(&["land"]);
        } else if renamed || matches!(other, "temporary" | "duplicate" | "reword") {
            let extra = if other == "temporary" {
                repo.write(other, &format!("doc\n{}", repo.read(other)));
                "extra\nlog\n}\n"
            } else {
                ""
            };
            let interim = if renamed || other == "reword" {
                repo.write(other, &format!("doc\n{}", repo.read(other)));
                body.replace("todo", "later")
            } else {
                format!("header\n{body}{extra}")
            };
            repo.write("dst", &interim);
            repo.ok(&["land"]);
            repo.write("dst", &format!("header\n{body}footer\n"));
            repo.ok(&["land"]);
        } else if other == "dst" {
            let edited = repo.read("dst").replace("second", "edited");
            repo.write("dst", &format!("extra\nzero\n}}\n{edited}"));
            repo.ok(&["land"]);
            repo.write("dst", &format!("{}footer\n", repo.read("dst")));
            repo.ok(&["land"]);
        } else {
            for (from, to) in [("dst", "tmp"), ("tmp", "dst")] {
                fs::rename(repo.path(from), repo.path(to)).expect("rename destination");
                repo.ok(&["land"]);
            }
        }
        let landed = repo.ok(&["land", &pending]);
        assert!(
            landed.contains(if header {
                "on main #4"
            } else if renamed {
                "on main #6"
            } else {
                "on main #5"
            }),
            "{other} {landed}"
        );
        repo.ok(&["new", "--on", "main"]);
        assert!(repo.read("dst").contains("helper\nfirst\n}\n"));
        let second = if other == "dst" { "edited" } else { "second" };
        let finish = if header { "finish2" } else { "finish" };
        assert!(repo.read(other).contains(&format!(
            "other\nif ready {{\n{second}\n}}\nlog\n{finish}\n"
        )));
    }
}

#[test]
fn independent_moves_can_share_a_return_line_after_one_is_edited() {
    let cleanup_moved =
        "end\nhelper_b\nupdated()\nErr(())\nend\nhelper_c\ncleanup()\nOk(())\nend\n";
    let cleanup_kept = "cleanup()\nend\nhelper_b\nupdated()\nOk(())\nend\nhelper_c\nOk(())\nend\n";
    let annotated =
        "cleanup()\nend\nhelper_b\nsecond()\nOk(())\nend\npublic helper_c\nOk(())\nend\n";
    let dst = "cleanup()\nend\nhelper_b\nend\nhelper_c\nOk(())\nend\n";
    for (placeholder, before, rest) in [
        ("", 6, cleanup_moved),
        ("todo\n", 7, dst),
        (
            "todo\n",
            7,
            "cleanup()\nend\nhelper_b\nif ready\nsecond()\nOk(())\nend\nend\nhelper_c\nOk(())\nend\n",
        ),
        ("todo\nOk(())\n", 8, cleanup_kept),
        ("todo\nOk(())\n", 8, annotated),
    ] {
        let repo = Repo::new();
        repo.write("a", "a\nfirst()\nOk(())\nend\n");
        repo.write("b", "b\nsecond()\nOk(())\nend\n");
        repo.write("dst", &format!("header\nhelper_a\n{placeholder}{dst}"));
        repo.ok(&["land"]);
        let pending = repo.change();
        let move_body = |from: &str, before: usize| {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":from,"range":{"start":2,"count":2},"to":"dst","before":before}
            ]));
        };
        repo.write("dst", &format!("helper_a\n{dst}extra\n"));
        move_body("a", 2);
        repo.ok(&["new", "--on", "main"]);
        move_body("b", before);
        repo.ok(&["land"]);
        repo.write("dst", &format!("header\nhelper_a\n{placeholder}{rest}"));
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("on main #4"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(
            repo.read("dst"),
            format!("helper_a\nfirst()\nOk(())\n{rest}extra\n")
        );
    }
}

#[test]
fn matching_line_numbers_can_refer_to_different_calls() {
    let repo = Repo::new();
    repo.write("src", "first\ncall\nend\nsecond\ncall\nfinish\n");
    repo.write("dst", "helper\nend\n");
    repo.ok(&["land"]);
    let peer = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
    let move_fifth = |repo: &Repo| {
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":5,"count":1},"to":"dst","before":2}
        ]));
    };
    let second = repo.change();
    repo.write("notes", "moving the second call\n");
    move_fifth(&repo);
    peer.write("notes", "moving the second call\n");
    move_fifth(&peer);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["new", "--on", "feature"]);
    repo.write(
        "src",
        "new\nsetup\ndone\nfirst\ncall\nend\nsecond\nfinish\n",
    );
    move_fifth(&repo);
    repo.ok(&["land", "--onto", "feature"]);
    repo.write("version", "2\n");
    repo.ok(&["land", "--onto", "feature"]);
    repo.ok(&["land", "--from", "feature", "--onto", "main"]);
    assert!(peer.ok(&["pull"]).contains("Conflicts:"));
    assert!(repo.ok(&["land", &second]).contains("conflicts in dst"));
}

#[test]
fn a_batched_move_keeps_both_possible_sources_of_reordered_copies() {
    for (last, remove) in [("call", 7), ("CALL", 4)] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("dst", "helper\ncall\np\nq\nx\ny\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":7},
            {"op":"replace","path":"dst","range":{"start":2,"count":6},"text":format!("x\ny\ncall\nP\nQ\n{last}\n")},
            {"op":"replace","path":"dst","range":{"start":remove,"count":1},"text":""}
        ]));
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
    }
}

#[test]
fn a_batched_move_cannot_take_an_edit_from_an_identical_line() {
    for staged in [false, true] {
        let repo = Repo::new();
        repo.write(
            "a",
            if staged {
                "first\ncall\nend\n"
            } else {
                "first\ncall\ncall\nend\n"
            },
        );
        repo.write("mid", "staging\ncall\nend\n");
        repo.write("dst", "helper\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        let (batch, edited) = if staged {
            (
                serde_json::json!([
                    {"op":"move","from":"a","range":{"start":2,"count":1},"to":"mid","before":2},
                    {"op":"replace","path":"mid","range":{"start":2,"count":1},"text":""},
                    {"op":"move","from":"mid","range":{"start":2,"count":1},"to":"dst","before":2},
                    {"op":"replace","path":"dst","range":{"start":1,"count":1},"text":"helper\n"}
                ]),
                "first\nedited\nend\n",
            )
        } else {
            (
                serde_json::json!([
                    {"op":"replace","path":"a","range":{"start":1,"count":0},"text":"temp\n"},
                    {"op":"move","from":"a","range":{"start":3,"count":1},"to":"dst","before":2},
                    {"op":"replace","path":"a","range":{"start":1,"count":1},"text":""}
                ]),
                "first\ncall\nedited\nend\n",
            )
        };
        repo.apply_operations(batch);
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", edited);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("a"), edited);
        assert_eq!(repo.read("dst"), "helper\nend\n");
    }
}

#[test]
fn a_batched_move_keeps_an_edit_elsewhere_in_the_destination() {
    let movement = serde_json::json!({"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":3});
    let edit = |start: usize, count: usize, text: &str| serde_json::json!({"op":"replace","path":"dst","range":{"start":start,"count":count},"text":text});
    for (change, peer, expected) in [
        (
            edit(3, 1, "    call\n"),
            vec![],
            "helper\nhead\n    call\nbody\ntail\n",
        ),
        (
            edit(5, 1, "tail\n"),
            vec![movement.clone()],
            "helper\nhead\ncall\nbody\ntail\n",
        ),
        (
            edit(1, 0, "header\n"),
            vec![movement.clone()],
            "header\nhelper\nhead\ncall\nbody\nend\n",
        ),
        (
            edit(5, 1, "tail\n"),
            vec![movement.clone(), edit(1, 1, "HELPER\n")],
            "HELPER\nhead\ncall\nbody\ntail\n",
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("dst", "helper\nhead\nbody\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.apply_operations(serde_json::json!([movement, change]));
        repo.ok(&["new", "--on", "main"]);
        if peer.is_empty() {
            repo.write("dst", "helper\nhead\nbody\ntail\n");
        } else {
            repo.apply_operations(serde_json::json!(peer));
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("Landed"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("a"), "first\nend\n");
        assert_eq!(repo.read("dst"), expected);
    }
}

#[test]
fn a_batched_move_keeps_an_independent_edit_to_the_shared_destination() {
    for separate in [false, true] {
        let repo = Repo::new();
        repo.write(
            "src",
            if separate {
                "start\nalpha\nbeta\nend\n"
            } else {
                "start\nalpha\nend\n"
            },
        );
        repo.write("other", "start\nbeta\nend\n");
        repo.write("dst", "helper\nbody\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        let (from, before) = if separate { ("src", 5) } else { ("other", 3) };
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":2},
            {"op":"move","from":from,"range":{"start":2,"count":1},"to":"dst","before":before}
        ]));
        repo.ok(&["new", "--on", "main"]);
        repo.write("dst", "helper\nupdated\nend\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("Landed"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("src"), "start\nend\n");
        if separate {
            assert_eq!(repo.read("dst"), "helper\nalpha\nupdated\nend\nbeta\n");
        } else {
            assert_eq!(repo.read("other"), "start\nend\n");
            assert_eq!(repo.read("dst"), "helper\nalpha\nbeta\nupdated\nend\n");
        }
    }
}

#[test]
fn a_batched_move_cannot_restore_a_call_edited_before_or_after_the_move() {
    let movement = serde_json::json!({"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2});
    let edit = |path: &str, count: u64, text: &str| serde_json::json!({"op":"replace","path":path,"range":{"start":2,"count":count},"text":text});
    let onward = serde_json::json!({"op":"move","from":"dst","range":{"start":2,"count":1},"to":"final","before":1});
    let reorder = |text| {
        vec![
            movement.clone(),
            edit("dst", 2, text),
            edit("dst", 1, ""),
            onward.clone(),
        ]
    };
    let base = "helper\nend\n";
    for (dst, batch) in [
        (base, vec![edit("a", 1, "call(x)\n"), movement.clone()]),
        (
            base,
            vec![movement.clone(), edit("dst", 1, "call(\n  x)\n")],
        ),
        (
            base,
            vec![
                movement.clone(),
                edit("dst", 2, "end\ncall\n"),
                edit("dst", 1, ""),
            ],
        ),
        (
            "helper\nbody\nend\n",
            vec![
                movement.clone(),
                edit("dst", 3, "body\nend\nextra\ncall\n"),
                serde_json::json!({"op":"move","from":"dst","range":{"start":5,"count":1},"to":"final","before":1}),
            ],
        ),
        (
            "helper\n\nend\n",
            vec![movement.clone(), edit("dst", 3, "\nend\n\ncall\n")],
        ),
        (
            "helper\nx\ny\nz\nend\n",
            vec![movement.clone(), edit("dst", 4, "CALL\nX\nz\ny\n")],
        ),
        (
            "helper\nx\ny\nz\nw\nend\n",
            vec![
                movement.clone(),
                edit("dst", 5, "X\nx\ny\ncall\nZ\nW\n"),
                edit("dst", 1, ""),
            ],
        ),
        (
            "helper\nx\ny\nend\n",
            vec![
                movement.clone(),
                edit("dst", 4, "X\nend\nCALL\n"),
                edit("dst", 1, ""),
            ],
        ),
        (
            "helper\ncall\np\nq\nx\ny\nend\n",
            vec![
                serde_json::json!({"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":5}),
                edit("dst", 6, "x\ny\ncall\nP\nQ\n"),
                serde_json::json!({"op":"replace","path":"dst","range":{"start":5,"count":2},"text":""}),
            ],
        ),
        (
            "helper\nx\nend\n",
            vec![
                movement.clone(),
                edit("dst", 3, "X1\nX2\nend\nCALL\n"),
                edit("dst", 2, ""),
            ],
        ),
        (base, reorder("end\r\ncall\n")),
        ("helper\nend", reorder("end\ncall\n")),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("dst", dst);
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.apply_operations(serde_json::Value::Array(batch));
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("dst"), dst);
    }
}

#[test]
fn a_batched_move_still_checks_the_destination_after_renaming_the_source() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\ncall\nend\n");
    repo.write("dst", "helper\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
        {"op":"rename","from":"a","to":"new"}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let peer = repo.change();
    repo.write("b", "second\nend\n");
    repo.write("dst", "helper\ncall\nend\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &mover, &peer])
            .contains("competing move")
    );
    let note = repo.change();
    repo.write("note", "extra\n");
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["combine", &mover, &note]);
    let combined = repo.change();
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["land", &peer]);
    for id in [mover, combined] {
        assert!(repo.ok(&["land", &id]).contains("conflicts in"));
    }
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("a"), "first\ncall\nend\n");
    assert_eq!(repo.read("dst"), "helper\ncall\nend\n");
}

#[test]
fn a_batched_move_counts_once_alongside_an_unrelated_move() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\nextra\nend\n");
    repo.write("dst", "helper\ncall\nx\ny\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.move_second_line("a", "dst", 2);
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
        {"op":"replace","path":"dst","range":{"start":4,"count":1},"text":""},
        {"op":"move","from":"b","range":{"start":2,"count":1},"to":"other","before":1}
    ]));
    repo.ok(&["land"]);
    repo.ok(&["land", &mover]);
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("dst"), "helper\ncall\ncall\ny\nend\n");
    assert_eq!(repo.read("other"), "extra\n");
}

#[test]
fn recorded_transfers_share_one_call_outside_the_conflict_markers() {
    for (path, ours, theirs, last) in [("note", 1, 1, "end"), ("dst", 4, 5, "resolved")] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\npad\nend\n");
        repo.write("dst", "helper\nx\ny\nend\n");
        repo.write("note", "original\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
            {"op":"replace","path":"dst","range":{"start":3,"count":1},"text":""},
            {"op":"replace","path":path,"range":{"start":ours,"count":1},"text":"ours\n"}
        ]));
        repo.ok(&["new", "--on", "main"]);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
            {"op":"replace","path":path,"range":{"start":theirs,"count":1},"text":"theirs\n"}
        ]));
        repo.ok(&["land"]);
        repo.ok(&["edit", &pending]);
        assert!(repo.ok(&["pull"]).contains(&format!("Conflicts: {path}")));
        let marked = repo.read(path);
        let (prefix, _) = marked.split_once("<<<<<<< ").expect("marked conflict");
        repo.write(path, &format!("{prefix}resolved\n"));
        repo.ok(&["resolve", path]);
        repo.ok(&["land"]);
        assert_eq!(repo.read("dst"), format!("helper\ncall\ny\n{last}\n"));
    }
}

#[test]
fn a_rebased_move_survives_an_unrelated_follow_up_plan() {
    for (edit, second_move) in [
        (None, false),
        (None, true),
        (Some(("a", 1, "FIRST\n")), false),
        (Some(("c", 3, "END\n")), false),
        (Some(("dst", 5, "")), false),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nctx\nend\n");
        repo.write("c", "third\ncall\npad\nend\n");
        repo.write("note", "original\nfee\nend\n");
        repo.write("dst", "helper\nx\ny\nend\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        if let Some((path, start, text)) = edit {
            repo.move_second_line("c", "dst", 2);
            if path == "a" {
                repo.move_second_line("note", "dst", 5);
            }
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":path,"range":{"start":start,"count":1},"text":text}
            ]));
        } else {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":"c","range":{"start":2,"count":1},"to":"a","before":2},
                {"op":"replace","path":"a","range":{"start":3,"count":1},"text":""}
            ]));
        }
        if second_move {
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"note","range":{"start":2,"count":1},"text":"edited\n"}
            ]));
            repo.move_second_line("note", "dst", 2);
            repo.write("extra", "saved before pull\n");
            repo.ok(&["record"]);
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("other", "unrelated\n");
        if second_move {
            let other = repo.change();
            repo.ok(&["new", "--on", "main"]);
            assert!(
                repo.fails(&["combine", &pending, &other])
                    .contains("Land this revision separately")
            );
            repo.ok(&["edit", &other]);
        }
        repo.ok(&["land"]);
        repo.ok(&["edit", &pending]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        if edit.is_none() && !second_move {
            repo.write("extra", "saved after pull\n");
            repo.ok(&["record"]);
            repo.apply_operations(
                serde_json::json!([{"op":"rename","from":"note","to":"renamed"}]),
            );
        }
        repo.ok(&["new", "--on", "main"]);
        if edit.is_some() {
            repo.move_second_line("c", "a", 1);
        } else {
            repo.write("a", "first\nctx\nend\n");
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
        if edit.is_some() {
            assert_eq!(repo.read("dst"), "helper\nx\ny\nend\n");
        } else {
            assert_eq!(repo.read("c"), "third\ncall\npad\nend\n");
        }
    }
}

#[test]
fn recorded_transfers_in_adjacent_gaps_keep_an_independent_edit() {
    for moves_first in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("b", "second\nitem\nend\n");
        repo.write("dst", "helper\nbody\nend\n");
        repo.write("note", "original\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        repo.move_second_line("a", "dst", 2);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"b","range":{"start":2,"count":1},"to":"dst","before":3},
            {"op":"replace","path":"note","range":{"start":1,"count":1},"text":"edited\n"}
        ]));
        repo.ok(&["new", "--on", "main"]);
        repo.write("dst", "helper\nbody\nend\nfooter\n");
        if moves_first {
            repo.ok(&["land", &pending]);
        } else {
            repo.ok(&["land"]);
            repo.ok(&["edit", &pending]);
        }
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        assert!(repo.ok(&["land"]).contains("on main #3"));
        assert_eq!(repo.read("note"), "edited\n");
        assert_eq!(repo.read("dst"), "helper\ncall\nitem\nbody\nend\nfooter\n");
    }
}

#[test]
fn recorded_transfers_in_a_lazy_clone_can_use_different_inputs() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\nitem\nend\n");
    repo.write("dst", "helper\nend\n");
    repo.ok(&["land"]);
    let peer = Repo::clone(repo.user(), repo.root().to_str().expect("UTF-8 path"), &[]);
    peer.write("notes", "pending\n");
    repo.move_second_line("a", "dst", 2);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"b","range":{"start":2,"count":1},"text":"edited\n"}
    ]));
    repo.move_second_line("b", "dst", 3);
    repo.ok(&["land"]);
    peer.ok(&["pull"]);
    assert_eq!(peer.read("dst"), "helper\ncall\nedited\nend\n");
    assert_eq!(peer.read("notes"), "pending\n");
}

#[test]
fn recorded_transfers_count_once_when_a_later_plan_deletes_the_next_line() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\ncontext\nend\n");
    repo.ok(&["land"]);
    let pending = repo.change();
    repo.write("dst", "head\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.move_second_line("src", "dst", 2);
    repo.write("dst", "head\ncontext\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &pending]).contains("Landed"));
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("dst"), "head\nend\n");

    let repo = Repo::new();
    repo.write("a", "first\ncall\npad\nend\n");
    repo.write("dst", "helper\nx\ny\nend\n");
    repo.write("other", "old\n");
    repo.ok(&["land"]);
    let removed = repo.change();
    repo.move_second_line("a", "dst", 2);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":2,"count":1},"text":""}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":4,"count":1},"text":"END\n"}
    ]));
    repo.move_second_line("a", "dst", 2);
    repo.apply_operations(serde_json::json!([{"op":"rename","from":"other","to":"note"}]));
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":3,"count":1},"text":""},
        {"op":"replace","path":"note","range":{"start":1,"count":1},"text":"edit\n"}
    ]));
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
        {"op":"replace","path":"a","range":{"start":3,"count":1},"text":"END\n"}
    ]));
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &removed]).contains("conflicts in"));
    repo.ok(&["land", &mover]);
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("note"), "edit\n");
    assert_eq!(repo.read("dst"), "helper\ncall\ny\nEND\n");
}

#[test]
fn recorded_transfers_require_a_decision_for_each_disputed_destination() {
    let repo = Repo::new();
    for i in 1..=2 {
        repo.write(&format!("a{i}"), &format!("first\ncall{i}\nend\n"));
        repo.write(&format!("dst{i}"), "helper\nx\ny\nend\n");
    }
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a1","range":{"start":2,"count":1},"to":"dst1","before":2},
        {"op":"move","from":"a2","range":{"start":2,"count":1},"to":"dst2","before":2}
    ]));
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst1","range":{"start":3,"count":1},"text":""},
        {"op":"replace","path":"dst2","range":{"start":3,"count":1},"text":""}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let deletion = repo.change();
    repo.write("a1", "first\nend\n");
    repo.write("a2", "first\nend\n");
    repo.ok(&["new", "--on", "main"]);
    let unrelated = repo.change();
    repo.write("note", "independent\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &mover, &deletion, &unrelated])
            .contains("competing transfer")
    );
    repo.ok(&["land", &deletion]);
    repo.ok(&["edit", &mover]);
    assert!(repo.ok(&["pull"]).contains("dst1, dst2"));
    repo.ok(&["resolve", "dst1"]);
    assert!(
        repo.fails(&["land"])
            .contains("unresolved conflicts in dst2")
    );
}

#[test]
fn a_batched_move_cannot_hide_a_second_call_by_refilling_the_source() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\ncall\nend\n");
    repo.write("c", "third\ncall\nend\n");
    repo.write("dst", "helper\nx\ny\nend\n");
    repo.write("d", "fourth\ncall\nend\n");
    repo.ok(&["land"]);
    let refill = |edit| {
        let mover = repo.change();
        let mut batch = vec![
            serde_json::json!({"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2}),
            serde_json::json!({"op":"move","from":"c","range":{"start":2,"count":1},"to":"a","before":2}),
        ];
        if let Some(op) = edit {
            batch.push(op);
        }
        repo.apply_operations(serde_json::Value::Array(batch));
        repo.ok(&["new", "--on", "main"]);
        mover
    };
    let mover = refill(None);
    let adjacent = refill(Some(
        serde_json::json!({"op":"replace","path":"dst","range":{"start":3,"count":1},"text":""}),
    ));
    repo.ok(&["combine", &mover, &adjacent]);
    assert_eq!(repo.read("dst"), "helper\ncall\ny\nend\n");
    repo.ok(&["new", "--on", "main"]);
    let annotated = refill(Some(
        serde_json::json!({"op":"replace","path":"dst","range":{"start":5,"count":1},"text":"END\n"}),
    ));
    let chained = refill(Some(
        serde_json::json!({"op":"move","from":"d","range":{"start":2,"count":1},"to":"c","before":2}),
    ));
    let same = refill(Some(
        serde_json::json!({"op":"replace","path":"b","range":{"start":1,"count":1},"text":"SECOND\n"}),
    ));
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["land", &same, "--onto", "feature"]);
    assert!(
        repo.ok(&["land", &mover, "--onto", "feature"])
            .contains("would change nothing")
    );
    assert!(
        repo.ok(&["land", &annotated, "--onto", "feature"])
            .contains("Landed")
    );
    repo.ok(&["new", "--on", "feature"]);
    assert_eq!(repo.read("dst"), "helper\ncall\nx\ny\nEND\n");
    assert_eq!(repo.read("b"), "SECOND\ncall\nend\n");
    repo.ok(&["new", "--on", "main"]);
    let edited = refill(Some(
        serde_json::json!({"op":"replace","path":"a","range":{"start":1,"count":0},"text":"added\n"}),
    ));
    let renamed = refill(Some(
        serde_json::json!({"op":"rename","from":"a","to":"new"}),
    ));
    let replacement = refill(Some(
        serde_json::json!({"op":"replace","path":"dst","range":{"start":3,"count":1},"text":"X\n"}),
    ));
    repo.ok(&["target", "new", "independent", "--from", "main"]);
    repo.write("dst", "helper\nx\ny\nEND\n");
    repo.ok(&["land", "--onto", "independent"]);
    assert!(
        repo.ok(&["land", &replacement, "--onto", "independent"])
            .contains("Landed")
    );
    repo.ok(&["new", "--on", "independent"]);
    assert_eq!(repo.read("dst"), "helper\ncall\nX\ny\nEND\n");
    repo.ok(&["new", "--on", "main"]);
    let deletion = repo.change();
    repo.write("c", "third\nend\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &mover, &deletion])
            .contains("competing transfer and deletion at c")
    );
    let replace = |from: &str, move_first: bool| {
        let change = repo.change();
        let line = if move_first { 3 } else { 2 };
        let mut batch = vec![
            serde_json::json!({"op":"replace","path":"a","range":{"start":line,"count":1},"text":""}),
            serde_json::json!({"op":"move","from":from,"range":{"start":2,"count":1},"to":"a","before":2}),
        ];
        if move_first {
            batch.reverse();
        }
        repo.apply_operations(serde_json::Value::Array(batch));
        repo.ok(&["new", "--on", "main"]);
        change
    };
    let unchanged = replace("c", false);
    let rival = replace("b", true);
    let removed = repo.change();
    repo.write("a", "first\nend\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &unchanged, &removed])
            .contains("competing move")
    );
    repo.ok(&["target", "new", "competing", "--from", "main"]);
    repo.ok(&["land", &rival, "--onto", "competing"]);
    assert!(
        repo.ok(&["land", &unchanged, "--onto", "competing"])
            .contains("conflicts in")
    );
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["target", "new", "deleted", "--from", "main"]);
    repo.ok(&["land", &deletion, "--onto", "deleted"]);
    assert!(
        repo.ok(&["land", &chained, "--onto", "deleted"])
            .contains("conflicts in")
    );
    assert!(
        repo.ok(&["land", &unchanged, "--onto", "deleted"])
            .contains("conflicts in c")
    );
    repo.ok(&["new", "--on", "main"]);
    let peer = repo.change();
    repo.write("b", "second\nend\n");
    repo.write("dst", "helper\ncall\nx\ny\nend\n");
    repo.ok(&["new", "--on", "main"]);
    for revision in [&mover, &edited, &renamed] {
        let error = repo.fails(&["combine", revision, &peer]);
        assert!(error.contains("competing move"), "{error}");
    }
    repo.ok(&["land", &peer]);
    for revision in [&mover, &edited, &renamed] {
        assert!(repo.ok(&["land", revision]).contains("conflicts in"));
    }
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("c"), "third\ncall\nend\n");
}

#[test]
fn a_batched_move_leaves_an_edit_on_a_line_returned_to_its_place() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nctx\nend\n");
    repo.write("mid", "staging\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":2},"to":"mid","before":2},
        {"op":"move","from":"mid","range":{"start":2,"count":1},"to":"a","before":2}
    ]));
    repo.ok(&["new", "--on", "main"]);
    repo.write("a", "first\nedited\nctx\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &mover]).contains("Landed"));
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("a"), "first\nedited\nend\n");
    assert_eq!(repo.read("mid"), "staging\nctx\nend\n");
}

#[test]
fn a_batched_move_checks_both_parts_of_a_split_block() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nctx\naux\nend\n");
    repo.write("b", "second\ncall\nend\n");
    repo.write("mid", "staging\nend\n");
    repo.write("dst", "helper\nend\n");
    repo.ok(&["land"]);
    let shortened = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":2},"to":"dst","before":2}
    ]));
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":3,"count":1},"text":""}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":2},"to":"mid","before":2},
        {"op":"move","from":"mid","range":{"start":2,"count":1},"to":"dst","before":2}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let resized = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"a","range":{"start":2,"count":1},"text":"alpha\nbeta\n"},
        {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
        {"op":"move","from":"a","range":{"start":2,"count":1},"to":"mid","before":2}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let independent = repo.change();
    repo.write("note", "extra\n");
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["combine", &resized, &independent]);
    assert_eq!(repo.read("a"), "first\nctx\naux\nend\n");
    assert_eq!(repo.read("dst"), "helper\nalpha\nend\n");
    assert_eq!(repo.read("mid"), "staging\nbeta\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["combine", &mover, &independent]);
    assert_eq!(repo.read("a"), "first\naux\nend\n");
    assert_eq!(repo.read("dst"), "helper\ncall\nend\n");
    assert_eq!(repo.read("mid"), "staging\nctx\nend\n");
    assert_eq!(repo.read("note"), "extra\n");
    repo.ok(&["new", "--on", "main"]);
    repo.move_second_line("b", "dst", 2);
    repo.ok(&["land"]);
    for change in [&mover, &shortened] {
        assert!(repo.ok(&["land", change]).contains("conflicts in"));
    }
    assert_eq!(repo.read("a"), "first\ncall\nctx\naux\nend\n");
    assert_eq!(repo.read("mid"), "staging\nend\n");
}

#[test]
fn a_batched_move_through_a_temporary_path_cannot_restore_a_deletion() {
    let rename = serde_json::json!({"op":"rename","from":"tmp","to":"dst"});
    let move_line = |from: &str, start: u64, to: &str, before: u64| serde_json::json!({"op":"move","from":from,"range":{"start":start,"count":1},"to":to,"before":before});
    for onward in [
        vec![
            serde_json::json!({"op":"replace","path":"tmp","range":{"start":2,"count":1},"text":"updated call\n"}),
            rename.clone(),
        ],
        vec![rename.clone()],
        vec![move_line("tmp", 2, "out", 1)],
        vec![move_line("b", 2, "tmp", 3), rename.clone()],
        vec![
            serde_json::json!({"op":"replace","path":"a","range":{"start":1,"count":1},"text":"edited\n"}),
            rename.clone(),
        ],
        vec![
            serde_json::json!({"op":"replace","path":"tmp","range":{"start":1,"count":2},"text":"HEADER\n\tcall\r\n"}),
            move_line("tmp", 2, "out", 1),
        ],
        vec![move_line("tmp", 2, "a", 1), rename.clone()],
        vec![
            serde_json::json!({"op":"replace","path":"tmp","range":{"start":1,"count":2},"text":"header\nhelper\ncall\n"}),
            rename.clone(),
        ],
        vec![move_line("tmp", 1, "out", 1), rename],
    ] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("b", "second\nextra\nend\n");
        repo.write("dst", "helper\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        let mut batch = vec![
            serde_json::json!({"op":"rename","from":"dst","to":"tmp"}),
            move_line("a", 2, "tmp", 2),
        ];
        batch.extend(onward);
        repo.apply_operations(serde_json::Value::Array(batch));
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("dst"), "helper\nend\n");
    }
}

#[test]
fn merging_targets_keeps_both_calls_when_a_staging_name_is_reused() {
    for rename in [true, false] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        repo.write("b", "second\ncall\nend\n");
        repo.write("tmp", "call\n");
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "feature", "--from", "main"]);
        repo.ok(&["new", "--on", "feature"]);
        if rename {
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"tmp","to":"saved"},
                {"op":"move","from":"a","range":{"start":2,"count":1},"to":"tmp","before":1}
            ]));
        } else {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":"a","range":{"start":2,"count":1},"to":"tmp","before":2},
                {"op":"replace","path":"tmp","range":{"start":1,"count":1},"text":""}
            ]));
        }
        repo.ok(&["land", "--onto", "feature"]);
        repo.apply_operations(serde_json::json!([{"op":"rename","from":"tmp","to":"dst"}]));
        repo.ok(&["land", "--onto", "feature"]);
        repo.ok(&["new", "--on", "main"]);
        repo.write("b", "second\nend\n");
        repo.write("dst", "call\n");
        repo.ok(&["land"]);
        assert!(
            repo.ok(&["land", "--from", "feature", "--onto", "main"])
                .contains("conflicts in")
        );
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("a"), "first\ncall\nend\n");
        assert_eq!(repo.read("dst"), "call\n");
        assert_eq!(repo.read("tmp"), "call\n");
    }
}

#[test]
fn merging_targets_keeps_edits_inside_a_block_moved_again() {
    for (deleted, start, count, staged) in [
        (false, 2, 3, "staging\ncall\nnew\nctx\nend\n"),
        (true, 2, 3, "staging\ncall\nnew\nctx\nend\n"),
        (false, 2, 1, "staging\nCALL\nCTX\nend\n"),
        (false, 4, 1, "staging\nCTX\nend\nCALL\n"),
    ] {
        let partial = count == 1;
        let repo = Repo::new();
        repo.write("a", "first\ncall\nctx\nend\n");
        repo.write("mid", "staging\nend\n");
        if partial {
            repo.write("b", "second\nCTX\nend\n");
        }
        repo.write("dst", "helper\nend\n");
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "feature", "--from", "main"]);
        repo.ok(&["new", "--on", "feature"]);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"a","range":{"start":2,"count":2},"to":"mid","before":2}
        ]));
        repo.ok(&["land", "--onto", "feature"]);
        repo.write("mid", staged);
        repo.ok(&["land", "--onto", "feature"]);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"mid","range":{"start":start,"count":count},"to":"dst","before":2}
        ]));
        repo.ok(&["land", "--onto", "feature"]);
        repo.ok(&["new", "--on", "main"]);
        if partial {
            repo.write("b", "second\nend\n");
            repo.write("mid", "staging\nCTX\nend\n");
        } else {
            repo.write(
                "a",
                if deleted {
                    "first\ncall\nend\n"
                } else {
                    "FIRST\ncall\nctx\nend\n"
                },
            );
        }
        repo.ok(&["land"]);
        let outcome = repo.ok(&["land", "--from", "feature", "--onto", "main"]);
        if deleted || partial {
            assert!(outcome.contains("conflicts in"));
        } else {
            assert!(outcome.contains("Landed"));
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read("a"), "FIRST\nend\n");
            assert_eq!(repo.read("dst"), "helper\ncall\nnew\nctx\nend\n");
        }
    }
}

#[test]
fn merging_targets_keeps_a_deleted_call_out_of_a_renamed_helper() {
    for (onward, reuse) in [(false, false), (true, false), (true, true)] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nend\n");
        let initial = if reuse {
            repo.write("out", "helper\nend\n");
            "helper\ncall\nend\n"
        } else if onward {
            "call\n"
        } else {
            "helper\nend\n"
        };
        repo.write("dst", initial);
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "feature", "--from", "main"]);
        repo.ok(&["new", "--on", "feature"]);
        repo.move_second_line("a", "dst", 2);
        repo.ok(&["land", "--onto", "feature"]);
        if onward {
            repo.move_second_line("dst", "out", if reuse { 2 } else { 1 });
            repo.ok(&["land", "--onto", "feature"]);
        }
        repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":"new"}]));
        repo.ok(&["land", "--onto", "feature"]);
        if reuse {
            fs::remove_file(repo.path("new")).expect("remove the old staging file");
            repo.ok(&["land", "--onto", "feature"]);
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"out","to":"new"}]));
            repo.ok(&["land", "--onto", "feature"]);
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", "first\nend\n");
        repo.ok(&["land"]);
        assert!(
            repo.ok(&["land", "--from", "feature", "--onto", "main"])
                .contains("conflicts in")
        );
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("dst"), initial);
        assert_eq!(repo.read("a"), "first\nend\n");
    }
}

#[test]
fn merging_targets_keeps_an_unrelated_edit_after_the_move_source_is_deleted() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "helper\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["new", "--on", "feature"]);
    repo.move_second_line("src", "dst", 2);
    repo.ok(&["land", "--onto", "feature"]);
    fs::remove_file(repo.path("src")).expect("remove the old file");
    repo.ok(&["land", "--onto", "feature"]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("dst", "helper\nend\nfooter\n");
    repo.ok(&["land"]);
    assert!(
        repo.ok(&["land", "--from", "feature", "--onto", "main"])
            .contains("Landed")
    );
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("dst"), "helper\ncall\nend\nfooter\n");
    assert!(!repo.path("src").exists());
}

#[test]
fn a_batched_move_keeps_the_replaced_line_when_other_lines_shift() {
    let movement = |start: u64| serde_json::json!({"op":"move","from":"c","range":{"start":start,"count":1},"to":"a","before":2});
    let edit = |start: u64, count: u64, text: &str| serde_json::json!({"op":"replace","path":"a","range":{"start":start,"count":count},"text":text});
    for (middle, batch) in [
        (
            "ctx\n",
            vec![movement(4), edit(2, 1, "extra\ncall\n"), edit(4, 1, "")],
        ),
        (
            "ctx\n",
            vec![movement(4), edit(2, 1, "call\nctx\n"), edit(4, 2, "")],
        ),
        (
            "",
            vec![
                movement(2),
                edit(3, 1, ""),
                serde_json::json!({"op":"rename","from":"a","to":"renamed"}),
            ],
        ),
        ("call\n", vec![movement(2), edit(4, 1, "")]),
        ("ctx\n", vec![movement(2), edit(3, 2, "ctx\n")]),
        ("", vec![movement(2), edit(3, 0, "new\n"), edit(4, 1, "")]),
        (
            "ctx\n",
            vec![
                edit(2, 1, ""),
                movement(2),
                serde_json::json!({"op":"move","from":"c","range":{"start":2,"count":1},"to":"a","before":3}),
                edit(4, 1, ""),
            ],
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", &format!("first\ncall\n{middle}end\n"));
        repo.write("c", "third\ncall\nctx\nother\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.apply_operations(serde_json::Value::Array(batch));
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", &format!("first\n{middle}end\n"));
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("c"), "third\ncall\nctx\nother\nend\n");
    }
}

#[test]
fn a_batched_move_cannot_overlap_a_shorter_replacement() {
    for shorten in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nctx\nend\n");
        repo.write("b", "second\ncall\nend\n");
        repo.write("c", "third\ncall\nctx\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        let replace = |from: &str, count: u64| {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":from,"range":{"start":2,"count":count},"to":"a","before":2},
                {"op":"replace","path":"a","range":{"start":2 + count,"count":count},"text":""}
            ]));
        };
        replace("c", 2);
        if shorten {
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"a","range":{"start":3,"count":1},"text":""}
            ]));
        }
        repo.ok(&["new", "--on", "main"]);
        replace("b", 1);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("c"), "third\ncall\nctx\nend\n");
    }
}

#[test]
fn a_batched_move_cannot_replace_the_same_line_as_two_earlier_landings() {
    let repo = Repo::new();
    repo.write("a", "first\nother\ncall\nend\n");
    repo.write("b", "second\nother\ncall\nend\n");
    repo.write("c", "third\ncall\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    let delete =
        serde_json::json!({"op":"replace","path":"a","range":{"start":4,"count":1},"text":""});
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"c","range":{"start":2,"count":1},"to":"a","before":3},
        delete,
        {"op":"replace","path":"a","range":{"start":1,"count":1},"text":"FIRST\n"}
    ]));
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"b","range":{"start":2,"count":1},"to":"a","before":2},
        {"op":"move","from":"b","range":{"start":2,"count":1},"to":"a","before":4}
    ]));
    repo.ok(&["land"]);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"a","range":{"start":3,"count":1},"text":""},
        delete
    ]));
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
    assert_eq!(repo.read("c"), "third\ncall\nend\n");
}

#[test]
fn recorded_transfers_dispute_a_replacement_completed_in_a_later_plan() {
    let repo = Repo::new();
    for file in ["a", "b", "c"] {
        repo.write(file, &format!("{file}\ncall\nend\n"));
    }
    repo.write("u", "one\nitem\nend\n");
    repo.write("v", "alpha\nend\n");
    repo.ok(&["land"]);
    let replace =
        serde_json::json!({"op":"replace","path":"a","range":{"start":3,"count":1},"text":""});
    let staged = repo.change();
    repo.move_second_line("b", "a", 2);
    repo.apply_operations(serde_json::json!([replace]));
    repo.ok(&["new", "--on", "main"]);
    let batch = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"c","range":{"start":2,"count":1},"to":"a","before":2},
        replace
    ]));
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &batch, &staged])
            .contains("competing transfer")
    );
    repo.ok(&["edit", &batch]);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"u","range":{"start":2,"count":1},"text":"edited\n"}
    ]));
    repo.move_second_line("u", "v", 2);
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["land", &staged]);
    assert!(repo.ok(&["land", &batch]).contains("conflicts in"));
}

#[test]
fn recorded_transfers_keep_their_input_across_later_plans() {
    let rename = serde_json::json!({"op":"rename","from":"a","to":"renamed"});
    let move_item = |to: &str| serde_json::json!({"op":"move","from":"u","range":{"start":2,"count":1},"to":to,"before":1});
    let edit = serde_json::json!({"op":"replace","path":"u","range":{"start":2,"count":1},"text":"edited\n"});
    for (deleted, remaining, header, steps) in [
        ("a", "first\nctx\nend\n", true, vec![rename.clone()]),
        ("c", "third\npad\nend\n", true, vec![move_item("v")]),
        ("a", "first\nctx\nend\n", true, vec![move_item("a")]),
        (
            "a",
            "first\nctx\nend\n",
            true,
            vec![edit.clone(), move_item("v")],
        ),
        (
            "a",
            "first\nctx\nend\n",
            false,
            vec![rename, edit, move_item("v")],
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nctx\nend\n");
        repo.write("c", "third\ncall\npad\nend\n");
        repo.write("u", "one\nitem\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        let line = if header { 3 } else { 2 };
        let mut plan = vec![];
        if header {
            plan.push(serde_json::json!({"op":"replace","path":"a","range":{"start":1,"count":0},"text":"import\n"}));
        }
        plan.extend([
            serde_json::json!({"op":"move","from":"c","range":{"start":2,"count":1},"to":"a","before":line}),
            serde_json::json!({"op":"replace","path":"a","range":{"start":line + 1,"count":1},"text":""}),
        ]);
        repo.apply_operations(serde_json::Value::Array(plan));
        for step in steps {
            repo.apply_operations(serde_json::json!([step]));
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write(deleted, remaining);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("u"), "one\nitem\nend\n");
    }
}

#[test]
fn recorded_transfers_keep_the_edit_carried_by_a_clean_pull() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.write("other", "second\nCALL\nend\n");
    repo.ok(&["land"]);
    let pending = repo.change();
    repo.move_second_line("src", "dst", 2);
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "start\nCALL\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &pending]);
    assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
    assert_eq!(repo.read("dst"), "head\nCALL\nbody\nend\n");
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":4,"count":1},"text":"END\n"}
    ]));
    repo.ok(&["new", "--on", "main"]);
    repo.move_second_line("other", "dst", 2);
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
    assert_eq!(repo.read("src"), "start\nCALL\nend\n");
}

#[test]
fn recorded_transfers_keep_the_new_destination_when_plans_need_different_inputs() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nctx\nend\n");
    repo.write("b", "second\ncall\nend\n");
    repo.write("src", "start\nitem\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.ok(&["land"]);
    let pending = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"b","range":{"start":2,"count":1},"to":"a","before":2},
        {"op":"replace","path":"a","range":{"start":3,"count":1},"text":""},
        {"op":"replace","path":"src","range":{"start":2,"count":1},"text":"edited\n"}
    ]));
    repo.move_second_line("src", "dst", 2);
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":"renamed"}]));
    repo.ok(&["land"]);
    repo.ok(&["edit", &pending]);
    assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
    assert_eq!(repo.read("renamed"), "head\nedited\nbody\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "start\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
    assert_eq!(repo.read("renamed"), "head\nbody\nend\n");
}

#[test]
fn recorded_transfers_distinguish_a_shared_move_from_a_reordered_copy() {
    for (move_first, extra) in [(true, false), (false, false), (false, true)] {
        let repo = Repo::new();
        repo.write("src", "start\ncall\nend\n");
        repo.write("dst", "head\nbody\ncall\nend\n");
        repo.write("other", "start\nfee\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.move_second_line("src", "dst", 2);
        repo.ok(&["new", "--on", "main"]);
        let reorder = repo.change();
        repo.write("src", "start\nend\n");
        repo.write("dst", "head\ncall\nbody\nend\n");
        repo.write("note", "edited\n");
        if extra {
            repo.move_second_line("other", "dst", 5);
        }
        repo.ok(&["new", "--on", "main"]);
        let [first, second] = if move_first {
            [mover, reorder]
        } else {
            [reorder, mover]
        };
        repo.ok(&["land", &first]);
        assert!(repo.ok(&["land", &second]).contains("conflicts in"));
    }
}

#[test]
fn recorded_transfers_match_the_moved_line_after_a_header_shifts_the_gap() {
    for (source, shared) in [("src", false), ("src", true), ("other", false)] {
        let repo = Repo::new();
        repo.write("src", "start\ncall\nend\n");
        repo.write("other", "start\ncall\nend\n");
        repo.write("dst", "head\nbody\nnext\nend\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        if shared || source == "other" {
            repo.move_second_line("src", "dst", 2);
        } else {
            repo.write("src", "start\nend\n");
            repo.write("dst", "head\nbody\nnext\nEND\n");
        }
        repo.write("note", "pending\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("dst", "intro\nheader\nhead\nbody\nnext\nend\n");
        repo.ok(&["land"]);
        let mut plan = vec![
            serde_json::json!({"op":"move","from":source,"range":{"start":2,"count":1},"to":"dst","before":4}),
            serde_json::json!({"op":"replace","path":"dst","range":{"start":7,"count":1},"text":"END\n"}),
        ];
        if source == "other" {
            plan.push(serde_json::json!({"op":"replace","path":"src","range":{"start":2,"count":1},"text":""}));
        }
        repo.apply_operations(serde_json::Value::Array(plan));
        repo.ok(&["land"]);
        assert_eq!(
            repo.ok(&["land", &pending]).contains("conflicts in"),
            !shared
        );
        assert_eq!(
            repo.read("dst"),
            "intro\nheader\nhead\ncall\nbody\nnext\nEND\n"
        );
    }
}

#[test]
fn recorded_transfers_dispute_the_same_replacement_after_a_header_shifts_it() {
    for destination in ["a", "renamed"] {
        let repo = Repo::new();
        for file in ["a", "b", "c"] {
            repo.write(file, &format!("{file}\ncall\nend\n"));
        }
        repo.ok(&["land"]);
        let replace = |from: &str, to: &str, line: u64| {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":from,"range":{"start":2,"count":1},"to":to,"before":line},
                {"op":"replace","path":to,"range":{"start":line + 1,"count":1},"text":""}
            ]));
        };
        let pending = repo.change();
        replace("c", "a", 2);
        repo.ok(&["new", "--on", "main"]);
        if destination == "a" {
            repo.write("a", "intro\nheader\na\ncall\nend\n");
        } else {
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"a","to":destination},
                {"op":"replace","path":destination,"range":{"start":1,"count":0},"text":"intro\nheader\n"}
            ]));
        }
        repo.ok(&["land"]);
        replace("b", destination, 4);
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
        assert_eq!(repo.read("c"), "c\ncall\nend\n");
    }
}

#[test]
fn recorded_transfers_follow_a_manual_swap_even_when_the_names_return() {
    enum Prior {
        None,
        Move,
        SwapAndMove,
        SavedSwap,
        SwapBetweenTransfers,
        ShiftedSwap,
        SavedSteps,
        RecordedSwap,
        PulledSwap { with_move: bool },
        TemporaryOccupant,
        Shared,
        Recreated,
    }
    for prior in [
        Prior::None,
        Prior::Move,
        Prior::SwapAndMove,
        Prior::SavedSwap,
        Prior::SwapBetweenTransfers,
        Prior::ShiftedSwap,
        Prior::SavedSteps,
        Prior::RecordedSwap,
        Prior::PulledSwap { with_move: false },
        Prior::PulledSwap { with_move: true },
        Prior::TemporaryOccupant,
        Prior::Shared,
        Prior::Recreated,
    ] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nctx\nend\n");
        repo.write("b", "first\ncall\nother\nend\n");
        repo.write("c", "third\ncall\npad\nend\n");
        let between = matches!(prior, Prior::SwapBetweenTransfers | Prior::ShiftedSwap);
        if between {
            repo.write("u", "unrelated\noriginal\nend\n");
        }
        repo.ok(&["land"]);
        if matches!(prior, Prior::Shared | Prior::Recreated) {
            repo.ok(&["target", "new", "shared", "--from", "main"]);
            repo.ok(&["new", "--on", "shared"]);
            for (from, to) in [("b", "x"), ("x", "b")] {
                if from == "x" && matches!(prior, Prior::Recreated) {
                    fs::remove_file(repo.path("x")).expect("remove original");
                    repo.ok(&["land", "--onto", "shared"]);
                    repo.write("b", "first\ncall\nother\nend\n");
                } else {
                    repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
                }
                repo.ok(&["land", "--onto", "shared"]);
            }
            repo.write("note", "independent\n");
            repo.ok(&["land", "--onto", "shared"]);
            repo.ok(&["new", "--on", "shared"]);
        }
        let pending = repo.change();
        repo.write("b", "first\nCALL\nother\nend\n");
        repo.ok(&["new", "--on", "main"]);
        if between {
            repo.move_second_line("c", "dst", 1);
        }
        let round_trip = matches!(prior, Prior::SwapAndMove);
        let swap = || {
            for (from, to) in [("a", "tmp"), ("b", "a"), ("tmp", "b")] {
                fs::rename(repo.path(from), repo.path(to)).expect("swap files");
                if matches!(prior, Prior::SavedSteps) {
                    repo.ok(&["record"]);
                } else if !round_trip
                    && !between
                    && !matches!(prior, Prior::SavedSwap | Prior::PulledSwap { .. })
                {
                    repo.ok(&["land"]);
                }
            }
            if let Prior::PulledSwap { with_move } = prior {
                let undo = repo.change();
                repo.ok(&["record"]);
                if with_move {
                    repo.move_second_line("c", "dst", 1);
                } else {
                    repo.apply_operations(serde_json::json!([
                        {"op":"replace","path":"a","range":{"start":1,"count":0},"text":"header\n"}
                    ]));
                }
                repo.ok(&["new", "--on", "main"]);
                repo.write("note", "independent\n");
                repo.ok(&["land"]);
                repo.ok(&["edit", &undo]);
                repo.ok(&["pull"]);
                if !with_move {
                    repo.apply_operations(serde_json::json!([{"op":"rename","from":"b","to":"z"}]));
                }
                repo.ok(&["land"]);
            } else if matches!(prior, Prior::SavedSwap) || between {
                if matches!(prior, Prior::ShiftedSwap) {
                    repo.write("u", "unrelated\nedited\nend\n");
                }
                repo.ok(&["record"]);
                if matches!(prior, Prior::SwapBetweenTransfers) {
                    fs::rename(repo.path("u"), repo.path("x")).expect("independent rename");
                    repo.ok(&["record"]);
                } else if matches!(prior, Prior::ShiftedSwap) {
                    repo.move_second_line("u", "x", 1);
                }
                repo.write("a", "intro\nfirst\ncall\nother\nend\n");
                repo.ok(&["land"]);
            } else if matches!(prior, Prior::SavedSteps) {
                repo.write("a", "first\ncall\nother\nEND\n");
                repo.write("b", "first\ncall\nctx\nEND\n");
                repo.ok(&["record"]);
                repo.move_second_line("c", "dst", 1);
                repo.ok(&["land"]);
            } else if round_trip {
                repo.ok(&["land"]);
            }
        };
        if round_trip {
            swap();
        }
        if matches!(prior, Prior::RecordedSwap | Prior::PulledSwap { .. }) {
            repo.apply_operations(serde_json::json!([
                {"op":"rename","from":"a","to":"tmp"},
                {"op":"rename","from":"b","to":"a"},
                {"op":"rename","from":"tmp","to":"b"}
            ]));
            repo.ok(&["land"]);
        }
        if matches!(prior, Prior::Move) || round_trip {
            repo.replace_second_line_with_move("c", "a");
            repo.ok(&["land"]);
        }
        if matches!(
            prior,
            Prior::TemporaryOccupant | Prior::Shared | Prior::Recreated
        ) {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"b","to":"tmp"}]));
            repo.ok(&["land"]);
            fs::rename(repo.path("a"), repo.path("b")).expect("occupy b");
            repo.ok(&["land"]);
            fs::remove_file(repo.path("b")).expect("remove temporary occupant");
            repo.ok(&["land"]);
            fs::rename(repo.path("tmp"), repo.path("b")).expect("restore b");
            repo.ok(&["land"]);
        } else {
            swap();
        }
        if matches!(prior, Prior::Shared | Prior::Recreated) {
            repo.ok(&["land", "--from", "shared", "--onto", "main"]);
        }
        assert!(
            repo.ok(&["land", &pending, "--onto", "main"])
                .contains("conflicts in")
        );
    }
}

#[test]
fn recorded_transfers_follow_mixed_rename_chains() {
    let cycle = [("c", "b"), ("tmp", "c")];
    let reuse = [("a", "c"), ("tmp", "b")];
    for (tail, recorded) in [
        (cycle, &[0][..]),
        (cycle, &[3]),
        (reuse, &[2]),
        (reuse, &[0, 2]),
    ] {
        let repo = Repo::new();
        for name in ["a", "b"].into_iter().chain((tail == cycle).then_some("c")) {
            repo.write(name, &format!("{name}\nshared\nend\n"));
        }
        repo.write("u", "unrelated\n");
        repo.ok(&["land"]);
        let edit = repo.change();
        repo.write("b", "b\nshared\ndraft\n");
        repo.ok(&["new", "--on", "main"]);
        if recorded == [2] {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"u","to":"x"}]));
        }
        for (i, (from, to)) in [("a", "tmp"), ("b", "a")]
            .into_iter()
            .chain(tail)
            .enumerate()
        {
            if recorded.contains(&i) {
                repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
            } else {
                fs::rename(repo.path(from), repo.path(to)).expect("rename file");
            }
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &edit]).contains("conflicts in b"));
        let original = if tail == cycle { "c" } else { "a" };
        assert_eq!(repo.read("b"), format!("{original}\nshared\nend\n"));
    }
}

#[test]
fn recorded_transfers_check_the_old_destination_before_and_after_combine() {
    let rename = |from, to| serde_json::json!({"op":"rename","from":from,"to":to});
    let footer = serde_json::json!({"op":"replace","path":"src","range":{"start":3,"count":1},"text":"END\n"});
    let header =
        serde_json::json!({"op":"replace","path":"dst","range":{"start":1,"count":0},"text":"H\n"});
    let independent = serde_json::json!({"op":"move","from":"u","range":{"start":2,"count":1},"to":"v","before":2});
    let via_middle = |to| {
        vec![
            serde_json::json!([rename(to, "middle")]),
            serde_json::json!([rename("middle", "final")]),
        ]
    };
    let remove_header = vec![serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":1,"count":1},"text":""},
        rename("dst", "final")
    ])];
    for (from, to, combine, line, steps, follow_up) in [
        (
            "source",
            "destination",
            false,
            2,
            vec![
                rename("src", "source"),
                rename("dst", "destination"),
                independent,
            ],
            vec![],
        ),
        (
            "source",
            "dst",
            true,
            2,
            vec![rename("src", "source")],
            via_middle("dst"),
        ),
        (
            "src",
            "destination",
            true,
            2,
            vec![footer, rename("dst", "destination")],
            via_middle("destination"),
        ),
        (
            "src",
            "dst",
            false,
            3,
            vec![header.clone()],
            remove_header.clone(),
        ),
        ("src", "dst", true, 3, vec![header], remove_header),
    ] {
        let repo = Repo::new();
        repo.write("src", "start\ncall\nend\n");
        repo.write("dst", "head\ncall\nend\n");
        repo.write("u", "start\nitem\nend\n");
        repo.write("v", "head\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.apply_operations(steps.into());
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":from,"range":{"start":2,"count":1},"to":to,"before":line},
            {"op":"replace","path":to,"range":{"start":line + 1,"count":1},"text":""}
        ]));
        for plan in follow_up {
            repo.apply_operations(plan);
        }
        if combine {
            repo.ok(&["new", "--on", "main"]);
            let other = repo.change();
            repo.write("note", "independent\n");
            repo.ok(&["new", "--on", "main"]);
            repo.ok(&["combine", &mover, &other]);
        }
        let pending = repo.change();
        repo.ok(&["new", "--on", "main"]);
        repo.write("dst", "head\nend\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
    }
}

#[test]
fn recorded_transfers_keep_an_earlier_rename_through_independent_moves() {
    for (refill, another_move) in [(false, true), (true, true), (true, false)] {
        let repo = Repo::new();
        repo.write("a", "alpha\n");
        repo.write("src", "start\ncall\nend\n");
        repo.write("other", "start\nitem\nend\n");
        repo.ok(&["land"]);
        let pending = repo.change();
        rename_file(&repo, "a", "tmp");
        repo.apply_operations(serde_json::json!([
            {"op":"rename","from":"tmp","to":"sub/middle"},
            {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":1}
        ]));
        let destination = if another_move {
            rename_file(&repo, "sub/middle", "sub/final");
            "sub/final"
        } else {
            "sub/middle"
        };
        if refill {
            repo.write("tmp", "alpha\n");
            if another_move {
                repo.write("sub/middle", "new\n");
            }
        }
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"other","range":{"start":2,"count":1},"to":"second","before":1}
        ]));
        repo.ok(&["new", "--on", "main"]);
        if refill {
            repo.write("a", "edited\n");
            repo.ok(&["land"]);
            assert!(repo.ok(&["land", &pending]).contains("Landed"));
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read(destination), "edited\n");
            assert_eq!(repo.read("tmp"), "alpha\n");
            if another_move {
                assert_eq!(repo.read("sub/middle"), "new\n");
            }
        } else {
            fs::remove_file(repo.path("a")).expect("delete file");
            repo.ok(&["land"]);
            assert!(repo.ok(&["land", &pending]).contains("conflicts in"));
        }
    }
}

#[test]
fn recorded_transfers_protect_a_replacement_across_destination_renames() {
    for manual in [false, true] {
        let repo = Repo::new();
        repo.write("src", "start\ncall\nend\n");
        repo.write("dst", "head\ncall\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.replace_second_line_with_move("src", "dst");
        let rename = |from: &str, to: &str| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
            repo.ok(&["land"]);
        };
        repo.ok(&["new", "--on", "main"]);
        if !manual {
            rename("dst", "middle");
        }
        let deletion = repo.change();
        repo.write(if manual { "dst" } else { "middle" }, "head\nend\n");
        repo.ok(&["new", "--on", "main"]);
        if !manual {
            rename("middle", "final");
        }
        assert!(repo.ok(&["land", &mover]).contains("Landed"));
        if manual {
            repo.ok(&["new", "--on", "main"]);
            fs::rename(repo.path("dst"), repo.path("final")).expect("rename destination");
            repo.ok(&["land"]);
        }
        assert!(repo.ok(&["land", &deletion]).contains("conflicts in"));
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("final"), "head\ncall\nend\n");
    }
}

#[test]
fn recorded_transfers_check_a_deletion_based_on_another_targets_rename() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\ncall\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "side", "--from", "main"]);
    repo.ok(&["new", "--on", "side"]);
    repo.write("note", "related targets\n");
    repo.ok(&["land", "--onto", "side"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["land", "--from", "side", "--onto", "feature"]);
    repo.ok(&["new", "--on", "feature"]);
    repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":"new"}]));
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"note","range":{"start":1,"count":1},"text":"updated\n"}
    ]));
    repo.ok(&["land", "--onto", "feature"]);
    let deletion = repo.change();
    repo.write("new", "head\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.replace_second_line_with_move("src", "dst");
    repo.ok(&["land"]);
    repo.ok(&["land", "--from", "side", "--onto", "main"]);
    assert!(
        repo.ok(&["land", "--from", "feature", "--onto", "main"])
            .contains("Landed")
    );
    assert!(
        repo.ok(&["land", &deletion, "--onto", "main"])
            .contains("conflicts in")
    );
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("new"), "head\ncall\nend\n");
}

#[test]
fn recorded_transfers_follow_a_name_inherited_from_another_branch() {
    for other in [
        None,
        Some("new"),
        Some("other"),
        Some("recorded"),
        Some("overwrite"),
    ] {
        let repo = Repo::new();
        repo.write("src", "start\ncall\nend\n");
        repo.write("dst", "head\ncall\nend\n");
        if let Some(other) = other {
            repo.write("note", "note\n");
            if other == "overwrite" {
                repo.write("new", "old contents\n");
            }
            repo.write(other, "other\ncall\nend\n");
        }
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "side", "--from", "main"]);
        if other == Some("recorded") {
            fs::rename(repo.path("dst"), repo.path("new")).expect("rename destination");
            repo.apply_operations(
                serde_json::json!([{"op":"rename","from":"recorded","to":"dst"}]),
            );
            repo.ok(&["land"]);
        } else if let Some(other) = other {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"note","to":"log"}]));
            fs::rename(repo.path("dst"), repo.path("temp")).expect("save destination");
            fs::rename(repo.path(other), repo.path("dst")).expect("take its name");
            fs::rename(repo.path("temp"), repo.path("new")).expect("restore destination");
            repo.ok(&["land"]);
        } else {
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            repo.ok(&["new", "--on", "feature"]);
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":"new"}]));
            repo.ok(&["land", "--onto", "feature"]);
            repo.ok(&["new", "--on", "side"]);
            repo.write("note", "side\n");
            repo.ok(&["land", "--onto", "side"]);
            for target in ["feature", "side"] {
                repo.ok(&["land", "--from", target, "--onto", "main"]);
            }
        }
        repo.ok(&["new", "--on", "main"]);
        let deletion = repo.change();
        repo.write("new", "head\nend\n");
        repo.ok(&["new", "--on", "side"]);
        repo.replace_second_line_with_move("src", "dst");
        repo.ok(&["land", "--onto", "side"]);
        if other.is_none() {
            repo.ok(&["land", "--from", "feature", "--onto", "side"]);
        }
        let merge = repo.ok(&["land", "--from", "side", "--onto", "main"]);
        assert!(merge.contains("Landed"), "{merge}");
        assert!(
            repo.ok(&["land", &deletion, "--onto", "main"])
                .contains("conflicts in new")
        );
    }
}

#[test]
fn merging_targets_keeps_a_move_hidden_by_a_later_plan_and_landing() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.write("other", "start\nextra\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["new", "--on", "feature"]);
    repo.move_second_line("src", "dst", 2);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":3,"count":0},"text":"mid\n"},
        {"op":"move","from":"other","range":{"start":2,"count":1},"to":"dst","before":3}
    ]));
    repo.ok(&["land", "--onto", "feature"]);
    repo.write("note", "unrelated");
    repo.ok(&["land", "--onto", "feature"]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "start\nend\n");
    repo.ok(&["land"]);
    assert!(
        repo.ok(&["land", "--from", "feature", "--onto", "main"])
            .contains("conflicts in")
    );
    assert_eq!(repo.read("dst"), "head\nbody\nend\n");
}

#[test]
fn recorded_transfers_check_a_file_renamed_by_hand_before_a_move() {
    enum Route {
        Manual,
        Separate,
        Pending,
        Saved,
        Gap,
        ManualGap,
        CombinedGap,
        TemporaryGap,
    }
    for route in [
        Route::Manual,
        Route::Separate,
        Route::Pending,
        Route::Saved,
        Route::Gap,
        Route::ManualGap,
        Route::CombinedGap,
        Route::TemporaryGap,
    ] {
        let repo = Repo::new();
        for name in ["src", "other", "dst"] {
            repo.write(name, &format!("{name}\ncall\nend\n"));
        }
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "side", "--from", "main"]);
        let deletion = repo.change();
        repo.write("dst", "dst\nend\n");
        repo.ok(&["new", "--on", "main"]);
        fs::rename(repo.path("dst"), repo.path("middle")).expect("rename destination");
        let rename = |from: &str, to: &str| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
        };
        let mut middle = "middle";
        if matches!(
            route,
            Route::ManualGap | Route::CombinedGap | Route::TemporaryGap
        ) {
            if matches!(route, Route::ManualGap) {
                repo.ok(&["record"]);
            }
            repo.write(middle, "dst\nend\n");
            repo.ok(&["record"]);
            if matches!(route, Route::TemporaryGap) {
                rename(middle, "temporary");
                middle = "temporary";
            }
            repo.move_second_line("src", middle, 2);
        } else if matches!(route, Route::Gap) {
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"middle","range":{"start":2,"count":1},"text":""}
            ]));
            repo.move_second_line("src", "middle", 2);
        } else {
            repo.replace_second_line_with_move("src", "middle");
        }
        let mut destination = "new";
        match route {
            Route::Manual => {
                fs::rename(repo.path("middle"), repo.path("new")).expect("rename after the move");
            }
            Route::Separate => {
                repo.ok(&["land"]);
                rename("middle", "new");
            }
            Route::Pending | Route::ManualGap | Route::CombinedGap | Route::TemporaryGap => {
                rename(middle, "new");
                let mover = repo.change();
                repo.ok(&["land", &deletion]);
                assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
                continue;
            }
            Route::Saved | Route::Gap => {
                rename("middle", "new");
                repo.write("note", "independent\n");
                repo.ok(&["record"]);
                destination = "last";
                rename("new", destination);
            }
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &deletion]).contains("conflicts in"));
        repo.ok(&["new", "--on", "side"]);
        repo.replace_second_line_with_move("other", "dst");
        repo.ok(&["land", "--onto", "side"]);
        let merge = repo.ok(&["land", "--from", "side", "--onto", "main"]);
        assert!(merge.contains("conflicts in"), "{merge}");
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read(destination), "dst\ncall\nend\n");
        assert_eq!(repo.read("other"), "other\ncall\nend\n");
    }
}

#[test]
fn merging_targets_keeps_a_replacement_through_successive_renames() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("other", "other\ncall\nend\n");
    repo.write("dst", "head\ncall\nend\n");
    repo.write("note", "note\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "side", "--from", "main"]);
    repo.ok(&["target", "new", "competing", "--from", "main"]);
    repo.replace_second_line_with_move("src", "dst");
    repo.apply_operations(serde_json::json!([{"op":"rename","from":"note","to":"log"}]));
    repo.ok(&["land"]);
    for (target, from, to) in [("side", "dst", "middle"), ("next", "middle", "new")] {
        repo.ok(&["new", "--on", target]);
        repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
        repo.ok(&["land", "--onto", target]);
        if target == "side" {
            repo.ok(&["target", "new", "next", "--from", "side"]);
        }
        let merge = repo.ok(&["land", "--from", target, "--onto", "main"]);
        assert!(merge.contains("Landed"), "{merge}");
    }
    repo.ok(&["new", "--on", "competing"]);
    repo.replace_second_line_with_move("other", "dst");
    repo.ok(&["land", "--onto", "competing"]);
    let merge = repo.ok(&["land", "--from", "competing", "--onto", "main"]);
    assert!(merge.contains("conflicts in"), "{merge}");
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("new"), "head\ncall\nend\n");
    assert_eq!(repo.read("other"), "other\ncall\nend\n");
    assert_eq!(repo.read("src"), "start\nend\n");
}

#[test]
fn merging_targets_keeps_one_move_when_the_rename_landed_in_different_orders() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    for (target, destination) in [("feature", "new"), ("main", "dst")] {
        repo.ok(&["new", "--on", target]);
        let rename = |from, to| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
            repo.ok(&["land", "--onto", target]);
        };
        if destination == "new" {
            rename("dst", "temporary");
            rename("temporary", "new");
        }
        repo.move_second_line("src", destination, 2);
        repo.ok(&["land", "--onto", target]);
        if destination == "dst" {
            rename("dst", "new");
        }
    }
    assert!(
        repo.ok(&["land", "--from", "feature", "--onto", "main"])
            .contains("Landed")
    );
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("new"), "head\ncall\nbody\nend\n");
    assert_eq!(repo.read("src"), "start\nend\n");
}

#[test]
fn recorded_transfers_protect_a_gap_filled_after_a_deletion() {
    enum Save {
        Together,
        LandMove,
        PullCopy,
        SplitCopy,
        LandCopy,
        LandBeforeRewrite(&'static str),
        RebaseRename { draft: bool },
        MatchingRenames,
    }
    enum Block {
        One,
        Two,
        EditedPair,
        SavedDeletion,
        Edited,
        Shifted,
        SourceEdit,
        DestinationEdit,
        Rebased,
        EditedBeforePull,
        Reordered,
    }
    let replace = |count, text| {
        serde_json::json!([
            {"op":"replace","path":"dst","range":{"start":2,"count":count},"text":text}
        ])
    };
    for (move_first, count, text, rename, moved) in [
        (false, 1, "", true, Block::One),
        (true, 1, "", true, Block::One),
        (true, 2, "", false, Block::One),
        (true, 1, "marker\n", true, Block::One),
        (false, 1, "", true, Block::Two),
        (true, 1, "", true, Block::Two),
        (true, 1, "", false, Block::EditedPair),
        (true, 1, "", false, Block::SavedDeletion),
        (true, 1, "", false, Block::Edited),
        (true, 1, "", false, Block::Shifted),
        (true, 1, "", false, Block::SourceEdit),
        (true, 1, "", false, Block::DestinationEdit),
        (true, 1, "", true, Block::Rebased),
        (true, 1, "", false, Block::EditedBeforePull),
        (true, 1, "", false, Block::Reordered),
    ] {
        let repo = Repo::new();
        let line = if matches!(moved, Block::Edited | Block::Shifted | Block::Reordered) {
            "oldcall"
        } else {
            "call"
        };
        if matches!(moved, Block::EditedPair) {
            repo.write("src", "start\noldcall\noldcontext\nend\n");
        } else {
            repo.write("src", &format!("start\n{line}\ncontext\nend\n"));
        }
        if matches!(moved, Block::SavedDeletion) {
            repo.write("note", "independent\n");
        }
        repo.write("dst", "head\ncall\ncontext\nend\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        if matches!(moved, Block::SavedDeletion) {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"note","to":"other"}]));
            repo.write("dst", "head\ncontext\nend\n");
            repo.ok(&["record"]);
        } else {
            repo.apply_operations(replace(count, text));
        }
        match moved {
            Block::Edited | Block::Shifted | Block::Reordered => {
                let shifted = matches!(moved, Block::Shifted);
                let before = if shifted || matches!(moved, Block::Reordered) {
                    3
                } else {
                    2
                };
                let mut steps = vec![
                    serde_json::json!({"op":"replace","path":"src","range":{"start":2,"count":1},"text":"call\n"}),
                    serde_json::json!({"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":before}),
                ];
                if shifted {
                    steps.extend([
                        serde_json::json!({"op":"replace","path":"dst","range":{"start":2,"count":1},"text":""}),
                        serde_json::json!({"op":"replace","path":"dst","range":{"start":3,"count":1},"text":"context\noldcall\nend\n"}),
                    ]);
                }
                repo.apply_operations(steps.into());
                if matches!(moved, Block::Reordered) {
                    repo.apply_operations(replace(2, "call\ncontext\n"));
                }
            }
            Block::Two | Block::EditedPair => {
                let mut steps = Vec::new();
                if matches!(moved, Block::EditedPair) {
                    steps.push(serde_json::json!({"op":"replace","path":"src","range":{"start":2,"count":2},"text":"call\ncontext\n"}));
                }
                steps.extend([
                    serde_json::json!({"op":"move","from":"src","range":{"start":2,"count":2},"to":"dst","before":2}),
                    serde_json::json!({"op":"replace","path":"dst","range":{"start":4,"count":1},"text":""}),
                ]);
                repo.apply_operations(steps.into());
            }
            Block::One if !text.is_empty() => repo.replace_second_line_with_move("src", "dst"),
            Block::One | Block::SavedDeletion | Block::Rebased | Block::EditedBeforePull => {
                repo.move_second_line("src", "dst", 2);
            }
            Block::SourceEdit | Block::DestinationEdit => {
                repo.move_second_line("src", "dst", 2);
                if matches!(moved, Block::SourceEdit) {
                    repo.write("src", "header\nstart\ncontext\nend\n");
                } else {
                    repo.write("dst", "head\ncall\ncontext\nEND\n");
                }
                repo.ok(&["record"]);
            }
        }
        if matches!(moved, Block::EditedBeforePull) {
            repo.write("dst", "head\ncall\ncontext\nEND\n");
            repo.ok(&["record"]);
        }
        if matches!(moved, Block::Rebased | Block::EditedBeforePull) {
            repo.ok(&["new", "--on", "main"]);
            repo.write("note", "independent\n");
            repo.ok(&["land"]);
            repo.ok(&["edit", &mover]);
            repo.ok(&["pull"]);
            if matches!(moved, Block::EditedBeforePull) {
                repo.write("extra", "next save\n");
                repo.ok(&["record"]);
            }
        }
        if rename {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":"new"}]));
        }
        repo.ok(&["new", "--on", "main"]);
        let deletion = repo.change();
        repo.apply_operations(replace(1, ""));
        repo.ok(&["new", "--on", "main"]);
        let [first, second] = if move_first {
            [mover, deletion]
        } else {
            [deletion, mover]
        };
        assert!(repo.ok(&["land", &first]).contains("Landed"));
        assert!(repo.ok(&["land", &second]).contains("conflicts in"));
    }
    let repo = Repo::new();
    for name in ["one", "two"] {
        repo.write(name, &format!("{name}\nold\ncall\nend\n"));
    }
    repo.write("dst", "head\nleft\nmiddle\nright\ncontext\ntwo()\nend\n");
    repo.ok(&["land"]);
    let deletion = repo.change();
    repo.write("dst", "head\nleft\nmiddle\nright\ncontext\nend\n");
    repo.ok(&["record"]);
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":6,"count":1},"text":""}
    ]));
    for (name, before) in [("one", 2), ("two", 6)] {
        repo.apply_operations(serde_json::json!([
            {"op":"replace","path":name,"range":{"start":2,"count":2},"text":format!("prepare {name}\n{name}()\n")},
            {"op":"move","from":name,"to":"dst","range":{"start":2,"count":2},"before":before}
        ]));
    }
    repo.write(
        "dst",
        "head\nprepare one\nleft\none()\nmiddle\nprepare two\nright\ncontext\ntwo()\nend\n",
    );
    repo.ok(&["record"]);
    repo.write("note", "independent\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &deletion]).contains("conflicts in dst"));
    let repo = Repo::new();
    repo.write("src", "start\noldcall\nend\n");
    repo.write("dst", "first\ncontext\nmiddle\ncall\nend\n");
    repo.ok(&["land"]);
    let deletion = repo.change();
    repo.write("dst", "first\ncontext\nmiddle\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":4,"count":1},"text":""}
    ]));
    repo.move_second_line("src", "dst", 2);
    repo.write("dst", "FIRST\nCONTEXT\nmiddle\ncall\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &deletion]).contains("conflicts in dst"));
    for (before, count, save, edit_after) in [
        (1, 1, Save::Together, None),
        (2, 2, Save::Together, None),
        (2, 1, Save::LandMove, None),
        (2, 2, Save::Together, Some("extra\n")),
        (1, 2, Save::Together, Some("extra\n")),
        (2, 2, Save::Together, Some("oldcall\n")),
        (2, 2, Save::PullCopy, Some("extra\n")),
        (2, 2, Save::SplitCopy, Some("extra\n")),
        (2, 1, Save::LandCopy, Some("")),
        (3, 1, Save::LandBeforeRewrite("note"), Some("")),
        (3, 1, Save::LandBeforeRewrite("dst"), Some("")),
        (3, 1, Save::RebaseRename { draft: false }, Some("")),
        (3, 1, Save::RebaseRename { draft: true }, Some("")),
        (3, 1, Save::MatchingRenames, Some("")),
    ] {
        let repo = Repo::new();
        let (first, last) = edit_after.map_or(("oldcall\n", "oldextra"), |line| (line, "oldcall"));
        repo.write("src", &format!("start\n{first}{last}\nend\n"));
        let matching = matches!(save, Save::MatchingRenames);
        let rewrite = matches!(save, Save::LandBeforeRewrite(_) | Save::RebaseRename { .. });
        let rename = |from: &str, to: &str| {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
        };
        let path = if matching || matches!(save, Save::RebaseRename { draft: true }) {
            "temp"
        } else {
            "dst"
        };
        let header = if rewrite || matching {
            "head\nrep"
        } else {
            "head"
        };
        let original = format!("{header}\ncontext\ncall\nend\n");
        repo.write("dst", &original);
        if matches!(save, Save::LandBeforeRewrite("note")) {
            repo.write("note", "head\n");
        }
        repo.ok(&["land"]);
        if matches!(save, Save::LandCopy) {
            repo.ok(&["target", "new", "peer", "--from", "main"]);
        }
        let deletion = repo.change();
        repo.write("dst", &format!("{header}\ncontext\nend\n"));
        repo.ok(&["new", "--on", "main"]);
        let call = if rewrite || matching { 4 } else { 3 };
        repo.apply_operations(serde_json::json!([
            {"op":"replace","path":"dst","range":{"start":call,"count":1},"text":""}
        ]));
        let movement = serde_json::json!({"op":"move","from":"src","range":{"start":2,"count":count},"to":"dst","before":before});
        if edit_after.is_some() {
            repo.apply_operations(serde_json::json!([movement]));
            if matching {
                repo.ok(&["land"]);
                rename("dst", path);
            } else if rewrite {
                repo.ok(&["land"]);
                if path != "dst" {
                    rename("dst", "prior");
                    repo.ok(&["land"]);
                    rename("prior", path);
                }
                repo.apply_operations(serde_json::json!([
                    {"op":"replace","path":path,"range":{"start":before,"count":1},"text":"call\n"}
                ]));
                repo.write(path, &original);
                repo.ok(&["record"]);
            } else if matches!(save, Save::LandCopy) {
                repo.ok(&["land"]);
                repo.write("dst", &original);
                repo.ok(&["land"]);
            } else if !matches!(save, Save::SplitCopy) {
                repo.apply_operations(serde_json::json!([
                    {"op":"replace","path":"dst","range":{"start":before+1,"count":1},"text":"call\n"}
                ]));
            }
        } else {
            let text = if count == 2 {
                "extra\ncall\n"
            } else {
                "call\n"
            };
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"src","range":{"start":2,"count":count},"text":text},
                movement
            ]));
        }
        if matches!(save, Save::LandMove) {
            repo.ok(&["land"]);
        }
        let rest = edit_after.unwrap_or(if count == 2 { "extra\nadded\n" } else { "" });
        let copy = format!("{header}\n{rest}init\noldcall\ncontext\ncall\nend\n");
        if matching {
            repo.write(path, &format!("{header}\noldcall\ncontext\ncall\nend\n"));
        } else if rewrite || matches!(save, Save::LandCopy | Save::SplitCopy) {
            repo.write(path, &copy);
        } else {
            repo.write("dst", &format!("head\n{rest}context\ncall\nend\n"));
        }
        if matches!(save, Save::RebaseRename { .. } | Save::MatchingRenames) {
            let mover = repo.change();
            repo.ok(&["new", "--on", "main"]);
            if matches!(save, Save::RebaseRename { draft: true }) {
                repo.write("note", "independent\n");
            } else {
                rename("dst", "temp");
            }
            repo.ok(&["land"]);
            repo.ok(&["edit", &mover]);
            assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
            rename("temp", "dst");
        } else if rewrite || matches!(save, Save::PullCopy) {
            let mover = repo.change();
            let edit =
                |path: &str, line: &str| repo.write(path, &repo.read(path).replace("head", line));
            if let Save::LandBeforeRewrite(path) = save {
                edit(path, "mine");
            } else {
                repo.ok(&["record"]);
                repo.write("dst", &copy);
            }
            repo.ok(&["record"]);
            repo.ok(&["new", "--on", "main"]);
            if let Save::LandBeforeRewrite(path) = save {
                edit(path, "theirs");
            } else {
                repo.write("note", "independent\n");
            }
            repo.ok(&["land"]);
            repo.ok(&["edit", &mover]);
            if let Save::LandBeforeRewrite(path) = save {
                assert!(repo.ok(&["pull"]).contains(&format!("Conflicts: {path}")));
                let mut plan: serde_json::Value =
                    serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
                plan[0]["replacement"] = "resolved\n".into();
                let file = repo.config().join("choices");
                fs::write(&file, plan.to_string()).expect("write choices");
                repo.ok(&["resolve", "--plan", file.to_str().expect("path")]);
            } else {
                assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
            }
        }
        repo.ok(&["land"]);
        let result = repo.ok(&["land", &deletion]);
        if matching {
            assert!(result.contains("Landed"));
            repo.ok(&["new", "--on", "main"]);
            assert_eq!(repo.read("dst"), "head\nrep\noldcall\ncontext\nend\n");
        } else {
            assert!(result.contains("conflicts in dst"));
        }
        if matches!(save, Save::LandCopy) {
            repo.ok(&["land", &deletion, "--onto", "peer"]);
            for (from, to) in [("peer", "main"), ("main", "peer")] {
                assert!(
                    repo.ok(&["land", "--from", from, "--onto", to])
                        .contains("conflicts in dst")
                );
            }
        }
    }
    for (replace, copy, split) in [
        (true, false, false),
        (true, true, false),
        (false, true, false),
        (true, true, true),
    ] {
        let repo = Repo::new();
        let first = if replace { "rep" } else { "extra" };
        repo.write("src", &format!("start\n{first}\noldcall\nend\n"));
        repo.write("dst", "head\nrep\ncontext\ncall\nend\n");
        repo.ok(&["land"]);
        let deletion = repo.change();
        repo.write("dst", "head\nrep\ncontext\nend\n");
        repo.ok(&["new", "--on", "main"]);
        repo.apply_operations(serde_json::json!([
            {"op":"replace","path":"dst","range":{"start":4,"count":1},"text":""}
        ]));
        let path = if replace { "dst" } else { "tmp" };
        let before = if replace { 2 } else { 3 };
        let mut steps = Vec::new();
        if replace {
            steps.push(serde_json::json!({"op":"replace","path":"dst","range":{"start":2,"count":1},"text":""}));
        }
        steps.push(serde_json::json!({"op":"move","from":"src","range":{"start":2,"count":2},"to":"dst","before":before}));
        repo.apply_operations(steps.into());
        if !replace {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":path}]));
        }
        let expected = if split {
            repo.ok(&["land"]);
            "head\nrep\ninit\noldcall\ncontext\ncall\nend\n".to_owned()
        } else if copy {
            let prefix = if replace {
                "head\nrep"
            } else {
                "head\nrep\nextra"
            };
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":path,"range":{"start":before+1,"count":1},"text":"call\n"}
            ]));
            repo.write(path, &format!("{prefix}\ncontext\ncall\nend\n"));
            repo.ok(&["record"]);
            format!("{prefix}\ninit\noldcall\ncontext\ncall\nend\n")
        } else {
            "head\nREP\ncontext\ncall\nend\n".to_owned()
        };
        repo.write(path, &expected);
        if !replace {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":path,"to":"dst"}]));
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &deletion]).contains("conflicts in dst"));
        assert_eq!(repo.read("dst"), expected);
    }

    let repo = Repo::new();
    repo.write("src", "start\nrep\noldcall\nend\n");
    repo.write("dst", "head\nsep\nrep\ncontext\nend\n");
    repo.ok(&["land"]);
    let independent = repo.change();
    repo.write("dst", "HEAD\nsep\nrep\ncontext\nend\n");
    repo.ok(&["new", "--on", "main"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":3,"count":1},"text":""},
        {"op":"move","from":"src","range":{"start":2,"count":2},"to":"dst","before":3}
    ]));
    repo.write("dst", "head\nsep\nREP\noldcall\ncontext\nend\n");
    repo.ok(&["record"]);
    repo.ok(&["land", &independent]);
    assert!(repo.ok(&["land", &mover]).contains("Landed"));
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("dst"), "HEAD\nsep\nREP\noldcall\ncontext\nend\n");
    assert_eq!(repo.read("src"), "start\nend\n");

    let repo = Repo::new();
    let original = "head\ncall\ncontext\nend\n";
    repo.write("src", &format!("start\n{original}end\n"));
    repo.write("dst", original);
    repo.ok(&["land"]);
    let deletion = repo.change();
    repo.apply_operations(replace(1, ""));
    repo.ok(&["new", "--on", "main"]);
    fs::remove_file(repo.path("dst")).expect("remove destination");
    repo.ok(&["land"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"src","range":{"start":2,"count":4},"to":"dst","before":1}
    ]));
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &deletion]).contains("conflicts in dst"));
    assert_eq!(repo.read("dst"), original);
}

#[test]
fn recorded_transfers_check_a_restored_line_after_context_moves() {
    for (competing, note) in [(false, ""), (true, ""), (false, "note\n")] {
        let repo = Repo::new();
        for name in ["a", "b", "dst"] {
            repo.write(name, &format!("{name}\ncall\ncontext\n{note}end\n"));
        }
        repo.ok(&["land"]);
        let restore = |from: &str, rename: bool| {
            if !note.is_empty() {
                repo.apply_operations(serde_json::json!([{"op":"replace","path":"dst","range":{"start":4,"count":1},"text":""}]));
            }
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"dst","range":{"start":2,"count":1},"text":""}
            ]));
            let mut steps = vec![
                serde_json::json!({"op":"move","from":from,"range":{"start":2,"count":1},"to":"dst","before":3}),
                serde_json::json!({"op":"replace","path":"dst","range":{"start":2,"count":1},"text":""}),
                serde_json::json!({"op":"replace","path":"dst","range":{"start":3,"count":1},"text":format!("context\n{note}end\n")}),
            ];
            if rename {
                steps.push(serde_json::json!({"op":"rename","from":"dst","to":"new"}));
            }
            repo.apply_operations(steps.into());
        };
        let mover = repo.change();
        restore("a", true);
        repo.ok(&["new", "--on", "main"]);
        if competing {
            restore("b", false);
        } else {
            repo.write("dst", &format!("dst\ncontext\n{note}end\n"));
        }
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
        assert_eq!(repo.read("a"), format!("a\ncall\ncontext\n{note}end\n"));
    }
}

#[test]
fn recorded_transfers_protect_a_landed_replacement_from_a_pending_deletion() {
    use serde_json::json;

    let rename = |from, to| json!({"op":"rename","from":from,"to":to});
    let replace = |path, start: usize, count, text| json!({"op":"replace","path":path,"range":{"start":start,"count":count},"text":text});
    let transfer = |to, before, count| json!({"op":"move","from":"c","range":{"start":2,"count":count},"to":to,"before":before});
    let fill = |line: usize| json!([transfer("temp", line, 1), replace("temp", line + 1, 1, "")]);
    let original = "first\ncall\nctx\nend\n";
    for (landings, destination, expected) in [
        (
            vec![
                vec![json!([transfer("a", 4, 3)])],
                vec![json!([replace("a", 2, 2, "")])],
            ],
            "a",
            "first\ncall\nextra\nctx\nend\n",
        ),
        (
            vec![vec![json!([
                transfer("a", 2, 1),
                replace("a", 3, 1, ""),
                rename("a", "renamed")
            ])]],
            "renamed",
            original,
        ),
        (
            vec![
                vec![json!([rename("a", "temp")])],
                vec![fill(2)],
                vec![json!([rename("temp", "renamed")])],
            ],
            "renamed",
            original,
        ),
        (
            vec![
                vec![json!([replace("a", 1, 0, "intro\n")])],
                vec![json!([rename("a", "temp")])],
                vec![fill(3)],
                vec![json!([rename("temp", "a")])],
            ],
            "a",
            "intro\nfirst\ncall\nctx\nend\n",
        ),
        (
            vec![
                vec![
                    json!([rename("a", "temp"), replace("c", 5, 1, "END\n")]),
                    fill(2),
                ],
                vec![json!([rename("temp", "a")])],
            ],
            "a",
            original,
        ),
    ] {
        let repo = Repo::new();
        repo.write("a", original);
        repo.write("c", "third\ncall\nextra\nctx\nend\n");
        repo.ok(&["land"]);
        let deletion = repo.change();
        repo.write("a", "first\nctx\nend\n");
        repo.ok(&["new", "--on", "main"]);
        for plans in landings {
            for plan in plans {
                repo.apply_operations(plan);
            }
            repo.ok(&["land"]);
        }
        assert!(repo.ok(&["land", &deletion]).contains("conflicts in"));
        assert_eq!(repo.read(destination), expected);
    }
}

#[test]
fn merging_targets_keeps_an_edited_replacement_from_a_previous_landing() {
    enum Edit {
        BeforeMove,
        AfterMove,
        WithDeletion,
        AtGap,
    }
    for (edit, block, count, remaining) in [
        (Edit::BeforeMove, "call\n", 1, ""),
        (Edit::AfterMove, "call\n", 1, ""),
        (Edit::BeforeMove, "call\nctx\n", 2, "call\n"),
        (Edit::WithDeletion, "call\n", 1, ""),
        (Edit::WithDeletion, "call\n", 1, "CALL\n"),
        (Edit::AtGap, "call\n", 1, ""),
    ] {
        let repo = Repo::new();
        repo.write("a", &format!("first\n{block}end\n"));
        repo.write("c", "third\nother\nend\n");
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "feature", "--from", "main"]);
        repo.ok(&["new", "--on", "feature"]);
        if matches!(edit, Edit::BeforeMove) {
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"c","range":{"start":2,"count":1},"text":block},
                {"op":"move","from":"c","range":{"start":2,"count":count},"to":"a","before":2}
            ]));
            repo.ok(&["land", "--onto", "feature"]);
        } else {
            repo.move_second_line("c", "a", 2);
            repo.ok(&["land", "--onto", "feature"]);
            if matches!(edit, Edit::AfterMove) {
                repo.apply_operations(serde_json::json!([
                    {"op":"replace","path":"a","range":{"start":2,"count":1},"text":block}
                ]));
                repo.ok(&["land", "--onto", "feature"]);
            }
        }
        let (start, removed, text) = if matches!(edit, Edit::WithDeletion | Edit::AtGap) {
            (2, count + 1, block)
        } else {
            (2 + count, count, "")
        };
        repo.apply_operations(serde_json::json!([
            {"op":"replace","path":"a","range":{"start":start,"count":removed},"text":text}
        ]));
        repo.ok(&["land", "--onto", "feature"]);
        if matches!(edit, Edit::WithDeletion | Edit::AtGap) && remaining.is_empty() {
            let before = if matches!(edit, Edit::AtGap) { 2 } else { 4 };
            repo.apply_operations(serde_json::json!([
                {"op":"replace","path":"a","range":{"start":before,"count":0},"text":"extra\n"}
            ]));
            repo.ok(&["land", "--onto", "feature"]);
        }
        repo.ok(&["new", "--on", "main"]);
        repo.write("a", &format!("first\n{remaining}end\n"));
        repo.ok(&["land"]);
        assert!(
            repo.ok(&["land", "--from", "feature", "--onto", "main"])
                .contains("conflicts in")
        );
        assert_eq!(repo.read("c"), "third\nother\nend\n");
    }
}

#[test]
fn merging_targets_keeps_a_replacement_after_the_old_copy_is_deleted() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("b", "second\ncall\nend\n");
    repo.write("dst", "helper\ncall\nend\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    for (target, from) in [("feature", "a"), ("main", "b")] {
        repo.ok(&["new", "--on", target]);
        repo.move_second_line(from, "dst", 3);
        repo.ok(&["land", "--onto", target]);
        repo.apply_operations(serde_json::json!([
            {"op":"replace","path":"dst","range":{"start":2,"count":1},"text":""}
        ]));
        repo.ok(&["land", "--onto", target]);
    }
    assert!(
        repo.ok(&["land", "--from", "feature", "--onto", "main"])
            .contains("conflicts in")
    );
    assert_eq!(repo.read("a"), "first\ncall\nend\n");
}

#[test]
fn merging_targets_keeps_both_parts_of_a_transfer_through_a_rename_or_refill() {
    for refill in [false, true] {
        let repo = Repo::new();
        repo.write("a", "first\ncall\nctx\nend\n");
        repo.write("b", "second\nctx\nend\n");
        repo.write(
            "mid",
            if refill {
                "staging\ncall\nctx\nend\n"
            } else {
                "staging\nend\n"
            },
        );
        repo.write("dst", "helper\nend\n");
        repo.write("dst2", "helper2\nend\n");
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "feature", "--from", "main"]);
        repo.ok(&["new", "--on", "feature"]);
        let gap = if refill { 4 } else { 2 };
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"a","range":{"start":2,"count":2},"to":"mid","before":gap}
        ]));
        repo.ok(&["land", "--onto", "feature"]);
        let onward = serde_json::json!({"op":"move","from":"mid","range":{"start":2,"count":1},"to":"dst2","before":2});
        if refill {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":"mid","range":{"start":2,"count":1},"to":"dst","before":2},
                onward,
                {"op":"replace","path":"mid","range":{"start":1,"count":1},"text":"STAGING\n"}
            ]));
        } else {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"mid","to":"tmp"}]));
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":"tmp","range":{"start":2,"count":1},"to":"dst","before":2},
                {"op":"rename","from":"tmp","to":"mid"}
            ]));
            repo.ok(&["land", "--onto", "feature"]);
            repo.apply_operations(serde_json::json!([onward]));
        }
        repo.ok(&["land", "--onto", "feature"]);
        repo.ok(&["new", "--on", "main"]);
        repo.write("b", "second\nend\n");
        repo.write("dst2", "helper2\nctx\nend\n");
        repo.ok(&["land"]);
        assert!(
            repo.ok(&["land", "--from", "feature", "--onto", "main"])
                .contains("conflicts in")
        );
        assert_eq!(repo.read("a"), "first\ncall\nctx\nend\n");
    }
}

#[test]
fn merging_targets_keeps_distinct_calls_moved_to_the_same_gap() {
    enum Case {
        Direct,
        DeleteSource,
        Temporary,
        Vacated,
        Manual,
        Shifted,
        Draft,
        Widened,
        Indented,
        Duplicate,
        Edited,
        Rotated,
        EditedRotation,
        CombinedRotation,
        TemporaryCopy,
        RemovedContext,
        DraftRename,
        Refilled,
        Split,
        Renamed,
    }
    use Case::{
        CombinedRotation, DeleteSource, Direct, Draft, DraftRename, Duplicate, Edited,
        EditedRotation, Indented, Manual, Refilled, RemovedContext, Renamed, Rotated, Shifted,
        Split, Temporary, TemporaryCopy, Vacated, Widened,
    };
    for case in [
        Direct,
        DeleteSource,
        Temporary,
        Vacated,
        Manual,
        Shifted,
        Draft,
        Widened,
        Indented,
        Duplicate,
        Edited,
        Rotated,
        EditedRotation,
        CombinedRotation,
        TemporaryCopy,
        RemovedContext,
        DraftRename,
        Refilled,
        Split,
        Renamed,
    ] {
        let repo = Repo::new();
        let block = matches!(
            case,
            Split
                | Widened
                | Edited
                | Rotated
                | EditedRotation
                | CombinedRotation
                | TemporaryCopy
                | RemovedContext
                | DraftRename
        );
        let source = if matches!(case, RemovedContext) {
            "first\nold\nctx\nend\n"
        } else if block {
            "first\ncall\nctx\nend\n"
        } else {
            "first\ncall\nend\n"
        };
        repo.write("a", source);
        if matches!(case, Refilled) {
            repo.write("c", "third\ncall\nend\n");
        }
        repo.write("b", "second\ncall\nend\n");
        repo.write("dst", "helper\nend\n");
        repo.write("mid", "staging\nend\n");
        if matches!(case, Vacated) {
            repo.write("feature", "previous occupant\n");
        }
        if matches!(case, RemovedContext) {
            repo.write("mid", "staging\ntmp\nend\n");
        }
        repo.ok(&["land"]);
        repo.ok(&["target", "new", "feature", "--from", "main"]);
        for (target, from) in [("feature", "a"), ("main", "b")] {
            repo.ok(&["new", "--on", target]);
            let staged = block || matches!(case, Shifted | Duplicate | Renamed | Draft | Indented);
            if (staged || matches!(case, Manual | Refilled)) && target == "main" {
                repo.write("b", "second\nend\n");
                repo.write("dst", "helper\ncall\nend\n");
                repo.ok(&["land"]);
                continue;
            }
            if staged {
                let count = if block { 2 } else { 1 };
                let mut batch = vec![
                    serde_json::json!({"op":"move","from":from,"range":{"start":2,"count":count},"to":"mid","before":2}),
                ];
                if matches!(case, Indented) {
                    batch.extend([
                        serde_json::json!({"op":"replace","path":"mid","range":{"start":2,"count":1},"text":"\tcall\n"}),
                        serde_json::json!({"op":"replace","path":"mid","range":{"start":1,"count":0},"text":"x\n"})
                    ]);
                }
                if matches!(case, TemporaryCopy | RemovedContext) {
                    let (count, call, text) = if matches!(case, RemovedContext) {
                        (5, "call\n", "staging\nctx\nend\ncall\nold\n")
                    } else {
                        (4, "call2\n", "staging\nctx\nend\ncall2\ncall\n")
                    };
                    batch.insert(0, serde_json::json!({"op":"replace","path":"a","range":{"start":2,"count":1},"text":call}));
                    batch.push(serde_json::json!({"op":"replace","path":"mid","range":{"start":1,"count":count},"text":text}));
                }
                if matches!(case, Edited | EditedRotation) {
                    batch.push(serde_json::json!({"op":"replace","path":"mid","range":{"start":2,"count":1},"text":"call2\n"}));
                }
                if matches!(case, EditedRotation | CombinedRotation) {
                    batch.push(serde_json::json!({"op":"replace","path":"mid","range":{"start":1,"count":4},"text":"staging\nctx\nend\ncall2\n"}));
                }
                repo.apply_operations(serde_json::Value::Array(batch));
                repo.ok(&["land", "--onto", target]);
                let (stage, start) = match case {
                    Renamed => {
                        repo.apply_operations(serde_json::json!([
                            {"op":"rename","from":"mid","to":"tmp"},
                            {"op":"replace","path":"tmp","range":{"start":1,"count":0},"text":"x\n"}
                        ]));
                        repo.ok(&["land", "--onto", target]);
                        ("tmp", 3)
                    }
                    DraftRename => {
                        repo.apply_operations(
                            serde_json::json!([{"op":"rename","from":"mid","to":"tmp"}]),
                        );
                        ("tmp", 2)
                    }
                    EditedRotation | CombinedRotation | TemporaryCopy | RemovedContext => {
                        ("mid", 4)
                    }
                    Indented => ("mid", 3),
                    Rotated => {
                        repo.write("mid", "header\nstaging\nctx\nend\ncall\n");
                        repo.ok(&["land", "--onto", target]);
                        ("mid", 5)
                    }
                    Widened => {
                        repo.write("mid", "staging\nextra\ncall\nctx\nend\n");
                        repo.ok(&["land", "--onto", target]);
                        ("mid", 2)
                    }
                    Shifted | Duplicate | Draft => {
                        let text = if matches!(case, Duplicate) {
                            "staging\ncall\ncall\nend\n"
                        } else {
                            "x\nstaging\ncall\nend\n"
                        };
                        repo.write("mid", text);
                        if !matches!(case, Draft) {
                            repo.ok(&["land", "--onto", target]);
                        }
                        ("mid", 3)
                    }
                    _ => ("mid", 2),
                };
                let count = if matches!(case, Widened) { 2 } else { 1 };
                let mut onward = vec![
                    serde_json::json!({"op":"move","from":stage,"range":{"start":start,"count":count},"to":"dst","before":2}),
                ];
                if matches!(case, TemporaryCopy | RemovedContext) {
                    onward.push(serde_json::json!({"op":"replace","path":"mid","range":{"start":4,"count":1},"text":""}));
                }
                if matches!(case, DraftRename) {
                    onward.push(serde_json::json!({"op":"rename","from":stage,"to":"backup"}));
                }
                repo.apply_operations(serde_json::Value::Array(onward));
                repo.ok(&["land", "--onto", target]);
                if matches!(
                    case,
                    Widened | Indented | Edited | EditedRotation | CombinedRotation | TemporaryCopy
                ) {
                    repo.write("dst", "helper\ncall\nend\n");
                    repo.ok(&["land", "--onto", target]);
                }
                continue;
            }
            let rename = |from: &str, to: &str| {
                repo.apply_operations(serde_json::json!([{"op":"rename","from":from,"to":to}]));
                repo.ok(&["land", "--onto", target]);
            };
            let temporary =
                matches!(case, Temporary) || (matches!(case, Vacated) && target == "feature");
            let dst = if temporary { target } else { "dst" };
            if temporary {
                if matches!(case, Vacated) {
                    rename(dst, "saved");
                }
                rename("dst", dst);
            }
            repo.move_second_line(from, dst, 2);
            repo.ok(&["land", "--onto", target]);
            if matches!(case, Refilled) {
                repo.move_second_line("c", "a", 2);
                repo.ok(&["land", "--onto", target]);
            }
            if temporary {
                rename(dst, "dst");
                if matches!(case, Temporary) {
                    repo.write(dst, "unrelated\n");
                    repo.ok(&["land", "--onto", target]);
                }
            }
            if matches!(case, DeleteSource | Manual) {
                fs::remove_file(repo.path(from)).expect("delete the source after the move");
                repo.ok(&["land", "--onto", target]);
            }
        }
        assert!(
            repo.ok(&["land", "--from", "feature", "--onto", "main"])
                .contains("conflicts in")
        );
        repo.ok(&["new", "--on", "main"]);
        assert_eq!(repo.read("a"), source);
        assert_eq!(repo.read("dst"), "helper\ncall\nend\n");
    }
}

#[test]
fn two_moves_to_the_same_spot_must_agree_on_the_source() {
    let repo = Repo::new();
    repo.write("a", "header\nstart\ncall\nend\n");
    repo.write("b", "header\nstart\n    call\nend\n");
    repo.write("dst", "obsolete\ncall\n\nend\nextra\nprepare\n");
    repo.ok(&["land"]);
    let move_call = |from: &str, before: u64, count: u64| {
        let change = repo.change();
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":from,"range":{"start":3,"count":count},"to":"dst","before":before}
        ]));
        repo.ok(&["new", "--on", "main"]);
        change
    };
    repo.write("dst", "extra\nprepare\n");
    let first = move_call("a", 1, 1);
    repo.write("dst", "obsolete\nend\nextra\nprepare\n");
    repo.write("a", "header\nstart\ncall\n\nend\n");
    let replaced = move_call("a", 2, 2);
    let manual = repo.change();
    repo.write("b", "header\nstart\nend\n");
    repo.write("dst", "obsolete\ncall\n\nend\nextra\nchanged\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &replaced, &manual])
            .contains("competing move and insertion at dst")
    );
    repo.write("dst", "extra\nprepare\ncall\n");
    repo.write("b", "header\nstart\ncall\nend\n");
    let other = move_call("b", 1, 1);
    repo.write("dst", "extra\nprepare\n");
    repo.write("a", "updated\nstart\ncall\nend\n");
    let same = move_call("a", 1, 1);
    repo.write("dst", &format!("prefix\n{}", repo.read("dst")));
    repo.ok(&["land"]);
    for change in [&first, &other, &same] {
        repo.ok(&["edit", change]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        repo.ok(&["new", "--on", "main"]);
    }
    repo.ok(&["land", &first]);
    assert!(repo.ok(&["land", &other]).contains("conflicts in b"));
    assert!(repo.ok(&["land", &same]).contains("on main #4"));
    repo.ok(&["new", "--on", "main"]);
    assert_eq!(repo.read("a"), "updated\nstart\nend\n");
    assert_eq!(repo.read("b"), "header\nstart\n    call\nend\n");
    assert_eq!(repo.read("dst"), "prefix\ncall\nextra\nprepare\n");
}

#[test]
fn a_rebased_move_checks_the_copy_it_now_removes() {
    for (header, footer, competing_move) in [
        ("h", "", None),
        ("H", "f\n", None),
        ("h", "", Some("")),
        ("h", "", Some("extra\n")),
    ] {
        let repo = Repo::new();
        repo.write("src", "h\na\ncall\nb\nd\ncall\nc\n");
        repo.write("dst", "helper\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.write("src", &format!("{header}\na\ncall\nb\nd\ncall\nc\n"));
        let move_call = || {
            repo.apply_operations(serde_json::json!([
                {"op":"move","from":"src","range":{"start":3,"count":1},"to":"dst","before":1}
            ]));
        };
        move_call();
        for body in [
            "a\nb\ncall\nb\nd\nc\n",
            "a\nb\ncall\nc\n",
            "a\ncall\nb\nd\ncall\nc\n",
        ] {
            repo.ok(&["new", "--on", "main"]);
            repo.write("src", &format!("h\n{body}{footer}"));
            repo.ok(&["land"]);
            repo.ok(&["edit", &mover]);
            assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
        }
        assert_eq!(
            repo.read("src"),
            format!("{header}\na\ncall\nb\nd\nc\n{footer}")
        );
        repo.ok(&["new", "--on", "main"]);
        if let Some(extra) = competing_move {
            let other = repo.change();
            repo.write("dst", &format!("helper\n{extra}"));
            move_call();
            repo.ok(&["new", "--on", "main"]);
            assert!(
                repo.fails(&["combine", &mover, &other])
                    .contains("competing transfers")
            );
            repo.ok(&["land", &mover]);
            assert!(repo.ok(&["land", &other]).contains("conflicts in src"));
            continue;
        }
        repo.write("src", "h\na\ncall\nb\nd\nc\nf\n");
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &mover]).contains("conflicts in dst"));
    }
}

#[test]
fn a_rebased_move_allows_both_sides_to_delete_an_unrelated_block() {
    let repo = Repo::new();
    repo.write("src", "a\nmove\n}\nc\n}\nobsolete\n}\ne\n}\nextra\n}\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.write("src", "a\nmove\n}\nc\n}\ne\n}\nextra\n}\n");
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"src","range":{"start":2,"count":2},"to":"dst","before":1}
    ]));
    for src in [
        "A\nmove\n}\nc\n}\nobsolete\n}\ne\n}\nextra\n}\n",
        "}\nA\nmove\n}\nc\n}\ne\n}\n",
        "A\nmove\n}\nc\n}\ne\n}\n",
    ] {
        repo.ok(&["new", "--on", "main"]);
        repo.write("src", src);
        repo.ok(&["land"]);
        repo.ok(&["edit", &mover]);
        assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
    }
    assert!(repo.ok(&["land"]).contains("on main #5"));
    assert_eq!(repo.read("src"), "A\nc\n}\ne\n}\n");
    assert_eq!(repo.read("dst"), "move\n}\n");
}

#[test]
fn a_move_cannot_reuse_a_shifted_gap_between_identical_lines() {
    let repo = Repo::new();
    repo.write("src", "a\nb\nc\n");
    repo.write("dst", "b\ny\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.move_second_line("src", "dst", 2);
    repo.ok(&["new", "--on", "main"]);
    repo.write("dst", "z\nb\ny\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &mover]);
    repo.ok(&["pull"]);
    assert_eq!(repo.read("dst"), "z\nb\nb\ny\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "a\nB\nc\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &mover]).contains("conflicts in"));
}

#[test]
fn moving_a_block_cannot_switch_which_copy_the_draft_deleted() {
    for (base, draft, start, count, rebase, target) in [
        (
            "call\ny\nz\nq\nf\n{\ncall\n}\nc\nd\ncall\nend\n",
            "f\n{\n}\nc\nd\ncall\ny\nz\nq\n{\n}\nend\n",
            3,
            8,
            None,
            "call\ny\nz\nq\nf\n{\n}\nc\nd\ncall\nend\n",
        ),
        (
            "p\ncall\ny\nz\nq\nstart\ncall\nend\nc\nd\ncall\np\nq\n",
            "start\nc\nd\ncall\ny\nz\nend\np\nq\n",
            2,
            5,
            Some("p\ncall\ny\nz\nq\nstart\ncall\nend\nc\nd\ncall\n"),
            "p\ncall\ny\nz\nq\nstart\nend\nc\nd\ncall\n",
        ),
        (
            "call\np\nq\nr\n---\nstart\ncall\nend\np\nq\nr\ntail\n",
            "start\ncall\nend\np\nq\nr\ntail\n",
            2,
            1,
            Some("call\np\nq\nr\n---\nstart\ncall\nend\ntail\n"),
            "call\np\nq\nr\n---\nstart\nend\ntail\n",
        ),
        (
            "call\ny\nz\np\n---\nstart\ncall\nend\n",
            "start\ncall\ny\nz\nend\np\n",
            2,
            3,
            None,
            "call\ny\nz\np\n---\nstart\nend\n",
        ),
        (
            "call\ny\np\nstart\ncall\nend\nc\nd\ncall\n",
            "start\nc\nd\ncall\ny\np\nend\n",
            2,
            5,
            None,
            "call\ny\np\nstart\nend\nc\nd\ncall\n",
        ),
        (
            "a\nx\nx\nx\n}\nb\nx\n}\nz\nx\nx\nx\n",
            "a\nx\n}\nhelper\nx\n}\nb\nx\n}\nz\ny\nw\nx\n",
            7,
            3,
            None,
            "a\nx\n}\nb\nx\n}\nz\nx\nx\n",
        ),
    ] {
        let repo = Repo::new();
        repo.write("src", base);
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.write("src", draft);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":start,"count":count},"to":"dst","before":1}
        ]));
        for src in rebase.into_iter().chain([target]) {
            repo.ok(&["new", "--on", "main"]);
            repo.write("src", src);
            repo.ok(&["land"]);
            repo.ok(&["edit", &mover]);
            if src != target {
                assert!(!repo.ok(&["pull"]).contains("Conflicts:"));
            }
        }
        assert!(repo.ok(&["land"]).contains("conflicts in dst"));
    }
}

#[test]
fn undo_preserves_the_original_lines_of_a_move() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nnext\nother\nend\n");
    repo.write("dst", "existing\n");
    repo.ok(&["land"]);
    let deletion = repo.change();
    repo.write("src", "start\nnext\nother\nend\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "intro\nnotes\nstart\ncall\nnext\nother\nend\n");
    repo.ok(&["record"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"src","range":{"start":4,"count":1},"to":"dst","before":1}
    ]));
    repo.ok(&["describe", "Temporary"]);
    repo.ok(&["undo"]);
    repo.ok(&["land"]);
    let result = repo.ok(&["land", &deletion]);
    assert!(result.contains("conflicts in"), "{result}");
    assert!(repo.read("dst").starts_with("call\n"));
}

#[test]
fn moving_lines_from_a_draft_still_disputes_a_deletion() {
    for (base, draft, start, target) in [
        ("a\nb\nc\nd\n", "a\nB\nc\nD\n", 2, "a\nc\nd\n"),
        ("a\nb\nc\nd\n", "a\nb\nb\nd\n", 3, "a\nc\nd\n"),
        ("a\nb\nc\nd\n", "a\nb\nb\nc\nd\n", 2, "a\nc\nd\n"),
        ("a\nb\na\na\n", "a\nb\nb\na\nb\n", 1, "a\nb\n"),
        ("a\nb\n", "a\nb\nb\n", 2, "replacement\0"),
        ("a\r\nb", "a\r\nb\r\n", 2, "a\r\n"),
    ] {
        let repo = Repo::new();
        repo.write("src", base);
        repo.ok(&["land"]);
        let deletion = repo.change();
        repo.write("src", target);
        repo.ok(&["new", "--on", "main"]);
        repo.write("src", draft);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":start,"count":1},"to":"dst","before":1}
        ]));
        repo.ok(&["land", &deletion]);
        assert!(repo.ok(&["land"]).contains("conflicts in dst"));
        assert!(repo.ok(&["pull"]).contains("Conflicts: dst"));
    }
}

#[test]
fn a_combined_move_checks_the_source_before_it_was_renamed() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"rename","from":"src","to":"renamed"},
        {"op":"replace","path":"renamed","range":{"start":1,"count":0},"text":"intro\n"}
    ]));
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"renamed","range":{"start":3,"count":1},"to":"dst","before":2}
    ]));
    repo.ok(&["new", "--on", "main"]);
    let other = repo.change();
    repo.write("note", "independent\n");
    repo.ok(&["new", "--on", "main"]);
    repo.ok(&["combine", &mover, &other]);
    assert_eq!(repo.read("renamed"), "intro\nstart\nend\n");
    assert_eq!(repo.read("dst"), "head\ncall\nbody\nend\n");
    let combined = repo.change();
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "start\nend\n");
    repo.ok(&["land"]);
    assert!(repo.ok(&["land", &combined]).contains("conflicts in"));
}

#[test]
fn a_combined_move_needs_a_gap_in_the_common_input() {
    let repo = Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.ok(&["land"]);
    let mover = repo.change();
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":2,"count":0},"text":"more\n"}
    ]));
    repo.move_second_line("src", "dst", 3);
    repo.ok(&["new", "--on", "main"]);
    let other = repo.change();
    repo.write("note", "independent\n");
    repo.ok(&["new", "--on", "main"]);
    assert!(
        repo.fails(&["combine", &mover, &other])
            .contains("Land this revision separately")
    );
    assert_eq!(repo.read("src"), "start\ncall\nend\n");
    assert_eq!(repo.read("dst"), "head\nbody\nend\n");
}

#[test]
fn a_combined_move_cannot_restore_an_ambiguous_deletion() {
    for (original, draft, edited, remaining, start, count) in [
        (
            "one\ntwo\nthree\n",
            None,
            "ONE\ntwo\nthree\n",
            "ONE\nthree\n",
            2,
            1,
        ),
        (
            "x\ny\nx\nq\nz\n",
            None,
            "x\ny\nx\nq\nZ\n",
            "x\nq\nz\n",
            1,
            2,
        ),
        (
            "a\nx\nb\nx\nc\n",
            None,
            "a\nx\nb\nX\nc\n",
            "a\nb\nx\nc\n",
            2,
            1,
        ),
        (
            "one\ntwo\nthree\ntwo\nfour\n",
            None,
            "two\ntwo\nthree\nTWO\nfour\n",
            "one\nthree\ntwo\nfour\n",
            2,
            1,
        ),
        (
            "a\n\nmoved\n\nb\nc\nd\n",
            None,
            "a\n\nmoved\n\nb\nc\nD\n",
            "a\n\nb\n\nc\nd\n",
            2,
            2,
        ),
        (
            "a\nb\nc\nd\n",
            Some("a\nc\nb\nd\n"),
            "A\nc\nb\nd\n",
            "a\nc\nd\n",
            3,
            1,
        ),
        (
            "a\n\nb\nc\n",
            Some("a\n\n\nb\nc\n"),
            "A\n\n\nb\nc\n",
            "a\n\nc\n",
            3,
            2,
        ),
    ] {
        let repo = Repo::new();
        repo.write("src", original);
        repo.ok(&["land"]);
        let parent = repo.change();
        if let Some(text) = draft {
            repo.write("src", text);
        }
        repo.write("notes", "independent draft\n");
        repo.write("dst", "draft destination\n");
        repo.ok(&["record"]);
        repo.ok(&["new", "mover"]);
        let mover = repo.change();
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":start,"count":count},"to":"dst","before":1}
        ]));
        repo.ok(&["edit", &parent]);
        repo.ok(&["new", "editor"]);
        let editor = repo.change();
        repo.write("src", edited);
        repo.ok(&["new", "--on", "main"]);
        let deletion = repo.change();
        repo.write("src", remaining);
        repo.ok(&["edit", &parent]);
        repo.ok(&["combine", &mover, &editor]);
        repo.ok(&["land", &deletion]);
        assert!(repo.ok(&["land"]).contains("conflicts in dst"));
        assert!(
            repo.ok(&["pull", "--structured"])
                .contains("Conflicts: dst")
        );
    }
}

#[test]
fn disputing_one_transfer_still_carries_edits_through_another() {
    let repo = Repo::new();
    repo.write("parser", "header\nbody\n");
    repo.write("name", "initial\n");
    repo.write("image", "base\0");
    repo.ok(&["land"]);
    let parent = repo.change();
    repo.write("image", "ours\0");
    repo.ok(&["new", "--on", "main"]);
    repo.write("image", "theirs\0");
    repo.ok(&["land"]);
    repo.ok(&["edit", &parent]);
    assert!(repo.ok(&["pull"]).contains("Conflicts: image"));
    repo.ok(&["new", "child"]);
    let child = repo.change();
    repo.ok(&["resolve", "image"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"parser","range":{"start":2,"count":1},"to":"syntax","before":1},
        {"op":"rename","from":"name","to":"lib/name"}
    ]));
    repo.ok(&["edit", &parent]);
    repo.ok(&["resolve", "image"]);
    repo.write("parser", "header\n");
    repo.write("name", "changed\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &child]);
    repo.ok(&["pull"]);
    assert_eq!(repo.read("lib/name"), "changed\n");
    assert!(!repo.path("name").exists());
    assert!(
        repo.fails(&["land"])
            .contains("unresolved conflicts in syntax")
    );
}

#[test]
fn recorded_transfers_carry_edits_through_pull_and_direct_landing() {
    for (pull, beside) in [(true, ""), (false, ""), (true, "helper\nend\n")] {
        let repo = Repo::new();
        repo.write("parser", "header\nstart\noriginal\nend\nfooter\n");
        repo.write("name", "initial\n");
        repo.ok(&["land"]);
        let first = repo.change();
        repo.write(
            "parser",
            &format!("header\nstart\nfixed\nend\n{beside}footer\n"),
        );
        repo.write("name", "changed\n");
        repo.ok(&["new", "--on", "main"]);
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"parser","range":{"start":2,"count":3},"to":"lib/syntax","before":1},
            {"op":"rename","from":"name","to":"lib/name"}
        ]));
        repo.ok(&["describe", "move parser"]);
        if !pull {
            let mover = repo.change();
            repo.ok(&["new", "--on", "main"]);
            repo.write("other", "unrelated\n");
            let other = repo.change();
            repo.ok(&["new", "--on", "main"]);
            repo.ok(&["combine", &mover, &other]);
        }
        repo.ok(&["land", &first]);
        if pull {
            repo.ok(&["pull"]);
            if !beside.is_empty() {
                assert!(repo.read("parser").contains(beside));
                assert!(!repo.read("lib/syntax").contains(beside));
                assert!(repo.fails(&["land"]).contains("unresolved"));
                continue;
            }
        }
        repo.ok(&["land"]);
        assert_eq!(repo.read("parser"), "header\nfooter\n");
        assert_eq!(repo.read("lib/syntax"), "start\nfixed\nend\n");
        assert_eq!(repo.read("lib/name"), "changed\n");
        if !pull {
            assert_eq!(repo.read("other"), "unrelated\n");
        }
    }
}

#[test]
fn deleting_a_file_before_a_structured_pull_cannot_resolve_its_new_conflict() {
    let repo = Repo::new();
    repo.write("file", "base\n");
    repo.ok(&["land"]);
    let incoming = repo.change();
    repo.write("file", "incoming\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("file", "ours\n");
    repo.ok(&["record"]);
    let ours = repo.change();
    let peer = repo.config().join("peer");
    repo.workspace(&peer, &["--change", &ours]);
    repo.ok(&["land", &incoming]);
    repo.ok(&["pull", "--structured"]);
    fs::remove_file(peer.join("file")).expect("delete on old base");
    repo.ok_in(&peer, &["record"]);
    repo.ok(&["converge", &ours]);
    assert!(
        repo.fails(&["land"])
            .contains("unresolved conflicts in file")
    );
}

#[test]
fn structured_pull_requires_explicit_choices_even_for_unchanged_bytes() {
    let repo = Repo::new();
    repo.write("shared", "a\ngap\nb\n");
    repo.ok(&["land"]);
    let first = repo.change();
    repo.write("shared", "target\ngap\ny\n");
    repo.ok(&["new", "--on", "main"]);
    repo.write("shared", "ours\ngap\nx\n");
    repo.ok(&["land", &first]);
    repo.ok(&["pull", "--structured"]);
    assert_eq!(repo.read("shared"), "ours\ngap\nx\n");
    assert!(repo.fails(&["land"]).contains("unresolved"));
    let report = repo.ok(&["conflicts"]);
    assert!(report.contains("shared:1  conflict ") && report.contains("  Theirs\n    target"));
    let mut plan: Vec<serde_json::Value> =
        serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
    assert_eq!(
        plan[0]["inputs"],
        serde_json::json!(["a\n", "ours\n", "target\n"])
    );
    let change = repo.change();
    let other = repo.config().join("other");
    repo.workspace(&other, &["--change", &change]);
    repo.ok_in(&other, &["describe", "other"]);
    repo.ok(&["describe", "local"]);
    repo.ok(&["converge", &change]);
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(&repo.ok(&["conflicts", "--json"]))
            .expect("converged plan"),
        plan
    );
    let file = repo.config().join("choices");
    let args = ["resolve", "--plan", file.to_str().expect("path")];
    let write = |choices: &[serde_json::Value]| {
        fs::write(&file, serde_json::to_vec(choices).expect("plan")).expect("write");
    };
    plan[0]["replacement"] = "ours\n".into();
    write(&plan);
    assert!(repo.fails(&args).contains("every structured"));
    plan[1]["replacement"] = "x\n".into();
    write(&plan);
    repo.ok(&args);
    assert_eq!(repo.ok(&["conflicts", "--json"]).trim(), "[]");
    repo.ok(&["undo"]);
    repo.write("shared", "manual\n");
    repo.ok(&["describe", "manual edit"]);
    assert!(repo.fails(&args).contains("provisional ranges unavailable"));
    assert!(repo.fails(&["land"]).contains("unresolved"));
    repo.ok(&["resolve", "shared"]);
    repo.ok(&["land"]);
}

#[test]
fn one_resolution_rewrites_only_the_selected_chain_and_checks_the_tip_first() {
    for stale in [false, true] {
        let repo = Repo::new();
        repo.write("file", "base\n");
        repo.ok(&["land"]);
        let incoming = repo.change();
        repo.write("file", "incoming\n");
        repo.ok(&["new", "--on", "main"]);
        repo.write("file", "local\n");
        repo.ok(&["land", &incoming]);
        repo.ok(&["pull"]);
        let bottom = repo.change();
        let original = repo.read("file");
        let mut plan: serde_json::Value =
            serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
        plan[0]["replacement"] = "chosen\n".into();
        let file = repo.config().join("stack.json");
        fs::write(&file, plan.to_string()).expect("write plan");
        repo.ok(&["new", "sibling"]);
        let sibling = repo.change();
        repo.ok(&["edit", &bottom]);
        repo.ok(&["new", "middle"]);
        let middle = repo.change();
        repo.write("extra", "middle\n");
        repo.ok(&["new", "top"]);
        let top = repo.change();
        if stale {
            repo.write("file", &original.replace("local\n", "drift\n"));
        }
        repo.write("top", "tip\n");
        repo.ok(&["edit", &bottom]);
        let mut args = [
            "resolve",
            "--plan",
            file.to_str().expect("path"),
            "--through",
            top.as_str(),
        ];
        if stale {
            assert!(repo.fails(&args).contains("cannot reuse choices"));
            assert_eq!(repo.read("file"), original);
            let peer = repo.config().join("peer");
            repo.workspace(&peer, &["--change", &bottom]);
            repo.ok_in(&peer, &["describe", "another edit"]);
            args[4] = "@";
            assert!(repo.fails(&args).contains("current unlanded head"));
            assert_eq!(repo.read("file"), original);
        } else {
            repo.ok(&args);
            assert_eq!(repo.read("file"), "chosen\n");
            repo.ok(&["edit", &top]);
            assert_eq!(repo.read("file"), "chosen\n");
            assert_eq!(repo.read("top"), "tip\n");
            assert_eq!(repo.read("extra"), "middle\n");
            assert_eq!(repo.ok(&["conflicts"]).trim(), "No unresolved conflicts.");
        }
        repo.ok(&["edit", &middle]);
        assert_eq!(
            repo.read("file"),
            if stale { &original } else { "chosen\n" }
        );
        repo.ok(&["edit", &sibling]);
        assert_eq!(repo.read("file"), original);
    }
}

#[test]
fn operation_review_keeps_the_input_gap_after_inserting_a_header() {
    let repo = Repo::new();
    repo.write("a", "first\ncall\nend\n");
    repo.write("dst", "helper\nend\n");
    repo.ok(&["land"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"a","range":{"start":2,"count":1},"to":"dst","before":2},
        {"op":"replace","path":"dst","range":{"start":1,"count":0},"text":"header\n"}
    ]));
    assert_eq!(repo.read("dst"), "header\nhelper\ncall\nend\n");
    assert!(
        repo.ok(&["show", "--operations"])
            .contains("a:2 → dst before input line 2")
    );
}

#[test]
fn operation_review_pairs_only_unique_transfers_and_keeps_the_file_list() {
    let repo = Repo::new();
    repo.write("a", "head\nfirst\nsecond\ntail\n");
    repo.write("old", "original\n");
    repo.ok(&["land"]);
    fs::remove_file(repo.path("old")).expect("remove original");
    repo.write("sub/new", "original\n");
    repo.write("a", "head\ntail\n");
    repo.write("b", "first\nsecond\n");
    let inspect = || {
        serde_json::from_str::<serde_json::Value>(&repo.ok(&["show", "--operations", "--json"]))
            .expect("review")
    };
    let report = inspect();
    assert_eq!(report["recorded"], serde_json::json!([]));
    assert_eq!(
        report["inferred"],
        serde_json::json!([
            {"op":"rename", "from":"old","to":"sub/new"},
            {"op":"move","from":"a","start":2,"count":2,"to":"b","before":1}
        ])
    );
    assert_eq!(report["files"].as_array().expect("changes").len(), 4);
    repo.write("copy", "first\nsecond\n");
    repo.write("another", "original\n");
    assert_eq!(inspect()["inferred"], serde_json::json!([]));
}
