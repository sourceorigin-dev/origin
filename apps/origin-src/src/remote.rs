//! Remotes: the repositories a node shares its work with.
//!
//! A remote is an HTTPS or HTTP repository URL or a local path to a server
//! repository or working copy. Both support the same blocking calls.

use std::fmt;
use std::io::{self, Read};
use std::iter;
use std::path::{self, Path, PathBuf};

use origin_client::{Client, Export};
use origin_shared::access::Rights;
use origin_shared::api::{
    Annotation, BrowseQuery, ErrorCode, EventsQuery, FetchRecords, FetchSnapshot, Inventory,
    InventoryRequest, IssuedToken, LandRequest, Landings, Listing, LogEntry, LogQuery, NewTarget,
    PromoteRequest, PutQuery, RepoName, Revisions, StatementsQuery, Stored, TargetInfo,
    TokenRequest,
};
use origin_shared::event::Page;
use origin_shared::landing::Pending;
use origin_shared::pack::{Pack, PackError, Part};
use origin_shared::{AcceptanceId, ChangeId, Head, RecordId, TargetName};

use crate::config::UserConfig;
use crate::policy::Unverified;
use crate::service::{Caller, Node, OriginService, ServiceError};
use crate::store::Outgoing;
use crate::workspace::Workspace;

/// A repository to share work with.
#[derive(Debug)]
pub enum Remote {
    /// A repository on a server.
    Http {
        /// The runtime the SDK's requests run on.
        runtime: tokio::runtime::Runtime,
        /// The repository.
        repo: origin_client::Repo,
    },
    /// A repository on a local path, served in-process.
    Local(Box<OriginService>),
}

