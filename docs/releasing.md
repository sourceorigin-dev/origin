# Releasing Origin

Release every crate, the `origin` command line and its notes under one version.
You run one command to prepare a draft, review it on GitHub, then run a
second one to publish it.

## Before you start

- Install the [GitHub CLI](https://cli.github.com) and sign in with an account
  that can write to the repository. You also need `curl`, `tar` and
  `sha256sum`.
- Sign in to crates.io with `cargo login`. The token needs the
  `publish-new`, `publish-update` and `yank` scopes.

Release 0.1.0 only once these are on `main`:

- the merge stack of ORI-103, with its crates
- `origin-workspace` and the exact snapshot export
- the checks that a later version reads what 0.1.0 wrote
- the crate names and homepage of ORI-365

`just release` checks only the last one: it fails while a crate lacks
`homepage = "https://origin-src.dev"` or has a name someone else owns on
crates.io.

## Versions

Every crate has the version of `[workspace.package]` in `Cargo.toml`. Each
version reads what every version since 0.1.0 wrote.

- A minor release, such as 0.2.0, may change formats, commands and APIs. Its
  notes say how to upgrade.
- A patch release, such as 0.1.1, breaks nothing. `just release` refuses one
  that has a breaking change.

Mark a breaking change with `!` before the colon of the pull request's title,
a `BREAKING CHANGE:` footer, or a `## Breaking changes` or
`## Upgrade notes` heading in its description.

## Prepare the draft

1. See what a release would do. This packages every crate, uses the packages
   from outside the workspace, and prints the notes and the other steps:

   ```console
   git switch main && git pull
   just release --dry-run
   ```

2. Prepare it:

   ```console
   just release
   ```

   This releases the version in `Cargo.toml` if it has no tag, or else the
   next minor version. Name another one with `just release 0.1.1`.

3. If `main` doesn't have the version yet, merge the pull request the command
   opens. It waits, then goes on from the merge commit.

The command pushes the commit to the branch `release/v<version>` and starts
[`release.yml`](../.github/workflows/release.yml) there. That workflow runs
CI, packages the crates and builds the archives of the command line. When it
passes, the command creates a draft release for that commit, with the
archives, their checksums and the notes. Nothing is public yet.

## Review the draft

Open the link the command prints and edit the notes on GitHub. They hold:

- the breaking changes, each with `TODO: how to upgrade` for you to replace.
  `just publish` refuses the draft while one is left.
- the full changelog, one line per pull request.

To start from a summary, write it to a Markdown file outside the repository
and pass it when you create the draft:

```console
just release --notes /tmp/notes.md
```

It goes above the changelog. If a change is breaking, the file needs a
`## Breaking changes and upgrading` section with the steps. The command refuses
the file while that section is missing or empty.

To add a fix to the release, merge it, pull `main`, and run `just release`
again. The draft moves to that commit and keeps your edits. Its files are
built again, new breaking changes are listed on top, and the changelog is
updated. If you edited the changelog itself, add the new lines yourself.

## Publish

> [!WARNING]
> A version published to crates.io can't be replaced or deleted.

1. Check the draft without publishing anything. `just publish` takes the version
   from the checkout, so update `main` first:

   ```console
   git switch main && git pull
   just publish --dry-run
   ```

2. Publish it:

   ```console
   just publish
   ```

The command works on the commit of the draft, in a temporary checkout, even
when `main` has moved on. It first checks that the commit is on `main` and has
the version of the draft, and that `release.yml` built the draft's files from
it. It then publishes the crates in dependency order. Last, it checks that
nobody changed the draft meanwhile and publishes it, from which GitHub creates
the tag `v<version>`, and deletes the branch `release/v<version>`.

## Check that it works

```console
cargo install --locked origin-src
origin --version
```

Anyone can check where an archive was built:

```console
gh attestation verify origin-<version>-<target>.tar.gz --repo sourceorigin-dev/origin
```

## Troubleshooting

- **A command stopped partway.** Run it again. `just release` reuses the
  checks that passed and the draft. `just publish` skips the crates it
  already published from this commit.
- **crates.io answers `429 Too Many Requests`.** It limits how many new
  crates an account publishes at once, which the first release can reach. Run
  `just publish` again at the time the error names.
- **`main` moved since the draft.** `just publish` still publishes the draft's
  commit. To release the newer commit, run `just release` again, unless a crate
  is already published: then finish that release with `just publish` first.
- **The draft changed while it was being published.** Someone edited, moved
  or deleted it. Look at it on GitHub, then run `just publish` again. If that
  refuses because crates are published from the earlier commit, save the notes
  you wrote above the changelog to a file and delete the draft. Then check out
  the earlier commit, and draft it again with `just release --notes <file>`.
- **The release checks failed for a passing reason.** Run `just release`
  again, which starts them again.
- **A published version is broken.** Yank each crate with
  `cargo yank --version <version> <crate>`, then release a fixed patch
  version.
