//! A repository's storage on disk, under its `.origin` directory. This module
//! stores content-addressed objects; [`targets`] stores target
//! chains, and [`queue`](crate::queue) pending landings.
//!
//! Objects are zstd-compressed loose files, written in batches through a
//! [`DurableWrite`]: once [`Batch::commit`] returns they survive a crash, so
//! records that refer to them can be published. [`Store::compact`] moves small
//! loose objects into [`packs`]; reads look in the loose objects first. Committing
//! a batch also appends its records to the op log, which the
//! [`index`](crate::index) catches up from. See "Loose objects" in
//! `docs/design.md`; [`Store::gc`] removes the temporary files crashed writers leave.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::mem;
use std::num::NonZero;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use origin_os::{DurableWrite, LockMode, LockedFile, Native, Platform, WritableError};
use origin_shared::access::PathAccess;
use origin_shared::object::{DecodeError, IdMismatch, ObjectKind};
use origin_shared::{
    AttachmentId, EncodedObject, Head, ObjectId, ParseIdError, TargetName, TypedId,
};
use parking_lot::Mutex;

use crate::index::Entry;
use crate::oplog::{Actor, Effect};
use crate::targets;

pub use blobs::BlobReader;
pub use packs::Compaction;
use packs::{PackWriter, Packs};
pub use transfer::Outgoing;

mod blobs;
pub mod packs;
mod transfer;

/// The storage of one repository.
#[derive(Clone, Debug)]
pub struct Store<P = Native> {
    root: PathBuf,
    pub(crate) clock: fn() -> origin_shared::Timestamp,
    /// The platform used for file operations.
    pub platform: P,
    packs: Arc<Packs>,
    /// The actor that the op log records as the writer.
    pub(crate) actor: Actor,
    readable: Option<Arc<PathAccess>>,
    /// Objects read like stored ones (see [`Store::draft`]).
    drafts: Arc<HashMap<ObjectId, Drafted>>,
}

/// An object's compressed encoding.
enum Compressed {
    /// A loose object's file, not yet read, and its length.
    Loose { file: File, len: u64 },
    /// The bytes of a packed object.
    Packed(Vec<u8>),
}

impl Compressed {
    fn read(self) -> io::Result<Vec<u8>> {
        match self {
            Self::Loose { mut file, len } => {
                let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            }
            Self::Packed(bytes) => Ok(bytes),
        }
    }
}

/// An object that is read like a stored one, but isn't stored.
#[derive(Clone, Debug)]
pub enum Drafted {
    /// An object in memory.
    Object(EncodedObject),
    /// A blob with the content of this file, which isn't read before the blob is.
    File(PathBuf),
}

impl Drafted {
    /// Returns each of `objects` with its id, to add to [`Store::draft`].
    pub fn objects(
        objects: impl IntoIterator<Item = EncodedObject>,
    ) -> impl Iterator<Item = (ObjectId, Self)> {
        let objects = objects.into_iter();
        objects.map(|object| (object.id(), Self::Object(object)))
    }
}

impl<P: Platform> Store<P> {
    const LAYOUT: &[u8] = b"1\n";

    /// The zstd compression level. It is low because higher levels shrink
    /// source code little and slow down every snapshot.
    const COMPRESSION_LEVEL: i32 = 1;

    /// How old a temporary file must be before [`Store::remove_stale_temps`]
    /// removes it. Writes finish with their own files long before that.
    const STALE_TEMP: Duration = Duration::from_hours(1);

    /// Opens the store in `root`, the `.origin` directory, on `platform`, for
    /// reading.
    pub fn new(root: impl Into<PathBuf>, platform: P) -> Self {
        Self {
            root: root.into(),
            clock: origin_shared::Timestamp::now,
            platform,
            packs: Arc::default(),
            actor: Actor::default(),
            readable: None,
            drafts: Arc::default(),
        }
    }

    /// Reads the record clock for this repository.
    pub fn now(&self) -> origin_shared::Timestamp {
        (self.clock)()
    }

    /// Returns the store, writing as `actor` from now on.
    #[must_use]
    pub fn with_actor(self, actor: Actor) -> Self {
        Self { actor, ..self }
    }

    /// Returns the store for a repository whose remote withholds the content of
    /// the paths `readable` doesn't allow. Their trees keep the entries, but the
    /// store lacks the objects they point to. Tree operations never read them:
    /// diffs skip them, merges compare them by id, and walks leave them out (see
    /// [`crate::tree`]).
    #[must_use]
    pub fn with_withheld(self, readable: PathAccess) -> Self {
        Self {
            readable: (!readable.reads_all()).then(|| Arc::new(readable)),
            ..self
        }
    }

    /// Adds `objects` to the store's drafts, which it reads like stored objects
    /// but never writes. Nothing written may refer to a draft.
    pub fn draft(&mut self, objects: impl IntoIterator<Item = (ObjectId, Drafted)>) {
        Arc::make_mut(&mut self.drafts).extend(objects);
    }

    /// The paths this repository may read from its remote's snapshots, or
    /// `None` if it can read everything (see [`Store::with_withheld`]).
    #[must_use]
    pub fn read_access(&self) -> Option<&PathAccess> {
        self.readable.as_deref()
    }

    /// The actor that the op log records as the writer.
    #[must_use]
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// Opens the storage in `root` for writing, refusing a network file
    /// system.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::open`], or if the file system is remote or cannot be
    /// inspected.
    pub fn open_writable(root: impl Into<PathBuf>, platform: P) -> Result<Self, StoreError> {
        let store = Self::open(root, platform)?;
        store.platform.check_writable(&store.root)?;
        Ok(store)
    }

