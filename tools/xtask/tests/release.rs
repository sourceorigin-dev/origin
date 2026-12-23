//! Releases a small workspace with `cargo xtask release` and `publish`,
//! against a local git remote and the mocks of `gh`, `curl` and
//! `cargo publish` in `release/bin`.
#![cfg(target_os = "linux")]
#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, iter};

use sourceorigin_standard::CommandExt;

/// A workspace of `alpha`, `beta`, which depends on `alpha`, and `tool`,
/// which can't be published, with the state of the mocks beside it.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            dir: tempfile::tempdir().expect("create a directory"),
        };
        for dir in ["registry", "assets", "work/alpha/src", "work/beta/src"] {
            fs::create_dir_all(fixture.path(dir)).expect("create a directory");
        }
        fixture.write("owner", "maintainer");
        fixture.write(
            "work/Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"alpha\", \"beta\", \"tool\"]\n\n\
             [workspace.package]\nversion = \"0.1.0\"\nhomepage = \"https://origin-src.dev\"\n\n\
             [workspace.dependencies]\nalpha = { version = \"0.1.0\", path = \"alpha\" }\n",
        );
        for (name, rest) in [
            ("alpha", ""),
            ("beta", "[dependencies]\nalpha.workspace = true\n"),
            ("tool", ""),
        ] {
            let publish = if name == "tool" {
                "publish = false"
            } else {
                "homepage.workspace = true"
            };
            fixture.write(
                &format!("work/{name}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nversion.workspace = true\n\
                     edition = \"2024\"\ndescription = \"A crate\"\n\
                     license = \"MIT\"\nrepository = \"https://example.com\"\n{publish}\n\n{rest}"
                ),
            );
            fixture.write(&format!("work/{name}/src/lib.rs"), "");
        }
        fixture.write("work/.gitignore", "target\n");
        fixture.write("gitconfig", "[user]\nname = Dev\nemail = dev@example.com\n");
        let origin = fixture.path("origin.git").display().to_string();
        fixture.run("git", &["init", "--quiet", "--bare", &origin]);
        fixture.run("git", &["init", "--quiet", "--initial-branch=main"]);
        fixture.run("git", &["remote", "add", "origin", &origin]);
        fixture.run("cargo", &["generate-lockfile", "--offline"]);
        fixture.commit("feat: start");
        fixture
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().expect("a file has a parent"))
            .expect("create a directory");
        fs::write(path, text).expect("write a file");
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_default()
    }

    /// `program` in the workspace, with the mocks first on its `PATH`.
    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mocks = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/release/bin");
        let path = env::var_os("PATH").expect("PATH is set");
        let mut command = Command::new(program.as_ref());
        command
            .current_dir(self.path("work"))
            .env(
                "PATH",
                env::join_paths(iter::once(mocks).chain(env::split_paths(&path)))
                    .expect("join PATH"),
            )
            .env("MOCK", self.dir.path())
            .env("REAL_CARGO", env!("CARGO"))
            .env("GIT_CONFIG_GLOBAL", self.path("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("CARGO_TARGET_DIR");
        command
    }

    fn run(&self, program: &str, args: &[&str]) -> String {
        self.command(program)
            .args(args)
            .read()
            .expect("the command succeeds")
    }

    /// Commits everything to `main`, pushes it and returns the commit.
    fn commit(&self, subject: &str) -> String {
        self.run("git", &["add", "--all"]);
        self.run(
            "git",
            &["commit", "--quiet", "--allow-empty", "--message", subject],
        );
        self.run("git", &["push", "--quiet", "origin", "main"]);
        self.run("git", &["rev-parse", "HEAD"])
    }

    /// Runs xtask, which must succeed.
    fn xtask(&self, args: &[&str]) {
        self.run(env!("CARGO_BIN_EXE_xtask"), args);
    }

    /// Runs xtask, which must fail, and returns its error.
    fn xtask_error(&self, args: &[&str]) -> String {
        self.command(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .read()
            .expect_err("the command fails")
            .to_string()
    }

    /// The field of the GitHub release, such as its `body`.
    fn release(&self, field: &str) -> String {
        self.read(&format!("release/{field}"))
    }
}

#[test]
fn a_rerun_moves_the_draft_and_keeps_its_edited_notes() {
    let fixture = Fixture::new();
    fixture.xtask(&["release"]);
    let body = fixture.release("body");
    assert!(body.contains("- feat: start"), "{body}");

    let edited = format!("Reviewed by hand.\n\n{body}").replace('\n', "\r\n");
    fixture.write("release/body", &edited);
    fixture.xtask(&["release"]);
    assert_eq!(fixture.release("body"), edited);

    let fixed = fixture.commit("fix: use `<name>` for @someone's <file>");
    fixture.write("on-checks", "echo 'Edited meanwhile.' >>$MOCK/release/body");
    fixture.xtask(&["release"]);
    assert_eq!(fixture.release("commit").trim(), fixed);
    assert_eq!(fixture.release("draft"), "true\n");
    let body = fixture.release("body");
    assert!(body.starts_with("Reviewed by hand.\n"), "{body}");
    assert!(
        body.contains("- fix: use `<name>` for &#64;someone's &lt;file>\n- feat: start\n"),
        "{body}"
    );
    assert!(body.contains("Edited meanwhile."), "{body}");
    assert!(!fixture.read("log").contains("publish"));
}

#[test]
fn publishing_resumes_from_the_commit_of_the_draft() {
    let fixture = Fixture::new();
    fixture.xtask(&["release"]);
    fixture.xtask(&["publish", "--dry-run"]);
    assert!(!fixture.read("log").contains("publish"));

    fixture.write("fail", "beta");
    assert!(fixture.xtask_error(&["publish"]).contains("cargo publish"));
    assert_eq!(fixture.release("draft"), "true\n");

    let released = fixture.run("git", &["rev-parse", "HEAD"]);
    fixture.commit("fix: too late");
    let error = fixture.xtask_error(&["release"]);
    assert!(error.contains("is on crates.io already"), "{error}");

    fs::remove_file(fixture.path("fail")).expect("remove the failure");
    fixture.write("log", "");
    fixture.xtask(&["publish"]);
    assert_eq!(fixture.read("log"), "publish beta\npatch release\n");
    assert_eq!(fixture.release("draft"), "false\n");
    let tag = fixture.run("git", &["ls-remote", "--tags", "origin"]);
    assert!(tag.starts_with(&released), "{tag}");
    fixture.xtask(&["publish"]);
    assert_eq!(fixture.read("log"), "publish beta\npatch release\n");
}

#[test]
fn a_draft_that_changes_while_its_crates_are_published_stays_private() {
    let fixture = Fixture::new();
    fixture.xtask(&["release"]);
    fixture.write("on-publish", "echo built again >>$MOCK/assets/SHA256SUMS");
    let error = fixture.xtask_error(&["publish"]);
    assert!(error.contains("the draft changed"), "{error}");
    assert_eq!(fixture.release("draft"), "true\n");
}

#[test]
fn files_the_release_workflow_did_not_build_from_the_commit_stop_publishing() {
    let fixture = Fixture::new();
    fixture.xtask(&["release"]);
    let archive = "assets/origin-0.1.0-x86_64-unknown-linux-musl.tar.gz";
    fixture.write(archive, "tampered");
    assert!(fixture.xtask_error(&["publish"]).contains("sha256sum"));

    let sums = fixture
        .command("sha256sum")
        .current_dir(fixture.path("assets"))
        .args([
            "origin-0.1.0-aarch64-apple-darwin.tar.gz",
            "origin-0.1.0-x86_64-unknown-linux-musl.tar.gz",
        ])
        .read()
        .expect("checksums");
    fixture.write("assets/SHA256SUMS", &sums);
    let error = fixture.xtask_error(&["publish"]);
    assert!(error.contains("wasn't built from"), "{error}");
    assert!(!fixture.read("log").contains("publish"));
}

#[test]
fn a_crate_without_the_homepage_or_with_a_taken_name_stops_the_release() {
    let fixture = Fixture::new();
    fixture.write("registry/alpha", "{\"vers\":\"1.2.1\",\"yanked\":false}\n");
    fixture.write("owner", "somebody-else");
    let manifest = fixture.read("work/beta/Cargo.toml");
    fixture.write(
        "work/beta/Cargo.toml",
        &manifest.replace("homepage.workspace = true\n", ""),
    );
    fixture.commit("chore: drop the homepage");
    let error = fixture.xtask_error(&["release", "--dry-run"]);
    assert!(error.contains("beta needs the homepage"), "{error}");
    assert!(
        error.contains("alpha on crates.io isn't maintainer's"),
        "{error}"
    );
    assert!(!error.contains("tool needs"), "{error}");
    assert!(!fixture.path("release").exists());
}

#[test]
fn a_new_version_goes_through_a_pull_request_and_keeps_what_breaks() {
    let fixture = Fixture::new();
    fixture.run("git", &["tag", "v0.1.0"]);
    fixture.run("git", &["push", "--quiet", "origin", "v0.1.0"]);
    fixture.commit("feat(cli)!: rename a flag (#12)");
    let error = fixture.xtask_error(&["release", "0.1.1"]);
    assert!(error.contains("is a patch release"), "{error}");
    assert!(!fixture.path("pulls").exists());
    fixture.xtask(&["release"]);
    let manifest = fixture.read("work/Cargo.toml");
    assert_eq!(manifest.matches("\"0.2.0\"").count(), 2, "{manifest}");
    let body = fixture.release("body");
    assert!(
        body.starts_with(
            "## Breaking changes and upgrading\n\n\
             - feat(cli)!: rename a flag (#12). TODO: how to upgrade\n"
        ),
        "{body}"
    );
    assert!(!body.contains("feat: start"), "{body}");
    assert!(fixture.xtask_error(&["publish"]).contains("TODO"));

    fixture.write(
        "release/body",
        &body.replace("TODO: how to upgrade", "Use `--new`."),
    );
    fixture.commit("fix(cli)!: drop an alias (#13)");
    fixture.xtask(&["release"]);
    let body = fixture.release("body");
    assert!(
        body.starts_with(
            "## Breaking changes and upgrading\n\n\
             - fix(cli)!: drop an alias (#13). TODO: how to upgrade\n\n\
             - feat(cli)!: rename a flag (#12). Use `--new`.\n"
        ),
        "{body}"
    );
}
