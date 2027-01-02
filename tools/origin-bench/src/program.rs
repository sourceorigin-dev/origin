use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, TryFromFloatSecsError};

use clap::{Parser, ValueEnum};

use crate::counts::CountFile;
use crate::suite::Case;
use crate::{Bench, Counter, Report, Suite, Timing};

/// Times origin's benchmarks, or counts what they cost.
#[derive(Debug, Parser)]
struct Options {
    /// Run only the benchmarks whose name contains one of these, such as
    /// `store/` or `store/read/4096`.
    filters: Vec<String>,
    /// List the benchmarks instead of running them.
    #[arg(long)]
    list: bool,
    /// Also run the arguments that are too slow for every run.
    #[arg(long)]
    full: bool,
    /// About how long to sample each benchmark, in seconds.
    #[arg(long, default_value = "1", value_parser = Self::seconds)]
    time: Duration,
    /// With `--measure time`, also write the timings to this file, as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
    /// What to measure.
    #[arg(long, value_enum, default_value_t)]
    measure: Measure,
    /// With `--measure counts`, write the counts to `counts.toml` instead of
    /// failing if they changed.
    #[arg(long)]
    update: bool,
}

/// What to measure about each benchmark.
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum Measure {
    /// How long it takes.
    #[default]
    Time,
    /// What one run costs, such as its syncs. Fails if a count differs from
    /// `counts.toml`.
    Counts,
}

/// Why the benchmarks couldn't run.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A benchmark returned without measuring anything.
    #[error("`{0}` never called `Bench::run` or `Bench::run_with`")]
    Unmeasured(String),
    /// Something that should have a benchmark has none.
    #[error("no benchmark covers {}: add one named after it", .0.join(", "))]
    Uncovered(Vec<String>),
    /// No benchmark has a name that matches.
    #[error("no benchmark matches")]
    NoMatch,
    /// The benchmarks cost more or less than `counts.toml` says.
    #[error("the counts changed: run `just bench-counts --update` if they should")]
    Changed,
    /// `counts.toml` is invalid.
    #[error("cannot parse {}", path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// Why not.
        source: toml::de::Error,
    },
    /// The timings could not be encoded.
    #[error("cannot encode the timings")]
    Encode(#[from] serde_json::Error),
    /// A file could not be read.
    #[error("cannot read {}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// Why not.
        source: io::Error,
    },
    /// A file could not be written.
    #[error("cannot write {}", path.display())]
    Write {
        /// The file.
        path: PathBuf,
        /// Why not.
        source: io::Error,
    },
}

impl Options {
    fn seconds(text: &str) -> Result<Duration, ParseSecondsError> {
        Ok(Duration::try_from_secs_f64(text.parse()?)?)
    }

    fn selects(&self, case: &Case) -> bool {
        (self.full || !case.full)
            && (self.filters.is_empty()
                || self.filters.iter().any(|filter| case.name.contains(filter)))
    }

    fn run(&self, suites: Vec<Suite>, counters: &[Counter]) -> Result<(), Error> {
        let uncovered: Vec<_> = suites
            .iter()
            .flat_map(|suite| suite.uncovered.iter().cloned())
            .collect();
        if !uncovered.is_empty() {
            return Err(Error::Uncovered(uncovered));
        }
        let cases: Vec<_> = suites
            .into_iter()
            .flat_map(|suite| suite.cases)
            .filter(|case| self.selects(case))
            .collect();
        if cases.is_empty() {
            return Err(Error::NoMatch);
        }
        if self.list {
            for case in cases {
                println!("{}", case.name);
            }
            return Ok(());
        }
        match self.measure {
            Measure::Time => self.time(&cases),
            Measure::Counts => self.count(&cases, counters),
        }
    }

    /// Times `cases`, and prints and writes the timings.
    fn time(&self, cases: &[Case]) -> Result<(), Error> {
        println!("{}", Timing::HEADING);
        let mut report = Report::default();
        for case in cases {
            let timing = Bench::time(&case.name, self.time, &case.run)
                .ok_or_else(|| Error::Unmeasured(case.name.clone()))?;
            println!("{timing}");
            report.timings.push(timing);
        }
        for (benchmark, exponent) in report.growth() {
            println!("{benchmark} grows as size^{exponent:.2}");
        }
        if let Some(path) = &self.json {
            fs::write(path, serde_json::to_vec(&report)?).map_err(|source| Error::Write {
                path: path.clone(),
                source,
            })?;
        }
        Ok(())
    }

    /// Counts what `cases` cost, and compares it with `counts.toml` or
    /// updates it.
    fn count(&self, cases: &[Case], counters: &[Counter]) -> Result<(), Error> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("counts.toml");
        let mut file = CountFile::load(&path)?;
        let mut changes = Vec::new();
        for case in cases {
            let counts = Bench::count(counters, &case.run)
                .ok_or_else(|| Error::Unmeasured(case.name.clone()))?;
            changes.extend(file.set(&case.name, counts));
        }
        if self.filters.is_empty() {
            changes.extend(file.retain(|name| cases.iter().any(|case| case.name == name)));
        }
        for change in &changes {
            println!("{change}");
        }
        if self.update {
            file.save(&path)
        } else if changes.is_empty() {
            println!("The counts of {} benchmarks match", cases.len());
            Ok(())
        } else {
            Err(Error::Changed)
        }
    }
}

/// Text that isn't a number of seconds.
#[derive(Debug, thiserror::Error)]
enum ParseSecondsError {
    #[error(transparent)]
    Number(#[from] std::num::ParseFloatError),
    #[error(transparent)]
    Range(#[from] TryFromFloatSecsError),
}

/// Runs the benchmarks of `suites` as the command line says, counting with
/// `counters`, and prints why if they can't run. Ignores the `--bench` that
/// `cargo bench` passes to every benchmark.
pub fn run(suites: Vec<Suite>, counters: &[Counter]) -> ExitCode {
    let args = env::args_os().filter(|arg| arg != "--bench");
    match Options::parse_from(args).run(suites, counters) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
