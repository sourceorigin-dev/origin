//! End-to-end tests of the `origin-workspace` library, which reads working
//! copies that the real binary made.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

mod common;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::{Repo, Server, User};
use origin_workspace::{Base, Error, PathStatus, RepoPath, Tokens, Workspace};

fn open(start: &Path) -> Workspace {
    Workspace::discover(start, &Tokens::default()).expect("the working copy opens")
}

fn files(workspace: &Workspace) -> Vec<String> {
    let files = workspace.files().expect("the files are listed");
    files.iter().map(ToString::to_string).collect()
}

fn changed(workspace: &Workspace, base: Base) -> Vec<String> {
    let paths = workspace
        .changed_paths(base)
        .expect("the paths are compared");
    paths.iter().map(ToString::to_string).collect()
}

/// The merge base with `target`.
fn base(workspace: &Workspace, target: &str) -> Base {
    workspace
        .base_on(&target.parse().expect("the name is valid"))
        .expect("the base is found")
}

fn status(workspace: &Workspace, path: &str) -> PathStatus {
    let path: RepoPath = path.parse().expect("the path is valid");
    workspace.status(&path).expect("the file is inspected")
}

/// Every file under `dir` with its content and modification time.
fn contents(dir: &Path) -> BTreeMap<String, (Vec<u8>, std::time::SystemTime)> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).expect("the directory is listed") {
            let entry = entry.expect("the entry is read");
            let metadata = entry.metadata().expect("the entry is inspected");
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                let modified = metadata.modified().expect("the time is read");
                let content = fs::read(entry.path()).expect("the file is read");
                found.insert(entry.path().display().to_string(), (content, modified));
            }
        }
    }
    found
}

/// A repository whose `main` has files under rules that now ignore them, and
/// whose working copy edits, deletes, renames and adds files since.
fn edited() -> Repo {
    let repo = Repo::new();
    repo.write("src/lib.rs", "fn lib() {}\n");
    repo.write("src/old.rs", "fn old() {}\n");
    repo.write("target/manifest", "1\n");
    repo.write("target/gone", "1\n");
    repo.write("run.sh", "#!/bin/sh\n");
    repo.ok(&["describe", "First"]);
    repo.ok(&["land"]);
    repo.write(".gitignore", "target/\n*.log\n");
    repo.write("web/.gitignore", "*.js\n");
    repo.write("web/.originignore", "!app.js\n!keep.log\n");
    repo.ok(&["new", "Second"]);

    repo.write("src/lib.rs", "fn lib() { edited() }\n");
    fs::rename(repo.path("src/old.rs"), repo.path("src/new.rs")).expect("the file is renamed");
    repo.write("target/manifest", "2\n");
    fs::remove_file(repo.path("target/gone")).expect("the file is deleted");
    fs::set_permissions(repo.path("run.sh"), fs::Permissions::from_mode(0o755))
        .expect("the mode changes");
    for ignored in ["target/debug/app", "build.log", "web/other.js"] {
        repo.write(ignored, "output\n");
    }
    repo.write("web/app.js", "app\n");
    repo.write("web/keep.log", "log\n");
    repo.write("vendor/.git/HEAD", "metadata\n");
    repo
}

