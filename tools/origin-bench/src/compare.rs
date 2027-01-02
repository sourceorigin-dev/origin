use std::fmt;

use crate::Report;
use crate::report::Seconds;

/// How one benchmark's time changed between two builds, timed in turn for
/// several rounds.
#[derive(Debug)]
pub struct Comparison {
    /// The benchmark, as its [`Timing`](crate::Timing) names it.
    pub name: String,
    /// The median of the base's median times, in seconds.
    pub base: f64,
    /// How the time changed: the median over the rounds of the head's median
    /// time over the base's. Below 1, the head is faster.
    pub ratio: f64,
    /// The range that holds the true ratio with at least 95% confidence.
    pub range: (f64, f64),
}

impl Comparison {
    /// The fewest rounds that can show a change with 95% confidence.
    pub const FEWEST_ROUNDS: usize = 6;

    /// The smallest change worth reporting, as a fraction.
    const SMALLEST_CHANGE: f64 = 0.02;

    /// Compares the benchmarks that every round timed on both sides. Each
    /// round is the base's report, then the head's. Returns nothing for fewer
    /// than [`Comparison::FEWEST_ROUNDS`].
    #[must_use]
    pub fn all(rounds: &[(Report, Report)]) -> Vec<Self> {
        let Some(outside) = Self::outside(rounds.len()) else {
            return Vec::new();
        };
        let names = rounds.iter().take(1).flat_map(|(base, _)| &base.timings);
        names
            .filter_map(|timing| {
                let (mut bases, mut ratios) = (Vec::new(), Vec::new());
                for (base, head) in rounds {
                    let base = base.get(&timing.name)?.percentile(50);
                    bases.push(base);
                    ratios.push(head.get(&timing.name)?.percentile(50) / base);
                }
                bases.sort_by(f64::total_cmp);
                ratios.sort_by(f64::total_cmp);
                Some(Self {
                    name: timing.name.clone(),
                    base: bases[bases.len() / 2],
                    ratio: ratios[ratios.len() / 2],
                    range: (ratios[outside], ratios[ratios.len() - 1 - outside]),
                })
            })
            .collect()
    }

    /// Returns how many of `rounds` sorted ratios to leave out at each end for
    /// the rest to hold the true median with at least 95% confidence. `None`
    /// if even all the ratios don't reach 95%.
    fn outside(rounds: usize) -> Option<usize> {
        let flips = u32::try_from(rounds).ok()?;
        let all = 2_f64.powi(i32::try_from(rounds).ok()?);
        let (mut ways, mut total) = (1.0, 0.0);
        let mut outside = None;
        for heads in 0..flips {
            total += ways;
            if 2.0 * total / all > 0.05 {
                break;
            }
            outside = usize::try_from(heads).ok();
            ways *= f64::from(flips - heads) / f64::from(heads + 1);
        }
        outside
    }

    /// Returns whether the head is faster or slower, if the rounds show it.
    #[must_use]
    pub fn verdict(&self) -> Option<Verdict> {
        let (low, high) = self.range;
        if low > 1.0 && self.ratio > 1.0 + Self::SMALLEST_CHANGE {
            Some(Verdict::Slower)
        } else if high < 1.0 && self.ratio < 1.0 - Self::SMALLEST_CHANGE {
            Some(Verdict::Faster)
        } else {
            None
        }
    }
}

/// A change that timing shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The head takes less time.
    Faster,
    /// The head takes more time.
    Slower,
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let percent = |ratio: f64| (ratio - 1.0) * 100.0;
        let (low, high) = self.range;
        write!(
            f,
            "{:<48} {:>10} {:>10} {:>+8.1}%  {:>+7.1}% to {:>+6.1}%  {}",
            self.name,
            Seconds(self.base).to_string(),
            Seconds(self.base * self.ratio).to_string(),
            percent(self.ratio),
            percent(low),
            percent(high),
            match self.verdict() {
                Some(Verdict::Faster) => "faster",
                Some(Verdict::Slower) => "SLOWER",
                None => "",
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Timing;

    #[test]
    fn ten_rounds_leave_out_one_ratio_at_each_end() {
        assert_eq!(Comparison::outside(5), None);
        assert_eq!(Comparison::outside(Comparison::FEWEST_ROUNDS), Some(0));
        assert_eq!(Comparison::outside(10), Some(1));
        assert_eq!(Comparison::outside(20), Some(5));
    }

    #[test]
    fn drift_that_slows_both_sides_shows_no_change() {
        let report = |seconds: f64| Report {
            timings: vec![Timing {
                name: "store/append".to_owned(),
                work: None,
                seconds: vec![seconds],
            }],
        };
        let rounds = |change: f64| -> Vec<_> {
            [1.0, 1.1, 1.5, 2.0, 2.4, 3.0]
                .map(|drift| (report(drift), report(drift * change)))
                .into()
        };
        let verdict = |change| Comparison::all(&rounds(change))[0].verdict();
        assert_eq!(verdict(1.0), None);
        assert_eq!(verdict(1.1), Some(Verdict::Slower));
        assert_eq!(verdict(0.9), Some(Verdict::Faster));
    }
}
