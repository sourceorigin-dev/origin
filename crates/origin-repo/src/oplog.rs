//! The op log: the ordered list of everything this node applied. It is local,
//! never synced, and shared by every workspace of the repository, so each
//! entry names its workspace and command. An entry records records written, a
//! target advancing, a landing left waiting in a queue, or a working copy
//! moving. Its sequence number, one more than the entry before it, never
//! changes and is the cursor of the [event stream](crate::events). The entries
//! one command run appends form an operation, numbered by its first entry:
//! `origin op log` shows operations, `origin undo` takes them back.
//!
//! ```text
//! .origin/oplog/
//!   generation                 a random id, made with the log
//!   lock                       held exclusively while appending
//!   writers/<n>                held by each writer while it writes
//!   <first sequence number>    segments of entries, 16 hex digits each
//! ```
//!
//! Segments of frames hold the entries, and readers stop at
//! the first one still being written ([`OpLog::settled`]): `docs/design.md`.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::{fmt, iter};

use origin_os::{DurableWrite, LockMode, LockedFile, Platform};
use origin_shared::landing::Proposal;
use origin_shared::object::{DecodeError, Reader};
use origin_shared::{AcceptanceId, ChangeId, ObjectId, RevisionId, TargetName};

use crate::frames::{Frames, Tail, Writer};
use crate::index;
use crate::store::{Store, StoreError};

/// Who a store writes for: a command, and the workspace it runs in, if
/// any. Op log entries record both.
#[derive(Clone, Debug, Default)]
pub struct Actor {
    workspace: Option<PathBuf>,
    command: String,
    /// The operation: the sequence number of its first entry, once one is
    /// appended. Clones share it.
    op: Arc<OnceLock<u64>>,
}

impl Actor {
    /// Starts a new operation running `command`, such as `land 3fa2`, outside
    /// any workspace.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            ..Self::default()
        }
    }

    /// Returns the same operation, running in the workspace at `root`.
    #[must_use]
    pub fn in_workspace(&self, root: &Path) -> Self {
        Self {
            workspace: Some(root.to_owned()),
            ..self.clone()
        }
    }

    /// The root of the workspace, if any.
    #[must_use]
    pub fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }
}

/// Appends the op log entries of one write. While it holds its lock file,
/// readers stop before its entries, as the module docs describe. Dropping
/// it ends the write.
#[derive(Debug, Default)]
pub(crate) struct LogWriter(Option<Held>);

/// The lock file a writer holds once it has appended an entry.
#[derive(Debug)]
struct Held {
    path: PathBuf,
    /// The sequence number of the writer's first entry, which names the lock
    /// file.
    first: u64,
    _lock: LockedFile,
    /// The segments it appended to, which its write syncs.
    segments: Vec<PathBuf>,
    /// Whether the write committed and synced those segments.
    synced: bool,
}

impl Drop for Held {
    /// Removes the lock file once the entries are synced. Otherwise leaves it,
    /// so readers sync them as they do for a writer that crashed.
    fn drop(&mut self) {
        if self.synced {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The state of a writer, read from its lock file.
enum WriterState {
    /// Its write is in progress: the file is locked.
    Writing,
    /// It is done: the file is gone.
    Done,
    /// It crashed: the file is left, unlocked.
    Crashed,
}

/// Entries hidden by damage in a segment, as the module docs describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the op log segment {segment:016x} is damaged: {lost} entries after #{after} are lost")]
pub struct Damage {
    /// The segment's first sequence number.
    pub segment: u64,
    /// The last entry before the damage.
    pub after: u64,
    /// How many entries the damage hid. If no entry follows it, the most it
    /// could hold.
    pub lost: u64,
}

/// Entries read from the op log, oldest first.
#[derive(Debug, Default)]
pub struct Read {
    /// The entries.
    pub entries: Vec<Entry>,
    /// The damage the read went past, if any.
    pub damage: Option<Damage>,
}

/// An entry of the op log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its sequence number: one more than the previous entry's.
    pub seq: u64,
    /// The operation it belongs to: the sequence number of the operation's
    /// first entry.
    pub op: u64,
    /// Its writer: the sequence number of the writer's first entry.
    pub writer: u64,
    /// The root of the workspace it came from, if any.
    pub workspace: Option<PathBuf>,
    /// The command that appended it, such as `land 3fa2`.
    pub command: String,
    /// What happened.
    pub effect: Effect,
}

/// What an entry records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Records were written: revisions, statements and acceptances, with what
    /// the index keeps of them.
    Wrote(Vec<index::Entry>),
    /// A landing was left waiting in a queue, for evidence or a conflict fix.
    Waiting {
        /// The target it lands on.
        onto: TargetName,
        /// What lands.
        proposal: Proposal,
    },
    /// The working copy of the entry's workspace moved.
    Moved(Move),
    /// A target's head moved to a new acceptance.
    Advanced {
        /// The target.
        target: TargetName,
        /// The acceptance's position on the target.
        seq: u64,
        /// The acceptance.
        acceptance: AcceptanceId,
    },
}

/// A working copy's move from one revision to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    /// The revision it was, or `None` for a new workspace.
    pub from: Option<RevisionId>,
    /// The revision it became.
    pub to: RevisionId,
    /// What moved it.
    pub why: Why,
}