#[test]
fn an_unrecorded_draft_is_read_as_the_cli_sees_it_without_writing() {
    let repo = edited();
    let before = contents(repo.root());
    let workspace = open(&repo.path("web"));
    assert_eq!(
        workspace.root(),
        fs::canonicalize(repo.root()).expect("the root exists")
    );
    assert_eq!(
        files(&workspace),
        [
            ".gitignore",
            "run.sh",
            "src/lib.rs",
            "src/new.rs",
            "target/manifest",
            "web/.gitignore",
            "web/.originignore",
            "web/app.js",
            "web/keep.log",
        ]
    );
    let recorded = Base::Revision(workspace.revision());
    assert_eq!(
        changed(&workspace, recorded),
        [
            "run.sh",
            "src/lib.rs",
            "src/new.rs",
            "src/old.rs",
            "target/gone",
            "target/manifest",
            "web/app.js",
            "web/keep.log",
        ]
    );
    assert_eq!(
        changed(&workspace, base(&workspace, "main")),
        [
            ".gitignore",
            "run.sh",
            "src/lib.rs",
            "src/new.rs",
            "src/old.rs",
            "target/gone",
            "target/manifest",
            "web/.gitignore",
            "web/.originignore",
            "web/app.js",
            "web/keep.log",
        ]
    );
    let expected = [
        ("src/new.rs", PathStatus::Untracked),
        ("build.log", PathStatus::Untracked),
        ("src/lib.rs", PathStatus::Modified),
        ("run.sh", PathStatus::Modified),
        ("target/manifest", PathStatus::Modified),
        ("src/old.rs", PathStatus::Deleted),
        ("web/.gitignore", PathStatus::Recoverable),
        ("web", PathStatus::Directory),
        ("nowhere/file", PathStatus::Absent),
    ];
    for (path, expected) in expected {
        assert_eq!(status(&workspace, path), expected, "{path}");
    }
    assert!(contents(repo.root()) == before, "reading wrote a file");

    let printed = repo.ok(&["status"]);
    let printed: Vec<_> = printed
        .lines()
        .filter_map(|line| line.strip_prefix(['A', 'M', 'D'])?.strip_prefix(' '))
        .collect();
    assert_eq!(changed(&workspace, recorded), printed);
}

#[test]
fn only_files_the_repository_can_restore_are_recoverable() {
    let repo = Repo::new();
    repo.write("kept", "kept\n");
    repo.write("lost", "lost\n");
    repo.write("dir/file", "file\n");
    repo.write("shared", "shared\n");
    symlink("kept", repo.path("link")).expect("the link is made");
    repo.ok(&["describe", "First"]);
    let elsewhere = tempfile::tempdir().expect("a temporary directory is created");
    fs::rename(repo.path("dir"), elsewhere.path().join("dir")).expect("the directory moves");
    symlink(elsewhere.path().join("dir"), repo.path("dir")).expect("the link is made");
    fs::remove_file(repo.stored_object(b"lost\n")).expect("the object is removed");
    fs::hard_link(repo.path("shared"), repo.path("backup")).expect("the link is made");

    let workspace = open(repo.root());
    assert_eq!(status(&workspace, "kept"), PathStatus::Recoverable);
    assert_eq!(status(&workspace, "link"), PathStatus::RecoverableLink);
    assert_eq!(status(&workspace, "shared"), PathStatus::RecoverableLink);
    assert_eq!(status(&workspace, "lost"), PathStatus::Unstored);
    assert_eq!(status(&workspace, "dir/file"), PathStatus::Deleted);
    assert_eq!(status(&workspace, "dir"), PathStatus::Untracked);
}

#[test]
fn a_moved_working_copy_is_refused() {
    let repo = edited();
    let workspace = open(repo.root());
    repo.ok(&["record"]);
    let error = workspace.files().expect_err("the revision changed");
    assert!(matches!(error, Error::Moved(_)), "{error}");

    repo.write(".origin/moving", "a move a crash cut short\n");
    let error = open(repo.root()).files().expect_err("the move is pending");
    assert!(matches!(error, Error::Moving(_)), "{error}");
    repo.ok(&["status"]);
    assert!(files(&open(repo.root())).contains(&"src/new.rs".to_owned()));
}

