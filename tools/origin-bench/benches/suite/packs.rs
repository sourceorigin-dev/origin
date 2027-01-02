//! Benchmarks packs: compacting loose records, and finding and reading them
//! loose or across several packs.

use std::fs;
use std::hint::black_box;
use std::iter;

use origin_bench::{Bench, suite};
use origin_shared::{EncodedObject, ObjectId};

use crate::fixtures::{TempStore, Without, records};

suite!("packs":
    compact[10_000; 1_000_000],
    read_all_loose[10_000; 1_000_000],
    read_all_packed[10_000; 1_000_000],
    read_one[0, 1, 4, 12],
    look_up_absent[0, 1, 4, 12],
);

/// How many records the stores that vary in packs hold.
const RECORDS: u32 = 20_000;

/// Returns a store holding `records` in `packs` packs, or as loose objects if
/// that is 0. Each pack after the first is at most half the size of the one
/// before, so compaction never merges them. The first takes the remainder.
fn store_in(packs: u32, records: &[EncodedObject]) -> TempStore {
    let store = TempStore::on(Without::SYNCS);
    let mut rest = records;
    let later: Vec<_> = (1..packs).map(|pack| records.len() >> (pack + 1)).collect();
    let first = records.len() - later.iter().sum::<usize>();
    for count in iter::once(first).chain(later).take(packs as usize) {
        let (packed, others) = rest.split_at(count);
        store.write_all(packed).expect("the records are written");
        store.compact().expect("the store is compacted");
        rest = others;
    }
    store.write_all(rest).expect("the records are written");
    let files = fs::read_dir(store.root().join("objects/packs"))
        .expect("the packs are listed")
        .map(|entry| entry.expect("the packs are listed").path())
        .filter(|path| path.extension() == Some("pack".as_ref()))
        .count();
    assert_eq!(files, packs as usize, "compaction merged the packs");
    store.native()
}

/// Compacts `count` loose records into one pack.
fn compact(bench: &mut Bench<'_>, count: u32) {
    let records = records(count);
    bench.items(count).run_with(
        || store_in(0, &records),
        |store| store.compact().expect("the store is compacted"),
    );
}

/// Measures reading every record back, in id order, from one thread.
fn read_all(bench: &mut Bench<'_>, packs: u32, count: u32) {
    let records = records(count);
    let store = store_in(packs, &records);
    let mut ids: Vec<ObjectId> = records.iter().map(EncodedObject::id).collect();
    ids.sort_unstable();
    bench.items(count).run(|| {
        for &id in &ids {
            black_box(store.read(id).expect("the record is read"));
        }
    });
}

/// Reads `count` loose records.
fn read_all_loose(bench: &mut Bench<'_>, count: u32) {
    read_all(bench, 0, count);
}

/// Reads `count` records from one pack.
fn read_all_packed(bench: &mut Bench<'_>, count: u32) {
    read_all(bench, 1, count);
}

/// Reads one record, loose or from the smallest of `packs` packs, which is
/// searched last.
fn read_one(bench: &mut Bench<'_>, packs: u32) {
    let records = records(RECORDS);
    let store = store_in(packs, &records);
    let id = records[records.len() - 1].id();
    bench.run(|| store.read(black_box(id)).expect("the record is read"));
}

/// Looks up an object the store doesn't have, among loose records or in
/// `packs` packs. Every pack is searched and the manifest is read again.
fn look_up_absent(bench: &mut Bench<'_>, packs: u32) {
    let store = store_in(packs, &records(RECORDS));
    let id = EncodedObject::blob(b"absent").id();
    bench.run(|| {
        assert!(
            !store
                .contains(black_box(id))
                .expect("the store is searched")
        );
    });
}