/// What moved a working copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A command recorded the working copy's draft as a new revision.
    Draft,
    /// A command, such as `new` or `edit`.
    Command,
    /// `origin undo`, taking back the operation with this number.
    Undo(u64),
}

impl Why {
    /// Parses what [`Why`]'s `Display` writes.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "draft" => Self::Draft,
            "command" => Self::Command,
            _ => Self::Undo(text.strip_prefix("undo ")?.parse().ok()?),
        })
    }
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Draft => f.write_str("draft"),
            Self::Command => f.write_str("command"),
            Self::Undo(op) => write!(f, "undo {op}"),
        }
    }
}

impl Entry {
    const WROTE: u8 = 1;
    const WAITING: u8 = 2;
    const MOVED: u8 = 3;
    const ADVANCED: u8 = 4;

    /// Encodes the entry's frame: its sequence number, operation, writer,
    /// workspace and command, then a tag and the effect's fields.
    fn encode(&self) -> Vec<u8> {
        Frames::frame(|out| {
            out.u64(self.seq);
            out.u64(self.op);
            out.u64(self.writer);
            match &self.workspace {
                None => out.u8(0),
                Some(root) => {
                    out.u8(1);
                    out.prefixed(root.as_os_str().as_bytes());
                }
            }
            out.prefixed(self.command.as_bytes());
            self.effect.write(out);
        })
    }

    fn decode(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let seq = reader.u64()?;
        let op = reader.u64()?;
        let writer = reader.u64()?;
        let workspace =
            reader.option(|reader| Ok(PathBuf::from(OsStr::from_bytes(reader.prefixed()?))))?;
        let command = reader.prefixed_str()?.to_owned();
        let effect = Effect::read(&mut reader)?;
        reader.finish()?;
        Ok(Self {
            seq,
            op,
            writer,
            workspace,
            command,
            effect,
        })
    }
}

impl Effect {
    fn write(&self, out: &mut Writer) {
        match self {
            Self::Wrote(records) => {
                out.u8(Entry::WROTE);
                out.len(records.len());
                for record in records {
                    record.write(out);
                }
            }
            Self::Waiting { onto, proposal } => {
                out.u8(Entry::WAITING);
                out.prefixed(onto.as_str().as_bytes());
                match proposal {
                    Proposal::Change(change) => {
                        out.u8(0);
                        out.bytes(change.as_bytes());
                    }
                    Proposal::Target(target) => {
                        out.u8(1);
                        out.prefixed(target.as_str().as_bytes());
                    }
                }
            }
            Self::Moved(moved) => {
                out.u8(Entry::MOVED);
                out.option(moved.from.as_ref().map(RevisionId::as_bytes));
                out.bytes(moved.to.as_bytes());
                match moved.why {
                    Why::Draft => out.u8(0),
                    Why::Command => out.u8(1),
                    Why::Undo(op) => {
                        out.u8(2);
                        out.u64(op);
                    }
                }
            }
            Self::Advanced {
                target,
                seq,
                acceptance,
            } => {
                out.u8(Entry::ADVANCED);
                out.prefixed(target.as_str().as_bytes());
                out.u64(*seq);
                out.bytes(acceptance.as_bytes());
            }
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let target = |reader: &mut Reader<'_>| -> Result<TargetName, DecodeError> {
            Ok(TargetName::new(reader.prefixed_str()?.to_owned())?)
        };
        let revision = |bytes| RevisionId::from(ObjectId::from_bytes(bytes));
        let unknown = |field, tag| Err(DecodeError::UnknownTag { field, tag });
        Ok(match reader.u8()? {
            Entry::WROTE => {
                let count = reader.read_len()?;
                let records = iter::repeat_with(|| index::Entry::read(reader))
                    .take(count)
                    .collect::<Result<_, _>>()?;
                Self::Wrote(records)
            }
            Entry::WAITING => Self::Waiting {
                onto: target(reader)?,
                proposal: match reader.u8()? {
                    0 => Proposal::Change(ChangeId::from_bytes(reader.array()?)),
                    1 => Proposal::Target(target(reader)?),
                    tag => return unknown("proposal", tag),
                },
            },
            Entry::MOVED => Self::Moved(Move {
                from: reader.option(Reader::array)?.map(revision),
                to: revision(reader.array()?),
                why: match reader.u8()? {
                    0 => Why::Draft,
                    1 => Why::Command,
                    2 => Why::Undo(reader.u64()?),
                    tag => return unknown("move reason", tag),
                },
            }),
            Entry::ADVANCED => Self::Advanced {
                target: target(reader)?,
                seq: reader.u64()?,
                acceptance: AcceptanceId::from(ObjectId::from_bytes(reader.array()?)),
            },
            tag => return unknown("op log effect", tag),
        })
    }
}

/// The op log of a store.
#[derive(Debug)]
pub struct OpLog<'a, P> {
    store: &'a Store<P>,
}

impl<'a, P: Platform> OpLog<'a, P> {
    /// The format of a segment, and its version.
    const FRAMES: Frames = Frames::new(b"origin oplog 1\n");

    /// The size at which a segment is full: the next entry starts a new one.
    const SEGMENT_BYTES: u64 = if cfg!(test) { 1024 } else { 256 << 10 };

    /// The most segments kept while no writer still writing needs older ones:
    /// 16 MiB of entries, about 100,000.
    const SEGMENTS: usize = if cfg!(test) { 4 } else { 64 };

