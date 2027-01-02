use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, TryFromFloatSecsError};

use clap::Parser;

use crate::suite::Case;
use crate::{Bench, Report, Suite, Timing};

/// Times origin's benchmarks.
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
    /// What `cargo bench` passes to every benchmark.
    #[arg(long, hide = true)]
    bench: bool,
}

/// Why the benchmarks couldn't run.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A benchmark returned without measuring anything.
    #[error("`{0}` never called `Bench::run` or `Bench::run_with`")]
    Unmeasured(String),
    /// No benchmark has a name that matches.
    #[error("no benchmark matches")]
    NoMatch,
    /// The timings could not be encoded.
    #[error("cannot encode the timings")]
    Encode(#[from] serde_json::Error),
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

    fn run(&self, suites: Vec<Suite>) -> Result<(), Error> {
        let mut cases = suites
            .into_iter()
            .flat_map(|suite| suite.cases)
            .filter(|case| self.selects(case))
            .peekable();
        if cases.peek().is_none() {
            return Err(Error::NoMatch);
        }
        if self.list {
            cases.for_each(|case| println!("{}", case.name));
            return Ok(());
        }
        println!("{}", Timing::HEADING);
        let mut report = Report::default();
        for case in cases {
            let mut bench = Bench::new(self.time);
            (case.run)(&mut bench);
            let timing = bench
                .finish(case.name.clone())
                .ok_or(Error::Unmeasured(case.name))?;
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
}

/// Text that isn't a number of seconds.
#[derive(Debug, thiserror::Error)]
enum ParseSecondsError {
    #[error(transparent)]
    Number(#[from] std::num::ParseFloatError),
    #[error(transparent)]
    Range(#[from] TryFromFloatSecsError),
}

/// Runs the benchmarks of `suites` as the command line says, and prints why
/// if they can't run.
pub fn run(suites: Vec<Suite>) -> ExitCode {
    match Options::parse().run(suites) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
