//! End-to-end tests of permissions: what users see of a server's
//! repository, and what they may change, using the real binary.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

mod common;
#[path = "common/operations.rs"]
mod operations;

use std::fs;

use common::{Repo, Server, User};

/// Rules where everyone may read, and only `alice` may see `secrets`.
/// `alice` may write everything and change the rules. `bob` may write `src`
/// and `policy.toml`, but isn't an admin. Both may land.
const RULES: &str = r#"
[grants]
"user:alice" = ["admin", "land *"]
"user:bob" = ["land *"]

[[paths]]
path = "/"
grants = { all = "read", "user:alice" = "write" }

[[paths]]
path = "src"
grants = { "user:bob" = "write" }

[[paths]]
path = "policy.toml"
grants = { "user:bob" = "write" }

[[paths]]
path = "secrets"
grants = { all = "none", "user:alice" = "write" }
"#;

/// Starts a server with [`RULES`], and returns it with `alice`'s clone, in
/// which she landed a README, a library and a secret.
fn server() -> (Server, Repo) {
    let server = Server::start();
    server.add_policy(RULES);
    let alice = Repo::clone(&User::new("alice"), &server.url(), &[]);
    alice.write("README.md", "hello\n");
    alice.write("src/lib.rs", "fn lib() {}\n");
    alice.write("secrets/key", "hunter2\n");
    alice.ok(&["describe", "First"]);
    alice.ok(&["push"]);
    alice.ok(&["land"]);
    (server, alice)
}

#[test]
fn users_see_and_change_only_what_they_may() {
    let (server, alice) = server();
    assert_eq!(alice.ok(&["whoami"]), "user:alice\n");

    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    assert_eq!(bob.read("src/lib.rs"), "fn lib() {}\n");
    assert!(!bob.path("secrets/key").exists());
    assert!(bob.ok(&["status"]).ends_with("No changes.\n"));

    bob.write("src/lib.rs", "fn lib() { bob() }\n");
    bob.ok(&["describe", "Bob's"]);
    bob.ok(&["push"]);
    bob.ok(&["land"]);
    alice.ok(&["pull"]);
    assert_eq!(alice.read("src/lib.rs"), "fn lib() { bob() }\n");
    assert_eq!(alice.read("secrets/key"), "hunter2\n");

    bob.write("README.md", "bob was here\n");
    let error = bob.fails(&["push"]);
    assert!(error.contains("you may not change `README.md`"), "{error}");

    let anonymous = Repo::clone(&User::anonymous("eve"), &server.url(), &[]);
    assert_eq!(anonymous.read("README.md"), "hello\n");
    assert!(!anonymous.path("secrets").exists());
    assert!(anonymous.ok(&["whoami"]).starts_with("Anonymous"));
    let permissions = anonymous.ok(&["permissions"]);
    assert!(
        permissions.contains("read  /\nnone  secrets\n"),
        "{permissions}"
    );
}

#[test]
fn readable_files_sharing_a_secret_files_content_are_kept() {
    let (server, alice) = server();
    alice.write("public", "hunter2\n");
    alice.ok(&["push"]);
    alice.ok(&["land"]);

    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    assert_eq!(bob.read("public"), "hunter2\n");
    assert!(!bob.path("secrets/key").exists());
    assert!(bob.ok(&["status"]).ends_with("No changes.\n"));
}

#[test]
fn granting_read_access_restores_withheld_files() {
    let (server, _alice) = server();
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    assert!(!bob.path("secrets/key").exists());
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let sibling = dir.path().join("offline");
    bob.workspace(&sibling, &[]);

    let rules = Repo::clone(&User::new("bob"), &server.url(), &["--target", "policy"]);
    let mut policy = rules.read("policy.toml");
    policy.push_str("\n[[paths]]\npath = \"secrets/key\"\ngrants = { \"user:bob\" = \"read\" }\n");
    rules.write("policy.toml", &policy);
    rules.ok(&["describe", "Let bob read the key"]);
    rules.ok(&["push"]);
    let error = rules.fails(&["land"]);
    assert!(error.contains("you may not land on `policy`"), "{error}");

    let admin = Repo::clone(&User::new("alice"), &server.url(), &["--target", "policy"]);
    admin.write("policy.toml", &policy);
    admin.ok(&["describe", "Let bob read the key"]);
    admin.ok(&["push"]);
    admin.ok(&["land"]);

    bob.ok(&["fetch"]);
    assert_eq!(bob.read("secrets/key"), "hunter2\n");
    assert!(bob.ok(&["status"]).ends_with("No changes.\n"));
    drop(server);
    fs::write(sibling.join("src/lib.rs"), "fn edit() {}\n").expect("the file is edited");
    bob.ok_in(&sibling, &["describe", "Offline edit"]);
    assert_eq!(
        fs::read_to_string(sibling.join("secrets/key"))
            .expect("the sibling restores the key offline"),
        "hunter2\n"
    );

    let local = sibling.join("secrets/local");
    fs::write(&local, "unsaved").expect("the file is written");
    let error = bob.fails_in(&sibling, &["workspace", "rm", "."]);
    assert!(error.contains("withheld"), "{error}");
    assert_eq!(
        fs::read_to_string(local).expect("the file remains"),
        "unsaved"
    );
}

