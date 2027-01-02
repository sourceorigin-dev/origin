//! The framework that runs origin's benchmarks, which are in
//! `benches/suite`. `just bench` times them, and `just bench-counts` checks
//! what each costs, such as its syncs, against `counts.toml`.
//! `just bench-compare` times them against another revision's.
//!
//! A benchmark is a function that takes a [`Bench`] and calls
//! [`Bench::run`] or [`Bench::run_with`] once with the operation to
//! measure, or [`Bench::run_at_once`] with one for each of several agents
//! that work at the same time. [`suite!`] lists the benchmarks of a module, each with the
//! arguments to run it with:
//!
//! ```
//! use origin_bench::{Bench, KIB, MIB, suite};
//!
//! /// Sums the bytes of a buffer.
//! fn sum(bench: &mut Bench<'_>, len: u32) {
//!     let bytes = vec![1_u8; len as usize];
//!     bench.bytes(len).run(|| bytes.iter().map(|&byte| u64::from(byte)).sum::<u64>());
//! }
//!
//! /// Allocates a small buffer.
//! fn allocate(bench: &mut Bench<'_>) {
//!     bench.run(|| vec![0_u8; 64]);
//! }
//!
//! suite!("example": allocate, sum[4 * KIB, MIB; 256 * MIB]);
//! # let _ = suite();
//! ```
//!
//! Arguments after the `;` are too slow for every run: only `--full` runs
//! them. The compiler warns about a benchmark missing from its module's list.

mod bench;
mod compare;
mod counts;
mod program;
mod report;
mod suite;
mod tree;

pub use bench::Bench;
pub use compare::{Comparison, Verdict};
pub use counts::Counter;
pub use program::{Error, run};
pub use report::{Report, Timing, Work};
pub use suite::Suite;
pub use tree::FixtureTree;

/// The bytes of a kibibyte.
pub const KIB: u32 = 1024;
/// The bytes of a mebibyte.
pub const MIB: u32 = 1024 * KIB;
