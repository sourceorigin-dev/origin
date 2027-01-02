use std::env;
use std::hint::black_box;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{panic, thread};

use crate::counts::Counts;
use crate::{Counter, Timing, Work};

/// What a benchmark measures its operation with. Each benchmark calls
/// [`Bench::run`], [`Bench::run_with`] or [`Bench::run_at_once`] once.
pub struct Bench<'a> {
    measure: Measure<'a>,
    work: Option<Work>,
}

/// What to measure, and what was measured so far.
enum Measure<'a> {
    /// Times samples for about this long, setup included, and holds the
    /// seconds each took.
    Time(Duration, Vec<f64>),
    /// Counts what a typical run costs.
    Count(&'a [Counter], Option<Counts>),
}

/// A way to measure the operations run inside it.
trait Probe {
    /// Runs `op` and adds what it takes.
    fn around(&mut self, op: &mut dyn FnMut());
}

/// Adds up how long the operations take.
#[derive(Default)]
struct Clock(Duration);

impl Probe for Clock {
    fn around(&mut self, op: &mut dyn FnMut()) {
        let start = Instant::now();
        op();
        self.0 += start.elapsed();
    }
}

/// Adds up what the operations add to some counters.
struct Tally<'a> {
    counters: &'a [Counter],
    /// What each counter of `counters` gained.
    counts: Vec<u64>,
}

impl Probe for Tally<'_> {
    fn around(&mut self, op: &mut dyn FnMut()) {
        let read = || self.counters.iter().map(|counter| (counter.read)());
        let before: Vec<_> = read().collect();
        op();
        let after: Vec<_> = read().collect();
        for (count, (after, before)) in self.counts.iter_mut().zip(after.iter().zip(before)) {
            *count += after - before;
        }
    }
}

impl<'a> Bench<'a> {
    /// The shortest sample. An operation faster than this runs several times
    /// in each.
    const SHORTEST_SAMPLE: Duration = Duration::from_micros(100);

    /// The fewest samples, however slow the operation is.
    const FEWEST_SAMPLES: usize = 5;

    /// The most samples, however fast the operation is.
    const MOST_SAMPLES: usize = 1_000;

    /// How many runs to count. The count is their median.
    const COUNTED_RUNS: usize = 5;

    /// Times `benchmark` for about `budget`, setup included, and names the
    /// result `name`. Returns `None` if the benchmark measured nothing.
    pub(crate) fn time(
        name: &str,
        budget: Duration,
        benchmark: impl FnOnce(&mut Self),
    ) -> Option<Timing> {
        let mut bench = Self {
            measure: Measure::Time(budget, Vec::new()),
            work: None,
        };
        benchmark(&mut bench);
        match bench.measure {
            Measure::Time(_, mut seconds) if !seconds.is_empty() => {
                seconds.sort_by(f64::total_cmp);
                Some(Timing {
                    name: name.to_owned(),
                    work: bench.work,
                    seconds,
                })
            }
            _ => None,
        }
    }

    /// Returns what a typical run of `benchmark` adds to `counters`, or `None` if
    /// the benchmark measured nothing.
    pub(crate) fn count(
        counters: &'a [Counter],
        benchmark: impl FnOnce(&mut Self),
    ) -> Option<Counts> {
        let mut bench = Self {
            measure: Measure::Count(counters, None),
            work: None,
        };
        benchmark(&mut bench);
        match bench.measure {
            Measure::Count(_, counts) => counts,
            Measure::Time(..) => None,
        }
    }

    /// Sets how many items the operation handles, to report items per second.
    pub fn items(&mut self, items: u32) -> &mut Self {
        self.work = Some(Work::Items(items));
        self
    }

    /// Sets how many bytes the operation handles, to report bytes per second.
    pub fn bytes(&mut self, bytes: u32) -> &mut Self {
        self.work = Some(Work::Bytes(bytes));
        self
    }

    /// Measures `op`, until what it returns is dropped.
    pub fn run<O>(&mut self, mut op: impl FnMut() -> O) {
        self.measure(|probe, runs| {
            probe.around(&mut || {
                for _ in 0..runs {
                    black_box(op());
                }
            });
        });
    }

    /// Measures `op` on a new input from `setup` each time, until what it
    /// returns is dropped. Making and dropping the input isn't measured.
    pub fn run_with<I, O>(
        &mut self,
        mut setup: impl FnMut() -> I,
        mut op: impl FnMut(&mut I) -> O,
    ) {
        self.measure(|probe, runs| {
            for _ in 0..runs {
                let mut input = setup();
                probe.around(&mut || drop(black_box(op(&mut input))));
            }
        });
    }

    /// Measures the operations of `agents` threads, which each run their own
    /// over and over at the same time. `agent` returns the operation of one.
    /// Each run is a sample. When counting, runs nothing and reports no
    /// counts.
    pub fn run_at_once<F: FnMut()>(&mut self, agents: u32, agent: impl Fn(u32) -> F + Sync) {
        self.work = Some(Work::Agents(agents));
        let (budget, seconds) = match &mut self.measure {
            Measure::Time(budget, seconds) => (*budget, seconds),
            Measure::Count(_, counts) => {
                *counts = Some(Counts::new());
                return;
            }
        };
        let agent = &agent;
        let run = move |n| {
            let mut op = agent(n);
            op();
            let started = Instant::now();
            let mut seconds = Vec::new();
            while seconds.is_empty() || started.elapsed() < budget {
                let mut clock = Clock::default();
                clock.around(&mut op);
                seconds.push(clock.0.as_secs_f64());
            }
            seconds
        };
        Self::flush();
        thread::scope(|scope| {
            let agents: Vec<_> = (0..agents).map(|n| scope.spawn(move || run(n))).collect();
            for agent in agents {
                match agent.join() {
                    Ok(samples) => seconds.extend(samples),
                    Err(panic) => panic::resume_unwind(panic),
                }
            }
        });
    }

    /// Waits until the system has written to the temporary directory's disk
    /// what the setup left in memory. Returns at once without the `sync`
    /// command.
    fn flush() {
        drop(Command::new("sync").arg("-f").arg(env::temp_dir()).status());
    }

    /// Measures `run`, which runs the operation the given number of times. The
    /// first run only warms up.
    fn measure(&mut self, mut run: impl FnMut(&mut dyn Probe, u32)) {
        let mut sample = |runs| {
            let mut clock = Clock::default();
            run(&mut clock, runs);
            clock.0
        };
        sample(1);
        match &mut self.measure {
            Measure::Time(budget, seconds) => {
                Self::flush();
                let started = Instant::now();
                let mut runs = 1;
                while sample(runs) < Self::SHORTEST_SAMPLE && started.elapsed() < *budget / 2 {
                    runs *= 2;
                }
                while seconds.len() < Self::FEWEST_SAMPLES
                    || (seconds.len() < Self::MOST_SAMPLES && started.elapsed() < *budget)
                {
                    seconds.push(sample(runs).as_secs_f64() / f64::from(runs));
                }
            }
            Measure::Count(counters, counts) => {
                let mut runs = [(); Self::COUNTED_RUNS].map(|()| {
                    let mut tally = Tally {
                        counters,
                        counts: vec![0; counters.len()],
                    };
                    run(&mut tally, 1);
                    tally.counts
                });
                let median = |(index, counter): (usize, &Counter)| {
                    runs.sort_by_key(|counts| counts[index]);
                    let count = runs[Self::COUNTED_RUNS / 2][index];
                    (count > 0).then(|| (counter.name.to_owned(), count))
                };
                *counts = Some(counters.iter().enumerate().filter_map(median).collect());
            }
        }
    }
}