#[test]
fn bases_follow_the_stack_across_targets_and_workspaces() {
    let repo = Repo::new();
    repo.write("shared", "1\n");
    repo.ok(&["describe", "First"]);
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let root = dir.path().join("feature");
    repo.workspace(&root, &[]);
    repo.write("elsewhere", "main moves on\n");
    repo.ok(&["land"]);

    repo.ok_in(&root, &["new", "--on", "feature", "Landed on feature"]);
    fs::write(root.join("landed"), "1\n").expect("the file is written");
    repo.ok_in(&root, &["land"]);
    repo.ok_in(&root, &["new", "--on", "feature", "Stacked"]);
    fs::write(root.join("below"), "1\n").expect("the file is written");
    repo.ok_in(&root, &["new", "On top"]);
    fs::write(root.join("top"), "1\n").expect("the file is written");

    let workspace = open(&root);
    assert_eq!(
        changed(&workspace, base(&workspace, "feature")),
        ["below", "top"]
    );
    assert_eq!(
        changed(&workspace, base(&workspace, "main")),
        ["below", "landed", "top"]
    );

    repo.ok_in(&root, &["target", "new", "nested", "--from", "feature"]);
    repo.ok_in(&root, &["new", "--on", "nested", "Nested"]);
    fs::write(root.join("nested"), "1\n").expect("the file is written");
    let workspace = open(&root);
    assert_eq!(
        changed(&workspace, base(&workspace, "main")),
        ["landed", "nested"]
    );
    let error = open(repo.root())
        .base_on(&"nested".parse().expect("the name is valid"))
        .expect_err("the stack on main builds on no other target");
    assert!(matches!(error, Error::NoBase(_)), "{error}");
}

#[test]
fn a_shallow_clone_never_guesses_a_base() {
    let repo = Repo::new();
    repo.write("shared", "1\n");
    repo.ok(&["land"]);
    for target in ["feature", "sibling"] {
        repo.ok(&["target", "new", target, "--from", "main"]);
    }
    let sync = |file: &str, target: &str| {
        repo.write(file, "1\n");
        repo.ok(&["land"]);
        repo.ok(&["land", "--from", "main", "--onto", target]);
    };
    sync("early", "sibling");
    sync("late", "feature");
    let clone = || {
        let url = repo.root().to_str().expect("the path is UTF-8");
        Repo::clone(&User::new("bob"), url, &["--target", "feature"])
    };

    let synced = clone();
    synced.write("mine", "1\n");
    let workspace = open(synced.root());
    let synced_base = base(&workspace, "main");
    assert_eq!(changed(&workspace, synced_base), ["mine"]);

    repo.ok(&["new", "--on", "feature", "On feature"]);
    repo.write("landed", "1\n");
    repo.ok(&["land"]);
    synced.ok(&["pull"]);
    let workspace = open(synced.root());
    assert_eq!(base(&workspace, "main"), synced_base);

    repo.ok(&["land", "--from", "sibling", "--onto", "feature"]);
    let shallow = clone();
    let workspace = open(shallow.root());
    let error = |target: &str| {
        workspace
            .base_on(&target.parse().expect("the name is valid"))
            .expect_err("only the older base is within reach")
    };
    assert!(matches!(error("main"), Error::Shallow { .. }));
    assert!(matches!(error("unknown"), Error::NoBase(_)));
}

/// Starts a server that withholds `secrets` from everyone but `alice`, and
/// where `alice` and `bob` may land. Returns it and `alice`'s clone, in which
/// she landed `README.md` and `secrets/key`.
fn withheld() -> (Server, Repo) {
    let server = Server::start();
    server.add_policy(
        r#"
[grants]
"user:alice" = ["admin", "land *"]
"user:bob" = ["land *"]

[[paths]]
path = "/"
grants = { all = "read", "user:alice" = "write" }

[[paths]]
path = "secrets"
grants = { all = "none", "user:alice" = "write" }
"#,
    );
    let alice = Repo::clone(&User::new("alice"), &server.url(), &[]);
    alice.write("README.md", "hello\n");
    alice.write("secrets/key", "hunter2\n");
    alice.ok(&["describe", "First"]);
    alice.ok(&["push"]);
    alice.ok(&["land"]);
    (server, alice)
}

/// Writes a file whose name is not UTF-8 in `dir`, creating `dir` if it is
/// missing. Returns its path, or `None` if the write fails, as on APFS.
fn untrackable(dir: &Path) -> Option<PathBuf> {
    fs::create_dir_all(dir).expect("the directory is created");
    let path = dir.join(OsStr::from_bytes(b"bad\xff"));
    fs::write(&path, "unsaved").is_ok().then_some(path)
}

