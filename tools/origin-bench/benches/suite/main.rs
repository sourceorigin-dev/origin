//! Origin's benchmarks, one module for each part of it. Run them with
//! `just bench`, on a real disk: syncs cost nothing in memory.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

mod object;

use std::process::ExitCode;

fn main() -> ExitCode {
    origin_bench::run(vec![object::suite()])
}
