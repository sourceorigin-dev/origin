//! Origin's benchmarks, one module for each part of it. Run them with
//! `just bench`, on a real disk: syncs cost nothing in memory.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

mod fixtures;
mod object;
mod packs;
mod platform;
mod store;

use std::process::ExitCode;

use origin_bench::Counter;
use origin_os::Syncs;

/// What `just bench-counts` counts.
const COUNTERS: [Counter; 1] = [Counter {
    name: "syncs",
    read: Syncs::issued,
}];

fn main() -> ExitCode {
    origin_bench::run(
        vec![
            object::suite(),
            platform::suite(),
            store::suite(),
            packs::suite(),
        ],
        &COUNTERS,
    )
}
