//! End-to-end tests of sharing work: cloning, pushing, fetching and
//! pulling, and landing and watching against a remote, over HTTP and
//! through a local path.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, Instant};

use common::{Repo, Server, User};

#[test]
fn work_lands_through_the_server_and_reaches_other_clones() {
    let server = Server::start();
    let (ada, bob) = (User::new("ada"), User::new("bob"));
    let alice = Repo::clone(&ada, &server.url(), &[]);
    assert!(
        alice
            .ok(&["status"])
            .ends_with("On top of: main #0\nNo changes.\n")
    );
    alice.write("README.md", "hello\n");
    alice.write("src/lib.rs", "fn lib() {}\n");
    alice.ok(&["describe", "Add the library"]);
    let change = alice.change();
    assert!(alice.ok(&["push"]).starts_with("Pushed "));
    assert_eq!(alice.ok(&["push"]), "Everything up to date.\n");
    let landed = alice.ok(&["land"]);
    assert!(
        landed.contains(&format!("Landed change {change}")),
        "{landed}"
    );
    assert!(landed.contains("on main #1"), "{landed}");

    let bobs = Repo::clone(&bob, &server.url(), &[]);
    assert_eq!(bobs.read("README.md"), "hello\n");
    assert_eq!(bobs.read("src/lib.rs"), "fn lib() {}\n");
    let log = bobs.ok(&["log"]);
    assert!(log.contains(&format!("{change} Add the library")), "{log}");

    bobs.write("notes.md", "bob\n");
    alice.write("README.md", "hello, world\n");
    alice.ok(&["land"]);
    let pulled = bobs.ok(&["pull"]);
    assert!(pulled.starts_with("`main`: #1 -> #2\n"), "{pulled}");
    assert_eq!(bobs.read("README.md"), "hello, world\n");
    assert_eq!(bobs.read("notes.md"), "bob\n");
    let status = bobs.ok(&["status"]);
    assert!(
        status.contains("On top of: main #2\nA notes.md\n"),
        "{status}"
    );
    assert!(bobs.ok(&["pull"]).ends_with("on the tip of `main`.\n"));
}

#[test]
fn pushing_a_change_that_moved_on_the_server_is_refused() {
    let server = Server::start();
    let (ada, bob) = (User::new("ada"), User::new("bob"));
    let alice = Repo::clone(&ada, &server.url(), &[]);
    alice.write("file", "alice\n");
    alice.ok(&["describe", "Shared work"]);
    alice.ok(&["push"]);

    let bobs = Repo::clone(&bob, &server.url(), &[]);
    let change = alice.full_change();
    bobs.ok(&["fetch", "--change", &change]);
    bobs.ok(&["edit", &change]);
    assert_eq!(bobs.read("file"), "alice\n");
    bobs.write("file", "bob\n");
    bobs.ok(&["push", &change]);

    alice.write("file", "alice again\n");
    let error = alice.fails(&["push"]);
    assert!(error.contains("is stale"), "{error}");
    alice.ok(&["fetch"]);
    assert!(alice.ok(&["status"]).contains("Divergent"));
    alice.ok(&["converge", &change]);
    assert!(alice.ok(&["push"]).starts_with("Pushed "));
}

