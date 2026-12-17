//! `origin serve`: one node hosting repositories over HTTP.
//!
//! A server has a node key of its own, and is the authority of the targets its
//! repositories' policies name it for: `origin repo create` makes it the
//! authority of `policy` and `main`. Its repositories have no working copy:
//! each is a store, in the directory the configuration names.

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
pub use origin_server::server::{Repositories, StaticCatalog};
use origin_shared::access::{Capability, Token};
use origin_shared::api::RepoName;
use origin_shared::{AcceptanceId, Principal, PrincipalName};
use serde::Deserialize;

use crate::auth::{Credentials, StaticTokens};
use crate::config::KeyFile;
use crate::http::Api;
use crate::policy::Policy;
use crate::service::{Node, OriginService};

/// A store directory, optionally pinned to its signed first policy acceptance.
#[derive(Debug, Deserialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "expected a store path or a table with `path` and a full `genesis` acceptance ID"
)]
pub enum RepoLocation {
    /// A directory trusted by the operator.
    Path(PathBuf),
    /// A store that must match the configured identity.
    Pinned {
        /// The store directory.
        path: PathBuf,
        /// The expected first policy acceptance.
        genesis: AcceptanceId,
    },
}

/// Server configuration, read from a TOML file:
///
/// ```toml
/// listen = "127.0.0.1:7878"
/// node = "hosted"           # the server's node name
/// key = "node.key"          # its secret key, created if missing
///
/// [repos]
/// "team/origin" = "repos/origin"   # name = path
///
/// [tokens]                  # static tokens, by principal
/// "user:alice" = "a long random secret"
/// ```
///
/// Paths are relative to the file. Callers without a token are anonymous, and
/// may only read. The server also accepts the scoped tokens it signed (see
/// [`ServerConfig::issue_token`]).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// The address to listen on. Port 0 picks a free port.
    pub listen: SocketAddr,
    /// The server's node name.
    pub node: PrincipalName,
    /// The file holding the server's node key.
    #[serde(default = "ServerConfig::default_key")]
    pub key: PathBuf,
    /// The repositories to serve, by name.
    #[serde(default)]
    pub repos: BTreeMap<RepoName, RepoLocation>,
    /// Static tokens.
    #[serde(default)]
    pub tokens: StaticTokens,
}

impl ServerConfig {
    fn default_key() -> PathBuf {
        PathBuf::from("node.key")
    }

