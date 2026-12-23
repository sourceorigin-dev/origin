//! The notes a draft release starts with: a summary, then the full changelog.

use anyhow::{Result, ensure};
use sourceorigin_standard::release::Version;
use sourceorigin_standard::{CommandExt, Workspace};

/// The heading of the breaking changes and how to upgrade.
const UPGRADING: &str = "## Breaking changes and upgrading";

/// Stands for the upgrade steps the maintainer has to write.
const TODO: &str = "TODO: how to upgrade";

/// The commits of a release since the previous one.
pub struct Notes {
    /// Every commit's subject, newest first.
    commits: Vec<String>,
    /// The subjects of the commits marked as breaking, newest first.
    breaking: Vec<String>,
}

impl Notes {
    /// Reads the commits after `previous`, or every commit for a first release,
    /// up to `commit`. A commit is breaking with a `!` before its subject's
    /// colon, a `BREAKING CHANGE:` footer, or a "Breaking change" or "Upgrade
    /// notes" heading. Nothing breaks in a first release. Fails when there are
    /// no commits.
    pub fn read(workspace: Workspace, previous: Option<Version>, commit: &str) -> Result<Self> {
        let range = previous.map_or_else(
            || commit.to_owned(),
            |previous| format!("{}..{commit}", previous.tag()),
        );
        let log = |filters: &[&str]| -> Result<Vec<String>> {
            Ok(workspace
                .command("git")
                .args(["log", "--first-parent", "--format=%s"])
                .args(filters)
                .args([&range, "--"])
                .read()?
                .lines()
                .map(str::to_owned)
                .collect())
        };
        let commits = log(&[])?;
        ensure!(!commits.is_empty(), "nothing changed in {range}");
        let breaking = if previous.is_some() {
            log(&[
                "--extended-regexp",
                "--regexp-ignore-case",
                r"--grep=^[a-z]+(\([^)]*\))?!:",
                "--grep=^BREAKING[ -]CHANGE:",
                "--grep=^#+ *(breaking changes?|upgrade notes?) *$",
            ])?
        } else {
            Vec::new()
        };
        Ok(Self { commits, breaking })
    }

    /// The subjects of the commits marked as breaking.
    pub fn breaking(&self) -> &[String] {
        &self.breaking
    }

    /// The body of the draft: `summary`, or without one a list of the
    /// breaking changes to complete, then the changelog. Fails when
    /// `summary` has nothing in a section on upgrading and a change is breaking.
    pub fn body(&self, summary: Option<&str>) -> Result<String> {
        let summary = match summary {
            Some(summary) => {
                let upgrading = summary
                    .lines()
                    .skip_while(|line| *line != UPGRADING)
                    .skip(1)
                    .take_while(|line| !line.starts_with("## "))
                    .any(|line| !line.trim().is_empty());
                ensure!(
                    self.breaking.is_empty() || upgrading,
                    "the notes have nothing under `{UPGRADING}`, but these changes are breaking:\n- {}",
                    self.breaking.join("\n- ")
                );
                format!("{}\n\n", summary.trim())
            }
            None => Self::upgrading(&self.breaking),
        };
        Ok(format!("{summary}{}", self.changelog()))
    }

    /// `body`, a draft's notes as the maintainer left them, moved from the
    /// commits of `old` to these: the changelog is replaced unless it was
    /// edited, and new breaking changes go first in the section on upgrading.
    pub fn update(&self, old: &Self, body: &str) -> String {
        let added: Vec<_> = self
            .breaking
            .iter()
            .filter(|subject| !old.breaking.contains(subject))
            .cloned()
            .collect();
        let body = body
            .replace("\r\n", "\n")
            .replace(&old.changelog(), &self.changelog());
        let section = Self::upgrading(&added);
        if added.is_empty() || !body.contains(UPGRADING) {
            return section + &body;
        }
        body.replacen(UPGRADING, section.trim_end(), 1)
    }

    /// Whether `body` holds the changelog of these commits.
    pub fn listed_in(&self, body: &str) -> bool {
        body.contains(&self.changelog())
    }

    /// Fails while `body` still has upgrade steps to write.
    pub fn check_complete(body: &str) -> Result<()> {
        ensure!(
            !body.contains(TODO),
            "the release's notes still say `{TODO}`: edit them on GitHub"
        );
        Ok(())
    }

    /// The section on upgrading, with the steps of each of `breaking` left to
    /// write, or nothing without any.
    fn upgrading(breaking: &[String]) -> String {
        if breaking.is_empty() {
            return String::new();
        }
        let changes: Vec<_> = breaking
            .iter()
            .map(|subject| format!("- {}. {TODO}", Self::escape(subject)))
            .collect();
        format!("{UPGRADING}\n\n{}\n\n", changes.join("\n"))
    }

    /// Every commit in a collapsed list, the breaking ones marked.
    fn changelog(&self) -> String {
        let changes: Vec<_> = self
            .commits
            .iter()
            .map(|subject| {
                let label = if self.breaking.contains(subject) {
                    "**Breaking:** "
                } else {
                    ""
                };
                format!("- {label}{}", Self::escape(subject))
            })
            .collect();
        format!(
            "<details>\n<summary>Full changelog</summary>\n\n{}\n\n</details>",
            changes.join("\n")
        )
    }

    /// `subject` with HTML and mentions escaped outside code spans.
    fn escape(subject: &str) -> String {
        subject
            .split('`')
            .enumerate()
            .map(|(index, part)| {
                if index % 2 == 0 {
                    part.replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('@', "&#64;")
                } else {
                    part.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("`")
    }
}
