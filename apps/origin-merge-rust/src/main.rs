//! `origin merge-rust` resolves independent Rust additions through the
//! origin CLI. With `--dry-run`, it only lists eligible paths.

mod rust;

use std::env;
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::Parser;
use serde::Deserialize;

use crate::rust::Rust;

/// Combine independent Rust additions, leaving other conflicts for review.
#[derive(Parser)]
#[command(bin_name = "origin merge-rust", version)]
struct Options {
    /// List paths the plugin can resolve without changing the workspace.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Deserialize)]
struct Report {
    snapshot: String,
    conflicts: Vec<Conflict>,
}

#[derive(Deserialize)]
struct Conflict {
    path: String,
    edited: bool,
    terms: Vec<Option<Alternative>>,
}

#[derive(Deserialize)]
struct Alternative {
    kind: String,
    text: Option<String>,
}

impl Conflict {
    fn proposal(&self) -> Option<String> {
        let [Some(left), Some(base), Some(right)] = self.terms.as_slice() else {
            return None;
        };
        if self.edited
            || Path::new(&self.path)
                .extension()
                .is_none_or(|ext| ext != "rs")
            || !matches!(base.kind.as_str(), "file" | "executable")
            || left.kind != base.kind
            || right.kind != base.kind
        {
            return None;
        }
        Rust::merge(
            base.text.as_deref()?,
            [left.text.as_deref()?, right.text.as_deref()?],
        )
    }
}

struct Origin(PathBuf);

impl Origin {
    fn report(&self) -> Result<Report, Box<dyn Error>> {
        let output = Command::new(&self.0)
            .args(["conflicts", "--json"])
            .stderr(Stdio::inherit())
            .output()?;
        if !output.status.success() {
            return Err(format!("origin conflicts failed with {}", output.status).into());
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn resolve(&self, snapshot: &str, path: &str, candidate: &str) -> Result<(), Box<dyn Error>> {
        let mut child = Command::new(&self.0)
            .args(["resolve", "--stdin", snapshot, "--", path])
            .stdin(Stdio::piped())
            .spawn()?;
        let written = child
            .stdin
            .take()
            .ok_or("missing pipe to origin resolve")?
            .write_all(candidate.as_bytes());
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("origin resolve failed with {status}").into());
        }
        written?;
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let options = Options::parse();
    let origin = Origin(
        env::var_os("ORIGIN_BIN")
            .ok_or("run origin merge-rust in a working copy")?
            .into(),
    );
    let mut report = origin.report()?;
    let mut count = 0;
    for conflict in std::mem::take(&mut report.conflicts) {
        let Some(candidate) = conflict.proposal() else {
            continue;
        };
        if options.dry_run {
            println!("{}", conflict.path);
        } else {
            if count > 0 {
                report = origin.report()?;
                if !report
                    .conflicts
                    .iter()
                    .any(|c| c.path == conflict.path && c.proposal().as_ref() == Some(&candidate))
                {
                    return Err(format!("conflict changed at {}", conflict.path).into());
                }
            }
            origin.resolve(&report.snapshot, &conflict.path, &candidate)?;
        }
        count += 1;
    }
    if count == 0 {
        println!("No independent Rust additions to resolve.");
    }
    Ok(())
}
