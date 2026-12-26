# Origin design

Origin is version control for repositories that many people, agents, CI
runners and review bots read and write at the same time. This document
describes the model the v2 prototype implements. Ideas planned for later are
listed at the end.

## Principles

- **Zero infrastructure for small projects.** A solo project needs the
  `origin` binary and a directory, nothing more: no server, no account, no
  database. The repository lives in `.origin/`. The user's identity and node
  key live in the user's config directory.
- **The same model at every scale.** A monorepo with a thousand agents adds
  machinery underneath, not different concepts.
- **Performance and reliability come first.** Every hot path has a
  benchmark, and every write survives a crash.
- **A small core of generic primitives.** Plain `origin` is the CLI and the
  server. Everything else (CI, review UIs, semantic diffs, integrations) is a
  plugin built on the same public API. The first plugin is `origin-ci`.
- **Order only what needs ordering.** The only things with an order are the
  landings on each target. Everything else is an unordered set of immutable
  records.

## Vocabulary

| Term | Meaning |
|---|---|
| **Snapshot** | An immutable tree of files, content-addressed with BLAKE3. |
| **Change** | One piece of work, such as "add retries to fetch". It keeps a stable id while it evolves. |
| **Revision** | One immutable version of a change: a snapshot, the base it was made on and a description. |
| **Statement** | An attributable claim about an immutable record: a CI result, a review, a conflict, an abandonment. Annotations are statements. |
| **Attachment** | The bytes of a revision's description or a statement's payload. It has its own hash domain, so it can never be confused with a file. |
| **Target** | A long-running, ordered line of history: `main`, `staging`, `release/v3`, a months-long overhaul, or `policy`. |
| **Acceptance** | One landing on a target: what landed, the resulting snapshot and the evidence relied on, signed by the target's authority. |
| **Authority** | The single node that orders a target's acceptances. |
| **Node** | One running copy of a repository with its own key: a laptop, an agent's machine, a CI runner or a hosted server. |
| **Principal** | Who acts: `user:<name>` or `node:<name>`. Policies also name `group:<name>`. |
| **Workspace** | A working copy. Several workspaces can share one repository's store. |

Everyday work happens in changes, not branches. A stack is a chain of changes,
each based on the one below. Targets replace branches only where a long-lived,
ordered history is wanted.

## Records

The shared state of a repository is a set of immutable, content-addressed
objects. Each encoding starts with a kind byte, and an object's id is the
BLAKE3 hash of the whole encoding, so two kinds can never share an id.
Encodings are canonical: little-endian integers, length-prefixed strings and
lists, and no trailing bytes.

| Kind | Holds |
|---|---|
| Blob | A file's content. |
| Tree | A directory: names, entry kinds and ids. |
| Revision | One version of a change. |
| Statement | A claim about another record. |
| Acceptance | One landing on a target. |
| Attachment | A description or a payload. |

Encodings in detail:

- A blob and an attachment are their content, as is. An attachment is a
  separate kind so that no record can carry a file's content as its
  attachment: someone who may read a record may not read every file.
- A tree is its entries.
- A revision, statement and acceptance are their fields in declaration order.
  Integers are little endian, ids are their raw bytes, names and paths are a
  `u32` length then UTF-8, lists are a `u32` count then the items, and options
  and enums are a tag byte then the value.

Each record has a UTC timestamp in milliseconds since the
Unix epoch, encoded as a little-endian `u64`. JSON carries this value as a
decimal string to preserve all 64 bits. A revision or statement
reports its author's clock. Push and fetch accept old offline work and refuse
times more than five minutes ahead of the receiver. A promotion records
the time of promotion, which can differ from its original. Retention
still uses the time the node stored the statement. An authority signs
the later of its clock and the previous acceptance's time on that target.
Blob, tree and attachment encodings have no clock.

The [canonical vectors](../crates/origin-shared/src/object/vectors.txt)
give the full BLAKE3 ID and hexadecimal bytes of each
[sample](../crates/origin-shared/src/object/tests.rs), in order.

Before 0.1.0, formats may change without a migration. Origin 0.1.0
sets the compatibility baseline. Newer clients must read its history.
After that, format changes require a 0.x.0 release. Patch releases keep
the format unchanged. Storage migrations must preserve the original
record bytes, IDs and signed history.

Every revision carries a work tag after the author's timestamp.
Tag `0` records a snapshot alone. Tag `1` introduces a version 1 recipe
with the input tree ID, the plan digest and a list of steps. Positions
and lengths are little-endian u64 values. Path keys are BLAKE3 digests
of the repository paths. A write references the result entry, a move
or rename names both paths, and a resolution references a byte range
in the result. When a rebase follows a rename, the move also keeps
the original pair of path keys. File contents stay in the snapshot.

Upgrade readers before sharing a new recipe version. A client reading
a newer recipe asks for a client update. A server rejecting one on push
asks for a server update.

```rust
/// One immutable version of a change.
struct Revision {
    change: ChangeId,               // random 128-bit id, stable for the change's life
    predecessors: Vec<RevisionId>,  // the revisions this one evolves from
    base: Base,                     // an acceptance on a target, or another revision
    deps: Vec<RevisionId>,          // reserved; stacks use `base` today
    snapshot: TreeId,
    description: AttachmentId,      // the intent, written for humans and agents
    author: Principal,
    timestamp: Timestamp,
    work: Work,
}

/// An attributable claim about another record.
struct Statement {
    subject: RecordId,              // a revision, an acceptance, a snapshot or a statement
    kind: Kind,                     // dot-separated: "ci.test", "review", "core.conflict", ...
    verdict: Option<Verdict>,       // Pass | Fail | Neutral: the only field core interprets
    issuer: Principal,
    inputs: Option<Inputs>,         // what the claim depended on (see promotion)
    payload: Option<AttachmentId>,  // free-form, defined by whoever owns the kind
    supersedes: Option<StatementId>,// only a statement from the same issuer
    promoted_from: Option<StatementId>, // set on a promotion: the original result
    timestamp: Timestamp,
}

/// One landing on a target. The authority's ed25519 signature over the
/// encoding follows the body.
struct AcceptanceBody {
    target: TargetId,
    seq: u64,                       // 0 for a target's first acceptance
    prev: Option<AcceptanceId>,     // None exactly when seq is 0
    state: TreeId,                  // the target's snapshot after this landing
    landed: Vec<Source>,            // a revision, or another target's acceptance
    evidence: Vec<StatementId>,     // the statements the policy relied on
    policy: Option<AcceptanceId>,   // the policy in force; None only for policy's first
    timestamp: Timestamp,
}
```

**Why no global log.** A single ordered log of every operation needs one
sequencer, which offline nodes can't reach. It also breaks partial
replication, because a filtered log no longer verifies. Logs per actor fork
whenever one key is used on two devices or a crashed agent restarts.
Unordered records avoid both problems. Writers never contend, offline work is
free, and a node can hold just the part of the repository it needs.

**What we accept in exchange.** No node can prove it holds *every* statement
about a revision. This doesn't matter in practice. A check that matters
eventually runs, and its result then reaches the nodes that care. An
acceptance always lists the evidence it relied on, so the reason for every
landing can be verified.

## Changes

The working copy is always on a revision of the current change. Every command
snapshots it first, so there is no `commit` and no staging area. `.origin` and
`.git` are reserved names, never stored. So is every name a case-insensitive
file system takes for one of them, such as `.Git` or `.ori` U+200D `gin`.

A snapshot alone is a **draft**: the files as they are, which commands that
only read the working copy (`status`, `diff`, `show`, `log`) show without
recording anything. A command that shares or reshapes the change (`describe`,
`new`, `edit`, `push`, `land`, `pull`, `converge`, `resolve`, `abandon`,
`annotate`, `undo`, `workspace new`, `record`) first records the draft as a
new revision of the change, if it changed. A change's history then holds the
points that mattered, not every command run while editing.

- **Starting and editing.** `origin new` starts a change, on the working copy
  or on a target with `--on`. `origin describe` updates the intent, and
  `origin edit <change>` moves the working copy to another change.
- **Revising.** Editing, rebasing or handing a change to another agent
  creates a new revision of the *same* change. Reviews, check results and
  history stay attached to the change across all of them.
- **Divergence.** Two revisions made from the same revision give a change two
  heads. This is a normal state, not an error. The node that notices it
  (locally after a save, the server on a push, a client on a fetch) issues a
  `core.divergent` statement, which fires an event. `origin converge <change>`
  merges every head into one revision. The landing queue never lands a
  divergent change.
- **Pushing.** When a node is online, a push first compares the change's
  heads with the remote's and refuses a stale change before uploading
  anything. The upload itself carries the heads it expects, and the server
  checks them atomically as it publishes, so two pushes can't fork a change.
- **Failed approaches** are kept, not deleted. `origin abandon --reason "..."`
  issues a `core.abandon` statement. The revision stays available, so the next
  agent can see what was tried and why it failed. Origin doesn't store agent
  transcripts. The descriptions of revisions and abandonments hold the useful
  part.

### Conflicts

`origin land`, `origin pull` and `origin converge` apply both sides' edits
to the common base. They skip identical trees, descend into directories
and compare regular text files by line, including each line's ending.
Origin combines edits to distinct line ranges, including adjacent
replacements, and applies the same edit once. Around repeated lines,
Origin keeps lines in position when that preserves as many matches as
shifting them. If a region around repeated lines grows or shrinks by
more than one line, or both ends give equally good matches at different
positions, Origin keeps the region together. It aligns insertions and
deletions of identical lines at the end of the run. Removing a copy
while the other side adds one requires a decision. Other edits that
change the line count can include adjacent lines that also appear in
the edit. An insertion never reaches back before its gap, so appending
a function can merge with an edit to the preceding function even when
both end alike. Deleting one of two functions with identical bodies can
still conflict with an edit to the other.

Different insertions at the same gap normally conflict, as does appending after
the other side removed the preceding newline. When adjacent edits both
add lines, the diff cannot always tell which lines belong to a replacement
and which are insertions at the shared gap. If the two edits cannot be
reconciled, Origin marks both in full so you can choose the order and
keep the right number of copies. A shared prefix or suffix alone cannot establish
agreement when the overlapping edits change the number of lines. One
side may have deleted a line that the other changed. Origin keeps both
alternatives in that case too. A change to the executable bit travels
with the file.

The `origin-merge` crate isolates structural drivers. Its default `rust`
feature enables Rust. The `experimental` group is empty. A build without
drivers keeps text conflicts. Use the same feature set on clients and servers
to reproduce clean merges. Adding a driver means registering a validator
for an extension. It receives the base, insertion offset, two additions in
byte order and the full candidate. Only the common code assembles bytes.
A driver must decline unsupported syntax and limit parse work.
When combining several common ancestors into a merge base, Origin
leaves text conflicts unresolved. Structural drivers run only on the
changes being merged.

A built-in Rust driver can reconcile a single conflicting insertion in
a `.rs` file. It accepts distinct, complete fields in a named struct,
one method per side in an inherent implementation, or independent
top-level functions, type aliases, structs, enums and simple imports.
Each added field needs a name other than `_`, must occupy its own
line and must end with a comma.
For a top-level insertion both surrounding fragments must consist of
supported complete items. Origin compares names in Unicode NFC, including import aliases,
and declines glob and grouped imports. It does not
reorder existing fields, variants or functions.

Each side's group stays byte-for-byte intact. The groups appear in
lexicographic byte order, even when the sides swap places. Two names
that collide, unsupported attributes, a parse failure, a recorded
overlap or any other edit leaves the line merge in charge.

Each input side can be up to 512 KiB. Origin uses a pinned Rust lexer
and parser with a budget of 128 tokens per parsed fragment, including
nested groups. For fields and methods the surrounding file stays
outside that budget. Documentation on existing fields is allowed. Inserting a field between
a doc comment and its field still conflicts. No
installed editor, compiler, external plugin or previous resolution
changes the result. Run checks on the actual candidate. Adding fields
can break constructors and affect layout even when the syntax is valid.

When one side renames a regular file within a directory and the other
edits it, Origin carries the edit to the new name. The original blob
must occur once in the base directory and once, with the same mode,
under a vacant name on the renaming side. Origin skips this inference
in directories with withheld paths and when merging recorded conflicts.
A delete and an unrelated addition with identical contents can look
like a rename. Review the destination before landing.

The line merge does not track moves. When the diff shows a move as a
deletion and an insertion, deleting the same line on the other side
leaves the insertion in place. Repeated lines can also admit several
alignments. Review the merged text when the position of a line matters.

1. Run `origin land --status` to see which paths blocked a landing. For
   text overlaps, it shows the lines in the source, destination and base.
   A gap is named by the line that would follow it.
2. In the working copy of a change on that target, run `origin pull`.
   It keeps the clean edits and marks each unresolved overlap. You can
   also encounter these blocks when you run `origin converge`.
3. Replace each block with the text you want. Run `origin status` to
   find the remaining blocks by their opening lines. To accept an entire
   file as it stands, markers included, run `origin resolve <path>`.
4. Run `origin land` again.

A `core.conflict` statement lists each unresolved path and the content
written there. For each text overlap it also records the line ranges in
the three inputs and, for a working copy, the marked block. The
landing API returns the ranges in `hunks` for files the caller may read,
keyed by path. Lines start at one and a count of zero denotes an insertion
point.

Each text overlap has a 64-digit id, the BLAKE3 digest of the
versioned path, overlap ordinal and ordered input blob ids. A missing
side has its own empty slot. The queue and working copy agree on the id
for the same inputs regardless of marker labels. The statement stores
it before the ranges. Both boundary lines end in `[origin:<id>]`.
Keep the tags when moving a block within its file. Replace the whole
block to resolve it. A duplicate or single remaining boundary keeps
the conflict open without a reliable range. Repair the pair or use
`origin resolve <path>` after reviewing the file.

- A block stays unresolved while both recorded boundary lines survive,
  even if you move it, edit the text inside or change line endings. When
  you pull or converge, the diff treats each block as a unit. Overlapping
  blocks form a single unit. Adjacent blocks stay separate. When several
  heads disagree, blocks can nest.
