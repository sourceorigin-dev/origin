//! The user's configuration, kept outside every repository, in
//! `$ORIGIN_CONFIG_DIR`, or else in `origin` under `$XDG_CONFIG_HOME` or
//! `~/.config`:
//!
//! - `config.toml`: optional stable IDs `user` and `node`, and `[tokens]`,
//!   the token to send each server, by its URL:
//!   `"https://origin.example.com" = "a long random secret"`. `$ORIGIN_TOKEN`
//!   overrides them.
//! - `principal`: the random local ID used without an explicit user.
//! - `node.key`: this node's secret ed25519 key, created by the first
//!   `origin init`, readable only by its owner.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::OnceLock;

use origin_platform::{Durability, Native};
use origin_shared::{InvalidName, NodeKey, Principal, PrincipalName};
use serde::Deserialize;

/// The user's configuration.
#[derive(Clone, Debug)]
pub struct UserConfig {
    dir: PathBuf,
    user: PrincipalName,
    signed_in: Option<Principal>,
    node: PrincipalName,
    tokens: Tokens,
}

/// The tokens to send servers. Debug output never shows them.
#[derive(Clone, Default, Deserialize)]
#[serde(from = "BTreeMap<String, String>")]
pub struct Tokens {
    /// The token for every server, which overrides `servers`.
    all: Option<String>,
    /// The token of each server, by its URL.
    servers: BTreeMap<String, String>,
}

impl From<BTreeMap<String, String>> for Tokens {
    /// Takes the token of each server by its URL, with or without a slash at the
    /// end.
    fn from(tokens: BTreeMap<String, String>) -> Self {
        Self {
            all: None,
            servers: tokens
                .into_iter()
                .map(|(server, token)| (server.trim_end_matches('/').to_owned(), token))
                .collect(),
        }
    }
}

impl Tokens {
    /// Loads the user's tokens: `$ORIGIN_TOKEN` for every server if set, or else
    /// those of `config.toml`, none if it's missing.
    ///
    /// # Errors
    ///
    /// Fails if there's no configuration directory, or `config.toml` cannot be
    /// read or is invalid.
    pub fn load() -> Result<Self, ConfigError> {
        Ok(ConfigFile::read(&ConfigFile::dir()?)?.tokens)
    }

    /// Returns the token to send the server at `base`, such as
    /// `https://origin.example.com`.
    #[must_use]
    pub fn get(&self, base: &str) -> Option<String> {
        self.all
            .as_ref()
            .or_else(|| self.servers.get(base.trim_end_matches('/')))
            .cloned()
    }
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        debug_keys(&self.servers, f)
    }
}

/// Writes the keys of `secrets` as a list, never their values: the debug
/// output of a map of tokens.
///
/// # Errors
///
/// Fails if the formatter cannot write the keys.
pub fn debug_keys<K: std::fmt::Debug>(
    secrets: &BTreeMap<K, String>,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    f.debug_list().entries(secrets.keys()).finish()
}

/// The contents of `config.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    user: Option<String>,
    node: Option<String>,
    #[serde(default)]
    tokens: Tokens,
}

impl ConfigFile {
    const NAME: &str = "config.toml";

    /// Returns the configuration directory the environment names. Fails if it
    /// names none.
    fn dir() -> Result<PathBuf, ConfigError> {
        env::var_os("ORIGIN_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| env::var_os("XDG_CONFIG_HOME").map(|dir| Path::new(&dir).join("origin")))
            .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".config/origin")))
            .ok_or(ConfigError::NoDir)
    }

    /// Reads `config.toml` in `dir`, empty if missing, with `$ORIGIN_TOKEN` as
    /// the token for every server if set. Fails if the file cannot be read or is
    /// invalid.
    fn read(dir: &Path) -> Result<Self, ConfigError> {
        let path = dir.join(Self::NAME);
        let mut file: Self = match fs::read_to_string(&path) {
            Ok(content) => {
                toml::from_str(&content).map_err(|source| ConfigError::Toml { path, source })?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(source) => return Err(ConfigError::Io { path, source }),
        };
        file.tokens.all = env::var("ORIGIN_TOKEN").ok();
        Ok(file)
    }
}

