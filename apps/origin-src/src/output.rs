//! Helpers for what commands print: file diffs, and exiting quietly when
//! standard output is closed.

use std::fmt;
use std::io;
use std::panic;
use std::process;

use origin_os::Platform;
use origin_shared::landing::LineRange;
use origin_shared::{Digest, TreeEntry};
use similar::TextDiff;

use crate::store::{Store, StoreError};
use crate::tree::FileChange;

/// The `EPIPE` error code, returned when writing to a pipe whose reader
/// closed it. It is 32 on every platform origin supports.
const EPIPE: i32 = 32;

/// Prints `origin-repo` warnings on this thread to stderr until the guard is dropped.
pub fn log_repo_warnings() -> tracing::subscriber::DefaultGuard {
    tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_env_filter("origin_repo=warn")
            .without_time()
            .with_target(false)
            .with_ansi(false)
            .with_writer(io::stderr)
            .finish(),
    )
}

/// Makes the process exit quietly, with success, when the reader of its
/// standard output closes it, as in `origin log | head`. Without this,
/// `println!` panics, because Rust ignores `SIGPIPE`. Records are written
/// to survive a crash, so exiting mid-command is safe. Other panics are
/// reported as usual.
pub fn exit_quietly_on_broken_pipe() {
    let report = panic::take_hook();
    let broken = format!(
        "failed printing to stdout: {}",
        io::Error::from_raw_os_error(EPIPE)
    );
    panic::set_hook(Box::new(move |info| {
        if info.payload_as_str() == Some(broken.as_str()) {
            process::exit(0);
        }
        report(info);
    }));
}

/// The unified diff of one changed file.
pub struct FileDiff<'a> {
    change: &'a FileChange,
    old: Vec<u8>,
    new: Vec<u8>,
}

impl<'a> FileDiff<'a> {
    /// Reads both sides of `change`.
    ///
    /// # Errors
    ///
    /// Fails if either side cannot be read or is not a blob.
    pub fn new(store: &Store<impl Platform>, change: &'a FileChange) -> Result<Self, StoreError> {
        let content = |entry: Option<TreeEntry>| -> Result<Vec<u8>, StoreError> {
            let Some(entry) = entry else {
                return Ok(Vec::new());
            };
            let blob = store.read(entry.id)?;
            let content = blob.blob_content().map_err(|source| StoreError::Decode {
                id: entry.id,
                source,
            })?;
            Ok(content.to_vec())
        };
        Ok(Self {
            change,
            old: content(change.old)?,
            new: content(change.new)?,
        })
    }

    /// Returns the old and new line ranges enclosing the edit, or `None` for
    /// unchanged or binary content. For an unambiguous insertion or deletion
    /// with at least one nonblank line, includes the digest of the inserted or
    /// deleted text.
    pub(crate) fn changed_lines(&self) -> Option<([LineRange; 2], Option<Digest>)> {
        if self.old == self.new {
            return None;
        }
        let [a, b] = [Self::text(&self.old)?, Self::text(&self.new)?];
        let lines = [a, b].map(|s| s.split_inclusive('\n'));
        let [left, right] = lines.clone();
        let prefix = left.zip(right).take_while(|(x, y)| x == y).count();
        let [left, right] = lines.clone();
        let suffix = left
            .rev()
            .zip(right.rev())
            .take_while(|(x, y)| x == y)
            .count();
        let [old, new] = lines.clone().map(Iterator::count);
        let short = old.min(new);
        let end = suffix.min(short - prefix);
        let ranges = [old, new].map(|len| (prefix..len - end).into());
        let mut transfer = None;
        if old != new && prefix + suffix == short {
            let text = if old > new { a } else { b };
            let mut selected = text
                .split_inclusive('\n')
                .skip(prefix)
                .take(old.abs_diff(new));
            let size: usize = selected.clone().map(str::len).sum();
            let start: usize = text.split_inclusive('\n').take(prefix).map(str::len).sum();
            if selected.any(|s| !s.trim().is_empty()) {
                transfer = Some(Digest::of(&text.as_bytes()[start..start + size]));
            }
        }
        Some((ranges, transfer))
    }

    /// Returns the content as text, or `None` if it is binary: not valid
    /// UTF-8, or containing a NUL byte.
    fn text(content: &[u8]) -> Option<&str> {
        str::from_utf8(content)
            .ok()
            .filter(|text| !text.contains('\0'))
    }
}

impl fmt::Display for FileDiff<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = &self.change.path;

        let label = |entry: Option<TreeEntry>, side: &str| {
            entry.map_or_else(|| "/dev/null".to_owned(), |_| format!("{side}/{path}"))
        };
        let old_label = label(self.change.old, "a");
        let new_label = label(self.change.new, "b");

        let kind = |entry: Option<TreeEntry>| entry.map(|entry| entry.kind);
        if let (Some(old), Some(new)) = (kind(self.change.old), kind(self.change.new))
            && old != new
        {
            writeln!(f, "{path}: {old} -> {new}")?;
        }
        if self.old == self.new {
            return Ok(());
        }
        let (Some(old), Some(new)) = (Self::text(&self.old), Self::text(&self.new)) else {
            return writeln!(f, "Binary file {path} differs");
        };
        write!(
            f,
            "{}",
            TextDiff::from_lines(old, new)
                .unified_diff()
                .header(&old_label, &new_label)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_utf8_without_nul() {
        assert_eq!(FileDiff::text("héllo\n".as_bytes()), Some("héllo\n"));
        assert_eq!(FileDiff::text(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(FileDiff::text(b"a\0b"), None);
    }
}
