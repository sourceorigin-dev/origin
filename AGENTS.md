# origin

Version control for repositories that many people, agents, CI runners and
review bots read and write at the same time, written in Rust.
`docs/design.md` describes the model; this repository holds its prototype.

## Layout

- `crates/origin-shared`: the object model, wire formats, and API contracts
  shared by every component.
- `crates/origin-os`: everything that differs between platforms
  (durable writes, file locks, copy-on-write clones, positioned reads,
  refusing network file systems, killing process groups), behind traits.
  It is the only place whose
  code differs by target OS. `std::os::unix`, which every supported platform
  has, may be used anywhere.
- `crates/origin-client`: the SDK, a typed client for origin servers. Each
  endpoint is one line of its `endpoints!` macro, over the `origin-shared`
  types; no reqwest type is exposed. `snapshot.rs` writes a fetched snapshot
  to a directory, for `Repo::export` and the checkouts of `origin-ci`.
- `crates/origin-repo`: storage, the record index, permissions, policy,
  annotations and the landing queue. `OriginService` (`service.rs`) is
  the one API over a repository. Each call takes a `Caller`.
- `crates/origin-workspace`: a read-only library over a working copy: its
  files, what changed since a base, and which files the repository can
  restore. The CLI's snapshots read files through it, so both follow the
  same ignore rules and permissions.
- `crates/origin-server`: the HTTP routes (`http.rs`), authentication
  (`auth.rs`) and repository hosting (`server.rs`). Routes translate
  requests into `OriginService` calls.
- `apps/origin-src`: the `origin` CLI, including workspaces, plugins and
  the configuration and runtime for `origin serve`. `sync` shares records
  with a remote (`remote.rs`), which answers the same calls over the SDK
  or, for a local path, in-process.
- `apps/origin-ci`: the CI plugin, `origin-ci`. It reads `checks.toml`
  from the revision it checks as a tool (`origin ci run`), or as a worker
  answering `check.requested` (`origin ci worker`), from the tip of the
  target landed on, never the candidate. It runs each check in a checkout
  of the revision of its own, and issues the results. Like every plugin, it
  uses only the public API: `Remote`, which is the SDK over HTTP or the
  service in-process, never origin-src's internals.
- `tools/origin-bench`: the benchmarks of every crate, in `benches/suite`,
  and the framework that runs them. Its crate docs show how to add one.
- `tools/xtask`: development tasks, run with `cargo xtask`, such as timing
  origin against git (`just bench-git`).

## API changes

Every server feature lives in `OriginService`; transports like HTTP only
translate requests. A new HTTP endpoint also takes a line in the SDK's
`endpoints!` macro, and `just openapi` to update `docs/openapi.json`.

## Testing & Benchmarks

Performance is a primary goal, so benchmarks matter as much as tests. A change
to a hot path (hashing, storage, snapshots, transfer) should come with a
benchmark, and its numbers in the pull request.

- `just bench [NAME]...`: times the benchmarks of `tools/origin-bench`, such
  as `object/`. `just bench --help` lists its options.
- `just bench-counts`: checks what each benchmark costs, such as its syncs,
  against `tools/origin-bench/counts.toml`, as CI does. A change that moves a
  count runs it with `--update` and explains the new one.
- `just bench-compare [NAME]...`: times them against `origin/main`, or
  `--base REV`, in turn, and says which changed. Give its table in a pull
  request that changes a hot path.
- `just bench-divan`: the divan benchmarks not yet moved there (store writes,
  snapshots, input digests and promotion, landing, permission checks,
  reading events, the server's request latency and long-poll wakeups,
  syncing a 20,000-file tree over HTTP, a fetch that brings nothing from a
  long history or clones it, and the CI worker's overhead per check).
- `just bench-git`: times origin against git on a 20,000-file tree with
  hyperfine, and rewrites `docs/benchmarks.md`.

End-to-end tests run the `origin` binary with `ORIGIN_CONFIG_DIR` set to a
temporary directory, which holds the user's `config.toml` and node key.
The HTTP tests drive every SDK method against a real server. One fails
while `docs/openapi.json` is stale: `just openapi` rewrites it. The sync
tests clone, push and land through `origin serve` and through local paths;
`apps/origin-src/tests/common` holds the helpers every end-to-end test
shares, plugins' included, which run `origin` from the target directory
their own binary is built in.

The swarm scenario (`.agents/skills/swarm-scenario`) is a skill run from
T3 Code: agents land overlapping work through a server and a CI worker
while processes are killed. `bash .agents/skills/swarm-scenario/scripted.sh`
is its dry run, with scripted edits in place of the agents.

## Validation

`just check-changed` runs CI's quick checks on what a change reaches;
`just validate` runs them all. `just standard` checks the engineering
standard's rules (the `sourceorigin-standard` crate's README lists them);
the `standard` skill says how to fix a violation, and `standard.toml` holds
origin's deviations.

## Issues & Pull Requests

Issues live in Linear, in the `ORI` team of the `sourceorigin` workspace, which
also holds `sourceorigin-dev/sourceorigin`. Read, create and update them through
the Linear MCP server. New issues go to Triage with a Type label (Feature, Bug,
Task, Security or Epic). GitHub issues are only for outside reports: Linear
copies new ones into Triage, so never triage or close them on GitHub.

Pull requests follow `.github/pull_request_template.md`, and
`standard / pr-checks` checks their titles and descriptions. A pull request
names its Linear issue in the description: `Fixes ORI-123` closes the issue
when it merges, and `Part of ORI-123` only links it. `docs/design.md` is the documentation page.