#[test]
fn changes_with_hidden_conflicts_wait_for_someone_who_reads_them() {
    let (server, alice) = server();
    let other = Repo::clone(&User::new("alice"), &server.url(), &[]);
    other.write("src/lib.rs", "fn other() {}\n");
    other.write("secrets/key", "other\n");
    other.ok(&["push"]);
    other.ok(&["land"]);
    alice.write("src/lib.rs", "fn mine() {}\n");
    alice.write("secrets/key", "mine\n");
    alice.ok(&["pull"]);
    alice.ok(&["push"]);
    let change = alice.full_change();

    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    bob.ok(&["fetch", "--change", &change]);
    bob.ok(&["show", &change]);
    let before = bob.revision();
    let error = bob.fails(&["edit", &change]);
    assert!(
        error.contains("conflicts in files you can't read"),
        "{error}"
    );
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let workspace = dir.path().join("conflicted");
    let at = workspace.to_str().expect("the path is text");
    let error = bob.fails(&["workspace", "new", at, "--change", &change]);
    assert!(
        error.contains("conflicts in files you can't read"),
        "{error}"
    );
    assert!(!workspace.exists());
    assert_eq!(bob.revision(), before);

    let admin = Repo::clone(&User::new("alice"), &server.url(), &["--target", "policy"]);
    let policy = admin
        .read("policy.toml")
        .replace("all = \"none\"", "all = \"read\"");
    admin.write("policy.toml", &policy);
    admin.ok(&["describe", "Let everyone read secrets"]);
    admin.ok(&["push"]);
    admin.ok(&["land"]);
    for _ in 0..2 {
        let error = bob.fails(&["edit", &change]);
        assert!(error.contains("run `origin fetch`"), "{error}");
    }
    bob.ok(&["fetch"]);
    bob.ok(&["edit", &change]);
    assert!(bob.ok(&["status"]).contains("secrets/key"));
}

#[test]
fn removing_a_workspace_keeps_withheld_edits_under_ignored_directories() {
    let (server, alice) = server();
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let sibling = dir.path().join("other");
    alice.write(".gitignore", "secrets/\n");
    alice.ok(&["land"]);
    alice.workspace(&sibling, &[]);
    let key = sibling.join("secrets/key");
    fs::write(&key, "unsaved").expect("the tracked key is edited");
    fs::remove_file(alice.path("secrets/key")).expect("Alice deletes the key upstream");
    alice.ok(&["land"]);
    let error = bob.fails_in(&sibling, &["pull"]);
    assert!(error.contains("withheld"), "{error}");
    let error = bob.fails_in(&sibling, &["workspace", "rm", "."]);
    assert!(error.contains("withheld"), "{error}");
    assert_eq!(
        fs::read_to_string(&key).expect("the key remains"),
        "unsaved"
    );
    fs::remove_file(key).expect("the key is moved away");
    let ignored = sibling.join("secrets/ignored");
    fs::write(&ignored, "scratch").expect("an ignored file is created");
    let error = bob.fails_in(&sibling, &["workspace", "rm", "."]);
    assert!(error.contains("secrets/ignored"), "{error}");
    fs::remove_file(ignored).expect("the ignored file is moved away");
    bob.ok_in(&sibling, &["workspace", "rm", "."]);
}

