//! `cargo xtask release` and `cargo xtask publish`: the first leaves a draft
//! GitHub release to review, and the second publishes it. See
//! docs/releasing.md.

mod archive;
mod crates;
mod github;
mod notes;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sourceorigin_standard::release::{Release as Steps, Version};
use sourceorigin_standard::{CommandExt, Workspace};

pub use self::archive::Archive;
pub use self::crates::Crates;
use self::github::{GitHubRelease, Run, wait_for};
use self::notes::Notes;

/// A release of one version from the commit checked out.
pub struct Release<'a> {
    workspace: Workspace<'a>,
    steps: Steps<'a>,
    version: Version,
    commit: String,
    /// The versions `origin` has a tag for.
    released: Vec<Version>,
    /// Only prints the steps that change anything outside the checkout.
    dry_run: bool,
}

/// A commit checked out in a temporary directory, which goes when this is
/// dropped.
struct Checkout<'a> {
    workspace: Workspace<'a>,
    /// Holds `root`.
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// What `just release` does to the draft.
struct Plan {
    /// The draft to update, or `None` to create one.
    draft: Option<GitHubRelease>,
    /// The notes to write, or `None` to leave the draft's.
    body: Option<String>,
}

/// The pull request that sets a version.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersionPullRequest {
    state: PullRequestState,
    url: String,
    merge_commit: Option<Commit>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Deserialize)]
struct Commit {
    oid: String,
}

impl<'a> Checkout<'a> {
    fn new(workspace: Workspace<'a>, commit: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("origin");
        workspace
            .command("git")
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&root)
            .arg(commit)
            .run()?;
        Ok(Self {
            workspace,
            _dir: dir,
            root,
        })
    }

    fn workspace(&self) -> Workspace<'_> {
        Workspace::new(&self.root)
    }
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        let removed = self
            .workspace
            .command("git")
            .args(["worktree", "remove", "--force"])
            .arg(&self.root)
            .run();
        if let Err(error) = removed {
            eprintln!("run `git worktree prune`: {error}");
        }
    }
}

impl<'a> Release<'a> {
    /// The release of `requested`, else of the version checked out if `origin`
    /// has no tag for it, else of the next minor version. Fails with
    /// uncommitted changes, when the commit checked out isn't on
    /// `origin/main`, or when `requested` is older than the version checked
    /// out.
    pub fn new(
        workspace: Workspace<'a>,
        requested: Option<Version>,
        dry_run: bool,
    ) -> Result<Self> {
        let steps = Steps::new(workspace, dry_run);
        steps
            .check_clean()
            .context("a release takes what is committed")?;
        let git = |args: &[&str]| workspace.command("git").args(args).read();
        git(&["fetch", "--quiet", "--tags", "origin", "main"])?;
        let commit = git(&["rev-parse", "HEAD"])?;
        git(&["merge-base", "--is-ancestor", &commit, "origin/main"])
            .with_context(|| format!("release a commit of origin/main, not {commit}"))?;
        let released: Vec<Version> = git(&["ls-remote", "--refs", "--tags", "origin", "v*"])?
            .lines()
            .filter_map(|line| line.split_once("refs/tags/v")?.1.parse().ok())
            .collect();
        let current = Crates::read(workspace)?.version()?;
        let version = match requested {
            Some(version) => version,
            None if !released.contains(&current) => current,
            None => Version {
                minor: current.minor + 1,
                patch: 0,
                ..current
            },
        };
        ensure!(version >= current, "main is at {current}, past {version}");
        Ok(Self {
            workspace,
            steps,
            version,
            commit,
            released,
            dry_run,
        })
    }

