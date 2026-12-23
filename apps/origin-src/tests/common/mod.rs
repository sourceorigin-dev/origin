//! Helpers for the end-to-end tests, which run the real `origin` binary.
//! Plugin tests in other packages include them too.

#![allow(
    dead_code,
    reason = "each test binary uses its own subset of the helpers"
)]

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Returns the path of the `origin` binary: this package's, or for a
/// plugin's tests, the one built next to the plugin in the same target
/// directory.
pub fn origin() -> PathBuf {
    if let Some(origin) = option_env!("CARGO_BIN_EXE_origin") {
        return PathBuf::from(origin);
    }
    let exe = env::current_exe().expect("the test binary has a path");
    let origin = exe
        .ancestors()
        .map(|dir| dir.join("origin"))
        .find(|origin| origin.is_file())
        .unwrap_or_default();
    assert!(
        origin.exists(),
        "build `origin` first, such as with `cargo build --bin origin`"
    );
    origin
}

/// Returns `$PATH` with the directory holding `origin` and the plugins built
/// with it added first.
pub fn path_with_plugins() -> OsString {
    let bin = origin().parent().expect("the path has a parent").to_owned();
    let paths = env::var_os("PATH").unwrap_or_default();
    env::join_paths([bin].into_iter().chain(env::split_paths(&paths))).expect("the paths join")
}

/// A user with their own configuration directory, and so their own node
/// key, and the token they send to servers, if any. Clones share the
/// directory.
#[derive(Clone)]
pub struct User {
    config: Arc<tempfile::TempDir>,
    token: Option<String>,
}

impl User {
    /// Creates a user named `name`, whose node is named after them, with the
    /// token [`Server`] knows them by.
    pub fn new(name: &str) -> Self {
        Self {
            token: Some(Server::token(name)),
            ..Self::anonymous(name)
        }
    }

    /// Creates a user named `name` without a token, whom servers don't know.
    pub fn anonymous(name: &str) -> Self {
        let config = tempfile::tempdir().expect("a temporary directory is created");
        fs::write(
            config.path().join("config.toml"),
            format!("user = \"{name}\"\n"),
        )
        .expect("the file is written");
        Self {
            config: Arc::new(config),
            token: None,
        }
    }

    /// Returns a copy of the user that sends `token` instead.
    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: Some(token.to_owned()),
            ..self.clone()
        }
    }

    /// Returns the user's configuration directory.
    pub fn config(&self) -> &Path {
        self.config.path()
    }

    /// Starts a long-running command in `cwd`. Returns the process and a
    /// receiver of its output lines as they arrive.
    pub fn spawn(&self, cwd: &Path, args: &[&str]) -> (Child, mpsc::Receiver<String>) {
        let mut child = self
            .command(cwd, args)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the command starts");
        let stdout = BufReader::new(child.stdout.take().expect("the stdout is piped"));
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                if send.send(line.expect("the line is read")).is_err() {
                    break;
                }
            }
        });
        (child, receive)
    }

    /// Builds an `origin` command with `args` that runs in `cwd` as this user,
    /// with the plugins built with it on `$PATH`. Plugins keep their state in
    /// the user's configuration directory.
    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(origin());
        command
            .args(args)
            .current_dir(cwd)
            .env("ORIGIN_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.config().join("state"))
            .env("PATH", path_with_plugins())
            .env_remove("ORIGIN_TOKEN");
        if let Some(token) = &self.token {
            command.env("ORIGIN_TOKEN", token);
        }
        command
    }
}

/// A temporary working copy and its user.
pub struct Repo {
    dir: tempfile::TempDir,
    user: User,
}

impl Repo {
    /// Creates a repository owned by a new user, `ada`.
    pub fn new() -> Self {
        Self::init(&User::new("ada"))
    }

    /// Creates a repository owned by `user`.
    pub fn init(user: &User) -> Self {
        let repo = Self::empty(user);
        repo.ok(&["init"]);
        repo
    }

    /// Clones `url` as `user`, passing `args` to `clone` as well.
    pub fn clone(user: &User, url: &str, args: &[&str]) -> Self {
        let repo = Self::empty(user);
        let root = repo.root().to_str().expect("the path is UTF-8").to_owned();
        repo.ok(&[&["clone", url, &root], args].concat());
        repo
    }

