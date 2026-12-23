//! The crates a release publishes: their metadata, their packages, and what
//! crates.io has of them.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sourceorigin_standard::release::Version;
use sourceorigin_standard::{CommandExt, Workspace};

/// The homepage every published crate names.
const HOMEPAGE: &str = "https://origin-src.dev";

/// Every crate of the workspace that can be published, as `cargo metadata`
/// lists them.
pub struct Crates<'a> {
    workspace: Workspace<'a>,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
pub struct Package {
    name: String,
    version: String,
    description: Option<String>,
    license: Option<String>,
    repository: Option<String>,
    homepage: Option<String>,
    /// The registries it may go to: `None` for any, empty for none.
    publish: Option<Vec<String>>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

/// One version of a crate, as a line of the crates.io index gives it.
#[derive(Deserialize)]
struct IndexEntry {
    vers: String,
    yanked: bool,
}

/// Who can publish a crate, as the crates.io API gives it.
#[derive(Deserialize)]
struct Owners {
    users: Vec<Owner>,
}

#[derive(Deserialize)]
struct Owner {
    login: String,
}

/// The `.cargo_vcs_info.json` Cargo packages with a crate.
#[derive(Deserialize)]
struct VcsInfo {
    git: GitInfo,
}

#[derive(Deserialize)]
struct GitInfo {
    sha1: String,
    /// Whether the crate held uncommitted changes.
    #[serde(default)]
    dirty: bool,
}

impl Package {
    /// The name of its library in Rust code, if it has one.
    fn library(&self) -> Option<String> {
        self.targets
            .iter()
            .find(|target| target.kind.iter().any(|kind| kind == "lib"))
            .map(|target| target.name.replace('-', "_"))
    }

    fn binaries(&self) -> impl Iterator<Item = &str> {
        self.targets
            .iter()
            .filter(|target| target.kind.iter().any(|kind| kind == "bin"))
            .map(|target| target.name.as_str())
    }

    /// `<name>-<version>`, which its package is named after.
    fn id(&self, version: Version) -> String {
        format!("{}-{version}", self.name)
    }

    /// What its manifest lacks to be published.
    fn problems(&self) -> impl Iterator<Item = String> {
        let missing = [
            ("description", &self.description),
            ("license", &self.license),
            ("repository", &self.repository),
        ]
        .into_iter()
        .filter(|(_, value)| value.is_none())
        .map(|(key, _)| format!("{} has no {key}", self.name));
        let homepage = (self.homepage.as_deref() != Some(HOMEPAGE)).then(|| {
            format!(
                "{} needs the homepage {HOMEPAGE}, not {}",
                self.name,
                self.homepage.as_deref().unwrap_or("none")
            )
        });
        missing.chain(homepage)
    }
}

impl<'a> Crates<'a> {
    /// Reads the workspace's crates. Fails when none can be published.
    pub fn read(workspace: Workspace<'a>) -> Result<Self> {
        let json = workspace
            .command("cargo")
            .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
            .read()?;
        let Metadata { mut packages } =
            serde_json::from_str(&json).context("parse cargo metadata")?;
        packages.retain(|package| package.publish.as_ref().is_none_or(|to| !to.is_empty()));
        ensure!(!packages.is_empty(), "no crate can be published");
        Ok(Self {
            workspace,
            packages,
        })
    }

    /// The version the crates share. Fails when two differ.
    pub fn version(&self) -> Result<Version> {
        let mut versions: Vec<_> = self
            .packages
            .iter()
            .map(|package| &package.version)
            .collect();
        versions.dedup();
        let [version] = versions[..] else {
            bail!("the crates have different versions: {versions:?}");
        };
        Ok(version.parse()?)
    }

    /// Checks that each crate has a description, a license, a repository and
    /// [`HOMEPAGE`], and that its name is free or owned by the account `gh` is
    /// signed in to. Fails with every problem.
    pub fn check(&self) -> Result<()> {
        let mut problems: Vec<_> = self.packages.iter().flat_map(Package::problems).collect();
        let login = self
            .workspace
            .command("gh")
            .args(["api", "user", "--jq", ".login"])
            .read()?;
        for package in &self.packages {
            let owners = self.owners(package)?;
            if !owners.is_empty()
                && !owners
                    .iter()
                    .any(|owner| owner.eq_ignore_ascii_case(&login))
            {
                problems.push(format!(
                    "{} on crates.io isn't {login}'s: its owners are {}",
                    package.name,
                    owners.join(", ")
                ));
            }
        }
        ensure!(
            problems.is_empty(),
            "the crates can't be published:\n- {}",
            problems.join("\n- ")
        );
        Ok(())
    }