    /// Leaves a draft GitHub release of the version to review. `summary`, a
    /// Markdown file, starts a new draft's notes. An existing draft moves to
    /// this commit and keeps its edits, with its changelog updated. Fails when
    /// the version is released, when `summary` is given for an existing draft,
    /// or when the crates have another version and `origin/main` is ahead.
    pub fn draft(mut self, summary: Option<&Path>) -> Result<()> {
        let summary = summary
            .map(|path| {
                fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
            })
            .transpose()?;
        let mut crates = Crates::read(self.workspace)?;
        if crates.version()? != self.version {
            ensure!(
                self.commit == self.git(&["rev-parse", "origin/main"])?,
                "a new version goes on top of origin/main: run `git pull` on main first"
            );
            self.plan(&crates, summary.as_deref())?;
            self.set_version()?;
            crates = Crates::read(self.workspace)?;
        }
        println!("releasing {} from {}", self.version, self.commit);
        let plan = self.plan(&crates, summary.as_deref())?;

        let branch = self.branch();
        self.steps.step(self.workspace.command("git").args([
            "push",
            "--force",
            "origin",
            &format!("{}:refs/heads/{branch}", self.commit),
        ]))?;
        if self.dry_run {
            println!("would run the release checks on {branch}, and draft the release");
            if let Some(body) = plan.body {
                println!("its notes would be:\n\n{body}\n");
            }
            return crates.package(&[]);
        }

        let run = Run::passed(self.workspace, &branch, &self.commit)?;
        let scratch = tempfile::tempdir()?;
        let files = scratch.path().join("files");
        run.download(self.workspace, &files)?;
        Archive::check_files(self.workspace, &files, self.version)?;
        let paths = Archive::release_files(self.version)
            .into_iter()
            .map(|file| files.join(file));
        let Plan { draft, body } = self.plan(&crates, summary.as_deref())?;
        let body_file = scratch.path().join("notes.md");
        fs::write(&body_file, body.as_deref().unwrap_or_default())?;

        let tag = self.version.tag();
        match draft {
            None => self.steps.step(
                self.workspace
                    .command("gh")
                    .args(["release", "create", &tag, "--draft"])
                    .args(["--target", &self.commit])
                    .args(["--title", &format!("Origin {}", self.version)])
                    .arg("--notes-file")
                    .arg(&body_file)
                    .args(paths),
            )?,
            Some(draft) => {
                if let Some(body) = &body {
                    self.steps.step(
                        self.workspace
                            .command("gh")
                            .args(["api", "--method", "PATCH", "--silent", &draft.endpoint()])
                            .args(["--raw-field", &format!("target_commitish={}", self.commit)])
                            .args(["--field", &format!("body=@{}", body_file.display())]),
                    )?;
                    if !self.notes(&self.commit)?.listed_in(body) {
                        println!(
                            "the changelog was edited, so add the changes since {} to it",
                            draft.commit
                        );
                    }
                }
                self.steps.step(
                    self.workspace
                        .command("gh")
                        .args(["release", "upload", &tag, "--clobber"])
                        .args(paths),
                )?;
            }
        }
        let draft = GitHubRelease::find(self.workspace, self.version)?
            .context("GitHub doesn't list the draft: run this again")?;
        println!(
            "review and edit the draft, then run `just publish`: {}",
            draft.html_url
        );
        Ok(())
    }

    /// Checks that `crates` can be published as the version from this commit,
    /// and returns what to do to the draft, as it is on GitHub now. Fails when
    /// the version is released, when the draft is of a commit this one lacks, or
    /// when `summary` is given for an existing draft.
    fn plan(&self, crates: &Crates, summary: Option<&str>) -> Result<Plan> {
        self.check_tag(&self.commit)?;
        crates.check()?;
        crates.unpublished(self.version, &self.commit)?;
        let notes = self.notes(&self.commit)?;
        let Some(draft) = GitHubRelease::find(self.workspace, self.version)? else {
            return Ok(Plan {
                draft: None,
                body: Some(notes.body(summary)?),
            });
        };
        ensure!(
            draft.draft,
            "{} is released: {}",
            self.version,
            draft.html_url
        );
        ensure!(
            summary.is_none(),
            "the draft keeps its notes: edit them at {}",
            draft.html_url
        );
        self.git(&["merge-base", "--is-ancestor", &draft.commit, &self.commit])
            .with_context(|| {
                format!(
                    "the draft is of {}, which {} lacks",
                    draft.commit, self.commit
                )
            })?;
        let body = (draft.commit != self.commit)
            .then(|| anyhow::Ok(notes.update(&self.notes(&draft.commit)?, &draft.body)))
            .transpose()?;
        Ok(Plan {
            draft: Some(draft),
            body,
        })
    }

