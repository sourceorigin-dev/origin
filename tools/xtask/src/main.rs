//! Development tasks for the origin workspace, run with `cargo xtask <task>`.

mod check_changed;
mod release;

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, iter};

use anyhow::{Context, Result};
use clap::Parser;
use origin_src::fixture::FixtureTree;
use sourceorigin_standard::check_changed::DEFAULT_BASE;
use sourceorigin_standard::release::Version;
use sourceorigin_standard::{CommandExt, Workspace, rules};

use crate::release::{Archive, Crates, Release};

/// Development tasks for the origin workspace.
#[derive(Parser)]
enum Task {
    /// Time origin against git on the same working tree with hyperfine,
    /// locally and syncing with a server, and write docs/benchmarks.md.
    BenchGit(BenchGit),
    /// Append a line to files spread across a directory, as the benchmarks
    /// do between runs.
    Edit {
        /// The directory.
        dir: PathBuf,
        /// How many files to edit.
        count: usize,
    },
    /// Check the engineering standard's rules, or run one of its commands.
    #[command(disable_help_flag = true)]
    Standard {
        /// Its arguments, which `--help` lists.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run CI's quick checks, for only what changed since the merge base with
    /// a branch.
    CheckChanged {
        /// The branch.
        #[arg(default_value = DEFAULT_BASE)]
        base: String,
    },
    /// Leave a draft GitHub release to review. Run it again to continue one
    /// that stopped, or to move the draft to the commit checked out.
    Release {
        /// The version, such as 0.2.0: by default, the one in Cargo.toml if
        /// it isn't released, else the next minor version.
        version: Option<Version>,
        /// A Markdown file that starts a new draft's notes, above the changelog.
        #[arg(long)]
        notes: Option<PathBuf>,
        /// Package the crates, and only print the other steps.
        #[arg(long)]
        dry_run: bool,
    },
    /// Publish the reviewed draft: its crates, then the GitHub release. Run
    /// it again to continue one that stopped.
    Publish {
        /// The version, which must be the one in Cargo.toml, the default.
        version: Option<Version>,
        /// Check the draft, and only print the steps that publish.
        #[arg(long)]
        dry_run: bool,
    },
    /// Package the crates, and use the packages from outside the workspace.
    Package {
        /// Arguments for `cargo package`, such as `--allow-dirty`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build the CLI's release archive into target/dist.
    Dist {
        /// The Rust target to build for, which this machine must run.
        target: String,
    },
}

fn main() -> Result<ExitCode> {
    let root: PathBuf = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .read()?
        .into();
    let workspace = Workspace::new(&root);
    match Task::parse() {
        Task::BenchGit(bench) => bench.run(workspace)?,
        Task::Edit { dir, count } => edit(&dir, count)?,
        Task::Standard { args } => return Ok(rules::run(workspace.root(), args)?),
        Task::CheckChanged { base } => {
            return Ok(check_changed::CI.run(workspace.root(), &base)?);
        }
        Task::Release {
            version,
            notes,
            dry_run,
        } => Release::new(workspace, version, dry_run)?.draft(notes.as_deref())?,
        Task::Publish { version, dry_run } => {
            let version = version.map_or_else(|| Crates::read(workspace)?.version(), Ok)?;
            Release::new(workspace, Some(version), dry_run)?.publish()?;
        }
        Task::Package { args } => Crates::read(workspace)?.package(&args)?,
        Task::Dist { target } => {
            Archive::new(Crates::read(workspace)?.version()?, target).build(workspace)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Appends a line to `count` files spread evenly across `dir`, so that both
/// tools see real content changes.
fn edit(dir: &Path, count: usize) -> Result<()> {
    fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            if name == ".git" || name == ".origin" {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                walk(&entry.path(), files)?;
            } else if file_type.is_file() {
                files.push(entry.path());
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    walk(dir, &mut files)?;
    let step = (files.len() / count.max(1)).max(1);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    for file in files.iter().step_by(step).take(count) {
        let mut file = OpenOptions::new().append(true).open(file)?;
        writeln!(file, "// edited {stamp}")?;
    }
    Ok(())
}

/// Times origin against git with hyperfine.
#[derive(clap::Args)]
struct BenchGit {
    /// How many files the synthetic tree has.
    #[arg(long, default_value_t = FixtureTree::LARGE.files)]
    files: usize,
    /// Benchmark a copy of this working tree instead of a synthetic one.
    #[arg(long)]
    tree: Option<PathBuf>,
}

impl BenchGit {
    fn run(&self, workspace: Workspace) -> Result<()> {
        Command::new("hyperfine")
            .arg("--version")
            .stdout(Stdio::null())
            .run()?;
        workspace
            .command("cargo")
            .args([
                "build",
                "--locked",
                "--release",
                "--package",
                "origin-src",
                "--bin",
                "origin",
            ])
            .run()?;
        let target = workspace.target_dir()?;

        let base = target.join("bench-git");
        if base.exists() {
            fs::remove_dir_all(&base)?;
        }
        let config = base.join("config");
        fs::create_dir_all(&config)?;
        fs::write(config.join("config.toml"), "user = \"bench\"\n")?;
        for dir in ["origin", "git"] {
            self.populate(&base.join(dir))?;
        }
        let mut bench = Bench {
            origin: target.join("release/origin").canonicalize()?,
            xtask: env::current_exe()?,
            origin_dir: base.join("origin").canonicalize()?,
            git_dir: base.join("git").canonicalize()?,
            config,
            base,
            report: self.report_header()?,
        };
        bench.local()?;
        bench.sync(self)?;

        let path = workspace.root().join("docs/benchmarks.md");
        fs::create_dir_all(path.parent().context("docs has a parent")?)?;
        fs::write(&path, bench.report)?;
        println!("Wrote {}", path.canonicalize()?.display());
        Ok(())
    }

    /// Fills `dir` with the working tree under test.
    fn populate(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        match &self.tree {
            Some(tree) => {
                let mut entries = Vec::new();
                for entry in fs::read_dir(tree)? {
                    let path = entry?.path();
                    if !path.ends_with(".git") && !path.ends_with(".origin") {
                        entries.push(path);
                    }
                }
                if !entries.is_empty() {
                    Command::new("cp").arg("-a").args(entries).arg(dir).run()?;
                }
            }
            None => FixtureTree {
                files: self.files,
                ..FixtureTree::LARGE
            }
            .write(dir)?,
        }
        Ok(())
    }

    /// Environment variables that set a git identity and disable the user's
    /// git configuration (hooks, fsmonitor), which would skew the results.
    /// Origin's identity comes from its configuration directory.
    fn environment() -> impl Iterator<Item = (&'static str, &'static str)> {
        iter::empty()
            .chain([
                ("GIT_AUTHOR_NAME", "Bench"),
                ("GIT_AUTHOR_EMAIL", "bench@example.com"),
            ])
            .chain([
                ("GIT_COMMITTER_NAME", "Bench"),
                ("GIT_COMMITTER_EMAIL", "bench@example.com"),
            ])
            .chain([
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ])
    }

    fn report_header(&self) -> Result<String> {
        let cpu = fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|info| {
                info.lines()
                    .find_map(|line| line.strip_prefix("model name"))
                    .map(|name| name.trim_start_matches([' ', '\t', ':']).to_owned())
            })
            .unwrap_or_else(|| "unknown".to_owned());
        let git = String::from_utf8(Command::new("git").arg("--version").output()?.stdout)?;
        let tree = match &self.tree {
            Some(tree) => format!("a copy of `{}`", tree.display()),
            None => format!("a synthetic tree of {} files", self.files),
        };
        Ok(format!(
            "# Benchmarks: origin vs git\n\n\
             Generated by `just bench-git` on {tree}.\n\n\
             - CPU: {cpu}\n- {}\n",
            git.trim()
        ))
    }
}

/// One side of a scenario: an optional command run before each timed run,
/// and the timed command.
type Side = (Option<String>, String);

/// A benchmark run: the origin and git working copies under test, and the
/// report being written.
struct Bench {
    origin: PathBuf,
    xtask: PathBuf,
    base: PathBuf,
    config: PathBuf,
    origin_dir: PathBuf,
    git_dir: PathBuf,
    report: String,
}

impl Bench {
    /// Quotes `path` as one `sh` word: wraps it in single quotes, writing
    /// each `'` inside it as `'\''`.
    fn quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    fn shell(dir: &Path, command: &str) -> String {
        format!("cd {} && {command}", Self::quote(dir))
    }

    /// Returns a shell command that runs origin in `dir`.
    fn origin_in(&self, dir: &Path, command: &str) -> String {
        Self::shell(dir, &format!("{} {command}", Self::quote(&self.origin)))
    }

    /// Returns a shell command that runs origin in origin's working copy.
    fn origin(&self, command: &str) -> String {
        self.origin_in(&self.origin_dir, command)
    }

    /// Returns a shell command that runs git in git's working copy.
    fn git(&self, command: &str) -> String {
        Self::shell(&self.git_dir, command)
    }

    /// Returns a shell command that edits 100 files of the working copy in
    /// `dir`.
    fn edit(&self, dir: &Path) -> String {
        format!("{} edit {} 100", Self::quote(&self.xtask), Self::quote(dir))
    }

    /// Runs origin with `args` in `dir`, outside of hyperfine.
    fn run_origin(&self, dir: &Path, args: &[&str]) -> Result<()> {
        Ok(Command::new(&self.origin)
            .args(args)
            .current_dir(dir)
            .env("ORIGIN_CONFIG_DIR", &self.config)
            .stdout(Stdio::null())
            .run()?)
    }

    /// Runs git with `args` in `dir`, outside of hyperfine.
    fn run_git(dir: &Path, args: &[&str]) -> Result<()> {
        Ok(Command::new("git")
            .args(args)
            .current_dir(dir)
            .envs(BenchGit::environment())
            .stdout(Stdio::null())
            .run()?)
    }

    /// Times both sides with hyperfine and appends the results to the report.
    fn scenario(&mut self, title: &str, runs: &[&str], origin: Side, git: Side) -> Result<()> {
        let markdown = self.base.join("scenario.md");
        let mut hyperfine = Command::new("hyperfine");
        hyperfine
            .args(runs)
            .arg("--shell=sh")
            .arg("--export-markdown")
            .arg(&markdown);
        for (name, (prepare, command)) in [("origin", origin), ("git", git)] {
            if let Some(prepare) = prepare {
                hyperfine.arg("--prepare").arg(prepare);
            }
            hyperfine.arg("--command-name").arg(name).arg(command);
        }
        hyperfine
            .envs(BenchGit::environment())
            .env("ORIGIN_CONFIG_DIR", &self.config)
            .run()?;
        writeln!(
            self.report,
            "\n## {title}\n\n{}",
            fs::read_to_string(&markdown)?
        )?;
        Ok(())
    }

    /// Times recording and inspecting the working copy. Origin has no commit
    /// command: the closest is `new`, which records the working copy into the
    /// current change and starts the next one.
    fn local(&mut self) -> Result<()> {
        let init = Self::shell(
            &self.origin_dir,
            &format!("rm -rf .origin && {} init", Self::quote(&self.origin)),
        );
        self.scenario(
            "First commit of the whole tree (`origin new`)",
            &["--runs", "5"],
            (Some(init), self.origin("new bench")),
            (
                Some(self.git("rm -rf .git && git init -q -b main")),
                self.git("git add -A && git commit -qm bench"),
            ),
        )?;
        self.scenario(
            "Status, nothing changed",
            &["--warmup", "3"],
            (None, self.origin("status")),
            (None, self.git("git status --porcelain")),
        )?;
        self.scenario(
            "Status, 100 files edited",
            &["--warmup", "1"],
            (Some(self.edit(&self.origin_dir)), self.origin("status")),
            (
                Some(self.edit(&self.git_dir)),
                self.git("git status --porcelain"),
            ),
        )?;
        self.scenario(
            "Commit, 100 files edited (`origin new`)",
            &["--warmup", "1"],
            (Some(self.edit(&self.origin_dir)), self.origin("new bench")),
            (
                Some(self.edit(&self.git_dir)),
                self.git("git add -A && git commit -qm bench"),
            ),
        )
    }

    /// Times cloning, pushing and pulling. Origin serves over HTTP on
    /// localhost. Git uses its pack protocol on a local bare repository, which
    /// skips the network stack. Origin starts from a clone with the tree
    /// landed, and git from its working copy after pushing it.
    fn sync(&mut self, task: &BenchGit) -> Result<()> {
        let server = Server::start(&self.origin, &self.base, &self.config)?;
        let (seed, clone) = (
            self.base.join("origin-seed"),
            self.base.join("origin-clone"),
        );
        self.run_origin(&self.base, &["clone", &server.url, &seed.to_string_lossy()])?;
        task.populate(&seed)?;
        self.run_origin(&seed, &["land"])?;
        let (remote, git_clone) = (self.base.join("remote.git"), self.base.join("git-clone"));
        let remote_path = remote.to_string_lossy();
        Self::run_git(
            &self.base,
            &["init", "-q", "--bare", "-b", "main", &remote_path],
        )?;
        Self::run_git(&self.git_dir, &["push", "-q", &remote_path, "HEAD:main"])?;
        let push = format!("git push -q {} HEAD:main", Self::quote(&remote));

        self.scenario(
            "Clone",
            &["--runs", "5"],
            (
                Some(format!("rm -rf {}", Self::quote(&clone))),
                format!(
                    "{} clone {} {}",
                    Self::quote(&self.origin),
                    server.url,
                    Self::quote(&clone)
                ),
            ),
            (
                Some(format!("rm -rf {}", Self::quote(&git_clone))),
                format!(
                    "git clone -q --no-local {} {}",
                    Self::quote(&remote),
                    Self::quote(&git_clone)
                ),
            ),
        )?;
        self.scenario(
            "Push, 100 files edited",
            &["--warmup", "1"],
            (
                Some(format!(
                    "{} && {}",
                    self.edit(&seed),
                    self.origin_in(&seed, "describe bench")
                )),
                self.origin_in(&seed, "push"),
            ),
            (
                Some(format!(
                    "{} && {}",
                    self.edit(&self.git_dir),
                    self.git("git add -A && git commit -qm bench")
                )),
                self.git(&push),
            ),
        )?;
        self.scenario(
            "Pull, 100 files landed",
            &["--warmup", "1"],
            (
                Some(format!(
                    "{} && {}",
                    self.edit(&seed),
                    self.origin_in(&seed, "land")
                )),
                self.origin_in(&clone, "pull"),
            ),
            (
                Some(format!(
                    "{} && {}",
                    self.edit(&self.git_dir),
                    self.git(&format!("git add -A && git commit -qm bench && {push}"))
                )),
                Self::shell(&git_clone, "git pull -q"),
            ),
        )
    }
}

/// An `origin serve` hosting one empty repository that the bench user
/// writes to, signed in with [`Server::TOKEN`]. The server stops when
/// dropped.
struct Server {
    child: Child,
    url: String,
}

impl Server {
    /// The bench user's token.
    const TOKEN: &str = "bench-secret";

    /// Starts the server and adds its token to the bench user's configuration
    /// in `config`.
    fn start(origin: &Path, base: &Path, config: &Path) -> Result<Self> {
        let dir = base.join("server");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("origin-server.toml"),
            format!(
                "listen = \"127.0.0.1:0\"\nnode = \"hosted\"\n[repos]\n\"team/demo\" = \"demo\"\n\
                 [tokens]\n\"user:bench\" = \"{}\"\n",
                Self::TOKEN
            ),
        )?;
        Command::new(origin)
            .args(["repo", "create", "demo"])
            .current_dir(&dir)
            .stdout(Stdio::null())
            .run()?;
        let mut server = Self {
            child: Command::new(origin)
                .arg("serve")
                .current_dir(&dir)
                .env("ORIGIN_CONFIG_DIR", config)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
            url: String::new(),
        };
        let mut line = String::new();
        BufReader::new(
            server
                .child
                .stdout
                .take()
                .context("the server has no stdout")?,
        )
        .read_line(&mut line)?;
        let base = line
            .trim()
            .strip_prefix("Listening on ")
            .with_context(|| format!("unexpected server output: {line}"))?;
        let user = config.join("config.toml");
        let toml = fs::read_to_string(&user)?;
        fs::write(
            &user,
            format!("{toml}[tokens]\n\"{base}\" = \"{}\"\n", Self::TOKEN),
        )?;
        server.url = format!("{base}/team/demo");
        Ok(server)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
