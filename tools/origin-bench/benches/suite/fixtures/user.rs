use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use origin_os::Syncs;
use origin_src::cli::Cli;
use origin_src::worktree::StatCache;
use origin_workspace::layout::Layout;

use super::settled;

/// A user with their own configuration, who runs `origin` commands in
/// processes of their own.
pub struct User {
    config: tempfile::TempDir,
}

/// How many syncs the commands of every [`User`] issued.
static SYNCS: AtomicU64 = AtomicU64::new(0);

impl User {
    /// The variable naming the file a command writes its number of syncs to.
    const SYNCS_FILE: &str = "ORIGIN_BENCH_SYNCS";

    /// The token every server of the benchmarks knows the user `bench` by.
    pub const TOKEN: &str = "bench";

    /// Creates the user `bench`.
    pub fn new() -> Self {
        let config = tempfile::tempdir().expect("a temporary directory is created");
        fs::write(config.path().join("config.toml"), "user = \"bench\"\n")
            .expect("the configuration is written");
        Self { config }
    }

    /// Returns how many syncs this process and the commands of users issued.
    pub fn syncs() -> u64 {
        Syncs::issued() + SYNCS.load(Ordering::Relaxed)
    }

    /// Runs this process as the command [`User::origin`] started, if it is
    /// one.
    pub fn run_as_origin() -> Option<ExitCode> {
        let file = env::var_os(Self::SYNCS_FILE)?;
        let result = Cli::parse_checked().run();
        fs::write(file, Syncs::issued().to_string()).expect("the syncs are written");
        Some(match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error:#}");
                ExitCode::FAILURE
            }
        })
    }

    /// Runs `origin` with `args` in `dir`, discarding what it prints.
    pub fn origin(&self, dir: &Path, args: &[&str]) {
        let syncs = self.config.path().join("syncs");
        let status = Command::new(env::current_exe().expect("the process has a path"))
            .arg0("origin")
            .args(args)
            .current_dir(dir)
            .env("ORIGIN_CONFIG_DIR", self.config.path())
            .env("ORIGIN_TOKEN", Self::TOKEN)
            .env(Self::SYNCS_FILE, &syncs)
            .stdout(Stdio::null())
            .status()
            .expect("the command starts");
        assert!(status.success(), "`origin {}` failed", args.join(" "));
        let issued = fs::read_to_string(syncs).expect("the syncs are read");
        SYNCS.fetch_add(
            issued.parse().expect("the syncs are a number"),
            Ordering::Relaxed,
        );
    }

    /// Makes the stat cache of the working copy in `dir` vouch for every file,
    /// as if they had last changed long ago.
    pub fn settle(dir: &Path) {
        let path = dir.join(Layout::DIR).join(Layout::STATE);
        settled(StatCache::load(&path))
            .save(&path)
            .expect("the stat cache is saved");
    }
}
