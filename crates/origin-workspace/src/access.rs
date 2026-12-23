//! What a repository saved of its users' rights on its remote.

use std::fs;
use std::path::{Path, PathBuf};

use origin_core::config::Tokens;
use origin_core::store::Store;
use origin_shared::Digest;
use origin_shared::access::Rights;
use origin_shared::api::RepoName;
use serde::de::DeserializeOwned;

use crate::Error;

/// The rights on the remote at a URL that `store` saved, in its `access`
/// directory.
///
/// Each user has a directory named by the hash of the remote's URL and their
/// holder name, which holds [`SavedAccess::RIGHTS`]. `tokens/<hash>` holds the
/// holder name of a token, by the hash of the server base, remote URL and
/// token. `clone/rights` holds the rights of whoever cloned the repository, for
/// the users who haven't synced yet.
#[derive(Debug)]
pub struct SavedAccess<'a> {
    store: &'a Store,
    url: &'a str,
}

impl<'a> SavedAccess<'a> {
    /// The file in the store that holds the remote's URL.
    pub const REMOTE: &'static str = "remote";

    /// The file in a user's directory that holds their rights, as JSON.
    pub const RIGHTS: &'static str = "rights";

    const DIR: &'static str = "access";

    /// Returns the rights saved for the remote at `url`. Reads nothing.
    #[must_use]
    pub fn new(store: &'a Store, url: &'a str) -> Self {
        Self { store, url }
    }

    /// Returns the URL of the store's remote, unparsed, or `None` if it has none.
    ///
    /// # Errors
    ///
    /// Fails if the file holding it cannot be read.
    pub fn remote(store: &Store) -> Result<Option<String>, Error> {
        let path = store.root().join(Self::REMOTE);
        let url = Error::if_found(&path, fs::read_to_string(&path))?;
        Ok(url.map(|url| url.trim_end().to_owned()))
    }

    /// Returns the directory of the rights of whoever cloned the repository.
    #[must_use]
    pub fn clone_dir(store: &Store) -> PathBuf {
        store.root().join(Self::DIR).join("clone")
    }

    /// Returns the file that holds the holder name of the user with `tokens`.
    #[must_use]
    pub fn token_file(&self, tokens: &Tokens) -> PathBuf {
        let url = self.url;
        let key = if Path::new(url).is_absolute() {
            format!("{url}\n")
        } else {
            let base = RepoName::split_url(url).map_or("", |(base, _)| base);
            let token = tokens.get(base).unwrap_or_default();
            format!("{base}\n{url}\n{token}")
        };
        let token = Digest::of(key.as_bytes()).to_hex();
        self.store.root().join(Self::DIR).join("tokens").join(token)
    }

    /// Returns the directory of the user with the holder name `name`.
    #[must_use]
    pub fn holder_dir(&self, name: &str) -> PathBuf {
        let user = Digest::of(format!("{}\n{name}", self.url).as_bytes());
        self.store.root().join(Self::DIR).join(user.to_hex())
    }

    /// Returns the directory of the user with `tokens`, or `None` until the
    /// remote says who they are.
    ///
    /// # Errors
    ///
    /// Fails if their holder name cannot be read.
    pub fn user_dir(&self, tokens: &Tokens) -> Result<Option<PathBuf>, Error> {
        let path = self.token_file(tokens);
        let name = Error::if_found(&path, fs::read_to_string(&path))?;
        Ok(name.map(|name| self.holder_dir(name.trim_end())))
    }

    /// Returns the rights of the user with `tokens` as of their last sync, or
    /// `None` if they never synced.
    ///
    /// # Errors
    ///
    /// Fails if a file cannot be read or decoded.
    pub fn rights(&self, tokens: &Tokens) -> Result<Option<Rights>, Error> {
        match self.user_dir(tokens)? {
            Some(dir) => Self::read(&dir.join(Self::RIGHTS)),
            None => Ok(None),
        }
    }

    /// Reads the rights or path rules in the file at `path`, or `None` if
    /// there's no such file.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or decoded.
    pub fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, Error> {
        Error::if_found(path, fs::read(path))?
            .map(|content| serde_json::from_slice(&content))
            .transpose()
            .map_err(|source| Error::MalformedAccess {
                path: path.to_owned(),
                source,
            })
    }
}
