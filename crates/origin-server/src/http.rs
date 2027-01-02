//! The HTTP API: routes that translate requests into [`OriginService`](origin_repo::service::OriginService) calls on
//! the repository they name. `utoipa` documents every route and generates the
//! OpenAPI document; `origin-client` is the Rust SDK for it.
//!
//! Callers authenticate with `Authorization: Bearer <token>` (see
//! [`Credentials`](crate::auth::Credentials)); without it, they are anonymous.

use std::fs::File;
use std::future;
use std::io::{self, BufReader, Read, Seek, Write};
use std::mem;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::BoxError;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body::Frame;
use origin_repo::ErrorChain;
use origin_repo::store::{Outgoing, StoreError};
use origin_shared::Head;
use origin_shared::access::{InvalidToken, Level, PathAccess, Rights};
use origin_shared::api::{
    Annotation, ApiError, BrowseQuery, ErrorCode, EventsQuery, FetchRecords, FetchSnapshot,
    Inventory, InventoryRequest, IssuedToken, LandRequest, Landings, Listing, LogEntry, LogQuery,
    MORE, NewTarget, PromoteRequest, PutQuery, RepoName, RepoSummary, Revisions, StatementsQuery,
    Stored, TargetInfo, TokenRequest,
};
use origin_shared::event::Page;
use origin_shared::landing::Pending;
use origin_shared::pack::{Pack, Part};
use origin_shared::{AcceptanceId, ChangeId};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use utoipa::openapi::path::Parameter;
use utoipa::openapi::{Content, Ref};
use utoipa::{OpenApi, PartialSchema};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};
use utoipa_axum::routes;

use crate::HostError;
use crate::auth::AuthError;
use crate::server::{RepoState, Repositories, Repository};
use origin_repo::policy::Unverified;
use origin_repo::service::{Caller, ServiceError};

#[derive(OpenApi)]
#[openapi(info(
    title = "origin API",
    version = "v1",
    description = "The repositories an origin server hosts: their records, targets, landing \
                   queues and events. Append @<first policy acceptance ID> to the repo path parameter \
                   to require that identity. A mismatch returns 409 before the operation runs.",
    license(name = "Apache-2.0")
))]
struct ApiDoc;

type Repos = State<Arc<Repositories>>;

/// The HTTP API.
pub struct Api;

impl Api {
    /// The largest JSON body accepted. [`Pack::PUSH_LIMIT`] bounds a pack.
    const MAX_JSON: usize = 1 << 30;

    /// Returns both address forms with the same handlers. Namespaced routes
    /// append `_namespaced` to the original OpenAPI operation IDs.
    fn repo_routes(
        mut routes: UtoipaMethodRouter<Arc<Repositories>>,
    ) -> UtoipaMethodRouter<Arc<Repositories>> {
        let paths = &mut routes.1.paths;
        for item in paths.values_mut() {
            for op in [&mut item.get, &mut item.put, &mut item.post]
                .into_iter()
                .flatten()
            {
                for (status, reason) in [
                    ("400", "Invalid repository identity"),
                    ("409", "Repository identity mismatch"),
                ] {
                    op.responses
                        .responses
                        .entry(status.into())
                        .and_modify(|response| {
                            if let utoipa::openapi::RefOr::T(response) = response {
                                response.description.push_str(". ");
                                response.description.push_str(reason);
                            }
                        })
                        .or_insert_with(|| {
                            let mut error = utoipa::openapi::Response::new(reason);
                            error.content.insert(
                                "application/json".into(),
                                Content::new(Some(Ref::from_schema_name("ApiError"))).into(),
                            );
                            error.into()
                        });
                }
            }
        }
        for (path, mut item) in paths.clone() {
            for op in [&mut item.get, &mut item.put, &mut item.post]
                .into_iter()
                .flatten()
            {
                let mut namespace = Parameter::new("namespace");
                namespace.schema = Some(String::schema());
                op.parameters
                    .get_or_insert_default()
                    .insert(0, namespace.into());
                if let Some(id) = &mut op.operation_id {
                    id.push_str("_namespaced");
                }
            }
            paths.insert(path.replace("{repo}", "{namespace}/{repo}"), item);
        }
        routes
    }