impl UserConfig {
    /// The configuration in `dir` of `user`, on the node of the same name.
    #[must_use]
    pub fn new(dir: PathBuf, user: PrincipalName) -> Self {
        Self {
            dir,
            node: user.clone(),
            user,
            signed_in: None,
            tokens: Tokens::default(),
        }
    }

    /// Loads the configuration from its directory.
    ///
    /// # Errors
    ///
    /// Fails if there's no configuration directory, `config.toml` cannot be
    /// read or is invalid, or the local ID cannot be loaded.
    pub fn load() -> Result<Self, ConfigError> {
        let dir = ConfigFile::dir()?;
        let path = dir.join(ConfigFile::NAME);
        let file = ConfigFile::read(&dir)?;
        let name = |name: String| {
            PrincipalName::new(name).map_err(|source| ConfigError::InvalidName {
                path: path.clone(),
                source,
            })
        };
        let user = if let Some(user) = file.user {
            name(user)?
        } else {
            let bytes = KeyFile(dir.join("principal")).load_bytes()?;
            name(origin_shared::Digest::from_bytes(bytes).to_hex())?
        };
        let node = file
            .node
            .map(name)
            .transpose()?
            .unwrap_or_else(|| user.clone());
        Ok(Self {
            dir,
            user,
            signed_in: None,
            node,
            tokens: file.tokens,
        })
    }

    /// The tokens the user sends servers.
    #[must_use]
    pub fn tokens(&self) -> &Tokens {
        &self.tokens
    }

    /// The user, who authors revisions and issues statements.
    #[must_use]
    pub fn user(&self) -> Principal {
        self.signed_in.clone().unwrap_or_else(|| self.local_user())
    }

    /// Returns the local principal used before signing in.
    #[must_use]
    pub fn local_user(&self) -> Principal {
        Principal::User(self.user.clone())
    }

    /// Reports whether a remote has identified the current user.
    #[must_use]
    pub fn is_signed_in(&self) -> bool {
        self.signed_in.is_some()
    }

    /// Uses the remote's principal for new records, or the local user when anonymous.
    pub fn sign_in(&mut self, principal: Option<Principal>) {
        self.signed_in = principal;
    }

    /// This node's name.
    #[must_use]
    pub fn node(&self) -> &PrincipalName {
        &self.node
    }

    /// Returns this node's key, generating it and saving it durably the first time.
    ///
    /// # Errors
    ///
    /// Fails like [`KeyFile::load`].
    pub fn node_key(&self) -> Result<NodeKey, ConfigError> {
        self.key_file().load()
    }

    /// Returns the file holding this node's key.
    #[must_use]
    pub fn key_file(&self) -> KeyFile {
        KeyFile(self.dir.join("node.key"))
    }
}

/// A node's key: in hand, or in its [`KeyFile`], loaded the first time it's
/// needed, so a node that never signs never reads or creates the file.
#[derive(Debug)]
pub enum LazyKey {
    /// The key.
    Loaded(NodeKey),
    /// The file holding the key, and the key once loaded.
    File(KeyFile, OnceLock<NodeKey>),
}

impl From<KeyFile> for LazyKey {
    fn from(file: KeyFile) -> Self {
        Self::File(file, OnceLock::new())
    }
}

impl LazyKey {
    /// Returns the key, loading it from its file the first time.
    ///
    /// # Errors
    ///
    /// Fails like [`KeyFile::load`].
    pub fn get(&self) -> Result<&NodeKey, ConfigError> {
        match self {
            Self::Loaded(key) => Ok(key),
            Self::File(file, loaded) => {
                if let Some(key) = loaded.get() {
                    return Ok(key);
                }
                let key = file.load()?;
                Ok(loaded.get_or_init(|| key))
            }
        }
    }
}

