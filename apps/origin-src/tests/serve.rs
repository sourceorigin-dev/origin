//! End-to-end tests of `origin repo create` and `origin serve`. They run
//! the real binary and talk to it through the SDK.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

mod common;

use common::Server;
use origin_client::Client;
use origin_shared::api::RepoName;

#[tokio::test]
async fn serves_the_repositories_it_created() {
    let server = Server::start();
    assert!(server.dir().join("node.key").is_file(), "the server's key");

    let client = Client::new(&server.base).expect("the client initializes");
    let repos = client.repos().await.expect("the server answers");
    assert_eq!(repos.len(), 1);
    let targets = client
        .repo(RepoName::new("team/demo").expect("`RepoName::new()` succeeds"))
        .targets()
        .await
        .expect("`targets()` succeeds");
    assert!(
        targets
            .iter()
            .all(|target| target.authority == Some("hosted".parse().expect("`parse()` succeeds"))),
        "the server orders the targets: {targets:?}"
    );
}
