//! Inspecting alternatives and accepting a reviewed file.

use std::io::{self, Read};

use anyhow::{Context, Result, ensure};
use origin_shared::{EncodedObject, EntryKind, ObjectId, RepoPath, Revision, TreeEntry, TreeId};
use serde::Serialize;

use super::Workspace;
use crate::oplog::Why;
use crate::tree::Snapshots;

#[derive(Serialize)]
struct Alternative {
    kind: EntryKind,
    id: ObjectId,
    text: Option<String>,
}

#[derive(Serialize)]
struct Unresolved {
    path: RepoPath,
    edited: bool,
    terms: Vec<Option<Alternative>>,
}

impl Workspace {
    /// Lists readable conflicts under a shared collection lock. With `json`,
    /// includes the working snapshot ID and input versions.
    ///
    /// # Errors
    ///
    /// Fails if the workspace cannot be snapshotted or a required object cannot be read.
    pub fn conflicts(&mut self, json: bool) -> Result<()> {
        let working = self.accessible_snapshot()?;
        if !json {
            for path in working.conflicts.paths() {
                println!("{path}");
            }
            return Ok(());
        }
        let snapshot = working.files;
        let mut conflicts = Vec::new();
        for (path, value) in self.store.unresolved(snapshot)? {
            let mut terms = Vec::new();
            for entry in value.terms() {
                let Some(&TreeEntry { kind, id }) = entry.as_ref() else {
                    terms.push(None);
                    continue;
                };
                let text = if matches!(kind, EntryKind::File | EntryKind::Executable) {
                    let bytes = self
                        .store
                        .try_blob(id)?
                        .with_context(|| format!("missing input {id} for {path}"))?;
                    String::from_utf8(bytes).ok().filter(|s| !s.contains('\0'))
                } else {
                    None
                };
                terms.push(Some(Alternative { kind, id, text }));
            }
            conflicts.push(Unresolved {
                path,
                edited: value.edited,
                terms,
            });
        }
        println!(
            "{}",
            serde_json::json!({ "snapshot": snapshot, "conflicts": conflicts })
        );
        Ok(())
    }

    /// Records a revision accepting the conflicted drafts at `paths`. With
    /// `stdin`, replaces one conflicted regular file if the snapshot matches.
    /// Holds a shared collection lock and publishes under the push lock.
    ///
    /// # Errors
    ///
    /// Fails for a stale snapshot, a workspace behind its change, an invalid
    /// replacement path, or a failure to read, check out or record the result.
    pub fn resolve(&mut self, paths: &[RepoPath], stdin: Option<TreeId>) -> Result<()> {
        let mut bytes = Vec::new();
        let mut working = if stdin.is_some() {
            io::stdin()
                .read_to_end(&mut bytes)
                .context("read replacement")?;
            let current = self.accessible_snapshot()?;
            self.following(current)?
        } else {
            self.refresh()?
        };
        let resolved = working.conflicts.resolve(paths);
        let replacement = if let Some(expected) = stdin {
            ensure!(
                working.files == expected,
                "the working copy changed, run origin conflicts again"
            );
            ensure!(
                paths.len() == 1 && resolved.len() == 1,
                "provide one unresolved path"
            );
            let path = &resolved[0];
            let entry = Snapshots::new(&self.store)
                .entry_at(expected, path)?
                .filter(|e| matches!(e.kind, EntryKind::File | EntryKind::Executable))
                .with_context(|| format!("{path} is not a regular file"))?;
            self.record_changes(&mut working)?;
            let blob = EncodedObject::blob(&bytes);
            let id = blob.id();
            self.store.write_all(&[blob])?;
            Some(TreeEntry {
                kind: entry.kind,
                id,
            })
        } else {
            None
        };
        if resolved.is_empty() {
            println!("No conflict to resolve there.");
            return Ok(());
        }
        let choices: Vec<_> = resolved.iter().cloned().map(|p| (p, replacement)).collect();
        let (snapshot, trees) = self.store.draft(working.files, working.files, &choices)?;
        self.store.write_all(&trees)?;
        let revision = Revision {
            timestamp: self.store.now(),
            predecessors: vec![working.id],
            author: self.config.user(),
            snapshot,
            ..working.revision.clone()
        };
        self.save(&mut working, &revision, Vec::new(), Why::Command)?;
        println!("Resolved {}", Self::list_paths(&resolved));
        if !working.conflicts.is_empty() {
            Self::print_conflicts(&working.conflicts);
        }
        Ok(())
    }
}