/// Defines the remote's calls. Each is answered over HTTP by an SDK method, or
/// in-process by a service method called as the node's owner.
macro_rules! calls {
    ($(
        $(#[doc = $doc:literal])*
        fn $name:ident($($arg:ident: $type:ty),*) -> $output:ty =
            $http:ident($($http_arg:expr),*), $local:ident($($local_arg:expr),*);
    )*) => {
        impl Remote {$(
            $(#[doc = $doc])*
            ///
            /// # Errors
            ///
            /// Fails if the remote cannot be reached or refuses.
            pub fn $name(&self, $($arg: $type),*) -> Result<$output, RemoteError> {
                match self {
                    Self::Http { runtime, repo } => {
                        Ok(runtime.block_on(repo.$http($($http_arg),*))?)
                    }
                    Self::Local(service) => Ok(service.$local(&Caller::Owner, $($local_arg),*)?),
                }
            }
        )*}
    };
}

calls! {
    /// Lists every target, with its tip, authority and requirements.
    fn targets() -> Vec<TargetInfo> = targets(), targets();
    /// Returns the acceptances of a target, oldest first.
    fn log(query: &LogQuery) -> Vec<LogEntry> = log(query), log(query);
    /// Fetches records by id, each followed by the attachment it carries. A part
    /// that stops short holds the records up to its last one.
    fn records(request: &FetchRecords) -> Part = fetch_records(request), records(&request.ids);
    /// Returns the revisions of a change, and its heads.
    fn revisions(change: ChangeId) -> Revisions = revisions(change), revisions(change);
    /// Returns what the remote holds of some changes.
    fn inventory(request: &InventoryRequest) -> Vec<Inventory> =
        inventory(request), inventory(request);
    /// Puts a batch of objects.
    fn put_records(pack: &Pack) -> Stored = put_records(pack), put_records(pack);
    /// Returns the statements about a record.
    fn statements(query: &StatementsQuery) -> Vec<Annotation> =
        statements(query), statements(query.subject);
    /// Promotes results to a record, as statements the remote issues.
    fn promote(request: &PromoteRequest) -> Vec<Annotation> =
        promote(request), promote(request.subject);
    /// Submits a landing to the remote's queue.
    fn land(request: &LandRequest) -> Landings = land(request), land(request);
    /// Lists the landings waiting on the remote.
    fn landings() -> Vec<Pending> = landings(), landings();
    /// Creates a target on the remote, with the remote as its authority.
    fn create_target(request: &NewTarget) -> Head = create_target(request), create_target(request);
    /// Returns the events after a cursor, waiting for some to arrive.
    fn events(query: &EventsQuery) -> Page = events(query), events(query);
    /// Returns who the remote thinks the user is, and what they may do there.
    fn whoami() -> Rights = whoami(), whoami();
    /// Issues a token acting for the user, with a narrower scope.
    fn issue_token(request: &TokenRequest) -> IssuedToken =
        issue_token(request), issue_token(request);
    /// Lists a directory of a snapshot.
    fn tree(query: &BrowseQuery) -> Listing = tree(query), tree(query);
    /// Reads a file of a snapshot.
    fn file(query: &BrowseQuery) -> Vec<u8> = file(query), file(query);
}

impl Remote {
    /// Returns the repository ID reported by the remote.
    ///
    /// # Errors
    ///
    /// Fails if the remote cannot supply its ID.
    pub fn identity(&self) -> Result<AcceptanceId, RemoteError> {
        Ok(match self {
            Self::Http { runtime, repo } => runtime.block_on(repo.identity())?,
            Self::Local(service) => service.repository_id()?,
        })
    }

    /// Reports whether `target`'s log has the acceptance `id` at position `seq`.
    ///
    /// # Errors
    ///
    /// Fails like [`Remote::log`], such as if the remote has no such target.
    pub fn landed(
        &self,
        target: &TargetName,
        id: AcceptanceId,
        seq: u64,
    ) -> Result<bool, RemoteError> {
        let entries = self.log(&LogQuery::at(target.clone(), seq))?;
        Ok(entries.first().is_some_and(|entry| entry.id == id))
    }

    /// Puts the objects of `pack`, which has `len` bytes, if the changes the query
    /// names still have the heads it gives.
    ///
    /// # Errors
    ///
    /// Fails if the remote cannot be reached or refuses, or an object cannot be
    /// read.
    pub fn push(
        &self,
        mut pack: Outgoing,
        len: u64,
        query: &PutQuery,
    ) -> Result<Stored, RemoteError> {
        Ok(match self {
            Self::Http { runtime, repo } => {
                let chunks =
                    iter::from_fn(move || pack.next_chunk().map_err(io::Error::other).transpose());
                let pack = origin_client::Outgoing::new(len, chunks);
                runtime.block_on(repo.push_records(pack, query))?
            }
            Self::Local(service) => {
                service.push(&Caller::Owner, Incoming::local(pack), &query.expect.0)?
            }
        })
    }

    /// Fetches the trees and blobs of a snapshot that the request's snapshots
    /// lack.
    ///
    /// # Errors
    ///
    /// Fails if the remote cannot be reached or refuses.
    pub fn snapshot(&self, request: &FetchSnapshot) -> Result<Incoming<'_>, RemoteError> {
        Ok(match self {
            Self::Http { runtime, repo } => Incoming::new(Source::Http {
                runtime,
                incoming: runtime.block_on(repo.fetch_snapshot(request))?,
            }),
            Self::Local(service) => Incoming::local(service.snapshot(&Caller::Owner, request)?),
        })
    }

    /// Fetches the trees and blobs of a record's whole snapshot into memory, but
    /// for the content the remote withholds from the user.
    ///
    /// # Errors
    ///
    /// Fails like [`Remote::snapshot`], or if the remote stops sending or sends an
    /// invalid object.
    pub fn whole_snapshot(&self, record: RecordId) -> Result<Pack, RemoteError> {
        let incoming = self.snapshot(&FetchSnapshot::whole(record))?;
        Pack::decode(incoming).map_err(|error| match error {
            PackError::Read(error) => error
                .downcast()
                .unwrap_or_else(|error| RemoteError::Pack(PackError::Read(error))),
            error => RemoteError::Pack(error),
        })
    }

    /// Fetches the files of an acceptance of `target`, by default its tip, as
    /// [`origin_client::Repo::export`] does.
    ///
    /// # Errors
    ///
    /// Fails like [`origin_client::Repo::export`].
    pub fn export(
        &self,
        target: &TargetName,
        acceptance: Option<AcceptanceId>,
    ) -> Result<Export, RemoteError> {
        let id = match acceptance {
            Some(id) => id,
            None => TargetInfo::tip(&self.targets()?, target)
                .ok_or_else(|| origin_client::Error::UnknownTarget(target.clone()))?,
        };
        let ids = vec![id.into()];
        let record = self.records(&FetchRecords { ids })?.pack;
        let acceptance = Export::acceptance(id, &record)?;
        if !self.landed(target, id, acceptance.body().seq)? {
            let target = target.clone();
            return Err(origin_client::Error::NotLanded { id, target }.into());
        }
        let contents = self.whole_snapshot(RecordId::Acceptance(id))?;
        let rights = self.whoami()?;
        Ok(Export::new(id, acceptance, contents, &rights)?)
    }

    /// Pins HTTP requests to `id` or checks the open local store against it.
    ///
    /// # Errors
    ///
    /// Fails if a local remote cannot verify the expected ID.
    pub fn pinned(self, id: AcceptanceId) -> Result<Self, RemoteError> {
        Ok(match self {
            Self::Http { runtime, repo } => Self::Http {
                runtime,
                repo: repo.pinned(id),
            },
            Self::Local(ref service) => {
                Unverified::check_identity(id, service.repository_id()?)?;
                self
            }
        })
    }

    /// Opens the remote at `url` for the user of `config`: over HTTP, with their
    /// token for its server if they have one, or in-process as their node.
    ///
    /// # Errors
    ///
    /// Fails like [`Remote::open`].
    pub fn open_for(url: &RemoteUrl, config: &UserConfig) -> Result<Self, RemoteError> {
        Self::open(url, Node::of(config), url.token(config))
    }

    /// Opens the remote at `url`: an HTTPS or HTTP repository URL, called
    /// with `token` if there is one, or the path of a
    /// repository, which `node` serves in-process, to its owner.
    ///
    /// # Errors
    ///
    /// Fails if the SDK or its runtime cannot start, or the local repository
    /// cannot be opened.
    pub fn open(url: &RemoteUrl, node: Node, token: Option<String>) -> Result<Self, RemoteError> {
        match url {
            RemoteUrl::Http { base, repo } => {
                let client = Client::new(base)?;
                let client = match token {
                    Some(token) => client.with_token(token),
                    None => client,
                };
                Ok(Self::Http {
                    runtime: tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(RemoteError::Runtime)?,
                    repo: client.repo(repo.clone()),
                })
            }
            RemoteUrl::Path(path) => {
                let meta = path.join(Workspace::META_DIR);
                let root = if meta.is_dir() { meta } else { path.clone() };
                let service = OriginService::open(root, node)
                    .map_err(|source| RemoteError::Open(Box::new(source)))?;
                Ok(Self::Local(Box::new(service)))
            }
        }
    }
}

/// Objects a remote is sending, as a [`Pack`]. Reading fails with a
/// [`RemoteError`] if the remote does.
#[derive(Debug)]
pub struct Incoming<'r> {
    source: Source<'r>,
    /// The chunk being read.
    chunk: io::Cursor<Vec<u8>>,
}