    /// The size of the smallest frame an entry makes: sequence number,
    /// operation and writer, no workspace, an empty command, and a tag with an
    /// empty list.
    const SMALLEST_FRAME: u64 = (Frames::FRAMING + 8 + 8 + 8 + 1 + 4 + 1 + 4) as u64;

    /// The lock held while appending.
    const APPENDING: &str = "lock";

    /// The directory of the writers' lock files.
    const WRITERS: &str = "writers";

    /// The op log of `store`.
    pub fn new(store: &'a Store<P>) -> Self {
        Self { store }
    }

    fn dir(&self) -> PathBuf {
        self.store.root().join("oplog")
    }

    fn segment(&self, first: u64) -> PathBuf {
        self.dir().join(format!("{first:016x}"))
    }

    /// Creates the log's directories and first segment, durably, so the first
    /// entry costs no more than later ones. Repositories made before the op
    /// log existed get them with their first entry.
    pub(crate) fn init(&self) -> Result<(), StoreError> {
        let writers = self.dir().join(Self::WRITERS);
        fs::create_dir_all(&writers).map_err(|source| StoreError::io(&writers, source))?;
        self.start_segment(1, &[])?;
        self.generation()?;
        Ok(())
    }

    /// The file holding the log's generation.
    const GENERATION: &str = "generation";

    /// Returns the log's generation: a random id made with the log, which it
    /// makes if the log has none. A log made later, such as when a repository
    /// is restored from a copy of its records, has a different one. The
    /// cursors of one log mean nothing in another.
    ///
    /// # Errors
    ///
    /// Fails if the generation cannot be read, or made and written.
    pub fn generation(&self) -> Result<String, StoreError> {
        let path = self.dir().join(Self::GENERATION);
        let read = |path: &Path| match fs::read_to_string(path) {
            Ok(generation) => Ok(Some(generation.trim_end().to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(StoreError::io(path, source)),
        };
        if let Some(generation) = read(&path)? {
            return Ok(generation);
        }
        self.create_dir()?;
        let generation = getrandom::u64().map_err(StoreError::Random)?;
        let write = self.store.durable_write();
        write.stage(&path, format!("{generation:016x}\n").as_bytes())?;
        write.commit()?;
        Ok(read(&path)?.unwrap_or_default())
    }

    /// Creates the log's directory, durably, if it's missing.
    fn create_dir(&self) -> Result<(), StoreError> {
        let dir = self.dir();
        if !dir.is_dir() {
            fs::create_dir_all(&dir).map_err(|source| StoreError::io(&dir, source))?;
            self.store.sync_dir(self.store.root())?;
        }
        Ok(())
    }

    /// Opens and locks the lock file `name` in the log's directory, creating
    /// the directory, durably, if it is missing.
    fn lock(&self, name: &str, mode: LockMode) -> Result<LockedFile, StoreError> {
        self.create_dir()?;
        let dir = self.dir();
        Ok(LockedFile::open(
            &self.store.platform,
            &dir.join(name),
            mode,
        )?)
    }

    /// The first sequence number of each segment, oldest first.
    fn segments(&self) -> Result<Vec<u64>, StoreError> {
        let mut segments = Self::numbered(&self.dir(), |name| {
            Some(name)
                .filter(|name| name.len() == 16)
                .and_then(|name| u64::from_str_radix(name, 16).ok())
        })?;
        segments.sort_unstable();
        Ok(segments)
    }

    /// The numbers `parse` reads from the names of the files in `dir`, in no
    /// particular order, skipping the names it returns `None` for. A missing
    /// `dir` has none. Fails if `dir` cannot be read.
    fn numbered(dir: &Path, parse: impl Fn(&str) -> Option<u64>) -> Result<Vec<u64>, StoreError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(StoreError::io(dir, source)),
        };
        let mut numbers = Vec::new();
        for entry in entries {
            let name = entry
                .map_err(|source| StoreError::io(dir, source))?
                .file_name();
            numbers.extend(name.to_str().and_then(&parse));
        }
        Ok(numbers)
    }