    fn documented() -> OpenApiRouter<Arc<Repositories>> {
        let mut router = OpenApiRouter::with_openapi(ApiDoc::openapi())
            .routes(routes!(list_repos))
            .routes(routes!(openapi_document));
        for routes in [
            routes!(identity),
            routes!(fetch_records),
            routes!(fetch_snapshot),
            routes!(put_records),
            routes!(inventory),
            routes!(statements),
            routes!(promote),
            routes!(revisions),
            routes!(targets, create_target),
            routes!(log),
            routes!(land),
            routes!(landings),
            routes!(events),
            routes!(whoami),
            routes!(issue_token),
            routes!(tree),
            routes!(file),
        ] {
            router = router.routes(Self::repo_routes(routes));
        }
        router
    }

    /// Returns the router serving `repositories`.
    pub fn router(repositories: Repositories) -> axum::Router {
        axum::Router::from(Self::documented().with_state(Arc::new(repositories)))
            .layer(DefaultBodyLimit::max(Self::MAX_JSON))
    }

    /// Returns the OpenAPI document, which `docs/openapi.json` keeps a copy of.
    #[must_use]
    pub fn openapi() -> utoipa::openapi::OpenApi {
        Self::documented().into_openapi()
    }
}

/// Identifies the caller of a request by its bearer token.
struct Authenticated(Caller);

impl FromRequestParts<Arc<Repositories>> for Authenticated {
    type Rejection = HttpError;

    async fn from_request_parts(
        parts: &mut Parts,
        repositories: &Arc<Repositories>,
    ) -> Result<Self, HttpError> {
        let authorization = parts
            .headers
            .get(header::AUTHORIZATION)
            .map(|value| value.to_str().map_err(|_| InvalidToken::Malformed))
            .transpose()
            .map_err(HttpError::Unauthorized)?;
        repositories
            .credentials
            .caller(authorization)
            .await
            .map(Self)
            .map_err(|error| match error {
                AuthError::Invalid(token) => HttpError::Unauthorized(token),
                AuthError::Unavailable(error) => HttpError::Unavailable(error),
            })
    }
}