#[derive(Debug)]
enum Source<'r> {
    Http {
        runtime: &'r tokio::runtime::Runtime,
        incoming: origin_client::Incoming,
    },
    Local(Box<Outgoing>),
}

impl<'r> Incoming<'r> {
    fn new(source: Source<'r>) -> Self {
        Self {
            source,
            chunk: io::Cursor::default(),
        }
    }

    /// Receives `outgoing` in-process.
    fn local(outgoing: Outgoing) -> Self {
        Self::new(Source::Local(Box::new(outgoing)))
    }
}

impl Source<'_> {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, RemoteError> {
        Ok(match self {
            Self::Http { runtime, incoming } => runtime.block_on(incoming.chunk())?,
            Self::Local(outgoing) => outgoing.next_chunk().map_err(ServiceError::from)?,
        })
    }
}

impl Read for Incoming<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.chunk.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            match self.source.next_chunk().map_err(io::Error::other)? {
                Some(chunk) => self.chunk = io::Cursor::new(chunk),
                None => return Ok(0),
            }
        }
    }
}

/// Where a remote is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteUrl {
    /// A repository on a server.
    Http {
        /// The server URL, including any path prefix before the repository.
        base: String,
        /// The repository.
        repo: RepoName,
    },
    /// A repository on a local path, given as an absolute path.
    Path(PathBuf),
}

impl RemoteUrl {
    /// Returns the token the user of `config` sends this remote, if any. A local
    /// path gets none: it serves the user as its owner.
    #[must_use]
    pub fn token(&self, config: &UserConfig) -> Option<String> {
        match self {
            Self::Http { base, .. } => config.tokens().get(base),
            Self::Path(_) => None,
        }
    }

    /// Parses an HTTPS or HTTP repository URL or makes a local path absolute.
    ///
    /// # Errors
    ///
    /// Fails if the repository URL is invalid or the path cannot be made absolute.
    pub fn parse(url: &str) -> Result<Self, RemoteError> {
        if let Some((scheme, _)) = url.split_once("://")
            && !scheme.contains('/')
        {
            let (base, repo) = origin_client::Repo::split_url(url)?;
            return Ok(Self::Http {
                base: base.to_owned(),
                repo,
            });
        }
        let path = path::absolute(Path::new(url)).map_err(|source| RemoteError::Unresolvable {
            path: url.to_owned(),
            source,
        })?;
        Ok(Self::Path(path))
    }