    /// Returns a copy of `tests/fixtures/layout-1`, a repository in store layout 1,
    /// owned by a new user, `ada`, with its working copy's files. It holds landed
    /// changes in a pack, an op log, a statement, and the working copy's change,
    /// which waits to land on `main`.
    pub fn layout_1() -> Self {
        let repo = Self::empty(&User::new("ada"));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/layout-1");
        Self::copy_dir(&fixture, &repo.path(".origin"));
        for shard in 0..=u8::MAX {
            fs::create_dir_all(repo.path(&format!(".origin/objects/loose/{shard:02x}")))
                .expect("the shard is created");
        }
        repo.write("file", "three\n");
        repo.write("src/main.rs", "fn main() {}\n");
        repo
    }

    /// Copies the files under `from` to `to`, creating the directories.
    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir_all(to).expect("the directory is created");
        for entry in fs::read_dir(from).expect("the directory is listed") {
            let entry = entry.expect("the entry is read");
            let to = to.join(entry.file_name());
            if entry.path().is_dir() {
                Self::copy_dir(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), to).expect("the file is copied");
            }
        }
    }

    fn empty(user: &User) -> Self {
        Self {
            dir: tempfile::tempdir().expect("a temporary directory is created"),
            user: user.clone(),
        }
    }

    /// The root of the working copy.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Returns the user's configuration directory.
    pub fn config(&self) -> &Path {
        self.user.config()
    }

    /// Returns the repository's user.
    pub fn user(&self) -> &User {
        &self.user
    }

    /// Runs `origin` in `cwd` as the repository's user.
    pub fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().expect("the command runs")
    }

    /// Builds an `origin` command with `args` that runs in `cwd` as the
    /// repository's user.
    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        self.user.command(cwd, args)
    }

    /// Starts a long-running command, such as `watch`. Returns the process and a
    /// receiver of its output lines as they arrive.
    pub fn spawn(&self, args: &[&str]) -> (Child, mpsc::Receiver<String>) {
        self.user.spawn(self.root(), args)
    }

    /// Returns the full id of the working copy's revision.
    pub fn revision(&self) -> String {
        self.read(".origin/workspace").trim_end().to_owned()
    }

    /// Runs a command that must succeed, returning its output.
    pub fn ok(&self, args: &[&str]) -> String {
        self.ok_in(self.root(), args)
    }

    /// Runs a command in `cwd` that must succeed, returning its output.
    pub fn ok_in(&self, cwd: &Path, args: &[&str]) -> String {
        let [output, _] = self.ok_with_errors(cwd, args);
        output
    }

    /// Runs a command in `cwd` that must succeed, returning its output and what
    /// it wrote to the standard error.
    pub fn ok_with_errors(&self, cwd: &Path, args: &[&str]) -> [String; 2] {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "`origin {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        [output.stdout, output.stderr]
            .map(|bytes| String::from_utf8(bytes).expect("the output is UTF-8"))
    }

    /// Runs a command that must fail, returning its error.
    pub fn fails(&self, args: &[&str]) -> String {
        self.fails_in(self.root(), args)
    }

    /// Runs `origin` in `cwd`, which must fail, and returns its errors.
    pub fn fails_in(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.run(cwd, args);
        assert!(
            !output.status.success(),
            "`origin {}` succeeded",
            args.join(" ")
        );
        String::from_utf8(output.stderr).expect("the output is UTF-8")
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root().join(path)
    }

    pub fn write(&self, path: &str, content: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().expect("the path has a parent"))
            .expect("the directory is created");
        fs::write(path, content).expect("the file is written");
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).expect("the file is readable")
    }

    /// The short id of the working copy's change.
    pub fn change(&self) -> String {
        let status = self.ok(&["status"]);
        let line = status.lines().next().expect("the output has the line");
        let headline = line
            .strip_prefix("Working copy: ")
            .expect("the prefix is there");
        headline
            .split(' ')
            .next()
            .expect("the line has a word")
            .to_owned()
    }

    /// Returns the full id of the working copy's change.
    pub fn full_change(&self) -> String {
        let show = self.ok(&["show"]);
        let line = show.lines().next().expect("the output has the line");
        let change = line.strip_prefix("Change ").expect("the prefix is there");
        change
            .split(' ')
            .next()
            .expect("the line has a word")
            .to_owned()
    }

    /// Lands a policy that makes `main` require a passing `ci.test` result from
    /// the `runners` group, which includes `ada`.
    pub fn require_tests(&self) {
        self.ok(&["new", "--on", "policy", "Require tests"]);
        let policy = self
            .read("policy.toml")
            .replace("# [groups]", "[groups]")
            .replace(
                "# runners = [\"node:ci-1\"]",
                "runners = [\"node:ci-1\", \"user:ada\"]",
            )
            .replace("# require", "require");
        self.write("policy.toml", &policy);
        assert!(self.ok(&["land"]).contains(" on policy #1\n"));
    }

    /// Creates a workspace at `path` and returns its change.
    pub fn workspace(&self, path: &Path, args: &[&str]) -> String {
        let path = path.to_str().expect("the path is UTF-8");
        let output = self.ok(&[&["workspace", "new", path], args].concat());
        let line = output.lines().nth(1).expect("the output has the line");
        let headline = line
            .strip_prefix("Working copy: ")
            .expect("the prefix is there");
        headline
            .split(' ')
            .next()
            .expect("the line has a word")
            .to_owned()
    }

    /// Returns the path of the file in which the store keeps the object holding
    /// `content`.
    pub fn stored_object(&self, content: &[u8]) -> PathBuf {
        let hex = origin_shared::EncodedObject::blob(content).id().to_hex();
        self.path(&format!(
            ".origin/objects/loose/{}/{}",
            &hex[..2],
            &hex[2..]
        ))
    }

    /// Runs `origin <args>` in `cwd` until it reads the stored object holding
    /// `content`. Once `ready` returns true, kills the process, as a crash
    /// would, and then stores the object again.
    pub fn crash_reading(
        &self,
        cwd: &Path,
        content: &[u8],
        args: &[&str],
        ready: impl Fn() -> bool,
    ) {
        let stored = self.stored_object(content);
        let object = fs::read(&stored).expect("the file is readable");
        fs::remove_file(&stored).expect("the file is removed");
        let fifo = Command::new("mkfifo")
            .arg(&stored)
            .status()
            .expect("mkfifo runs");
        assert!(fifo.success());
        let mut child = self
            .user
            .command(cwd, args)
            .stdout(Stdio::null())
            .spawn()
            .expect("the command starts");
        // wall-clock: opening the pipe blocks until the command opens it, so it is polled.
        let (opened, open) = mpsc::channel();
        let pipe = stored.clone();
        thread::spawn(move || opened.send(OpenOptions::new().write(true).open(pipe)));
        let deadline = Instant::now() + Duration::from_secs(20);
        let _pipe = loop {
            if let Ok(pipe) = open.recv_timeout(Duration::from_millis(20)) {
                break pipe.expect("the pipe opens");
            }
            assert!(
                child
                    .try_wait()
                    .expect("the process status is readable")
                    .is_none(),
                "it never read it"
            );
            assert!(Instant::now() < deadline, "it never read it in time");
        };
        while !ready() {
            assert!(Instant::now() < deadline, "never ready");
            // wall-clock: polls the command's state, which it reports to nothing the test can await.
            thread::sleep(Duration::from_millis(20));
        }
        child.kill().expect("the process is killed");
        child.wait().expect("the process exits");
        fs::remove_file(&stored).expect("the file is removed");
        fs::write(&stored, object).expect("the file is written");
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o444))
            .expect("the permissions are set");
    }
}

