//! Pack files: many small objects stored together in a few large files, so a
//! store of a million statements holds a handful of files instead of a million.
//!
//! A [`Batch`](super::Batch) writes many small objects as a pack.
//! [`Store::compact`] gathers the small loose objects into a new pack, and merges
//! into it every pack smaller than twice what the new pack holds so far;
//! [`Store::compact_if_due`] does so once enough loose objects pile up, and a
//! long-running process calls it as it writes. Readers reload the manifest when
//! an object is not in the packs they loaded. The files, compaction and reading
//! are described in `docs/design.md`, under "Packs".

use std::array;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use origin_os::{DurableWrite, LockMode, LockedFile, Platform, ReadAt, StagedFile};
use origin_shared::{Digest, ObjectId};
use parking_lot::{Mutex, RwLock};

use super::{Store, StoreError};

/// The packs a store loaded last, shared by the store's clones.
#[derive(Default)]
pub(super) struct Packs {
    manifest: RwLock<Manifest>,
    /// When the manifest was last read.
    read_at: Mutex<Option<Instant>>,
}

/// A manifest and the open packs it names.
#[derive(Default)]
struct Manifest {
    /// The manifest's contents, or `None` until it's first read.
    bytes: Option<Vec<u8>>,
    packs: Vec<Arc<Pack>>,
}

impl Packs {
    /// How long a store trusts the manifest it read. After that, its next
    /// lookup in the packs reads the manifest again, so a long-running process
    /// lets go of packs that another process's compaction retired.
    const RELOAD_AFTER: Duration = Duration::from_secs(10);

    /// Returns the loaded pack holding `id`, and where in it the object is.
    pub(super) fn find(&self, id: ObjectId) -> Option<(Arc<Pack>, Location)> {
        let manifest = self.manifest.read();
        manifest
            .packs
            .iter()
            .find_map(|pack| Some((Arc::clone(pack), pack.find(id)?)))
    }

    fn loaded(&self) -> Vec<Arc<Pack>> {
        let manifest = self.manifest.read();
        manifest.packs.clone()
    }

    /// Whether the manifest is due to be read again.
    fn stale(&self) -> bool {
        let read_at = self.read_at.lock();
        read_at.is_none_or(|at| at.elapsed() >= Self::RELOAD_AFTER)
    }
}

impl fmt::Debug for Packs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.loaded()).finish()
    }
}

/// One pack and its index, open for reading.
pub(super) struct Pack {
    id: Digest,
    /// The pack file's path, for error messages.
    path: PathBuf,
    file: File,
    /// The index file's contents.
    index: Vec<u8>,
}

/// Where an object's compressed encoding is in a pack, and when this node
/// stored the object. Packing keeps that time so retention counts from the
/// first write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Location {
    offset: u64,
    pub(super) len: u32,
    /// Seconds since the Unix epoch.
    stored: u64,
}

impl Location {
    /// The length of an encoded location: a `u64` offset and a `u32` length.
    const LEN: usize = 8 + 4 + 8;

    fn encode(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.stored.to_le_bytes());
    }

    fn decode(bytes: &[u8; Self::LEN]) -> Self {
        Self {
            offset: u64::from_le_bytes(array::from_fn(|i| bytes[i])),
            len: u32::from_le_bytes(array::from_fn(|i| bytes[8 + i])),
            stored: u64::from_le_bytes(array::from_fn(|i| bytes[12 + i])),
        }
    }

    /// Returns when this node stored the object.
    pub(super) fn stored(self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.stored)
    }
}

impl Pack {
    /// How a pack file starts: its format and version.
    const MAGIC: [u8; 8] = *b"opack\0\0\x01";

    /// How an index file starts: its format and version.
    const INDEX_MAGIC: [u8; 8] = *b"oindex\0\x01";

    /// The bytes each object takes in an index: its id and its location.
    const ENTRY: usize = ObjectId::LEN + Location::LEN;

    /// The path of pack `id`'s file with `extension`, `pack` or `idx`.
    fn file_path(dir: &Path, id: Digest, extension: &str) -> PathBuf {
        dir.join(format!("{id}.{extension}"))
    }

    /// The id of a pack: the hash of `ids`, its object ids in ascending order.
    fn id_of(ids: &[u8]) -> Digest {
        Digest::of(ids)
    }

