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

#[test]
fn renaming_an_edited_file_cannot_undo_a_concurrent_deletion() {
    for directory in [false, true] {
        let repo = Repo::new();
        repo.write("src", "original\n");
        repo.ok(&["land"]);
        let deletion = repo.change();
        fs::remove_file(repo.path("src")).expect("delete source");
        if directory {
            repo.write("src/inside", "replacement\n");
        }
        repo.ok(&["new", "--on", "main"]);
        let rename = repo.change();
        repo.write("src", "edited\n");
        repo.apply_operations(serde_json::json!([{"op":"rename","from":"src","to":"dst"}]));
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
fn inserting_beside_a_move_keeps_the_line_in_the_source_in_either_order() {
    for move_first in [false, true] {
        let repo = Repo::new();
        repo.write("a", "header\nmoved\n");
        repo.ok(&["land"]);
        let mover = repo.change();
        repo.apply_operations(serde_json::json!([{"op":"move","from":"a","range":{"start":2,"count":1},"to":"b","before":1}]));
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
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":1}
    ]));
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
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"lib/src","range":{"start":2,"count":1},"to":"dst","before":1}
    ]));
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
        repo.apply_operations(serde_json::json!([
            {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":before}
        ]));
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
fn editing_or_reordering_a_landed_move_cannot_hide_a_second_move() {
    let helper = "helper\n";
    let public = "pub helper\n";
    let other = "unrelated\n1\n2\n3\n4\n";
    let decoy = "decoy\ncall\n";
    let both = format!("{other}{decoy}");
    let edited = ("call", "old", "");
    let same = ("call", "call", "");
    for ((ours, theirs, extra), pending_dst, suffix, final_prefix, dst) in [
        (edited, helper, "", helper, "dst"),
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
        (("    call", "call", ""), helper, "", helper, "dst"),
        (("    call", "call", decoy), helper, "", helper, "dst"),
    ] {
        let repo = Repo::new();
        repo.write("a", &format!("a\n{ours}\n"));
        repo.write("b", &format!("b\n{theirs}\n"));
        repo.write("dst", &format!("{pending_dst}call\n"));
        repo.ok(&["land"]);
        let pending = repo.change();
        let movement = |from: &str, to: &str| {
            serde_json::json!({
                "op":"move","from":from,"range":{"start":2,"count":1},"to":to,"before":2
            })
        };
        repo.write("dst", &format!("{pending_dst}{extra}"));
        repo.apply_operations(vec![movement("a", "dst")].into());
        repo.ok(&["new", "--on", "main"]);
        if dst != "dst" {
            repo.apply_operations(serde_json::json!([{"op":"rename","from":"dst","to":dst}]));
            repo.ok(&["land"]);
        }
        repo.write(dst, &format!("{helper}{suffix}"));
        repo.apply_operations(vec![movement("b", dst)].into());
        repo.ok(&["land"]);
        repo.write(dst, &format!("{final_prefix}call\n"));
        repo.ok(&["land"]);
        assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
    }
}

#[test]
fn a_move_from_another_target_still_counts_after_a_temporary_name_is_reused() {
    let repo = Repo::new();
    repo.write("a", "a\ncall\n");
    repo.write("b", "b\nold\n");
    repo.write("x", "x\nflush\n");
    repo.write("dst", "helper\ncall\n");
    repo.write("aux", "aux\n");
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
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["new", "--on", "feature"]);
    repo.write("tmp", "helper\n");
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"b","range":{"start":2,"count":1},"to":"tmp","before":2}
    ]));
    repo.ok(&["land", "--onto", "feature"]);
    repo.ok(&["new", "--on", "main"]);
    rename("tmp", "dst");
    repo.ok(&["land", "--from", "feature", "--onto", "main"]);
    repo.ok(&["new", "--on", "main"]);
    repo.write("dst", "helper\ncall\nextra\n");
    repo.ok(&["land"]);
    rename("aux", "tmp");
    assert!(repo.ok(&["land", &pending]).contains("conflicts in a"));
}

#[test]
fn independent_moves_can_share_a_return_line_after_one_is_edited() {
    let cleanup_moved =
        "end\nhelper_b\nupdated()\nErr(())\nend\nhelper_c\ncleanup()\nOk(())\nend\n";
    let cleanup_kept = "cleanup()\nend\nhelper_b\nupdated()\nOk(())\nend\nhelper_c\nOk(())\nend\n";
    for (placeholder, before, rest) in [("", 6, cleanup_moved), ("todo\nOk(())\n", 8, cleanup_kept)]
    {
        let repo = Repo::new();
        repo.write("a", "a\nfirst()\nOk(())\nend\n");
        repo.write("b", "b\nsecond()\nOk(())\nend\n");
        let dst = "cleanup()\nend\nhelper_b\nend\nhelper_c\nOk(())\nend\n";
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
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":2}
    ]));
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