#[test]
fn watch_follows_the_remote_events() {
    let server = Server::start();
    let ada = User::new("ada");
    let alice = Repo::clone(&ada, &server.url(), &[]);
    let watcher = Repo::clone(&ada, &server.url(), &[]);
    let (mut watch, lines) = watcher.spawn(&["watch", "--kind", "target.advanced", "--since", "0"]);
    alice.write("file", "content\n");
    alice.ok(&["land"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the landing on main within the deadline");
        if line.contains("target.advanced target=main seq=1") {
            break;
        }
    }
    watch.kill().expect("the process is killed");
    watch.wait().expect("the process exits");
}

#[test]
fn clones_make_the_directories_they_go_in() {
    let ada = User::new("ada");
    let origin = Repo::init(&ada);
    let url = origin.root().to_str().expect("the path is UTF-8");
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let cloned = ada
        .command(dir.path(), &["clone", url, "x/y/name"])
        .output()
        .expect("the command runs");
    assert!(cloned.status.success(), "{cloned:?}");
    let root = fs::canonicalize(dir.path().join("x/y/name")).expect("the path resolves");
    let undo = ada
        .command(&root, &["undo"])
        .output()
        .expect("the command runs");
    let error = String::from_utf8_lossy(&undo.stderr);
    assert!(
        error.contains("nothing to undo but the creation of"),
        "{error}"
    );

    let args = ["clone", url, "z/y/name", "--target", "nope"];
    assert!(
        !ada.command(dir.path(), &args)
            .status()
            .expect("the command runs")
            .success()
    );
    assert!(!dir.path().join("z").exists());

    let link = dir.path().join("link");
    std::os::unix::fs::symlink("nowhere", &link).expect("the symlink is created");
    assert!(
        !ada.command(dir.path(), &["clone", url, "link"])
            .status()
            .expect("the command runs")
            .success()
    );
    assert!(link.symlink_metadata().is_ok(), "the symlink stays");
}

#[test]
fn single_name_remotes_can_be_replaced() {
    let repo = Repo::new();
    repo.write(".origin/remote", "http://localhost:7878/demo\n");
    repo.ok(&["status"]);
    let url = "http://localhost:7878/team/demo";
    repo.ok(&["remote", url]);
    assert_eq!(repo.ok(&["remote"]).trim(), url);
}

#[test]
fn a_shallow_clone_keeps_its_identity_when_the_remote_moves() {
    let server = Server::start();
    let user = User::new("ada");
    server.add_policy("\n# policy update\n");
    let clone = Repo::clone(&user, &server.url(), &[]);
    let replacement = Repo::init(&user);
    let path = replacement.root().to_str().expect("the path is UTF-8");
    clone.ok(&["remote", path]);
    let error = clone.fails(&["push"]);
    assert!(error.contains("repository identity mismatch"), "{error}");

    let original = server.dir().join("repos/demo");
    clone.ok(&["remote", original.to_str().expect("the path is UTF-8")]);
    clone.ok(&["fetch"]);
}

#[test]
fn local_paths_are_remotes_served_in_process() {
    let ada = User::new("ada");
    let origin = Repo::init(&ada);
    origin.write("README.md", "hello\n");
    origin.ok(&["land"]);

    let url = origin.root().to_str().expect("the path is UTF-8");
    let clone = Repo::clone(&ada, url, &[]);
    assert_eq!(clone.read("README.md"), "hello\n");
    clone.write("src/lib.rs", "fn lib() {}\n");
    let landed = clone.ok(&["land"]);
    assert!(landed.contains("on main #2"), "{landed}");
    let log = origin.ok(&["log", "main"]);
    assert!(log.contains("◆ main #2"), "{log}");

    let bobs = Repo::clone(&User::new("bob"), url, &[]);
    assert_eq!(bobs.read("src/lib.rs"), "fn lib() {}\n");
    bobs.write("bob.txt", "bob\n");
    let error = bobs.fails(&["land"]);
    assert!(error.contains("authority"), "{error}");
}

#[test]
fn exports_write_only_the_files_of_an_acceptance() {
    let server = Server::start();
    let ada = Repo::clone(&User::new("ada"), &server.url(), &[]);
    ada.write("bin/run", "#!/bin/sh\n");
    fs::set_permissions(ada.path("bin/run"), fs::Permissions::from_mode(0o755))
        .expect("the file is made executable");
    symlink("bin/run", ada.path("run")).expect("the symlink is created");
    ada.ok(&["land"]);

    let token = server.issue_token("user:builder", &["read /"]);
    let out = Repo::empty(&User::anonymous("builder").with_token(&token));
    let export = |url: &str, dir: &str, args: &[&str]| {
        let id = out.ok(&[&["export", url, dir], args].concat());
        id.trim_end().to_owned()
    };
    let built = export(&server.url(), "built", &[]);
    ada.write("bin/run", "#!/bin/bash\n");
    ada.ok(&["land"]);

    let store = server.dir().join("repos/demo");
    let store = store.to_str().expect("the path is UTF-8");
    let local = export(store, "local", &["--acceptance", &built]);
    assert_eq!(local, built);
    for dir in ["built", "local"] {
        assert_eq!(out.read(&format!("{dir}/run")), "#!/bin/sh\n");
        let link = fs::read_link(out.path(dir).join("run")).expect("the symlink is read");
        assert_eq!(link.to_str(), Some("bin/run"));
        let run = fs::metadata(out.path(dir).join("bin/run")).expect("the file exists");
        assert_eq!(run.permissions().mode() & 0o100, 0o100);
        let entries = fs::read_dir(out.path(dir)).expect("the directory is read");
        assert_eq!(entries.count(), 2, "only the snapshot's files");
    }

    let error = out.fails(&["export", &server.url(), "built"]);
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(out.read("built/run"), "#!/bin/sh\n");
    let error = out.fails(&["export", &server.url(), "other", "--repository", &built]);
    assert!(error.contains("repository"), "{error}");
    assert!(!out.path("other").exists());
}

#[test]
fn clones_follow_one_target_and_fetch_others_on_demand() {
    let ada = User::new("ada");
    let origin = Repo::init(&ada);
    origin.write("README.md", "main\n");
    origin.ok(&["land"]);
    origin.ok(&["target", "new", "release", "--from", "main"]);
    origin.ok(&["new", "--on", "release"]);
    origin.write("RELEASE.md", "v1\n");
    origin.ok(&["land"]);

    let url = origin.root().to_str().expect("the path is UTF-8");
    let clone = Repo::clone(&User::new("bob"), url, &["--target", "release"]);
    assert_eq!(clone.read("RELEASE.md"), "v1\n");
    assert!(clone.ok(&["log"]).contains("◆ release #1"));
    let error = clone.fails(&["log", "main"]);
    assert!(error.contains("main"), "not followed: {error}");
    let fetched = clone.ok(&["fetch", "--target", "main"]);
    assert!(fetched.contains("`main`: now followed, at #1"), "{fetched}");
    assert!(clone.ok(&["log", "main"]).starts_with("◆ main #1"));

    let missing = clone.fails(&["clone", url, "elsewhere", "--target", "nope"]);
    assert!(missing.contains("no target `nope`"), "{missing}");
    assert!(
        !clone.path("elsewhere").exists(),
        "a failed clone leaves nothing"
    );
}

#[test]
fn a_move_that_cannot_fetch_moves_nothing() {
    let ada = User::new("ada");
    let origin = Repo::init(&ada);
    origin.write("x", "x\n");
    origin.ok(&["describe", "X"]);
    let change = origin.full_change();
    let url = origin.root().to_str().expect("the path is UTF-8");
    let clone = Repo::clone(&ada, url, &[]);
    clone.ok(&["fetch", "--change", &change]);
    let own = clone.change();

    let away = origin.root().with_extension("away");
    fs::rename(origin.root(), &away).expect("the path is renamed");
    let error = clone.fails(&["edit", &change]);
    assert!(error.contains("remote"), "{error}");
    assert!(!clone.path(".origin/moving").exists());
    clone.write("notes", "mine\n");
    let status = clone.ok(&["status"]);
    assert!(status.contains("A notes\n"), "{status}");
    fs::rename(&away, origin.root()).expect("the path is renamed");
    clone.ok(&["edit", &change]);
    assert_eq!(clone.read("x"), "x\n");

    fs::rename(origin.root(), &away).expect("the path is renamed");
    clone.ok(&["edit", &own]);
    assert_eq!(clone.read("notes"), "mine\n");
}

#[test]
fn a_clone_converges_heads_whose_merge_base_it_never_read() {
    let ada = User::new("ada");
    let origin = Repo::init(&ada);
    origin.write("file", "base\n");
    origin.ok(&["describe", "Shared work"]);
    let change = origin.full_change();
    let pointer = origin.path(".origin/workspace");
    let started = fs::read_to_string(&pointer).expect("the file is readable");
    origin.write("file", "left\n");
    origin.ok(&["describe", "Shared work"]);
    fs::write(&pointer, started).expect("the file is written");
    origin.write("file", "right\n");
    origin.ok(&["describe", "Shared work"]);

    let clone = Repo::clone(
        &ada,
        origin.root().to_str().expect("the path is UTF-8"),
        &[],
    );
    clone.ok(&["fetch", "--change", &change]);
    let converged = clone.ok(&["converge", &change]);
    assert!(converged.starts_with("Converged change "), "{converged}");
    clone.ok(&["edit", &change]);
    let file = clone.read("file");
    assert!(
        file.contains("left\n") && file.contains("right\n"),
        "{file}"
    );
}

#[test]
fn a_repository_with_a_remote_is_no_remote() {
    let ada = User::new("ada");
    let origin = Repo::init(&ada);
    let clone = Repo::clone(
        &ada,
        origin.root().to_str().expect("the path is UTF-8"),
        &[],
    );
    let url = clone.root().to_str().expect("the path is UTF-8");
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let cloned = ada
        .command(dir.path(), &["clone", url, "again"])
        .output()
        .expect("the command runs");
    let error = String::from_utf8_lossy(&cloned.stderr);
    assert!(error.contains("has a remote of its own"), "{error}");
    assert!(!dir.path().join("again").exists());
    let other = Repo::init(&ada);
    other.ok(&["remote", url]);
    let error = other.fails(&["push"]);
    assert!(error.contains("has a remote of its own"), "{error}");
}

#[test]
fn a_tip_clone_accepts_a_restore_but_refuses_an_independent_fork() {
    let owner = User::new("ada");
    let source = Repo::init(&owner);
    for description in ["First update", "Second update"] {
        source.ok(&["new", "--on", "policy", description]);
        let policy = source.read("policy.toml");
        source.write("policy.toml", &format!("{policy}\n# {description}\n"));
        source.ok(&["land"]);
    }
    let url = source.root().to_str().expect("a UTF-8 path");
    let clone = Repo::clone(&owner, url, &[]);
    let log = clone.ok(&["log", "policy"]);
    assert!(
        log.contains("Second update") && !log.contains("First update"),
        "{log}"
    );
    let genesis = clone.read(".origin/identity");
    let fork = Repo::init(&owner);
    let backup = source.path("backup");
    fs::rename(source.path(".origin"), &backup).expect("the stopped store is backed up");
    fs::rename(fork.path(".origin"), source.path(".origin")).expect("the fork takes its path");
    for command in ["fetch", "push"] {
        let error = clone.fails(&[command]);
        assert!(error.contains(genesis.trim()), "{error}");
    }
    fs::rename(source.path(".origin"), fork.path(".origin")).expect("the fork moves back");
    fs::rename(backup, source.path(".origin")).expect("the original is restored");
    clone.ok(&["fetch"]);
    clone.ok(&["push"]);
}

#[test]
fn signing_in_adopts_only_unshared_work_and_keeps_the_originals() {
    let server = Server::start();
    server.add_policy(
        r#"
[[paths]]
path = "private"
grants = { all = "none", "user:ada" = "write" }
"#,
    );
    let seed = Repo::clone(&User::new("ada"), &server.url(), &[]);
    seed.write("shared", "base\n");
    seed.write("private/file", "existing data\n");
    seed.ok(&["land"]);
    let local = User::anonymous("offline");
    let config = local.config().join("config.toml");
    fs::remove_file(&config).expect("use a generated local principal");
    let clone = Repo::clone(&local, &server.url(), &[]);
    clone.write("local", "offline\n");
    clone.ok(&["describe", "Sibling"]);
    clone.ok(&["annotate", "@", "ci.test", "--pass", "--inputs", "local"]);
    clone.ok(&["new", "--on", "main", "Offline"]);
    clone.write("local", "offline\n");
    assert!(clone.ok(&["promote", "@"]).contains("Promoted ci.test"));
    clone.ok(&["annotate", "@", "review", "--pass"]);
    let original = clone.revision();
    clone.ok(&["new", "Stacked"]);
    clone.write("more", "also offline\n");
    let tmp = tempfile::tempdir().expect("a temporary directory");
    let sibling = tmp.path().join("sibling");
    clone.workspace(&sibling, &["--change", "@"]);
    assert!(!sibling.join("private/file").exists());
    let pending = Repo::clone(&local, &server.url(), &[]);
    pending.write("shared", "ours\n");
    seed.write("shared", "theirs\n");
    seed.ok(&["land"]);
    pending.ok(&["pull", "--structured"]);
    let inputs = pending.ok(&["conflicts", "--json"]);
    assert!(inputs.contains("theirs"));
    fs::write(
        config,
        format!("[tokens]\n'{}' = '{}'\n", server.base, Server::token("ada")),
    )
    .expect("the authenticated token is configured");
    clone.ok(&["fetch"]);
    clone.ok(&["describe", "Online"]);
    assert!(clone.ok(&["login"]).contains("user:ada"));
    let head = clone.revision();
    clone.ok(&["login"]);
    assert_eq!(clone.revision(), head);
    let pushed = clone.ok(&["push"]);
    assert!(pushed.contains("0 statements"), "{pushed}");
    clone.ok_in(&sibling, &["login"]);
    assert_eq!(
        fs::read_to_string(sibling.join("private/file")).expect("the file was restored"),
        "existing data\n"
    );
    assert!(
        clone
            .ok_in(&sibling, &["push"])
            .contains("Everything up to date")
    );
    assert!(clone.ok(&["show"]).contains("user:ada"));
    let store = origin_src::store::Store::new(clone.path(".origin"), origin_os::Native::default());
    let original = original
        .parse::<origin_shared::RevisionId>()
        .expect("a revision id");
    let author = store.get(original).expect("the original remains").author;
    assert_ne!(author.to_string(), "user:ada");

    pending.ok(&["login"]);
    let change = pending.full_change();
    pending.ok(&["push"]);
    let fresh = Repo::clone(&User::new("ada"), &server.url(), &[]);
    fresh.ok(&["fetch", "--change", &change]);
    fresh.ok(&["edit", &change]);
    assert_eq!(fresh.ok(&["conflicts", "--json"]), inputs);
}

#[test]
fn a_new_token_is_checked_before_dirty_edits_are_recorded() {
    let server = Server::start();
    let user = User::anonymous("ada");
    let configure = |user_id: &str, token: &str| {
        fs::write(
            user.config().join("config.toml"),
            format!("{user_id}\n[tokens]\n'{}' = '{token}'\n", server.base),
        )
        .expect("the token is configured");
    };
    configure("user = 'ada'", &Server::token("ada"));
    let clone = Repo::clone(&user, &server.url(), &[]);
    clone.write("file", "published");
    clone.ok(&["describe", "Shared"]);
    clone.ok(&["push"]);
    let head = clone.revision();
    clone.write("file", "unsaved");
    configure("user = 'ada'", &Server::token("bob"));
    assert!(clone.fails(&["login"]).contains("cannot re-author shared"));
    assert_eq!(clone.revision(), head);
    assert_eq!(clone.read("file"), "unsaved");
    configure("", &server.issue_token("user:ada", &["read /", "write /"]));
    clone.ok(&["describe", "With a new token"]);
    assert!(clone.ok(&["show"]).contains("user:ada"));
    clone.ok(&["push"]);
}