    /// Opens pack `id` in `dir` and checks its files, or returns `None` if they
    /// are gone.
    fn open(platform: &impl ReadAt, dir: &Path, id: Digest) -> Result<Option<Self>, StoreError> {
        let index_path = Self::file_path(dir, id, "idx");
        let path = Self::file_path(dir, id, "pack");
        let (index, file) = match fs::read(&index_path).and_then(|index| {
            let file = File::open(&path)?;
            Ok((index, file))
        }) {
            Ok(opened) => opened,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::io(&index_path, source)),
        };
        let pack = Self {
            id,
            path,
            file,
            index,
        };
        if !pack.index_is_valid() {
            return Err(StoreError::Malformed(index_path));
        }
        let mut magic = [0; Self::MAGIC.len()];
        platform
            .read_exact_at(&pack.file, &mut magic, 0)
            .map_err(|source| StoreError::io(&pack.path, source))?;
        if magic != Self::MAGIC {
            return Err(StoreError::Malformed(pack.path));
        }
        Ok(Some(pack))
    }

    /// Whether the index has the right header and size, ascending ids, and ids
    /// that hash to the pack's id.
    fn index_is_valid(&self) -> bool {
        let Some(tables) = self.index.strip_prefix(&Self::INDEX_MAGIC) else {
            return false;
        };
        tables.len().is_multiple_of(Self::ENTRY)
            && self.ids().is_sorted_by(|a, b| a < b)
            && Self::id_of(self.ids().as_flattened()) == self.id
    }

    /// How many objects the pack holds.
    fn len(&self) -> usize {
        (self.index.len() - Self::INDEX_MAGIC.len()) / Self::ENTRY
    }

    fn ids(&self) -> &[[u8; ObjectId::LEN]] {
        let start = Self::INDEX_MAGIC.len();
        self.index[start..start + self.len() * ObjectId::LEN]
            .as_chunks()
            .0
    }

    fn locations(&self) -> &[[u8; Location::LEN]] {
        let start = Self::INDEX_MAGIC.len() + self.len() * ObjectId::LEN;
        self.index[start..].as_chunks().0
    }

    /// Where the pack holds `id`, if it does.
    fn find(&self, id: ObjectId) -> Option<Location> {
        let index = self.ids().binary_search(id.as_bytes()).ok()?;
        Some(Location::decode(&self.locations()[index]))
    }

    /// Every object of the pack and its location, in ascending id order.
    fn entries(&self) -> impl Iterator<Item = (ObjectId, Location)> {
        self.ids()
            .iter()
            .zip(self.locations())
            .map(|(id, location)| (ObjectId::from_bytes(*id), Location::decode(location)))
    }

    /// Reads the compressed encoding at `location`.
    pub(super) fn read(
        &self,
        platform: &impl ReadAt,
        location: Location,
    ) -> Result<Vec<u8>, StoreError> {
        let mut bytes = vec![0; location.len as usize];
        platform
            .read_exact_at(&self.file, &mut bytes, location.offset)
            .map_err(|source| StoreError::io(&self.path, source))?;
        Ok(bytes)
    }

    /// The pack file's path.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Debug for Pack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pack")
            .field("id", &self.id)
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

/// A new pack being written.
#[derive(Debug)]
pub(super) struct PackWriter {
    /// The packs directory.
    dir: PathBuf,
    file: StagedFile,
    offset: u64,
    objects: Vec<(ObjectId, Location)>,
}

impl PackWriter {
    /// Starts a pack of the packs directory `dir` in `file`, which is empty.
    fn new(dir: PathBuf, mut file: StagedFile) -> Result<Self, StoreError> {
        file.write_all(&Pack::MAGIC)?;
        Ok(Self {
            dir,
            file,
            offset: Pack::MAGIC.len() as u64,
            objects: Vec::new(),
        })
    }

