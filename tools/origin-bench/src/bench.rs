use std::hint::black_box;
use std::time::{Duration, Instant};

use crate::{Timing, Work};

/// What a benchmark measures its operation with. Each benchmark calls
/// [`Bench::run`] or [`Bench::run_with`] once.
pub struct Bench {
    budget: Duration,
    work: Option<Work>,
    seconds: Vec<f64>,
}

/// Measures the operations run inside it.
struct Probe {
    elapsed: Duration,
}

impl Probe {
    /// Runs `op`, adding what it takes, until its output is dropped.
    fn around<O>(&mut self, op: impl FnOnce() -> O) {
        let start = Instant::now();
        drop(black_box(op()));
        self.elapsed += start.elapsed();
    }
}

impl Bench {
    /// The shortest sample. An operation faster than this runs several times
    /// in each.
    const SHORTEST_SAMPLE: Duration = Duration::from_micros(100);

    /// The fewest samples, however slow the operation is.
    const FEWEST_SAMPLES: usize = 10;

    /// The most samples, however fast the operation is.
    const MOST_SAMPLES: usize = 1_000;

    /// Creates a bench that samples for about `budget`, setup included.
    pub(crate) fn new(budget: Duration) -> Self {
        Self {
            budget,
            work: None,
            seconds: Vec::new(),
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
            probe.around(|| {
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
                probe.around(|| op(&mut input));
            }
        });
    }

    /// Samples `run`, which runs the operation the given number of times. The
    /// first run only warms up.
    fn measure(&mut self, mut run: impl FnMut(&mut Probe, u32)) {
        let mut sample = |runs| {
            let mut probe = Probe {
                elapsed: Duration::ZERO,
            };
            run(&mut probe, runs);
            probe.elapsed
        };
        let started = Instant::now();
        sample(1);
        let mut runs = 1;
        while sample(runs) < Self::SHORTEST_SAMPLE && started.elapsed() < self.budget / 2 {
            runs *= 2;
        }
        while self.seconds.len() < Self::FEWEST_SAMPLES
            || (self.seconds.len() < Self::MOST_SAMPLES && started.elapsed() < self.budget)
        {
            self.seconds
                .push(sample(runs).as_secs_f64() / f64::from(runs));
        }
    }

    /// Returns what was measured as `name`, or `None` if nothing was.
    pub(crate) fn finish(mut self, name: String) -> Option<Timing> {
        self.seconds.sort_by(f64::total_cmp);
        (!self.seconds.is_empty()).then_some(Timing {
            name,
            work: self.work,
            seconds: self.seconds,
        })
    }
}
