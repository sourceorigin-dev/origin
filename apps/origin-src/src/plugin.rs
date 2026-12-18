//! Plugins: when `<name>` isn't a built-in command, `origin <name>` runs
//! `origin-<name>` from `PATH`, as cargo and git do with theirs. The plugin
//! replaces the `origin` process, so its standard streams, exit code and
//! signals are the command's.
//!
//! Run in a working copy, the plugin gets the repository's [`Context`] in its
//! environment (`ORIGIN_REPOSITORY`, `ORIGIN_REVISION`, `ORIGIN_PRINCIPAL`
//! and `ORIGIN_REMOTE`). Plugins get the recorded draft, except that a CI
//! worker gets the last saved revision. Outside a working copy, none is set.

use std::convert::Infallible;
use std::env;
use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use origin_shared::{InvalidName, ParseIdError, Principal, RevisionId};

use crate::remote::{RemoteError, RemoteUrl};

/// What a plugin learns about the repository it runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    /// The principal that authors records in this working copy.
    pub principal: Principal,
    /// The directory holding the repository's store.
    pub repository: PathBuf,
    /// The revision the working copy is.
    pub revision: RevisionId,
    /// The repository's remote, if it has one.
    pub remote: Option<RemoteUrl>,
}

impl Context {
    /// The environment variable holding [`Context::principal`].
    pub const PRINCIPAL: &str = "ORIGIN_PRINCIPAL";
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
        let revision = read(Self::REVISION)?
            .parse()
            .map_err(ContextError::Revision)?;
        let remote = match env::var_os(Self::REMOTE) {
            Some(_) => Some(RemoteUrl::parse(&read(Self::REMOTE)?)?),
            None => None,
        };
        Ok(Some(Self {
            principal: read(Self::PRINCIPAL)?
                .parse()
                .map_err(ContextError::Principal)?,
            repository: repository.into(),
            revision,
            remote,
        }))
    }

    /// Sets the context in the environment of `command`.
    fn apply(&self, command: &mut Command) {
        command
            .env(Self::PRINCIPAL, self.principal.to_string())
            .env(Self::REPOSITORY, &self.repository)
            .env(Self::REVISION, self.revision.to_string());
        match &self.remote {
            Some(remote) => command.env(Self::REMOTE, remote.to_string()),
            None => command.env_remove(Self::REMOTE),
        };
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
            Context::PRINCIPAL,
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
    /// `ORIGIN_PRINCIPAL` is not a principal.
    #[error("$ORIGIN_PRINCIPAL is not a principal")]
    Principal(#[source] InvalidName),
    /// `ORIGIN_REVISION` isn't a revision id.
    #[error("$ORIGIN_REVISION is not a revision id")]
    Revision(#[source] ParseIdError),
    /// `ORIGIN_REMOTE` isn't a valid remote.
    #[error(transparent)]
    Remote(#[from] RemoteError),
}
