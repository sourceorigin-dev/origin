# Reviewing and landing changes with SourceOrigin

Our first review milestone is to **review and land a real Origin change
entirely through SourceOrigin**. This plan records decisions for that work.
See the [Origin design](../design.md) for what the prototype implements and
[SourceOrigin's platform plan](https://github.com/sourceorigin-dev/sourceorigin/pull/527)
for the platform milestones. The [first hosted repository](hosted-history.md)
has its own requirements for permanent history, recovery and migration.

**Repeat only the work that has become invalid.** When a revision changes,
keep every review, check, resolution and decision whose inputs still hold.
Origin must be able to explain what needs attention and why.

## What survives a revision

You mark 45 of 47 changed files as viewed. An agent edits two of those 45
and adds a file. When you return, 43 of 48 are still viewed. You have five
files to read, including the two you never opened. You can still see the
full diff.

**Viewing is private.** SourceOrigin keeps each person's progress in
PostgreSQL. For each file in a change, remember the revision the person
actually saw and the effect they saw there. Compare each file against its
own last viewed revision, even across a stack. Viewing a file writes
nothing to the repository and never counts as approval.

**Approval is explicit.** Submitting an approval writes one immutable
review statement in Origin. It names the revision and covers the file
effects the reviewer approved together. A request for changes is also an
explicit review decision. The queue must be able to check approval from
Origin's records alone, even after optional attachments expire.

A file's effect is its path and the entries at that path in the revision's
base and resulting snapshot. Each entry includes its kind and object ID.
An absent entry represents one side of an addition or deletion. Compare
both sides exactly, including the base. This makes the first version
conservative when a rebase touches another line of the same file.

For a new revision of the same change on the same target, the queue
compares the candidate's effects with the approved scope.

- A rebase over unrelated files preserves coverage of every identical effect.
- A new or changed effect needs review. A file that drops out of the diff
  no longer needs coverage. A rename changes the paths involved.
- If three of 48 approved effects change, show the reviewer those three.
  Keep the other 45 covered. The reviewer explicitly submits the updated
  approval. The previous statement remains part of history.

The queue evaluates the whole candidate under the policy in force at
landing. A reviewer's filtered diff can never establish approval of
effects they couldn't see. CI still uses
[declared inputs](../design.md#promotion-by-input-digest). Equal file effects
alone say nothing about whether a check must run again.

## Keep the revision the caller chose

**Decided.** Pin the revision under review. If a change moves while a
reviewer reads revision A, their review still refers to A. Where stale
state could change the meaning of an action, the caller supplies the
expected revision or version. The service publishing the result checks
that expectation atomically with publication, including on queued retries.

Suppose a request to land A waits for CI. An agent pushes B, then CI
passes for A. The queue must preserve the original expectation across
retries and restarts. On conflict, report expected A and current B, or
all current heads if the change diverged. Even if B inherits all of A's
review coverage, the request to land A cannot silently land B.

The prototype's landing proposal names a change by ID. The queue's
evidence subject identifies what needs checking. Retrying the proposal
by change ID alone can select a newer revision.

**Open.** When the queue itself rebases A onto a newer target tip,
which rebases can proceed under the original request and which require
fresh confirmation? Reusing evidence and authorizing a landing are
separate decisions.

## Dependencies can branch and join

Suppose the API and background jobs both need a schema change. Integration
tests need both the API and the jobs. Either implementation can land first.
The tests wait for both. Neither implementation has to rebase just because
the other one was reviewed first.

- **Predecessors** record how an implementation evolved.
- **Base** identifies the state against which the revision was written.
- **Dependencies** name the changes required for acceptance. Each revision
  pins the exact revision of each dependency it was built against.

Use the same graph to prepare workspaces, order reviews, schedule CI,
report conflicts, decide landing eligibility and show relationships in
SourceOrigin. When a prerequisite moves, keep the old pins reproducible.
Reevaluate affected work against the new inputs and explain what can carry
over. A change with one prerequisite is the ordinary linear case.

## Conflicts and evidence

Keep the common ancestor, both proposed versions, the conflicting regions
and the eventual resolution available through structured records. Start
with the existing [conflict statement](../design.md#conflicts). An unrelated
edit in the same file must leave the conflict open. People and agents can
inspect a conflict without parsing markers and reuse a previous resolution
when its inputs match.

Policy distinguishes evidence that satisfies a requirement, evidence that
blocks landing and information that affects neither. The authority records
the policy and evidence behind an acceptance so a reader can explain the
decision years later. The explanation describes what the authority knew
when it landed the change. A replica can hold only some statements.

Expose the reasons through the public API so the CLI, SourceOrigin and
agents give the same answer. A planned `origin why` can explain a blocked
change, a rerun, a conflict or an acceptance. For a path, connect the
implementation to its intent, reviews, benchmarks, abandoned alternatives
and later corrections. Keep the conclusions and reasons for abandonment.
Agent transcripts stay out of the repository.

## What to build first

These phases order the review work. Start the
[workflow rehearsal and hosting preparations](hosted-history.md#before-switching-away-from-github)
in parallel. The one-way Git mirror is needed for the first migration.
The broader bridge can wait.

1. **Reliable foundations.** Address [checkout](https://github.com/sourceorigin-dev/origin/issues/229)
   and [sync](https://github.com/sourceorigin-dev/origin/issues/230), add
   [three-way line merging](https://github.com/sourceorigin-dev/origin/issues/25)
   with structured conflicts, and finish [TLS](https://github.com/sourceorigin-dev/origin/issues/33)
   and remote authentication. Clean up the merged stack and cut the cost
   of [read-only commands](https://github.com/sourceorigin-dev/origin/issues/225).
2. **Review and land through SourceOrigin.** Embed the
   [shared server](https://github.com/sourceorigin-dev/origin/issues/53)
   with the host's catalog and authentication. Expose active change discovery,
   [streamed diffs](https://github.com/sourceorigin-dev/origin/issues/81),
   review coverage, dependencies and decision explanations. Exercise the
   workflow on a disposable copy while GitHub remains authoritative.
3. **Repository history and protected files.** Build `origin why`, reuse
   conflict resolutions and support [a two-way Git bridge](https://github.com/sourceorigin-dev/origin/issues/32).
   Keep representation, access rights and what appears in a working copy
   independent. Start with [whole-file encryption and rotation](https://github.com/sourceorigin-dev/origin/issues/226),
   then [structured files](https://github.com/sourceorigin-dev/origin/issues/227)
   such as dotenv with visible names and encrypted values. Review the
   cryptography before freezing the encryption format. Decide
   [how to identify signature algorithms](hosted-history.md#before-the-first-permanent-snapshot)
   before freezing the signed record encoding.
4. **Scale with demand.** Defer [speculative landing and batching](https://github.com/sourceorigin-dev/origin/issues/26),
   virtual workspaces and large-scale replication until the workload calls
   for them. Measure time from finished implementation to acceptance.

## Where SourceOrigin can start

These checkpoints in the [prototype stack](https://github.com/sourceorigin-dev/origin/issues/42)
let SourceOrigin develop against a local test repository in stages.

- Through [#140](https://github.com/sourceorigin-dev/origin/pull/140), start
  from a known change ID, fetch revisions, read and submit statements,
  request a landing and inspect what is waiting.
- Through [#145](https://github.com/sourceorigin-dev/origin/pull/145), browse
  directories and files as a signed-in caller with path restrictions.
- Through [#148](https://github.com/sourceorigin-dev/origin/pull/148), exercise
  permission checks on statements, revisions and landings. The next layer,
  [#149](https://github.com/sourceorigin-dev/origin/pull/149), covers handing
  changes to another writer with different path rights.
- Through [#156](https://github.com/sourceorigin-dev/origin/pull/156), see a
  waiting landing retry when its missing evidence arrives.

The stack still leaves the embedded host, streamed diffs and incremental
approval to build. Keep the decision about review coverage in Origin's
shared service so the host and the standalone server apply the same rules.

## How to tell the integration works

Find an active change in SourceOrigin, inspect its dependencies and diff,
and approve it. Land an unrelated change on the target. Verify that the
queue can explain why the approval still applies after rebasing. Then
revise one approved file and verify that only that file needs another look.
Submit the updated review, land the change and trace the acceptance to the
policy, review and check results, all from SourceOrigin.

## Still open

- How should Origin encode durable review scope and combine partial reviews,
  withdrawals and conflicting verdicts from different reviewers?
- When a pinned dependency evolves, what makes a later accepted revision
  satisfy it? How should the queue report a cycle or an abandoned prerequisite?
- When can Origin safely reuse a conflict resolution automatically, and
  when should it offer the previous resolution for confirmation?