    /// Publishes the crates of the reviewed draft from its commit, then the
    /// draft, and deletes the release branch. A run that stopped can run again:
    /// it skips the crates it finds published. Fails when GitHub has no release
    /// of the version, or its tag is on another commit.
    pub fn publish(&self) -> Result<()> {
        let release = GitHubRelease::find(self.workspace, self.version)?
            .with_context(|| format!("no draft of {0}: run `just release {0}`", self.version))?;
        if release.draft {
            self.publish_draft(&release)?;
        }
        if self.dry_run {
            return Ok(());
        }
        let tagged = self.remote(&format!("refs/tags/{}", self.version.tag()))?;
        ensure!(
            tagged.as_ref() == Some(&release.commit),
            "{} is on {tagged:?}, not {}",
            self.version.tag(),
            release.commit
        );
        let branch = self.branch();
        if self.remote(&format!("refs/heads/{branch}"))?.is_some() {
            self.steps.step(
                self.workspace
                    .command("git")
                    .args(["push", "origin", "--delete", &branch]),
            )?;
        }
        println!("released {}: {}", self.version, release.html_url);
        Ok(())
    }

    /// Checks that `draft` is complete and built from its commit, then publishes
    /// the crates of that commit, and the draft.
    fn publish_draft(&self, draft: &GitHubRelease) -> Result<()> {
        let commit = &draft.commit;
        println!("publishing {} from {commit}", self.version);
        self.git(&["merge-base", "--is-ancestor", commit, "origin/main"])
            .with_context(|| format!("the draft is of {commit}, which origin/main lacks"))?;
        let checkout = Checkout::new(self.workspace, commit)?;
        let crates = Crates::read(checkout.workspace())?;
        let version = crates.version()?;
        ensure!(
            version == self.version,
            "the draft of {} is of {commit}, whose version is {version}",
            self.version
        );
        Notes::check_complete(&draft.body)?;
        self.check_tag(commit)?;
        crates.check()?;
        let unpublished = crates.unpublished(self.version, commit)?;
        let scratch = tempfile::tempdir()?;
        GitHubRelease::check_files(self.workspace, self.version, commit, scratch.path())?;

        if !unpublished.is_empty() {
            self.check_unchanged(draft)?;
            self.steps.step(
                checkout
                    .workspace()
                    .command("cargo")
                    .env("CARGO_TARGET_DIR", self.workspace.target_dir()?)
                    .args(["publish", "--locked"])
                    .args(Crates::selection(unpublished)),
            )?;
        }
        if !self.dry_run {
            ensure!(
                crates.unpublished(self.version, commit)?.is_empty(),
                "crates.io doesn't list every crate yet: run this again in a minute"
            );
        }
        self.check_unchanged(draft)?;
        Ok(self.steps.step(
            self.workspace
                .command("gh")
                .args(["api", "--method", "PATCH", "--silent", &draft.endpoint()])
                .args(["--field", "draft=false"]),
        )?)
    }

    /// Fails when `origin` has the version's tag on another commit than `commit`.
    fn check_tag(&self, commit: &str) -> Result<()> {
        let tag = self.version.tag();
        if let Some(tagged) = self.remote(&format!("refs/tags/{tag}"))? {
            ensure!(
                tagged == commit,
                "{tag} is already on {tagged}, not {commit}"
            );
        }
        Ok(())
    }

    /// Fails when anything in `draft` changed on GitHub since it was read.
    fn check_unchanged(&self, draft: &GitHubRelease) -> Result<()> {
        ensure!(
            GitHubRelease::find(self.workspace, self.version)?.as_ref() == Some(draft),
            "the draft changed while it was being published: review it at {}, then run this again",
            draft.html_url
        );
        Ok(())
    }

    /// The branch that holds the commit to release while it is checked.
    fn branch(&self) -> String {
        format!("release/{}", self.version.tag())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        Ok(self.workspace.command("git").args(args).read()?)
    }