/// Declares extractors with the same names as axum's, so `utoipa` documents
/// them the same way, but which reject a request with an [`ApiError`], like
/// every other failure, instead of axum's plain text.
macro_rules! extractors {
    ($(
        $(#[$doc:meta])*
        $name:ident: $trait:ident::$method:ident($input:ty)
            via $($axum:ident)::+ refusing with $rejection:ty;
    )*) => {$(
        $(#[$doc])*
        struct $name<T>(T);

        impl<S: Send + Sync, T> $trait<S> for $name<T>
        where
            $($axum)::+<T>: $trait<S, Rejection = $rejection>,
        {
            type Rejection = HttpError;

            async fn $method(input: $input, state: &S) -> Result<Self, HttpError> {
                let $($axum)::+(value) = <$($axum)::+<T>>::$method(input, state).await?;
                Ok(Self(value))
            }
        }

        impl From<$rejection> for HttpError {
            fn from(rejection: $rejection) -> Self {
                Self::Rejected(rejection.status(), rejection.body_text())
            }
        }
    )*};
}

extractors! {
    /// The request's path parameters.
    Path: FromRequestParts::from_request_parts(&mut Parts)
        via axum::extract::Path refusing with PathRejection;
    /// The request's query.
    Query: FromRequestParts::from_request_parts(&mut Parts)
        via axum::extract::Query refusing with QueryRejection;
    /// The request's JSON body; also a JSON response.
    Json: FromRequest::from_request(Request)
        via axum::Json refusing with JsonRejection;
}

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Write,
    IssueToken,
}

impl Repository {
    fn visible(&self, caller: &Caller) -> Result<bool, HostError> {
        Ok(self.state != RepoState::Suspended
            && self
                .service
                .sees_repository(caller)
                .map_err(HostError::new)?)
    }
}

/// A validated repository address and the caller making the request.
#[derive(Clone)]
struct RepoRequest {
    repositories: Arc<Repositories>,
    repo: RepoName,
    expected: Option<AcceptanceId>,
    caller: Caller,
}

impl FromRequestParts<Arc<Repositories>> for RepoRequest {
    type Rejection = HttpError;

    async fn from_request_parts(
        parts: &mut Parts,
        repositories: &Arc<Repositories>,
    ) -> Result<Self, HttpError> {
        #[derive(Deserialize)]
        struct Address {
            namespace: Option<String>,
            repo: String,
        }

        let Path(Address { namespace, repo }) =
            Path::from_request_parts(parts, repositories).await?;
        let (name, expected) = match repo.split_once('@') {
            Some((name, id)) => (
                name,
                Some(id.parse().map_err(|error| {
                    HttpError::Rejected(
                        StatusCode::BAD_REQUEST,
                        format!("invalid repository identity: {error}"),
                    )
                })?),
            ),
            None => (repo.as_str(), None),
        };
        let repo = RepoName::from_parts(namespace.as_deref(), name)
            .map_err(|error| HttpError::Rejected(StatusCode::BAD_REQUEST, error.to_string()))?;
        let Authenticated(caller) = Authenticated::from_request_parts(parts, repositories).await?;
        Ok(Self {
            expected,
            repositories: Arc::clone(repositories),
            repo,
            caller,
        })
    }
}

impl RepoRequest {
    /// Runs `call` on the blocking pool if the caller has the requested access.
    /// Returns an HTTP error if lookup fails, access is denied or the call fails.
    async fn call<T: Send + 'static, E: Into<HttpError>>(
        self,
        access: Access,
        call: impl FnOnce(&Repository, &Caller) -> Result<T, E> + Send + 'static,
    ) -> Result<T, HttpError> {
        let Self {
            expected,
            repositories,
            repo,
            caller,
        } = self;
        let Some(entry) = repositories
            .catalog
            .resolve(&repo, &caller)
            .await
            .map_err(HttpError::Unavailable)?
        else {
            return Err(ServiceError::UnknownRepository(repo).into());
        };
        tokio::task::spawn_blocking(move || {
            if !entry.visible(&caller).map_err(HttpError::Unavailable)? {
                return Err(ServiceError::UnknownRepository(repo).into());
            }
            if let Some(expected) = expected {
                Unverified::check_identity(expected, entry.identity)
                    .map_err(HttpError::Identity)?;
            }
            if !matches!(access, Access::Read) && entry.state == RepoState::ReadOnly {
                return Err(HttpError::Forbidden("repository is read-only"));
            }
            if matches!(access, Access::IssueToken) {
                let Some(key) = repositories.credentials.verification_key() else {
                    return Err(HttpError::Forbidden("node-signed tokens are disabled"));
                };
                if entry.service.token_public_key()? != key {
                    return Err(HttpError::Unavailable(HostError::new(
                        "token signing and verification keys differ",
                    )));
                }
            }
            call(&entry, &caller).map_err(Into::into)
        })
        .await
        .map_err(|error| HttpError::Panicked(error.to_string()))?
    }
}

/// A failed request, rendered as an [`ApiError`].
pub enum HttpError {
    /// The service refused or failed.
    Service(ServiceError),
    /// A request's body could not be kept.
    Body(io::Error),
    /// The caller's credentials are invalid.
    Unauthorized(InvalidToken),
    /// axum rejected the request's path, query or body, with this status. It is the
    /// client's error, unless a route doesn't match its handler.
    Rejected(StatusCode, String),
    /// The requested repository ID differs from the ID returned by the host.
    Identity(Unverified),
    /// The host has disabled the operation.
    Forbidden(&'static str),
    /// A hosting service is unavailable.
    Unavailable(HostError),
    /// The service panicked.
    Panicked(String),
}

impl From<ServiceError> for HttpError {
    fn from(error: ServiceError) -> Self {
        Self::Service(error)
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let (code, message) = match self {
            Self::Service(error) if error.code() == ErrorCode::Internal => {
                tracing::error!(error = %origin_repo::ErrorChain(&error), "request failed");
                (ErrorCode::Internal, "internal server error".to_owned())
            }
            Self::Service(error) => (error.code(), error.to_string()),
            Self::Body(error) => {
                tracing::error!(%error, "cannot keep the body of a request");
                (ErrorCode::Internal, "internal server error".to_owned())
            }
            Self::Identity(error) => (ErrorCode::Conflict, error.to_string()),
            Self::Forbidden(message) => (ErrorCode::Forbidden, message.to_owned()),
            Self::Unavailable(error) => {
                tracing::error!(error = %origin_repo::ErrorChain(&error), "host unavailable");
                (
                    ErrorCode::Unavailable,
                    "service temporarily unavailable".to_owned(),
                )
            }
            Self::Unauthorized(error) => (ErrorCode::Unauthorized, error.to_string()),
            Self::Rejected(status, message) if status.is_server_error() => {
                tracing::error!(%message, "request rejected");
                (ErrorCode::Internal, "internal server error".to_owned())
            }
            Self::Rejected(_, message) => (ErrorCode::BadRequest, message),
            Self::Panicked(message) => {
                tracing::error!(%message, "request panicked");
                (ErrorCode::Internal, "internal server error".to_owned())
            }
        };
        let status = match code {
            ErrorCode::BadRequest => StatusCode::BAD_REQUEST,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::Conflict => StatusCode::CONFLICT,
            ErrorCode::Expired => StatusCode::GONE,
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(ApiError { code, message })).into_response()
    }
}

/// Marks binary content (a pack) in the OpenAPI document, which `utoipa` would
/// otherwise describe as an array of numbers.
struct Binary;

impl utoipa::PartialSchema for Binary {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::Type::String)
            .content_media_type("application/octet-stream")
            .into()
    }
}