    /// Reads the configuration at `path`, resolving its paths relative to the file.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or is invalid.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let content =
            fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut config: Self = toml::from_str(&content)
            .with_context(|| format!("invalid configuration in {}", path.display()))?;
        let base = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        config.key = base.join(&config.key);
        for repo in config.repos.values_mut() {
            let (RepoLocation::Path(path) | RepoLocation::Pinned { path, .. }) = repo;
            *path = base.join(&*path);
        }
        Ok(config)
    }

    /// Returns the server's node, generating its key the first time.
    ///
    /// # Errors
    ///
    /// Fails if the key cannot be read, or generated and saved.
    pub fn node(&self) -> anyhow::Result<Node> {
        Ok(Node::new(
            self.node.clone(),
            KeyFile(self.key.clone()).load()?,
        ))
    }

    /// `origin repo create [--admin <principal>]`: creates an empty repository in
    /// `root` for this server to host, with the server's node as the authority of
    /// `policy` and `main`. `admin`, if given, may change its policy over the API.
    ///
    /// # Errors
    ///
    /// Fails if `root` isn't empty, or if the key or the repository cannot be
    /// written.
    pub fn create_repo(&self, root: &Path, admin: Option<&Principal>) -> anyhow::Result<()> {
        let node = self.node()?;
        let policy = Policy::initial(&node.name, &node.key()?.public(), admin);
        let service = OriginService::create(root.to_owned(), node, &policy)?;
        match service.genesis() {
            Ok(id) => println!("Genesis {id}"),
            Err(error) => eprintln!(
                "warning: created the repository but could not verify its genesis: {}",
                origin_core::ErrorChain(&error)
            ),
        }
        println!(
            "Created a repository in {}: node:{} is the authority of `policy` and `main`",
            root.display(),
            self.node
        );
        if let Some(admin) = admin {
            println!("{admin} changes its policy");
        }
        println!("Name it in the [repos] of the configuration to serve it");
        Ok(())
    }

    /// `origin token issue --config <file> --as <principal>`: signs, with the
    /// server's key, a token acting for `principal` with `scope`, valid for `ttl`
    /// (at most [`OriginService::MAX_TOKEN_TTL`], like any token), and returns it.
    /// The token has the principal's rights in each repository, narrowed to the
    /// scope, so an operator can give agents identities of their own.
    ///
    /// # Errors
    ///
    /// Fails if the key cannot be read or generated.
    pub fn issue_token(
        &self,
        principal: Principal,
        scope: Vec<Capability>,
        ttl: Duration,
    ) -> anyhow::Result<String> {
        let ttl = ttl.min(OriginService::MAX_TOKEN_TTL);
        Ok(Token::new(principal, scope, ttl).sign(self.node()?.key()?))
    }

    /// `origin serve`: serves the repositories until interrupted, logging failures
    /// to stderr. Prints the address it listens on, so callers that chose port 0
    /// know where to connect.
    ///
    /// # Errors
    ///
    /// Fails if a repository cannot be opened or the address cannot be bound.
    pub fn serve(self) -> anyhow::Result<()> {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .with_writer(std::io::stderr)
            .init();
        let node = self.node()?;
        let credentials = Credentials::new(node.key()?.public(), Box::new(self.tokens));
        let mut catalog = StaticCatalog::default();
        for (name, location) in self.repos {
            let (path, expected) = match location {
                RepoLocation::Path(path) => (path, None),
                RepoLocation::Pinned { path, genesis } => (path, Some(genesis)),
            };
            let service = OriginService::open(path, node.clone())
                .with_context(|| format!("cannot serve repository `{name}`"))?;
            let actual = service
                .genesis()
                .with_context(|| format!("cannot verify repository `{name}`"))?;
            if let Some(expected) = expected
                && expected != actual
            {
                anyhow::bail!("repository `{name}` expected genesis {expected}, found {actual}");
            }
            service
                .resume_waiting()
                .with_context(|| format!("cannot read the landings waiting in `{name}`"))?;
            catalog.insert(name, service)?;
        }
        catalog.compact_in_background();
        let repositories = Repositories::new(catalog, credentials);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("cannot start the server's runtime")?;
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind(self.listen)
                .await
                .with_context(|| format!("cannot listen on {}", self.listen))?;
            println!("Listening on http://{}", listener.local_addr()?);
            axum::serve(listener, Api::router(repositories))
                .with_graceful_shutdown(async {
                    if let Err(error) = tokio::signal::ctrl_c().await {
                        tracing::warn!(%error, "cannot listen for Ctrl-C: serving until killed");
                        std::future::pending::<()>().await;
                    }
                })
                .await
                .context("server failed")
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn tokens_signed_with_the_key_last_at_most_a_week() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let path = dir.path().join("origin-server.toml");
        fs::write(&path, "listen = \"127.0.0.1:0\"\nnode = \"hosted\"\n")
            .expect("the file is written");
        let config = ServerConfig::load(&path).expect("the config loads");
        let month = Duration::from_hours(30 * 24);
        let text = config
            .issue_token(
                "user:agent".parse().expect("the text parses"),
                Vec::new(),
                month,
            )
            .expect("the token is issued");
        let token = Token::verify(
            &text,
            &config
                .node()
                .expect("the token verifies")
                .key()
                .expect("the key is read")
                .public(),
        )
        .expect("the token verifies");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch");
        let cap = (now + OriginService::MAX_TOKEN_TTL).as_secs();
        assert!(token.expires <= cap && token.expires + 60 > cap);
    }
}
