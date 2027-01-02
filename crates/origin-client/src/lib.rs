//! The origin SDK: a typed client for origin servers.
//!
//! ```no_run
//! use origin_client::Client;
//! use origin_shared::api::RepoName;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let client = Client::new("https://origin.example.com")?.with_token("a long random secret");
//! let repo = client.repo(RepoName::new("team/demo")?);
//! for target in repo.targets().await? {
//!     println!("{} is at #{}", target.name, target.head.seq);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! A build system exports the files a target accepted into a directory,
//! without a working copy or history. The acceptance's id, which it records,
//! exports the same files again however far the target moved:
//!
//! ```no_run
//! # use std::path::Path;
//! # use origin_client::Repo;
//! # use origin_shared::{AcceptanceId, TargetName};
//! # async fn example(repo: Repo, repository: AcceptanceId) -> Result<(), Box<dyn std::error::Error>> {
//! let repo = repo.pinned(repository);
//! let export = repo.export(&TargetName::MAIN, None).await?;
//! let built = export.id;
//! tokio::task::spawn_blocking(move || export.write_to(Path::new("/builds/1/src"))).await??;
//!
//! let again = repo.export(&TargetName::MAIN, Some(built)).await?;
//! # Ok(())
//! # }
//! ```
//!
//! Requests and responses use the same `origin-shared` types as the server.
//! The server also describes its API in `docs/openapi.json`, for other
//! languages.

mod snapshot;

use std::future::{self, Ready};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::{fmt, io};

use bytes::Bytes;
use http_body::{Frame, SizeHint};

use origin_shared::access::Rights;
use origin_shared::api::{
    Annotation, ApiError, BrowseQuery, EventsQuery, FetchRecords, FetchSnapshot, InvalidRepoUrl,
    Inventory, InventoryRequest, IssuedToken, LandRequest, Landings, Listing, LogEntry, LogQuery,
    MORE, NewTarget, PromoteRequest, PutQuery, RepoName, RepoSummary, Revisions, StatementsQuery,
    Stored, TargetInfo, TokenRequest,
};
use origin_shared::event::Page;
use origin_shared::landing::Pending;
use origin_shared::object::DecodeError;
use origin_shared::pack::{Pack, PackError, Part};
use origin_shared::{AcceptanceId, ChangeId, Head, RecordId, TargetName};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;

pub use snapshot::{Export, Snapshot, SnapshotError};