    /// Returns the default clone directory name, the last component of the
    /// repository name or local path, if present.
    #[must_use]
    pub fn name(&self) -> Option<String> {
        match self {
            Self::Http { repo, .. } => Some(repo.leaf().to_owned()),
            Self::Path(path) => Some(path.file_name()?.to_string_lossy().into_owned()),
        }
    }
}

impl fmt::Display for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { base, repo } => {
                let prefixed = base
                    .split_once("://")
                    .is_some_and(|(_, host)| host.contains('/'));
                let separator = if prefixed && repo.as_str() == repo.leaf() {
                    "//"
                } else {
                    "/"
                };
                write!(f, "{base}{separator}{repo}")
            }
            Self::Path(path) => write!(f, "{}", path.display()),
        }
    }
}

/// A failure to talk to a remote.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// The repository identity is missing, invalid or different.
    #[error(transparent)]
    Identity(#[from] Unverified),
    /// The remote path can't be made absolute.
    #[error("cannot resolve the remote path `{path}`")]
    Unresolvable {
        /// The path.
        path: String,
        /// Why it can't.
        source: std::io::Error,
    },
    /// The runtime for HTTP requests cannot be started.
    #[error("cannot start the runtime for HTTP requests")]
    Runtime(#[source] std::io::Error),
    /// A local path holds no repository to serve.
    #[error("cannot open the remote repository")]
    Open(#[source] Box<ServiceError>),
    /// The server cannot be reached, or refused the call.
    #[error(transparent)]
    Http(#[from] origin_client::Error),
    /// The repository on a local path refused the call.
    #[error(transparent)]
    Local(#[from] ServiceError),
    /// The remote sent invalid objects.
    #[error("the remote sent invalid objects")]
    Pack(#[source] PackError),
}

impl RemoteError {
    /// Returns whether the remote is unreachable for now, or failed on its side, as
    /// a server does while it restarts: asking again later may work.
    #[must_use]
    pub fn is_unreachable(&self) -> bool {
        match self {
            Self::Http(origin_client::Error::Transport(_)) => true,
            Self::Http(origin_client::Error::Api(error)) => error.code == ErrorCode::Unavailable,
            Self::Http(origin_client::Error::Status(status)) => *status >= 500,
            _ => false,
        }
    }

    /// Returns the kind of refusal, if the remote refused.
    #[must_use]
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Http(origin_client::Error::Api(error)) => Some(error.code),
            Self::Local(error) => Some(error.code()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        for (base, name, url) in [
            (
                "http://localhost:7878",
                "demo",
                "http://localhost:7878/demo",
            ),
            (
                "http://localhost:7878",
                "team/demo",
                "http://localhost:7878/team/demo",
            ),
            ("https://host/proxy", "demo", "https://host/proxy//demo"),
        ] {
            let remote = RemoteUrl::parse(&format!("{url}/")).expect("the text parses");
            assert_eq!(
                remote,
                RemoteUrl::Http {
                    base: base.to_owned(),
                    repo: RepoName::new(name).expect("the name is valid"),
                }
            );
            assert_eq!(remote.to_string(), url);
            assert_eq!(remote.name().as_deref(), Some("demo"));
        }
        for invalid in [
            "http://localhost",
            "https://localhost//",
            "http://localhost/team/.hidden",
            "https://localhost//demo",
            "https://localhost/proxy///demo",
            "https://localhost//team/demo",
            "https:///team/demo",
            "https://:443/team/demo",
            "https://user@localhost/team/demo",
            "https://localhost#fragment/team/demo",
            "https://localhost?query/team/demo",
            "ssh://localhost/team/demo",
        ] {
            assert!(RemoteUrl::parse(invalid).is_err(), "{invalid}");
        }
        let RemoteUrl::Path(path) = RemoteUrl::parse("server/demo").expect("the text parses")
        else {
            panic!("expected a path");
        };
        assert!(path.is_absolute() && path.ends_with("server/demo"));
    }

    #[test]
    fn a_server_prefix_is_part_of_the_base_url_only_with_a_scheme() {
        let url = "sourceorigin.dev/proxy/sourceorigin-dev/sourceorigin";
        assert!(matches!(
            RemoteUrl::parse(url),
            Ok(RemoteUrl::Path(path)) if path.is_absolute() && path.ends_with(url)
        ));
        let http = RemoteUrl::parse(&format!("https://{url}"));
        assert!(matches!(
            &http,
            Ok(RemoteUrl::Http { base, repo })
                if base == "https://sourceorigin.dev/proxy" && repo.as_str() == "sourceorigin-dev/sourceorigin"
        ));
        assert_eq!(
            http.map(|http| http.to_string()).ok(),
            Some(format!("https://{url}"))
        );
    }
}