    /// Appends the object `id`, which the pack must not hold yet, from its
    /// compressed encoding and when this node stored it.
    pub(super) fn add(
        &mut self,
        id: ObjectId,
        compressed: &[u8],
        stored: SystemTime,
    ) -> Result<(), StoreError> {
        let len = u32::try_from(compressed.len()).map_err(|error| {
            StoreError::io(
                &self.dir,
                io::Error::new(io::ErrorKind::FileTooLarge, error),
            )
        })?;
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(compressed)?;
        let location = Location {
            offset: self.offset + 4,
            len,
            stored: stored
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs()),
        };
        self.objects.push((id, location));
        self.offset = location.offset + u64::from(len);
        Ok(())
    }

    /// Stages the pack and its index in `write`'s first layer, unless `packs`
    /// have it. Returns the pack's length and id.
    fn stage(
        mut self,
        write: &DurableWrite<'_, impl Platform>,
        packs: &[Arc<Pack>],
    ) -> Result<(usize, Digest), StoreError> {
        self.objects.sort_unstable_by_key(|&(id, _)| id);
        let len = self.objects.len();
        let mut index = Vec::with_capacity(Pack::INDEX_MAGIC.len() + len * Pack::ENTRY);
        index.extend_from_slice(&Pack::INDEX_MAGIC);
        for (id, _) in &self.objects {
            index.extend_from_slice(id.as_bytes());
        }
        let id = Pack::id_of(&index[Pack::INDEX_MAGIC.len()..]);
        for (_, location) in &self.objects {
            location.encode(&mut index);
        }
        if packs.iter().all(|pack| pack.id != id) {
            write.stage_created(0, self.file, Pack::file_path(&self.dir, id, "pack"))?;
            write.stage(Pack::file_path(&self.dir, id, "idx"), &index)?;
        }
        Ok((len, id))
    }
}

/// Where an object written to a new pack comes from.
#[derive(Clone, Copy)]
enum Source {
    /// Its loose file.
    Loose,
    /// A merged pack, by its position in the list of merged packs, and the
    /// object's location in it.
    Packed(usize, Location),
}

/// What a compaction did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compaction {
    /// How many loose objects were moved into the new pack.
    pub packed: usize,
    /// How many packs were merged into the new pack.
    pub merged: usize,
    /// How many loose objects were removed because a pack already held them. A
    /// crash, or a writer that didn't know of the pack yet, leaves such copies.
    pub duplicates: usize,
}

impl<P: Platform> Store<P> {
    /// The largest loose file compaction packs. Larger objects are mostly file
    /// contents, which merging packs would copy again and again.
    pub(super) const PACKED_MAX: u64 = 16 * 1024;

    /// How many small loose objects make a compaction due, see
    /// [`Store::compact_if_due`].
    const COMPACT_AFTER: usize = 8 * 1024;

    /// How many objects a compaction reads at once, from every core, before
    /// appending them to the pack.
    const READ_CHUNK: usize = 16 * 1024;

    /// The names of the packs directory's other files: the manifest and the
    /// compactor's lock.
    const MANIFEST: &str = "manifest";
    const LOCK: &str = "lock";

    /// The layer of a durable write that publishes a manifest, after the layer
    /// with its packs.
    pub(super) const MANIFEST_LAYER: usize = 1;

    pub(super) fn packs_dir(&self) -> PathBuf {
        self.root.join("objects/packs")
    }

    /// Returns the pack holding `id`, and where it is. Reads the manifest again
    /// if no loaded pack holds it, or if it was read too long ago.
    pub(super) fn find_packed(
        &self,
        id: ObjectId,
    ) -> Result<Option<(Arc<Pack>, Location)>, StoreError> {
        if self.packs.stale() {
            self.reload_packs()?;
        }
        if let Some(found) = self.packs.find(id) {
            return Ok(Some(found));
        }
        self.reload_packs()?;
        Ok(self.packs.find(id))
    }

    /// Returns the id of every packed object, as of the current manifest.
    pub(super) fn packed_ids(&self) -> Result<Vec<ObjectId>, StoreError> {
        self.reload_packs()?;
        Ok(self
            .packs
            .loaded()
            .iter()
            .flat_map(|pack| pack.entries().map(|(id, _)| id))
            .collect())
    }

