# Validation formats Rust sources and runs every check CI runs.
default: validate

validate: fmt lint standard test doc doc-test audit unused

build:
    @cargo build --workspace --locked

run *ARGS:
    @cargo run --locked --package origin-src --bin origin -- {{ARGS}}

fmt:
    @cargo fmt --all

# CI checks formatting without modifying sources; local validation uses fmt.
fmt-check:
    @cargo fmt --all -- --check

# Clippy, then Clippy on each crate alone, which catches a crate that builds
# only with features another crate turns on, then the standard's Dylint lints,
# which need cargo-dylint and dylint-link. ARGS, such as
# `--package origin-src`, replace `--workspace` in the first pass.
lint *ARGS='--workspace':
    @cargo clippy --locked --all-targets --all-features {{ARGS}} -- -D warnings
    @cargo xtask standard lint-crates
    @CARGO_NET_GIT_FETCH_WITH_CLI=true DYLINT_RUSTFLAGS='-D warnings' cargo dylint --all -- --locked --all-targets --all-features

# ARGS, such as `--package origin-src`, replace `--workspace`.
test *ARGS='--workspace':
    @cargo nextest run --locked --all-features --no-tests=pass {{ARGS}}

# The API docs, private items included, as most of the code is internal.
doc:
    @cargo doc --locked --workspace --all-features --no-deps --document-private-items

# ARGS, such as `--package origin-src`, replace `--workspace`.
doc-test *ARGS='--workspace':
    @cargo test --locked --doc --all-features {{ARGS}}

# Checks the published crates with the Rust `rust-version` promises.
msrv:
    @cargo xtask standard msrv --all-features

audit:
    @cargo deny check

# Dependencies a crate declares but never names.
unused:
    @cargo machete

# The engineering standard's rules; `cargo xtask standard rules` lists them.
standard:
    @cargo xtask standard

# CI's quick checks, for only what changed since the merge base with a branch,
# `origin/main` by default.
[positional-arguments]
check-changed *ARGS:
    @cargo xtask check-changed "$@"

# Rewrite docs/openapi.json after changing the API. `just test` fails while
# it is stale.
openapi:
    @UPDATE_OPENAPI=1 cargo nextest run --locked --package origin-src --test http openapi

# Serve repositories over HTTP (see `origin serve --help`).
serve *ARGS:
    @cargo run --locked --package origin-src --bin origin -- serve {{ARGS}}

# Times the benchmarks of tools/origin-bench. ARGS are names to run, such as
# `object/`, and options, which `just bench --help` lists.
bench *ARGS:
    @cargo bench --locked --package origin-bench -- {{ARGS}}

# Checks what each benchmark costs, such as its syncs, against
# tools/origin-bench/counts.toml. `--update` writes what it finds there.
# Works in memory where it can, as the disk changes no count.
bench-counts *ARGS:
    @TMPDIR={{ if path_exists("/dev/shm") == "true" { "/dev/shm" } else { env("TMPDIR", "/tmp") } }} cargo bench --locked --package origin-bench -- --measure counts {{ARGS}}

# Times the benchmarks against those of `origin/main`, or `--base REV`, in
# turn, and prints what changed. ARGS go to `just bench`, such as names.
bench-compare *ARGS:
    @cargo xtask bench-compare {{ARGS}}

# The benchmarks not yet moved to tools/origin-bench. ARGS are divan's.
bench-divan *ARGS:
    @cargo bench --locked --workspace --exclude origin-bench --bench '*' -- {{ARGS}}

# Times origin against git with hyperfine, which must be installed, and
# rewrites docs/benchmarks.md.
# Pass `--tree PATH` to benchmark a copy of a real working tree.
bench-git *ARGS:
    @cargo xtask bench-git {{ARGS}}

# Clean only a linked worktree's local Cargo output when T3 Code settles it.
settle-worktree:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -f .git ]] || exit 0
    git_dir=$(git rev-parse --absolute-git-dir)
    common=$(git rev-parse --path-format=absolute --git-common-dir)
    [[ "$git_dir" != "$common" ]] || exit 0
    command -v flock >/dev/null || exit 0
    dir=target
    tag="$dir/CACHEDIR.TAG"
    [[ ! -L "$dir" && -f "$tag" && ! -L "$tag" ]] || exit 0
    grep -q '^Signature: 8a477f597d28d172789f06886806bc55' "$tag" || exit 0
    tracked=$(git ls-files -- "$dir")
    [[ -z "$tracked" ]] || exit 0
    for lock in "$dir"/*/.cargo-lock "$dir"/*/*/.cargo-lock; do
        profile=${lock%/*}
        [[ -f "$lock" && ! -L "$lock" && ! -L "$profile" && ! -L "${profile%/*}" ]] || continue
        (
            flock -n 9 || exit 0
            if [[ -e "$profile/.cargo-build-lock" ]]; then
                [[ -f "$profile/.cargo-build-lock" && ! -L "$profile/.cargo-build-lock" ]] || exit 0
                exec 8<"$profile/.cargo-build-lock"
                flock -n 8 || exit 0
            fi
            rm -rf -- "$profile"/{.fingerprint,build,deps,examples,incremental}
        ) 9<"$lock"
    done
