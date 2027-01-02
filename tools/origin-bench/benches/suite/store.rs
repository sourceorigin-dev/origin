//! Benchmarks the store: durable writes with and without batching, verified
//! reads, target appends, the record index, and reading events from the op
//! log.

use std::hint::black_box;
use std::slice;

use origin_bench::{Bench, KIB, MIB, suite};
use origin_os::{Native, Platform};
use origin_shared::event::Filter;
use origin_shared::{
    AcceptanceBody, EncodedObject, NodeKey, Record, TargetName, Timestamp, Tree, TreeId,
};
use origin_src::events::Events;
use origin_src::index::Index;

use crate::fixtures::{TempStore, Without, blobs, content, records};

suite!("store":
    write_unbatched[4 * KIB, MIB],
    write_batch[1_000, 20_000],
    write_existing[1, 1_000, 20_000],
    write_records[1, 1_000, 20_000],
    write_records_without_syncs[1, 1_000, 20_000],
    write_blobs_without_syncs[1, 1_000, 20_000],
    remove_stale_temps,
    read[4 * KIB, MIB],
    append,
    open_index[1_000, 10_000, 100_000; 1_000_000],
    rebuild_index[20_000],
    read_events[10_000],
    poll_events[10_000],
);

/// Writes new objects one batch each, which syncs the file, its directory and
/// that one's parent for each object.
fn write_unbatched(bench: &mut Bench<'_>, len: u32) {
    let store = TempStore::new();
    let mut seed = 0;
    bench.bytes(len).run_with(
        || {
            seed += 1;
            EncodedObject::blob(&content(len, seed))
        },
        |object| {
            store
                .write_all(slice::from_ref(object))
                .expect("the object is written")
        },
    );
}

/// Measures writing `objects` in one batch into an empty store on `platform`.
fn write<P: Platform + Copy>(bench: &mut Bench<'_>, platform: P, objects: &[EncodedObject]) {
    bench
        .items(u32::try_from(objects.len()).expect("the objects fit in a u32"))
        .run_with(
            || TempStore::on(platform),
            |store| store.write_all(objects).expect("the objects are written"),
        );
}

/// Writes `count` new 4 KiB objects in one batch, staged from every core,
/// like the first snapshot of a tree of that many files.
fn write_batch(bench: &mut Bench<'_>, count: u32) {
    write(bench, Native::default(), &blobs(count, 4 * KIB));
}

/// Writes new records in one batch, which indexes them. A batch of one, a
/// revision, is the cost of writing a single record.
fn write_records(bench: &mut Bench<'_>, count: u32) {
    write(bench, Native::default(), &records(count));
}

/// Writes the same records without syncs.
fn write_records_without_syncs(bench: &mut Bench<'_>, count: u32) {
    write(bench, Without::SYNCS, &records(count));
}

/// Writes blobs of the same bytes as the records without syncs. Blobs aren't
/// indexed, so the difference is what indexing costs.
fn write_blobs_without_syncs(bench: &mut Bench<'_>, count: u32) {
    let blobs: Vec<_> = records(count)
        .iter()
        .map(|record| EncodedObject::blob(record.bytes()))
        .collect();
    write(bench, Without::SYNCS, &blobs);
}

/// Writes objects the store already has, the common case when snapshotting.
/// The batch still syncs each object's directory.
fn write_existing(bench: &mut Bench<'_>, count: u32) {
    let store = TempStore::new();
    let objects = blobs(count, 4 * KIB);
    store.write_all(&objects).expect("the objects are written");
    bench.items(count).run(|| {
        store
            .write_all(black_box(&objects))
            .expect("the objects are written")
    });
}

/// Walks a store of 20k objects for the temporary files crashed writes left
/// behind, as garbage collection does.
fn remove_stale_temps(bench: &mut Bench<'_>) {
    let store = TempStore::on(Without::SYNCS);
    store
        .write_all(&blobs(20_000, 64))
        .expect("the objects are written");
    bench.run(|| store.remove_stale_temps().expect("the store is walked"));
}

/// Reads, decompresses and verifies an object, as checkouts do.
fn read(bench: &mut Bench<'_>, len: u32) {
    let store = TempStore::on(Without::SYNCS);
    let object = EncodedObject::blob(&content(len, 0));
    store
        .write_all(slice::from_ref(&object))
        .expect("the object is written");
    bench.bytes(len).run(|| {
        store
            .read(black_box(object.id()))
            .expect("the object is read")
    });
}

/// Appends an acceptance to a target, the durable step of every landing.
fn append(bench: &mut Bench<'_>) {
    let store = TempStore::new();
    let key = NodeKey::from_bytes(&[42; 32]);
    let main = TargetName::MAIN;
    let state = TreeId::from(Tree::default().encode().id());
    bench.run(|| {
        let head = store.head(&main).expect("the head is read");
        let acceptance = AcceptanceBody {
            timestamp: Timestamp(0),
            target: main.id(),
            seq: head.map_or(0, |head| head.seq + 1),
            prev: head.map(|head| head.acceptance),
            state,
            landed: Vec::new(),
            evidence: Vec::new(),
            policy: None,
        }
        .sign(&key);
        store
            .append(&main, &acceptance)
            .expect("the acceptance is appended")
    });
}

/// Returns a store of `count` records written `batch` at a time.
fn store_of_records(count: u32, batch: usize) -> TempStore {
    let store = TempStore::on(Without::SYNCS);
    for batch in records(count).chunks(batch) {
        store.write_all(batch).expect("the records are written");
    }
    store.native()
}

/// Opens the index of `count` records, as every command does.
fn open_index(bench: &mut Bench<'_>, count: u32) {
    let store = store_of_records(count, 100);
    bench
        .items(count)
        .run(|| Index::open(&store).expect("the index opens"));
}

/// Rebuilds the index of `count` records from the store.
fn rebuild_index(bench: &mut Bench<'_>, count: u32) {
    let store = store_of_records(count, 1_000);
    bench
        .items(count)
        .run(|| Index::rebuild(&store).expect("the index is rebuilt"));
}

/// Reads the events of `count` records, each written in its own batch as
/// issuing statements does. A subscriber pays this to catch up.
fn read_events(bench: &mut Bench<'_>, count: u32) {
    let store = store_of_records(count, 1);
    let events = Events::new(&store);
    bench.items(count).run(|| {
        events
            .after(0, &Filter::default(), usize::MAX)
            .expect("the events are read")
    });
}

/// Polls for events after `count` records when there are no new ones, as
/// `watch` does every 50 ms.
fn poll_events(bench: &mut Bench<'_>, count: u32) {
    let store = store_of_records(count, 1);
    let events = Events::new(&store);
    let end = events.end().expect("the end is read");
    bench.run(|| {
        events
            .after(end, &Filter::default(), usize::MAX)
            .expect("the events are read")
    });
}