/// Defines endpoints as methods. Each method sends one request and reads the
/// response with a [`Response`] method. The request is built from an HTTP
/// method, a path relative to the owner's URL, which can name the arguments
/// as `format!` does, and the [`RequestBuilder`] methods (`query`, `json` or
/// `body`) to apply.
macro_rules! endpoints {
    ($(
        impl $owner:ident {$(
            $(#[doc = $doc:literal])*
            fn $name:ident($($arg:ident: $type:ty),*) -> $output:ty =
                $method:ident $path:literal $(, $send:ident($body:expr))* => $read:ident;
        )*}
    )*) => {$(
        impl $owner {$(
            $(#[doc = $doc])*
            ///
            /// # Errors
            ///
            /// Fails if the server cannot be reached or refuses the request.
            pub async fn $name(&self, $($arg: $type),*) -> Result<$output, Error> {
                let request = self.request(Method::$method, &format!($path))$(.$send($body))*;
                Response::send(request).await?.$read().await
            }
        )*}
    )*};
}

endpoints! {
    impl Client {
        /// Lists the repositories on the server.
        fn repos() -> Vec<RepoSummary> = GET "repos" => json;
        /// Returns the server's OpenAPI document.
        fn openapi() -> serde_json::Value = GET "openapi.json" => json;
    }

    impl Repo {
        /// Returns the ID of the repository's first signed policy acceptance.
        fn identity() -> AcceptanceId = GET "identity" => json;
        /// Fetches the records the caller may see by id, in the order requested.
        /// Each record is followed by its attachment if the server has it: a
        /// revision's description or a statement's payload. A part that stops short
        /// holds the records up to the last one it includes.
        fn fetch_records(request: &FetchRecords) -> Part =
            POST "records/fetch", json(request) => part;
        /// Fetches the trees and blobs of a record's snapshot, each tree after what
        /// it holds, skipping those that one of the request's `have` snapshots holds
        /// at the same path, and withholding content the caller may not read.
        fn fetch_snapshot(request: &FetchSnapshot) -> Incoming =
            POST "snapshots/fetch", json(request) => incoming;
        /// Stores a batch of objects: snapshots, revisions and statements. Each
        /// object may only depend on objects in the batch or in the repository, and a
        /// tree only on objects that come before it.
        fn put_records(pack: &Pack) -> Stored = PUT "records", body(pack.encode()?) => json;
        /// Stores a batch of objects like `put_records`, but only if each change the
        /// query names still has the heads the query expects once its revisions are
        /// published. This is a compare-and-swap: a mismatch is refused with a
        /// conflict.
        fn push_records(pack: Outgoing, query: &PutQuery) -> Stored =
            PUT "records", query(query), body(reqwest::Body::wrap(pack)) => json;
        /// Returns the statements about a record, in the order the repository
        /// received them.
        fn statements(query: &StatementsQuery) -> Vec<Annotation> =
            GET "statements", query(query) => json;
        /// Promotes results to a record from the records with the same input
        /// digest, as statements the server issues. Returns those statements, and
        /// retries the landings waiting for them.
        fn promote(request: &PromoteRequest) -> Vec<Annotation> =
            POST "promote", json(request) => json;
        /// Returns what the server holds of some changes: the ids of their
        /// revisions, heads and statements.
        fn inventory(request: &InventoryRequest) -> Vec<Inventory> =
            POST "changes/inventory", json(request) => json;
        /// Returns the revisions of a change, and its heads.
        fn revisions(change: ChangeId) -> Revisions = GET "changes/{change}/revisions" => json;
        /// Lists every target, with its tip, authority and requirements.
        fn targets() -> Vec<TargetInfo> = GET "targets" => json;
        /// Creates a target at the tip of another one. The server orders it.
        fn create_target(request: &NewTarget) -> Head = POST "targets", json(request) => json;
        /// Returns the acceptances of a target, oldest first.
        fn log(query: &LogQuery) -> Vec<LogEntry> = GET "log", query(query) => json;
        /// Submits a change, or a target's tip, to a target's landing queue, which
        /// the server runs.
        fn land(request: &LandRequest) -> Landings = POST "land", json(request) => json;
        /// Lists the landings that are waiting, and why.
        fn landings() -> Vec<Pending> = GET "landings" => json;
        /// Returns the events after a cursor, waiting up to the query's `wait` for
        /// some. Pass the page's `next` as the cursor of the next query.
        fn events(query: &EventsQuery) -> Page = GET "events", query(query) => json;
        /// Returns who the server thinks the caller is, and what they may do.
        fn whoami() -> Rights = GET "whoami" => json;
        /// Issues a token that acts for the caller, with a narrower scope.
        fn issue_token(request: &TokenRequest) -> IssuedToken =
            POST "tokens", json(request) => json;
        /// Lists a directory of a target's tip, or of a revision's or an
        /// acceptance's snapshot.
        fn tree(query: &BrowseQuery) -> Listing = GET "tree", query(query) => json;
        /// Reads a file of a snapshot, found the way `tree` finds a directory.
        fn file(query: &BrowseQuery) -> Vec<u8> = GET "file", query(query) => bytes;
    }
}

/// A client for an origin server. Cloning it is cheap, and clones share
/// their connections.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// The API's base URL, ending with `/`.
    api: String,
    /// The bearer token sent with every request, if any.
    token: Option<String>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("api", &self.api)
            .field("authenticated", &self.token.is_some())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Creates a client for an HTTPS or HTTP server, such as
    /// `https://origin.example.com`. Requests never follow redirects.
    ///
    /// # Errors
    ///
    /// Fails if the server URL is invalid or the client cannot initialize.
    pub fn new(url: &str) -> Result<Self, Error> {
        let server = Self::server_url(url)?;
        let mut http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if server.scheme() == "http" {
            http = http.tls_certs_only([]);
        }
        Ok(Self {
            http: http
                .build()
                .map_err(|error| Error::Init(TransportError(error)))?,
            api: format!("{}/api/v1/", url.trim_end_matches('/')),
            token: None,
        })
    }

    /// Parses an HTTP or HTTPS base URL without credentials, query or fragment.
    fn server_url(url: &str) -> Result<url::Url, Error> {
        let parsed = url::Url::parse(url)?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return Err(Error::InvalidUrl("expected HTTP or HTTPS"));
        }
        let authority = url
            .split_once("://")
            .and_then(|(_, server)| server.split('/').next())
            .unwrap_or_default();
        if authority.is_empty()
            || authority.ends_with(':')
            || url.contains('\\')
            || url.chars().any(char::is_control)
        {
            return Err(Error::InvalidUrl("expected scheme://host[:port]"));
        }
        if authority.contains('@') {
            return Err(Error::InvalidUrl("keep credentials out of the remote URL"));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(Error::InvalidUrl("remove the query or fragment"));
        }
        Ok(parsed)
    }

    /// Returns the client with every request authenticated by `token`: a static
    /// token from the server's configuration, or one the server issued. Without
    /// a token, the server treats requests as anonymous, which may only read.
    #[must_use]
    pub fn with_token(self, token: impl Into<String>) -> Self {
        Self {
            token: Some(token.into()),
            ..self
        }
    }

    /// Returns a handle on a repository on the server. Sends no request.
    #[must_use]
    pub fn repo(&self, name: RepoName) -> Repo {
        Repo {
            client: self.clone(),
            expected: None,
            name,
        }
    }

    /// Starts a request to `path`, relative to the API's base URL.
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let request = self.http.request(method, format!("{}{path}", self.api));
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }
}