    /// Opens the storage in `root` for reading, checking its layout.
    ///
    /// # Errors
    ///
    /// Fails if the layout marker is missing, unsupported or cannot be read.
    pub fn open(root: impl Into<PathBuf>, platform: P) -> Result<Self, StoreError> {
        let store = Self::new(root, platform);
        let path = store.root.join("layout");
        match fs::read(&path) {
            Ok(bytes) if bytes == Self::LAYOUT => {}
            Ok(bytes) => {
                return Err(StoreError::Layout(
                    String::from_utf8_lossy(&bytes).into_owned(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::Unversioned(path));
            }
            Err(source) => return Err(StoreError::io(&path, source)),
        }
        Ok(store)
    }

    /// Collects garbage: compacts the store, unless another compaction is
    /// running, then removes the temporary files crashed writes left behind.
    /// Returns what the compaction did, or `None` if it was skipped.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::compact`] and [`Store::remove_stale_temps`].
    pub fn gc(&self) -> Result<Option<Compaction>, StoreError> {
        let compaction = self.compact()?;
        self.remove_stale_temps()?;
        Ok(compaction)
    }

    /// Removes the temporary files crashed writes left behind, those older than
    /// an hour. It walks every loose object, so only garbage collection should
    /// call it. It skips the packs directory, which the compactor cleans itself.
    ///
    /// # Errors
    ///
    /// Fails if the store's files cannot be listed or a stale one removed.
    pub fn remove_stale_temps(&self) -> Result<(), StoreError> {
        self.remove_stale_temps_in(&self.root)
    }

    fn remove_stale_temps_in(&self, dir: &Path) -> Result<(), StoreError> {
        let io_error = |source| StoreError::io(dir, source);
        for entry in fs::read_dir(dir).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            if DurableWrite::<P>::is_temporary(&entry.file_name()) {
                let path = entry.path();
                match Self::remove_if_stale(&path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    result => result.map_err(|source| StoreError::io(&path, source))?,
                }
            } else if entry.file_type().map_err(io_error)?.is_dir()
                && entry.path() != self.packs_dir()
            {
                self.remove_stale_temps_in(&entry.path())?;
            }
        }
        Ok(())
    }

    fn remove_if_stale(path: &Path) -> io::Result<()> {
        let modified = fs::symlink_metadata(path)?.modified()?;
        if modified.elapsed().is_ok_and(|age| age > Self::STALE_TEMP) {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    /// Creates the directories of an empty store, with its empty index and op
    /// log, durably. Also creates every object shard up front, so batches never
    /// have to create and sync a new directory.
    ///
    /// # Errors
    ///
    /// Fails if the store would be on a network file system, or if a directory
    /// cannot be created or synced.
    pub fn init(&self) -> Result<(), StoreError> {
        fs::create_dir_all(&self.root).map_err(|source| StoreError::io(&self.root, source))?;
        self.platform.check_writable(&self.root)?;
        if fs::read_dir(&self.root)
            .map_err(|source| StoreError::io(&self.root, source))?
            .next()
            .is_some()
        {
            return Err(StoreError::NotEmpty(self.root.clone()));
        }
        let loose = self.loose();
        for shard in 0..=u8::MAX {
            let shard = loose.join(format!("{shard:02x}"));
            fs::create_dir_all(&shard).map_err(|source| StoreError::io(&shard, source))?;
        }
        for dir in [self.packs_dir(), self.targets_dir()] {
            fs::create_dir_all(&dir).map_err(|source| StoreError::io(&dir, source))?;
        }
        self.oplog().init()?;
        let objects = self.root.join("objects");
        let parent = DurableWrite::<P>::parent(&self.root);
        for dir in [&loose, &objects, &self.root, parent] {
            self.sync_dir(dir)?;
        }
        self.write_index(&[], &[], 0)?;
        let write = self.durable_write();
        write.stage(self.root.join("layout"), Self::LAYOUT)?;
        Ok(write.commit()?)
    }

    /// The directory holding the store: a repository's `.origin`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Makes directory changes durable.
    ///
    /// # Errors
    ///
    /// Fails if the platform cannot sync `dir`.
    pub fn sync_dir(&self, dir: &Path) -> Result<(), StoreError> {
        self.platform
            .sync_dir(dir)
            .map_err(|source| StoreError::io(dir, source))
    }

    fn loose(&self) -> PathBuf {
        self.root.join("objects/loose")
    }

    pub(crate) fn targets_dir(&self) -> PathBuf {
        self.root.join("targets")
    }

    pub(crate) fn index_dir(&self) -> PathBuf {
        self.root.join("index")
    }

    pub(crate) fn queue_dir(&self) -> PathBuf {
        self.root.join("queue")
    }

    pub(crate) fn path(&self, id: ObjectId) -> PathBuf {
        let hex = id.to_hex();
        let mut path = self.loose();
        path.push(&hex[..2]);
        path.push(&hex[2..]);
        path
    }

    /// Starts a batch of durable writes.
    pub fn batch(&self) -> Batch<'_, P> {
        Batch {
            store: self,
            write: self.durable_write(),
            entries: Mutex::default(),
            manifest_read: Mutex::default(),
            small: Mutex::default(),
        }
    }

    /// Starts a durable write of any files in the store.
    pub fn durable_write(&self) -> DurableWrite<'_, P> {
        DurableWrite::new(&self.platform)
    }

    /// Writes `objects` in one batch, staging them from every core, and returns
    /// how many were new.
    ///
    /// # Errors
    ///
    /// Fails if an object cannot be written. Objects written before the failure
    /// may not be durable.
    pub fn write_all(&self, objects: &[EncodedObject]) -> Result<usize, StoreError> {
        self.write_layers(&[objects])
    }

    /// Writes `layers` like [`Store::write_all`], in one batch that publishes
    /// each layer only once the layers before it are durable. So a crash or a
    /// failed write never leaves an object without the objects of earlier
    /// layers.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::write_all`]. Only the objects of the failed layer and
    /// of the layers before it may have been written.
    pub fn write_layers(
        &self,
        layers: &[impl AsRef<[EncodedObject]>],
    ) -> Result<usize, StoreError> {
        let batch = self.batch();
        let mut written = 0;
        for (layer, objects) in layers.iter().enumerate() {
            written += batch.stage_in(layer, objects.as_ref())?;
        }
        batch.commit()?;
        Ok(written)
    }

    /// Splits `items` into one chunk per core, maps each chunk on its own
    /// thread, and returns the results in chunk order.
    pub fn on_every_core<T: Sync, R: Send>(items: &[T], map: impl Fn(&[T]) -> R + Sync) -> Vec<R> {
        if items.len() <= 1 {
            return vec![map(items)];
        }
        let threads = thread::available_parallelism()
            .map_or(1, NonZero::get)
            .min(items.len());
        thread::scope(|scope| {
            items
                .chunks(items.len().div_ceil(threads))
                .map(|chunk| scope.spawn(|| map(chunk)))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|panic| panic::resume_unwind(panic))
                })
                .collect()
        })
    }

    /// The id of every object in the store, loose or packed, in no
    /// particular order.
    ///
    /// # Errors
    ///
    /// Fails if the store's directories cannot be listed or its packs
    /// loaded.
    pub fn ids(&self) -> Result<Vec<ObjectId>, StoreError> {
        let loose = self.loose();
        let list = |dir: &Path| {
            fs::read_dir(dir)
                .and_then(Iterator::collect::<io::Result<Vec<_>>>)
                .map_err(|source| StoreError::io(dir, source))
        };
        let mut ids = Vec::new();
        for shard in list(&loose)? {
            let prefix = shard.file_name();
            for object in list(&shard.path())? {
                let mut hex = prefix.clone();
                hex.push(object.file_name());
                ids.extend(hex.to_str().and_then(|hex| hex.parse::<ObjectId>().ok()));
            }
        }
        // INVARIANT: packed ids are read after the loose ones: a compaction publishes its pack before removing loose files.
        ids.extend(self.packed_ids()?);
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    /// Whether the store has the object, or a draft of it.
    ///
    /// # Errors
    ///
    /// Fails if the packs cannot be loaded.
    pub fn contains(&self, id: ObjectId) -> Result<bool, StoreError> {
        Ok(self.drafts.contains_key(&id)
            || self.path(id).exists()
            || self.find_packed(id)?.is_some())
    }

    /// Returns those of `ids` that the store has, in order.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::contains`].
    pub fn present<I: Into<ObjectId> + Copy>(
        &self,
        ids: impl IntoIterator<Item = I>,
    ) -> Result<Vec<I>, StoreError> {
        let mut present = Vec::new();
        for id in ids {
            if self.contains(id.into())? {
                present.push(id);
            }
        }
        Ok(present)
    }

    /// Returns when this node stored the object: when its loose file was
    /// written. Packing keeps that time.
    ///
    /// # Errors
    ///
    /// Fails if the store doesn't have the object or its file cannot be
    /// inspected.
    pub fn stored_at(&self, id: ObjectId) -> Result<SystemTime, StoreError> {
        let path = self.path(id);
        match fs::metadata(&path).and_then(|metadata| metadata.modified()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (_, location) = self.find_packed(id)?.ok_or(StoreError::NotFound(id))?;
                Ok(location.stored())
            }
            result => result.map_err(|source| StoreError::io(&path, source)),
        }
    }

    /// The lock file that keeps garbage collection and writers apart.
    const COLLECTION_LOCK: &str = "objects/collection";

    /// Takes a shared lock that stops garbage collection from deleting objects
    /// while it is held. Any number of writers can hold it at once. A writer
    /// that may skip writing an object because it is already stored must hold
    /// it until the records referring to that object are written.
    ///
    /// # Errors
    ///
    /// Fails if the lock file cannot be opened.
    pub fn hold_objects(&self) -> Result<LockedFile, StoreError> {
        let path = self.root.join(Self::COLLECTION_LOCK);
        Ok(LockedFile::open(&self.platform, &path, LockMode::Shared)?)
    }

    /// The lock file that makes checking a change's heads and publishing the
    /// revisions that move them a single step.
    const PUSH_LOCK: &str = "push";

    /// Takes the push lock: waits for any revisions being published, and blocks
    /// others while held. Every write of revisions takes it. A push checks the
    /// heads it expects while holding it (see
    /// [`OriginService::push`](crate::service::OriginService::push)), and so
    /// does the landing queue, checking that the head it rebases is still the
    /// change's only one.
    ///
    /// # Errors
    ///
    /// Fails if the lock file cannot be opened.
    pub fn lock_pushes(&self) -> Result<LockedFile, StoreError> {
        let path = self.root.join(Self::PUSH_LOCK);
        Ok(LockedFile::open(
            &self.platform,
            &path,
            LockMode::Exclusive,
        )?)
    }

    /// Takes the exclusive lock for garbage collection: waits for the writers
    /// holding [`Store::hold_objects`], and blocks new ones while held. Garbage
    /// collection holds it while it finds unreferenced objects and deletes
    /// them.
    ///
    /// # Errors
    ///
    /// Fails if the lock file cannot be opened.
    pub fn lock_for_collection(&self) -> Result<LockedFile, StoreError> {
        let path = self.root.join(Self::COLLECTION_LOCK);
        Ok(LockedFile::open(
            &self.platform,
            &path,
            LockMode::Exclusive,
        )?)
    }

    /// Deletes objects durably, loose and packed, and returns how many bytes
    /// that freed. Only garbage collection calls it, for objects nothing refers
    /// to, while holding [`Store::lock_for_collection`].
    ///
    /// # Errors
    ///
    /// Fails if an object cannot be removed, its directory synced, or its pack
    /// rewritten.
    pub fn remove(&self, ids: &[ObjectId]) -> Result<u64, StoreError> {
        let mut freed = self.remove_packed(&ids.iter().copied().collect())?;
        let mut dirs = BTreeSet::new();
        for &id in ids {
            let path = self.path(id);
            let removed = fs::symlink_metadata(&path).and_then(|metadata| {
                fs::remove_file(&path)?;
                Ok(metadata.len())
            });
            match removed {
                Ok(len) => freed += len,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => return Err(StoreError::io(&path, source)),
            }
            let mut shard = path;
            shard.pop();
            dirs.insert(shard);
        }
        for dir in dirs {
            self.sync_dir(&dir)?;
        }
        Ok(freed)
    }

    /// Reads an object, or `None` if the store does not have it.
    ///
    /// # Errors
    ///
    /// Fails if the object cannot be read or is corrupt.
    pub fn try_read(&self, id: ObjectId) -> Result<Option<EncodedObject>, StoreError> {
        match self.drafts.get(&id) {
            Some(Drafted::Object(object)) => return Ok(Some(object.clone())),
            Some(Drafted::File(path)) => {
                let blob = File::open(path)
                    .and_then(|file| {
                        let size = usize::try_from(file.metadata()?.len()).unwrap_or(0);
                        EncodedObject::read_blob(file, size)
                    })
                    .map_err(|source| StoreError::io(path, source))?;
                return if blob.id() == id {
                    Ok(Some(blob))
                } else {
                    Err(StoreError::Edited(path.clone()))
                };
            }
            None => {}
        }
        let Some((compressed, path)) = self.open_compressed(id)? else {
            return Ok(None);
        };
        let compressed = compressed
            .read()
            .map_err(|source| StoreError::io(&path, source))?;
        Self::decode(id, &compressed, path).map(Some)
    }

    /// Returns the kind of a stored object, or `None` if the store does not have
    /// it or it is of no known kind. Drafts aren't stored. Reads only the start of
    /// the object, so it doesn't check the object against its id.
    ///
    /// # Errors
    ///
    /// Fails if the object cannot be read or is not valid zstd.
    pub fn kind(&self, id: ObjectId) -> Result<Option<ObjectKind>, StoreError> {
        let Some((compressed, path)) = self.open_compressed(id)? else {
            return Ok(None);
        };
        let mut kind = [0];
        let read = match compressed {
            Compressed::Loose { file, .. } => {
                zstd::Decoder::new(file).and_then(|mut start| start.read_exact(&mut kind))
            }
            Compressed::Packed(bytes) => zstd::Decoder::with_buffer(&bytes[..])
                .and_then(|mut start| start.read_exact(&mut kind)),
        };
        read.map_err(|source| StoreError::Decompress { id, path, source })?;
        Ok(ObjectKind::from_byte(kind[0]).ok())
    }

    /// Returns an object's compressed encoding and the file it is in, or `None`
    /// if the store doesn't have it.
    fn open_compressed(&self, id: ObjectId) -> Result<Option<(Compressed, PathBuf)>, StoreError> {
        let path = self.path(id);
        match File::open(&path).and_then(|file| Ok((file.metadata()?.len(), file))) {
            Ok((len, file)) => Ok(Some((Compressed::Loose { file, len }, path))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some((pack, location)) = self.find_packed(id)? else {
                    return Ok(None);
                };
                let compressed = pack.read(&self.platform, location)?;
                Ok(Some((
                    Compressed::Packed(compressed),
                    pack.path().to_owned(),
                )))
            }
            Err(source) => Err(StoreError::io(&path, source)),
        }
    }

    /// Decompresses the object `id`, read from `path`, and checks it against its
    /// id.
    fn decode(id: ObjectId, compressed: &[u8], path: PathBuf) -> Result<EncodedObject, StoreError> {
        let bytes = EncodedObject::decompress(compressed)
            .map_err(|source| StoreError::Decompress { id, path, source })?;
        Ok(EncodedObject::verify(id, bytes)?)
    }

    /// Reads a blob's content, or `None` if the store does not have it.
    ///
    /// # Errors
    ///
    /// Fails if the object cannot be read, is corrupt, or isn't a blob.
    pub fn try_blob(&self, id: ObjectId) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(object) = self.try_read(id)? else {
            return Ok(None);
        };
        let content = object
            .blob_content()
            .map_err(|source| StoreError::Decode { id, source })?;
        Ok(Some(content.to_vec()))
    }

    /// Reads an attachment's content, or returns `None` if the store doesn't
    /// have it.
    ///
    /// # Errors
    ///
    /// Fails if the object cannot be read, is corrupt, or isn't an attachment
    /// (such as a blob whose id a record names as its attachment).
    pub fn try_attachment(&self, id: AttachmentId) -> Result<Option<Vec<u8>>, StoreError> {
        let id = id.into();
        let Some(object) = self.try_read(id)? else {
            return Ok(None);
        };
        let content = object
            .attachment_content()
            .map_err(|source| StoreError::Decode { id, source })?;
        Ok(Some(content.to_vec()))
    }

    /// Reads an object the store must have.
    ///
    /// # Errors
    ///
    /// Fails if the object is missing, cannot be read, or is corrupt.
    pub fn read(&self, id: ObjectId) -> Result<EncodedObject, StoreError> {
        self.try_read(id)?.ok_or(StoreError::NotFound(id))
    }

    /// Reads objects that the store must have, in order, using every core.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::read`].
    pub fn read_all(&self, ids: &[ObjectId]) -> Result<Vec<EncodedObject>, StoreError> {
        let chunks = Self::on_every_core(ids, |chunk| {
            chunk
                .iter()
                .map(|&id| self.read(id))
                .collect::<Result<Vec<_>, _>>()
        });
        let mut objects = Vec::with_capacity(ids.len());
        for chunk in chunks {
            objects.extend(chunk?);
        }
        Ok(objects)
    }

    /// Reads the objects `ids` names, in order, and passes each to `each` until
    /// it returns `false`. Objects are read a chunk at a time, using every core.
    /// Chunks grow while their objects are small and shrink while they are
    /// large, and stay around a few MiB however large the objects are.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::read`] when `each` reaches an object that cannot be
    /// read, or when `each` fails.
    pub fn read_each<E: From<StoreError>>(
        &self,
        ids: &[ObjectId],
        mut each: impl FnMut(EncodedObject) -> Result<bool, E>,
    ) -> Result<(), E> {
        /// The number of bytes a chunk aims for.
        const TARGET: usize = 8 << 20;
        let mut size = 16;
        let mut rest = ids;
        while !rest.is_empty() {
            let chunk = &rest[..size.min(rest.len())];
            let read = AtomicUsize::new(0);
            let parts = Self::on_every_core(chunk, |part| {
                let mut objects = Vec::new();
                for &id in part {
                    if !objects.is_empty() && read.load(Ordering::Relaxed) >= TARGET {
                        break;
                    }
                    let object = self.read(id);
                    let failed = object.is_err();
                    if let Ok(object) = &object {
                        read.fetch_add(object.bytes().len(), Ordering::Relaxed);
                    }
                    objects.push(object);
                    if failed {
                        break;
                    }
                }
                (objects.len() == part.len(), objects)
            });
            let mut handed = 0;
            for (whole, objects) in parts {
                for object in objects {
                    handed += 1;
                    if !each(object?)? {
                        return Ok(());
                    }
                }
                if !whole {
                    break;
                }
            }
            rest = &rest[handed..];
            let bytes = read.into_inner();
            if handed < chunk.len() || bytes > TARGET * 2 {
                size = (size / 2).max(1);
            } else if bytes < TARGET / 2 {
                size = (size * 2).min(4096);
            }
        }
        Ok(())
    }

    /// Reads and decodes the record `id` names.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::read`], or if the object is not a record of the
    /// id's type.
    pub fn get<I: TypedId>(&self, id: I) -> Result<I::Record, StoreError> {
        let id = id.into();
        self.read(id)?
            .decode_as()
            .map_err(|source| StoreError::Decode { id, source })
    }
}

