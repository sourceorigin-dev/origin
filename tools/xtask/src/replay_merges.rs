//! `cargo xtask replay-merges`: merges files again that both sides of a real
//! merge edited, and compares the results with what was committed and with
//! `git merge-file`. Reads the history's objects, and never checks out or runs its
//! code.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use origin_os::Native;
use origin_repo::store::Store;
use origin_shared::{EncodedObject, EntryKind, EntryName, Record, Tree, TreeEntry, TreeId};
use sourceorigin_standard::{CommandExt, Workspace};

/// A bare clone of a public history, which every run reads from the same commit.
pub struct ReplayMerges {
    history: PathBuf,
    store: Store<Native>,
}

/// A file that both sides of a merge edited.
struct Edited {
    merge: String,
    path: String,
    /// The file's blobs: the base's, each side's and the merge's.
    blobs: [String; 4],
}

impl ReplayMerges {
    const URL: &str = "https://github.com/rust-lang/cargo";
    const COMMIT: &str = "a6661691ebff138203a4f05fc9d3be064f07d76e";
    /// How many generations of commits to fetch, enough for [`Self::MERGES`].
    const DEPTH: &str = "--depth=1000";
    const MERGES: &str = "--max-count=600";

    /// Replays the merges and prints how many files each tool merged as they were
    /// committed, merged otherwise, or left to decide. Keeps the history in the
    /// target directory, and fetches it if it isn't there.
    ///
    /// # Errors
    ///
    /// Fails if Origin merges a file differently the second time or with the sides
    /// swapped, or merges one into something that neither was committed nor is
    /// what git makes. Fails if git merges more files as they were committed, or if
    /// the history can't be fetched or read.
    pub fn run(workspace: Workspace) -> Result<()> {
        let dir = workspace.target_dir()?.join("replay-merges");
        let store = dir.join("origin");
        if store.exists() {
            fs::remove_dir_all(&store)?;
        }
        let task = Self {
            history: dir.join(Self::COMMIT),
            store: Store::new(store, Native::default()),
        };
        task.store.init()?;
        task.fetch()?;

        let files = task.edited()?;
        ensure!(
            !files.is_empty(),
            "the history has no file both sides edited"
        );
        let mut totals = [BTreeMap::new(), BTreeMap::new()];
        let mut wrong = 0;
        let mut objects = Vec::new();
        let mut merges = Vec::new();
        for file in &files {
            if let Some(trees) = task.trees(file, &mut objects)? {
                merges.push((file, trees, task.git_merge(file, &mut objects)?));
            }
        }
        task.store.write_all(&objects)?;
        for (file, [base, ours, theirs, committed], git) in merges {
            let merge = |ours, theirs| -> Result<Option<TreeId>> {
                let merge = task.store.merge(Some(base), ours, theirs)?;
                Ok(merge.conflicts.is_empty().then_some(merge.tree))
            };
            let origin = merge(ours, theirs)?;
            for (result, totals) in [origin, git].into_iter().zip(&mut totals) {
                let outcome = match result {
                    Some(tree) if tree == committed => "as committed",
                    Some(_) => "otherwise",
                    None => "left to decide",
                };
                *totals.entry(outcome).or_insert(0) += 1;
            }
            let problem = if merge(ours, theirs)? != origin {
                "merges differently the second time"
            } else if merge(theirs, ours)? != origin {
                "merges differently with the sides swapped"
            } else if origin.is_some_and(|tree| tree != committed) && origin != git {
                "merges into something else than git and than was committed"
            } else {
                continue;
            };
            eprintln!("{} of {}: {problem}", file.path, file.merge);
            wrong += 1;
        }
        for (tool, totals) in ["origin", "git"].into_iter().zip(&totals) {
            println!("{tool}: {totals:?}");
        }
        ensure!(wrong == 0, "{wrong} files merge wrongly");
        let [origin, git] = totals.map(|totals| totals.get("as committed").copied());
        ensure!(
            origin >= git,
            "git merges more files as they were committed"
        );
        Ok(())
    }

    fn git(&self, args: &[&str]) -> Command {
        let mut git = Command::new("git");
        git.arg("-C").arg(&self.history).args(args);
        git
    }