impl utoipa::ToSchema for Binary {}

/// Lists the repositories on the server that the caller sees.
#[utoipa::path(
    get,
    path = "/api/v1/repos",
    operation_id = "list_repos",
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The repositories, by name", body = Vec<RepoSummary>)
    )
)]
async fn list_repos(
    State(repositories): Repos,
    Authenticated(caller): Authenticated,
) -> Result<Json<Vec<RepoSummary>>, HttpError> {
    let entries = repositories
        .catalog
        .list(&caller)
        .await
        .map_err(HttpError::Unavailable)?;
    tokio::task::spawn_blocking(move || {
        let mut seen = Vec::new();
        for (name, entry) in entries {
            match entry.visible(&caller) {
                Ok(true) => seen.push(RepoSummary { name }),
                Ok(false) => {}
                Err(error) => tracing::error!(
                    %name, error = %origin_repo::ErrorChain(&error), "skipping unavailable repository"
                ),
            }
        }
        Ok(Json(seen))
    })
    .await
    .map_err(|error| HttpError::Panicked(error.to_string()))?
}

/// A request's body: in memory if it is small, or in an unnamed file of the
/// repository.
struct Upload {
    file: Option<File>,
    /// What comes after the content of `file`.
    rest: Vec<u8>,
}

impl Upload {
    /// How many bytes are kept in memory.
    const BUFFER: usize = 1 << 20;

    /// Waits for all of `body`, which `repo` is asked to take.
    async fn receive(mut body: Body, repo: &RepoRequest) -> Result<Self, HttpError> {
        let bad_request = |message| HttpError::Rejected(StatusCode::BAD_REQUEST, message);
        let mut upload = Self {
            file: None,
            rest: Vec::new(),
        };
        let mut len = 0;
        while let Some(frame) = future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            let frame = frame.map_err(|error| bad_request(error.to_string()))?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            len += data.len() as u64;
            if len > Pack::PUSH_LIMIT {
                return Err(bad_request(format!(
                    "the pack is larger than {} bytes",
                    Pack::PUSH_LIMIT
                )));
            }
            upload.rest.extend_from_slice(&data);
            if upload.rest.len() >= Self::BUFFER {
                upload = upload.write(repo).await?;
            }
        }
        Ok(upload)
    }

    /// Moves what is in memory to the file, and creates it first if there is none.
    async fn write(self, repo: &RepoRequest) -> Result<Self, HttpError> {
        let Self { file, mut rest } = self;
        let create = |entry: &Repository, _: &Caller| {
            tempfile::tempfile_in(entry.service.store().root()).map_err(HttpError::Body)
        };
        let mut file = match file {
            Some(file) => file,
            None => repo.clone().call(Access::Read, create).await?,
        };
        let written = tokio::task::spawn_blocking(move || {
            file.write_all(&rest)?;
            rest.clear();
            Ok(Self {
                file: Some(file),
                rest,
            })
        });
        written
            .await
            .map_err(|error| HttpError::Panicked(error.to_string()))?
            .map_err(HttpError::Body)
    }

    /// Reads the body from its start.
    fn read(self) -> io::Result<impl Read> {
        let start: Box<dyn Read> = match self.file {
            Some(mut file) => {
                file.rewind()?;
                Box::new(BufReader::new(file))
            }
            None => Box::new(io::empty()),
        };
        Ok(start.chain(io::Cursor::new(self.rest)))
    }
}