#[test]
fn a_grant_restores_both_sides_of_a_rebased_change() {
    let (server, alice) = server();
    alice.write("secrets/key", "replacement\n");
    alice.write("README.md", "Rotate the key\n");
    alice.ok(&["push"]);
    let change = alice.full_change();
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    let policy = Repo::clone(&User::new("bob"), &server.url(), &["--target", "policy"]);
    policy.ok(&["fetch", "--change", &change]);
    policy.ok(&["edit", &change]);
    bob.ok(&["fetch", "--change", &change]);
    bob.ok(&["edit", &change]);

    alice.ok(&["new", "--on", "main", "Advance main"]);
    alice.write("src/other.rs", "fn other() {}\n");
    alice.ok(&["land"]);
    bob.ok(&["pull"]);
    assert!(!bob.path("secrets/key").exists());

    server.add_policy(
        r#"
[[paths]]
path = "secrets"
grants = { "user:bob" = "read" }
"#,
    );
    bob.ok(&["fetch"]);
    assert_eq!(bob.read("secrets/key"), "replacement\n");
    assert!(bob.ok(&["diff"]).contains("-hunter2"));
    policy.ok(&["fetch"]);
    let diff = policy.ok(&["diff"]);
    assert!(
        diff.contains("-hello") && diff.contains("-hunter2"),
        "{diff}"
    );
}