    /// The crates whose `version` isn't on crates.io yet. Fails when one was
    /// published from another commit than `commit`, or yanked.
    pub fn unpublished(&self, version: Version, commit: &str) -> Result<Vec<&Package>> {
        let mut unpublished = Vec::new();
        for package in &self.packages {
            let versions = self.index(package)?;
            let Some(entry) = versions
                .iter()
                .find(|entry| entry.vers == version.to_string())
            else {
                unpublished.push(package);
                continue;
            };
            ensure!(
                !entry.yanked,
                "{} was yanked from crates.io: release another version",
                package.id(version)
            );
            let published = self.published_commit(package, version)?;
            ensure!(
                published == commit,
                "{} is on crates.io already, from the commit {published}, not {commit}",
                package.id(version)
            );
            println!("{} is on crates.io already", package.id(version));
        }
        Ok(unpublished)
    }

    /// The logins of the owners of `package`'s name on crates.io, none when it is
    /// free. A name that differs only by `-` and `_` is the same.
    fn owners(&self, package: &Package) -> Result<Vec<String>> {
        let url = format!("https://crates.io/api/v1/crates/{}/owners", package.name);
        let Some(json) = self.text(&url)? else {
            return Ok(Vec::new());
        };
        let Owners { users } = serde_json::from_str(&json)
            .with_context(|| format!("parse the owners of {}", package.name))?;
        Ok(users.into_iter().map(|owner| owner.login).collect())
    }

    /// The versions of `package` on crates.io, none when nobody has the name.
    fn index(&self, package: &Package) -> Result<Vec<IndexEntry>> {
        let name = package.name.to_ascii_lowercase();
        let path = match name.len() {
            length @ 1..=2 => format!("{length}/{name}"),
            3 => format!("3/{}/{name}", &name[..1]),
            _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
        };
        let Some(index) = self.text(&format!("https://index.crates.io/{path}"))? else {
            return Ok(Vec::new());
        };
        index
            .lines()
            .map(|line| {
                serde_json::from_str(line)
                    .with_context(|| format!("parse the crates.io index of {name}"))
            })
            .collect()
    }

    /// The commit `package`'s published `version` was packaged from. Fails when
    /// it held uncommitted changes, or crates.io doesn't serve it yet.
    fn published_commit(&self, package: &Package, version: Version) -> Result<String> {
        let id = package.id(version);
        let scratch = tempfile::tempdir()?;
        let file = scratch.path().join("crate");
        let url = format!(
            "https://static.crates.io/crates/{}/{id}.crate",
            package.name
        );
        ensure!(
            self.download(&url, &file)?,
            "crates.io lists {id} but doesn't serve it yet: try again in a minute"
        );
        let json = self
            .workspace
            .command("tar")
            .args(["--extract", "--gzip", "--to-stdout", "--file"])
            .arg(&file)
            .arg(format!("{id}/.cargo_vcs_info.json"))
            .read()
            .with_context(|| format!("read the commit {id} was published from"))?;
        let VcsInfo { git } =
            serde_json::from_str(&json).with_context(|| format!("parse the commit of {id}"))?;
        ensure!(
            !git.dirty,
            "{id} was published with uncommitted changes to {}",
            git.sha1
        );
        Ok(git.sha1)
    }

    /// The text at `url`, or `None` when there is nothing.
    fn text(&self, url: &str) -> Result<Option<String>> {
        let file = tempfile::NamedTempFile::new()?;
        Ok(if self.download(url, file.path())? {
            Some(fs::read_to_string(file.path())?)
        } else {
            None
        })
    }

    /// Downloads `url` to `file`. Returns whether it exists.
    fn download(&self, url: &str, file: &Path) -> Result<bool> {
        let status = self
            .workspace
            .command("curl")
            .args(["--silent", "--show-error", "--location", "--retry", "3"])
            .args(["--user-agent", "cargo-xtask"])
            .args(["--write-out", "%{http_code}", "--output"])
            .arg(file)
            .arg(url)
            .read()?;
        match status.as_str() {
            "200" => Ok(true),
            "404" | "410" | "451" => Ok(false),
            _ => bail!("{url} answered {status}"),
        }
    }

