//! Benchmarks for packs: writing and reading a million statements loose and
//! packed, compacting them, and finding objects across several packs. Run
//! on a real disk: syncs cost nothing on a RAM-backed file system.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

use std::path::PathBuf;
use std::sync::{LazyLock, OnceLock};

use divan::counter::ItemsCount;
use divan::{Bencher, black_box};
use origin_platform::Native;
use origin_shared::{EncodedObject, Kind, ObjectId, Record, RecordId, Statement, Verdict};
use origin_src::store::Store;

fn main() {
    let root = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    ROOT.set(root.path().to_owned())
        .expect("`set(root.path().to_owned())` succeeds");
    divan::main();
}

/// The directory every store is created in.
static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// How many statements the large stores hold.
const STATEMENTS: usize = 1_000_000;

/// Returns `count` distinct statements, like those a CI runner issues,
/// numbered from `seed`.
fn statements(seed: usize, count: usize) -> Vec<EncodedObject> {
    (seed..seed + count)
        .map(|seed| {
            Statement {
                timestamp: origin_shared::Timestamp(0),
                subject: RecordId::Revision(EncodedObject::blob(&seed.to_le_bytes()).id().into()),
                kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
                verdict: Some(Verdict::Pass),
                issuer: "node:ci-1".parse().expect("`parse()` succeeds"),
                inputs: None,
                payload: None,
                supersedes: None,
                promoted_from: None,
            }
            .encode()
        })
        .collect()
}

static STATEMENTS_1M: LazyLock<Vec<EncodedObject>> = LazyLock::new(|| statements(0, STATEMENTS));

/// A store, and the temporary directory that holds it.
type Fixture = (tempfile::TempDir, Store);

/// An initialized store in a new temporary directory.
fn store() -> Fixture {
    let dir = tempfile::tempdir_in(ROOT.get().expect("`get()` yields a value"))
        .expect("the packs root is set before it is used");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    (dir, store)
}

/// A store holding the million statements as loose objects.
fn loose() -> Fixture {
    let (dir, store) = store();
    store
        .write_all(&STATEMENTS_1M)
        .expect("`write_all(&STATEMENTS_1M)` succeeds");
    (dir, store)
}

/// A store holding the million statements in `packs` packs. Each pack after
/// the first is at most half the size of the one before, so compaction never
/// merges them. The first pack takes the remainder.
fn packed(packs: u32) -> Fixture {
    let (dir, store) = store();
    let later: usize = (1..packs).map(|pack| STATEMENTS >> (pack + 1)).sum();
    let mut written = 0;
    for pack in 0..packs {
        let count = if pack == 0 {
            STATEMENTS - later
        } else {
            STATEMENTS >> (pack + 1)
        };
        store
            .write_all(&STATEMENTS_1M[written..written + count])
            .expect("`write_all()` succeeds");
        store.compact().expect("`compact()` succeeds");
        written += count;
    }
    let files = std::fs::read_dir(dir.path().join(".origin/objects/packs"))
        .expect("`std::fs::read_dir()` succeeds")
        .filter(|entry| {
            entry
                .as_ref()
                .expect("`as_ref()` succeeds")
                .path()
                .extension()
                == Some("pack".as_ref())
        })
        .count();
    assert_eq!(
        files, packs as usize,
        "compaction merged the fixture's packs"
    );
    (dir, store)
}

static LOOSE: LazyLock<Fixture> = LazyLock::new(loose);
/// The packed stores, each built only when a benchmark first reads it.
static PACKED: [LazyLock<Fixture, fn() -> Fixture>; 3] = [
    LazyLock::new(|| packed(1)),
    LazyLock::new(|| packed(4)),
    LazyLock::new(|| packed(16)),
];

/// The packed store with `packs` packs: 1, 4 or 16.
fn packed_store(packs: u32) -> &'static Store {
    let index = match packs {
        1 => 0,
        4 => 1,
        16 => 2,
        _ => unreachable!("no fixture with {packs} packs"),
    };
    &PACKED[index].1
}

/// Writing a million statements as loose objects, in one batch.
#[divan::bench(sample_count = 3, sample_size = 1)]
fn write_loose(bencher: Bencher<'_, '_>) {
    LazyLock::force(&STATEMENTS_1M);
    bencher
        .counter(ItemsCount::new(STATEMENTS))
        .with_inputs(store)
        .bench_local_refs(|(_, store)| {
            store
                .write_all(&STATEMENTS_1M)
                .expect("`write_all(&STATEMENTS_1M)` succeeds")
        });
}

/// Compacting a million loose statements into one pack.
#[divan::bench(sample_count = 3, sample_size = 1)]
fn compact(bencher: Bencher<'_, '_>) {
    bencher
        .counter(ItemsCount::new(STATEMENTS))
        .with_inputs(loose)
        .bench_local_refs(|(_, store)| store.compact().expect("`compact()` succeeds"));
}

/// Reading every statement of a million back, in id order, from one thread,
/// loose or packed.
#[divan::bench(args = ["loose", "packed"], sample_count = 3, sample_size = 1)]
fn read_all(bencher: Bencher<'_, '_>, layout: &str) {
    let store = match layout {
        "loose" => &LOOSE.1,
        _ => packed_store(1),
    };
    let mut ids: Vec<ObjectId> = STATEMENTS_1M.iter().map(EncodedObject::id).collect();
    ids.sort_unstable();
    bencher.counter(ItemsCount::new(STATEMENTS)).bench(|| {
        for &id in &ids {
            black_box(store.read(id).expect("`read(id)` succeeds"));
        }
    });
}

/// Reading one statement of a million, loose or from the smallest of
/// `packs` packs, which is searched last.
#[divan::bench(args = [0, 1, 4, 16])]
fn read_one(bencher: Bencher<'_, '_>, packs: u32) {
    let store = if packs == 0 {
        &LOOSE.1
    } else {
        packed_store(packs)
    };
    let id = STATEMENTS_1M[STATEMENTS - 1].id();
    store.read(id).expect("`read(id)` succeeds");
    bencher.bench(|| {
        store
            .read(black_box(id))
            .expect("`read(black_box(id))` succeeds")
    });
}

/// Looking up an object the store doesn't have, among a million statements
/// loose or in `packs` packs. Every pack is searched and the manifest is
/// read again.
#[divan::bench(args = [0, 1, 4, 16])]
fn contains_absent(bencher: Bencher<'_, '_>, packs: u32) {
    let store = if packs == 0 {
        &LOOSE.1
    } else {
        packed_store(packs)
    };
    let id = EncodedObject::blob(b"absent").id();
    bencher.bench(|| {
        assert!(
            !store
                .contains(black_box(id))
                .expect("`contains(black_box(id))` succeeds")
        );
    });
}