/// A running `origin serve` hosting one repository, `demo`, which the
/// server's node, `hosted`, orders. Each of [`Server::USERS`] signs in with
/// [`Server::token`]. The server is killed when dropped.
pub struct Server {
    dir: tempfile::TempDir,
    child: Child,
    /// The server's base URL.
    pub base: String,
}

impl Server {
    /// The users the server knows.
    pub const USERS: [&str; 4] = ["ada", "bob", "carol", "alice"];

    /// Returns the static token of `user`.
    pub fn token(user: &str) -> String {
        format!("token-{user}")
    }

    pub fn start() -> Self {
        Self::start_with(&[])
    }

    /// Starts a server whose repository was made by `origin repo create` with
    /// `args`, such as `--admin user:alice`.
    pub fn start_with(args: &[&str]) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let config = dir.path().join("origin-server.toml");
        let tokens: Vec<_> = Self::USERS
            .iter()
            .map(|user| format!("\"user:{user}\" = \"{}\"", Self::token(user)))
            .collect();
        let tokens = tokens.join("\n");
        fs::write(
            &config,
            format!(
                "listen = \"127.0.0.1:0\"\nnode = \"hosted\"\n[repos]\n\"team/demo\" = \"repos/demo\"\n\
                 [tokens]\n{tokens}"
            ),
        )
        .expect("the file is written");
        let server = |args: &[&str]| {
            let mut command = Command::new(origin());
            command.args(args).arg("--config").arg(&config);
            command
        };
        let created = server(&[&["repo", "create"], args].concat())
            .arg(dir.path().join("repos/demo"))
            .output()
            .expect("the command runs");
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
        let (child, base) = Self::serve(&config);
        Self { dir, child, base }
    }

    /// Runs `origin serve` with `config`. Returns the process and its base URL
    /// once it listens. Kills the process and panics if it prints anything else
    /// first.
    #[expect(clippy::panic, reason = "A test helper fails by panicking.")]
    fn serve(config: &Path) -> (Child, String) {
        let mut child = Command::new(origin())
            .args(["serve", "--config"])
            .arg(config)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");
        let mut line = String::new();
        let read =
            BufReader::new(child.stdout.take().expect("the stdout is piped")).read_line(&mut line);
        let Some(base) = line.trim().strip_prefix("Listening on ") else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("`origin serve` printed {line:?} ({read:?}), not its address");
        };
        let base = base.to_owned();
        (child, base)
    }

    /// Kills the server, runs `meanwhile`, then serves the repository again at
    /// the same address.
    pub fn restart(&mut self, meanwhile: impl FnOnce()) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        meanwhile();
        let config = self.dir().join("origin-server.toml");
        let address = self
            .base
            .strip_prefix("http://")
            .expect("the prefix is there");
        let toml = fs::read_to_string(&config).expect("the file is readable");
        let toml = toml.replace("127.0.0.1:0", address);
        fs::write(&config, toml).expect("the file is written");
        let (child, base) = Self::serve(&config);
        assert_eq!(base, self.base);
        self.child = child;
    }

    /// Returns the directory that holds the server's configuration, key and
    /// repositories.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Returns the URL of `demo`.
    pub fn url(&self) -> String {
        format!("{}/team/demo", self.base)
    }

    /// Adds `rules` to `demo`'s `policy.toml` and lands them on `policy`. It
    /// lands through the repository's path, as the server's own user, who runs
    /// its node.
    pub fn add_policy(&self, rules: &str) {
        let operator = User::anonymous("operator");
        fs::write(
            operator.config().join("config.toml"),
            "user = \"operator\"\nnode = \"hosted\"\n",
        )
        .expect("the file is written");
        fs::copy(
            self.dir().join("node.key"),
            operator.config().join("node.key"),
        )
        .expect("the key is copied");
        let path = self.dir().join("repos/demo");
        let policy = Repo::clone(
            &operator,
            path.to_str().expect("the path is UTF-8"),
            &["--target", "policy"],
        );
        let mut toml = policy.read("policy.toml");
        toml.push_str(rules);
        policy.write("policy.toml", &toml);
        policy.ok(&["describe", "Change the rules"]);
        let landed = policy.ok(&["land"]);
        assert!(landed.contains("Landed change"), "{landed}");
    }

    /// Signs a token for `principal` with `scope`, using the server's key.
    pub fn issue_token(&self, principal: &str, scope: &[&str]) -> String {
        let mut command = Command::new(origin());
        command
            .args(["token", "issue", "--as", principal, "--config"])
            .arg(self.dir().join("origin-server.toml"));
        for capability in scope {
            command.args(["--scope", capability]);
        }
        let output = command.output().expect("the command runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("the output is UTF-8")
            .trim()
            .to_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