    /// Packages and builds every crate, then checks every library and installs
    /// every binary from the packages, outside the workspace. Fails when a
    /// binary's `--version` isn't the crates'. `args` go on to `cargo package`.
    pub fn package(&self, args: &[String]) -> Result<()> {
        self.workspace
            .command("cargo")
            .args(["package", "--locked"])
            .args(Self::selection(&self.packages))
            .args(args)
            .run()?;

        let version = self.version()?;
        let target = self.workspace.target_dir()?;
        let consumer = Consumer {
            workspace: self.workspace,
            dir: tempfile::tempdir().context("create the consumer's directory")?,
            target: target.join("consumer"),
        };
        consumer.write(&self.packages, version, &target.join("package"))?;
        consumer.cargo(&["check", "--manifest-path", "consumer/Cargo.toml"])?;
        for package in &self.packages {
            if package.binaries().next().is_none() {
                continue;
            }
            consumer.cargo(&[
                "install",
                "--debug",
                "--root",
                ".",
                "--path",
                &package.id(version),
            ])?;
            for binary in package.binaries() {
                check_version(
                    self.workspace,
                    &consumer.dir.path().join("bin").join(binary),
                    version,
                )?;
            }
        }
        println!(
            "packaged {} crates, and used them from outside the workspace",
            self.packages.len()
        );
        Ok(())
    }

    /// The arguments that select `packages` for a Cargo command.
    pub fn selection<'p>(
        packages: impl IntoIterator<Item = &'p Package>,
    ) -> impl Iterator<Item = &'p str> {
        packages
            .into_iter()
            .flat_map(|package| ["--package", &package.name])
    }
}

/// Fails unless `binary --version` names `version`.
pub fn check_version(workspace: Workspace, binary: &Path, version: Version) -> Result<()> {
    let output = workspace
        .command(&binary.to_string_lossy())
        .arg("--version")
        .read()?;
    ensure!(
        output.split_whitespace().last() == Some(&version.to_string()),
        "{} is `{output}`, not {version}",
        binary.display()
    );
    Ok(())
}

/// A directory outside the workspace where Cargo takes the packaged crates in
/// place of those on crates.io, and the dependencies it picks today rather
/// than those of `Cargo.lock`. It holds the packages and a crate that uses
/// them.
struct Consumer<'a> {
    workspace: Workspace<'a>,
    dir: tempfile::TempDir,
    /// Where it builds, kept between runs.
    target: PathBuf,
}

impl Consumer<'_> {
    /// Unpacks each of `crates` from `packaged`, and writes the crate that
    /// uses them.
    fn write(&self, crates: &[Package], version: Version, packaged: &Path) -> Result<()> {
        let mut manifest = "[package]\nname = \"consumer\"\nedition = \"2024\"\n\n\
                            [workspace]\n\n[dependencies]\n"
            .to_owned();
        let mut main = String::new();
        let mut config = "[patch.crates-io]\n".to_owned();
        for package in crates {
            let id = package.id(version);
            self.workspace
                .command("tar")
                .args(["--extract", "--gzip", "--file"])
                .arg(packaged.join(format!("{id}.crate")))
                .arg("--directory")
                .arg(self.dir.path())
                .run()?;
            let path = self.dir.path().join(&id);
            writeln!(
                config,
                "{}.path = {:?}",
                package.name,
                path.display().to_string()
            )?;
            if let Some(library) = package.library() {
                writeln!(manifest, "{} = \"={version}\"", package.name)?;
                writeln!(main, "use {library} as _;")?;
            }
        }
        main.push_str("\nfn main() {}\n");
        for (path, text) in [
            ("consumer/Cargo.toml", manifest),
            ("consumer/src/main.rs", main),
            (".cargo/config.toml", config),
        ] {
            let path = self.dir.path().join(path);
            fs::create_dir_all(path.parent().context("a file has a parent")?)?;
            fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
        }
        Ok(())
    }

    /// Runs Cargo in the directory.
    fn cargo(&self, args: &[&str]) -> Result<()> {
        Ok(self
            .workspace
            .command("cargo")
            .args(args)
            .current_dir(self.dir.path())
            .env("CARGO_TARGET_DIR", &self.target)
            .run()?)
    }
}