    /// Reads the entries of the segment starting at `first`, or returns `None`
    /// if retention deleted it. Returns at least the entries after `after`.
    /// When those are at the end of the segment, as usual, only they are read,
    /// backwards from the end. Reads past damage from both ends, as the module
    /// docs describe.
    fn read_segment(&self, first: u64, after: u64) -> Result<Option<Read>, StoreError> {
        let path = self.segment(first);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::io(&path, source)),
        };
        if let Some(entries) =
            Self::FRAMES.parse_back(&bytes, Entry::decode, |entry| entry.seq > after)
        {
            return Ok(Some(Read {
                entries,
                damage: None,
            }));
        }
        let (frames, tail) = Self::FRAMES.parse(&bytes, Entry::decode);
        let end = frames
            .last()
            .map_or(Self::FRAMES.header().len() as u64, |(offset, entry)| {
                offset + entry.encode().len() as u64
            });
        let mut entries: Vec<Entry> = frames.into_iter().map(|(_, entry)| entry).collect();
        if tail != Tail::Damaged {
            return Ok(Some(Read {
                entries,
                damage: None,
            }));
        }
        let before = entries.last().map_or(first - 1, |entry| entry.seq);
        let after_damage: Vec<Entry> = Self::FRAMES
            .parse_tail(&bytes, Entry::decode)
            .into_iter()
            .filter(|entry| entry.seq > before)
            .collect();
        let lost = match after_damage.first() {
            Some(next) => next.seq - before - 1,
            None => (bytes.len() as u64).saturating_sub(end) / Self::SMALLEST_FRAME,
        };
        entries.extend(after_damage);
        let damage = Damage {
            segment: first,
            after: before,
            lost,
        };
        if self.segments()?.last() == Some(&first) {
            self.rotate(first)?;
        }
        Ok(Some(Read {
            entries,
            damage: Some(damage),
        }))
    }

    /// Starts a new segment after the damaged one starting at `first`, if it
    /// is still the last, so appends continue past the damage.
    fn rotate(&self, first: u64) -> Result<(), StoreError> {
        let _lock = self.lock(Self::APPENDING, LockMode::Exclusive)?;
        let segments = self.segments()?;
        if segments.last() != Some(&first) {
            return Ok(());
        }
        let (next, open) = self.tail(first)?;
        if open.is_some() {
            self.start_segment(next, &segments)?;
        }
        Ok(())
    }

    /// The sequence number of the latest entry, or 0 if there's none.
    ///
    /// # Errors
    ///
    /// Fails if the log cannot be read.
    pub fn last_seq(&self) -> Result<u64, StoreError> {
        let Some(&first) = self.segments()?.last() else {
            return Ok(0);
        };
        let path = self.segment(first);
        let peeked = match File::open(&path).and_then(|file| Self::FRAMES.peek_last(&file)) {
            Ok(peeked) => peeked,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => return Err(StoreError::io(&path, source)),
        };
        let last = match peeked {
            Some(Some(payload)) => Reader::new(&payload).u64().ok(),
            Some(None) => Some(first - 1),
            None => None,
        };
        if let Some(last) = last {
            return Ok(last);
        }
        Ok(self
            .read_segment(first, 0)?
            .and_then(|read| read.entries.last().map(|entry| entry.seq))
            .unwrap_or(first - 1))
    }

    /// Returns the entries after the sequence number `after`, oldest first,
    /// and any damage it read past, which is also logged as a warning.
    ///
    /// # Errors
    ///
    /// Fails with [`StoreError::Expired`] if the log no longer keeps the entry
    /// after `after`, or if it cannot be read.
    pub fn after(&self, after: u64) -> Result<Read, StoreError> {
        if self.last_seq()? <= after {
            return Ok(Read::default());
        }
        let segments = self.segments()?;
        let expired = |oldest| StoreError::Expired { after, oldest };
        if let Some(&oldest) = segments.first()
            && oldest > after + 1
        {
            return Err(expired(oldest));
        }
        let start = segments.partition_point(|&first| first <= after + 1);
        let mut read = Read::default();
        for &first in &segments[start.saturating_sub(1)..] {
            let segment = self
                .read_segment(first, after)?
                .ok_or_else(|| expired(first))?;
            read.entries.extend(
                segment
                    .entries
                    .into_iter()
                    .filter(|entry| entry.seq > after),
            );
            if let Some(damage) = segment.damage.filter(|damage| damage.after >= after) {
                tracing::warn!("{damage}");
                read.damage = Some(damage);
            }
        }
        Ok(read)
    }

    /// Returns the sequence number up to which every entry is settled: its
    /// writer is done, or crashed and its entries were synced. A settled entry
    /// is durable, and its write is as published as it will ever be. Readers
    /// never read past it.
    ///
    /// # Errors
    ///
    /// Fails if the log or a writer's lock file cannot be read, or a crashed
    /// writer's entries cannot be synced.
    pub fn settled(&self) -> Result<u64, StoreError> {
        // INVARIANT: the last sequence is read first: a writer's lock file exists, locked, before its first entry does.
        let last = self.last_seq()?;
        Ok(self.settle_writers(last)?.map_or(last, |first| first - 1))
    }

    /// Returns the entries after [`OpLog::settled`], oldest first.
    ///
    /// # Errors
    ///
    /// Fails like [`OpLog::settled`], or if the log cannot be read. Never fails
    /// with [`StoreError::Expired`].
    pub fn unsettled(&self) -> Result<Vec<Entry>, StoreError> {
        loop {
            match self.after(self.settled()?) {
                Err(StoreError::Expired { .. }) => {}
                read => return Ok(read?.entries),
            }
        }
    }

    /// Syncs the entries of the crashed writers whose first entry is at most
    /// `last` and removes their lock files, then returns the first entry of the
    /// oldest writer still writing among them, or `None` if none is. Fails if a
    /// writer's lock file cannot be read or a crashed writer's entries cannot be
    /// synced.
    fn settle_writers(&self, last: u64) -> Result<Option<u64>, StoreError> {
        let writers = Self::numbered(&self.dir().join(Self::WRITERS), |name| name.parse().ok())?;
        let mut oldest = None;
        for first in writers.into_iter().filter(|&first| first <= last) {
            match self.writer_state(first)? {
                WriterState::Writing => {
                    oldest = Some(oldest.map_or(first, |oldest: u64| oldest.min(first)));
                }
                WriterState::Done => {}
                WriterState::Crashed => self.sync_crashed(first)?,
            }
        }
        Ok(oldest)
    }

    /// Reads the state of the writer whose first entry is `first`.
    fn writer_state(&self, first: u64) -> Result<WriterState, StoreError> {
        let path = self.writer_path(first);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(WriterState::Done),
            Err(source) => return Err(StoreError::io(&path, source)),
        };
        let free = self
            .store
            .platform
            .try_lock(&file, LockMode::Exclusive)
            .map_err(|source| StoreError::io(&path, source))?;
        Ok(if free {
            WriterState::Crashed
        } else {
            WriterState::Writing
        })
    }

    /// Syncs the segments that may hold entries of the crashed writer whose
    /// first entry is `first`, then removes its lock file. Skips the segments
    /// already deleted.
    fn sync_crashed(&self, first: u64) -> Result<(), StoreError> {
        let segments = self.segments()?;
        let holding = segments
            .partition_point(|&start| start <= first)
            .saturating_sub(1);
        for &start in &segments[holding..] {
            let path = self.segment(start);
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => return Err(StoreError::io(&path, source)),
            };
            self.store
                .platform
                .sync_file(&file)
                .map_err(|source| StoreError::io(&path, source))?;
        }
        let path = self.writer_path(first);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(StoreError::io(&path, error))
            }
            _ => Ok(()),
        }
    }

    fn writer_path(&self, first: u64) -> PathBuf {
        self.dir().join(Self::WRITERS).join(first.to_string())
    }

    /// Returns every entry the log keeps, newest first, reading one segment at
    /// a time.
    ///
    /// # Errors
    ///
    /// Fails if the segments cannot be listed. An item fails if its segment
    /// cannot be read.
    pub fn newest_first(
        &self,
    ) -> Result<impl Iterator<Item = Result<Entry, StoreError>> + '_, StoreError> {
        let segments = self.segments()?;
        Ok(segments
            .into_iter()
            .rev()
            .flat_map(|first| match self.read_segment(first, 0) {
                Ok(read) => read
                    .map_or_else(Vec::new, |read| read.entries)
                    .into_iter()
                    .rev()
                    .map(Ok)
                    .collect(),
                Err(error) => vec![Err(error)],
            }))
    }

    /// Appends an entry for `effect` as the store's actor, on behalf of
    /// `writer`, without syncing it. Returns its sequence number.
    fn append(&self, writer: &mut LogWriter, effect: &Effect) -> Result<u64, StoreError> {
        let _lock = self.lock(Self::APPENDING, LockMode::Exclusive)?;
        let segments = self.segments()?;
        let (seq, open) = match segments.last() {
            None => (1, None),
            Some(&first) => self.tail(first)?,
        };
        let segment = match open {
            Some(segment) => segment,
            None => self.start_segment(seq, &segments)?,
        };
        let held = match &mut writer.0 {
            Some(held) => held,
            None => writer.0.insert(self.hold(seq)?),
        };
        let actor = &self.store.actor;
        let entry = Entry {
            seq,
            op: actor.op.get().copied().unwrap_or(seq),
            writer: held.first,
            workspace: actor.workspace.clone(),
            command: actor.command.clone(),
            effect: effect.clone(),
        };
        Self::FRAMES
            .append(&self.store.platform, &segment.file, &entry.encode())
            .map_err(|source| StoreError::io(&segment.path, source))?;
        if !held.segments.contains(&segment.path) {
            held.segments.push(segment.path);
        }
        actor.op.get_or_init(|| seq);
        Ok(seq)
    }

    /// Appends an entry for `effect`, returning it with its writer. The write
    /// stays in progress until the writer is dropped, which then counts as a
    /// crash.
    #[cfg(test)]
    pub(crate) fn append_in_progress(
        &self,
        effect: &Effect,
    ) -> Result<(u64, LogWriter), StoreError> {
        let mut writer = LogWriter::default();
        let seq = self.append(&mut writer, effect)?;
        Ok((seq, writer))
    }

    /// Damages `part` of the frame of the entry `seq`, as a bad disk would.
    #[cfg(test)]
    pub(crate) fn damage(&self, seq: u64, part: FramePart) {
        let segments = self.segments().expect("`segments()` succeeds");
        let first = segments[segments.partition_point(|&first| first <= seq) - 1];
        let path = self.segment(first);
        let mut bytes = fs::read(&path).expect("`fs::read(&path)` succeeds");
        let (frames, _) = Self::FRAMES.parse(&bytes, Entry::decode);
        let (offset, entry) = frames
            .iter()
            .find(|(_, entry)| entry.seq == seq)
            .expect("`find(|(_, entry)| entry.seq == seq)` yields a value");
        let offset = usize::try_from(*offset).expect("`usize::try_from(*offset)` succeeds");
        match part {
            FramePart::Check => bytes[offset + entry.encode().len() - 6] ^= 1,
            FramePart::Length => bytes[offset..offset + 3].fill(0xff),
        }
        fs::write(&path, &bytes).expect("`fs::write(&path, &bytes)` succeeds");
    }

    /// Creates and locks the lock file of a writer whose first entry, `first`,
    /// is about to be appended. The file may already exist, left unlocked by a
    /// writer that crashed before appending.
    fn hold(&self, first: u64) -> Result<Held, StoreError> {
        let path = self.writer_path(first);
        let dir = self.dir().join(Self::WRITERS);
        fs::create_dir_all(&dir).map_err(|source| StoreError::io(&dir, source))?;
        let lock = LockedFile::open(&self.store.platform, &path, LockMode::Exclusive)?;
        Ok(Held {
            path,
            first,
            _lock: lock,
            segments: Vec::new(),
            synced: false,
        })
    }

    /// Opens the last segment, which starts at `first`, for appending. Returns
    /// the next sequence number, and the segment, or `None` if it is full or
    /// damaged and the next entry must start a new one.
    fn tail(&self, first: u64) -> Result<(u64, Option<Segment>), StoreError> {
        let path = self.segment(first);
        let io_error = |source| StoreError::io(&path, source);
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io_error)?;
        let last = match Self::FRAMES.last(&self.store.platform, &file) {
            Ok(Some(payload)) => {
                Reader::new(&payload)
                    .u64()
                    .map_err(|source| StoreError::DecodeFile {
                        path: path.clone(),
                        source,
                    })?
            }
            Ok(None) => first - 1,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                let bytes = fs::read(&path).map_err(io_error)?;
                let (entries, _) = Self::FRAMES.parse(&bytes, Entry::decode);
                let (end, last) = entries.last().map_or(
                    (Self::FRAMES.header().len() as u64, first - 1),
                    |(offset, entry)| (offset + entry.encode().len() as u64, entry.seq),
                );
                let hidden = (bytes.len() as u64).saturating_sub(end) / Self::SMALLEST_FRAME;
                return Ok(((last + hidden + 1).max(first + 1), None));
            }
            Err(source) => return Err(io_error(source)),
        };
        let full = file.metadata().map_err(io_error)?.len() >= Self::SEGMENT_BYTES;
        Ok((last + 1, (!full).then_some(Segment { path, file })))
    }

    /// Creates the segment starting at `first`, holding only its header,
    /// durably and whole; a crash leaves only a temporary file, which is swept.
    /// Past the cap, syncs the entries of crashed writers and removes their lock
    /// files, then deletes the oldest of `segments`, keeping every segment from
    /// the one holding the first entry of the oldest writer still writing. Fails
    /// if the segment already exists or cannot be written, or if a writer's lock
    /// file cannot be read or a crashed writer's entries cannot be synced.
    fn start_segment(&self, first: u64, segments: &[u64]) -> Result<Segment, StoreError> {
        let path = self.segment(first);
        let io_error = |source| StoreError::io(&path, source);
        if path.symlink_metadata().is_ok() {
            return Err(io_error(io::ErrorKind::AlreadyExists.into()));
        }
        let write = self.store.durable_write();
        write
            .stage(&path, Self::FRAMES.header())
            .and_then(|()| write.commit())
            .map_err(StoreError::from)?;
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io_error)?;
        let mut excess = (segments.len() + 1).saturating_sub(Self::SEGMENTS);
        if excess > 0
            && let Some(oldest) = self.settle_writers(first - 1)?
        {
            let holding = segments.partition_point(|&start| start <= oldest);
            excess = excess.min(holding.saturating_sub(1));
        }
        for &old in &segments[..excess] {
            let _ = fs::remove_file(self.segment(old));
        }
        Ok(Segment { path, file })
    }
}