/// A chunk of a snapshot and what is left to send after it, or `None` at its end.
type NextChunk = Result<Option<(Vec<u8>, Outgoing)>, StoreError>;

/// The body of a response with a snapshot. Reads the objects on the blocking
/// thread pool, a chunk each time the client has room for more.
enum SnapshotBody {
    Idle(Outgoing),
    Reading(JoinHandle<NextChunk>),
    Finished,
}

impl http_body::Body for SnapshotBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let mut reading = match mem::replace(&mut *self, Self::Finished) {
            Self::Idle(mut outgoing) => tokio::task::spawn_blocking(move || {
                let chunk = outgoing.next_chunk()?;
                Ok(chunk.map(|chunk| (chunk, outgoing)))
            }),
            Self::Reading(reading) => reading,
            Self::Finished => return Poll::Ready(None),
        };
        let Poll::Ready(read) = Pin::new(&mut reading).poll(cx) else {
            *self = Self::Reading(reading);
            return Poll::Pending;
        };
        Poll::Ready(match read {
            Ok(Ok(None)) => None,
            Ok(Ok(Some((chunk, outgoing)))) => {
                *self = Self::Idle(outgoing);
                Some(Ok(Frame::data(chunk.into())))
            }
            Ok(Err(error)) => {
                tracing::error!(error = %ErrorChain(&error), "cannot send a snapshot");
                Some(Err(error.into()))
            }
            Err(error) => Some(Err(error.into())),
        })
    }
}

impl IntoResponse for SnapshotBody {
    fn into_response(self) -> Response {
        let content_type = [(header::CONTENT_TYPE, "application/octet-stream")];
        (content_type, Body::new(self)).into_response()
    }
}

/// One part of a fetch, as a response: its encoded pack, with the [`MORE`]
/// header if it stopped short. It is built inside the call, so the pack is
/// encoded on the blocking thread pool.
struct PackResponse {
    pack: Vec<u8>,
    more: bool,
}

impl TryFrom<Part> for PackResponse {
    type Error = ServiceError;

    fn try_from(Part { pack, more }: Part) -> Result<Self, ServiceError> {
        let pack = pack.encode()?;
        Ok(Self { pack, more })
    }
}

impl IntoResponse for PackResponse {
    fn into_response(self) -> Response {
        let Self { pack, more } = self;
        let mut response =
            ([(header::CONTENT_TYPE, "application/octet-stream")], pack).into_response();
        if more {
            response
                .headers_mut()
                .insert(MORE, header::HeaderValue::from_static("true"));
        }
        response
    }
}

/// Fetches records by id as a pack, each with the attachment it carries.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/records/fetch",
    operation_id = "fetch_records",
    params(("repo" = String, Path, description = "The repository")),
    request_body = FetchRecords,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The records, in the order asked, each followed by its description or payload if the repository has it, as a pack: each object a 32-byte id, a little-endian u64 length and, of that length, the object's encoding as one zstd frame that records its size. At most 64 MiB before compression, but for a record alone", content_type = "application/octet-stream", body = Binary, headers(("origin-more" = bool, description = "Present if the pack stopped short: ask again for the records after the last it holds"))),
        (status = 400, description = "An object is a blob, a tree or an attachment, which only leave by walking a snapshot or with the record carrying them", body = ApiError),
        (status = 404, description = "The repository or a record does not exist", body = ApiError)
    )
)]
async fn fetch_records(
    repo: RepoRequest,
    Json(request): Json<FetchRecords>,
) -> Result<PackResponse, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry
            .service
            .records(caller, &request.ids)
            .and_then(PackResponse::try_from)
    })
    .await
}

/// Fetches the objects of a snapshot that the caller lacks, as a pack. This is the only way trees and blobs leave a repository.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/snapshots/fetch",
    operation_id = "fetch_snapshot",
    params(("repo" = String, Path, description = "The repository")),
    request_body = FetchSnapshot,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The trees and blobs, each tree after what it holds, as a pack of any size: each object a 32-byte id, a little-endian u64 length and, of that length, the object's encoding as one zstd frame that records its size. The connection closes early if the server fails to read an object", content_type = "application/octet-stream", body = Binary),
        (status = 404, description = "The repository or the snapshot does not exist", body = ApiError)
    )
)]
async fn fetch_snapshot(
    repo: RepoRequest,
    Json(request): Json<FetchSnapshot>,
) -> Result<SnapshotBody, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry
            .service
            .snapshot(caller, &request)
            .map(SnapshotBody::Idle)
    })
    .await
}