/// A repository on a server.
#[derive(Clone, Debug)]
pub struct Repo {
    client: Client,
    expected: Option<AcceptanceId>,
    name: RepoName,
}

impl Repo {
    /// Splits a repository URL into its server URL and repository name.
    /// A single path segment is a bare name. Otherwise the final two segments
    /// are the name, unless `//` separates a server prefix from a bare name.
    /// The server URL keeps any explicit port and prefix and omits trailing slashes.
    ///
    /// # Errors
    ///
    /// Fails if the server URL or repository name is invalid.
    pub fn split_url(url: &str) -> Result<(&str, RepoName), Error> {
        Client::server_url(url)?;
        Ok(RepoName::split_url(url)?)
    }

    /// Requires every request on this handle to match the given repository ID.
    #[must_use]
    pub fn pinned(mut self, identity: AcceptanceId) -> Self {
        self.expected = Some(identity);
        self
    }

    /// Fetches the files of `acceptance`, which must be one of `target`'s, or of
    /// the target's tip if it is `None`. Needs only read access. Checks every
    /// object against its id, but doesn't verify the acceptance's signature.
    ///
    /// # Errors
    ///
    /// Fails if the repository has no such target or acceptance, the acceptance
    /// isn't in the target's log, the caller may not read every file, or the
    /// server cannot be reached, refuses a request or sends invalid objects.
    pub async fn export(
        &self,
        target: &TargetName,
        acceptance: Option<AcceptanceId>,
    ) -> Result<Export, Error> {
        let id = match acceptance {
            Some(id) => id,
            None => TargetInfo::tip(&self.targets().await?, target)
                .ok_or_else(|| Error::UnknownTarget(target.clone()))?,
        };
        let ids = vec![id.into()];
        let record = self.fetch_records(&FetchRecords { ids }).await?.pack;
        let acceptance = Export::acceptance(id, &record)?;
        let query = LogQuery::at(target.clone(), acceptance.body().seq);
        if self.log(&query).await?.first().map(|entry| entry.id) != Some(id) {
            let target = target.clone();
            return Err(Error::NotLanded { id, target });
        }
        let request = FetchSnapshot::whole(RecordId::Acceptance(id));
        let contents = self.fetch_snapshot(&request).await?.pack().await?;
        Export::new(id, acceptance, contents, &self.whoami().await?)
    }

    /// The repository's name.
    #[must_use]
    pub fn name(&self) -> &RepoName {
        &self.name
    }

    /// Starts a request to `path`, relative to the repository's URL.
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let path = match self.expected {
            Some(id) => format!("repos/{}@{id}/{path}", self.name),
            None => format!("repos/{}/{path}", self.name),
        };
        self.client.request(method, &path)
    }
}

/// A successful response, read in the form its endpoint returns.
struct Response(reqwest::Response);

