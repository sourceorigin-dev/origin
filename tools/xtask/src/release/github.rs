//! The GitHub release of a version, and the workflow that builds its files.

use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sourceorigin_standard::release::Version;
use sourceorigin_standard::{CommandExt, Workspace};

use super::archive::Archive;

/// The workflow that checks a commit and builds its archives.
const WORKFLOW: &str = "release.yml";

/// How often to look again at what GitHub is doing.
const POLL: Duration = Duration::from_secs(15);

/// Calls `look` until it returns a value.
pub fn wait_for<T>(mut look: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    loop {
        if let Some(value) = look()? {
            return Ok(value);
        }
        thread::sleep(POLL);
    }
}

/// A GitHub release, a draft until it is published.
#[derive(Deserialize, Eq, PartialEq)]
pub struct GitHubRelease {
    id: u64,
    pub draft: bool,
    prerelease: bool,
    /// The commit a draft's tag will point to.
    #[serde(rename = "target_commitish")]
    pub commit: String,
    pub body: String,
    pub html_url: String,
    assets: Vec<Asset>,
}

/// A file of a release. Uploading it again gives it another ID.
#[derive(Deserialize, Eq, PartialEq)]
struct Asset {
    id: u64,
    name: String,
}

impl GitHubRelease {
    /// The release of `version`, drafts included. Fails when there are two.
    pub fn find(workspace: Workspace, version: Version) -> Result<Option<Self>> {
        let query = format!(
            ".[] | select(.tag_name == \"{}\") | .body //= \"\"",
            version.tag()
        );
        let json = workspace
            .command("gh")
            .args(["api", "--paginate", "repos/{owner}/{repo}/releases"])
            .args(["--jq", &query])
            .read()?;
        let mut releases = json
            .lines()
            .map(|line| serde_json::from_str(line).context("parse a GitHub release"))
            .collect::<Result<Vec<Self>>>()?;
        ensure!(
            releases.len() <= 1,
            "GitHub has {} releases for {}: delete all but one",
            releases.len(),
            version.tag()
        );
        Ok(releases.pop())
    }

    /// The path of the release in GitHub's API.
    pub fn endpoint(&self) -> String {
        format!("repos/{{owner}}/{{repo}}/releases/{}", self.id)
    }

    /// Downloads the files of `version`'s release to `dir`, and fails unless
    /// they are the ones its workflow built from `commit`.
    pub fn check_files(
        workspace: Workspace,
        version: Version,
        commit: &str,
        dir: &Path,
    ) -> Result<()> {
        workspace
            .command("gh")
            .args(["release", "download", &version.tag(), "--dir"])
            .arg(dir)
            .run()?;
        Archive::check_files(workspace, dir, version)?;
        let repository = workspace
            .command("gh")
            .args(["repo", "view", "--json", "nameWithOwner"])
            .args(["--jq", ".nameWithOwner"])
            .read()?;
        for file in Archive::release_files(version) {
            workspace
                .command("gh")
                .args(["attestation", "verify"])
                .arg(dir.join(&file))
                .args(["--repo", &repository, "--source-digest", commit])
                .arg("--signer-workflow")
                .arg(format!("{repository}/.github/workflows/{WORKFLOW}"))
                .read()
                .with_context(|| format!("{file} wasn't built from {commit} by {WORKFLOW}"))?;
        }
        Ok(())
    }
}

/// A run of [`WORKFLOW`], as `gh run list` prints it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    database_id: u64,
    /// `completed` once it ended.
    status: String,
    /// `success` when it passed.
    conclusion: String,
}

impl Run {
    /// Waits for a run on `commit`, which `branch` holds, to pass: one that
    /// passed or still runs, or else a new one. Fails when the run does.
    pub fn passed(workspace: Workspace, branch: &str, commit: &str) -> Result<Self> {
        let runs = Self::list(workspace, commit)?;
        let last = runs.first().map(|run| run.database_id);
        let usable = runs
            .into_iter()
            .find(|run| run.conclusion == "success" || run.status != "completed");
        let run = if let Some(run) = usable {
            run
        } else {
            workspace
                .command("gh")
                .args(["workflow", "run", WORKFLOW, "--ref", branch])
                .run()?;
            wait_for(|| {
                Ok(Self::list(workspace, commit)?
                    .into_iter()
                    .next()
                    .filter(|run| Some(run.database_id) != last))
            })?
        };
        let id = run.database_id.to_string();
        workspace
            .command("gh")
            .args(["run", "watch", &id, "--exit-status"])
            .run()
            .with_context(|| format!("the release checks failed: see `gh run view {id}`"))?;
        Ok(run)
    }

    /// The runs a release started on `commit`, newest first.
    fn list(workspace: Workspace, commit: &str) -> Result<Vec<Self>> {
        let json = workspace
            .command("gh")
            .args(["run", "list", "--workflow", WORKFLOW, "--commit", commit])
            .args(["--event", "workflow_dispatch"])
            .args(["--json", "databaseId,status,conclusion"])
            .read()?;
        serde_json::from_str(&json).context("parse gh run list")
    }

    /// Downloads the release's files that it built to `dir`.
    pub fn download(&self, workspace: Workspace, dir: &Path) -> Result<()> {
        let id = self.database_id.to_string();
        workspace
            .command("gh")
            .args(["run", "download", &id, "--name", "release", "--dir"])
            .arg(dir)
            .run()
            .with_context(|| {
                format!("if its files expired, build them again with `gh run rerun {id}`")
            })?;
        Ok(())
    }
}
