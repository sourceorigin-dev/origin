//! Plugins: when `<name>` isn't a built-in command, `origin <name>` runs
//! `origin-<name>` from `PATH`, as cargo and git do with theirs. The plugin
//! replaces the `origin` process, so its standard streams, exit code and
//! signals are the command's.
//!
//! Run in a working copy, the plugin gets the repository's [`Context`] in its
//! environment (`ORIGIN_BIN`, `ORIGIN_REPOSITORY`, `ORIGIN_REVISION` and
//! `ORIGIN_REMOTE`). Outside one, none is set. A plugin that needs the edits
//! made since that revision runs `$ORIGIN_BIN record` (see
//! [`Context::record`]).

use std::convert::Infallible;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::str::FromStr;

use origin_shared::{InvalidName, ParseIdError, Principal, RevisionId};

use crate::remote::{RemoteError, RemoteUrl};

/// What a plugin learns about the repository it runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    /// The `origin` executable that runs the plugin.
    pub origin: PathBuf,
    /// The directory holding the repository's store.
    pub repository: PathBuf,
    /// The working copy's last recorded revision.
    pub revision: RevisionId,
    /// The repository's remote, if it has one.
    pub remote: Option<RemoteUrl>,
}

impl Context {
    /// The environment variable holding [`Context::origin`].
    pub const ORIGIN: &str = "ORIGIN_BIN";
    /// The environment variable holding [`Context::repository`].
    pub const REPOSITORY: &str = "ORIGIN_REPOSITORY";
    /// The environment variable holding [`Context::revision`].
    pub const REVISION: &str = "ORIGIN_REVISION";
    /// The environment variable holding [`Context::remote`].
    pub const REMOTE: &str = "ORIGIN_REMOTE";

    /// Returns the context `origin` gave this process, if it ran it in a working
    /// copy.
    ///
    /// # Errors
    ///
    /// Fails if a variable is set but malformed.
    pub fn from_env() -> Result<Option<Self>, ContextError> {
        let Some(repository) = env::var_os(Self::REPOSITORY) else {
            return Ok(None);
        };
        let read = |name: &'static str| {
            env::var(name).map_err(|source| ContextError::Variable { name, source })
        };
        let origin = env::var_os(Self::ORIGIN).ok_or(ContextError::Variable {
            name: Self::ORIGIN,
            source: env::VarError::NotPresent,
        })?;
        let revision = read(Self::REVISION)?
            .parse()
            .map_err(ContextError::Revision)?;
        let remote = match env::var_os(Self::REMOTE) {
            Some(_) => Some(RemoteUrl::parse(&read(Self::REMOTE)?)?),
            None => None,
        };
        Ok(Some(Self {
            origin: origin.into(),
            repository: repository.into(),
            revision,
            remote,
        }))
    }

    /// Sets the context in the environment of `command`.
    fn apply(&self, command: &mut Command) {
        command
            .env(Self::ORIGIN, &self.origin)
            .env(Self::REPOSITORY, &self.repository)
            .env(Self::REVISION, self.revision.to_string());
        match &self.remote {
            Some(remote) => command.env(Self::REMOTE, remote.to_string()),
            None => command.env_remove(Self::REMOTE),
        };
    }

    /// Runs `origin record` in the current directory, for a plugin that needs
    /// the working copy's edits. Its errors go to the standard error.
    ///
    /// # Errors
    ///
    /// Fails if `origin` cannot be run, fails, or prints anything else.
    pub fn record(&self) -> Result<Recorded, RecordError> {
        let output = Command::new(&self.origin)
            .arg("record")
            .stderr(Stdio::inherit())
            .output()
            .map_err(RecordError::Run)?;
        if !output.status.success() {
            return Err(RecordError::Failed(output.status));
        }
        String::from_utf8_lossy(&output.stdout).trim_end().parse()
    }
}

/// What `origin record` prints: `<revision> <principal>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// The working copy's revision, which holds its edits.
    pub revision: RevisionId,
    /// The principal that authors records in the working copy.
    pub principal: Principal,
}

impl fmt::Display for Recorded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.revision, self.principal)
    }
}

impl FromStr for Recorded {
    type Err = RecordError;

    fn from_str(line: &str) -> Result<Self, Self::Err> {
        let (revision, principal) = line
            .split_once(' ')
            .ok_or_else(|| RecordError::Malformed(line.to_owned()))?;
        Ok(Self {
            revision: revision.parse()?,
            principal: principal.parse()?,
        })
    }
}

/// A command that isn't built in: the plugin's name, then its arguments.
#[derive(Debug)]
pub struct Plugin(pub Vec<OsString>);

impl Plugin {
    /// Replaces this process with the plugin, giving it `context`.
    ///
    /// # Errors
    ///
    /// Fails if no `origin-<name>` is on `PATH`, or it cannot be run.
    pub fn exec(self, context: Option<&Context>) -> Result<Infallible, PluginError> {
        let mut args = self.0.into_iter();
        let name = args.next().unwrap_or_default();
        let mut program = OsString::from("origin-");
        program.push(&name);
        let mut command = Command::new(&program);
        command.args(args);
        for variable in [
            Context::ORIGIN,
            Context::REPOSITORY,
            Context::REVISION,
            Context::REMOTE,
        ] {
            command.env_remove(variable);
        }
        if let Some(context) = context {
            context.apply(&mut command);
        }
        let name = name.to_string_lossy().into_owned();
        Err(match command.exec() {
            error if error.kind() == io::ErrorKind::NotFound => PluginError::NotFound(name),
            source => PluginError::Exec { name, source },
        })
    }
}

/// A plugin that cannot be run.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// Neither a built-in command nor a plugin has the name.
    #[error("`{0}` is not an origin command, and no `origin-{0}` is on PATH")]
    NotFound(String),
    /// The plugin cannot be run.
    #[error("cannot run `origin-{name}`")]
    Exec {
        /// The plugin's name.
        name: String,
        /// Why it cannot run.
        source: io::Error,
    },
}

/// A failure to record the draft through `origin record`.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// `origin` cannot be run.
    #[error("cannot run `origin record`")]
    Run(#[source] io::Error),
    /// It failed.
    #[error("`origin record` failed: {0}")]
    Failed(ExitStatus),
    /// It printed something other than a revision and a principal.
    #[error("`origin record` printed {0:?}, not a revision and a principal")]
    Malformed(String),
    /// It printed an invalid revision ID.
    #[error("`origin record` printed an invalid revision id")]
    Revision(#[from] ParseIdError),
    /// It printed an invalid principal.
    #[error("`origin record` printed an invalid principal")]
    Principal(#[from] InvalidName),
}

/// A context in the environment that cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    /// A variable isn't UTF-8.
    #[error("${name} is not valid")]
    Variable {
        /// The variable's name.
        name: &'static str,
        /// What is wrong.
        source: env::VarError,
    },
    /// `ORIGIN_REVISION` isn't a revision id.
    #[error("$ORIGIN_REVISION is not a revision id")]
    Revision(#[source] ParseIdError),
    /// `ORIGIN_REMOTE` isn't a valid remote.
    #[error(transparent)]
    Remote(#[from] RemoteError),
}
