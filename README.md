# origin

Version control for repositories that many people, agents, CI runners and
review bots read and write at the same time, written in Rust. See
[`docs/design.md`](docs/design.md) for the model.

**Status:** early prototype. Nothing here is stable.

## Usage

There are no commits or branches. The working copy is always on a revision
of the current change. Commands that only read it show your edits as a
draft, and those that build on the change, such as `describe` or `new`,
record them first.

Before recording your first change, put build outputs and local files such
as `target/` and `.env` in [`.gitignore` or `.originignore`](docs/design.md#ignore-files).
Run `origin status` to check what will be recorded. Files already recorded
stay tracked even if you ignore them later.

```sh
origin init                         # a repository with the targets `policy` and `main`
origin describe "Add retries"       # say what the current change is for
origin new "Parse the config"       # finish it, and start the next change on top
origin status | diff | show [<change>]
origin log [<target>]               # your changes, then the target's acceptances
origin evolog <change>              # every revision of a change
origin edit <change>                # switch the working copy to another change
origin abandon --reason "Too slow"  # give a change up, keeping it for others to see
origin converge <change> [--markers] # end a change's divergence
origin conflicts [--json]          # inspect unresolved paths and inputs
origin resolve <path>...            # accept conflicted files as they are
origin index rebuild                # rebuild the record index from the store

origin annotate @ ci.test --pass --inputs src Cargo.toml   # a statement about a revision
origin annotate @ review --pass -m "Looks good"            # with details: -m, or --payload <file|->
origin annotate @ review --withdraw -m "Spoke too soon"    # take your statement of a kind back
origin annotate --on <id> flaky --neutral -m "Timeout on CI"  # a statement about a statement
origin statements [<rev>]           # the statements about a revision, and those about them
origin promote [<rev>]              # carry results over from the target's revisions with the same inputs
origin gc                           # drop expired payloads (policy.toml) and pack objects

origin land [<change>] [--onto <target>]   # land a change and the ones below it
origin land --from <target> --onto <target> # land a target's tip on another
origin land --status                # the landings waiting for evidence or a conflict fix
origin targets                      # every target, its tip, authority and requirements
origin target new <name> --from <target>
origin new [description] --on <target>     # start a change on a target's tip
origin pull [--markers]             # follow your change where it went, or onto its target's tip

origin workspace new [--change <change>] [<path>]  # another working copy, sharing the repository
origin workspace list | rm <path>

origin op log [-n <count>]          # what this node did, operation by operation, in every workspace
origin undo                         # move this workspace's working copy back one operation
origin record                       # record your edits, and print the revision and who you are, for scripts
origin watch [--kind <kind>] [--subject <id>] [--since <cursor>] [--local]  # events, as they happen

origin clone <url> [<path>] [--target <target>]  # follow a remote's target, starting a change on its tip
origin remote [<url>]               # show or set an HTTPS or HTTP URL or a local path
origin push [<change>...]           # share changes and the ones below them; lands nothing
origin fetch [--target <t>] [--change <id>]  # new acceptances, and the records of known changes
origin pull [--markers]             # fetch, then move the working copy onto its target's tip
origin export <url> <dir> [--target <t>] [--acceptance <id>] [--repository <id>]  # an acceptance's files, for a build
origin whoami | permissions         # who the remote thinks you are, and what you may do there
origin token issue --scope "write src" [--ttl 1h]  # a short-lived token for an agent

origin ci run [<rev>]               # run the checks of checks.toml, and issue their results
origin ci exec lint --inputs src -- cargo clippy  # run a command as the check ci.lint, now
origin ci worker --remote <url>     # run the checks a server's landings wait for
```

Landing rebases a change onto the target's tip, file by file, checks the
statements `policy.toml` requires (promoting results whose inputs didn't
change), and appends an acceptance signed by your node, which must be the
target's authority. A landing that conflicts or lacks evidence waits: issue
the statements, or a new revision, and run `origin land` again. Policy is a
target too: edit it with `origin new --on policy`, then `origin land`.
Issuing a statement a waiting landing lacks, to the repository that orders
its target, lets it continue: the queue retries it for whoever submitted it.

Workspaces work like git worktrees: each has its own current change and
shares the repository's records, so agents can work side by side. A new
workspace clones its files from the other working copies where the file
system can (Btrfs, XFS, APFS), and copies them otherwise. Landing moves
only the working copy of the workspace it runs in, and no other command
moves your files on its own. When your change lands from another
workspace, or the landing queue rebases it, `origin status` says so, and
`origin pull` follows it: onto a new change on the target's tip once it
landed, or onto the queue's rebase, with your edits since. Until then those
edits aren't recorded, and the commands that build on the working copy
refuse. `pull` also rebases the working copy onto its target's tip once it
moved. Where edits overlap, the working copy keeps your lines. Run
`origin conflicts --json` to see the alternatives.

Every node keeps an op log of what it did: records written, landings left
waiting and working copies moved, numbered in order. `origin undo` only
moves the working copy of the workspace it runs in back to where it was
before its latest operation; records and targets stay as they are, so an
undone landing still landed. `origin watch` prints events derived from the
op log, one a line starting with a cursor: `statement.issued`,
`revision.created`, `target.advanced` and `check.requested`. `--kind`
takes an event name or a statement kind (`core.blocked`, `ci.*`), and
`--since` resumes after a cursor.

A repository can have one remote, a server or another repository's path,
shared by its workspaces. A clone holds the chains of the targets it
follows, `policy` and one other, verified against their authorities' keys,
and the records of the changes it knows, which each `fetch` brings as they
move: it asks the remote's events what moved since the last fetch, so a
fetch that brings nothing is quick however long the history. It fetches
snapshots only when a command reads them, starting with its target's tip.
`push` shares revisions, their files and statements, and refuses a change
the remote has a newer revision of, even one pushed while it sends:
`fetch`, then `converge` it. A statement that needs one the remote lacks
stays, and the push says so. A landing is decided on the evidence the
remote holds when it's tried: send a statement together with the one it
supersedes, as `push` does, or a landing waiting on the first may take it.
`land`, `land --from` and `target
new` go to the remote's queue for every target the remote has, after pushing
what lands, and `watch` long-polls the remote's events (`--local` for this
node's). Fetching never changes your files; `pull` then moves the working
copy onto its target's new tip, like a landing elsewhere does.

Changes are named by a unique prefix of their id, or `@` for the working
copy's. A revision is `@`, a change (for its head), or a unique prefix of
the revision's id. Origin keeps your random local ID and node key
in `$ORIGIN_CONFIG_DIR`, or else `origin` in `$XDG_CONFIG_HOME` or `~/.config`.
Explicit `user` and `node` values in `config.toml` are stable encoded IDs.
A signed-in remote's principal takes precedence over the local `user`
for work in that clone, including local CI results. The first command that
records work with a new token contacts the server to identify its holder.
Later commands with that token can record work offline. After an anonymous clone,
run `origin login` to adopt unshared local work. Configure the token to
send each server under `[tokens]`, by its URL. For example, for
`origin clone https://origin.example.com/team/demo`, use
`"https://origin.example.com" = "<token>"`. Include the scheme, port if
specified, and any path prefix before the repository name. Leave credentials,
queries and fragments out of the URL. `$ORIGIN_TOKEN` overrides the
configured token for every server. See
[the design](docs/design.md) for the model.

## Plugins and CI

`origin <name>` runs `origin-<name>` from `PATH` when `<name>` isn't a
built-in command, with its arguments; its output and exit code are the
command's. Run in a working copy, it passes the plugin `ORIGIN_BIN`, its own
executable, `ORIGIN_REPOSITORY`, the directory holding the repository's store,
`ORIGIN_REVISION`, the working copy's last recorded revision, and
`ORIGIN_REMOTE`, the remote, if there's one. A plugin that needs the edits made
since runs `"$ORIGIN_BIN" record`, which records them and prints
`<revision> <principal>`. Plugins use the CLI or the public API of a server
over HTTP, or for a local path, the same service in-process.

### Try the Rust merge plugin

Build both binaries and put them on the same path. In a working copy
where two changes added different fields to the same struct, try

```sh
cargo build -p origin-src -p origin-merge-rust
export PATH="$PWD/target/debug:$PATH"
origin pull
origin conflicts --json
origin merge-rust --dry-run
origin merge-rust
origin diff
```

[`origin-merge-rust`](apps/origin-merge-rust) combines independent
insertions at the same line in Rust files. It recognizes named fields,
inherent methods and simple top-level items, including documentation
and attributes. It checks that removing the added declarations would
restore the original Rust syntax tree. It skips edited drafts,
name collisions, field additions to structs with `repr` or `cfg_attr`,
and unsupported syntax. It checks method names across inherent impls
with the same final type name, ignoring generic arguments. Each accepted
file becomes an ordinary successor revision. Review and test the result
before landing.
The plugin does no type checking and never runs during landing.

### CI

[`origin-ci`](apps/origin-ci) reads the checks from
`checks.toml`:

```toml
[checks.test]
command   = "cargo test"
inputs    = ["src", "Cargo.toml", "Cargo.lock"]   # the whole snapshot by default
toolchain = "rustc -V"                            # its output is hashed

[checks.links]
command  = "lychee docs"
inputs   = ["docs"]
external = true          # reads the network: never promoted
```

Each check runs in a checkout of the revision of its own, removed
afterwards, and issues a `ci.<name>` statement: `pass` if the command exits
with 0, with the last 64 KiB of its output as the payload, declaring its
inputs, `checks.toml` always among them, command and toolchain output, so
its result is promoted to every revision where they're the same. A check a
result of the same issuer already covers, ran or promoted, is skipped.
`origin ci run` reads the checks from the revision it checks. A worker
reads them from the tip of the target being landed on, never from the
candidate, so a change can't redefine the checks that guard the target: an
edit to `checks.toml` takes effect once it has landed, after passing the
checks in force. The worker's results declare the target's `checks.toml`
among their inputs, not the candidate's, so a candidate that restores an
older one doesn't bring back the results of the older checks. Nor are
results promoted from one target to another,
whose checks may differ: landing a target on another runs the checks of
the one it lands on. A target without a `checks.toml` gets no
answer from the worker.
Each command runs in a process group of its own. On Linux, what it leaves
running in that group is killed once it ends, or if the run was killed, by
the next run; a process that leaves the group escapes.
On macOS, where origin can't tell which processes are still the check's,
nothing a check leaves running is killed, so stop it yourself. The
landing queue promotes results without running the toolchain command, so
new tools with unchanged inputs don't stop old results from being
promoted: pin the toolchain in an input, such as `rust-toolchain.toml`.
`origin ci run` checks a revision of this repository as you, and fails if a
check fails. `origin ci exec <name> [--rev <rev>] [--inputs <path>...]
[--toolchain <cmd>] [--external] -- <command...>` runs a command as the
check `ci.<name>` the same way, in a checkout of the revision, with the
command as its definition: always, even if a result covers it, superseding
your previous result of that kind. `origin ci worker` answers a remote's `check.requested` events
with a token of its own, such as one from `origin token issue --scope "read
/" --scope "annotate ci.*"`: its statements land what waited for them. When
it starts, once the remote is back after going away, and every minute, it
also answers every landing that waits for a check it hasn't run, so no
check is lost to a missed event, a restart or a failed run. Its checkouts
live in `$XDG_STATE_HOME/origin-ci/` (or `~/.local/state/`).

## Permissions

What each user may do lives in `policy.toml`, so changing it is a landing
on `policy`, which only `admin` may make:

```toml
[grants]                       # capabilities: annotate, land, admin
"group:maintainers" = ["admin", "land *", "annotate review"]
"group:runners"     = ["annotate ci.*"]

[[paths]]                      # path access: none, read or write
path   = "secrets"
grants = { all = "none", "group:maintainers" = "write" }

[[paths]]                      # CI's checks: only maintainers redefine them
path   = "checks.toml"
grants = { all = "read", "group:maintainers" = "write" }
```

Under a path, the most specific rule that mentions you decides, and paths
no rule mentions you for are writable. Without `[grants]`, everyone lands
on every target but `policy` and issues every kind of statement. Content
you may not read never reaches your clone: those files are missing from
the working copy and stay as they were in your revisions, and fetching
restores them once you may read them. Revisions that only change what you
can't read, and the statements about them, are hidden from you, and you
may not issue statements about them, nor promote their results. Reading
nothing hides the repository whole. You may only push revisions that
change paths you write, and land what changes only paths you write. You
may take over someone else's change, and hand it on: where you can't
write, your revision must do exactly what theirs did, the same files
changed from the same contents to the same ones, with exactly the same
conflicts unresolved, on the same change below, and a new change lists
there only those of the revision it's on. Only a new change gets a root
revision. Anyone who reads a change, even with a token that only reads,
may still copy its head as it is: the change then diverges until someone
converges it again. The statements you push need their kind's `annotate`, promotions
included, but for the reserved `core.*` kinds, which come only from whom
core names: `core.abandon` from the change's creator, who made its root
revision, or an `admin`, so you can't abandon a change you took over;
`core.blocked` and
`core.divergent` from a node. Each user of a clone, and each scope of their
tokens, keeps their own rights on the remote, as of their last fetch, so
workspaces of one clone can act for different users, or agents.

`origin token issue --scope <capability>... --ttl <period>` asks the remote
for a token acting for you with a narrower scope, such as `write src`,
`read /`, `annotate ci.*`, `land main` or `admin`; the server verifies it
without storing it. A server's operator signs one for any principal with
`origin token issue --config origin-server.toml --as user:agent-1 --scope
...`. A token never grants more than its principal's rights, lasts at most
7 days, and a token issued with a token expires with it. A landing that
waits is retried for its submitter when its evidence arrives, until their
token expires: then `origin land --status` says so, and it waits for
someone to land it again.

Landing, pulling and converging combine independent edits to the same
text file by line. At each overlap, `pull` and `converge` keep your lines
in the working copy. To see both sides inline, use `origin pull --markers`
or `origin converge <change> --markers`. Binary conflicts keep one side.

In either mode, the snapshot holds the alternatives and landing stays
blocked. Run `origin conflicts --json` to review the inputs, edit the
files as needed and run `origin resolve <path>...` to accept the result.
Saving or deleting a file alone leaves it unresolved.

## Building from a target

A build system needs the files a target accepted, and nothing else:

```sh
export ORIGIN_TOKEN=...   # a token that only reads: `origin token issue --scope "read /"`
origin export https://origin.example.com/team/demo /builds/1/src
```

`export` writes the tip of `main`, or of `--target`, to a new directory and
prints the acceptance's id. If it succeeds, record that id as what was
built. Pass it back as `--acceptance <id>` to export the same files again,
however far the target has moved. `--repository <id>`, the ID
`origin repo create` prints, refuses another repository served under the
same name.

The directory holds the snapshot's files, with no `.origin`, history or
local repository. It appears once every file is written, and its parent
must exist. If the token may not read every file, or anything else fails,
nothing appears there. A killed export can leave a `.origin-export-*`
directory beside it, which is safe to delete. Like every `origin` command, it
keeps your configuration in `~/.config/origin`: set `ORIGIN_CONFIG_DIR` to a
writable directory where a build has no home.

In Rust, `origin-client` does the same without the `origin` binary:

```rust
let repo = Client::new("https://origin.example.com")?
    .with_token(token)
    .repo(RepoName::new("team/demo")?)
    .pinned(repository);                          // the ID to expect, from `Repo::identity`
let export = repo.export(&TargetName::MAIN, None).await?;   // or Some(id)
let built = export.id;                            // record this acceptance
tokio::task::spawn_blocking(move || export.write_to(Path::new("/builds/1/src"))).await??;
```

An export stays on its acceptance once fetched. It is held in memory until
written.

## Serving

A server is a node of its own, hosting repositories without a working
copy, and the authority of their targets: it runs their landing queues,
and packs their small objects once a few thousand pile up loose.

Choose the name clients use in the `[repos]` section of `origin-server.toml`.
Each key is a repository name and its value is the store's path on the
server. You can choose them independently.

```toml
listen = "127.0.0.1:7878"
node = "hosted"          # the server's node name
key = "node.key"         # its secret key, created if missing

[repos]
"team/demo" = "stores/42"

[tokens]                 # static tokens, by principal
"user:alice" = "a long random secret"
```

From the directory containing `origin-server.toml`, create the store and
start the server.

```sh
origin repo create stores/42 --admin user:alice
origin serve
```

Both commands accept `--config <file>`. Paths in the file are relative
to that file. Here, `--admin user:alice` lets Alice change the policy
over the API. Omit it to leave policy changes to the server's operator,
who can land them through the repository's path.

On the client, choose a new or empty directory for the clone.

```sh
origin clone http://127.0.0.1:7878/team/demo my-work
```

Omit `my-work` and the clone defaults to `demo`, the last part of the URL.
Either way, the server still knows the repository as `team/demo`.

To serve the same store under a bare name instead, use `demo = "stores/42"`
in `[repos]` and clone `http://127.0.0.1:7878/demo`. The two names are
distinct. Each part accepts ASCII letters, digits, dots, underscores and
hyphens and cannot start with a dot.

A clone remembers which repository it came from. If it moves, run
`origin remote <new-url>` in the clone. The next connection checks that
the new address still serves the same repository. If the name was reused
for another repository, clone that one into a separate directory.
Upgrade the server and CLI together. Layout v1 requires timestamped records
and tagged signatures. To keep files from an unversioned prototype, export
them with its original binary and import them into a new repository.
See [repository identity](docs/design.md#repository-identity) and
[on-disk layout](docs/design.md#on-disk).

With a proxy prefix, the last two URL segments normally name the repository.
Use `https://host/proxy/team/demo` for `team/demo` and
`https://host/proxy//demo` for bare `demo` on the same server.
[Configure the proxy](docs/design.md#remote-transport) to strip `/proxy`
before forwarding requests to Origin.
For an existing bare clone behind that prefix, run
`origin remote https://host/proxy//demo` before syncing.

For HTTPS, keep `origin serve` on loopback and put a reverse proxy in
front of it. Configure the proxy to terminate TLS with a certificate your
clients trust and forward `/api/v1/` to `http://127.0.0.1:7878`, preserving
the path, query, request body and `Authorization` header. Allow large
uploads and long polls. Use the final HTTPS URL directly. The SDK and CLI
do not follow redirects. Plain HTTP sends tokens and content in the clear.

The HTTP API, under `/api/v1`, puts records in batches, if the changes
they revise are where the client saw them, and fetches them by id, walks
snapshots for the trees and blobs a client lacks (the only way files leave
a server), in parts of at most 64 MiB each way, compares the records of
changes, lists statements,
revisions, targets and their logs, lists the directories and reads the
files of a target's tip or any revision, without its history, issues
scoped tokens, lands changes and targets, and streams
events by long-poll: `GET
/api/v1/repos/<name>/events?cursor=<n>&wait=30s` answers as soon as there
are events after the cursor, with a JSON batch, the next cursor, and the
generation of the op log it's of: pass it back as `generation`, and a
cursor of another log, such as from before the repository was restored,
is refused as expired.
[`docs/openapi.json`](docs/openapi.json) describes it, and
[`origin-client`](crates/origin-client) is its Rust SDK. Callers send
`Authorization: Bearer <token>`; without one, they are anonymous, and only
read what everyone may.

## Development

```sh
just             # format, lint, test, and audit dependencies
just bench       # micro-benchmarks
just bench-git   # origin against git, with hyperfine (docs/benchmarks.md)
just replay-merges  # compare three-way file merges with git and Cargo history
just openapi     # rewrite docs/openapi.json after changing the API
just serve       # run `origin serve`
```

The first replay fetches a pinned Cargo history into the target directory.
It reads blobs directly and compares both side orders with the committed
result and `git merge-file`. It skips renames, additions, deletions and
binary files.

rustup installs the toolchain `rust-toolchain.toml` pins. The minimum
supported Rust version is the `rust-version` in `Cargo.toml`.

The T3 Code action in `t3.json` runs `just settle-worktree` when a thread
settles. It uses `flock` to remove intermediate Cargo files from idle build
profiles in the linked worktree's `target` directory. It skips the main
checkout and leaves all output in place if `flock` is unavailable.