/// A group of objects written durably together. None of them is durable
/// until [`Batch::commit`] returns, so nothing may refer to them before.
/// Dropping the batch abandons them.
///
/// Objects can be written from several threads at once, and should be,
/// since each write compresses its object (see [`Store::write_all`]).
#[derive(Debug)]
pub struct Batch<'a, P> {
    store: &'a Store<P>,
    write: DurableWrite<'a, P>,
    /// What the index keeps of each new record staged, to append to the op
    /// log.
    entries: Mutex<Vec<Entry>>,
    /// Whether the batch has read the pack manifest. It reads it before it
    /// first looks an object up in the packs (see [`Batch::packed`]).
    manifest_read: Mutex<bool>,
    /// The objects that aren't staged on their own right away.
    small: Mutex<Small>,
}

/// The objects of a [`Batch`] that aren't staged on their own right away.
#[derive(Debug, Default)]
struct Small {
    ids: HashSet<ObjectId>,
    /// The objects to store loose.
    loose: Vec<Loose>,
    /// How many of them a pack could hold.
    packable: usize,
    /// The pack holding the others, if there are many.
    pack: Option<PackWriter>,
}

/// What a batch needs to know of an object to stage it.
struct Checked {
    kind: ObjectKind,
    /// What the op log keeps of it, if it is a record.
    entry: Option<Entry>,
}

