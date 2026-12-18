//! Stable identities for individual text overlaps.

use std::collections::HashMap;

use origin_shared::landing::LineRange;
use origin_shared::{Digest, RepoPath, TreeEntry};

use super::{Conflicted, Conflicts, Match};

#[derive(Clone, Copy)]
pub(crate) struct Origin<'a> {
    pub path: &'a RepoPath,
    pub entries: [Option<TreeEntry>; 3],
}

impl Origin<'_> {
    pub fn id(self, ordinal: usize) -> Digest {
        let mut key = format!("origin conflict v1\0{}\0{ordinal}", self.path);
        for entry in self.entries {
            key.push('\0');
            if let Some(entry) = entry {
                key.push_str(&entry.id.to_hex());
            }
        }
        Digest::of(key.as_bytes())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Boundaries {
    open: Option<usize>,
    close: Option<usize>,
    duplicate: bool,
}

impl Boundaries {
    fn locate(bytes: &[u8]) -> HashMap<Digest, Self> {
        let mut found = HashMap::<Digest, Self>::new();
        for (i, line) in Conflicts::lines(bytes).enumerate() {
            let line = line.trim_ascii();
            let open = line.starts_with(Conflicts::OURS.as_bytes());
            if !open && !line.starts_with(Conflicts::THEIRS.as_bytes()) {
                continue;
            }
            let Some(id) = line
                .rsplit(|&b| b == b' ')
                .next()
                .and_then(|tag| tag.strip_prefix(b"[origin:"))
                .and_then(|id| id.strip_suffix(b"]"))
                .and_then(|id| str::from_utf8(id).ok()?.parse().ok())
            else {
                continue;
            };
            let pair = found.entry(id).or_default();
            let slot = if open {
                &mut pair.open
            } else {
                &mut pair.close
            };
            pair.duplicate |= slot.replace(i).is_some();
        }
        found
    }

    fn range(&self) -> Option<LineRange> {
        let (open, close) = (self.open?, self.close?);
        (!self.duplicate && open < close).then(|| (open..close + 1).into())
    }
}

/// Conflict marker positions keyed by the overlap ids found in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Locations(HashMap<Digest, Boundaries>);

impl Locations {
    pub fn new(bytes: &[u8]) -> Self {
        Self(Boundaries::locate(bytes))
    }

    pub(super) fn carry(&self, hunks: &mut Vec<origin_shared::landing::ConflictHunk>) {
        hunks.retain_mut(|hunk| {
            let Some(pair) = hunk.id.and_then(|id| self.0.get(&id)) else {
                return false;
            };
            hunk.marked = pair.range();
            true
        });
        hunks.sort_by_key(|h| h.marked.map(|s| s.start));
    }
}

impl Conflicted {
    pub(super) fn relocate(&mut self, old: &[u8], new: &[u8], matching: Match) {
        let (mut tagged, legacy): (Vec<_>, Vec<_>) =
            self.hunks.drain(..).partition(|hunk| hunk.id.is_some());
        self.hunks = legacy;
        if matching == Match::IntactBlock {
            self.hunks.clear();
        } else {
            for legacy in &mut self.hunks {
                legacy.marked = None;
            }
        }
        if tagged.is_empty() {
            return;
        }
        let found = Locations::new(new);
        if matching == Match::IntactBlock {
            let [before, after] =
                [old, new].map(|bytes| Conflicts::lines(bytes).collect::<Vec<_>>());
            tagged.retain(|hunk| {
                let range = hunk
                    .id
                    .and_then(|id| found.0.get(&id))
                    .and_then(Boundaries::range);
                let indices = |span: LineRange| {
                    let start = span.start.checked_sub(1)?;
                    Some(start..start.checked_add(span.count)?)
                };
                let Some(original) = hunk.marked.and_then(indices).and_then(|r| before.get(r))
                else {
                    return false;
                };
                range.and_then(indices).and_then(|r| after.get(r)) == Some(original)
            });
        }
        found.carry(&mut tagged);
        if self.hunks.is_empty() {
            self.hunks = tagged;
        } else {
            self.hunks.extend(tagged);
            self.hunks.sort_by_key(|h| h.marked.map(|s| s.start));
        }
    }
}
