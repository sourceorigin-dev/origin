# The first hosted Origin repository

Move Origin's own development to SourceOrigin without losing a push, a
landing or the ability to repair the host. This plan records the decisions
for SourceOrigin v0.2, which covers groundwork and the first hosted
migration. The [review workflow](review-and-landing.md) can be developed
against disposable repositories in parallel.

## Before the first permanent snapshot

The first five decisions apply to local and hosted repositories. Only the
timestamp decision adds fields to the existing record bodies.

1. **[Ignore files](https://github.com/sourceorigin-dev/origin/issues/76).**
   Read nested `.gitignore` and `.originignore` files with Git pattern
   semantics. At the same directory depth, Origin's rules take precedence.
   A new pattern never untracks a file already in the base.
2. **[Record times](https://github.com/sourceorigin-dev/origin/issues/77).**
   Append UTC milliseconds since the Unix epoch as a canonical little-endian
   `u64` to `Revision`, `Statement` and the signed `AcceptanceBody`. Accept
   revisions and statements up to five minutes ahead of the receiving clock
   and accept old offline work. An authority uses at least the preceding
   acceptance's time on each target. Promotions get their own times. Ignore
   that difference when comparing a promotion with its original. Retention
   still starts when the node stored the statement. Leave blobs, trees and
   attachments unchanged. Commit canonical test vectors for record bytes,
   IDs and signatures.
3. **[Principals](https://github.com/sourceorigin-dev/origin/issues/44).**
   Name one issuer by URL in policy. Use stable opaque subjects for
   `user:<id>` and `node:<id>`. Keep mutable handles, agent names and task
   details out of IDs. Preserve ASCII letters, digits, hyphens and dots,
   except a leading dot. Escape every other byte, including underscores
   and a leading dot, as `_` followed by two hex digits. Reject an encoded
   name over 255 bytes. Generate random local IDs. Only unshared local
   work may be re-authored under the signed-in identity before first push.
4. **[Repository identity](https://github.com/sourceorigin-dev/origin/issues/78).**
   Put a random value in the first policy. The repository takes its ID from
   the signed genesis acceptance of `policy`.
   Pin that ID in the catalog and client, even for [tip-only clones](https://github.com/sourceorigin-dev/origin/pull/224).
   Check it when opening a repository or reconnecting to a remote. Clones,
   restores and replicas preserve it. An independent fork with its own
   authority gets a new genesis and can reference its upstream separately.
5. **[Layout version](https://github.com/sourceorigin-dev/origin/issues/56).**
   Start at v1. Refuse unknown versions and unversioned disposable prototypes.
   Resume known layout migrations after interruption. Preserve the ability
   to read and verify old immutable bytes, IDs and signatures. Keep the
   canonical encoding simple. Moving records on disk must preserve their IDs.

**Open before freezing the encoding.** Decide whether to require lowercase
hex escapes and whether the issuer can ever change. The proposal for
[algorithm tags](https://github.com/sourceorigin-dev/origin/issues/228)
also affects signed bytes. Settle its timing before committing the final
vectors. A layout migration cannot add tags to existing signed records.

[Authority key rotation](https://github.com/sourceorigin-dev/origin/issues/79),
[policy aliases](https://github.com/sourceorigin-dev/origin/issues/48),
[private changes](https://github.com/sourceorigin-dev/origin/issues/87) and
[redaction](https://github.com/sourceorigin-dev/origin/issues/80) remain
separate design discussions.

## Where portable metadata lives

**Decided.** Keep `policy` as the special target for authority and
permissions. An optional ordinary `meta` target holds portable repository
information, such as a description or homepage. It could also hold content
for a repository landing page later. The two targets can have different
editors and review requirements. Editing a description leaves the policy
chain untouched.

Every repository operation must work without `meta`. SourceOrigin keeps
the project catalog, personal preferences and platform defaults. A
repository can version its explicit [limit overrides](#hosted-limits)
on `meta`.

**Open.** The repository metadata schema and file names remain undecided.
Should metadata specify a default target? If so, how would a clone find it
before checkout and choose a target when the metadata is absent?

## SourceOrigin projects and releases

SourceOrigin manages projects and name reservations. A default repository
is optional. Everyone who can see a project must be able to read its
default repository. Public and unlisted projects need an anonymously
readable default. For private projects, compare the actual sets of
readers. Other repositories may have narrower access.

SourceOrigin checks Origin's current rules when choosing the default,
widening project visibility or narrowing repository access. Reject
incompatible settings changes and let the maintainer change or clear
the default first. Never widen repository access automatically.

Policy can also change directly on the Origin node. If the default loses
the required audience, SourceOrigin immediately stops serving its content,
including cached pages and assets. It shows the catalog overview, clears
the incompatible default and asks maintainers to choose a replacement.
If SourceOrigin cannot verify access, it withholds the content until it
can check again. A failed lookup alone leaves the default in place.

**Project settings.** SourceOrigin looks for `project.toml` at the root
of the default repository's optional `meta` target. If the target or file
is absent, SourceOrigin keeps the default page and tells maintainers
how to customize it. Its settings API edits the file as the
caller through an ordinary Origin change. The target's review rules apply.
While an update awaits review, the live page and its assets still come
from the same `meta` acceptance.

An individual release uses an acceptance on a release target. Statements
on that acceptance describe the version, builds, artifacts, digests and
release notes. Repositories can release independently. Components and
coordinated releases are deferred. This plan needs no project-wide Origin
object or transaction across repositories.

## One server library, two hosts

After the prototype stack lands, extract
[`origin-server`](https://github.com/sourceorigin-dev/origin/issues/53).
Stock `origin serve` uses a static catalog and generic OpenID Connect.
SourceOrigin's `apps/origin-host` embeds the same server with its own
catalog adapter and Origin Auth. The library emits
[tracing spans](https://github.com/sourceorigin-dev/origin/issues/55).
Each host installs its subscriber.

- An async `RepoCatalog` resolves a fixed `{namespace}/{repo}` to a stable
  catalog ID, repository state and service. Check the signed identity when
  opening the store. A rename changes the route and preserves both IDs.
- The [async `Authenticator`](https://github.com/sourceorigin-dev/origin/issues/45)
  supplies a principal, capabilities and expiry. The queue remembers who
  submitted a landing and rechecks their rights when it lands. A queued
  request can outlive a short sign-in token. How to preserve its original
  scope across expiry still needs a precise rule.

Mutation hooks wake consumers. Replay durable events from a saved cursor
on startup, on wakeup and periodically. Save the cursor after processing,
tolerate duplicates and reconcile with repository state if it expires.
SourceOrigin must be able to rebuild its browsing and discovery index from
Origin even if a process crashes before sending a notification.

### How the host reaches the catalog

**Decided.** `apps/origin-host` implements the async `RepoCatalog`
contract by calling the private catalog API in `apps/sourceorigin` over a
piqueld link. The platform alone manages catalog credentials, SQL and
migrations. The host authenticates as a service with access limited to
the catalog operations it needs. Clients exchange repository data directly
with the host. Stock Origin needs no API changes, polling registry or
[private creation listener](https://github.com/sourceorigin-dev/origin/issues/84).

For each repository request, the host asks the platform to resolve the
name to a stable catalog ID, current hosting state and pinned genesis ID.
Reuse open local stores by catalog ID. If the catalog is unavailable,
return a temporary failure.
A stale mapping must never allow writes to a suspended repository. Measure
lookup latency and availability during a platform restart before considering
a catalog cache. When listing repositories, page through catalog entries
and apply Origin's read rules before returning names.

The platform reserves the name, stable catalog ID and first administrator
in PostgreSQL. The host lists its pending creations and uses the catalog ID
to resume each one, reusing any signed genesis already on disk. On
completion, the platform records the signed genesis ID and activates the
repository in one transaction. Repeating completion for the same ID pair
succeeds. A different genesis ID for the same reservation is a conflict.

## How clients reach a repository

**Decided.** Clients and SDKs must work with any standard Origin host.
The website, T3 Code, agents and independent clients call Origin directly
for changes, history, reviews, checks, events and landings. Add missing
repository operations to Origin.

Origin Auth registers Origin and SourceOrigin as separate API resources
with distinct audiences and scopes. Each API checks its own audience and
the scopes required by the operation. When the platform acts on a
repository for a caller, it exchanges the token for one scoped to Origin.

SourceOrigin features are optional. For example, a client can review a
revision on any Origin host. On SourceOrigin it can also save private
viewing marks through the platform API. SourceOrigin provides hosting,
the project catalog and the cross-project inbox. Initially, a human admin
manages membership manually in each repository and lands policy edits
under its own rules. Project templates and bulk policy updates can wait.

People use `sourceorigin.dev/<project>/<repo>` for hosted repositories.
Origin treats the project as a namespace. Given the repository address
`https://sourceorigin.dev/sourceorigin/origin`, the CLI and SDK must agree
on the following pieces regardless of which host serves the API.

- The repository is `sourceorigin/origin`. The default clone folder is
  `origin`, the final component. An explicit destination still wins.
- The SDK adds `/api/v1/repos/` once, followed by both components and the
  operation, for example `/api/v1/repos/sourceorigin/origin/targets`.

The prototype CLI rejects HTTPS and splits HTTP URLs at the final slash.
That leaves the namespace in the server base, ahead of the SDK's API
prefix. Coordinate [HTTPS](https://github.com/sourceorigin-dev/origin/issues/33),
parsing, SDK paths and clone naming with the two-segment server routes.

**Agreed in outline.** SourceOrigin plans to serve the standard Origin API
at `origin.sourceorigin.dev` and the platform API at `api.sourceorigin.dev`.
Any host can offer optional discovery. An explicit server URL must work
without discovery or a separate site.

For example, a public `GET https://sourceorigin.dev/-/origin` could
advertise `https://origin.sourceorigin.dev` as the server base. The SDK
would use the ordinary repository routes there. Resolve the destination
before sign-in, never forward site credentials and preserve the original
address, resolved base and pinned repository identity across reconnects.

**Open in Origin.** Decide the discovery path, document format and rules
for trusting a destination or a change of destination. The example path
is illustrative. Bare names currently denote local paths. Whether to
accept a hostname without a scheme and how to keep local paths unambiguous
remain open.

## What success guarantees

A local snapshot stays local. **A hosted push or landing succeeds only
after both the primary and an independent destination have durably stored
enough to recover it.** This includes pushed agent work awaiting review.

| Operation | What the independent archive must recover |
| --- | --- |
| Push | Change heads, revisions, statements and their reachable objects, including unlanded work |
| Landing | Signed acceptance chains through the acknowledged target heads, including policy, evidence and all objects needed to verify and restore them |

Reuse objects already archived. Accept the extra latency. If the archive
is unavailable, wait or report that success is unconfirmed. Reconcile
interrupted writes before retrying so a lost response cannot cause a second
landing. The archive protocol and retry identifiers remain open. A general
object store and multiple writable servers can wait.

Keep nightly volume backups with the node stopped during the copy.
[Replaying signed acceptances](https://github.com/sourceorigin-dev/origin/issues/85)
can establish that each recovered entry is authentic. Only comparison with
independent heads can establish completeness. A clone can start at the tips.
The [one-way Git mirror](https://github.com/sourceorigin-dev/origin/issues/58)
continues existing Git history for builds and repairs. It omits policy,
signatures and unlanded work.

## External contributions

**Decided for public hosting.** [Triage](https://github.com/sourceorigin-dev/sourceorigin/blob/5475e3e91495243382de8758ababd6ca758a424a/docs/plans/platform/triage.md)
is an optional Origin protocol capability. On any supporting host, a
signed-in contributor can use `origin push` on the same remote throughout,
without a fork. Standalone Origin can offer direct pushes alone.
SourceOrigin v0.2 can ship without triage.

Origin defines how a standard client submits work, explicitly fetches a
pending version, checks status and admits or declines a submission. Origin
applies its normal transfer, authorization and validation rules. The host
provides temporary storage, manages the queue and presents it to users.
SourceOrigin also handles replies, moderation and notifications.

**Open.** Define the wire format and storage interface. One option is to
share submission logic in `origin-server` and plug in a temporary store
from the host.

| Repository mode | What happens to a new outside contribution |
| --- | --- |
| Closed | Refuse the submission before upload. |
| Triaged | Stage it for a maintainer's decision. This is the default when a public repository enables outside contributions. |
| Open | Eligible contributors push directly. |

Origin enforces repository permissions. Maintainers and trusted contributors
can have direct push access without permission to land.

### While a change is pending

The prototype can send a push in several [packs](../design.md#pushing)
and write snapshots before checking expected heads. Choose the destination
before the first pack. Show the visibility and retention terms. If a client
cannot represent a pending submission, refuse it before upload.

Keep pending objects outside the repository's store, log, indexes and
permanent archive. Stage only new objects. Resolve dependencies through
a read-only view of repository data the contributor can access. Keep the
base available while the submission exists. Ordinary clones, fetches and
change feeds skip pending work. It produces no ordinary repository events
and cannot start CI, deployments or agent tasks.

On a public repository, visitors can discover pending contributions in
the separate queue and inspect their history, dependencies and full diff.
Apply current read rules, including hidden paths, on every read. Keep private
changes out of the public queue. Signed-in participants can reply to add
context. Replies carry no review verdict.

Return a **Submitted for triage** receipt with a stable link, change ID,
submitted revision and actual expiry. Initially, pending storage is best
effort. Expiry is a cleanup deadline. The receipt must warn contributors
that **work can disappear earlier and they must keep a local copy until
admission**. An independent staging replica can wait. The author can check
status, update the same entry by pushing another revision or withdraw it.

**Explicit fetch, agreed in outline.** A reader with access, including
the author on another device, can fetch a specific pending version by
link or ID into a fresh workspace. Recheck access when serving it. Show
its source and pending status. Fetching leaves the change pending. The
local checkout survives expiry, withdrawal or decline.

### Admit once per change

A maintainer takes a quick look and either **declines with a reason** or
**admits for review**. Notify the contributor of the decision. Requests for
changes, approval and checks belong to ordinary review after admission.

1. At publication, atomically compare the complete submission version and
   expected heads with what the maintainer inspected. If either moved,
   show the new state for another decision. Recheck permissions, authorship,
   target and dependencies. Import only the selected revisions, required
   objects and permitted statements through Origin's normal validation.
2. Preserve the link, change ID, revision IDs and author. Record the
   admitting maintainer separately. Resume interrupted imports by version
   without duplicating work. Confirm admission only once the primary and
   independent archive meet the [push guarantee](#what-success-guarantees).
   Reconcile the outcome before releasing temporary objects.
3. The author can now push revisions directly to that change under current
   permissions, limits and rules for closed changes. Admission grants no
   general push, approval or landing rights. Apply the repository's mode
   to each new change, even in the same push.

### Hosted limits

SourceOrigin enforces a shared request and bandwidth budget per caller
across repositories, submissions, updates and direct pushes. Changing
repositories or gaining direct push rights gives no extra capacity.
Bound and expire incomplete uploads too.

SourceOrigin starts with **five pending changes per contributor per
repository** and **30 days of best-effort retention**. The host owns the
defaults, counters and enforcement. Only explicit repository overrides
are versioned on that repository's `meta` target. SourceOrigin reads the
landed settings, falls back to its defaults when absent and always applies
platform limits. Origin stores the settings as ordinary files. The protocol
prescribes no rate policy or numeric defaults.

### Stacks

**Agreed in outline.** Submit a related stack in one push and group it in
the queue. Count each distinct pending change against its author's limit.
Updates reuse the existing slot and admitted dependencies cost none.
Check capacity for the entire stack before upload. A retry must never
reserve the same slots twice.

If B needs A and C needs B, show prerequisites and let a maintainer admit
A alone, both A and B, or all three. Leave the rest pending. Declining A
blocks B and C until their author changes their bases or withdraws them.
Updates and replies should leave the deadline unchanged.

**Open.** Decide when to ship stack support, how to handle branches and
multiple authors, and how maintainers can extend a deadline.

## Before switching away from GitHub

GitHub remains authoritative until both exercises pass.

1. **Rehearse daily work.** Replay completed tasks on disposable copies
   without `.git`. In the T3 Code fork, run concurrent agents in separate
   native workspaces. Include a stack, new files and ignored output.
   Exercise checkpoint, diff, rollback and restart without disturbing the
   other workspace. Run changed checks, review just the updates, push,
   land and fetch into a fresh workspace. Compare the resulting tree and
   selected checks with the expected results.
2. **Prove recovery.** Back up an isolated primary. Then push unlanded
   changes and statements and land changes on code and policy targets.
   Record acknowledged heads and the contents of pushed revisions outside
   the node.
   Discard the primary. Restore using only the stopped-volume backup and
   independent archive. Compare all acknowledged change and target heads,
   unlanded file contents, statements and evidence. Run
   [`origin verify`](https://github.com/sourceorigin-dev/origin/issues/57).
   Keep writes disabled on any gap or mismatch. Resume writes and confirm
   new acceptances extend the same chains.

Start Origin from a snapshot of its Git tip. Keep earlier history in Git
and continue it through the mirror. Move the source repositories of
SourceOrigin and piqueld after Origin. Keep the Git fallback usable when
either service needs repair.

## What clients need

- **T3 Code** is the primary workflow. Share a worktree abstraction in the
  fork across workspace creation and checkpoint operations. Leave
  [colocated Git mode](https://github.com/sourceorigin-dev/origin/issues/59)
  on hold. The [engineering standard](https://github.com/sourceorigin-dev/standard/issues/245)
  needs file discovery and changed paths relative to a base.
- **SourceOrigin** reads durable approvals, checks, deploy and release
  evidence from Origin.
  Stream [diffs between arbitrary records](https://github.com/sourceorigin-dev/origin/issues/81)
  filtered by access. Expose dependency-aware stack operations and explain
  changed review and check coverage. How to attribute agent work and link
  it to a task remains open.
- **piqueld** can start separating its Git and GitHub integrations from
  Origin and SourceOrigin adapters now. A [target advancement notification](https://github.com/sourceorigin-dev/origin/issues/24)
  wakes reconciliation. [Export the exact acceptance](https://github.com/sourceorigin-dev/origin/issues/64)
  for manifests and builds, then attach a [deploy statement](https://github.com/sourceorigin-dev/origin/issues/63)
  to that acceptance. Production promotion stays in piqueld.
