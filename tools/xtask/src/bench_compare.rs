//! `cargo xtask bench-compare`: times this working copy's benchmarks against
//! another revision's.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use origin_bench::{Comparison, Report};
use sourceorigin_standard::check_changed::DEFAULT_BASE;
use sourceorigin_standard::{CommandExt, Workspace};

/// Which benchmarks to compare, and how.
pub struct BenchCompare {
    base: String,
    rounds: usize,
    /// Passed on to the benchmarks: names and options such as `--full`.
    args: Vec<String>,
}

/// A build of the benchmarks.
struct Side {
    name: &'static str,
    /// The root of its checkout.
    root: PathBuf,
    target: PathBuf,
}

impl BenchCompare {
    /// Parses `[--base REV] [--rounds N] [ARG]...`.
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut task = Self {
            base: DEFAULT_BASE.to_owned(),
            rounds: 10,
            args: Vec::new(),
        };
        while let Some(arg) = args.next() {
            let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--base" => task.base = value()?,
                "--rounds" => {
                    task.rounds = value()?.parse().context("--rounds must be a number")?;
                }
                _ => task.args.push(arg),
            }
        }
        ensure!(
            task.rounds >= Comparison::FEWEST_ROUNDS,
            "--rounds must be at least {}, or no change can show",
            Comparison::FEWEST_ROUNDS
        );
        Ok(task)
    }

    /// Times both sides in turn, and prints how each benchmark changed.
    pub fn run(&self, workspace: &Workspace) -> Result<()> {
        let target = workspace.target_dir()?;
        let base = Side {
            name: "base",
            root: target.join("bench-compare/base"),
            target: target.join("bench-compare/target"),
        };
        self.check_out(workspace.root(), &base.root)?;
        let head = Side {
            name: "head",
            root: workspace.root().to_owned(),
            target,
        };
        for side in [&base, &head] {
            side.bench(&["--no-run"]).run()?;
        }
        let mut rounds = Vec::new();
        for round in 1..=self.rounds {
            eprintln!("Round {round} of {}", self.rounds);
            rounds.push(if round % 2 == 0 {
                let after = head.time(&self.args)?;
                (base.time(&self.args)?, after)
            } else {
                (base.time(&self.args)?, head.time(&self.args)?)
            });
        }
        println!(
            "{:<48} {:>10} {:>10} {:>9}  95% confidence",
            "benchmark", self.base, "now", "change"
        );
        for comparison in Comparison::all(&rounds) {
            println!("{comparison}");
        }
        Ok(())
    }

    /// Checks the base revision out in a linked worktree at `dir`, which
    /// stays for the next comparison to build on.
    fn check_out(&self, root: &Path, dir: &Path) -> Result<()> {
        let revision = format!("{}^{{commit}}", self.base);
        let mut git = Command::new("git");
        if dir.join(".git").exists() {
            git.arg("-C").arg(dir).args(["checkout", "--quiet"]);
        } else {
            git.arg("-C").arg(root);
            git.args(["worktree", "add", "--force", "--quiet"]).arg(dir);
        }
        Ok(git.args(["--detach", &revision]).run()?)
    }
}

impl Side {
    /// Returns the `cargo bench` of this side's benchmarks, with `args`.
    fn bench(&self, args: &[&str]) -> Command {
        let mut command = Command::new("cargo");
        command
            .args(["bench", "--locked", "--package", "origin-bench"])
            .args(args)
            .current_dir(&self.root)
            .env("CARGO_TARGET_DIR", &self.target);
        command
    }

    /// Times this side's benchmarks once.
    fn time(&self, args: &[String]) -> Result<Report> {
        let json = self.target.join(format!("bench-{}.json", self.name));
        let output = self
            .bench(&["--quiet", "--", "--json"])
            .arg(&json)
            .args(args)
            .stdout(Stdio::null())
            .output()?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            bail!("cannot time the {}: {}", self.name, error.trim());
        }
        serde_json::from_slice(&fs::read(&json)?)
            .with_context(|| format!("cannot read {}", json.display()))
    }
}
