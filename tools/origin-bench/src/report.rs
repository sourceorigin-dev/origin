use std::fmt;

use serde::{Deserialize, Serialize};

/// The timings of a run, in the order the benchmarks ran.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    /// One timing for each benchmark and argument.
    pub timings: Vec<Timing>,
}

/// What timing one benchmark with one argument found.
#[derive(Debug, Serialize, Deserialize)]
pub struct Timing {
    /// The benchmark, as `<suite>/<benchmark>[/<argument>]`.
    pub name: String,
    /// What each run of the operation handles.
    pub work: Option<Work>,
    /// How long the operation took in each sample, in seconds, fastest first.
    pub seconds: Vec<f64>,
}

/// What a run of an operation handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Work {
    /// A number of items, such as files or records.
    Items(u32),
    /// A number of bytes.
    Bytes(u32),
    /// One operation, while this many agents each run their own.
    Agents(u32),
}

impl Timing {
    /// The heading of the table whose rows [`Timing`] displays as.
    pub const HEADING: &str = "benchmark                                            \
                               median        10%        90%        99%  samples  rate";

    /// Returns the time in seconds that `percent` of the samples don't exceed,
    /// or NaN without samples.
    #[must_use]
    pub fn percentile(&self, percent: usize) -> f64 {
        let within = (self.seconds.len() * percent).div_ceil(100);
        self.seconds
            .get(within.saturating_sub(1))
            .copied()
            .unwrap_or(f64::NAN)
    }

    /// Returns the benchmark's name and its argument, if that is a number.
    fn size(&self) -> Option<(&str, f64)> {
        let (benchmark, size) = self.name.rsplit_once('/')?;
        Some((benchmark, size.parse().ok()?))
    }
}

impl fmt::Display for Timing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:<48} {:>10} {:>10} {:>10} {:>10} {:>8}",
            self.name,
            Seconds(self.percentile(50)).to_string(),
            Seconds(self.percentile(10)).to_string(),
            Seconds(self.percentile(90)).to_string(),
            Seconds(self.percentile(99)).to_string(),
            self.seconds.len(),
        )?;
        match self.work {
            Some(Work::Items(items)) => {
                let rate = f64::from(items) / self.percentile(50);
                write!(f, "  {}items/s", Scaled(rate))
            }
            Some(Work::Bytes(bytes)) => {
                let rate = f64::from(bytes) / self.percentile(50);
                write!(f, "  {}B/s", Scaled(rate))
            }
            Some(Work::Agents(agents)) => {
                let samples = f64::from(u32::try_from(self.seconds.len()).unwrap_or(u32::MAX));
                let mean = self.seconds.iter().sum::<f64>() / samples;
                write!(f, "  {}ops/s", Scaled(f64::from(agents) / mean))
            }
            None => Ok(()),
        }
    }
}

/// A duration in seconds, displayed in the unit that fits it.
pub(crate) struct Seconds(pub(crate) f64);

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (value, unit) = match self.0 {
            seconds if seconds < 1e-6 => (seconds * 1e9, "ns"),
            seconds if seconds < 1e-3 => (seconds * 1e6, "µs"),
            seconds if seconds < 1.0 => (seconds * 1e3, "ms"),
            seconds => (seconds, "s"),
        };
        write!(f, "{value:.2} {unit}")
    }
}

/// A number displayed with the decimal prefix that fits it.
struct Scaled(f64);

impl fmt::Display for Scaled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (value, prefix) = match self.0 {
            number if number >= 1e9 => (number / 1e9, "G"),
            number if number >= 1e6 => (number / 1e6, "M"),
            number if number >= 1e3 => (number / 1e3, "k"),
            number => (number, ""),
        };
        write!(f, "{value:.1} {prefix}")
    }
}

impl Report {
    /// Returns the timing of the benchmark `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Timing> {
        self.timings.iter().find(|timing| timing.name == name)
    }

    /// Returns how each benchmark timed at three sizes or more grows with the
    /// size: the `k` for which `size^k` fits its medians best. It is 0 for a
    /// constant time and 1 for a linear one.
    #[must_use]
    pub fn growth(&self) -> Vec<(&str, f64)> {
        let sized: Vec<_> = self
            .timings
            .iter()
            .filter_map(|timing| {
                let (benchmark, size) = timing.size()?;
                Some((benchmark, size.ln(), timing.percentile(50).ln()))
            })
            .collect();
        sized
            .chunk_by(|a, b| a.0 == b.0)
            .filter(|sizes| sizes.len() >= 3)
            .map(|sizes| {
                let (mut count, mut x, mut y, mut xx, mut xy) = (0.0, 0.0, 0.0, 0.0, 0.0);
                for (_, size, median) in sizes {
                    count += 1.0;
                    x += size;
                    y += median;
                    xx += size * size;
                    xy += size * median;
                }
                let slope = (count * xy - x * y) / (count * xx - x * x);
                (sizes[0].0, slope)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_is_the_exponent_of_the_size() {
        let timing = |name: &str, seconds: f64| Timing {
            name: name.to_owned(),
            work: None,
            seconds: vec![seconds],
        };
        let report = Report {
            timings: vec![
                timing("store/scan/10", 2e-6),
                timing("store/scan/100", 2e-5),
                timing("store/scan/1000", 2e-4),
                timing("store/read/10", 1e-6),
                timing("store/read/100", 1e-6),
            ],
        };
        let [(name, exponent)] = report.growth()[..] else {
            panic!("only three sizes show growth");
        };
        assert_eq!(name, "store/scan");
        assert!((exponent - 1.0).abs() < 1e-9, "{exponent}");
    }
}