#[test]
fn agents_act_with_scoped_tokens() {
    let (server, alice) = server();
    let output = alice.run(
        alice.root(),
        &[
            "token",
            "issue",
            "--scope",
            "read README.md",
            "--scope",
            "write src",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let token = String::from_utf8(output.stdout).expect("the output is UTF-8");

    let agent = Repo::clone(
        &User::new("alice").with_token(token.trim()),
        &server.url(),
        &[],
    );
    assert_eq!(agent.read("README.md"), "hello\n");
    assert!(
        !agent.path("secrets").exists(),
        "alice reads it, her token doesn't"
    );
    let whoami = agent.ok(&["whoami"]);
    assert_eq!(
        whoami,
        "user:alice\nToken scope: read README.md, write src\n"
    );
    agent.write("src/lib.rs", "fn lib() { agent() }\n");
    agent.ok(&["describe", "The agent's work"]);
    agent.ok(&["push"]);
    let error = agent.fails(&["land"]);
    assert!(error.contains("you may not land on `main`"), "{error}");
    agent.write("README.md", "agent was here\n");
    let error = agent.fails(&["push"]);
    assert!(error.contains("you may not change `README.md`"), "{error}");
    let error = agent.fails(&["token", "issue", "--scope", "write /"]);
    assert!(error.contains("which don't include `write /`"), "{error}");

    let token = server.issue_token("user:agent-1", &["read /"]);
    let other = Repo::clone(
        &User::anonymous("agent-1").with_token(&token),
        &server.url(),
        &[],
    );
    assert_eq!(other.read("README.md"), "hello\n");
    assert!(other.ok(&["whoami"]).starts_with("user:agent-1\n"));
}

#[test]
fn a_rebased_move_leaves_out_moves_the_user_may_not_make() {
    let (server, alice) = server();
    server.add_policy(
        r#"
[[paths]]
path = "secrets"
grants = { "user:bob" = "read" }
"#,
    );
    alice.write("README.md", "hello\nguide\nend\n");
    alice.write("src/a", "head\ntail\n");
    alice.write("src/b", "last\n");
    alice.ok(&["push"]);
    alice.ok(&["land"]);
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    bob.write("src/a", "head\ncall\ntail\n");
    bob.ok(&["record"]);
    bob.move_second_line("src/a", "src/b", 1);

    alice.ok(&["new", "--on", "main", "Move the guide"]);
    alice.apply_operations(serde_json::json!([
        {"op":"move","from":"README.md","range":{"start":2,"count":1},"to":"guide","before":1},
        {"op":"move","from":"src/a","range":{"start":1,"count":2},"to":"guide","before":2},
        {"op":"rename","from":"secrets/key","to":"secrets/old"}
    ]));
    alice.ok(&["push"]);
    alice.ok(&["land"]);

    bob.ok(&["pull"]);
    bob.ok(&["push"]);
    bob.ok(&["land"]);
    assert_eq!(bob.read("src/b"), "call\nlast\n");
}

#[test]
fn users_with_other_rights_take_changes_over() {
    let (server, alice) = server();
    alice.ok(&["new", "Shared work"]);
    alice.write("README.md", "hello, bob\n");
    alice.write("src/lib.rs", "fn lib() { alice() }\n");
    fs::rename(alice.path("secrets/key"), alice.path("secrets/vault")).expect("the file moves");
    alice.ok(&["push"]);
    let change = alice.full_change();
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    bob.ok(&["fetch", "--change", &change]);
    bob.ok(&["edit", &change]);
    bob.ok(&["describe", "Taken over"]);
    bob.ok(&["push", &change]);
    bob.write("src/lib.rs", "fn lib() { bob() }\n");
    bob.ok(&["push", &change]);

    let error = bob.fails(&["abandon", "--reason", "Mine now"]);
    assert!(error.contains("may not issue `core.abandon`"), "{error}");

    alice.ok(&["fetch"]);
    alice.ok(&["land", &change]);
    alice.ok(&["pull"]);
    assert_eq!(alice.read("README.md"), "hello, bob\n");
    assert_eq!(alice.read("src/lib.rs"), "fn lib() { bob() }\n");
}

#[test]
fn users_sharing_a_repository_keep_their_own_rights() {
    let (_server, alice) = server();
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let workspace = dir.path().join("bob");
    alice.workspace(&workspace, &[]);
    let bob = |args: &[&str]| {
        User::new("bob")
            .command(&workspace, args)
            .output()
            .expect("the command runs")
    };
    assert!(bob(&["fetch"]).status.success());

    alice.write("README.md", "hello, alice\n");
    alice.ok(&["push"]);
    fs::write(workspace.join("README.md"), "hello, bob\n").expect("the file is written");
    let pushed = bob(&["push"]);
    let error = String::from_utf8_lossy(&pushed.stderr);
    assert!(error.contains("you may not change `README.md`"), "{error}");
}

#[test]
fn users_who_never_synced_push_with_their_own_rights() {
    let server = Server::start();
    server.add_policy(RULES);
    let bob = Repo::clone(&User::new("bob"), &server.url(), &[]);
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let workspace = dir.path().join("alice");
    let alice = User::new("alice");
    let path = workspace.to_str().expect("the path is UTF-8");
    let made = alice
        .command(bob.root(), &["workspace", "new", path])
        .output();
    assert!(made.expect("the command runs").status.success());
    let alice = |args: &[&str]| {
        alice
            .command(&workspace, args)
            .output()
            .expect("the command runs")
    };
    fs::write(workspace.join("README.md"), "hello\n").expect("the file is written");
    assert!(alice(&["describe", "Readme"]).status.success());
    let pushed = alice(&["push"]);
    assert!(
        pushed.status.success(),
        "{}",
        String::from_utf8_lossy(&pushed.stderr)
    );

    let access = bob.path(".origin/access");
    let kept = || {
        fs::read_dir(&access)
            .expect("the directory is readable")
            .count()
    };
    let fetch = |scope: &[&str]| {
        let token = server.issue_token("user:alice", scope);
        let rotated = User::new("alice").with_token(&token);
        let fetched = rotated
            .command(&workspace, &["fetch"])
            .output()
            .expect("the command runs");
        assert!(fetched.status.success());
        kept()
    };
    let before = kept();
    let scoped = fetch(&["read /", "write /"]);
    assert_eq!(scoped, before + 1);
    assert_eq!(fetch(&["write /", "read /"]), scoped);
}

#[test]
fn tokens_of_one_user_keep_their_own_rights() {
    let (server, alice) = server();
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let token = server.issue_token("user:alice", &["read src", "write src"]);
    let agent = User::new("alice").with_token(&token);
    let workspace = dir.path().join("agent");
    alice.workspace(&workspace, &[]);
    let fetched = agent
        .command(&workspace, &["fetch"])
        .output()
        .expect("the command runs");
    assert!(fetched.status.success());

    let own = dir.path().join("own");
    alice.workspace(&own, &[]);
    assert_eq!(
        fs::read_to_string(own.join("secrets/key")).expect("the file is readable"),
        "hunter2\n"
    );
    fs::write(own.join("README.md"), "hello, alice\n").expect("the file is written");
    let pushed = User::new("alice")
        .command(&own, &["push"])
        .output()
        .expect("the command runs");
    assert!(
        pushed.status.success(),
        "{}",
        String::from_utf8_lossy(&pushed.stderr)
    );
}
