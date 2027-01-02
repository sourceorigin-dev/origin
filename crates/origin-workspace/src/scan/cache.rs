//! The stat cache: what lets a scan skip reading files that didn't change.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use origin_shared::object::{DecodeError, Reader};
use origin_shared::{EntryKind, ObjectId, TreeId};

use super::ScanError;

/// File metadata that changes whenever the content might have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// What the file is.
    pub kind: EntryKind,
    pub(super) size: u64,
    /// Modification time, in nanoseconds since the Unix epoch. Tools can set
    /// it back, so on its own it doesn't prove a file is unchanged.
    mtime: i64,
    /// Status change time, in nanoseconds since the Unix epoch. Every write
    /// moves it forward, and nothing can set it back.
    ctime: i64,
    inode: u64,
}

impl Stat {
    /// The metadata of a file, from `lstat`.
    #[must_use]
    pub fn new(metadata: &fs::Metadata) -> Self {
        let kind = if metadata.is_symlink() {
            EntryKind::Symlink
        } else if metadata.mode() & 0o111 != 0 {
            EntryKind::Executable
        } else {
            EntryKind::File
        };
        Self {
            kind,
            size: metadata.size(),
            mtime: metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec(),
            ctime: metadata.ctime() * 1_000_000_000 + metadata.ctime_nsec(),
            inode: metadata.ino(),
        }
    }

    /// Returns the metadata at `path` without following a final symlink, or
    /// `None` if nothing is there.
    ///
    /// # Errors
    ///
    /// Fails if the path cannot be inspected.
    pub fn metadata(path: &Path) -> Result<Option<fs::Metadata>, ScanError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(source) => Err(ScanError::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }
}

/// The stat cache: each file's metadata when it was last hashed, and the
/// root tree of that snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatCache {
    /// When the scan that produced the cache started, in nanoseconds since
    /// the Unix epoch.
    pub scanned_at: i64,
    /// The root tree of that scan. A later scan that finds the same files,
    /// all vouched for by the cache, reuses this tree instead of building
    /// it.
    pub root: Option<TreeId>,
    /// Each file's metadata and object id, by path. Paths are not validated
    /// when loaded, since they are only looked up.
    pub files: HashMap<String, (Stat, ObjectId)>,
}

impl StatCache {
    /// Identifies the cache's binary format.
    const MAGIC: &[u8; 4] = b"OST3";

    /// The size of an encoded file, without its path.
    const ENTRY: usize = 4 + 1 + 4 * 8 + ObjectId::LEN;

    /// How long before a scan a file must have last changed for its cache
    /// entry to be trusted, in nanoseconds. Some filesystems (FAT) record
    /// times in 2-second ticks, so a file edited again within the same tick
    /// keeps the same metadata.
    const RACY_MARGIN: i64 = 2_000_000_000;

    /// Returns the cached id of the file at `path` if its metadata still
    /// matches `stat`.
    ///
    /// A file that changed shortly before the cached scan started is never
    /// trusted: it may have changed again without its metadata changing.
    /// Such "racy" files are rehashed until they settle.
    #[must_use]
    pub fn get(&self, path: &str, stat: &Stat) -> Option<ObjectId> {
        let (cached, id) = self.files.get(path)?;
        (cached == stat && self.settled(stat)).then_some(*id)
    }

    /// Whether a file with this metadata last changed long enough before the
    /// scan for its cache entry to be trusted.
    #[must_use]
    pub fn settled(&self, stat: &Stat) -> bool {
        stat.mtime.max(stat.ctime) < self.scanned_at.saturating_sub(Self::RACY_MARGIN)
    }

    /// Loads the cache from `path`. A missing or unreadable cache loads as
    /// empty, which only means the next scan rehashes every file.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| Self::decode(&bytes).ok())
            .unwrap_or_default()
    }

    /// Saves the cache to `path` atomically, but not durably: losing it
    /// only costs rehashing. Every object it names is already durable.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be written.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let temp = path.with_extension("tmp");
        fs::write(&temp, self.encode())?;
        fs::rename(temp, path)
    }

    /// Encodes the cache as `magic scanned_at:i64 has_root:u8
    /// [root:[u8; 32]]`, then, for each file, `path_len:u32 path kind:u8
    /// size:u64 mtime:i64 ctime:i64 inode:u64 id:[u8; 32]`. Leaves out a file
    /// whose path is too long for its length, which the next scan rehashes.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + self.files.len() * 96);
        out.extend_from_slice(Self::MAGIC);
        out.extend_from_slice(&self.scanned_at.to_le_bytes());
        match self.root {
            Some(root) => {
                out.push(1);
                out.extend_from_slice(root.as_bytes());
            }
            None => out.push(0),
        }
        for (path, (stat, id)) in &self.files {
            let Ok(path_len) = u32::try_from(path.len()) else {
                continue;
            };
            out.extend_from_slice(&path_len.to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.push(stat.kind as u8);
            out.extend_from_slice(&stat.size.to_le_bytes());
            out.extend_from_slice(&stat.mtime.to_le_bytes());
            out.extend_from_slice(&stat.ctime.to_le_bytes());
            out.extend_from_slice(&stat.inode.to_le_bytes());
            out.extend_from_slice(id.as_bytes());
        }
        out
    }

    /// Decodes what [`StatCache::encode`] wrote.
    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(bytes);
        if reader.take(Self::MAGIC.len())? != Self::MAGIC {
            return Err(DecodeError::NonCanonical("stat cache header"));
        }
        let scanned_at = i64::from_le_bytes(reader.array()?);
        let root = reader.option(|reader| reader.array().map(TreeId::from_bytes))?;
        let mut files = HashMap::with_capacity(reader.remaining() / Self::ENTRY);
        while reader.remaining() > 0 {
            let path = reader.prefixed_str()?.to_owned();
            let kind = EntryKind::from_byte(reader.u8()?)?;
            if kind.is_tree() {
                return Err(DecodeError::UnknownTag {
                    field: "file kind",
                    tag: kind as u8,
                });
            }
            let stat = Stat {
                kind,
                size: reader.u64()?,
                mtime: i64::from_le_bytes(reader.array()?),
                ctime: i64::from_le_bytes(reader.array()?),
                inode: reader.u64()?,
            };
            let id = ObjectId::from_bytes(reader.array()?);
            files.insert(path, (stat, id));
        }
        Ok(Self {
            scanned_at,
            root,
            files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_round_trips() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let file = dir.path().join("file");
        fs::write(&file, "1").expect("the file is written");
        let stat = Stat::new(&fs::metadata(&file).expect("the file is inspected"));
        let id = ObjectId::from_bytes([7; ObjectId::LEN]);
        let cache = StatCache {
            scanned_at: 42,
            root: Some(TreeId::from_bytes([9; ObjectId::LEN])),
            files: [("a".to_owned(), (stat, id)), ("b/c".to_owned(), (stat, id))].into(),
        };
        let path = dir.path().join("state");
        cache.save(&path).expect("the cache is saved");
        assert_eq!(StatCache::load(&path), cache);
        assert_eq!(
            StatCache::decode(b"garbage"),
            Err(DecodeError::NonCanonical("stat cache header"))
        );
    }
}
