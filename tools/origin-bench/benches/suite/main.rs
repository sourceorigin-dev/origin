//! Origin's benchmarks, one module for each part of it. Run them with
//! `just bench`, on a real disk: syncs cost nothing in memory.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

mod annotations;
mod cli;
mod fixtures;
mod growth;
mod http;
mod land;
mod load;
mod object;
mod packs;
mod permissions;
mod platform;
mod store;
mod sync;
mod worker;
mod worktree;

use std::process::ExitCode;

use origin_bench::Counter;

use fixtures::{Traffic, User};

/// What `just bench-counts` counts.
const COUNTERS: [Counter; 4] = [
    Counter {
        name: "syncs",
        read: User::syncs,
    },
    Counter {
        name: "requests",
        read: Traffic::requests,
    },
    Counter {
        name: "bytes_received",
        read: Traffic::received,
    },
    Counter {
        name: "bytes_sent",
        read: Traffic::sent,
    },
];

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
            land::suite(),
            http::suite().covering(http::operations()),
            sync::suite(),
            worker::suite(),
            cli::suite().covering(cli::commands()),
            growth::suite(),
            load::suite(),
        ],
        &COUNTERS,
    )
}