impl Checked {
    /// Fails if `object` is of no known kind, or a record that doesn't decode.
    fn of(object: &EncodedObject) -> Result<Self, StoreError> {
        let checked = object.kind().and_then(|kind| {
            Ok(Self {
                kind,
                entry: Entry::of(object)?,
            })
        });
        checked.map_err(|source| StoreError::Decode {
            id: object.id(),
            source,
        })
    }
}

/// An object to store loose.
#[derive(Debug)]
struct Loose {
    id: ObjectId,
    layer: usize,
    /// Whether it is a record, which is never packed right away.
    record: bool,
    compressed: Vec<u8>,
}

impl<P: Platform> Batch<'_, P> {
    /// The most small blobs, trees and attachments a batch stores loose. If
    /// it has more, it stores them in one pack, which is much faster than
    /// writing a file for each.
    const LOOSE_MAX: usize = 1024;

    /// Stages an object unless the store already has it, and returns whether it
    /// was new. Either way, the object is durable once the batch commits. An
    /// object packed since the batch read the manifest is staged again; the
    /// next compaction removes the extra copy.
    ///
    /// # Errors
    ///
    /// Fails if the object is a record that doesn't decode, or if it cannot be
    /// compressed or written.
    pub fn write(&self, object: &EncodedObject) -> Result<bool, StoreError> {
        self.write_in(0, object)
    }

    /// Stages an object like [`Batch::write`], in `layer`. It is published once
    /// the objects of the earlier layers are durable.
    ///
    /// # Errors
    ///
    /// Fails like [`Batch::write`].
    pub fn write_in(&self, layer: usize, object: &EncodedObject) -> Result<bool, StoreError> {
        let id = object.id();
        if self.held(id)? {
            return Ok(false);
        }
        let compressed = zstd::bulk::compress(object.bytes(), Store::<P>::COMPRESSION_LEVEL)
            .map_err(|source| StoreError::io(&self.store.path(id), source))?;
        self.stage(layer, Checked::of(object)?, id, &compressed)
    }

    /// Returns whether the store has `id`, so the batch needn't write it. If it
    /// does, `id` becomes durable when the batch commits.
    fn held(&self, id: ObjectId) -> Result<bool, StoreError> {
        self.hold(&self.store.path(id), || self.packed(id))
    }

    /// Stages the object `id` in `layer`, given its compressed encoding, and
    /// returns whether the batch had yet to stage it.
    fn stage(
        &self,
        layer: usize,
        object: Checked,
        id: ObjectId,
        compressed: &[u8],
    ) -> Result<bool, StoreError> {
        let Checked { kind, entry } = object;
        let record = entry.is_some();
        if !record && compressed.len() as u64 > Store::<P>::PACKED_MAX && kind != ObjectKind::Tree {
            self.write.stage(self.store.path(id), compressed)?;
            return Ok(true);
        }
        let mut small = self.small.lock();
        if !small.ids.insert(id) {
            return Ok(false);
        }
        self.entries.lock().extend(entry);
        if let Some(pack) = small.pack.as_mut().filter(|_| !record) {
            pack.add(id, compressed, SystemTime::now())?;
            return Ok(true);
        }
        small.packable += usize::from(!record);
        small.loose.push(Loose {
            id,
            layer,
            record,
            compressed: compressed.to_vec(),
        });
        if small.packable > Self::LOOSE_MAX && small.pack.is_none() {
            let mut pack = self.store.create_pack(&self.write)?;
            let (records, packed) = mem::take(&mut small.loose)
                .into_iter()
                .partition(|object| object.record);
            small.loose = records;
            for object in &packed {
                pack.add(object.id, &object.compressed, SystemTime::now())?;
            }
            small.pack = Some(pack);
        }
        Ok(true)
    }

    /// Returns whether the store has `id`, an object that an object of the
    /// batch refers to. If it does, `id` becomes durable when the batch commits,
    /// like the batch's own objects.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::contains`].
    pub fn depend(&self, id: ObjectId) -> Result<bool, StoreError> {
        self.hold(&self.store.path(id), || {
            Ok(self.packed(id)? || self.store.find_packed(id)?.is_some())
        })
    }

    /// Returns whether the store has the object, either as the loose file
    /// `path` or in a pack (`packed` checks). If it does, the batch also syncs
    /// the directory holding it (its shard, or the packs directory) on commit,
    /// since its writer may not have synced it yet.
    fn hold(
        &self,
        path: &Path,
        packed: impl FnOnce() -> Result<bool, StoreError>,
    ) -> Result<bool, StoreError> {
        if path.exists() {
            let mut shard = path.to_owned();
            shard.pop();
            self.write.sync_dir_with(shard);
            return Ok(true);
        }
        let packed = packed()?;
        if packed {
            self.write.sync_dir_with(self.store.packs_dir());
        }
        Ok(packed)
    }

    /// Whether a pack holds `id`, according to a manifest read since the batch
    /// started. It reads the manifest the first time it is called, since garbage
    /// collection may have rewritten a pack without the object, and a writer
    /// must never skip an object that is gone.
    fn packed(&self, id: ObjectId) -> Result<bool, StoreError> {
        let mut read = self.manifest_read.lock();
        if !*read {
            self.store.reload_packs()?;
            *read = true;
        }
        drop(read);
        Ok(self.store.packs.find(id).is_some())
    }

    /// Makes `path`, a file or directory written in place, durable before
    /// anything the batch stages is published.
    pub(crate) fn sync_first(&self, path: impl Into<PathBuf>) {
        self.write.sync_with(path);
    }

    /// Stages `objects` using every core, and returns how many were new, like
    /// [`Store::write_all`].
    ///
    /// # Errors
    ///
    /// Fails like [`Batch::write`].
    pub fn stage_all(&self, objects: &[EncodedObject]) -> Result<usize, StoreError> {
        self.stage_in(0, objects)
    }

    /// Stages `objects` like [`Batch::stage_all`], in `layer`, as
    /// [`Batch::write_in`] does.
    ///
    /// # Errors
    ///
    /// Fails like [`Batch::write`].
    pub fn stage_in(&self, layer: usize, objects: &[EncodedObject]) -> Result<usize, StoreError> {
        Store::<P>::on_every_core(objects, |chunk| {
            chunk.iter().try_fold(0, |written, object| {
                Ok(written + usize::from(self.write_in(layer, object)?))
            })
        })
        .into_iter()
        .sum()
    }

    /// Publishes every staged object durably, and appends the new records to
    /// the [op log](crate::oplog) with what the
    /// [`Index`](crate::index::Index) keeps of them.
    ///
    /// # Errors
    ///
    /// Fails if an object cannot be renamed into place, a directory cannot be
    /// synced, or the op log cannot be appended to.
    pub fn commit(self) -> Result<(), StoreError> {
        let small = self.small.into_inner();
        let (first, _packing) = match small.pack {
            Some(pack) => (
                Store::<P>::MANIFEST_LAYER + 1,
                Some(self.store.stage_pack(&self.write, pack)?),
            ),
            None => (0, None),
        };
        Store::<P>::on_every_core(&small.loose, |objects| {
            objects.iter().try_for_each(|object| {
                let path = self.store.path(object.id);
                self.write.stage_in(first + object.layer, path, |file| {
                    Ok::<_, StoreError>(file.write_all(&object.compressed)?)
                })
            })
        })
        .into_iter()
        .collect::<Result<(), _>>()?;
        let entries = self.entries.into_inner();
        if entries.is_empty() {
            return Ok(self.write.commit()?);
        }
        self.store
            .commit_logged(self.write, &[Effect::Wrote(entries)])?;
        Ok(())
    }
}