    fn fetch(&self) -> Result<()> {
        if self.history.exists() {
            return Ok(());
        }
        let partial = self.history.with_extension("partial");
        if partial.exists() {
            fs::remove_dir_all(&partial)?;
        }
        let git = |args: &[&str]| Command::new("git").arg("-C").arg(&partial).args(args).run();
        fs::create_dir_all(&partial)?;
        git(&["init", "--quiet", "--bare"])?;
        git(&["fetch", "--quiet", Self::DEPTH, Self::URL, Self::COMMIT])?;
        fs::rename(&partial, &self.history)?;
        Ok(())
    }

    /// Returns the files both sides edited in the merges of two commits with one
    /// merge base. Leaves out files a side added, renamed or deleted.
    fn edited(&self) -> Result<Vec<Edited>> {
        let mut files = Vec::new();
        let parents = [
            "--first-parent",
            "--min-parents=2",
            "--max-parents=2",
            "--parents",
        ];
        let mut list = self.git(&["rev-list", Self::MERGES, Self::COMMIT]);
        for line in list.args(parents).read()?.lines() {
            let [merge, ours, theirs] = line.split(' ').collect::<Vec<_>>()[..] else {
                continue;
            };
            let bases = self.git(&["merge-base", "--all", ours, theirs]).read()?;
            let [base] = bases.lines().collect::<Vec<_>>()[..] else {
                continue;
            };
            let mut theirs = self.changes(base, theirs)?;
            let mut committed = self.changes(base, merge)?;
            for (path, [old, ours]) in self.changes(base, ours)? {
                if let Some([_, theirs]) = theirs.remove(&path)
                    && let Some([_, committed]) = committed.remove(&path)
                    && ours != theirs
                {
                    files.push(Edited {
                        merge: merge.to_owned(),
                        path,
                        blobs: [old, ours, theirs, committed],
                    });
                }
            }
        }
        Ok(files)
    }

    /// Returns the old and new blob of each regular file `tip` edited since `base`.
    fn changes(&self, base: &str, tip: &str) -> Result<BTreeMap<String, [String; 2]>> {
        let args = [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--diff-filter=M",
            base,
            tip,
        ];
        let diff = self.git(&args).read()?;
        let mut fields = diff.split('\0');
        let mut changes = BTreeMap::new();
        while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
            if let [old_mode, mode, old, new, _] = change.split(' ').collect::<Vec<_>>()[..]
                && old_mode.starts_with(":100")
                && mode.starts_with("100")
            {
                changes.insert(path.to_owned(), [old, new].map(str::to_owned));
            }
        }
        Ok(changes)
    }

    /// Makes each version of `file` a snapshot of that file alone, and adds what it
    /// holds to `objects`. `None` if one isn't text.
    fn trees(
        &self,
        file: &Edited,
        objects: &mut Vec<EncodedObject>,
    ) -> Result<Option<[TreeId; 4]>> {
        let mut trees = Vec::new();
        for blob in &file.blobs {
            let content = self.git(&["cat-file", "blob", blob]).output()?;
            ensure!(content.status.success(), "the history has no blob {blob}");
            if content.stdout.contains(&0) || str::from_utf8(&content.stdout).is_err() {
                return Ok(None);
            }
            trees.push(Self::tree(&file.path, &content.stdout, objects)?);
        }
        Ok(trees.try_into().ok())
    }

    fn tree(path: &str, content: &[u8], objects: &mut Vec<EncodedObject>) -> Result<TreeId> {
        let name = Path::new(path).file_name().and_then(|name| name.to_str());
        let blob = EncodedObject::blob(content);
        let mut tree = Tree::default();
        tree.insert(
            EntryName::new(name.context("a path ends with a name")?)?,
            TreeEntry {
                kind: EntryKind::File,
                id: blob.id(),
            },
        );
        let tree = tree.encode();
        let id = tree.id().into();
        objects.extend([blob, tree]);
        Ok(id)
    }

    /// Returns what `git merge-file` makes of `file`, or `None` if it conflicts.
    /// Adds what the snapshot holds to `objects`.
    fn git_merge(&self, file: &Edited, objects: &mut Vec<EncodedObject>) -> Result<Option<TreeId>> {
        let [base, ours, theirs, _] = &file.blobs;
        let args = ["merge-file", "-p", "--object-id", ours, base, theirs];
        let merged = self.git(&args).output()?;
        match merged.status.code() {
            Some(0) => Ok(Some(Self::tree(&file.path, &merged.stdout, objects)?)),
            Some(1..=127) => Ok(None),
            _ => bail!(
                "git merge-file: {}",
                String::from_utf8_lossy(&merged.stderr)
            ),
        }
    }
}
