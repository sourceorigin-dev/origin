use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use axum::body::HttpBody;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use origin_client::{Client, Repo};
use origin_shared::Period;
use origin_shared::api::{EventsQuery, List};
use origin_shared::event::Page;
use origin_src::auth::{Credentials, StaticTokens};
use origin_src::http::Api;
use origin_src::remote::{Remote, RemoteUrl};
use origin_src::server::{Repositories, StaticCatalog};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use super::{Repository, User};

/// A server of one [`Repository`], `team/demo`, over HTTP on localhost. It
/// knows the users `bench` and `ci`, by tokens of the same names.
pub struct Served {
    /// The repository, opened apart from the server, as another process on
    /// the server's machine would.
    pub repository: Repository,
    pub runtime: Runtime,
    pub url: RemoteUrl,
    /// The server through the SDK, as the user `bench`.
    pub client: Client,
    /// The repository through the SDK, as the user `bench`.
    pub sdk: Repo,
}

/// Counts the requests to a server, and the bytes of their bodies and of the
/// responses' bodies.
pub struct Traffic {
    requests: AtomicU64,
    received: AtomicU64,
    sent: AtomicU64,
}

/// The traffic of every [`Served`].
static TRAFFIC: Traffic = Traffic {
    requests: AtomicU64::new(0),
    received: AtomicU64::new(0),
    sent: AtomicU64::new(0),
};

impl Traffic {
    /// Returns how many requests arrived.
    pub fn requests() -> u64 {
        TRAFFIC.requests.load(Ordering::Relaxed)
    }

    /// Returns the bytes of the requests' bodies.
    pub fn received() -> u64 {
        TRAFFIC.received.load(Ordering::Relaxed)
    }

    /// Returns the bytes of the responses' bodies.
    pub fn sent() -> u64 {
        TRAFFIC.sent.load(Ordering::Relaxed)
    }

    /// Counts a request and its response.
    async fn count(request: Request, next: Next) -> Response {
        let size = |body: &axum::body::Body| body.size_hint().lower();
        TRAFFIC
            .received
            .fetch_add(size(request.body()), Ordering::Relaxed);
        TRAFFIC.requests.fetch_add(1, Ordering::Relaxed);
        let response = next.run(request).await;
        TRAFFIC
            .sent
            .fetch_add(size(response.body()), Ordering::Relaxed);
        response
    }
}

impl Served {
    /// Serves `repository`, on a runtime of its own.
    pub fn new(repository: Repository) -> Self {
        let runtime = Runtime::new().expect("the runtime starts");
        let tokens: StaticTokens =
            toml::from_str("\"user:bench\" = \"bench\"\n\"user:ci\" = \"ci\"")
                .expect("the tokens parse");
        let key = repository.node.key().expect("the node has a key").public();
        let mut catalog = StaticCatalog::default();
        catalog
            .insert(
                "team/demo".parse().expect("the name is valid"),
                repository.reopen(),
            )
            .expect("the repository has an identity");
        let repositories = Repositories::new(catalog, Credentials::new(key, Box::new(tokens)));
        let router = Api::router(repositories).layer(middleware::from_fn(Traffic::count));
        let listener = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("the port is bound");
        let address = listener.local_addr().expect("the listener has an address");
        runtime.spawn(async move { axum::serve(listener, router).await });
        let base = format!("http://{address}");
        let client = Client::new(&base)
            .expect("the client initializes")
            .with_token(User::TOKEN);
        let sdk = client.repo("team/demo".parse().expect("the name is valid"));
        let identity = runtime
            .block_on(sdk.identity())
            .expect("the server answers");
        Self {
            client,
            sdk: sdk.pinned(identity),
            url: RemoteUrl::Http {
                base,
                repo: "team/demo".parse().expect("the name is valid"),
            },
            repository,
            runtime,
        }
    }

    /// Waits for the answer to a request made with the SDK, which must
    /// succeed.
    pub fn answer<T>(&self, request: impl Future<Output = Result<T, origin_client::Error>>) -> T {
        self.runtime.block_on(request).expect("the server answers")
    }

    /// Returns the repository as a remote the CLI would use, as the user that
    /// `token` names.
    pub fn remote(&self, token: &str) -> Remote {
        Remote::open(
            &self.url,
            self.repository.node.clone(),
            Some(token.to_owned()),
        )
        .expect("the remote opens")
    }

    /// Starts a long-poll for the next statement of `kind`, and returns once
    /// the server has it.
    pub fn poll(&self, kind: &str) -> JoinHandle<Page> {
        let cursor = self.answer(self.sdk.events(&EventsQuery::default())).next;
        let query = EventsQuery {
            cursor: Some(cursor),
            wait: Some(Period::from_secs(30)),
            kind: List(vec![kind.parse().expect("the kind is valid")]),
            ..EventsQuery::default()
        };
        let before = Traffic::requests();
        let sdk = self.sdk.clone();
        let poll = self
            .runtime
            .spawn(async move { sdk.events(&query).await.expect("the server answers") });
        while Traffic::requests() == before {
            thread::yield_now();
        }
        poll
    }
}
