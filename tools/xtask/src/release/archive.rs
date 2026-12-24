//! The archives of the CLI a GitHub release holds, and their checksums.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use sourceorigin_standard::release::Version;
use sourceorigin_standard::{CommandExt, Workspace};

use super::crates::check_version;

/// The crate of the CLI.
const PACKAGE: &str = "origin-src";

/// The CLI's binary.
const BINARY: &str = "origin";

/// The Rust targets a release has an archive for, which
/// `.github/workflows/release.yml` builds.
const TARGETS: [&str; 2] = ["aarch64-apple-darwin", "x86_64-unknown-linux-musl"];

/// The file with the archives' SHA-256 checksums.
const CHECKSUMS: &str = "SHA256SUMS";

/// The archive of the CLI for one target.
pub struct Archive {
    version: Version,
    target: String,
}

impl Archive {
    pub const fn new(version: Version, target: String) -> Self {
        Self { version, target }
    }

    /// The archive's one directory, such as
    /// `origin-0.1.0-x86_64-unknown-linux-musl`.
    fn name(&self) -> String {
        format!("{BINARY}-{}-{}", self.version, self.target)
    }

    fn file(&self) -> String {
        format!("{}.tar.gz", self.name())
    }

    /// Builds the CLI and writes its archive, with the README and the
    /// license, to `dist` in the target directory. Runs the binary, so the
    /// target must be one this machine runs.
    pub fn build(&self, workspace: Workspace) -> Result<()> {
        workspace
            .command("cargo")
            .args(["build", "--locked", "--release", "--target", &self.target])
            .args(["--package", PACKAGE, "--bin", BINARY])
            .run()?;
        let target = workspace.target_dir()?;
        let binary = target.join(&self.target).join("release").join(BINARY);
        check_version(workspace, &binary, self.version)?;

        let dist = target.join("dist");
        let staging = dist.join(self.name());
        fs::create_dir_all(&staging).with_context(|| format!("create {}", staging.display()))?;
        for from in [
            binary,
            workspace.root().join("README.md"),
            workspace.root().join("LICENSE"),
        ] {
            let name = from.file_name().context("a file has a name")?;
            fs::copy(&from, staging.join(name))
                .with_context(|| format!("copy {}", from.display()))?;
        }
        workspace
            .command("tar")
            .current_dir(&dist)
            .args(["-czf", &self.file(), &self.name()])
            .run()?;
        fs::remove_dir_all(&staging).with_context(|| format!("remove {}", staging.display()))?;
        println!("wrote {}", dist.join(self.file()).display());
        Ok(())
    }

    /// The files a release of `version` holds: every target's archive, then
    /// the checksums.
    pub fn release_files(version: Version) -> Vec<String> {
        TARGETS
            .into_iter()
            .map(|target| Self::new(version, target.to_owned()).file())
            .chain([CHECKSUMS.to_owned()])
            .collect()
    }

    /// Fails unless `dir` holds exactly [`Self::release_files`], and the
    /// checksums are those of every archive.
    pub fn check_files(workspace: Workspace, dir: &Path, version: Version) -> Result<()> {
        let files = Self::release_files(version);
        let mut found = fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        found.sort_by_key(|name| files.iter().position(|file| file == name));
        ensure!(
            found == files,
            "the release's files are {found:?}, not {files:?}"
        );
        let checked = workspace
            .command("sha256sum")
            .current_dir(dir)
            .args(["--check", "--strict", CHECKSUMS])
            .read()?;
        for archive in files.iter().filter(|file| *file != CHECKSUMS) {
            ensure!(
                checked.lines().any(|line| line == format!("{archive}: OK")),
                "{CHECKSUMS} has no checksum of {archive}"
            );
        }
        Ok(())
    }
}
