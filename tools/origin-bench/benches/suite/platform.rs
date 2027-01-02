//! Benchmarks durable writes and file locks on the native platform.

use std::path::PathBuf;
use std::thread;

use origin_bench::{Bench, suite};
use origin_os::{DurableWrite, LockMode, LockedFile, Native};

suite!("platform":
    one_at_a_time[1, 16, 128],
    batched[1, 16, 128],
    batched_sharded[128],
    batched_parallel[16, 128],
    lock,
);

/// The contents of each written file: 512 bytes, the size of a typical small
/// record.
const CONTENTS: [u8; 512] = [b'x'; 512];

/// Returns a generator of fresh paths for one durable write: `files` paths
/// spread over `shards` directories, like loose objects.
fn paths(dir: &tempfile::TempDir, files: u32, shards: u32) -> impl FnMut() -> Vec<PathBuf> {
    let objects = dir.path().join("objects");
    let mut write = 0;
    move || {
        write += 1;
        (0..files)
            .map(|file| objects.join(format!("{:02x}/{write}-{file}", file % shards)))
            .collect()
    }
}

/// Measures writing `files` new files, spread over `shards` directories.
fn write(bench: &mut Bench<'_>, files: u32, shards: u32, write: impl Fn(&Native, &[PathBuf])) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let platform = Native::default();
    bench
        .items(files)
        .run_with(paths(&dir, files, shards), |paths| write(&platform, paths));
}

/// Stages `paths` in `write`.
fn stage(write: &DurableWrite<'_, Native>, paths: &[PathBuf]) {
    for path in paths {
        write.stage(path, &CONTENTS).expect("the file is staged");
    }
}

/// Writes all the files in one durable write.
fn write_together(platform: &Native, paths: &[PathBuf]) {
    let write = DurableWrite::new(platform);
    stage(&write, paths);
    write.commit().expect("the write commits");
}

/// Writes each file in a durable write of its own, which costs a batch sync
/// and two directory syncs per file: its directory and that one's parent.
fn one_at_a_time(bench: &mut Bench<'_>, files: u32) {
    write(bench, files, 1, |platform, paths| {
        for path in paths {
            write_together(platform, std::slice::from_ref(path));
        }
    });
}

/// Writes all the files in one durable write: one batch sync and two directory
/// syncs, of their directory and its parent.
fn batched(bench: &mut Bench<'_>, files: u32) {
    write(bench, files, 1, write_together);
}

/// Writes all the files in one durable write, spread over 32 directories
/// like loose objects.
fn batched_sharded(bench: &mut Bench<'_>, files: u32) {
    write(bench, files, 32, write_together);
}

/// Writes all the files in one durable write, staged from 8 threads at
/// once.
fn batched_parallel(bench: &mut Bench<'_>, files: u32) {
    write(bench, files, 1, |platform, paths| {
        let write = DurableWrite::new(platform);
        thread::scope(|scope| {
            for chunk in paths.chunks(paths.len().div_ceil(8)) {
                scope.spawn(|| stage(&write, chunk));
            }
        });
        write.commit().expect("the write commits");
    });
}

/// Takes and releases an uncontended exclusive lock, as every landing
/// does.
fn lock(bench: &mut Bench<'_>) {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let path = dir.path().join("lock");
    let platform = Native::default();
    bench.run(|| LockedFile::open(&platform, &path, LockMode::Exclusive).expect("the lock opens"));
}