/// A file holding a node's secret ed25519 key, readable only by its owner: the
/// user's `node.key`, or a server's.
#[derive(Clone, Debug)]
pub struct KeyFile(pub PathBuf);

impl KeyFile {
    /// The file's length: the raw secret key.
    const KEY_LEN: usize = 32;

    /// Returns the key, generating it and saving it durably the first time.
    ///
    /// # Errors
    ///
    /// Fails if the key cannot be read, is malformed, or cannot be generated and
    /// saved.
    pub fn load(&self) -> Result<NodeKey, ConfigError> {
        self.load_bytes().map(|seed| NodeKey::from_bytes(&seed))
    }

    fn load_bytes(&self) -> Result<[u8; Self::KEY_LEN], ConfigError> {
        match self.read() {
            Err(ConfigError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                self.create()
            }
            result => result,
        }
    }

    fn read(&self) -> Result<[u8; Self::KEY_LEN], ConfigError> {
        let path = &self.0;
        let bytes = fs::read(path).map_err(|source| ConfigError::Io {
            path: path.clone(),
            source,
        })?;
        let secret = <[u8; Self::KEY_LEN]>::try_from(bytes.as_slice())
            .map_err(|_| ConfigError::MalformedKey(path.clone()))?;
        Ok(secret)
    }

    /// Generates a key and saves it. The key is written and synced under a
    /// temporary name, then linked into place. If another process saved a
    /// key first, the link fails and that key is returned instead.
    fn create(&self) -> Result<[u8; Self::KEY_LEN], ConfigError> {
        let io_error = |path: &Path| {
            let path = path.to_owned();
            move |source| ConfigError::Io { path, source }
        };
        let dir = self.0.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir).map_err(io_error(dir))?;
        let mut key = [0; Self::KEY_LEN];
        getrandom::fill(&mut key).map_err(ConfigError::Random)?;
        let name = self.0.file_name().unwrap_or_default().to_string_lossy();
        let temp = dir.join(format!(".{name}-{}", process::id()));
        let _ = fs::remove_file(&temp);
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .and_then(|mut file| {
                file.write_all(&key)?;
                Native::default().sync_file(&file)
            })
            .and_then(|()| fs::hard_link(&temp, &self.0));
        let _ = fs::remove_file(&temp);
        match written {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return self.read(),
            Err(source) => return Err(io_error(&temp)(source)),
        }
        Native::default().sync_dir(dir).map_err(io_error(dir))?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leftover_temporary_key_is_replaced() {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let file = KeyFile(dir.path().join("node.key"));
        fs::write(dir.path().join(format!(".node.key-{}", process::id())), b"")
            .expect("the leftover temporary key is written");

        let key = file.load().expect("`load()` succeeds");
        assert_eq!(file.read().expect("`read()` succeeds"), key.to_bytes());
    }
}

/// A failure to load the user's configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Neither `ORIGIN_CONFIG_DIR`, `XDG_CONFIG_HOME` nor `HOME` is set.
    #[error("cannot find the configuration directory: set ORIGIN_CONFIG_DIR or HOME")]
    NoDir,
    /// A file cannot be read or written.
    #[error("cannot access {}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// `config.toml` is invalid.
    #[error("invalid configuration in {}", path.display())]
    Toml {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        source: toml::de::Error,
    },
    /// A configured name is invalid.
    #[error("invalid configuration in {}", path.display())]
    InvalidName {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        source: InvalidName,
    },
    /// A key file doesn't hold a valid key.
    #[error("{} is not a node key or principal ID", .0.display())]
    MalformedKey(PathBuf),
    /// The operating system cannot supply randomness to generate a key.
    #[error("cannot generate a node key or principal ID")]
    Random(#[source] getrandom::Error),
}
