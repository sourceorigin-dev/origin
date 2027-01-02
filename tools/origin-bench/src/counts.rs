use std::collections::BTreeMap;
use std::path::Path;
use std::{fs, io, iter};

use crate::Error;

/// Something the process counts as it runs, such as its syncs.
#[derive(Clone, Copy, Debug)]
pub struct Counter {
    /// The counter's name in `counts.toml`.
    pub name: &'static str,
    /// Returns the count so far.
    pub read: fn() -> u64,
}

/// How much one run of a benchmark's operation adds to each counter, by the
/// counter's name. Leaves out those it adds nothing to.
pub(crate) type Counts = BTreeMap<String, u64>;

/// The counts of each benchmark, as `counts.toml` holds them: a line for
/// each benchmark that counts anything.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CountFile(BTreeMap<String, Counts>);

impl CountFile {
    /// Reads the counts at `path`. A missing file holds none.
    pub(crate) fn load(path: &Path) -> Result<Self, Error> {
        let text = match fs::read_to_string(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            result => result.map_err(|source| Error::Read {
                path: path.to_owned(),
                source,
            })?,
        };
        Ok(Self(toml::from_str(&text).map_err(|source| {
            Error::Parse {
                path: path.to_owned(),
                source,
            }
        })?))
    }

    /// Writes the counts to `path`.
    pub(crate) fn save(&self, path: &Path) -> Result<(), Error> {
        let line = |(benchmark, counts): (&String, &Counts)| {
            let counts: Vec<_> = counts
                .iter()
                .map(|(counter, count)| format!("{counter} = {count}"))
                .collect();
            format!("{benchmark:?} = {{ {} }}\n", counts.join(", "))
        };
        let header = "# What one run of each benchmark costs. \
                      `just bench-counts --update` writes this file.\n";
        let text: String = iter::once(header.to_owned())
            .chain(self.0.iter().map(line))
            .collect();
        fs::write(path, text).map_err(|source| Error::Write {
            path: path.to_owned(),
            source,
        })
    }

    /// Sets what `benchmark` counts, and returns a line for each counter that
    /// changed. Keeps a count that `counts` is within 2% of.
    pub(crate) fn set(&mut self, benchmark: &str, mut counts: Counts) -> Vec<String> {
        let old = self.0.remove(benchmark).unwrap_or_default();
        let mut changes = Vec::new();
        for (counter, &before) in &old {
            let after = counts.get(counter).copied().unwrap_or_default();
            if before.abs_diff(after) * 50 <= before {
                counts.insert(counter.clone(), before);
            } else {
                changes.push(format!("{benchmark}: {before} {counter} became {after}"));
            }
        }
        for (counter, after) in &counts {
            if !old.contains_key(counter) {
                changes.push(format!("{benchmark}: 0 {counter} became {after}"));
            }
        }
        if !counts.is_empty() {
            self.0.insert(benchmark.to_owned(), counts);
        }
        changes
    }

    /// Removes the benchmarks `exists` doesn't hold for, and returns a line
    /// for each.
    pub(crate) fn retain(&mut self, exists: impl Fn(&str) -> bool) -> Vec<String> {
        let gone: Vec<_> = self
            .0
            .keys()
            .filter(|name| !exists(name))
            .cloned()
            .collect();
        gone.into_iter()
            .map(|name| {
                self.0.remove(&name);
                format!("{name}: no such benchmark runs")
            })
            .collect()
    }
}