- Removing a conflicted file resolves its path. Editing the entry also
  resolves a whole-file conflict. A merge can pick up a resolution of
  a shared conflict. An edit from a peer who never saw the conflict
  leaves it open. If that peer removed the file or replaced it with
  a directory or symlink, resolve the whole path. If a whole-file
  conflict affects the same version
  as an unresolved block, inspect the whole file. Origin no longer
  reports individual ranges.
- When you accept a file as it stands with `origin resolve`, another
  workspace or stacked change can pick up that resolution through
  `pull` or `converge`. Converging heads can share resolutions when they
  still have the same base as their common ancestor. A block that matches
  the accepted version byte for byte stays resolved, even if you edited
  it before accepting it. A different local edit inside the block still
  needs a decision.
- Every operation that makes a revision carries unresolved paths forward in
  its own `core.conflict`: recording a draft, `describe`, `new`, `converge`,
  `pull`, `undo` and `workspace new`.
- The statement is written before the revision, so nothing can find the
  revision without its conflicts, even after a crash.
- The landing queue refuses a revision with unresolved paths.
- Marker-like text alone never creates a conflict. Origin tracks only
  blocks listed in a conflict statement.
- By default a working copy shows both sides of an overlap between labeled markers.

  ```text
  <<<<<<< 3f1c9a2e07b4 [origin:<id>]
  our version
  =======
  their version
  >>>>>>> 8d02e5b1c4f9 [origin:<id>]
  ```

  Two different additions at one path and a deletion against an edit
  conflict as whole files. The working copy marks both text versions,
  treating a deletion as empty. For binary files (a NUL in any input),
  symbolic links, incompatible types, missing objects and withheld paths,
  the merge keeps the local side and reports the path. A conflict between
  recursive bases stays unknown until both tips agree. When the tips
  disagree and both are text, the working copy marks both versions.

  People and workers issue `core.conflict` on their own revisions. The
  queue issues `core.blocked` for a blocked landing, leaving the revision
  and target unchanged. Each retry merges again.

### Behind

After a landing, the working copy of the workspace that ran it follows its
change. If the change landed, or the target already had it, the working copy
starts a new change on the target's tip, so later edits build on what the target
has. If the queue rebased the change, the working copy moves to the rebased
revision. A queue rebase preserves the description, changes the base to
a target tip and comes from a node that held authority over the target
since that tip. If the working copy is on top of a change that landed, it
is rebased onto the tip.