    /// Reads the manifest and opens its packs, unless they are already loaded.
    pub(super) fn reload_packs(&self) -> Result<(), StoreError> {
        let dir = self.packs_dir();
        let path = dir.join(Self::MANIFEST);
        let mut missing_from = None;
        loop {
            *self.packs.read_at.lock() = Some(Instant::now());
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(source) => return Err(StoreError::io(&path, source)),
            };
            let current = |manifest: &Manifest| manifest.bytes.as_ref() == Some(&bytes);
            if current(&self.packs.manifest.read()) {
                return Ok(());
            }
            let mut manifest = self.packs.manifest.write();
            if current(&manifest) {
                return Ok(());
            }
            if let Some(packs) = self.open_packs(&dir, &bytes, &manifest.packs)? {
                *manifest = Manifest {
                    bytes: Some(bytes),
                    packs,
                };
                return Ok(());
            }
            // INVARIANT: a compactor retires packs only after publishing a manifest without them, so an unchanged manifest means the pack is lost.
            if missing_from.as_ref() == Some(&bytes) {
                return Err(StoreError::Malformed(path));
            }
            missing_from = Some(bytes);
        }
    }

    /// Opens the packs `manifest` names, reusing those in `open`. Returns
    /// `None` if one of them is gone.
    fn open_packs(
        &self,
        dir: &Path,
        manifest: &[u8],
        open: &[Arc<Pack>],
    ) -> Result<Option<Vec<Arc<Pack>>>, StoreError> {
        let path = || dir.join(Self::MANIFEST);
        let manifest = str::from_utf8(manifest).map_err(|error| StoreError::DecodeFile {
            path: path(),
            source: error.into(),
        })?;
        let mut packs = Vec::new();
        for line in manifest.lines() {
            let id: Digest = line.parse().map_err(|source| StoreError::MalformedId {
                path: path(),
                source,
            })?;
            let pack = match open.iter().find(|pack| pack.id == id) {
                Some(pack) => Arc::clone(pack),
                None => match Pack::open(&self.platform, dir, id)? {
                    Some(pack) => Arc::new(pack),
                    None => return Ok(None),
                },
            };
            packs.push(pack);
        }
        Ok(Some(packs))
    }

    /// Moves the small loose objects into a new pack, merging smaller packs
    /// into it as the [module documentation](self) describes. Other readers and
    /// writers, in any process, may use the store meanwhile.
    ///
    /// Returns `None` without doing anything if another compaction is running.
    ///
    /// # Errors
    ///
    /// Fails if the store's files cannot be read, written or removed, or a pack
    /// is malformed. No object is lost on failure.
    pub fn compact(&self) -> Result<Option<Compaction>, StoreError> {
        let Some(_lock) = self.lock_compactor()? else {
            return Ok(None);
        };
        self.reload_packs()?;
        self.compact_locked()
    }

    /// Compacts like [`Store::compact`] if the store holds more than
    /// `Store::COMPACT_AFTER` small loose objects. It estimates the count
    /// from one of the 256 shards, so it is cheap enough to call after every
    /// few writes.
    ///
    /// Returns `None` if no compaction is due, or another one is running.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::compact`].
    pub fn compact_if_due(&self) -> Result<Option<Compaction>, StoreError> {
        let Some(_lock) = self.lock_compactor()? else {
            return Ok(None);
        };
        self.reload_packs()?;
        let (sampled, _) = self.small_loose(&self.packs.loaded(), &[0])?;
        if sampled.len() * 256 <= Self::COMPACT_AFTER {
            return Ok(None);
        }
        self.compact_locked()
    }

    /// Takes the compactor's lock, or returns `None` if another compactor
    /// holds it.
    fn lock_compactor(&self) -> Result<Option<LockedFile>, StoreError> {
        let lock = self.packs_dir().join(Self::LOCK);
        Ok(LockedFile::try_open(
            &self.platform,
            &lock,
            LockMode::Exclusive,
        )?)
    }

    /// Does the work of [`Store::compact`]. The caller must hold the
    /// compactor's lock and have reloaded the packs.
    fn compact_locked(&self) -> Result<Option<Compaction>, StoreError> {
        let dir = self.packs_dir();
        let packs = self.packs.loaded();
        Self::remove_unlisted(&dir, &packs)?;
        let shards: Vec<u8> = (0..=u8::MAX).collect();
        let (loose, duplicates) = self.small_loose(&packs, &shards)?;
        let mut compaction = Compaction {
            duplicates,
            ..Compaction::default()
        };
        if loose.is_empty() {
            return Ok(Some(compaction));
        }

        let mut by_len = packs;
        by_len.sort_by_key(|pack| pack.len());
        let mut len = loose.len();
        let merging = by_len
            .iter()
            .take_while(|pack| {
                let merge = pack.len() < 2 * len;
                len += if merge { pack.len() } else { 0 };
                merge
            })
            .count();
        let (merged, kept) = by_len.split_at(merging);

        let mut sources: Vec<_> = loose.iter().map(|&id| (id, Source::Loose)).collect();
        for (position, pack) in merged.iter().enumerate() {
            sources.extend(
                pack.entries()
                    .map(|(id, location)| (id, Source::Packed(position, location))),
            );
        }
        sources.sort_unstable_by_key(|&(id, _)| id);
        sources.dedup_by_key(|&mut (id, _)| id);
        self.replace_packs(&dir, kept, merged, &sources)?;

        Self::on_every_core(&loose, |ids| {
            ids.iter()
                .try_for_each(|&id| Self::remove_file(&self.path(id)))
        })
        .into_iter()
        .collect::<Result<(), _>>()?;
        compaction.packed = loose.len();
        compaction.merged = merged.len();
        Ok(Some(compaction))
    }

    /// Removes `ids` from the packs: every pack that holds one is rewritten,
    /// without them, into a single new pack. Returns the bytes of compressed
    /// encodings that freed. Waits for any running compaction.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::compact`].
    pub(super) fn remove_packed(&self, ids: &HashSet<ObjectId>) -> Result<u64, StoreError> {
        let dir = self.packs_dir();
        let _lock = LockedFile::open(&self.platform, &dir.join(Self::LOCK), LockMode::Exclusive)?;
        self.reload_packs()?;
        let (rewritten, kept): (Vec<_>, Vec<_>) = self
            .packs
            .loaded()
            .into_iter()
            .partition(|pack| pack.entries().any(|(id, _)| ids.contains(&id)));
        if rewritten.is_empty() {
            return Ok(0);
        }
        let mut freed = 0;
        let mut sources = Vec::new();
        for (position, pack) in rewritten.iter().enumerate() {
            for (id, location) in pack.entries() {
                if ids.contains(&id) {
                    freed += u64::from(location.len);
                } else {
                    sources.push((id, Source::Packed(position, location)));
                }
            }
        }
        sources.sort_unstable_by_key(|&(id, _)| id);
        sources.dedup_by_key(|&mut (id, _)| id);
        self.replace_packs(&dir, &kept, &rewritten, &sources)?;
        Ok(freed)
    }

    /// Publishes a manifest naming `kept` and a new pack of `sources` sorted by
    /// id (if there are any), then removes the files of `retired`. The caller
    /// must hold the compactor's lock.
    fn replace_packs(
        &self,
        dir: &Path,
        kept: &[Arc<Pack>],
        retired: &[Arc<Pack>],
        sources: &[(ObjectId, Source)],
    ) -> Result<(), StoreError> {
        let write = self.durable_write();
        let new = if sources.is_empty() {
            None
        } else {
            let pack = self.write_pack(&write, sources, retired)?;
            Some(pack.stage(&write, kept)?)
        };
        Self::stage_manifest(&write, dir, kept, new)?;
        write.commit()?;
        self.reload_packs()?;
        for pack in retired {
            for extension in ["idx", "pack"] {
                Self::remove_file(&Pack::file_path(dir, pack.id, extension))?;
            }
        }
        Ok(())
    }

    /// Stages a manifest naming `kept` and `new`, the length and id of a pack
    /// staged in `write`, to publish once that pack is durable.
    fn stage_manifest(
        write: &DurableWrite<'_, P>,
        dir: &Path,
        kept: &[Arc<Pack>],
        new: Option<(usize, Digest)>,
    ) -> Result<(), StoreError> {
        let mut manifest: Vec<_> = kept.iter().map(|pack| (pack.len(), pack.id)).collect();
        if let Some(new) = new.filter(|new| !manifest.contains(new)) {
            manifest.push(new);
        }
        manifest.sort_by_key(|&(len, _)| std::cmp::Reverse(len));
        let manifest: String = manifest.iter().map(|(_, id)| id.to_hex() + "\n").collect();
        write.stage_in(Self::MANIFEST_LAYER, dir.join(Self::MANIFEST), |file| {
            Ok(file.write_all(manifest.as_bytes())?)
        })
    }

    /// Stages `pack` and a manifest that adds it in `write`, in its layers up to
    /// `Store::MANIFEST_LAYER`. Waits for any running compaction. Keep the lock
    /// returned until `write` commits.
    pub(super) fn stage_pack(
        &self,
        write: &DurableWrite<'_, P>,
        pack: PackWriter,
    ) -> Result<LockedFile, StoreError> {
        let dir = self.packs_dir();
        let lock = LockedFile::open(&self.platform, &dir.join(Self::LOCK), LockMode::Exclusive)?;
        self.reload_packs()?;
        let packs = self.packs.loaded();
        let new = pack.stage(write, &packs)?;
        Self::stage_manifest(write, &dir, &packs, Some(new))?;
        Ok(lock)
    }

    /// Starts a pack in a temporary file of `write`. The file isn't in the packs
    /// directory, where a compaction could remove it.
    pub(super) fn create_pack(
        &self,
        write: &DurableWrite<'_, P>,
    ) -> Result<PackWriter, StoreError> {
        PackWriter::new(self.packs_dir(), write.create(&self.loose().join("00"))?)
    }

    /// Writes `sources` to a new pack in a temporary file of `write`.
    fn write_pack(
        &self,
        write: &DurableWrite<'_, P>,
        sources: &[(ObjectId, Source)],
        merged: &[Arc<Pack>],
    ) -> Result<PackWriter, StoreError> {
        let mut pack = self.create_pack(write)?;
        for chunk in sources.chunks(Self::READ_CHUNK) {
            let read = Self::on_every_core(chunk, |sources| {
                sources
                    .iter()
                    .map(|&(id, source)| Ok((id, self.read_source(id, source, merged)?)))
                    .collect::<Result<Vec<_>, StoreError>>()
            });
            for read in read {
                for (id, (bytes, stored)) in read? {
                    pack.add(id, &bytes, stored)?;
                }
            }
        }
        Ok(pack)
    }

    /// Reads the compressed encoding of `id` from `source`. Returns it with when
    /// this node stored it.
    fn read_source(
        &self,
        id: ObjectId,
        source: Source,
        merged: &[Arc<Pack>],
    ) -> Result<(Vec<u8>, SystemTime), StoreError> {
        match source {
            Source::Loose => {
                let path = self.path(id);
                let io_error = |source| StoreError::io(&path, source);
                let mut file = File::open(&path).map_err(io_error)?;
                let modified = file.metadata().and_then(|metadata| metadata.modified());
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).map_err(io_error)?;
                Ok((bytes, modified.map_err(io_error)?))
            }
            Source::Packed(pack, location) => Ok((
                merged[pack].read(&self.platform, location)?,
                location.stored(),
            )),
        }
    }

    /// Removes the files in the packs directory that belong to none of `packs`:
    /// leftovers of compactions that crashed. The caller must hold the
    /// compactor's lock.
    fn remove_unlisted(dir: &Path, packs: &[Arc<Pack>]) -> Result<(), StoreError> {
        let mut keep = vec![Self::MANIFEST.to_owned(), Self::LOCK.to_owned()];
        for pack in packs {
            keep.extend(["idx", "pack"].map(|extension| format!("{}.{extension}", pack.id)));
        }
        for entry in fs::read_dir(dir).map_err(|source| StoreError::io(dir, source))? {
            let entry = entry.map_err(|source| StoreError::io(dir, source))?;
            if !keep.iter().any(|name| entry.file_name() == name.as_str()) {
                Self::remove_file(&entry.path())?;
            }
        }
        Ok(())
    }

    /// Returns the small loose objects in `shards` that no pack of `packs`
    /// holds. Removes the loose copies of packed objects, and also returns how
    /// many it removed.
    fn small_loose(
        &self,
        packs: &[Arc<Pack>],
        shards: &[u8],
    ) -> Result<(Vec<ObjectId>, usize), StoreError> {
        let found = Self::on_every_core(shards, |shards| {
            let mut small = Vec::new();
            let mut duplicates = 0;
            for shard in shards {
                let dir = self.loose().join(format!("{shard:02x}"));
                let io_error = |source| StoreError::io(&dir, source);
                for entry in fs::read_dir(&dir).map_err(io_error)? {
                    let entry = entry.map_err(io_error)?;
                    let Some(Ok(id)) = entry
                        .file_name()
                        .to_str()
                        .map(|name| format!("{shard:02x}{name}").parse::<ObjectId>())
                    else {
                        continue;
                    };
                    if packs.iter().any(|pack| pack.find(id).is_some()) {
                        Self::remove_file(&entry.path())?;
                        duplicates += 1;
                    } else if entry.metadata().map_err(io_error)?.len() <= Self::PACKED_MAX {
                        small.push(id);
                    }
                }
            }
            Ok::<_, StoreError>((small, duplicates))
        });
        found
            .into_iter()
            .try_fold((Vec::new(), 0), |(mut small, duplicates), found| {
                let (more, more_duplicates) = found?;
                small.extend(more);
                Ok((small, duplicates + more_duplicates))
            })
    }

    /// Removes a file, unless it's already gone.
    fn remove_file(path: &Path) -> Result<(), StoreError> {
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(StoreError::io(path, error))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