impl Response {
    /// Sends a request, and turns error statuses into errors.
    async fn send(request: RequestBuilder) -> Result<Self, Error> {
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(Self(response));
        }
        if status.is_redirection() && response.headers().contains_key(reqwest::header::LOCATION) {
            return Err(Error::Redirect(status.as_u16()));
        }
        Err(match response.json().await {
            Ok(error) => Error::Api(error),
            Err(_) => Error::Status(status.as_u16()),
        })
    }

    async fn json<T: DeserializeOwned>(self) -> Result<T, Error> {
        Ok(self.0.json().await?)
    }

    async fn part(self) -> Result<Part, Error> {
        let more = self.0.headers().contains_key(MORE);
        let pack = Pack::decode(&self.0.bytes().await?[..])?;
        Ok(Part { pack, more })
    }

    fn incoming(self) -> Ready<Result<Incoming, Error>> {
        future::ready(Ok(Incoming(self.0)))
    }

    async fn bytes(self) -> Result<Vec<u8>, Error> {
        Ok(self.0.bytes().await?.to_vec())
    }
}

/// Objects to send, as a [`Pack`] read a chunk at a time.
pub struct Outgoing {
    /// How many bytes are left.
    len: u64,
    chunks: Box<dyn Iterator<Item = io::Result<Vec<u8>>> + Send + Sync>,
}

impl Outgoing {
    /// Sends the pack that `chunks` make up, which has `len` bytes. Each chunk is
    /// read when the connection has room for it, on the thread polling the request.
    pub fn new(
        len: u64,
        chunks: impl Iterator<Item = io::Result<Vec<u8>>> + Send + Sync + 'static,
    ) -> Self {
        let chunks = Box::new(chunks);
        Self { len, chunks }
    }
}

impl http_body::Body for Outgoing {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let chunk = self.chunks.next().map(|chunk| {
            let chunk = Bytes::from(chunk?);
            self.len = self.len.saturating_sub(chunk.len() as u64);
            Ok(Frame::data(chunk))
        });
        Poll::Ready(chunk)
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.len)
    }
}

impl fmt::Debug for Outgoing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outgoing")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// Objects the server is sending, as a [`Pack`].
#[derive(Debug)]
pub struct Incoming(reqwest::Response);

impl Incoming {
    /// Waits for the next bytes of the pack. Returns `None` at its end.
    ///
    /// # Errors
    ///
    /// Fails if the connection does.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.0.chunk().await?.map(Into::into))
    }

    /// Reads the whole pack into memory, and checks each object against its id.
    ///
    /// # Errors
    ///
    /// Fails if the connection does, or the pack is invalid.
    pub async fn pack(self) -> Result<Pack, Error> {
        Ok(Pack::decode(&self.0.bytes().await?[..])?)
    }
}

/// A failed request.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The URL could not be parsed.
    #[error("invalid remote URL")]
    Parse(#[from] url::ParseError),
    /// The URL cannot be used as a remote.
    #[error("invalid remote URL: {0}")]
    InvalidUrl(&'static str),
    /// The URL names an invalid repository.
    #[error("invalid remote URL")]
    RepoUrl(#[from] InvalidRepoUrl),
    /// The HTTP client or TLS verifier could not be initialized.
    #[error("cannot initialize the HTTP client")]
    Init(#[source] TransportError),
    /// The server refused the request, and said why.
    #[error("the server refused")]
    Api(#[source] ApiError),
    /// The server redirected the request to another URL.
    #[error("the server returned a redirect ({0}). Use the final remote URL directly")]
    Redirect(u16),
    /// The server answered with an error status, without saying why.
    #[error("the server answered with status {0}")]
    Status(u16),
    /// The server could not be reached, or its response could not be read.
    #[error("cannot reach the server")]
    Transport(#[source] TransportError),
    /// The server sent invalid objects.
    #[error("the server sent invalid objects")]
    Pack(#[from] PackError),
    /// The caller may not read the whole snapshot, or it is malformed.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// The repository has no such target.
    #[error("the remote has no target `{0}`")]
    UnknownTarget(TargetName),
    /// The server didn't send the acceptance asked for.
    #[error("the remote sent no acceptance {0}")]
    UnknownAcceptance(AcceptanceId),
    /// The id names a record that isn't an acceptance, or a malformed one.
    #[error("{id} is not an acceptance")]
    NotAnAcceptance {
        /// The record's id.
        id: AcceptanceId,
        /// Why it doesn't decode.
        source: DecodeError,
    },
    /// The acceptance isn't in the log of the target asked for: it is another
    /// target's, or never landed.
    #[error("acceptance {id} is not on `{target}`")]
    NotLanded {
        /// The acceptance.
        id: AcceptanceId,
        /// The target asked for.
        target: TargetName,
    },
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport(TransportError(error))
    }
}

/// Why the client could not start, reach the server or read its response.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct TransportError(reqwest::Error);
