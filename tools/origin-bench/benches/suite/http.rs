//! Benchmarks the server over HTTP on localhost, through the SDK: putting and
//! fetching records, and an event long-poll woken by a write.

use origin_bench::{Bench, suite};
use origin_shared::api::FetchRecords;
use origin_shared::pack::Pack;
use origin_shared::{EncodedObject, Record, RevisionId, Statement};

use crate::fixtures::{Repository, Served, records, statement};

suite!("http":
    put_records[1, 100, 1_000],
    fetch_records[1, 100, 1_000],
    long_poll_wakeup,
    long_poll_wakeup_from_another_process,
);

/// Serves a repository with one revision, and returns it, for statements to be
/// about.
fn serve() -> (Served, RevisionId) {
    let repository = Repository::new();
    let revision = records(1);
    repository
        .store()
        .write_all(&revision)
        .expect("the revision is written");
    (Served::new(repository), revision[0].id().into())
}

/// Returns a generator of packs of `count` new statements about `subject`,
/// each of its own kind, issued by the user `bench`.
fn packs(subject: RevisionId, count: u32) -> impl FnMut() -> Pack {
    let mut next = 0;
    move || {
        let numbers = next..next + count;
        next += count;
        let objects = numbers
            .map(|n| {
                let statement = Statement {
                    issuer: "user:bench".parse().expect("the issuer is valid"),
                    ..statement(subject, &format!("bench.k{n}"))
                };
                statement.encode()
            })
            .collect();
        Pack { objects }
    }
}

/// Puts `count` new statements, durably, in one request.
fn put_records(bench: &mut Bench<'_>, count: u32) {
    let (served, revision) = serve();
    bench.items(count).run_with(packs(revision, count), |pack| {
        served.answer(served.sdk.put_records(pack))
    });
}

/// Fetches `count` statements by id in one request.
fn fetch_records(bench: &mut Bench<'_>, count: u32) {
    let (served, revision) = serve();
    let pack = packs(revision, count)();
    let ids = pack.objects.iter().map(EncodedObject::id).collect();
    let request = FetchRecords { ids };
    served.answer(served.sdk.put_records(&pack));
    bench
        .items(count)
        .run(|| served.answer(served.sdk.fetch_records(&request)));
}

/// Wakes an idle long-poll by putting a statement, from the start of the put
/// to the poll's answer.
fn long_poll_wakeup(bench: &mut Bench<'_>) {
    let (served, revision) = serve();
    let mut pack = packs(revision, 1);
    bench.run_with(
        || (served.poll(), pack()),
        |(poll, pack)| {
            let page = served.runtime.block_on(async {
                let put = served.sdk.put_records(pack).await;
                put.expect("the record is put");
                poll.await.expect("the poll ends")
            });
            assert_eq!(page.events.len(), 1);
        },
    );
}

/// Wakes an idle long-poll by a statement that another process writes. The
/// server sees it only at its next read of the op log, which happens every
/// 50 ms.
fn long_poll_wakeup_from_another_process(bench: &mut Bench<'_>) {
    let (served, revision) = serve();
    let mut pack = packs(revision, 1);
    bench.run_with(
        || (served.poll(), pack()),
        |(poll, pack)| {
            served
                .repository
                .store()
                .write_all(&pack.objects)
                .expect("the record is written");
            let page = served.runtime.block_on(poll).expect("the poll ends");
            assert_eq!(page.events.len(), 1);
        },
    );
}
