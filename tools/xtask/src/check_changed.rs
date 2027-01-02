//! `cargo xtask check-changed`: CI's quick checks, for only what changed since
//! the merge base with `origin/main`. It reads the jobs and recipes from
//! `.github/workflows/ci.yml` and the filters from `.github/filters.yml`; the
//! table below gives the recipes that don't run as `just <recipe>` on the
//! whole workspace.

use sourceorigin_standard::check_changed::{Ci, Recipe, Run};

/// The recipes of `.github/workflows/ci.yml` that don't run as
/// `just <recipe>` on the whole workspace.
pub const CI: Ci = Ci {
    recipes: &[
        Recipe {
            command: &["just", "lint"],
            run: Run::Crates {
                libraries_only: false,
            },
        },
        Recipe {
            command: &["just", "test"],
            run: Run::Crates {
                libraries_only: false,
            },
        },
        Recipe {
            command: &["just", "doc-test"],
            run: Run::Crates {
                libraries_only: true,
            },
        },
        Recipe {
            command: &["just", "msrv"],
            run: Run::InCi("installs the minimum supported Rust and builds again with it"),
        },
        Recipe {
            command: &["just", "bench-counts"],
            run: Run::InCi("builds again with optimizations, then runs every benchmark"),
        },
    ],
};

#[cfg(test)]
mod tests {
    use sourceorigin_standard::workspace;

    use super::CI;

    /// Fails while `check-changed` can't follow ci.yml with the table.
    #[test]
    fn ci_matches_the_workflow() {
        CI.check_workflow(workspace!().root())
            .expect("check-changed follows ci.yml and filters.yml");
    }
}