    /// The commit of the ref `name` of `origin`, if it exists: the one an
    /// annotated tag points to.
    fn remote(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .git(&["ls-remote", "origin", name, &format!("{name}^{{}}")])?
            .lines()
            .last()
            .and_then(|line| line.split_whitespace().next())
            .map(str::to_owned))
    }

    /// The notes on the commits between the previous release and `commit`.
    /// Fails when the version is a patch release and one is breaking.
    fn notes(&self, commit: &str) -> Result<Notes> {
        let previous = self
            .git(&["tag", "--merged", commit, "--list", "v*"])?
            .lines()
            .filter_map(|tag| tag.strip_prefix('v')?.parse().ok())
            .filter(|version| *version < self.version && self.released.contains(version))
            .max();
        let notes = Notes::read(self.workspace, previous, commit)?;
        ensure!(
            self.version.patch == 0 || notes.breaking().is_empty(),
            "{} is a patch release, which breaks nothing, but these changes do:\n- {}",
            self.version,
            notes.breaking().join("\n- ")
        );
        Ok(notes)
    }

    /// Sets the version through a pull request, waits for its merge, then fast-
    /// forwards the checkout to the merge commit, which becomes the one to
    /// release. Fails when the pull request is closed or its commit has another
    /// version.
    fn set_version(&mut self) -> Result<()> {
        if self.dry_run {
            println!(
                "would open a pull request that sets the version to {}, and release its merge commit",
                self.version
            );
            return Ok(());
        }
        let branch = format!("chore/release-{}", self.version);
        if self.version_pull_request(&branch)?.is_none() {
            self.open_version_pull_request(&branch)?;
        }
        let mut told = false;
        let merged = wait_for(|| {
            let Some(pull_request) = self.version_pull_request(&branch)? else {
                bail!("the pull request from {branch} was closed");
            };
            if !told && pull_request.state == PullRequestState::Open {
                println!("merge {} to continue", pull_request.url);
                told = true;
            }
            Ok(pull_request.merge_commit)
        })?;
        self.git(&["fetch", "--quiet", "origin", "main"])?;
        self.git(&["merge", "--ff-only", &merged.oid])?;
        self.commit = merged.oid;
        let version = Crates::read(self.workspace)?.version()?;
        ensure!(
            version == self.version,
            "{} sets the version to {version}, not {}",
            self.commit,
            self.version
        );
        Ok(())
    }

    /// The pull request from `branch` that is open or merged.
    fn version_pull_request(&self, branch: &str) -> Result<Option<VersionPullRequest>> {
        let json = self
            .workspace
            .command("gh")
            .args(["pr", "list", "--head", branch, "--state", "all"])
            .args(["--json", "state,url,mergeCommit"])
            .read()?;
        let pull_requests: Vec<VersionPullRequest> =
            serde_json::from_str(&json).context("parse gh pr list")?;
        Ok(pull_requests
            .into_iter()
            .find(|pull_request| pull_request.state != PullRequestState::Closed))
    }

    /// Commits the version in a worktree of its own, then pushes `branch`
    /// and opens its pull request.
    fn open_version_pull_request(&self, branch: &str) -> Result<()> {
        let checkout = Checkout::new(self.workspace, &self.commit)?;
        let title = format!("chore: release Origin {}", self.version);
        Self::commit_version(checkout.workspace(), self.version, &title, branch)?;
        let body = format!(
            "## What and why\n\nSets the version to {}. `just release` waits for this to merge, then drafts the release from the merge commit.\n\n## Testing\n\n`just release` checks the merge commit before it drafts the release.\n",
            self.version
        );
        Ok(self.steps.step(
            self.workspace
                .command("gh")
                .args(["pr", "create", "--base", "main", "--head", branch])
                .args(["--title", &title, "--body", &body]),
        )?)
    }

    /// Sets `version` in `checkout`'s root manifest and its lockfile, commits
    /// it as `title` and pushes it to `branch`.
    fn commit_version(
        checkout: Workspace,
        version: Version,
        title: &str,
        branch: &str,
    ) -> Result<()> {
        let current = Crates::read(checkout)?.version()?;
        let manifest = checkout.root().join("Cargo.toml");
        let (old, new) = [current, version]
            .map(|version| format!("version = \"{version}\""))
            .into();
        let text: String = fs::read_to_string(&manifest)?
            .split_inclusive('\n')
            .map(|line| {
                if line.trim_end() == old || line.contains("path = ") {
                    line.replace(&old, &new)
                } else {
                    line.to_owned()
                }
            })
            .collect();
        fs::write(&manifest, text)?;
        for (program, args) in [
            ("cargo", &["update", "--workspace"][..]),
            ("git", &["commit", "--all", "--quiet", "--message", title]),
            (
                "git",
                &[
                    "push",
                    "--force",
                    "origin",
                    &format!("HEAD:refs/heads/{branch}"),
                ],
            ),
        ] {
            checkout.command(program).args(args).run()?;
        }
        Ok(())
    }
}