#[test]
fn withheld_paths_are_left_out() {
    let (server, alice) = withheld();
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    bob.write("secrets/key", "guess\n");
    bob.write("secrets/new", "mine\n");
    bob.write("README.md", "hello, bob\n");
    let workspace = open(bob.root());
    assert!(
        !files(&workspace)
            .iter()
            .any(|path| path.contains("secrets"))
    );
    assert_eq!(changed(&workspace, base(&workspace, "main")), ["README.md"]);
    assert_eq!(status(&workspace, "secrets/key"), PathStatus::Withheld);

    let shared = tempfile::tempdir().expect("a temporary directory is created");
    let shared = shared.path().join("shared");
    alice.workspace(&shared, &[]);
    assert_eq!(
        status(&open(&shared), "secrets/key"),
        PathStatus::Recoverable
    );
    let opened = open(&shared);
    let fetch = User::new("bob").command(&shared, &["fetch"]).output();
    assert!(fetch.expect("the command runs").status.success());
    let error = opened.files().expect_err("the access rules changed");
    assert!(matches!(error, Error::Moved(_)), "{error}");
    for (user, expected) in [
        ("alice", PathStatus::Recoverable),
        ("bob", PathStatus::Withheld),
    ] {
        let tokens = Tokens::from(BTreeMap::from([(server.base.clone(), Server::token(user))]));
        let workspace = Workspace::discover(alice.root(), &tokens).expect("the working copy opens");
        assert_eq!(status(&workspace, "secrets/key"), expected, "{user}");
    }
}

#[test]
fn files_at_withheld_paths_stop_only_what_would_lose_them() {
    let (server, alice) = withheld();
    server.add_policy(
        r#"
[[paths]]
path = "secrets/public"
grants = { all = "read", "user:alice" = "write", "user:bob" = "write" }

[[paths]]
path = "docs/private"
grants = { all = "none", "user:alice" = "write" }
"#,
    );
    alice.write("docs/guide", "read me\n");
    alice.ok(&["land"]);

    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let sibling = dir.path().join("sibling");
    bob.workspace(&sibling, &[]);
    for unreadable in ["secrets/private", "secrets/.gitignore"] {
        bob.write(unreadable, "*.log\n");
        fs::set_permissions(bob.path(unreadable), fs::Permissions::from_mode(0o000))
            .expect("the mode changes");
    }
    untrackable(&bob.path("secrets"));
    bob.write("secrets/public/new", "shared\n");
    let status = bob.ok(&["status"]);
    assert!(status.ends_with("\nA secrets/public/new\n"), "{status}");
    let workspace = open(bob.root());
    assert_eq!(
        files(&workspace),
        ["README.md", "docs/guide", "secrets/public/new"]
    );
    assert_eq!(
        changed(&workspace, base(&workspace, "main")),
        ["secrets/public/new"]
    );

    bob.ok(&["describe", "Share"]);
    bob.ok(&["push"]);
    bob.ok(&["land"]);
    alice.ok(&["pull"]);
    assert_eq!(alice.read("secrets/public/new"), "shared\n");
    assert_eq!(alice.read("secrets/key"), "hunter2\n");

    if let Some(file) = untrackable(&bob.path("docs")) {
        let error = bob.fails(&["status"]);
        assert!(error.contains("its name is not UTF-8"), "{error}");
        let error = open(bob.root())
            .files()
            .expect_err("a readable path is not left out");
        assert!(matches!(error, Error::Scan(_)), "{error}");
        fs::remove_file(file).expect("the file is removed");
    }

    let private = bob.path("docs/private");
    let kept = untrackable(&private).unwrap_or_else(|| {
        bob.write("docs/private/new", "unsaved");
        private.join("new")
    });
    fs::remove_dir_all(alice.path("docs")).expect("the directory is removed");
    alice.write("docs", "a file now\n");
    alice.ok(&["land"]);
    let error = bob.fails(&["pull"]);
    assert!(error.contains("docs/private"), "{error}");
    assert_eq!(fs::read(&kept).expect("the file remains"), b"unsaved");
    assert_eq!(bob.read("docs/guide"), "read me\n");

    if let Some(file) = untrackable(&sibling.join("secrets")) {
        let error = bob.fails_in(&sibling, &["workspace", "rm", "."]);
        assert!(error.contains("withheld"), "{error}");
        assert_eq!(fs::read(file).expect("the file remains"), b"unsaved");
    }
}
