//! Directory listings. Ignore rules apply only to new files.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use gix_ignore::Search;
use gix_ignore::glob::pattern::Case;
use gix_ignore::glob::search::pattern::List;
use gix_ignore::search::Ignore;
use origin_core::tree::Snapshots;
use origin_platform::Platform;
use origin_shared::access::PathAccess;
use origin_shared::{EntryName, RepoPath, Tree, TreeEntry, TreeId};
use parking_lot::Mutex;

use super::{FoundDir, ScanError, Scanner};

/// What to look for below a directory.
pub(super) enum Scope {
    /// Discover new files using the rules inherited from ancestors.
    Discover {
        rules: Vec<Arc<Search>>,
        /// The corresponding subtree once ignore rules are in scope.
        tree: Option<TreeId>,
    },
    /// An excluded directory. Only visit names in its recorded tree.
    Tracked(TreeId),
}

/// What a directory listing says an entry is.
pub(super) enum Listed {
    Dir(Scope),
    File,
}

impl Listed {
    /// Lists a recorded path if it is still a directory or still a file or symlink.
    fn tracked(entry: TreeEntry, kind: fs::FileType) -> Option<Self> {
        match entry.subtree() {
            Some(tree) if kind.is_dir() => Some(Self::Dir(Scope::Tracked(tree))),
            None if kind.is_file() || kind.is_symlink() => Some(Self::File),
            _ => None,
        }
    }
}

impl<P: Platform> Scanner<'_, P> {
    /// Lists entries to snapshot, applying local rules after inherited rules.
    /// Leaves out what the user may not read. The rules of a withheld ignore
    /// file still apply, unless reading it fails.
    /// Locks `snapshots` to find the base tree where the first rules apply.
    /// Fails on directory, rule or tree read errors, or untrackable names.
    pub(super) fn list(
        &self,
        dir: &FoundDir,
        base: Option<TreeId>,
        snapshots: &Mutex<Snapshots<'_, P>>,
    ) -> Result<Vec<(EntryName, Listed)>, ScanError> {
        let (inherited, mut tree) = match &dir.scope {
            Scope::Discover { rules, tree } => (rules, *tree),
            Scope::Tracked(tree) => return self.tracked(dir, *tree),
        };
        let io_error = |source| ScanError::Io {
            path: dir.absolute.clone(),
            source,
        };
        let withheld = self.store.withheld_under(&dir.path);
        let mut entries = Vec::new();
        let mut sources = [None, None];
        for entry in fs::read_dir(&dir.absolute).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            if name.to_str().is_some_and(EntryName::is_reserved) {
                continue;
            }
            let kind = entry.file_type().map_err(io_error)?;
            let readable =
                withheld.is_none_or(|access| Self::reads_found(access, &dir.path, &name, kind));
            if kind.is_file() {
                match name.to_str() {
                    Some(".gitignore") => sources[0] = Some((entry.path(), readable)),
                    Some(".originignore") => sources[1] = Some((entry.path(), readable)),
                    _ => {}
                }
            } else if !kind.is_symlink() && !kind.is_dir() {
                continue;
            }
            if readable {
                entries.push((name, kind));
            }
        }

        let mut local = Search::default();
        let mut buf = Vec::new();
        for (path, readable) in sources.into_iter().flatten() {
            let patterns =
                match List::from_file(&path, Some(self.root), false, &mut buf, Ignore::default()) {
                    Ok(patterns) => patterns,
                    Err(_) if !readable => continue,
                    Err(source) => return Err(ScanError::Io { path, source }),
                };
            local
                .patterns
                .extend(patterns.filter(|list| !list.patterns.is_empty()));
        }

        let mut rules = inherited.clone();
        if !local.patterns.is_empty() {
            if rules.is_empty()
                && let Some(base) = base
                && self
                    .store
                    .read_access()
                    .is_none_or(|access| access.reads_under(&dir.path))
            {
                tree = snapshots
                    .lock()
                    .entry_at(base, &dir.path)?
                    .and_then(TreeEntry::subtree);
            }
            rules.push(Arc::new(local));
        }
        let recorded: Option<Tree> = tree.map(|id| self.store.get(id)).transpose()?;
        let mut relative = PathBuf::from(dir.path.as_str());
        let mut listing = Vec::with_capacity(entries.len());
        for (name, kind) in entries {
            let tracked = recorded
                .as_ref()
                .and_then(|tree| tree.get(name.to_str()?))
                .copied();
            let ignored = if rules.is_empty()
                || (!kind.is_dir() && tracked.is_some_and(|entry| !entry.kind.is_tree()))
            {
                false
            } else {
                relative.push(&name);
                let matched = rules.iter().rev().find_map(|search| {
                    search.pattern_matching_relative_path(
                        relative.as_os_str().as_encoded_bytes().into(),
                        Some(kind.is_dir()),
                        Case::Sensitive,
                    )
                });
                relative.pop();
                matched.is_some_and(|m| !m.pattern.is_negative())
            };
            let name = match name.into_string() {
                Ok(name) => name,
                Err(_) if ignored => continue,
                Err(name) => return Err(ScanError::NonUtf8Name(dir.absolute.join(name))),
            };
            let name = EntryName::new(name).map_err(|source| ScanError::UntrackableName {
                path: dir.absolute.join(&source.name),
                source,
            })?;
            let subtree = tracked.and_then(TreeEntry::subtree);
            let listed = if kind.is_dir() {
                if ignored {
                    let Some(tree) = subtree else { continue };
                    Listed::Dir(Scope::Tracked(tree))
                } else {
                    Listed::Dir(Scope::Discover {
                        rules: rules.clone(),
                        tree: subtree,
                    })
                }
            } else if ignored {
                continue;
            } else {
                Listed::File
            };
            listing.push((name, listed));
        }
        Ok(listing)
    }

    /// Whether the user may read the entry `name` found in `dir`, or something
    /// under it if it is a directory. A name that cannot be tracked is as
    /// readable as `dir`.
    fn reads_found(access: &PathAccess, dir: &RepoPath, name: &OsStr, kind: fs::FileType) -> bool {
        match name.to_str().map(EntryName::new) {
            Some(Ok(name)) if kind.is_dir() => access.reads_under(&dir.join(&name)),
            Some(Ok(name)) => access.reads(&dir.join(&name)),
            _ => access.reads(dir),
        }
    }

    /// Lists readable entries in `tree` still present in `dir` with a compatible type.
    /// Fails if the tree or an entry's metadata cannot be read.
    fn tracked(&self, dir: &FoundDir, tree: TreeId) -> Result<Vec<(EntryName, Listed)>, ScanError> {
        let tree: Tree = self.store.get(tree)?;
        let mut listing = Vec::new();
        for (name, entry) in &tree {
            if self
                .store
                .read_access()
                .is_some_and(|access| !access.reads_entry(&dir.path.join(name), entry))
            {
                continue;
            }
            let path = dir.absolute.join(name.as_str());
            let kind = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata.file_type(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => return Err(ScanError::Io { path, source }),
            };
            if let Some(listed) = Listed::tracked(*entry, kind) {
                listing.push((name.clone(), listed));
            }
        }
        Ok(listing)
    }
}
