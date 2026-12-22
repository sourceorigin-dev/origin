//! The `origin-ci` binary, which `origin ci` runs.

use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use origin_ci::checks::Check;
use origin_ci::runner::{Outcome, Runner};
use origin_ci::state::State;
use origin_ci::worker::Worker;
use origin_platform::Native;
use origin_shared::api::At;
use origin_shared::{AcceptanceId, ChangeId, Principal, RecordId, RepoPath, RevisionId};
use origin_src::config::UserConfig;
use origin_src::output;
use origin_src::plugin::{Context, Recorded};
use origin_src::remote::{Remote, RemoteUrl};
use origin_src::store::Store;

/// Run the checks of `checks.toml`, or a command as a check, and issue
/// their results.
#[derive(Debug, Parser)]
#[command(name = "origin ci", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a revision's checks here, as its own `checks.toml` defines them,
    /// and issue their results as you, in this repository. Skips checks that a
    /// result of yours, run or promoted, already covers. Fails if a check
    /// fails.
    Run {
        /// The revision: `@` for the working copy, a change's full id for its
        /// head, or a revision's full id.
        #[arg(default_value = "@")]
        rev: String,
    },
    /// Run a command as a check of a revision, the way `run` runs the checks
    /// of `checks.toml`: in a checkout of the revision, issuing a `ci.<name>`
    /// result as you that supersedes your previous one. Runs even if a result
    /// already covers it. Fails if the check fails.
    Exec {
        /// The check's name: its results are of the kind `ci.<name>`.
        name: String,
        /// The revision, as for `run`.
        #[arg(long, default_value = "@")]
        rev: String,
        /// The files and directories the check reads: the whole snapshot by
        /// default. Its result is promoted to revisions where they are the same.
        #[arg(long, num_args = 1..)]
        inputs: Vec<RepoPath>,
        /// A shell command whose output identifies the tools it runs with.
        #[arg(long)]
        toolchain: Option<String>,
        /// The check also reads something outside the snapshot, such as the
        /// network, so its result is never promoted.
        #[arg(long)]
        external: bool,
        /// The command, after `--`. Its words are quoted for `sh -c`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Run the checks a remote's landings wait for, until stopped. Each check
    /// runs as the `checks.toml` at the tip of the target being landed on
    /// defines it, never as the candidate's does. Answers the landings already
    /// waiting first, and keeps running if the remote goes away.
    ///
    /// Its token, from `$ORIGIN_TOKEN` or the configuration, must read the
    /// repository and annotate `ci.*`, such as one issued with
    /// `--scope "read /" --scope "annotate ci.*"`. Checks don't inherit
    /// `$ORIGIN_TOKEN`, so they can't print it by accident, but they run as
    /// the worker's user and can read anything it can, the token included. So
    /// run the worker as a user of its own, with a token scoped as above.
    Worker {
        /// A local path or an HTTP or HTTPS URL ending in `/<repo>` or
        /// `/<namespace>/<repo>`. For a bare name behind a proxy prefix,
        /// use `/<prefix>//<repo>`.
        /// By default, this repository's remote.
        #[arg(long)]
        remote: Option<String>,
    },
}

fn main() -> ExitCode {
    output::exit_quietly_on_broken_pipe();
    let _warnings = output::log_core_warnings();
    match Cli::parse().run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

impl Cli {
    fn run(self) -> Result<ExitCode> {
        let config = UserConfig::load()?;
        let context = Context::from_env()?;
        match self.command {
            Command::Run { rev } => {
                let (runner, subject) = Self::here(context.as_ref(), &config, "run", &rev)?;
                let outcomes = runner.check(subject, &At::Record(subject), None)?;
                Ok(Self::report(&outcomes))
            }
            Command::Exec {
                name,
                rev,
                inputs,
                toolchain,
                external,
                command,
            } => {
                let (runner, subject) = Self::here(context.as_ref(), &config, "exec", &rev)?;
                let check = Check::adhoc(&name, &command, inputs, toolchain, external)?;
                Ok(Self::report(&[runner.exec(subject, &check)?]))
            }
            Command::Worker { remote } => {
                let (url, expected) = match (remote, context) {
                    (Some(url), _) => (RemoteUrl::parse(&url)?, None),
                    (
                        None,
                        Some(Context {
                            remote: Some(url),
                            repository,
                            ..
                        }),
                    ) => (
                        url,
                        Some(Store::new(repository, Native::default()).repository_id()?),
                    ),
                    _ => bail!("give the worker a --remote"),
                };
                let runner = Self::runner(&url, &config, config.user(), expected)?;
                let mut worker = Worker::new(runner, &State::open(&url)?)?;
                println!("Answering the check requests of {url}");
                worker.run()?;
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    /// Records the draft of the working copy `origin ci <command>` runs in.
    /// Returns a runner for its repository, as the user, with the record `rev`
    /// names there.
    fn here(
        context: Option<&Context>,
        config: &UserConfig,
        command: &str,
        rev: &str,
    ) -> Result<(Runner, RecordId)> {
        let Some(context) = context else {
            bail!("run `origin ci {command}` in a working copy");
        };
        let url = RemoteUrl::Path(context.repository.clone());
        let recorded = Recorded::from_origin()?;
        let runner = Self::runner(&url, config, recorded.principal, None)?;
        let subject = Self::subject(&runner, recorded.revision, rev)?;
        Ok((runner, subject))
    }

    /// Prints each outcome, and the output of each failed check. Returns a
    /// failing exit code if a check failed.
    fn report(outcomes: &[Outcome]) -> ExitCode {
        let mut failed = false;
        for outcome in outcomes {
            println!("{outcome}");
            if let Outcome::Ran { output, .. } = outcome
                && outcome.failed()
            {
                print!("{}", String::from_utf8_lossy(output));
            }
            failed |= outcome.failed();
        }
        if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }

    /// Creates a runner at `url` that issues results as the remote's principal,
    /// falling back to `user` if the remote supplies none. Checks a local
    /// repository against `expected` when supplied. Pins HTTP requests to
    /// `expected` or the repository ID reported on first contact.
    /// Fails if the remote or CI state cannot be opened, the user lookup
    /// fails, or the repository ID cannot be read or does not match.
    fn runner(
        url: &RemoteUrl,
        config: &UserConfig,
        user: Principal,
        expected: Option<AcceptanceId>,
    ) -> Result<Runner> {
        let remote = Remote::open_for(url, config).with_context(|| format!("cannot open {url}"))?;
        let remote = match expected {
            Some(id) => remote.pinned(id)?,
            None if matches!(url, RemoteUrl::Http { .. }) => {
                let id = remote.identity()?;
                remote.pinned(id)?
            }
            None => remote,
        };
        Ok(Runner::new(remote, user, State::open(url)?)?)
    }

    /// Returns the record `rev` names: `working_copy`, a change's head, or a
    /// revision.
    fn subject(runner: &Runner, working_copy: RevisionId, rev: &str) -> Result<RecordId> {
        if rev == "@" {
            return Ok(RecordId::Revision(working_copy));
        }
        if let Ok(revision) = rev.parse::<RevisionId>() {
            return Ok(RecordId::Revision(revision));
        }
        let change: ChangeId = rev
            .parse()
            .with_context(|| format!("`{rev}` is neither `@`, a change's id nor a revision's"))?;
        match runner.remote().revisions(change)?.heads[..] {
            [head] => Ok(RecordId::Revision(head)),
            _ => bail!(
                "change {} is divergent: name one of its heads",
                change.short()
            ),
        }
    }
}
