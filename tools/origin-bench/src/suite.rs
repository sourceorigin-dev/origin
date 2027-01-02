use std::fmt::Debug;

use crate::Bench;

/// The benchmarks of one module, made with [`suite!`](crate::suite!).
pub struct Suite {
    name: &'static str,
    pub(crate) cases: Vec<Case>,
    /// What should have a benchmark and doesn't.
    pub(crate) uncovered: Vec<String>,
}

/// A benchmark with one of its arguments.
pub(crate) struct Case {
    /// `<suite>/<benchmark>`, then `/<argument>` if it takes one.
    pub(crate) name: String,
    /// Whether only `--full` runs it.
    pub(crate) full: bool,
    pub(crate) run: Box<dyn Fn(&mut Bench<'_>)>,
}

impl Suite {
    /// Creates a suite without benchmarks.
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            cases: Vec::new(),
            uncovered: Vec::new(),
        }
    }

    /// Requires a benchmark named after each of `subjects`, such as each
    /// endpoint of a server. Nothing runs while one is missing.
    #[must_use]
    pub fn covering(mut self, subjects: impl IntoIterator<Item = String>) -> Self {
        let uncovered = subjects
            .into_iter()
            .map(|subject| format!("{}/{subject}", self.name))
            .filter(|name| {
                let covers = |case: &Case| {
                    let rest = case.name.strip_prefix(name.as_str());
                    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                };
                !self.cases.iter().any(covers)
            });
        self.uncovered = uncovered.collect();
        self
    }

    /// Adds a benchmark that takes no argument.
    pub fn add(&mut self, name: &str, run: fn(&mut Bench<'_>)) {
        self.cases.push(Case {
            name: format!("{}/{name}", self.name),
            full: false,
            run: Box::new(run),
        });
    }

    /// Adds a benchmark with one of its arguments, which only `--full` runs
    /// if `full`.
    pub fn add_for<A: Copy + Debug + 'static>(
        &mut self,
        name: &str,
        arg: A,
        full: bool,
        run: fn(&mut Bench<'_>, A),
    ) {
        self.cases.push(Case {
            name: format!("{}/{name}/{arg:?}", self.name),
            full,
            run: Box::new(move |bench| run(bench, arg)),
        });
    }
}

/// Defines `suite()`, which returns the [`Suite`] of a module's benchmarks.
/// Takes the suite's name, then each benchmark, followed by its arguments in
/// brackets if it takes one. Only `--full` runs the arguments after a `;`.
#[macro_export]
macro_rules! suite {
    ($name:literal: $($bench:ident $([$($args:tt)*])?),* $(,)?) => {
        /// Lists the benchmarks of this module.
        #[must_use]
        pub fn suite() -> $crate::Suite {
            let mut suite = $crate::Suite::new($name);
            $($crate::suite!(@add suite $bench $([$($args)*])?);)*
            suite
        }
    };
    (@add $suite:ident $bench:ident) => {
        $suite.add(stringify!($bench), $bench)
    };
    (@add $suite:ident $bench:ident [$($arg:expr),* $(; $($full:expr),*)?]) => {
        $($suite.add_for(stringify!($bench), $arg, false, $bench);)*
        $($($suite.add_for(stringify!($bench), $full, true, $bench);)*)?
    };
}