/// A failure to read or write the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The directory to initialize is not empty.
    #[error("{} is not empty", .0.display())]
    NotEmpty(PathBuf),
    /// The repository has no layout marker.
    #[error("missing {}: unversioned repositories are unsupported", .0.display())]
    Unversioned(PathBuf),
    /// A layout this build cannot read.
    #[error("unsupported repository layout {0:?}, expected version 1 followed by a newline")]
    Layout(String),
    /// The store does not have the object.
    #[error("object {0} not found")]
    NotFound(ObjectId),
    /// A file operation failed.
    #[error("cannot access {}", path.display())]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A durable write failed.
    #[error(transparent)]
    Write(#[from] origin_os::Error),
    /// The store is somewhere origin refuses to write, such as a network file
    /// system.
    #[error(transparent)]
    Unwritable(#[from] WritableError),
    /// A file of the working copy changed since it was snapshotted.
    #[error("{} changed while origin was reading it", .0.display())]
    Edited(PathBuf),
    /// An object's content does not match its id.
    #[error(transparent)]
    Corrupt(#[from] IdMismatch),
    /// An object's file is not valid zstd, so it is corrupt.
    #[error("cannot decompress object {id} from {}", path.display())]
    Decompress {
        /// The object.
        id: ObjectId,
        /// The loose object file or pack it was read from.
        path: PathBuf,
        /// Why decompressing failed.
        source: io::Error,
    },
    /// The objects another repository was sending stopped coming.
    #[error("cannot receive objects")]
    Receive(#[source] io::Error),
    /// Another repository sent an object that is not valid zstd, or stopped in the
    /// middle of it.
    #[error("cannot receive object {id}")]
    Received {
        /// The object.
        id: ObjectId,
        /// Why it cannot be received.
        source: io::Error,
    },
    /// An object is not a valid encoding of the expected kind.
    #[error("cannot decode object {id}")]
    Decode {
        /// The object.
        id: ObjectId,
        /// Why decoding failed.
        source: DecodeError,
    },
    /// An acceptance doesn't follow the target's latest one, because another
    /// landing got there first.
    #[error(
        "target `{target}` moved: expected acceptance {expected} to follow {}",
        targets::describe(*actual)
    )]
    Conflict {
        /// The target.
        target: TargetName,
        /// The sequence number of the acceptance being appended.
        expected: u64,
        /// The target's latest acceptance.
        actual: Option<Head>,
    },
    /// An acceptance was appended to a target it doesn't belong to.
    #[error("the acceptance does not belong to target `{0}`")]
    WrongTarget(TargetName),
    /// A file is not in the format the store writes.
    #[error("malformed file {}", .0.display())]
    Malformed(PathBuf),
    /// An id in one of the store's text files doesn't parse.
    #[error("malformed file {}", path.display())]
    MalformedId {
        /// The file.
        path: PathBuf,
        /// Why the id doesn't parse.
        source: ParseIdError,
    },
    /// A file in one of the store's binary formats doesn't decode.
    #[error("cannot decode {}", path.display())]
    DecodeFile {
        /// The file.
        path: PathBuf,
        /// Why decoding failed.
        source: DecodeError,
    },
    /// The operating system could not provide random bytes.
    #[error("cannot draw a random id")]
    Random(#[source] getrandom::Error),
    /// The op log no longer has the entries after a cursor: retention deleted
    /// them.
    #[error("the op log no longer keeps the entries after #{after}: its oldest is #{oldest}")]
    Expired {
        /// The cursor.
        after: u64,
        /// The oldest entry the log still has.
        oldest: u64,
    },
}

impl StoreError {
    pub(crate) fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs::File;
    use std::slice;

    use origin_os::{CloneFile, Durability, Error, FileLock, FileSystem, FsKind, ReadAt};
    use parking_lot::Mutex;

    use origin_shared::{Record, Tree, TreeId};

    use super::*;

    pub(super) fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("`init()` succeeds");
        (dir, store)
    }

    /// A platform that records each sync, in order, then performs it.
    #[derive(Default)]
    pub(crate) struct Recorder(pub(crate) Mutex<Vec<Synced>>);

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Synced {
        File,
        Batch(usize),
        Dir(PathBuf),
    }

    impl Durability for Recorder {
        fn sync_file(&self, file: &File) -> io::Result<()> {
            self.0.lock().push(Synced::File);
            Native::default().sync_file(file)
        }

        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            self.0.lock().push(Synced::Dir(dir.to_owned()));
            Native::default().sync_dir(dir)
        }

        fn sync_batch<'f>(&self, files: impl IntoIterator<Item = &'f Path>) -> Result<(), Error> {
            let files: Vec<_> = files.into_iter().collect();
            self.0.lock().push(Synced::Batch(files.len()));
            Native::default().sync_batch(files)
        }
    }

    impl FileSystem for Recorder {
        fn file_system(&self, path: &Path) -> io::Result<FsKind> {
            Native::default().file_system(path)
        }
    }

    impl FileLock for Recorder {}

    impl ReadAt for Recorder {}

    impl CloneFile for Recorder {
        fn cannot_clone(&self, error: &io::Error) -> bool {
            Native::default().cannot_clone(error)
        }
    }

    #[test]
    fn rewriting_an_object_syncs_its_directory() {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Recorder::default());
        store.init().expect("`init()` succeeds");
        let blob = EncodedObject::blob(b"hello");
        store
            .write_all(slice::from_ref(&blob))
            .expect("`write_all(slice::from_ref(&blob))` succeeds");
        store.platform.0.lock().clear();

        assert_eq!(
            store
                .write_all(slice::from_ref(&blob))
                .expect("`write_all(slice::from_ref(&blob))` succeeds"),
            0
        );
        let shard = store
            .path(blob.id())
            .parent()
            .expect("`parent()` yields a value")
            .to_owned();
        assert_eq!(
            store.platform.0.into_inner(),
            [Synced::Batch(0), Synced::Dir(shard)]
        );
    }

    #[test]
    fn dependencies_are_durable_with_the_batch() {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Recorder::default());
        store.init().expect("`init()` succeeds");
        let blob = EncodedObject::blob(b"hello");
        store
            .write_all(slice::from_ref(&blob))
            .expect("`write_all(slice::from_ref(&blob))` succeeds");
        store.platform.0.lock().clear();

        let batch = store.batch();
        assert!(
            batch
                .depend(blob.id())
                .expect("`depend(blob.id())` succeeds")
        );
        assert!(
            !batch
                .depend(EncodedObject::blob(b"absent").id())
                .expect("`depend()` succeeds")
        );
        batch.commit().expect("`commit()` succeeds");
        let shard = store
            .path(blob.id())
            .parent()
            .expect("`parent()` yields a value")
            .to_owned();
        assert_eq!(
            store.platform.0.into_inner(),
            [Synced::Batch(0), Synced::Dir(shard)]
        );
    }

    #[test]
    fn writes_and_reads_objects() {
        let (_dir, store) = store();
        let blob = EncodedObject::blob(b"hello");

        assert!(
            !store
                .contains(blob.id())
                .expect("`contains(blob.id())` succeeds")
        );
        assert!(
            store
                .try_read(blob.id())
                .expect("`try_read(blob.id())` succeeds")
                .is_none()
        );
        assert_eq!(
            store
                .write_all(slice::from_ref(&blob))
                .expect("`write_all(slice::from_ref(&blob))` succeeds"),
            1
        );
        assert_eq!(
            store
                .write_all(slice::from_ref(&blob))
                .expect("`write_all(slice::from_ref(&blob))` succeeds"),
            0,
            "already there"
        );
        assert!(
            store
                .contains(blob.id())
                .expect("`contains(blob.id())` succeeds")
        );
        assert_eq!(
            store.read(blob.id()).expect("`read(blob.id())` succeeds"),
            blob
        );
    }

    #[test]
    fn batches_publish_nothing_before_commit() {
        let (_dir, store) = store();
        let objects: Vec<_> = (0..100_u32)
            .map(|i| EncodedObject::blob(&i.to_le_bytes()))
            .collect();

        let batch = store.batch();
        for object in &objects {
            assert!(batch.write(object).expect("`write(object)` succeeds"));
        }
        assert!(
            !store
                .contains(objects[0].id())
                .expect("`contains(objects[0].id())` succeeds")
        );
        drop(batch);
        assert!(
            !store
                .contains(objects[0].id())
                .expect("`contains(objects[0].id())` succeeds"),
            "dropped batches vanish"
        );

        assert_eq!(
            store
                .write_all(&objects)
                .expect("`write_all(&objects)` succeeds"),
            objects.len()
        );
        assert!(objects.iter().all(|object| {
            store
                .contains(object.id())
                .expect("`contains(object.id())` succeeds")
        }));
    }

    #[test]
    fn typed_reads_check_the_kind() {
        let (_dir, store) = store();
        let tree = Tree::default().encode();
        let blob = EncodedObject::blob(b"not a tree");
        store
            .write_all(&[tree.clone(), blob.clone()])
            .expect("`write_all(&[tree.clone(), blob.clone()])` succeeds");

        assert_eq!(
            store
                .get(TreeId::from(tree.id()))
                .expect("`get(TreeId::from(tree.id()))` succeeds"),
            Tree::default()
        );
        assert!(matches!(
            store.get(TreeId::from(blob.id())),
            Err(StoreError::Decode { .. })
        ));
    }

    #[test]
    fn removes_stale_temporary_files() {
        let (_dir, store) = store();
        let shard = store.loose().join("ab");
        let stale = shard.join(".tmp-1-0");
        let fresh = shard.join(".tmp-1-1");
        let packing = store.packs_dir().join(".tmp-1-2");
        for temp in [&stale, &fresh, &packing] {
            fs::write(temp, b"partial").expect("`fs::write()` succeeds");
        }
        let old = SystemTime::now() - Store::<Native>::STALE_TEMP * 2;
        for temp in [&stale, &packing] {
            File::options()
                .write(true)
                .open(temp)
                .expect("`open(temp)` succeeds")
                .set_modified(old)
                .expect("`set_modified(old)` succeeds");
        }

        store
            .remove_stale_temps()
            .expect("`remove_stale_temps()` succeeds");
        assert!(!stale.exists(), "a crashed write's file is removed");
        assert!(fresh.exists(), "a write in progress keeps its file");
        assert!(packing.exists(), "the compactor's are left to it");
        store.gc().expect("`gc()` succeeds");
        assert!(!packing.exists());
    }

    #[test]
    fn detects_corruption() {
        let (_dir, store) = store();
        let blob = EncodedObject::blob(b"hello");
        store
            .write_all(slice::from_ref(&blob))
            .expect("`write_all(slice::from_ref(&blob))` succeeds");
        let other = zstd::bulk::compress(EncodedObject::blob(b"evil").bytes(), 1)
            .expect("`zstd::bulk::compress()` succeeds");
        fs::write(store.path(blob.id()), other)
            .expect("`fs::write(store.path(blob.id()), other)` succeeds");

        assert!(matches!(store.read(blob.id()), Err(StoreError::Corrupt(_))));
    }

    #[test]
    fn reading_each_fails_only_on_reaching_an_unreadable_object() {
        let (_dir, store) = store();
        let blobs: Vec<_> = (0..8_u8).map(|i| EncodedObject::blob(&[i])).collect();
        store
            .write_all(&blobs)
            .expect("`write_all(&blobs)` succeeds");
        let corrupt = zstd::bulk::compress(EncodedObject::blob(b"evil").bytes(), 1)
            .expect("`zstd::bulk::compress()` succeeds");
        fs::write(store.path(blobs[4].id()), corrupt)
            .expect("`fs::write(store.path(blobs[4].id()), corrupt)` succeeds");
        let ids: Vec<_> = blobs.iter().map(EncodedObject::id).collect();

        let mut read = Vec::new();
        store
            .read_each(&ids, |object| {
                read.push(object);
                Ok::<_, StoreError>(read.len() < 4)
            })
            .expect("`read_each` succeeds");
        assert_eq!(read, blobs[..4], "stopped before it");
        let reached = store.read_each(&ids, |_| Ok::<_, StoreError>(true));
        assert!(
            matches!(reached, Err(StoreError::Corrupt(_))),
            "{reached:?}"
        );
    }

    #[test]
    fn a_frame_claiming_a_huge_size_fails_to_read() {
        let (_dir, store) = store();
        let blob = EncodedObject::blob(b"hello");
        store
            .write_all(slice::from_ref(&blob))
            .expect("`write_all(slice::from_ref(&blob))` succeeds");
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
        frame.extend_from_slice(&(1u64 << 62).to_le_bytes());
        frame.extend_from_slice(&[5 << 3 | 1, 0, 0]);
        frame.extend_from_slice(b"hello");
        fs::write(store.path(blob.id()), frame)
            .expect("`fs::write(store.path(blob.id()), frame)` succeeds");

        assert!(store.read(blob.id()).is_err());
    }
}