Other workspaces don't move: they are behind their change until `origin pull`
moves them the same way, merging the edits made since. Where those edits
conflict, a `core.conflict` statement lists the affected paths and any
overlapping lines. Resolve each conflict before landing the working copy
(see [Conflicts](#conflicts)).

A change can move on without the working copy. Its head may land from
another workspace, or the queue may rebase it. The working copy is then
*behind*:

- `status` and `log` say so, and suggest `origin pull`.
- Commands that build on the working copy refuse until then.
- Edits made meanwhile aren't recorded, so the change doesn't fork. The files
  are never touched.

`origin pull` is the explicit catch-up. It fetches first when there is a
remote, then moves the working copy:
- onto the landed tip, if the change landed;
- onto the queue's rebase, if the queue rebased it;
- onto the tip of the target below it, if what it was stacked on landed.

In every case it merges the edits made meanwhile, with conflict markers where
they collide. No other command checks files out on its own.

### Ignore files

To keep build output and local settings out of a snapshot, put Git ignore
patterns in `.gitignore` or `.originignore` before recording a change.
This example goes in the workspace root's `.gitignore`.

```gitignore
target/
node_modules/
.env
*.log
```

To include one log in Origin, put `!/example.log` in
`tests/.originignore`. Run `origin status` to check the draft.
`tests/example.log` is included, while other new logs are skipped.

Each directory inherits the rules above it, then applies its own
`.gitignore`, then its `.originignore`. The last matching rule wins.
Patterns are case-sensitive. A leading `/` anchors a pattern to the
directory containing the rule.
A trailing `/` matches only directories. To include a new file under an
excluded directory, include its parent directories too. Origin reads
regular ignore files in this workspace only. The files themselves follow
the same rules as other files.

Rules apply to new files. Edits and deletions of files in the workspace's
recorded revision still count, even inside excluded directories. A draft
seen only by `status` or `diff` doesn't make a new file tracked. Adding
a rule cannot remove a file from earlier revisions.

Switching changes can change the rules. If `origin edit` checks out a
change without the rule for `.env`, the local file stays on disk and
appears in the next draft. Check `origin status` before recording that
draft, even when switching back. Use separate workspaces to keep local
files apart. If a local file blocks checkout, Origin leaves it in place.
Move it aside before trying again.

Rust tools that read a workspace can use the `origin-workspace` library. It
lists the same files as `origin status`, the paths changed since a base,
and whether the repository can restore a file, so a tool knows when a fix
is safe. It applies the same ignore rules and permissions, and never
records the draft.

## Statements

Statements are the one mechanism behind every annotation. Core knows nothing
about kinds beyond the reserved `core.*` ones, which each have authors:

| Kind | Who may issue it | Meaning |
|---|---|---|
| `core.abandon` | the change's creator, or an admin | The change was given up; the payload says why. |
| `core.blocked` | a node | A landing could not merge the record into the target; the payload lists the conflicting paths. |
| `core.conflict` | the revision's author | Paths left conflicted, with the content written there. |
| `core.divergent` | a node | The change has more than one head; the payload lists them. |

A change's creator is the author of its first revisions, who wrote the change,
not someone who took it over or rebased it. Reserved kinds can't be
promoted, and `origin annotate` refuses them.

Every other kind (`ci.test`, `review`, `semantic.diff`, `flaky`) belongs to
whoever issues it. Statements compose: a human can mark a failed `ci.test`
statement as `flaky`, because a statement's subject can be another
statement.

Rules:

- **Supersession.** An issuer may only supersede their own statements. A
  claim to supersede someone else's is ignored. Statements from different
  issuers never overwrite each other, so a review from Alice and one from Bob
  both stand. `origin annotate` supersedes the user's latest statement of the
  same kind about that revision, reading it and issuing the new one under a
  lock, so two run at once in one store never supersede the same one: the
  second supersedes the first. A statement issued elsewhere, in a clone or by
  a CI runner over the API, supersedes what that issuer saw, so two of one
  issuer's statements from different stores can still both supersede the
  same one. A statement is taken back by superseding it with one that has no
  verdict (`--withdraw`), which claims nothing: it never counts as evidence,
  and nothing promotes it.
- **Statements are permanent.** Reviews, check results and conflicts are
  history, and history is never deleted. Only bulky payloads, such as CI
  logs, can have a retention period, set per kind in the policy
  (`[retention] "ci.*" = "90d"`).
  - Age counts from when this node stored the statement.
  - `origin gc` drops expired payloads and keeps the statements: subject,
    kind, verdict, issuer and inputs.
  - Payloads of `core.*` statements are never dropped.
  - A payload stays while any statement whose retention has not ended refers
    to it, or while a revision's description is the same attachment (an empty
    description and an empty payload, for example).
  - `origin gc` waits for the writers holding objects, landings on `policy`
    among them, then reads the rules from `retention` and the index again.
    This way no writer refers to a payload deleted under it, and a policy
    landed in the meantime applies. If there are no rules, it returns without
    waiting or reading anything.
- **Every statement fires an event** with its subject, kind, verdict and
  issuer (see [Events](#events)).

A change that waits keeps the whole stack waiting, so a retry lands the rest
once that change can land. Landing another target works the same way, with
the source's tip merged from the newest acceptances both targets' histories
share, and the requirements applying to the merged snapshot.
- A conflict statement lists the paths that could not be merged. The
  change waits until a new revision of it merges.
- The submitter must have write access to every path the landing changes on
  the target, whatever it lands, so landing a revision made on an old
  acceptance, or another target, never reverts or deletes what they may not
  change.
- On `policy`, the policy is that of the acceptance before, never the one
  landing (`Policy::governing`). Each of the target's requirements needs a
  statement issued directly on the revision that lands. Rebasing, merging
  or resolving creates a new subject. The queue checks all requirements
  again, even for an unchanged tree or identical declared inputs.
- Each target's queue lives in `queue/<target id>/`. It holds a `lock`, taken
  while landing so landings on one target never race, and a file for each
  waiting landing, `change-<id>` or `target-<target id>`, so waiting landings
  can be listed and retried.

### Promotion by input digest

A statement is always pinned to an exact record. Carrying a check result over
to a new revision never mutates the result. Instead, a node issues a new
statement with `promoted_from` pointing at the original.

A statement can declare what it depended on:

```rust
struct Inputs {
    paths: Vec<RepoPath>,        // e.g. ["src", "Cargo.toml", "Cargo.lock"]; "" is the whole snapshot
    target_paths: Vec<RepoPath>, // read from the target the record is on, e.g. ["checks.toml"]
    definition: Digest,          // the check's command and configuration
    toolchain: Digest,           // e.g. the hash of `rustc -V` output
    external: bool,              // also depended on things outside the snapshot
}
```

Each path names a file or a directory and covers everything under it.
`paths` are read from the record's snapshot, `target_paths` from the state
of the target the record is on: a revision's is that of the acceptance it's
based on, directly or through the revisions below it, and an acceptance's is
its own. Target paths hold what's in force on the target rather than what the
record changes, such as the checks a worker runs: a candidate that restores
an older `checks.toml` doesn't match the results of the older checks.

The input digest hashes the spec, then what each path holds (absent, or the
entry's kind and id): the paths', then the target paths', each list sorted.
The spec hashes `definition`, `toolchain`, then each list as its count and its
paths, so a path read from the target never matches one read from the
snapshot. Trees are already content-addressed, so the digest costs one lookup
per path, however large the tree.

A statement is **promotable** when it declares inputs, isn't `external`,
isn't itself a promotion, isn't about another statement, and its kind isn't
reserved. Use `origin promote` or `POST /promote` to find matching results
for inspection. These results cannot satisfy a landing requirement.

It copies the latest matching result from each issuer, unless that issuer
superseded it, and only results the caller can see, so a promotion never
copies a result, or its payload, that the caller cannot read. It skips a
group if the subject already has a result of that kind from that issuer,
direct or promoted: a result that ran on the subject wins. A statement has no
snapshot, so nothing is promoted to one.

The original supplies the promoted kind, verdict and issuer. A result that ran there wins: once the record has a
statement of that kind from that issuer, a result or a withdrawal, the
promotion no longer counts, whichever came first. It is only valid if:
- its kind, verdict, inputs and payload equal the original's;
- its subject is on the original subject's target: a revision is on the
  target of the acceptance it's based on, directly or through the revisions
  below it, an acceptance on its own, and a snapshot on none;
- its subject's input digest equals the original subject's.

Results carry over within a target, never from one target to another,
whose checks may differ.

Nodes check this whenever a promotion is used or put.

For a docs-only change, `origin promote` can show matching `lint` and
`build` results if neither reads `docs`. It cannot promote `docs-test`
when that check reads `docs`. The queue still requires direct evidence
on the candidate for every required check.

Promotion is only as safe as the declared inputs. A check that also reads the
network or the environment still declares its paths, which remain useful
information, but sets `external`. Human reviews usually declare no inputs.
Results that set `external` or declare no inputs cannot be promoted.

The index groups promotable statements by kind, issuer and declared inputs, and
caches each statement's input digest, computed from its subject's trees the
first time a search needs it. Promotion never runs as a side effect of reading.

## Targets and policy

Appending acceptances to a chain: the caller verifies the signatures, since
only it knows the target's authority. The op log records the target advancing
to each acceptance, even one the store already had, such as one fetched earlier
as another target's landing. Each acceptance's `target.advanced` event comes
from that entry.

A target is a hash-chained list of acceptances with one authority. Its tip is
the target's current snapshot. Only the authority writes to the chain, and
every acceptance names the one before it. Two acceptances with the same
predecessor are an error, never something to merge: appends are
compare-and-swap.

**Policy is a target too.** `policy` holds `policy.toml`, and changing
permissions or land rules is a landing on `policy`:
- Policy edits are therefore ordered, reviewed and audited like code, with no
  extra mechanism.
- Landing on `policy` needs the `admin` capability, so an agent can't grant
  itself rights.
- A landing on `policy` is judged by the policy *before* it, never by the one
  it brings. That way a revoked key can't restore itself.
- Every other acceptance names the policy acceptance in force when it landed.

```toml
# policy.toml, in the snapshot of the `policy` target
repository_seed = "<64 lowercase hex digits>"
identity_provider = "https://accounts.example.org"

[nodes]
hosted = "ed25519:<64 lowercase hex digits>"

[groups]
maintainers = ["user:alice"]
runners     = ["node:ci-1", "node:ci-2"]

[targets.policy]
authority = "node:hosted"

[targets.main]
authority = "node:hosted"
require = [
  { kind = "ci.test", verdict = "pass", issuer = "group:runners" },
  { kind = "review",  verdict = "pass", issuer = "group:maintainers" },
]

[targets."release/v3"]
authority = "node:hosted"
require = [{ kind = "ci.test", verdict = "pass", issuer = "group:runners" }]

[retention]
"ci.*" = "90d"

[grants]
all                 = ["land *", "annotate *"]
"group:maintainers" = ["admin"]
"group:runners"     = ["annotate ci.*"]

[[paths]]
path   = "secrets"
grants = { all = "none", "group:maintainers" = "write" }

[[paths]]
path   = "checks.toml"
grants = { all = "read", "group:maintainers" = "write" }
```

The rules for this file:
- Every table is optional, and unknown keys are errors.
- An authority must be a node listed in `[nodes]` with its public key.
- A target without its own table uses `policy`'s authority and has no
  requirements.
- Without `[grants]`, everyone may land on every target except `policy` and
  issue any kind. Only the local owner is an admin.
- Every name a policy uses must be defined in it, so a typo never silently
  drops a requirement.
- With `[grants]`, each caller has only what it grants them. Only an `admin`
  may land on `policy`, so no one can grant themselves rights they lack. No one
  is `admin` unless the policy says so, except the node's own user on its
  command line.
- For a path, the most specific `[[paths]]` rule that mentions the caller
  decides, and paths no rule mentions them for are writable.

`origin init` creates `policy` and `main`. Your node is the authority, and
neither target has requirements, so a solo project lands instantly.
`origin repo create --admin <principal>` does the same on a server and names
a remote admin.

Common workflows:

- **Long-running work.** `origin target new overhaul --from main` creates a
  target, and changes land on `overhaul`. Catching up with `main` is
  `origin land --from main --onto overhaul`. The overhaul finishes with
  `origin land --from overhaul --onto main`.
- **Patching old releases.** A fix is one change.
  `origin land <change> --onto release/v3` rebases it into a new revision of
  the same change, so its history shows every target it reached.

### Repository identity

`origin init` and `origin repo create` generate a random 32-byte
`repository_seed` in the first `policy.toml`. Even two repositories with
the same rules, administrator and signing key start with different signed
policy acceptances. The ID of that first acceptance identifies the repository.
Later policy edits, including edits to the seed, cannot change it.

A rename, replica or restore keeps the same history and identity. To fork
under independent authority, create a new repository and import the desired
files. It starts a new history and gets its own identity. Copying an entire
store makes another instance of the same repository.

A clone trusts the first connection and saves the ID in `.origin/identity`
beside `.origin/remote`. When the first policy acceptance is present,
Origin checks its signature and compares its ID with the saved one.
A tip-only clone verifies the full policy chain before saving the ID.
Earlier policy records stay outside the visible log. On reconnect the
clone uses the saved ID even when its log begins after the first policy.

`origin remote <url>` changes the address and keeps that ID. Local
connections check the open store. Over HTTP, a clone reads the ID once
from `GET /api/v1/repos/<name>/identity`. The SDK appends `@<id>` to the
repository component of each subsequent API request, including after
reconnecting. The remote URL you supply stays the same. For example,
the SDK requests `/api/v1/repos/team/demo@<id>/targets` for `team/demo`.
The server returns 409 before running the operation if the name now
points elsewhere. Older servers reject `@` in names. SDK callers can
use `Repo::identity` and `Repo::pinned` for the same check.

The optional `[genesis]` table in the static server configuration maps
repository names to the IDs printed by `origin repo create`. The server
checks each configured ID before resuming work for that repository.

## Hosting repositories

Use `origin-server` to serve the same HTTP API as `origin serve`.
Pass a `RepoCatalog` and `Credentials` to `Repositories::new`, then serve
`Api::router(repositories)` on the host's runtime. The host installs the
tracing subscriber. The stock CLI supplies a static TOML catalog, a node
key and static bearer tokens. It opens each store, retries
waiting landings and starts background compaction.

The host assigns each repository a name independently of its storage path
and the directories clients clone into. For example, `"team/demo" = "stores/42"`
in the [server configuration](https://github.com/sourceorigin-dev/origin/blob/main/README.md#serving)
publishes the store at `stores/42` as `team/demo`.

The SDK appends `/api/v1/repos/<name>/<operation>` to the server base.
The name can be bare (`demo`) or namespaced (`team/demo`). Both routes
use the same handler. The catalog looks up the full name, so neither
form falls back to the other.
`GET /api/v1/repos` lists the repositories the caller can read.

For a changing catalog, resolve the name on each request. Both catalog
methods receive the caller so hosts can limit which stores they open.
Record `OriginService::repository_id()` when provisioning a store. Pass
that expected identity, the host's stable catalog ID, the current state
and an `Arc<OriginService>` to `Repository::new`. It rejects a different
store. The service caches the verified ID for its lifetime. Reuse open
handles by catalog ID across renames. Keep blocking store opens and first
verification off the async executor. Check identity and active state
before retrying queued work. Stop serving a store before replacing its
directory and open a new service afterwards.

Inside a clone, `origin ci worker` checks the clone's identity when it
uses the saved remote. An explicit `--remote` selects an independent
repository. The worker remembers that server's initial repository ID for
the life of the process. It retries outages and stops on a mismatch.
Before reassigning a name, stop its workers, drain outstanding requests
and retire the old credentials. Start fresh workers for the new repository.

- Active repositories use the caller's ordinary rights.
- Read-only repositories allow reads, including fetches that use POST.
  They report read-only rights in `whoami` and refuse pushes, promotions,
  landings, target creation and token issuance with HTTP 403.
- Suspended repositories disappear from listings and return HTTP 404.
- If the catalog lookup fails or the server cannot read the policy to
  check visibility, all callers get HTTP 503 and can retry. Listings log
  and skip entries that fail the visibility check. The router keeps no previous
  catalog answer. Visibility checks can use a cached policy. If the policy
  blob later becomes unreadable, an operation that needs to read it again
  can return HTTP 500 while the repository remains listed.

An async `Authenticator` returns a `Caller::Principal`. Supply a `Scope`
to narrow the principal's policy rights and set an expiry. Reject a bad
token with `AuthError::Invalid` (401) and report a temporary provider
failure with `AuthError::Unavailable` (503). With
`Credentials::external`, the host checks every bearer token, including
those starting with `origin1.`, and the server cannot issue tokens.
With `Credentials::new`, supply the public key for the node serving the
repositories. If it differs from a repository's token signing key, token
issuance returns HTTP 503. Requests without credentials are anonymous.
The HTTP handlers and in-process remotes both call the same
`origin-repo` service, which checks permissions and runs the queue.

### Pull without markers

Use `origin pull --structured` on a conflict-free change directly on a
target. Origin incorporates independent edits and keeps your text at
overlaps. It records the provisional range, the source revision and the
target acceptance in the conflict statement. Even when the file looks
unchanged, landing still waits for your decision.

Run `origin conflicts --json` to see the three strings in each overlap's
`inputs` array in base, local and target order. Here `expected` hashes
the provisional bytes. Set `replacement` to the desired text for every
overlap in a selected file and use the plan below. To accept local text,
copy `inputs[1]`, even if it is empty. Files can be decided separately.
Editing a provisional file or converging overlapping decisions from
different target tips invalidates the file’s ranges. `origin conflicts`
skips that file and still lists decisions for other files. Inspect the
manual edit and run `origin resolve <path>`. Use that command
also for whole-file decisions such as keeping a deletion or resolving a
non-UTF-8 file. If a stacked change edits a provisional file, pulling
the parent’s resolution can combine the text but cannot restore the
invalidated ranges. Inspect the result and accept the path explicitly.
A structured pull still uses the normal workspace and landing queue.

### Reuse a resolution

Run `origin conflicts` to read each block with its path, location and
short ID. A missing or duplicate boundary leaves the conflict open.
Origin warns about the damaged tags and lists the other blocks. Repair
the tags or inspect and accept the entire file with `origin resolve <path>`.

1. Run `origin conflicts --json > /tmp/choices.json` from the workspace.
   Keep the output outside it. It lists each tagged block's path, id,
   digest of the marked bytes (`expected`) and a null `replacement`.
2. Read the blocks in the working copy. Set each chosen replacement to
   the complete text, including its final newline. Use an empty string
   to delete a block. Leave other entries null. If one block contains
   another, choose only one of them. Replacing the outer block can
   resolve both. Replacing only the inner block leaves the outer one open.
3. Run `origin resolve --plan /tmp/choices.json`. Origin checks every
   selected block before checkout, records a revision and prints the
   digest of the choices, sorted by id.
4. To apply the same choices in another workspace of this repository,
   run `origin resolve --plan <digest>`. To reuse a fetched revision,
   run `origin resolve --plan rev:<revision-id>`. This reads the
   replacements from the revision's files and checks the plan digest
   and every conflict before applying anything. Select a revision whose
   author and checks you trust. You can also pass the JSON explicitly. Keep it private if it contains private
   code. The repository saves selected choices under `.origin/resolutions`
   locally. A merge never consults that directory implicitly.

A block may move within the file. Changing its contents or labels
invalidates a choice. Duplicate, missing, overlapping or stale choices
stop the whole plan. Inspect `origin conflicts` again before retrying.
Use `origin status` for whole-file conflicts.

### Reuse a resolution up a stack

From the lowest conflicted change, run
`origin resolve --plan choices.json --through <tip>`. A digest or
`rev:<revision-id>` works too. Pick the top change or revision explicitly.
Origin follows its bases back to this exact revision, leaving siblings alone.
First record any local edits. Each selected block must still have the same
ID, path and digest in every layer. A mismatch stops the command before
it publishes any resolutions. Each layer must be an unlanded, unique head.

Origin records a successor for each layer, rebasing each child onto the
resolved parent. The checkout stays on the lower change. Use `origin edit`
to inspect the tip. Other workspaces stay on their previous revisions.
On `pull`, a clean workspace on a rebased child follows its unique head
before checking whether the parent landed.
Each new candidate needs its own checks when it lands.

If a crash interrupts publication before the last successor is stored,
recovery restores the original checkout. Once the last successor is
stored, recovery finishes the move and the conflicts may already be resolved.
After a write failure, retry the same plan from the original bottom
revision with the original tip revision ID. Origin reuses an unlanded
successor only if its revision (apart from the timestamp) and remaining
conflicts match the requested result exactly. A different edit or a
divergent head stops the retry.

### Review operations

Run `origin show --operations [revision]` or add `--json`. A change ID
selects its unique head. Without an ID the report includes workspace edits.
The report separates recorded steps from inferred transfers. Recorded
steps describe the author's plan relative to its input, which can include
earlier draft work. A move's `before` is the gap in the input file. Other
edits in a batch can shift the moved text in the output. Unsaved edits
suppress the recorded section. The file
list always describes the visible net changes from the revision base,
including file kinds and the enclosing old and new ranges of text edits.

For review, Origin pairs unique deletions and additions of identical files
with the same mode, including across directories. It also pairs a single
contiguous deletion with a single insertion of identical nonblank text.
Repeated lines that admit several positions and competing matches stay
ordinary file changes. These hints never affect replay, checks or landing.
Inspect the diff to verify the result, especially for untrusted plans.

### Submit edit operations

Run `origin operations > /tmp/edits.json` in a workspace. This saves the
draft and returns its tree id in `base`. Keep that id and fill in the
`operations` array. For example, to move lines 4 through 9 into a new
file, rename another file and insert a module declaration, use this array.

```json
[
  {"op":"move","from":"parser.rs","range":{"start":4,"count":6},"to":"syntax.rs","before":1},
  {"op":"rename","from":"tokens.rs","to":"lexer.rs"},
  {"op":"replace","path":"lib.rs","range":{"start":1,"count":0},"text":"mod syntax;\n"}
]
```

Run `origin apply /tmp/edits.json`. Agents can also call
`Workspace::apply` with an `OperationPlan`. Operations run in order,
each on the preceding result. Positions count whole lines starting at
one. To append, insert before the line past the end. To delete, replace
a nonempty range with an empty string. A move crosses files and leaves
the source file in place, even if empty. A rename requires a vacant path.
Resolve any conflicts first.

A stale tree stops the plan. To carry an edit inside the moved lines,
use `origin apply --rebase /tmp/edits.json`. The plan must start from
the recorded revision's tree, one of its predecessors or its base.
Each file can appear only once. A rename carries the current contents. A move requires the exact
old prefix and suffix, takes the nonempty text between them and requires
an unchanged destination. Insertions at either boundary travel with the
move. A replacement requires an unchanged file. Review the result with
`origin diff`, especially when repeated lines admit several alignments.

When that recorded revision is based directly on the merge base,
`pull` and the landing queue can also carry a concurrent edit through
its moves or renames. They verify the source and destination against
the recorded snapshot before using the operation. This requires full
read access and an unchanged destination. If a three-way merge would
restore moved or renamed content at the destination while leaving the
target's removal at the source unchanged, the destination needs an
explicit decision. This applies even when the target edited other
lines in either file. When lines repeat, Origin checks whether a shortest
line diff can remove the moved range. An edit to a separate copy can
still merge. An unrelated draft edit does not prevent replay.
If a draft changed the source, Origin checks where each moved line
could have come from in the base. It compares the source before and
after the move. If the target could have deleted a moved line, Origin
asks for a decision. A line both sides already deleted before the
move need not cause a conflict. When several copies could account
for that deletion, Origin compares the order and number of copies
that could have survived on each side. It compares only copies that
both sides could have deleted, separately for each run of those lines.
An extra call in one function cannot cancel out a missing call in
another. Deleting a distant function need not cause a conflict just
because it has the same closing brace.

Removing the moved block can change which copy the surrounding lines
match. If a base line that could not match the draft now matches a
line left from the draft, Origin asks for a decision before restoring
the disputed text at the destination. A line brought in by a pull,
such as a temporary blank line, does not count as a draft line.
Within the run of lines that could have been dropped around the
disputed deletion, Origin also checks for a line that every shortest
diff now keeps. It checks both the original and rebased results.
A separate reorder beyond a line the draft necessarily kept does
not affect this check.

Origin also checks lines the draft replaced before the move.
For example, reindenting a function and moving it into an `impl`
still conflicts if the target deleted it.
This check ignores LF and CRLF line endings and applies even when
the draft changed the destination. Replacing the source with a binary
file, symlink or directory counts as removing its text. A recorded
rename needs a decision at the new path if the target deleted the
original file or replaced it with a directory or symlink. This also
applies when the draft edited the file before renaming it.

With full read access, a clean pull or queue rebase keeps a move if
either path still differs from the target. It keeps a rename only when
both paths changed. If the target independently added the source file
and the rebase leaves it intact, only the destination is added.

When the tree merge follows an exact rename of either file in a move,
the move follows that file to its new path. This includes a source that
looks unchanged because the draft added the lines it then moved out.
It also includes a destination that looks unchanged because the move
put back the lines the draft removed.
Deleting the moved lines still requires a decision at the destination,
even after it changes name.
Positions refer to the original input. If the target advances, Origin
checks the transfer against the new base. If a pending move picked up
an edit from the target while waiting for CI, deleting the edited line
still requires a decision. Origin checks which lines the rebased change
removed from the source and added to the destination. If the draft
edited a line before moving it, Origin also checks the version of
the source the draft started from. If the target and the pending
change both remove a line, Origin checks whether the draft could have
replaced that text with a moved line.

For example, a draft moves one function and both sides delete
another. If their positions distinguish the closing braces, the
shared `}` alone need not cause a conflict. After a rebase, repeated
lines can still require a decision. If the target adds a copy of the
function and later deletes the moved line from the original, Origin
checks the removal in the rebased source even when the destination
still contains exactly the recorded insertion. A series of clean
pulls can also leave the source back at its original contents while
the pending move now removes a different copy. Origin checks which
copy the pending change removes.

If the target changed the destination, Origin checks whether the
merge would remove a second copy of the moved text while combining
two insertions into one. For example, two agents move identical calls
from different files to the same spot. Removing both calls and inserting
just one requires a decision, even if an agent also adds a helper
elsewhere in the destination. Origin checks moves into the same
destination since the pending change's base, including moves that
arrived when one target caught up with another. If the destination was
renamed without changing its contents, Origin follows the name back
through consecutive snapshots. A move into a temporary name counts
even if the file later returns to its original name. Another file can
then use that temporary name without inheriting the move. When two
files with identical contents change names together, recorded rename
pairs distinguish them. Without those pairs, Origin checks all matching
destinations.
An unrelated landing before or after a move does not hide it. During
pull, a lazy clone fetches missing acceptances and revisions along these
paths. A previous landing of another target includes every move through
that target's sequence number at the time. Origin can stop there.
When Origin finds where the incoming target forked, it can skip
earlier history on the target it forked from. Indirect landings can
require more history. To trace renames, a lazy clone can fetch the
snapshots between a move and the tip without following the other target.
If a required record is unavailable, replay stops.

A child already includes its parent's move.
Landing that parent, even after a rebase, does not create a competing move.
The same holds when a peer records the same transfer and the source
and destination match in both bases and both drafts. The peer may
have rebased over unrelated edits or worked on another target. If a
peer recorded several moves together, Origin checks each one against
the parents that made it.

Origin locates each insertion in the snapshot that recorded it, then
tracks it into the merged file. An extra call in a different function
cannot stand in for either move. If a later edit changed the call,
the surrounding lines can still distinguish two separate helpers.
A unique line next to a call can still identify its position after
edits to the helper's signature and an unrelated file header.
Changing a function signature while reordering identical bodies can
make the surviving copy ambiguous. Origin asks for a decision if it
cannot tell which copy survived. The same applies if someone edited
the moved call and moved it again, even if a different line now
occupies its previous position.

Two helpers can still receive blocks that both end in `Ok(())` if
the pending block adds its own copy. Origin sets that block aside
and checks that every shortest diff from the target to the remaining
lines preserves the earlier copies. Adjacent identical lines may
exchange places. A copy in a newly added helper cannot replace the
original, even if the indentation changed. When checking whether an
earlier move now occupies the pending position, Origin excludes lines
that only the pending change added.

When both agents move the same call, an unrelated edit to the source
can still merge. Matching line numbers alone do not identify the call.
For example, deleting a function can shift the next function's call
onto the same line in the other agent's draft. If the move puts
back a deleted line, Origin checks whether the two moves started with
the same source and destination files and selected the same call.
A manual deletion can produce the same files and still require a
decision. Missing records can also require review.

A move can put back a line the draft deleted, leaving the destination
unchanged. Even when the destination looks unchanged, Origin checks
for a competing deletion at the source or a second move into the same
spot. A file removed and added unchanged in the same directory does
not count as a deletion, even if a copy stays behind. When the draft
puts lines back, the merge must keep them at the recorded location.
Deleting a call from a helper and adding two identical calls to
other functions still puts the move in dispute.

Another agent may have moved just one line of a block. For example,
moving a call together with a second line still competes with moving
the call alone. Origin ignores leading whitespace. It checks lines
with more than punctuation when there are any, so a closing brace
shared with an unrelated function does not by itself put the move
in dispute. Otherwise it checks the nonblank lines, or a blank line
if the entire move is blank.

A competing revision can remove a call and add a separate copy at
the destination. That copy accounts for the removal only when the
merged destination also has an extra copy compared with the pending
revision. Each revision contributes its own additions, even when
another revision also changes the file.
Repeated lines or missing file contents can still require a decision.

You can remove an older version of a function from the destination
before moving its replacement there. If the target left the destination
alone, an edit inside the moved function can still follow it. If the
target also changed the destination, Origin uses the snapshot merger
instead of inserting at the original line number. If an earlier pull
carried an edit with the move, Origin can verify the edited block
against the removal at the source and the insertion at the destination.
Repeated lines around a shifted insertion can still require a decision
when the same result could come from inserting different blocks.

Editing any file after `origin apply` makes the next revision a plain
snapshot. A pull that reports a conflict also drops the recorded move,
even if the conflict is in another file. Subsequent merges use the
snapshots alone and skip the move's deletion checks.

Pulling a child after its parent lands still checks recorded transfers
when the child has resolved the conflicts it inherited.
A transfer that only fits an earlier draft falls back to the snapshot
merger. Automatic replay only carries
edits that preserve the line count. A changed multiline block must
keep the indentation of each interior line. Its first and last lines
must still bound the edit and cannot recur inside it, even with
different whitespace at the edges. These checks compare lines. They
cannot distinguish a replacement with the same layout from an edit
to the original code. Other changes go through the snapshot merger.
Use an explicit plan to move more text after inspecting the result.

Origin validates the batch before checkout and records one revision for
the edits. Both kinds of plans produce an `origin.plan` statement whose
attachment contains the printed digest. Push leaves this statement local
if the user cannot annotate that kind on the remote. It describes
provenance and grants no authority to run the plan. The revision records
the input tree and normalized operations. Ordered edits that touch a
path repeatedly become writes of the resulting files. Moves and renames
on other paths retain their line positions or paths.
The submitted JSON stays local in
`.origin/operations`. Pass the digest to `origin apply` to replay the
plan on a matching input, or share the JSON directly.

### Combine work in a batch

Start a fresh workspace on the common input tree. Run
`origin combine <revision> <revision> ...` with the agents' revision
ids or change ids. Origin checks the bases and unresolved conflicts,
reads independent differences in parallel for large batches, groups
them by path and builds the output directories once. Input order and
repeated ids do not affect the result. The printed digest identifies
the sorted set of revisions. The result records each changed file as a
write. It also retains transfers with their original positions so later
batches can detect competing destinations. Origin checks transfers
against other changes in the batch even if a draft edited either path.
The result retains a transfer only if both input paths match the common
base. Otherwise only the writes remain.
Replay verifies transfers first and uses writes for the remaining paths.

This command requires full read access. Identical edits coalesce.
Two moves with the same original positions must still agree on
both resulting files. After a rebase, one move may remove a different
copy of a line or insert it in a different place. Combining those
moves stops before checkout. When the results agree, Origin still
checks each move's original source against competing deletions.
If a manual edit and a recorded move add the same line at the same
spot, the batch stops before removing a second copy from the source.
An identical line elsewhere in the destination does not replace it.
If another revision removes the same text without the transfer, the
batch stops for review. This holds even when the two revisions have
identical snapshots or the other revision also edits other lines in
the source file. A move can also conflict if its author edited
the deleted lines before moving them. If a draft both rewrites and
relocates a block within its file before the recorded move, Origin can
mistake the block for new text and miss a competing deletion.

If the target still contains every source line in order, Origin can
rule out a deletion in one pass, even after a large insertion.
Origin skips comparing the draft with the base in detail when the
deleted lines share no text with the moved lines and are too far away
to align with them. For each detailed comparison, Origin sets aside
lines that occur in only one file. When all remaining lines of the
new file occur in order in the old file, Origin can check individual
deletions by matching forward and backward. If a full
comparison needs more than 2,048 insertions and deletions or exceeds its
comparison budget, Origin asks for a decision. The same limits apply
on pull and landing.

Two versions of one regular file can merge by text or structure.
Three distinct versions of a file, distinct transfers sharing an
endpoint, incompatible edits or file/directory
collisions stop the batch before checkout. Combine smaller groups or
resolve the overlap separately. Review and land the resulting change
through the normal queue. The original changes remain independent.

### Measure merge quality

Use two local Git histories and a built CLI. The replay reads blobs,
never checks out the source projects and never executes their code.

```sh
cargo build --release --locked -p origin-src --bin origin
python3 tools/replay-merges.py target/release/origin /path/to/git 2b8f67cf026274450a444a363100d33b45040298 150
python3 tools/replay-merges.py target/release/origin /path/to/cargo a6661691ebff138203a4f05fc9d3be064f07d76e 150
```

The sample takes first-parent two-parent merges with a single merge
base. Use complete history for all sampled commits and their merge
bases. It selects distinct, overlapping file edits at the same path,
with a regular file in the recorded result and UTF-8 text up to 512 KiB
per input. Renames and file additions are outside the sample. Each
case runs in isolation from the original directory layout. Origin
merges twice, then swaps the parents. A change to clean bytes or to
which files need decisions fails the replay.

Compare exact matches, pending decisions and clean differences with
`git merge-file` on those inputs. Inspect each difference against the
recorded merge. Matching an earlier resolution is useful evidence,
but a maintainer may have added edits during integration. Only the
project's checks can evaluate the behavior of the merged program.

## The landing queue

The service behind every API call, `OriginService`, lives as long as its
process. It keeps the record index open and catches it up with the op log
before each use, and wakes the event long-polls waiting on it whenever it
writes. Calls don't wait for each other: each takes one of the open indexes,
or opens a new one, up to `OriginService::MAX_INDEXES`; past that, calls wait
for one, since each index holds everything in memory. A call holding the push
lock may open one more, and never waits, as landings wait for that lock while
holding indexes; the pool keeps no more than the cap. Landings on one target
still run one at a time, under the target's queue lock.

Writers never move a target. They submit changes, and the target's authority
lands them in order. A stack lands bottom first, one acceptance per change,
and stops at the first one that waits.

1. **Refuse** what can never land as it is: divergent changes, abandoned
   changes (by their creator), and revisions with unresolved conflicts. If a
   change waits, the queue keeps the whole stack waiting, so a retry lands the
   rest once that change can land.
2. **Rebase** the revision onto the target's tip with a [three-way merge](#conflicts)
   of their trees and text files. A revision already based on the
   tip lands as it is. Any other becomes a new revision of the same change,
   authored by the queue's node, written only if the change's head hasn't
   moved meanwhile.
   - When one target lands on another, the merge base is found from both
     histories: the best common ancestors, merged recursively when there are
     several, as git's recursive strategy does. The merge is checked as a
     revision on the tip, authored by the queue's node, so results about the
     same merge on another target never count.
   - A landing that changes nothing is skipped: the target already has it.
     But a merge of another target's tip that changes nothing still lands,
     with the required evidence on the merge revision, so later merges
     start from it. If either tip is already in the other's history,
     neither has anything the other lacks.
3. **On conflict,** issue a `core.blocked` statement and keep the landing
   blocked. Nothing fails, and landing again retries it.
4. **Check the policy** in force *now*:
   - this node must be the target's authority;
   - on `policy`, the policy is that of the acceptance before, never the one
     landing;
   - the submitter must be allowed to land there, and must be able to write
     every path the landing changes;
   - every required statement must have been issued on this exact revision.
     A retry of that revision can use its existing direct results.
5. **If evidence is missing,** keep the landing waiting, durably, and request
   the checks (`check.requested` events). It resumes by itself when
   statements about its subject arrive, and when the server starts. A landing
   whose submitter's token has expired waits until it's landed again.
6. **Otherwise,** write the signed acceptance, listing what landed and the
   evidence used, and advance the target.

After a landing, the working copy that submitted it follows: a new change on
the tip if its change landed, or the queue's rebase if it was rebased.

For a small project the queue runs inside your own `origin` process. Later,
batching (one acceptance landing several changes) and speculative merge trains
raise a busy target's throughput without changing the model.

Details of a landing:

- Landing a change lands its stack: the head of each change below it that the
  target doesn't have yet, from the bottom up, each with its own acceptance. If
  a change waits, the queue keeps the whole stack waiting, so a retry lands the
  rest once that change can land.
- A revision made on the tip lands as it is; the queue's node rebases any other
  into a new revision of its change, on the tip. If the merge would leave the
  target unchanged, nothing lands.
- If overlaps remain, a `core.blocked` statement about the revision
  lists the unresolved paths, and the change waits until a new revision of it merges.
- The submitter must have write access to every path the landing changes on the
  target, whatever it lands, so landing a revision made on an old acceptance, or
  another target, never reverts or deletes what they may not change. On
  `policy`, the policy is that of the acceptance before, never the one landing.
- A new candidate needs fresh evidence for every requirement. This applies
  even when the previous candidate declared the same inputs.
- Landing another target merges the source's tip from the newest acceptances
  both targets' histories share. The requirements apply to the merge, a
  revision this node makes on the target's tip, as for a rebase, so results
  about the same merge on another target, whose checks may differ, never count.
- The queue of each target lives in `queue/<target id>/`: a `lock`, taken while
  landing so landings on one target never race, and a file for each waiting
  landing, `change-<id>` or `target-<target id>`, so waiting landings can be
  listed and retried.

## Events

Every node keeps a local **operation log** of what it applied and in what
order: records written, landings left waiting, working-copy moves, target
advances. It is never synced, and it serves three purposes:

- `origin undo` and `origin op log`. Undo only moves this workspace's working
  copy back; records and landings stay.
- Crash recovery, together with the `moving` marker (see
  [On disk](#on-disk)).
- The event stream.

Events are derived from the log when they're read:
- `statement.issued` fires for every statement this node stores, fetched and
  promoted ones included, and conflicts and divergence: it carries the
  subject, kind, verdict and issuer.
- `revision.created` fires for every revision.
- `target.advanced` fires when a target's head moves.
- `check.requested` fires once per missing requirement of a waiting landing.

Events are delivered at least once, and consumers deduplicate by record id.

- **Locally,** `origin watch [--kind ...] [--subject ...] [--since ...]` polls
  the op log for new entries. With a remote it follows the remote instead,
  unless given `--local`.
- **In server mode,** the server dispatches each event to the users
  subscribed to it, filtered by what each user may read. Subscribers
  long-poll: `GET /api/v1/repos/<name>/events?cursor=...&wait=30s` answers
  as soon as there are events after the cursor, with a JSON batch and the
  next cursor.
  - Without a cursor, only new events come. `wait` is capped at 60 s.
    It covers waiting for a poll slot and for events. Allow additional time
    for authentication and catalog lookup.
  - A cursor the log no longer holds gets 410, and the client starts over.
  - So does a cursor from another op log (it carries a random generation),
    for example after the remote was replaced.

A host can attach an `EventSink` with `OriginService::with_event_sink`.
Its synchronous notification should only wake a consumer. Read the
durable events from a saved cursor at startup, on wakeup and periodically
to catch writes from other processes and missed notifications. Save the
next cursor after processing the batch. Handle duplicates and reconcile
with repository state if the cursor expires.

A cursor belongs to one node. Two nodes may deliver the same events in a
different order.

An event's cursor is the sequence number of the op log entry it comes from.
It never changes, even across restarts and index rebuilds, and is never
reused. Reading the events after a cursor returns the next cursor to read
from. Events are delivered in the op log's order, and the events of one entry
are always delivered together. An event's identity is everything but its
cursor, and `statement.issued` carries the statement's subject, kind, verdict
and issuer.

An entry whose write is in progress holds back the events after it until the
write is published. An entry whose writer crashed delivers what that write
published. Entries lost to damage deliver nothing. `origin-repo` logs
damage through `tracing`. Both `origin` and `origin-ci` send warnings to stderr.

## Plugins

Plugins only use the public `OriginService` API, over HTTP or in-process. A
plugin can do nothing the API can't, which keeps the API complete.

- **Workers** are long-running processes with a scoped credential. They
  subscribe to events and issue statements. Examples: a CI runner, a review
  bot, a semantic differ.
- **Tools** are executables named `origin-<name>` on `PATH`. `origin <name>`
  replaces itself with them, as cargo and git do with their subcommands. Run
  in a working copy, it sets `ORIGIN_BIN`, `ORIGIN_REPOSITORY`,
  `ORIGIN_REVISION` and `ORIGIN_REMOTE`. It records nothing and contacts no
  remote. A tool that needs the edits made since that revision runs
  `"$ORIGIN_BIN" record`, which records the draft and prints the revision and
  who authors records there.

Official plugins live in `apps/origin-<name>`. The first is `origin-ci`:
- **Tool mode:** `origin ci run [<rev>]` checks a revision as the user.
  `origin ci exec <name> [--rev <rev>] -- <command...>` runs a command as
  the check `ci.<name>` the same way, even if a result covers it.
- **Worker mode:** `origin ci worker --remote <url>` answers `check.requested`
  with a token that can read the repository and annotate `ci.*`. It
  reconciles the waiting landings at start, every minute and after an
  outage, and outlives server restarts.

Each check runs in a fresh checkout and its own process group. A direct
result from this issuer with matching inputs on this revision can skip a
rerun. Results carry the last 64 KiB of output as their
payload.

`origin-ci` reads the checks from `checks.toml`. A worker takes them from the
tip of the target being landed on, never from the candidate. The checks that
guard `main` are the ones already on `main`, so a submitter can't redefine a
required check by editing it in their change. An edit to `checks.toml` takes
effect once it has landed, after passing the checks in force. `origin ci run`
checks a revision with that revision's own `checks.toml`, since it issues
results as the user.

```toml
[checks.lint]
command   = "cargo clippy --workspace -- -D warnings"
inputs    = ["src", "Cargo.toml", "Cargo.lock"]
toolchain = "rustc -V"

[checks.docs-test]
command   = "cargo test --doc"
inputs    = ["src", "docs"]
toolchain = "rustc -V"

[checks.links]
command  = "lychee docs"
inputs   = ["docs"]
external = true          # reads the network: never promoted
```

- Each check's kind is `ci.<name>`.
- `checks.toml` itself is always one of a check's inputs: of the revision, for
  `origin ci run`, and for a worker, a target path, as the target holds it. So
  a check runs again once an edit to it lands, and a candidate can't bring
  back the results of checks the target no longer has by restoring them.
- Protecting `checks.toml` with a `[[paths]]` rule, as in the example policy,
  keeps submitters from changing the checks at all.

The environment of a tool run in a working copy: `ORIGIN_BIN` is the path of
the `origin` executable that runs the tool; `ORIGIN_REPOSITORY` is the
directory holding the repository's store (its main working copy's `.origin`),
which a remote on a local path accepts; `ORIGIN_REVISION` is the full id of the
working copy's last recorded revision; `ORIGIN_REMOTE` is the repository's
remote, if it has one. Outside a working copy, none of them is set.
`origin record` records the draft and prints `<revision> <principal>`: the
working copy's revision, now holding the edits, and who authors records there.
`origin ci run` and `origin ci exec` run it first, then issue their results as
that principal. `origin ci worker` doesn't, so it never records local edits
with its own token.

In `checks.toml`, `inputs` lists the files and directories a check reads (the
whole snapshot by default), and `toolchain` is a command whose output
identifies the tools the check runs with. A worker records the target's
check definitions among its inputs. Pin tools in an input file such as
`rust-toolchain.toml` to make the toolchain reproducible.

Each command of a check runs in its own process group. The group is killed
when the command ends, along with anything it left running, or when the
checkout of a crashed run is swept. So no command outlives its run for long.
The command's processes inherit the checkout's `runs/<n>.held`, open and
locked, and a group is only killed while one of its processes still holds that
lock (`Processes::group_holds`). So a group that has since reused the number is
never killed, even while a process that left the old group (with `setsid`)
still holds the lock.

Some processes escape being killed: one that left its group, one that closed
the files it inherited (as processes started by Python's `subprocess` do), and
every leftover on platforms that can't tell which files a group holds, such as
macOS. Leaking a process is safer than killing someone else's. A process that
keeps the lock makes the next command started in the checkout fail, after
waiting `Checkout::GRACE` for it.

A command left running by a worker killed with `kill -9` runs until the next
sweep: making it die with the worker would need code run between `fork` and
`exec`, which takes `unsafe`. Since it runs in its own group, a command doesn't
get the terminal's Ctrl-C either: interrupting `origin ci run` leaves it to the
next sweep, or to die when it writes to output no one reads anymore.

The runner reads the checks from the `checks.toml` of a snapshot it is given:
for `origin ci run`, which issues results as the user, the record's own
snapshot; for a worker, the tip of the target the record lands on. It
fetches the snapshots, reusing cached trees. For each check it

1. checks the snapshot out in a directory of its own, so no check sees what
   another changed;
2. runs the check's toolchain command there. Its output, the command and the
   inputs make up what a result declares it depended on;
3. skips the check if the issuer already ran it on this record with those inputs;
4. otherwise runs the command there and issues a statement as its issuer:
   `pass` if it exited with 0, with the end of its output as the payload,
   superseding the issuer's previous result about the record.

`checks.toml` is always one of the inputs: for `origin ci run`, as the record
holds it, and for a worker, as the state of the target the record is on holds
it. A check defined by a different `checks.toml` than the one its results
declare, as when the target's tip moved past the record's base, depends on more
than it declares. Its result is then declared `external`, so it is never
promoted.

A check without a toolchain command knows what it depends on without a
checkout, so the runner first looks for a result that covers it, and checks the
snapshot out only to run it. Each checkout is removed afterwards, and the
commands run there are killed along with what they left running.

A worker long-polls the events and runs each requested check, so the statement
it issues lets the landing continue. It runs the check on the landing's subject
as defined by the `checks.toml` at the tip of the target it lands on, never the
candidate's own. The target's requirements trust this runner's statements, so a
change that redefines a required check to pass trivially must not make the
worker report a pass. A request whose target has no tip, or no `checks.toml`
there, stays unanswered until the worker reconciles.

Events are only a prompt: one can come while the worker is down, and a check
can fail to run. So the worker also reconciles: when it starts, when the remote
can be reached again, and every `Worker::RECONCILE`. It lists the waiting
landings, which the remote enumerates, and answers every check they lack that
it hasn't answered yet. It reads the end of the events before listing, and
moves its cursor there, so no event after the listed landings is missed. While
the remote can't be reached, the worker waits and retries, then reconciles, so
a check cut short by the remote going away runs again. Events may come more
than once, but a check that already has a result is skipped, so nothing runs
twice.

## Permissions and credentials

A repository either uses local IDs or names one identity provider in the
founding policy. `origin repo create --identity-provider <url>` records its
exact HTTP(S) URL without credentials, query or fragment. Adding, removing or
changing the identity provider later would reinterpret old records and is
refused. An adapter for it must match its token issuer (`iss`) to that exact
URL and encode its verified subject (`sub`). Static and scoped credentials
already name encoded IDs. Handles, task descriptions and other mutable labels
stay out of records.

A principal ID encodes a nonempty UTF-8 subject. ASCII letters, digits,
hyphens and dots pass through, except a leading dot. Every other byte,
including underscore and that leading dot, becomes `_` followed by two
lowercase hex digits. For example, `.a|b_c` becomes `_2ea_7cb_5fc`.
Reject noncanonical escapes, invalid UTF-8 and encoded IDs over 255 bytes.
People and agents acting for them use `user:<id>`. A worker acting on its
own behalf uses `node:<id>`.

Path rules map a path to `none`, `read` or `write` for everyone, groups and
users. The most specific rule wins. Paths no rule mentions are writable by
signed-in callers and readable by anonymous ones.

Without an explicit ID, Origin generates a random local principal beside
the node key, independently of the login name. An authenticated clone uses
the remote's principal. `origin login` uses the configured token and remembers
the authenticated principal for that remote and credential, including for
offline work. Before recording work with an unfamiliar credential, Origin
asks the remote who holds it. A new token can belong to a different user
even in the same workspace. An anonymous clone can start work before signing in.
Login copies an unshared local stack under the authenticated ID, retaining
its times, descriptions, snapshots and revision relationships. The copies
get new change IDs so the original versions stay private and recoverable.
Each original change records the adopting principal and new change ID in
`.origin/adopted/`. Workspaces on the same draft reuse that copy. A second
principal cannot adopt the original again.
Login copies the author's notes and conflict markers, updating their
subjects and references. Verdicts, statements with declared inputs,
promotions and statements depending on them stay on the original
draft. Run checks again on the new revision. Structured
conflicts read their inputs from the copied revisions so other clones can
inspect them. The node
regenerates divergence notices for changes that still have several heads.
Login leaves unsaved edits in place. It refuses to copy shared work, other
principals' records or statements that depend on records outside the stack.
A marker in `.origin/published/` remembers each change received or
acknowledged by the remote, even if a later restore loses that change
on the server.

Access is split into capabilities:

| Capability | Scope | Allows |
|---|---|---|
| `read` | path | reading content |
| `write` | path | proposing revisions that change the path |
| `annotate` | statement kind | issuing statements of that kind |
| `land` | target | submitting to the target's queue (`land *` excludes `policy`) |
| `admin` | — | landing on `policy` |

Capabilities are written `read src`, `write src`, `annotate ci.*`, `land main`,
`land *` and `admin`. Writing a path implies reading it. Changing the rules
always takes `admin`.

Reading:
- A caller who can read no path doesn't see the repository at all.
- A revision is visible when it changes a path the caller reads.
- Unreadable files keep their place in trees, but their content is never
  sent. A clone records the user's rights and leaves withheld paths out of the
  working copy.
- A statement and its attachment are visible with its subject. For a
  revision that also changes a readable path, this includes conflict paths,
  object ids and line ranges on withheld paths. The landing API omits
  ranges for those paths from its summaries. The file contents stay withheld.

Writing:
- Writes are attributed: a revision's author and a statement's issuer must be
  the caller. Anonymous callers never write.
- A revision's *effect* on a path is the pair (what its base holds there,
  what its snapshot holds there). On every path its writer can't write:
  - a first revision may have no effect;
  - a later revision must have exactly the effect of each of its
    predecessors;
  - a stacked revision must sit on the same change below as its
    predecessors;
  - unresolved conflicts must be carried forward exactly, none dropped and
    none added; a first revision lists only those of the revision it is on.

  So nobody can empty, revert or redirect another person's work without
  write access to it. Rebasing onto a newer tip still works, and so does
  handing a change to an agent with other rights, as long as they leave alone
  what they can't write. Heads that disagree on such paths are converged by
  someone who can write them.
- A change's history is fixed: a new first revision for a change that already
  exists is refused, and so is a predecessor from another change. Only the
  creator, who wrote the first revision, or an admin can abandon the change.
  An agent who takes a change over can't abandon it.
- A statement's subject must be visible to its issuer, and so must a
  promotion's original.

Records put:
- A statement, or a promotion, must be of a kind the caller may annotate,
  except for reserved kinds, whose authors the policy checks for every caller
  (`Policy::authorizes`).
- A caller sees the targets and acceptances, every revision that changes a
  path they read or changes nothing, and the statements about what they see.
- A record that carries an attachment the repository already has, as a
  description or a payload, must bring that attachment in its batch, so no
  one reads an attachment by naming its id. A promotion is exempt, since it
  carries its original's payload.
- The records of a batch are read before the store's, so a batch may hold
  a stack of revisions and statements about them. The caller sees the records their
  batch adds, but a record the store already had only if they saw it before.

Revisions put (landings check what they change on the target separately, in
the queue):
- **History.** A revision must extend its change's history. Only a new change
  gets a root (a revision with no predecessors), and a successor may only
  evolve from revisions of its own change that the caller sees. So no one
  makes a change diverge with a root of their own, or becomes one of the
  change's creators, who may abandon it.
- **Effects.** A revision's *effect* is each file it changes at paths its
  writer may not write, from its base's entry to its own. A root must have no
  effect. A successor must have exactly each predecessor's effect, and if it
  sits on another change, its predecessors must sit on that same change. It
  must also list, in its `core.conflict`, exactly its predecessors' unresolved
  conflicts at those paths, including their recorded hunks. A root lists
  those of the revision it is on. Only
  a `core.conflict` may supersede a `core.conflict`, and once a revision's
  listing is stored, it may not change at those paths. So a successor never
  reverts, replaces or resolves someone else's edits, or adds a conflict,
  where its writer may not write, and never brings in a stack that would land
  with it. Rebasing onto a newer tip keeps the effect and the conflicts, so it
  is refused if the new base changed a conflicted entry. Someone who takes a
  change over edits only what they may write, and hands it on.
- **Content.** A revision may only hold content the caller supplies, or that
  a snapshot it refers to holds at the same path (`Store::unsupplied`), so no
  one reads a file by placing its id where they may read.

Tokens:
- Static tokens in the server configuration keep working.
- `origin token issue --scope ... --ttl ...` issues short-lived tokens with
  narrower scopes for agents and CI runners.
  - They are signed by the server's node key and verified without storage.
  - A scope only narrows its holder's current rights.
  - A token lives at most 7 days, and never longer than the token that issued
    it.
- A typical agent token carries `read /` and `write src` and nothing else.

Origin has no way to erase content from history. A secret that leaks into a
revision is rotated. Once anyone has fetched it, deleting it would change
nothing.

## Signing

An algorithm byte precedes each binary public key and signature. Only
`01` is assigned, for Ed25519 (32 key bytes, 64 signature bytes). Unknown
tags fail decoding. Policy keys and JSON signatures use `ed25519:` and
lowercase hex. The local secret file stays a raw Ed25519 seed.

An acceptance is the kind byte `05`, body, signature algorithm byte and
signature. The signature covers everything through the algorithm byte.
A scoped token is `origin1.<claims hex>.<tag and signature hex>`. It signs
the bytes `origin token 1`, a zero byte, the claims and the algorithm byte.
A future algorithm needs its own tag, lengths and verification rules.
Existing IDs, signed messages and verifiers stay unchanged.

Each node has an ed25519 key, kept outside the repository in
`~/.config/origin/node.key` (or `$ORIGIN_CONFIG_DIR`). Its public key is
published in the policy's `[nodes]`.

- Authorities sign the acceptances they write. A fetch verifies signatures
  against the keys on the [policy chain](#fetching-chains) back to genesis.
- The node key also signs scoped tokens.
- Other records are attributed by the node that receives them, which has
  already authenticated the sender.

Signed statements from outside issuers, and identities separate from their
keys, come later.

## Remote transport

A remote URL with one path segment names a bare repository. With two
or more segments, the last two name the repository and the rest belong
to the server base. A double slash after a proxy prefix separates that
prefix from a bare name. These examples use `https://origin.example.com`.

| Remote path | Request for targets |
| --- | --- |
| `/demo` | `/api/v1/repos/demo/targets` |
| `/team/demo` | `/api/v1/repos/team/demo/targets` |
| `/proxy//demo` | `/proxy/api/v1/repos/demo/targets` |
| `/proxy/team/demo` | `/proxy/api/v1/repos/team/demo/targets` |

A proxy serving that prefix strips `/proxy` before forwarding to Origin.
The token lookup uses the full server URL, including the scheme and prefix.
Local paths use the service in-process without a token.

The SDK uses rustls and the platform's trust store for HTTPS. It prefers
the hybrid X25519MLKEM768 key exchange when the peer supports it. A TLS
failure ends the request. The SDK follows no redirects, so an upload
cannot be redirected to another server or to plain HTTP.

TLS terminates at the reverse proxy. SourceOrigin uses piqueld at the edge.
For standalone Origin, run a proxy on the same host and bind `origin serve`
to loopback. The proxy manages certificates and renewal. The HTTP hop
carries tokens and repository contents in the clear, so keep it private.

## Sync

A repository has at most one remote, named in `.origin/remote` and shared by
its workspaces. A remote on a local path has no remote of its own, so it holds
every snapshot. A clone holds the chains of the targets it follows from the tip
it started at, the records of the changes it knows, and only the snapshots it
read. When a command needs a snapshot the clone lacks, such as for a checkout,
it fetches it from the remote, skipping what the working copy already holds.
Syncing never changes files under a running workspace: `pull` is a fetch, then
a move of the working copy.

Origin saves the remote's event cursor and log generation with each user's
cached rights. The next fetch only compares changes that moved since that
cursor. A fetch also brings the history of any change it discovers through
a dependency. If local storage fails during a fetch, Origin clears the cursor
so the next fetch checks all known changes, including dependencies that
still need a divergence notice.

- **`clone`** fetches the tips of `policy` and one target (`main` by
  default), with the changes that tip landed, then its snapshot. Older
  code acceptances and their changes stay on the remote. The clone verifies
  policy back to genesis and keeps earlier policy records outside its log. Other snapshots are
  fetched lazily, when a command needs them.
- **`push`** shares revisions and statements. It never lands anything:
  sharing work and accepting it are separate steps.
  - It refuses a stale change, and compares the expected heads atomically.
  - It sends a statement together with the statements it depends on.
  - It splits large transfers into parts of at most 64 MiB.
  - Every object it writes must be well formed, and everything it needs must
    be in the repository or the pack, of the right kind: a tree's entries
    (trees or blobs, as each entry says), a revision's snapshot (a tree),
    description (an attachment), base and dependencies, and a statement's
    subject and the statements it supersedes or promotes. So the repository
    never holds a record it cannot use.
  - A statement's payload may be missing, but if the repository has it, it
    must be an attachment; the payload of a `core.conflict` or `core.blocked`,
    its list of conflicts, must be present.
  - Acceptances are refused: only a target's authority writes them, by landing.
  - Blobs and trees are made durable before the records that refer to them, and
    statements before the revisions they are about. Promotions come last: each
    is checked against its original, once the original and both subjects are
    stored. A `core.divergent` statement is issued for each change the new
  - It accepts only well-formed records whose references exist, in the
    repository or the same upload, and have the right kind: a tree's
    entries (trees or blobs, as each says), a revision's snapshot (a tree),
    description, base and dependencies, and a statement's subject and the
    statements it supersedes or promotes. So no record it holds is unusable.
    It refuses acceptances: only a target's authority writes them, by
    landing.
  - It makes blobs and trees durable before the records that refer to them,
    and statements before the revisions they are about. Promotions come
    last, each checked against its original once the original and both
    subjects are stored. It issues `core.divergent` for each change the new
    revisions made diverge.
- **`fetch`** fetches each held target's chain after the last acceptance this
  node has, or only the tip of a target it holds nothing of, and verifies it.
  It then fetches the changes the remote's events say moved since the last
  fetch, and falls back to comparing every known change when it has no valid
  cursor.
- **`pull`** fetches, then catches the working copy up (see
  [Behind](#behind)).
- **`land`** against a remote pushes the stack, submits it to that remote
  authority's queue, then fetches the result.
- **`watch`** against a remote subscribes to its event stream.
- **`export`** needs no repository. It resolves the target's tip to an
  acceptance once, unless given one, then fetches that acceptance's record and
  its snapshot by id, so a landing meanwhile changes nothing. Every object is
  checked against its id. The acceptance must be in the target's log, since a
  failed landing can leave one that isn't, but its signature isn't verified:
  that takes the policy chain, which `clone` fetches. The files are written
  beside the destination, which is renamed into place once complete. Withheld
  content fails the export, since a build of part of an acceptance would say
  nothing about it.

Blobs and trees only ever leave a server through a snapshot walk, which
filters by read access. A repository receiving one marks it durably, so an
interrupted transfer is detected and repaired. Records are fetched by id.

Syncing never overwrites files in a running workspace. A fetch only adds files
the user may newly read.

### Fetching chains

A fetch brings the chain of each target this node follows (those it holds and
those asked for), starting after the last acceptance it holds. Of a target it
holds nothing of, it brings only the tip, and its chain starts there
(`Store::append_fetched`), so a clone costs the same however long the history,
plus the history of the policy itself. When this node already holds another
non-`policy` target, a newly followed target reads its remote log and keeps its
chain from seq 0 if it lands an acceptance on a held chain (or another fetched
chain), from the earliest acceptance a held chain landed, or else only its tip,
so targets created on other nodes can still be merged. A remote whose chain
starts after the last acceptance this node holds can't serve the fetch.

The log must reach the advertised tip and agree with it at its sequence
number; it may run past it if the remote advanced since. An advertised tip
no newer than this node's must match the acceptance this node holds at that
seq, if it holds one; otherwise the histories have diverged. Only seq 0 may
omit `prev`, and every later entry must follow its predecessor.
The store checks the whole batch before saving the start of a new chain,
and appends it only onto the head the fetch started from, so a fetch that
ran alongside another can't extend what that one appended.

Each new policy snapshot must contain a valid `policy.toml` naming an
authority for `policy`. The fetch reads an advance's snapshot only once
its signature verifies. It checks signatures as follows.

- At seq 0, `policy` verifies against its own key. Each advance must name
  its predecessor as its governing policy and carry the signature of the
  authority that predecessor names.
- Any other acceptance is governed by the policy it names, which must be on
  this node's verified chain of `policy`.
- On first contact a clone follows the policy tip's predecessors to
  genesis, verifies the signatures and identity provider in forward order, and
  stores the earlier policy acceptances and snapshots without following their
  landed changes. An older policy can govern only if that chain contains it.
- Any other acceptance this node only stores, such as a fetched revision's
  base, never governs anything.

Each acceptance comes with what it landed, and the records of those changes.
An acceptance fetched as a revision's base comes alone, so a fetch never walks
back through the history. Fetched records are written before the chains that
refer to them.

A node knows a chain only from where it starts. It can't tell whether a
revision landed before that, and a merge of two targets looks for their base
only in held chains, refusing to merge if truncated history could hide a newer
base.

Then the fetch compares the records of changes with the remote's, by id. It
fetches the missing ones, the records they refer to, and the records of the
changes those belong to.
The changes it compares are those the remote's events name since the last
fetch (`Sync::moved`), so a fetch that brings nothing costs the same however
long the history. Only without a cursor, or once it expired, does it compare
every change this node knows.

Snapshots are fetched when something reads them, such as a checkout, so a
clone fetches a single snapshot, its target's tip. The remote withholds the
content of the paths the user may not read: their tree entries stay, and
nothing here reads them (`Store::with_withheld`). The first fetch of a
snapshot brings all its readable content, even when a grant prompted a
request for one path. Once the store holds that snapshot, it can fetch
just the missing paths, including old versions needed to show deletions.

### Pushing

A push shares revisions, with their snapshots, and the user's statements. It
never lands anything. Before uploading anything, it compares each change's heads with the
remote's, and refuses a change that is stale (it has a revision on the remote
that this node lacks) or that has a revision changing a path the user may not
write. The remote checks the heads again as it publishes the
revisions, so a push racing another is refused too. Revisions only go to a
remote that has the acceptance they are based on. Each object is sent after
the objects it needs: snapshots and attachments, then revisions, each with
its reserved statements, then the other statements. A statement that needs a
record the remote neither has nor receives stays here, and the push reports
it. So do the statements it supersedes, which the remote would otherwise take
without their replacement, and the statements that need those.

Transfers are bounded both ways: a push is split into requests of at most
`Pack::LIMIT` bytes, and a fetch's answers stop at that size, with the rest
asked for again (`Part`). Each request of a push expects the heads that the
requests before it left. A revision goes in the same request as its reserved
statements, such as its conflicts and its abandonment, and the other
statements about one record also share a request. So the remote never lands a
revision whose abandonment, or a result whose replacement, is still to come.

`put_records` writes the objects of a pack: snapshots, attachments, revisions
and statements.
- Each object must be well formed, and everything it needs must be in the
  repository or the pack, of the right kind: a tree's entries (trees or
  blobs, as each entry says), a revision's snapshot (a tree), description
  (an attachment), base and dependencies, and a statement's subject and the
  statements it supersedes or promotes. So the repository never holds a
  record it cannot use.
- A statement's payload may be missing, but if the repository has it, it must
  be an attachment; the payload of a `core.conflict` or `core.blocked`, its
  list of conflicts, must be present.
- Records are looked up in the pack before the repository, so a pack may hold
  a whole stack.
- Acceptances are refused: only a target's authority writes them, by landing.
  A statement of a reserved kind must come from whom `Policy::authorizes`
  names, whoever puts it. A caller other than the owner may only put records
  that are theirs, about what they see, and that change only what they may
  write (see Permissions and credentials).
- Blobs and trees are made durable before the records that refer to them, and
  each tree after the trees it holds, so the repository never has a tree
  without its contents, which a later pack may rely on. Statements are made
  durable before the revisions they are about. Promotions come last: each is
  checked against its original by `Store::claim`, once the original and both
  subjects are stored.
- It issues `core.divergent` for each change the new revisions made diverge.
- It fails if the caller is anonymous, if an object is malformed or is an
  acceptance, if it needs an object that neither the pack nor the repository
  has or that is of another kind, if the caller may not put a record or
  doesn't see what a statement is about, if the issuer of a reserved kind may
  not issue it, if a promotion doesn't match its original (the other records
  stay stored), or if the objects cannot be written.

### Putting records

`put_records` writes the objects of a pack: snapshots, attachments, revisions
and statements.

- Each object must be well formed, and everything it needs must be in the
  repository or the pack, of the right kind: a tree's entries (trees or blobs,
  as each entry says), a revision's snapshot (a tree), description (an
  attachment), base and dependencies, and a statement's subject and the
  statements it supersedes or promotes. So the repository never holds a record
  it cannot use. A statement's payload may be missing, but if the repository has
  it, it must be an attachment; the payload of a `core.conflict` or
  `core.blocked`, its list of conflicts, must be present. Records are looked up
  in the pack before the repository, so a pack may hold a whole stack.
- Acceptances are refused: only a target's authority writes them, by landing.
  A statement of a reserved kind must come from whom the policy names
  (`Policy::authorizes`), whoever puts it. A caller other than the owner may
  only put records that are theirs, about what they see, and that change only
  what they may write, as the permissions module explains.
- Blobs and trees are made durable before the records that refer to them, and
  each tree after the trees it holds, so the repository never has a tree
  without its contents, which a later pack may rely on. Statements are made
  durable before the revisions they are about. Promotions come last: each is
  checked against its original, once the original and both subjects are
  stored, and before the statements that need it.
- It issues `core.divergent` for each change the new revisions made diverge,
  and retries the landings waiting for evidence about what the statements are
  about.
- It fails if the caller is anonymous, if an object is malformed or is an
  acceptance, if it needs an object that neither the pack nor the repository
  has or that is of another kind, if the caller may not put a record or
  doesn't see what a statement is about, if the issuer of a reserved kind may
  not issue it, if a promotion doesn't match its original (the records that
  don't need it stay stored), or if the objects cannot be written.

## Workspaces and platform code

A repository can have several working copies, called workspaces, that share its
store and op log. The main working copy's `.origin` holds the store. The others'
`.origin` holds only `workspace`, `state`, `readable`, `moving`, `lock`,
`creating`, and a `repository` file that names the main one's `.origin`. The
main working copy's `.origin/workspaces/` holds a file for each other workspace,
named by the hash of its root and containing that root. Records never change,
and only target chains, the index and each working copy are locked, so commands
run at the same time in different workspaces. In one workspace, each command
waits for the previous one to finish, except `watch`, which never touches the
working copy, and `workspace rm`, which opens the workspace it removes.

Creating a workspace registers it, names the revision it checks out in
`.origin/creating`, checks out its files, and only then writes its
`.origin/workspace`. So a crash never leaves partial files that a command
would record, only a workspace that `origin workspace rm` removes. Removal
checks that revision's tracked paths as it checks a working copy's. Creation
holds the workspace's lock, so other commands there, and its removal, wait.
Removing a workspace records its draft first, so its work stays a revision of
its change. While any file on disk sits at a path the user may not read,
under its own name or the name the repository tracks it by, removal stops
until the user moves the file elsewhere or gains read access and fetches.
That holds for tracked and untracked files, ignored or not, since the draft
cannot hold them and an ignore rule may arrive later. A non-empty directory
whose tracked names are unavailable stops removal too. Removal goes by the
user's own rights, asking the remote when none are saved, never by rights
another user's clone left behind. A checkout that
would change or stop tracking a withheld tracked file also stops, even on
pull, including inside ignored directories. When the tracked names inside
a local directory are unavailable, a checkout may keep that directory in
place. Dropping or replacing the directory also requires moving it out of
the way or fetching with read access first. Move other untracked ignored
files you need elsewhere before removal. They are absent from the draft
and removal deletes the whole directory.

The working copy is always on a revision of the current change. Every command
that reads the working copy snapshots its files first. The files it finds are
the draft. It leaves out files at paths the user may not read, so one that
can't be opened or tracked stops nothing, and the draft keeps the recorded
entries there. Ignore files at those paths still apply if they can be read.
Commands that only read the working copy show the draft without recording it.
Commands that build on the working copy record the draft first: if the files
changed, they become a new revision of the change.

Records are written before anything refers to them: the snapshot's objects,
then the revision, then the `workspace` file that names it. The statements a new
revision needs, such as its unresolved conflicts, are written before the
revision, so it is never found without them.

A command that moves the working copy to another revision, such as a merge,
checks out the files before it writes the revision. If a file was edited since
the snapshot, the checkout fails and puts back the files it changed. The working
copy and its change stay where they were, so the command can run again.

Every move of the working copy is logged in the op log, in an entry made durable
together with the `workspace` file that names the new revision. Before a move
changes files or publishes a revision, Origin writes `moving` with the old
and new trees, the new revision ID and the last revision to publish.
If a crash cuts the move short, the next command to open the workspace
finishes it, or takes it back if that last revision wasn't written. Recovery logs a completed move as a separate operation so
undoing the next command preserves the recovered revision and later edits.

`origin workspace new [--change X] [path]` creates a workspace that shares
the repository's store:
- Each workspace has its own current change and stat cache.
- Without `--change`, it starts a new change on the current change's base.
- Files that another working copy holds unmodified are cloned copy-on-write
  from it (on Btrfs, XFS or APFS), or copied otherwise. The rest are written
  from the store.

Each clone and fetch saves the user's rights on the remote in the repository's
`.origin/access/`, in a file of their own, keyed by who the remote says they
are and their token's scope. So users, or tokens of one user, whose
workspaces share the repository never check their work against each other's
rights, and a new token with the same scope keeps what the old one knew.
The token key includes the server base, repository URL and credential.
Each working copy tracks which paths it has checked out separately from
these shared rights. It starts with the paths the clone or new workspace
received. A snapshot preserves files still withheld in that working copy,
even if another workspace has already fetched them.
- The remote withholds content the user cannot read. Other users of the
  same store may already have fetched it.
- A push that changes a path the user may not write fails before sending
  anything. It checks the user's own rights, which it asks the remote for if
  they never synced.
- When the remote lets the user read more, login or fetch restores the files
  they can now read. Before recording edits, a sibling workspace restores
  missing files on newly readable paths from the shared store. If the store
  lacks any of that content, those paths stay withheld until the next sync.
  Recording an offline edit never needs to fetch them. Sync fetches the
  newly readable paths for both the working revision and its base, following
  local edits, rebases and merges back to their shared predecessors.
A working copy is always on a revision of the current change, and a workspace
logs every move of it in the op log, in an entry made durable together with
the `workspace` file that names the new revision. Records are written before
anything refers to them: the snapshot's objects, then the statements a new
revision needs, then the revision, then `workspace`.

Checkouts are crash-safe:
- Before changing files or publishing a working-copy revision, Origin
  durably writes a `moving` marker. It records the old and new trees and
  the target revision and the last revision to publish. Saving a draft or changing a description leaves
  the files in place, so both trees are the same. Recovery follows the
  published revision with its original timestamp.
- The checked-out files are made durable before the workspace pointer moves.
- A checkout never overwrites a file edited after the command's snapshot. It
  checks each file again just before replacing it, and if one changed, the
  move is refused and undone. A file counts as edited if it was created
  where the checkout writes one, or if it is removed or replaced and its
  metadata changed (unless its content didn't). The checkout also stops at a
  directory, where it writes a file, that holds untracked files. On a
  case-insensitive volume, a file the move removes doesn't block one it adds
  under another spelling, so `README` can become `readme`. A directory
  changes spelling only if the move empties and removes it.
- Checkout never writes or removes a file below a symlink in the working
  copy, and never writes a symlink where the file system finds a regular
  file or directory the checkout needs, such as `A` beside `a` or `a/file`
  on a case-insensitive volume. It writes symlinks after every other file,
  and checks them just before. A tracked symlink can still become a
  directory, since checkout removes the link first. Checkout checks each
  directory once, so it misses one that another process swaps for a symlink
  while it runs.
- After a crash, the next command finishes the move or takes it back. It only
  touches files that still match one side, so unrecorded edits survive.

A repository can have several working copies, called workspaces, that share
its store and op log:
- The main working copy's `.origin` holds the store. The others' `.origin`
  holds only `workspace`, `state`, `readable`, `moving`, `lock`, `creating`,
  and a `repository` file that names the main one's `.origin`.
- Commands in different workspaces run at the same time. In one workspace,
  each command waits for the previous one to finish, except `watch`, which
  never touches the working copy, and `workspace rm`, which opens the
  workspace it removes.
- The working copy is always on a revision of the current change. Every
  command that reads the working copy snapshots its files first. The files it
  finds are the draft. Commands that only read the working copy show the
  draft without recording it. Commands that build on the working copy record
  the draft first: if the files changed, they become a new revision of the
  change.
- Records are written before anything refers to them: the snapshot's
  objects, then the revision, then the `workspace` file that names it. The
  statements a new revision needs, such as its unresolved conflicts, are
  written before the revision, so it is never found without them.
- A command that moves the working copy to another revision, such as a merge,
  checks out the files before it writes the revision. If a file was edited
  since the snapshot, the checkout fails and puts back the files it changed.
  The working copy and its change stay where they were, so the command can
  run again.
- Another workspace can move the change on without this working copy: the
  change can land, or the landing queue can rebase it. The working copy is
  then behind its change. Only `origin pull` moves it to where the change
  went, merging the edits made since. Until then, edits stay unrecorded so
  the change doesn't fork, commands that only read the working copy say where
  the change went, and commands that build on it fail.
- Every move of the working copy is logged in the op log, in an entry made
  durable together with the `workspace` file that names the new revision. A
  move that changes files or publishes a revision first writes `moving`,
  which names the old and new trees, the target revision and the last
  revision to publish. The next command finishes an interrupted move or
  takes it back if the last revision wasn't written (`Workspace::finish_move`).

Code that differs between platforms lives behind traits in
`crates/origin-os`:

| Trait | Linux | macOS |
|---|---|---|
| `Durability` | `fdatasync` for single files, one `syncfs` per batch | `fsync` per file, then one `F_FULLFSYNC` |
| `FileLock` | `flock` | `flock` |
| `CloneFile` | `FICLONE` | `clonefile` |
| `FileSystem` | `statfs` magic numbers | `statfs` type names |
| `ReadAt` | `pread` | `pread` |
| `Processes` | kill a process group once `/proc` shows it holds its run's lock | kill nothing: it can't tell which files a group holds |

Each platform has its own module, and a single `cfg_select!` picks one by
build target. That is the only conditional compilation by OS in the codebase.
One conformance test suite runs against whichever implementation is built.
The standard library, `rustix` and `reflink-copy` provide the system calls,
so `unsafe` stays forbidden everywhere. Windows is not supported.

`FileSystem` lets writers refuse network file systems such as NFS, SMB, 9p
and AFP. It can't detect FUSE file systems or synced folders such as Dropbox
or iCloud, and accepts them.

`DurableWrite` writes files durably as a group. `stage` writes each file under
a temporary name in its destination's directory, and `is_temporary`
recognizes these names. `commit` makes all the files durable with
`Durability::sync_batch`, renames them into place from several threads, and
syncs their directories. Readers see either the previous file or the complete
new one, and once `commit` returns, a crash loses none of them.
- Dropping the write before committing removes its temporary files. A crash
  leaves them behind, so code that lists a directory written this way must
  skip them, and remove the stale ones.
- `sync_with` adds a file written in place, such as an append-only log, to the
  batch sync. The file is then durable by the time the batch is published, at
  no extra sync.
- Files staged with `stage_in` are published in layers. `commit` renames each
  layer's files and syncs their directories before it renames any file of
  the next layer. A crash or a failed rename therefore never publishes a file
  without the files of earlier layers, such as an object without the objects
  it refers to. Each layer costs its directories' syncs, but the batch is
  still synced once.
- Files can be staged from several threads at once.

## On disk

The main working copy keeps its store in `.origin/`. A server can keep the same
store layout directly in the directory configured for the repository.

The store's `layout` file contains exactly `1` and a newline. Initialization
publishes it durably after creating the store. Local commands and servers
refuse missing, malformed and unknown versions. Unversioned prototypes
are disposable. Export their files with the old binary and initialize a
new repository to keep working on those files.

Version 1 is the first supported layout. There is no older migration to
run. A future upgrade must lock the store, resume from the last durable
version, perform each step idempotently and publish its new marker last.
Layout versions describe where bytes live. Moving records preserves their
bytes, IDs and signatures. A future record encoding must remain distinguishable
from every existing encoding and keep the old decoders and verifiers.

```
.origin/
  layout                                 # storage layout version
  identity                               # signed founding policy ID saved at clone
  objects/loose/<2 hex>/<62 hex>         # zstd objects, recently written
  objects/packs/<id>.{pack,idx}          # small objects, compacted
  objects/packs/manifest                 # the packs in use; replacing it publishes packs
  objects/packs/lock                     # held by the single compactor
  objects/collection                     # writers hold it shared, gc exclusive
  targets/<target id>/                   # the chain: name, log, head, and its start
  queue/<target id>/                     # landings waiting, and the queue's lock
  index/{log,lock}                       # derived: heads, statements by subject, digests
  oplog/{generation,lock,writers/,<segments>}
  push                                   # serializes revision puts and queue rebases
  fetching/<tree>                        # snapshot fetches not yet complete
```

A working copy adds:

```
  workspace                              # the working copy's revision
  state                                  # the stat cache
  readable                               # this checkout's path rules
  moving                                 # a move in progress
  lock                                   # held by the command working in the working copy
  workspaces/<hash>                      # the other workspaces of this repository
  adopted/<change>                       # principal and change ID assigned at login
  published/<change>                     # changes this client has seen shared
  remote                                 # the remote's URL
  access/                                # each user's rights and event cursor on the remote
```

Another workspace's `.origin/` holds only `workspace`, `state`, `readable`,
`moving`, `lock`, `creating`, which names the revision it was created on, and
`repository`, which names the main `.origin`.

- **Durability order.** Each batch writes its files beside their
  destinations, syncs them in one batch sync, renames them into place and
  syncs the directories. Only then is anything published that refers to them.
  Statements are published before the revision they describe.
- **Locking.** Records are immutable, so writing one needs no lock. Target
  chains, queues, pushes, the index, the op log, the compactor and each
  working copy's commands take `flock`s, which the kernel releases if the
  process dies.
- **Packs.** Statements are the bulk of the data, so loose objects of up to
  16 KiB are packed. The server compacts in the background once about 8,000
  have piled up, and `origin gc` compacts on demand.
- **Names.** User-chosen names (targets, changes) never become file names.
  They are hashed, which avoids case-folding and Unicode normalization
  problems on macOS.
- **The index is derived.** It catches up from the op log on open.
  `origin index rebuild` reconstructs it from the store, so a corrupt index
  never loses data.
- **Op log segments** are checksummed frames. A half-written last frame is
  cut off. Damage in the middle is read past, reported, and makes the index
  rebuild.
- **Temporary files** are `.tmp-<pid>-<n>` beside their destination.
  `origin gc` removes the ones a crash left behind.
- **Local filesystems only.** Writers refuse network file systems. A shared
  folder is a remote, never a live repository.

### Frames

The record index and the op log are append-only files of checked frames. A
file is a header naming its format and version, followed by frames. A frame
is its payload's length as a `u32`, the payload, the first 8 bytes of the
payload's BLAKE3 hash, and the length again. The trailing length lets a
reader check the last frame from the end without reading the rest.

Appenders hold an exclusive lock and write whole frames at the end. A crash
during an append can leave part of a frame at the end: a partial tail.
Readers skip it, and the next append cuts it off first, so a partial frame is
only ever last. Anything else that fails its check is damage, and each format
decides how to handle it. A frame whose length runs past the end of the file
is damage too when a complete frame ends the file, since an interrupted
append never leaves one after it.

### Packs

Many small objects are stored together in a few large files, so a store of a
million statements holds a handful of files instead of a million.
`objects/packs/` holds, with all integers little endian:

- `<id>.pack`: `Pack::MAGIC`, then each object as the `u32` length of its
  compressed encoding followed by the encoding, compressed as in a loose
  file. A pack can be read on its own, from start to end.
- `<id>.idx`: `Pack::INDEX_MAGIC`, the pack's object ids in ascending order,
  then for each object a `u64` offset and a `u32` length of its compressed
  encoding in the pack, and a `u64` time in seconds since the Unix epoch:
  when this node stored the object (the modification time of its loose
  file). The pack's id is the hash of its object ids; opening the pack
  checks it.
- `manifest`: the ids of the packs in use, one hex id per line, largest
  first. Replacing this file adds and retires packs in one step.
- `lock`: held by the compactor, so only one runs at a time.

Compaction gathers the small loose objects into a new pack, and merges into
it every pack smaller than twice what the new pack holds so far. A store thus
keeps a logarithmic number of packs, and each object is rewritten a
logarithmic number of times. It writes the pack and its index durably, then
the manifest, and only then removes the loose files and the merged packs. A
crash loses nothing: the next compaction removes the files the manifest does
not name. A long-running process compacts once enough loose objects pile up.

Readers look in the packs they loaded last, and reload the manifest when an
object is not there. An object that is neither loose nor in the current
manifest's packs is not in the store. An open pack stays readable after it is
retired, so readers also reload the manifest every few seconds to close the
packs it no longer names.

### Loose objects

Each loose object is a zstd-compressed file at
`objects/loose/<first 2 hex digits>/<remaining hex digits>`. Objects are
written in batches: each file is staged next to its destination, then the
whole batch is synced, renamed into place, and its directories are synced.
Once the batch commits, the objects survive a crash, so records that refer to
them can be published. Readers never see a partial object, and concurrent
writers of the same object do no harm. Writers that crash leave temporary
files behind, which garbage collection removes. Reads look in the loose
objects first, then in the packs. Committing a batch also appends its new
records to the op log.

### Target chains

A target lives in `targets/<id>/`, where the id is the hash of its name, so
names never become file names:

- `name`: the target's name.
- `log`: the id of each acceptance in hex, one line each, append-only.
  Appenders hold an exclusive lock on it, which the kernel releases if the
  process dies, and it is never replaced, so the lock always protects it.
- `head`: `<seq> <id>`, the latest published acceptance, replaced atomically.
- `start`: the seq of the log's first line, if not 0. A chain fetched from a
  remote starts at the acceptance the remote had then.

Appending writes the acceptance durably, then appends its id to the log and
syncs it, and only then publishes the new head. Readers go by the head, so
they only ever see durable acceptances. If a crash leaves the log ahead of
the head, or a partial line at its end, the next append repairs it first,
syncing the log before publishing what it holds.

### Landing queue

Each target's queue lives in `queue/<target id>/`. It holds a `lock`, taken
while landing so landings on one target never race, and a file for each
waiting landing, `change-<id>` or `target-<target id>`, so waiting landings
can be listed and retried.

### Op log

The op log is local, never synced with other nodes, and every workspace of
the repository shares it, so each entry names the workspace and the command
it came from. An entry records one of:

- records written (revisions, statements and acceptances), with what the
  index keeps of them;
- a target advancing to a new acceptance;
- a landing left waiting in a queue;
- a working copy moving, by recording a draft or by a command.

Each entry has a sequence number, one more than the entry before it, which
never changes. It is the cursor of the event stream. A command's entries
form one operation. Finishing an interrupted move before the command starts
is a separate operation. Each operation takes the sequence number of its first
entry. `origin op log` shows operations, and `origin undo` takes them back.

A segment is a file of frames, one entry per frame. Entries are appended to the
last segment until it is full, then to a new one. The log keeps the latest
16 MiB of entries and deletes older segments, but keeps every segment from the
one holding the first entry of the oldest writer still writing, since that
writer still syncs them and readers stop before them. A cursor has expired
once the entry after it is deleted. So has a cursor from another log, such as
the one a restored repository had: the log's generation (`OpLog::generation`)
tells logs apart.

**Writing.** A write appends its entries (`Store::commit_logged`) just before
it commits, and they are synced together with its files
(`DurableWrite::sync_with`), so logging costs no extra sync. Before appending
its first entry, the writer creates and locks `writers/<n>`, where `n` is that
entry's sequence number; every entry names its writer. Once the write is
published, the writer removes the file. A target's `target.advanced` event
comes from the entry logged when its head moves, not from the entry that wrote
the acceptance. The index catches up from the entries, so writers don't update
it.

**Reading.** Readers stop before the first entry whose writer still holds its
lock (`OpLog::settled`). Every entry before it is durable, and its write is as
published as it will ever be. Otherwise a power loss could drop an entry a
reader had seen, and the next entry would reuse its sequence number. A writer
that crashed leaves its lock file unlocked: readers, or an appender about to
delete old segments, then sync the segments holding its entries, remove the
file, and take the entries' effects as whatever was published, so a crashed
writer holds nothing back. A crash can leave a write unpublished or partly
published: some or none of a batch's records, an acceptance the target's head
never moved to (the next landing on the target publishes it), a waiting
landing that wasn't kept, or a working copy that didn't move (the workspace
module finishes such a move).

**Damage.** A crash during an append leaves part of a frame at the end of the
last segment. It never was an entry: readers skip it, and the next append cuts
it off. Other damage loses the entries it covers. Readers read past it from
both ends of the segment and report how many entries were lost, and the index
rebuilds itself from the store, since those entries may have named records. The
first reader to find damage in the last segment starts a new segment, so
appends continue past it. When the damage is at the end of the last segment,
the next append skips as many sequence numbers as the damaged bytes could
hold, so none is reused.

```
.origin/oplog/
  lock                       held exclusively while appending
  writers/<n>                held by each writer while it writes
  <first sequence number>    segments of entries, 16 hex digits each
```

### Record index

The index knows what reading every record would tell, without reading them:
each change's revisions and heads (more than one head means the change
diverged), the statements about each record and the statements they claim to
supersede, the promotable statements by kind, issuer and declared inputs, and
the order this node received its records in. It also caches the input digests
of promotable statements, which take reading their subjects' trees to
compute.

The index is derived from the store and never trusted over it. A missing or
corrupt index is rebuilt from the store's records. A rebuild skips the
objects that are corrupt or don't decode, and reports them.

On disk it is one append-only file of frames, `index/log`. A frame holds
either the records of some op log entries, with the sequence number of the
last of them, or input digests.

Writers don't update the index. Each op log entry holds what the index keeps
of the records it wrote. Opening the index catches up: it reads the op log
entries after the last one indexed, adds the records that are published, and
appends them to `index/log` without syncing. Records of entries that haven't
settled yet, because their write is still in progress, are kept in memory
only, and appended once their entry settles. A frame lost to a crash is
caught up again from the op log. The index is rebuilt if the op log no longer
has the entries it needs, or if `index/log` is damaged other than by a
partial last frame.

A rebuild holds `index/lock` exclusively and starts from the op log entry
settled last before it scans the store, so it misses no record. Records of
entries still unsettled once the scan ends are kept in memory only. It keeps
the arrival order the old log knew, and puts other records after them.

The directory also holds `index/supersession`, a separate lock: issuing a
statement that supersedes holds it to read an issuer's current statement and
issue the next.

## Command line

```
origin init                         # a repository with `policy` and `main`
origin new [desc] [--on <target>]   # start a change
origin describe "..."               # refine its intent
origin edit <change>                # move the working copy
origin status | diff | show [<change>] | log [<target>] | evolog [<change>]
origin converge <change>            # merge divergent heads
origin conflicts [--json]           # inspect conflicts or export a plan
origin resolve --plan <file-or-id> [--through <tip>]  # apply exact decisions
origin resolve <path>...            # accept conflicted files as they are
origin operations                   # record a draft and export an empty edit plan
origin apply <file-or-id> [--rebase]
origin abandon [<change>] --reason "..."
origin annotate <rev> <kind> --pass|--fail|--neutral|--withdraw [--inputs ...] [--external] [-m <text> | --payload <file|->]
origin annotate --on <statement> <kind> --pass|--fail|--neutral|--withdraw [-m <text> | --payload <file|->]
origin statements [<rev>] | promote [<rev>]
origin target new <name> --from <target> | targets
origin land [<change>] [--onto <target>] | land --from <target> --onto <target> | land --status
origin clone <url> [path] [--target <t>] | remote [<url>] | fetch | pull | push [<change>...]
origin export <url> <dir> [--target <t>] [--acceptance <id>] [--repository <id>]
origin watch [--kind ...] [--subject ...] [--since <cursor>] [--local]
origin workspace new [--change <c>] [path] | workspace list | workspace rm <path>
origin undo | op log | record
origin login | whoami | permissions | token issue --scope ... [--ttl ...]
origin gc | index rebuild
origin serve | repo create <path> [--admin <principal>]
origin <plugin> ...                 # runs origin-<plugin>, e.g. `origin ci run`
```

## Reproduce a merge

Start in an empty directory with a configured user. These commands create
two changes that add fields at the same gap and disagree on a text file.

```sh
origin init
printf 'pub struct Item {\n}\n' > lib.rs
printf 'old\n' > label
origin land
change=$(origin status | awk 'NR == 1 {print $3}')
printf 'pub struct Item {\n    pub x: u8,\n}\n' > lib.rs
printf 'left\n' > label
origin new --on main
printf 'pub struct Item {\n    pub y: u16,\n}\n' > lib.rs
printf 'right\n' > label
origin land "$change"
origin pull
origin conflicts
```

Check that `lib.rs` contains both fields and only `label` needs a
decision. To exercise replay with Python 3, save the choice outside the
working copy, apply it, undo it and apply it again by digest.

```sh
plan=$(mktemp)
origin conflicts --json | python3 -c '
import json, sys
print(json.dumps([dict(c, replacement="chosen\n") for c in json.load(sys.stdin)]))
' > "$plan"
decision=$(origin resolve --plan "$plan")
rm "$plan"
origin undo
origin resolve --plan "$decision"
origin diff
```

The same file inputs in the same order produce the same overlap ids.
To reproduce the marked files, conflict tree and resolution plan digest,
also use the same target name and sequence number. The closing marker
includes both. For example, changing `main #2` to `main #3` changes the
file the plan expects, so replay reports `stale conflict`.

For the same conflicts and decisions, JSON formatting and list order
do not affect the resolution plan digest. An edit plan includes the
order of its operations. Independently created changes get different ids.
Run the repository's normal checks on the result before landing.

## Testing and benchmarks

Run the merge benchmarks with
`cargo bench --locked -p origin-src --bench land -- 'carry_merged|relocate_reversed|replay_|rename_and_edit|rust_'`.
Use a local filesystem. On tmpfs the measurements exclude most disk
latency. The replay cases time a fresh CLI process, including checkout,
with undo outside the timed interval. The carry cases isolate the update
after the merge has built its position index. The rename and Rust cases
time the tree merge, excluding fixture construction and persistence.

- **Unit and integration tests** cover each module.
- **End-to-end tests** run the `origin` binary in temporary directories, over
  a real `origin serve` and over local paths.
- **HTTP tests** drive every SDK method against a real server.
- **OpenAPI:** `docs/openapi.json` must match the server; `just openapi`
  rewrites it.

Benchmarks (`just bench`) cover:
- store writes and pack lookups;
- snapshots, checkouts and workspace creation on a 20,000-file tree;
- input digests and promotion;
- landing, including concurrent proposers and target-onto-target landings;
- permission checks;
- reading events;
- server request latency and long-poll wakeups;
- clone, push and fetch over HTTP, including a fetch that brings nothing from
  a long history;
- the CI worker's overhead per check.

`just bench-git` times `status`, snapshots and sync against git with
hyperfine.

The **swarm scenario** is a skill run from T3 Code:
1. Three agents work in parallel workspaces and land on a feature target. One
   changes a shared signature that another depends on, so a landing
   conflicts.
2. Each new candidate needs its own results.
3. Processes are killed with `kill -9` along the way: a checkout, the CI
   worker and the server.
4. The work reaches `main` in a single acceptance.
5. The skill checks that target chains stay consistent and that no revision
   is lost, and reports timings.

`scripted.sh` is its dry run, with scripted edits in place of the agents.

## Later

- A virtual filesystem for workspaces: FUSE on Linux first, then FSKit on
  macOS. It goes behind a `Vfs` trait in `origin-os`.
- A `Watch` trait (inotify, FSEvents) instead of polling, if polling ever
  shows up in profiles.
- Webhooks, as a plugin.
- More structural drivers for declarations, imports and other languages.
- Batching several changes per acceptance, and speculative merge trains.
- Set reconciliation (Negentropy-style) for sync.
- Remotes on plain storage, such as S3 with conditional writes.
- `origin-review` (a UI) and `origin-semantic` (tree-sitter diffs).
- Signed statements from outside issuers, and identities separate from keys.
- A git bridge.
- A local log of drafts, `origin draft list` and `origin draft restore`, to
  take back a group of edits.
