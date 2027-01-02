//! Origin's benchmarks, one module for each part of it. Run them with
//! `just bench`, on a real disk: syncs cost nothing in memory.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

mod annotations;
mod fixtures;
mod object;
mod packs;
mod permissions;
mod platform;
mod store;
mod worktree;

use std::process::ExitCode;

use origin_bench::Counter;

use fixtures::User;

/// What `just bench-counts` counts.
const COUNTERS: [Counter; 1] = [Counter {
    name: "syncs",
    read: User::syncs,
}];

fn main() -> ExitCode {
    if let Some(code) = User::run_as_origin() {
        return code;
    }
    origin_bench::run(
        vec![
            object::suite(),
            platform::suite(),
            store::suite(),
            packs::suite(),
            worktree::suite(),
            annotations::suite(),
            permissions::suite(),
        ],
        &COUNTERS,
    )
}