/// Puts a batch of objects as a pack: snapshots, revisions and statements. Each
/// may only need objects that the batch or the repository has, of the right
/// kinds. What a tree needs must come before it. With `expect`, puts them only if the changes it names still have the
/// heads it gives when the records are published.
#[utoipa::path(
    put,
    path = "/api/v1/repos/{repo}/records",
    operation_id = "put_records",
    params(("repo" = String, Path, description = "The repository"), PutQuery),
    request_body(content = Binary, content_type = "application/octet-stream", description = "The objects, as a pack of at most 1 GiB: each object a 32-byte id, a little-endian u64 length and, of that length, the object's encoding as one zstd frame that records its size"),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The objects are durable", body = Stored),
        (status = 400, description = "The pack is invalid, holds an acceptance, or needs objects the repository doesn't have, or has as another kind", body = ApiError),
        (status = 403, description = "The repository is read-only or the caller cannot write these records", body = ApiError),
        (status = 404, description = "The repository does not exist", body = ApiError),
        (status = 409, description = "A change of `expect` has other heads now", body = ApiError)
    )
)]
async fn put_records(
    repo: RepoRequest,
    Query(query): Query<PutQuery>,
    body: Body,
) -> Result<Json<Stored>, HttpError> {
    let upload = Upload::receive(body, &repo).await?;
    repo.call(Access::Write, move |entry, caller| {
        let pack = upload.read().map_err(HttpError::Body)?;
        Ok::<_, HttpError>(entry.service.push(caller, pack, &query.expect.0)?)
    })
    .await
    .map(Json)
}

/// Lists what the repository holds of some changes: their revisions,
/// heads and statements, by id.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/changes/inventory",
    operation_id = "inventory",
    params(("repo" = String, Path, description = "The repository")),
    request_body = InventoryRequest,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "An inventory for each change, in the order asked: empty for a change the repository never heard of", body = Vec<Inventory>),
        (status = 404, description = "The repository does not exist", body = ApiError)
    )
)]
async fn inventory(
    repo: RepoRequest,
    Json(request): Json<InventoryRequest>,
) -> Result<Json<Vec<Inventory>>, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry.service.inventory(caller, &request)
    })
    .await
    .map(Json)
}

/// Lists the statements about a record, in the order the repository
/// received them.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/statements",
    operation_id = "statements",
    params(("repo" = String, Path, description = "The repository"), StatementsQuery),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The statements", body = Vec<Annotation>),
        (status = 404, description = "The repository does not exist", body = ApiError)
    )
)]
async fn statements(
    repo: RepoRequest,
    Query(query): Query<StatementsQuery>,
) -> Result<Json<Vec<Annotation>>, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry.service.statements(caller, query.subject)
    })
    .await
    .map(Json)
}

/// Promotes results to a record from the records on the same target with the
/// same input digest, as statements this server issues, and retries the
/// landings waiting for them.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/promote",
    operation_id = "promote",
    params(("repo" = String, Path, description = "The repository")),
    request_body = PromoteRequest,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The statements promoted: none if nothing matched", body = Vec<Annotation>),
        (status = 403, description = "The repository is read-only or the caller isn't signed in", body = ApiError),
        (status = 404, description = "The repository or the record does not exist", body = ApiError)
    )
)]
async fn promote(
    repo: RepoRequest,
    Json(request): Json<PromoteRequest>,
) -> Result<Json<Vec<Annotation>>, HttpError> {
    repo.call(Access::Write, move |entry, caller| {
        entry.service.promote(caller, request.subject)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
struct ChangePath {
    change: ChangeId,
}

/// Lists the revisions of a change, and its heads.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/changes/{change}/revisions",
    operation_id = "revisions",
    params(
        ("repo" = String, Path, description = "The repository"),
        ("change" = String, Path, description = "The change's id")
    ),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The revisions, in the order the repository received them", body = Revisions),
        (status = 404, description = "The repository or the change does not exist", body = ApiError)
    )
)]
async fn revisions(
    repo: RepoRequest,
    Path(ChangePath { change }): Path<ChangePath>,
) -> Result<Json<Revisions>, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry.service.revisions(caller, change)
    })
    .await
    .map(Json)
}