/// A part of a frame that [`OpLog::damage`] damages.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum FramePart {
    Check,
    /// Its leading length, which then runs past the end of the segment.
    Length,
}

/// A segment open for appending.
struct Segment {
    path: PathBuf,
    file: File,
}

impl<P: Platform> Store<P> {
    /// The op log of the store.
    #[must_use]
    pub fn oplog(&self) -> OpLog<'_, P> {
        OpLog::new(self)
    }

    /// Commits `write` and logs `effects` as entries synced with it, in the same
    /// batch sync. Returns the last entry's sequence number, or 0 without
    /// effects. Readers stop before the entries until the write is published. If
    /// it never is, they still read the entries.
    ///
    /// # Errors
    ///
    /// Fails if an entry cannot be appended or the write committed.
    pub fn commit_logged(
        &self,
        write: DurableWrite<'_, P>,
        effects: &[Effect],
    ) -> Result<u64, StoreError> {
        let mut writer = LogWriter::default();
        let mut seq = 0;
        for effect in effects {
            seq = self.oplog().append(&mut writer, effect)?;
        }
        if let Some(held) = &writer.0 {
            for segment in &held.segments {
                write.sync_with(segment);
            }
        }
        write.commit()?;
        if let Some(held) = &mut writer.0 {
            held.synced = true;
        }
        Ok(seq)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::slice;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use origin_os::Native;
    use origin_shared::{RecordId, StatementId};

    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Native::default())
            .with_actor(Actor::new("test").in_workspace(dir.path()));
        store.init().expect("`init()` succeeds");
        (dir, store)
    }

    /// Logs `effect` with an empty write, returning its sequence number.
    fn log(store: &Store, effect: &Effect) -> u64 {
        store
            .commit_logged(store.durable_write(), slice::from_ref(effect))
            .expect("`commit_logged()` succeeds")
    }

    fn wrote(seed: u8) -> Effect {
        Effect::Wrote(vec![index::Entry::Statement {
            id: StatementId::from(ObjectId::from_bytes([seed; 32])),
            subject: RecordId::Statement(ObjectId::from_bytes([seed; 32]).into()),
            supersedes: None,
            group: None,
        }])
    }

    #[test]
    fn entries_round_trip() {
        let revision = |seed| RevisionId::from(ObjectId::from_bytes([seed; 32]));
        let effects = [
            wrote(1),
            Effect::Waiting {
                onto: TargetName::MAIN,
                proposal: Proposal::Change(ChangeId::from_bytes([3; 16])),
            },
            Effect::Waiting {
                onto: TargetName::new("release/v3").expect("`TargetName::new()` succeeds"),
                proposal: Proposal::Target(TargetName::MAIN),
            },
            Effect::Moved(Move {
                from: None,
                to: revision(4),
                why: Why::Command,
            }),
            Effect::Moved(Move {
                from: Some(revision(4)),
                to: revision(5),
                why: Why::Undo(7),
            }),
            Effect::Advanced {
                target: TargetName::MAIN,
                seq: 3,
                acceptance: AcceptanceId::from(ObjectId::from_bytes([6; 32])),
            },
        ];
        for (seq, effect) in (1..).zip(effects) {
            let entry = Entry {
                seq,
                op: 1,
                writer: 1,
                workspace: (seq % 2 == 0).then(|| PathBuf::from("/work/ws")),
                command: "land 3fa2".to_owned(),
                effect,
            };
            let frame = entry.encode();
            let payload = &frame[4..frame.len() - Frames::FRAMING + 4];
            assert_eq!(Entry::decode(payload), Ok(entry));
        }
        for why in [Why::Draft, Why::Command, Why::Undo(12)] {
            assert_eq!(Why::parse(&why.to_string()), Some(why));
        }
    }

    #[test]
    fn sequence_numbers_continue_across_segments_and_retention() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        assert_eq!(oplog.last_seq().expect("`last_seq()` succeeds"), 0);
        assert_eq!(oplog.after(0).expect("`after(0)` succeeds").entries, []);
        let seqs: Vec<u64> = (0..200).map(|i| log(&store, &wrote(i))).collect();
        assert_eq!(seqs, (1..=200).collect::<Vec<_>>());
        assert_eq!(oplog.last_seq().expect("`last_seq()` succeeds"), 200);

        let segments = oplog.segments().expect("`segments()` succeeds");
        assert_eq!(
            segments.len(),
            OpLog::<Native>::SEGMENTS,
            "the oldest were deleted"
        );
        let oldest = segments[0];
        assert!(matches!(
            oplog.after(0),
            Err(StoreError::Expired { after: 0, oldest: o }) if o == oldest
        ));
        let kept = oplog
            .after(oldest - 1)
            .expect("`after(oldest - 1)` succeeds")
            .entries;
        assert_eq!(kept.first().expect("`first()` yields a value").seq, oldest);
        assert!(kept.windows(2).all(|pair| pair[1].seq == pair[0].seq + 1));
        let tail = oplog.after(197).expect("`after(197)` succeeds").entries;
        assert_eq!(
            tail.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [198, 199, 200]
        );
        assert_eq!(tail[0].effect, wrote(197));

        let newest: Vec<_> = oplog
            .newest_first()
            .expect("`newest_first()` succeeds")
            .map(|entry| entry.expect("every entry reads"))
            .collect();
        assert_eq!(newest.len(), kept.len());
        assert_eq!(newest[0].seq, 200);
        assert!(newest.iter().all(|entry| entry.op == 1), "one operation");
        assert_eq!(newest[0].command, "test");
    }

    #[test]
    fn partial_appends_are_cut_and_damage_never_reuses_numbers() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        log(&store, &wrote(1));
        let segment = oplog.segment(1);
        let mut file = OpenOptions::new()
            .append(true)
            .open(&segment)
            .expect("`open(&segment)` succeeds");
        let frame = Entry {
            seq: 2,
            op: 2,
            writer: 2,
            workspace: None,
            command: String::new(),
            effect: wrote(2),
        }
        .encode();
        file.write_all(&frame[..frame.len() / 2])
            .expect("`write_all(&frame[..frame.len() / 2])` succeeds");
        assert_eq!(
            oplog.last_seq().expect("`last_seq()` succeeds"),
            1,
            "readers skip it"
        );
        assert_eq!(log(&store, &wrote(3)), 2, "the next append cuts it off");
        assert_eq!(
            oplog.after(0).expect("`after(0)` succeeds").entries.len(),
            2
        );

        let mut bytes = fs::read(&segment).expect("`fs::read(&segment)` succeeds");
        let len = bytes.len();
        bytes[len - 6] ^= 1;
        fs::write(&segment, &bytes).expect("`fs::write(&segment, &bytes)` succeeds");
        assert_eq!(
            oplog.last_seq().expect("`last_seq()` succeeds"),
            1,
            "readers stop at it"
        );
        let next = log(&store, &wrote(4));
        assert!(next > 2, "{next} reuses a hidden number");
        assert_eq!(
            oplog.segments().expect("`segments()` succeeds"),
            [1, next],
            "in a new segment"
        );
        assert_eq!(
            oplog
                .after(next - 1)
                .expect("`after(next - 1)` succeeds")
                .entries[0]
                .effect,
            wrote(4)
        );
    }

    #[test]
    fn damage_in_the_middle_is_read_past_counted_and_rotated() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        for i in 1..=4 {
            log(&store, &wrote(i));
        }
        oplog.damage(2, FramePart::Check);

        let read = oplog.after(0).expect("`after(0)` succeeds");
        let seqs: Vec<_> = read.entries.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [1, 3, 4], "the entries after it are read");
        assert_eq!(
            read.damage,
            Some(Damage {
                segment: 1,
                after: 1,
                lost: 1
            })
        );
        assert_eq!(
            oplog.segments().expect("`segments()` succeeds"),
            [1, 5],
            "appends continue past it"
        );
        assert_eq!(log(&store, &wrote(5)), 5);
        assert_eq!(
            oplog.after(3).expect("`after(3)` succeeds").damage,
            None,
            "only readers crossing it"
        );
    }

    #[test]
    fn damaged_lengths_are_damage_rather_than_partial_appends() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        for i in 1..=4 {
            log(&store, &wrote(i));
        }
        oplog.damage(2, FramePart::Length);
        let read = oplog.after(0).expect("`after(0)` succeeds");
        let seqs: Vec<_> = read.entries.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [1, 3, 4], "the entries after it are read");
        assert_eq!(read.damage.map(|damage| damage.lost), Some(1));
        assert_eq!(
            oplog.segments().expect("`segments()` succeeds"),
            [1, 5],
            "appends continue past it"
        );

        assert_eq!(log(&store, &wrote(5)), 5);
        assert_eq!(log(&store, &wrote(6)), 6);
        oplog.damage(6, FramePart::Length);
        let segment = fs::read(oplog.segment(5)).expect("`fs::read(oplog.segment(5))` succeeds");
        let next = log(&store, &wrote(7));
        assert!(next > 6, "{next} reuses a number");
        assert_eq!(
            fs::read(oplog.segment(5)).expect("`fs::read(oplog.segment(5))` succeeds"),
            segment,
            "kept"
        );
        assert_eq!(
            oplog.segments().expect("`segments()` succeeds"),
            [1, 5, next],
            "in a new segment"
        );
    }

    #[test]
    fn readers_wait_for_writers_and_sync_past_crashed_ones() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        log(&store, &wrote(1));
        let (seq, writing) = oplog
            .append_in_progress(&wrote(2))
            .expect("`append_in_progress(&wrote(2))` succeeds");
        log(&store, &wrote(3));
        assert_eq!(oplog.last_seq().expect("`last_seq()` succeeds"), 3);
        assert_eq!(
            oplog.settled().expect("`settled()` succeeds"),
            seq - 1,
            "readers wait for it"
        );

        drop(writing);
        let left = oplog.writer_path(seq);
        assert!(left.exists());
        assert_eq!(
            oplog.settled().expect("`settled()` succeeds"),
            3,
            "nothing waits for it"
        );
        assert!(
            !left.exists(),
            "its entries are synced, and its file removed"
        );
        assert_eq!(
            fs::read_dir(oplog.dir().join(OpLog::<Native>::WRITERS))
                .expect("`fs::read_dir()` succeeds")
                .count(),
            0,
            "done writers leave nothing behind"
        );
    }

    #[test]
    fn retention_keeps_the_segments_of_writers_still_writing() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        let (seq, writing) = oplog
            .append_in_progress(&wrote(0))
            .expect("`append_in_progress(&wrote(0))` succeeds");
        for i in 1..100 {
            log(&store, &wrote(i));
        }
        let settled = oplog.settled().expect("`settled()` succeeds");
        assert_eq!(settled, seq - 1);
        let read = oplog.after(settled).expect("`after(settled)` succeeds");
        assert_eq!(read.entries[0].seq, seq, "readers still find its entries");

        drop(writing);
        for i in 0..20 {
            log(&store, &wrote(i));
        }
        assert_eq!(
            oplog.segments().expect("`segments()` succeeds").len(),
            OpLog::<Native>::SEGMENTS,
            "once it crashed, retention syncs past it"
        );
    }

    #[test]
    fn readers_never_find_a_segment_without_its_header() {
        let (_dir, store) = store();
        let header = OpLog::<Native>::FRAMES.header().len() as u64;
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let oplog = store.oplog();
                        while !done.load(Ordering::Relaxed) {
                            let Some(&newest) =
                                oplog.segments().expect("`segments()` succeeds").last()
                            else {
                                continue;
                            };
                            if let Ok(found) = fs::metadata(oplog.segment(newest)) {
                                assert!(found.len() >= header, "{} bytes", found.len());
                            }
                            match oplog.after(
                                oplog
                                    .last_seq()
                                    .expect("`last_seq()` succeeds")
                                    .saturating_sub(1),
                            ) {
                                Ok(read) => assert!(read.damage.is_none()),
                                Err(StoreError::Expired { .. }) => {}
                                Err(error) => panic!("{error}"),
                            }
                        }
                    })
                })
                .collect();
            for _ in 0..400 {
                log(&store, &wrote(1));
            }
            done.store(true, Ordering::Relaxed);
            for reader in readers {
                reader.join().expect("`join()` succeeds");
            }
        });
    }

    /// A segment cut inside its header, which no append does, is read past,
    /// and appends continue after it.
    #[test]
    fn segments_shorter_than_their_header_are_damage() {
        let (_dir, store) = store();
        let oplog = store.oplog();
        fs::write(oplog.segment(1), &OpLog::<Native>::FRAMES.header()[..2])
            .expect("`fs::write()` succeeds");
        assert_eq!(log(&store, &wrote(1)), 2, "in a new segment");
        let read = oplog.after(0).expect("`after(0)` succeeds");
        let seqs: Vec<_> = read.entries.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [2]);
        assert_eq!(
            read.damage,
            Some(Damage {
                segment: 1,
                after: 0,
                lost: 0
            })
        );
    }
}
