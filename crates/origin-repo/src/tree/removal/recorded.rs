//! Compare the source occurrences selected by recorded moves.

use super::{Alignment, FileChange, Platform, Store, StoreError, Transfer, TreeEntry};

/// A move accepted since the pending base. File changes run from the
/// accepted snapshot back to the original plan input.
#[derive(Clone)]
pub struct RecordedMove {
    pub transfer: Transfer,
    pub base: origin_shared::Base,
    pub source: FileChange,
}

impl RecordedMove {
    /// Returns whether `t` applied to `input` selects the same source occurrence and
    /// insertion point on the same paths. Fails if a source blob cannot be read.
    pub fn matches<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
        input: Option<TreeEntry>,
    ) -> Result<bool, StoreError> {
        let other = &self.transfer;
        if t.paths != other.paths
            || t.original != other.original
            || t.count != other.count
            || t.before != other.before
        {
            return Ok(false);
        }
        if input == self.source.new {
            return Ok(t.start == other.start);
        }
        let Some([ours, theirs]) = store.text_inputs([input, self.source.new])? else {
            return Ok(false);
        };
        let [left, right] =
            [&ours, &theirs].map(|bytes| FileChange::lines(bytes).collect::<Vec<_>>());
        let Some(range) = FileChange::line_range(t, left.len()) else {
            return Ok(false);
        };
        Ok(Alignment::relocate(&left, &right, range)
            .is_some_and(|span| Some(span) == FileChange::line_range(other, right.len())))
    }
}