/// Returns the ID of the first signed policy acceptance, even for a shallow store.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/identity",
    operation_id = "identity",
    params(("repo" = String, Path, description = "The repository")),
    responses(
        (status = 200, description = "The repository identity", body = AcceptanceId),
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 404, description = "The repository does not exist", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError)
    )
)]
async fn identity(repo: RepoRequest) -> Result<Json<AcceptanceId>, HttpError> {
    repo.call(Access::Read, |entry, _| Ok::<_, HttpError>(entry.identity))
        .await
        .map(Json)
}

/// Lists the targets, with their tips, authorities and requirements.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/targets",
    operation_id = "targets",
    params(("repo" = String, Path, description = "The repository")),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The targets, by name", body = Vec<TargetInfo>),
        (status = 404, description = "The repository does not exist", body = ApiError)
    )
)]
async fn targets(repo: RepoRequest) -> Result<Json<Vec<TargetInfo>>, HttpError> {
    repo.call(Access::Read, |entry, caller| entry.service.targets(caller))
        .await
        .map(Json)
}

/// Creates a target at the tip of another, with this server as its authority.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/targets",
    operation_id = "create_target",
    params(("repo" = String, Path, description = "The repository")),
    request_body = NewTarget,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The new target's first acceptance", body = Head),
        (status = 403, description = "The repository is read-only or the caller cannot create the target", body = ApiError),
        (status = 404, description = "The repository or the target to start from does not exist", body = ApiError),
        (status = 409, description = "The name is taken, or this server wouldn't order the target", body = ApiError)
    )
)]
async fn create_target(
    repo: RepoRequest,
    Json(request): Json<NewTarget>,
) -> Result<Json<Head>, HttpError> {
    repo.call(Access::Write, move |entry, caller| {
        entry.service.create_target(caller, &request)
    })
    .await
    .map(Json)
}

/// Lists the acceptances of a target, oldest first.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/log",
    operation_id = "log",
    params(("repo" = String, Path, description = "The repository"), LogQuery),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The acceptances from `since` on", body = Vec<LogEntry>),
        (status = 404, description = "The repository or the target does not exist", body = ApiError)
    )
)]
async fn log(
    repo: RepoRequest,
    Query(query): Query<LogQuery>,
) -> Result<Json<Vec<LogEntry>>, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry.service.log(caller, &query)
    })
    .await
    .map(Json)
}

/// Submits a change, or a target's tip, to a target's landing queue, which this
/// server runs.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/land",
    operation_id = "land",
    params(("repo" = String, Path, description = "The repository")),
    request_body = LandRequest,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "How each landing went: landed, unchanged, or waiting for evidence or a conflict's resolution", body = Landings),
        (status = 400, description = "A target was proposed without a target to land on", body = ApiError),
        (status = 403, description = "The repository is read-only or the caller cannot land on the target", body = ApiError),
        (status = 404, description = "The repository, the change or a target does not exist", body = ApiError),
        (status = 409, description = "The change diverged or was abandoned, or this server doesn't order the target", body = ApiError)
    )
)]
async fn land(
    repo: RepoRequest,
    Json(request): Json<LandRequest>,
) -> Result<Json<Landings>, HttpError> {
    repo.call(Access::Write, move |entry, caller| {
        entry.service.land(caller, &request)
    })
    .await
    .map(Json)
}

/// Lists the landings waiting, and why.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/landings",
    operation_id = "landings",
    params(("repo" = String, Path, description = "The repository")),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The waiting landings, by target", body = Vec<Pending>),
        (status = 404, description = "The repository does not exist", body = ApiError)
    )
)]
async fn landings(repo: RepoRequest) -> Result<Json<Vec<Pending>>, HttpError> {
    repo.call(Access::Read, |entry, caller| entry.service.landings(caller))
        .await
        .map(Json)
}

/// Reads the events after a cursor, waiting up to `wait` for some to arrive (a
/// long-poll). Pass the page's `next` as the next request's cursor. While too
/// many long-polls are waiting on the server, a request first waits for one of
/// them to end. Time waiting for a poll slot counts toward `wait`.
/// Authentication and catalog lookup take additional time.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/events",
    operation_id = "events",
    params(("repo" = String, Path, description = "The repository"), EventsQuery),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The events, oldest first, and the next cursor: empty if none came in time", body = Page),
        (status = 404, description = "The repository does not exist", body = ApiError),
        (status = 410, description = "The server no longer keeps the events after the cursor", body = ApiError)
    )
)]
async fn events(
    repo: RepoRequest,
    Query(mut query): Query<EventsQuery>,
) -> Result<Json<Page>, HttpError> {
    let permit = repo.repositories.poll(&mut query).await;
    repo.call(Access::Read, move |entry, caller| {
        let _permit = permit;
        entry.service.events(caller, &query)
    })
    .await
    .map(Json)
}

