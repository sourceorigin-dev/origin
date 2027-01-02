//! Helpers for what commands print: file diffs, and exiting quietly when
//! standard output is closed.

use std::fmt;
use std::io;
use std::panic;
use std::process;

use origin_os::Platform;
use origin_shared::TreeEntry;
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

/// The unified diff of one changed file. A side that is binary is `None`.
pub struct FileDiff<'a> {
    change: &'a FileChange,
    old: Option<String>,
    new: Option<String>,
}

impl<'a> FileDiff<'a> {
    /// Reads both sides of `change`.
    ///
    /// # Errors
    ///
    /// Fails if either side cannot be read or is not a blob.
    pub fn new(store: &Store<impl Platform>, change: &'a FileChange) -> Result<Self, StoreError> {
        Ok(Self {
            change,
            old: Self::text(store, change.old)?,
            new: Self::text(store, change.new)?,
        })
    }

    /// Returns the content of `entry` as text, or `None` if it is binary: not
    /// valid UTF-8, or containing a NUL byte. Stops reading at the first NUL.
    fn text(
        store: &Store<impl Platform>,
        entry: Option<TreeEntry>,
    ) -> Result<Option<String>, StoreError> {
        let mut content = Vec::new();
        if let Some(entry) = entry {
            let blob = store.open_blob(entry.id)?;
            let mut blob = blob.ok_or(StoreError::NotFound(entry.id))?;
            while let Some(chunk) = blob.next_chunk()? {
                if chunk.contains(&0) {
                    return Ok(None);
                }
                content.extend_from_slice(chunk);
            }
        }
        Ok(String::from_utf8(content).ok())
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
        let id = |entry: Option<TreeEntry>| entry.map(|entry| entry.id);
        if id(self.change.old) == id(self.change.new) {
            return Ok(());
        }
        let (Some(old), Some(new)) = (&self.old, &self.new) else {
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
    use std::slice;

    use origin_os::Native;
    use origin_shared::{EncodedObject, EntryKind};

    use super::*;

    #[test]
    fn text_is_utf8_without_nul() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the store is created");
        let text = |content: &[u8]| {
            let blob = EncodedObject::blob(content);
            store
                .write_all(slice::from_ref(&blob))
                .expect("the blob is written");
            let entry = TreeEntry {
                kind: EntryKind::File,
                id: blob.id(),
            };
            FileDiff::text(&store, Some(entry)).expect("the blob reads")
        };
        assert_eq!(text("héllo\n".as_bytes()).as_deref(), Some("héllo\n"));
        assert_eq!(text(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(text(b"a\0b"), None);
    }
}
