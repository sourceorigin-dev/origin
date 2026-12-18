//! Replay checked transfers on a newer target.

use std::collections::BTreeMap;

use origin_shared::Revision;
use origin_shared::object::work::{Recipe, Step, Transfer, Work};

use super::{
    Conflicted, Conflicts, EncodedObject, EntryKind, FileChange, HashMap, Merge, Platform,
    Snapshots, Store, StoreError, TreeId,
};

struct Movement<'a> {
    source: &'a FileChange,
    destination: &'a FileChange,
}

impl Movement<'_> {
    fn offset(text: &[u8], line: u64) -> Option<usize> {
        let n = usize::try_from(line.checked_sub(1)?).ok()?;
        if n == 0 {
            return Some(0);
        }
        text.iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .nth(n - 1)
            .map(|(i, _)| i + 1)
    }

    fn indent(line: &[u8]) -> &[u8] {
        &line[..line.len() - line.trim_ascii_start().len()]
    }

    fn transplant(
        &self,
        transfer: &Transfer,
        original: &[u8],
        dest: &[u8],
        current: &[u8],
    ) -> Option<Vec<u8>> {
        let start = Self::offset(original, transfer.start)?;
        let finish = transfer.start.checked_add(transfer.count)?;
        let end = Self::offset(original, finish).or_else(|| {
            (!original.ends_with(b"\n")
                && original.split_inclusive(|&b| b == b'\n').count()
                    == usize::try_from(finish - 1).ok()?)
            .then_some(original.len())
        })?;
        let gap = Self::offset(dest, transfer.before)?;
        let (prefix, suffix) = (&original[..start], &original[end..]);
        let moved = current.strip_prefix(prefix)?.strip_suffix(suffix)?;
        if start >= end
            || moved.is_empty()
            || [current, original, dest].iter().any(|b| b.contains(&0))
            || (!suffix.is_empty() || gap < dest.len()) && !moved.ends_with(b"\n")
        {
            return None;
        }
        let block = &original[start..end];
        if moved != block {
            let mut original = block.split_inclusive(|&b| b == b'\n');
            let mut updated = moved.split_inclusive(|&b| b == b'\n');
            if updated.clone().count() != usize::try_from(transfer.count).ok()? {
                return None;
            }
            if transfer.count > 1 {
                let first = original.next()?;
                let last = original.next_back()?;
                if updated.next()? != first
                    || updated.next_back()? != last
                    || updated.zip(original).any(|(line, old)| {
                        Self::indent(line) != Self::indent(old)
                            || line.trim_ascii() == first.trim_ascii()
                            || line.trim_ascii() == last.trim_ascii()
                    })
                {
                    return None;
                }
            }
        }
        let insert = |bytes: &[u8]| [&dest[..gap], bytes, &dest[gap..]].concat();
        if self.source.new?.id != EncodedObject::blob(&[prefix, suffix].concat()).id()
            || self.destination.new?.id != EncodedObject::blob(&insert(block)).id()
        {
            return None;
        }
        Some(insert(moved))
    }
}

impl<P: Platform> Store<P> {
    /// Carries concurrent edits through a revision's recorded moves and renames.
    /// Returns `None` for limited read access, missing move contents, a
    /// missing or inexact recipe or transfers that cannot be applied
    /// independently.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or file cannot be read.
    pub fn replay_transfers(
        &self,
        base: TreeId,
        revision: &Revision,
        onto: TreeId,
    ) -> Result<Option<Merge>, StoreError> {
        let Work::Plan(recipe) = &revision.work else {
            return Ok(None);
        };
        if recipe.input != base
            || self.read_access().is_some_and(|a| !a.reads_all())
            || !recipe
                .steps
                .iter()
                .any(|s| matches!(s, Step::Rename(_) | Step::Move(_)))
        {
            return Ok(None);
        }
        let mut changes: HashMap<_, _> = self
            .diff(base, revision.snapshot)?
            .into_iter()
            .map(|c| (Recipe::key(&c.path), c))
            .collect();
        let mut snapshots = Snapshots::new(self);
        let mut edits = BTreeMap::new();
        let mut merge = Merge::clean(onto);
        let mut disputed = Vec::new();
        for step in &recipe.steps {
            let paths = match step {
                Step::Rename(paths) => paths,
                Step::Move(t) => &t.paths,
                Step::Write(key) => {
                    let Some(change) = changes.remove(key) else {
                        return Ok(None);
                    };
                    let now = snapshots.entry_at(onto, &change.path)?;
                    if now != change.old && now != change.new {
                        return Ok(None);
                    }
                    edits.insert(change.path, change.new);
                    continue;
                }
                Step::Resolve(_) => return Ok(None),
            };
            let (Some(source), Some(destination)) =
                (changes.remove(&paths.from), changes.remove(&paths.to))
            else {
                return Ok(None);
            };
            let (Some(old), Some(result)) = (source.old, destination.new) else {
                return Ok(None);
            };
            let current = snapshots.entry_at(onto, &source.path)?;
            if !matches!(old.kind, EntryKind::File | EntryKind::Executable)
                || snapshots.entry_at(onto, &destination.path)? != destination.old
            {
                return Ok(None);
            }
            if current == source.new {
                disputed.push(Conflicted {
                    path: destination.path.clone(),
                    written: Some(result.id),
                    hunks: Vec::new(),
                });
                edits.insert(destination.path, Some(result));
                continue;
            }
            let Some(current) = current.filter(|entry| entry.kind == old.kind) else {
                return Ok(None);
            };
            let target = if let Step::Move(t) = step {
                if source.new.is_none_or(|e| e.kind != old.kind)
                    || !matches!(result.kind, EntryKind::File | EntryKind::Executable)
                    || destination.old.map_or(EntryKind::File, |e| e.kind) != result.kind
                {
                    return Ok(None);
                }
                let dest = match destination.old {
                    None => Vec::new(),
                    Some(entry) => {
                        let Some(bytes) = self.try_blob(entry.id)? else {
                            return Ok(None);
                        };
                        bytes
                    }
                };
                let (Some(before), Some(now)) =
                    (self.try_blob(old.id)?, self.try_blob(current.id)?)
                else {
                    return Ok(None);
                };
                let movement = Movement {
                    source: &source,
                    destination: &destination,
                };
                let Some(bytes) = movement.transplant(t, &before, &dest, &now) else {
                    return Ok(None);
                };
                merge.blob(result.kind, &bytes)
            } else {
                if source.new.is_some() || destination.old.is_some() || old != result {
                    return Ok(None);
                }
                current
            };
            edits.insert(source.path, source.new);
            edits.insert(destination.path, Some(target));
        }
        if !changes.is_empty() {
            return Ok(None);
        }
        merge.conflicts = Conflicts::new(disputed);
        merge.finish(self, edits)
    }
}