/// Tells the caller who they are and what they may do in the repository.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/whoami",
    operation_id = "whoami",
    params(("repo" = String, Path, description = "The repository")),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The caller's rights", body = Rights),
        (status = 404, description = "The repository does not exist", body = ApiError)
    )
)]
async fn whoami(repo: RepoRequest) -> Result<Json<Rights>, HttpError> {
    repo.call(Access::Read, |entry, caller| {
        let mut rights = entry.service.whoami(caller)?;
        if entry.state == RepoState::ReadOnly {
            rights.paths = rights.paths.min(&PathAccess::uniform(Level::Read));
            rights.annotate.clear();
            rights.land.clear();
            rights.admin = false;
        }
        Ok::<_, ServiceError>(rights)
    })
    .await
    .map(Json)
}

/// Issues a token that acts for the caller, with a scope narrowing their
/// rights. The server signs it, and verifies it later without storing it.
#[utoipa::path(
    post,
    path = "/api/v1/repos/{repo}/tokens",
    operation_id = "issue_token",
    params(("repo" = String, Path, description = "The repository whose policy the scope is checked against")),
    request_body = TokenRequest,
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The token", body = IssuedToken),
        (status = 403, description = "The repository is read-only, node-signed tokens are disabled, the caller isn't signed in or the scope exceeds their rights", body = ApiError),
        (status = 404, description = "The repository does not exist", body = ApiError)
    )
)]
async fn issue_token(
    repo: RepoRequest,
    Json(request): Json<TokenRequest>,
) -> Result<Json<IssuedToken>, HttpError> {
    repo.call(Access::IssueToken, move |entry, caller| {
        entry.service.issue_token(caller, &request)
    })
    .await
    .map(Json)
}

/// Lists a directory of a snapshot: a target's tip, or a revision's or an
/// acceptance's. Entries withheld from the caller keep their place.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/tree",
    operation_id = "tree",
    params(("repo" = String, Path, description = "The repository"), BrowseQuery),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The directory's entries", body = Listing),
        (status = 400, description = "The path is a file, or the record has no snapshot", body = ApiError),
        (status = 403, description = "The caller reads nothing under the path", body = ApiError),
        (status = 404, description = "The repository, the target, the record or the path does not exist", body = ApiError)
    )
)]
async fn tree(
    repo: RepoRequest,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<Listing>, HttpError> {
    repo.call(Access::Read, move |entry, caller| {
        entry.service.tree(caller, &query)
    })
    .await
    .map(Json)
}

/// Reads a file of a snapshot, found the way `tree` finds a directory.
#[utoipa::path(
    get,
    path = "/api/v1/repos/{repo}/file",
    operation_id = "file",
    params(("repo" = String, Path, description = "The repository"), BrowseQuery),
    responses(
        (status = 401, description = "The token is invalid or expired", body = ApiError),
        (status = 503, description = "The host is temporarily unavailable", body = ApiError),
        (status = 200, description = "The file's content", content_type = "application/octet-stream", body = Binary),
        (status = 400, description = "The path is a directory, or the record has no snapshot", body = ApiError),
        (status = 403, description = "The caller may not read the file", body = ApiError),
        (status = 404, description = "The repository, the target, the record or the path does not exist", body = ApiError)
    )
)]
async fn file(repo: RepoRequest, Query(query): Query<BrowseQuery>) -> Result<Response, HttpError> {
    let content = repo
        .call(Access::Read, move |entry, caller| {
            entry.service.file(caller, &query)
        })
        .await?;
    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream")],
        content,
    )
        .into_response())
}

/// Returns the OpenAPI document of this API.
#[utoipa::path(
    get,
    path = "/api/v1/openapi.json",
    operation_id = "openapi_document",
    responses((status = 200, description = "The OpenAPI document", body = Object))
)]
async fn openapi_document() -> Json<utoipa::openapi::OpenApi> {
    Json(Api::openapi())
}
