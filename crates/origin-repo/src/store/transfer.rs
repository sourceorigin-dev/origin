//! Sends and receives compressed objects between repositories, as they are
//! stored and without holding them all in memory.

use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::mpsc;
use std::{mem, panic, thread, vec};

use origin_os::{Native, Platform, StagedFile};
use origin_shared::object::{ContentHasher, IdMismatch, ObjectKind};
use origin_shared::pack::Pack;
use origin_shared::{EncodedObject, ObjectId, Tree};

use super::blobs::WHOLE_MAX;
use super::{Batch, Compressed, Store, StoreError};

/// Objects being sent, as a [`Pack`] that is read a chunk at a time.
#[derive(Debug)]
pub struct Outgoing<P = Native> {
    store: Store<P>,
    ids: vec::IntoIter<ObjectId>,
    /// What is left to send of a loose object, and its path.
    loose: Option<(io::Take<File>, PathBuf)>,
}

impl<P: Platform> Outgoing<P> {
    /// The length of a chunk.
    const CHUNK: usize = 256 * 1024;

    /// Returns the next bytes of the pack, or `None` at its end. Doesn't check
    /// the objects: whoever receives them does.
    ///
    /// # Errors
    ///
    /// Fails if an object is missing or cannot be read.
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StoreError> {
        let mut chunk = Vec::with_capacity(Self::CHUNK);
        while chunk.len() < Self::CHUNK {
            if let Some((file, path)) = &mut self.loose {
                let room = (Self::CHUNK - chunk.len()) as u64;
                let read = file.by_ref().take(room).read_to_end(&mut chunk);
                if read.map_err(|source| StoreError::io(path, source))? == 0 && file.limit() > 0 {
                    let truncated = io::ErrorKind::UnexpectedEof.into();
                    return Err(StoreError::io(path, truncated));
                }
                if file.limit() == 0 {
                    self.loose = None;
                }
                continue;
            }
            let Some(id) = self.ids.next() else { break };
            let (compressed, path) = self
                .store
                .open_compressed(id)?
                .ok_or(StoreError::NotFound(id))?;
            match compressed {
                Compressed::Loose { file, len } => {
                    chunk.extend_from_slice(&Pack::header(id, len));
                    self.loose = Some((file.take(len), path));
                }
                Compressed::Packed(bytes) => {
                    chunk.extend_from_slice(&Pack::header(id, bytes.len() as u64));
                    chunk.extend_from_slice(&bytes);
                }
            }
        }
        Ok((!chunk.is_empty()).then_some(chunk))
    }
}

impl<P: Platform + Clone> Store<P> {
    /// Returns how many bytes each of `ids`, which the store must have, takes in a
    /// [`Pack`].
    ///
    /// # Errors
    ///
    /// Fails if an object is missing or its file cannot be read.
    pub fn sent_lens(&self, ids: &[ObjectId]) -> Result<Vec<u64>, StoreError> {
        let lens = Self::on_every_core(ids, |ids| {
            let lens = ids.iter().map(|&id| {
                let path = self.path(id);
                let len = match path.metadata() {
                    Ok(metadata) => metadata.len(),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        let packed = self.find_packed(id)?;
                        let (_, location) = packed.ok_or(StoreError::NotFound(id))?;
                        location.len.into()
                    }
                    Err(source) => return Err(StoreError::io(&path, source)),
                };
                Ok(Pack::HEADER_LEN as u64 + len)
            });
            lens.collect::<Result<Vec<_>, _>>()
        });
        lens.into_iter()
            .try_fold(Vec::with_capacity(ids.len()), |mut all, lens| {
                all.extend(lens?);
                Ok(all)
            })
    }

    /// Sends the objects `ids`, which the store must have, in order.
    #[must_use]
    pub fn send(&self, ids: Vec<ObjectId>) -> Outgoing<P> {
        Outgoing {
            store: self.clone(),
            ids: ids.into_iter(),
            loose: None,
        }
    }
}

/// An object that arrived intact.
pub enum Arrived {
    /// A blob or an attachment.
    Content(ObjectId, ObjectKind),
    /// A tree.
    Tree(ObjectId, Tree),
    /// Any other object.
    Record(EncodedObject),
}

/// An object being received.
enum Incoming {
    /// An object, compressed and not checked yet.
    Whole(ObjectId, Vec<u8>),
    /// A large blob or attachment, checked and staged, its kind, and whether the
    /// store lacked it.
    Large(ObjectId, ObjectKind, bool),
}

impl<P: Platform> Batch<'_, P> {
    /// How many bytes of objects, and of zstd frames, are in memory at once.
    const RECEIVED_MAX: u64 = 1 << 20;

    /// The largest object received, but for blobs and attachments, which are never
    /// whole in memory if they are large.
    const OBJECT_MAX: u64 = 64 << 20;

    /// Receives the objects of a [`Pack`], read from `source` to its end, and passes
    /// each, in order and checked against its id, to `admit`. Stages the objects
    /// like [`Batch::write_in`]: blobs and attachments in the first layer, and each
    /// tree in the layer that `admit` returns for it. Records aren't staged:
    /// `admit` keeps those it needs. Returns how many of the objects staged were new.
    ///
    /// # Errors
    ///
    /// Fails like [`Batch::write_in`], if `source` or `admit` does, or if the pack is
    /// malformed or an object does not match its id.
    pub fn receive<E: From<StoreError> + Send>(
        &self,
        mut source: impl Read,
        mut admit: impl FnMut(Arrived) -> Result<usize, E> + Send,
    ) -> Result<usize, E> {
        thread::scope(|scope| {
            let (sender, received) = mpsc::sync_channel::<Vec<_>>(1);
            let staging = scope.spawn(move || {
                received.iter().try_fold(0, |new, objects| {
                    Ok::<_, E>(new + self.admit_all(&objects, &mut admit)?)
                })
            });
            let receiving = self.receive_each(&mut source, |objects| sender.send(objects).is_ok());
            drop(sender);
            let staged = staging
                .join()
                .unwrap_or_else(|panic| panic::resume_unwind(panic))?;
            receiving?;
            Ok(staged)
        })
    }

    /// Reads the objects of `source`, stages the large ones, and hands the objects
    /// to `each`, several at once, until it returns `false`.
    fn receive_each(
        &self,
        source: &mut impl Read,
        mut each: impl FnMut(Vec<Incoming>) -> bool,
    ) -> Result<(), StoreError> {
        /// How many bytes of a zstd frame are enough to decompress its start: a
        /// block and the headers before it.
        const START: u64 = (128 << 10) + 32;
        let mut received = Vec::new();
        let mut total = 0;
        while let Some((id, len)) = Pack::read_header(source).map_err(StoreError::Receive)? {
            let failed = |source| StoreError::Received { id, source };
            let mut object = source.by_ref().take(len);
            let mut compressed = Vec::new();
            let start = object.by_ref().take(START).read_to_end(&mut compressed);
            start.map_err(failed)?;
            let size = EncodedObject::decompressed_size(&compressed).map_err(failed)?;
            let content = Self::large_content(size.max(len), &compressed).map_err(failed)?;
            if let Some(kind) = content.filter(|_| len > WHOLE_MAX) {
                let whole = compressed.chain(&mut object);
                let new = self.receive_large(id, kind, size, whole)?;
                received.push(Incoming::Large(id, kind, new));
            } else {
                object.read_to_end(&mut compressed).map_err(failed)?;
                received.push(Incoming::Whole(id, compressed));
                total += size.max(len);
            }
            if object.limit() > 0 {
                return Err(failed(io::ErrorKind::UnexpectedEof.into()));
            }
            if total >= Self::RECEIVED_MAX {
                total = 0;
                if !each(mem::take(&mut received)) {
                    return Ok(());
                }
            }
        }
        each(received);
        Ok(())
    }

    /// Checks `objects`, using every core, and passes each to `admit`. Stages those
    /// that aren't yet and aren't records. Returns how many were new.
    fn admit_all<E: From<StoreError>>(
        &self,
        objects: &[Incoming],
        admit: &mut impl FnMut(Arrived) -> Result<usize, E>,
    ) -> Result<usize, E> {
        let checked = Store::<P>::on_every_core(objects, |objects| {
            let checked = objects.iter().map(|object| match object {
                Incoming::Whole(id, compressed) => self.check(*id, compressed),
                &Incoming::Large(id, kind, new) => Ok((Arrived::Content(id, kind), new)),
            });
            checked.collect::<Result<Vec<_>, _>>()
        });
        let checked = checked.into_iter().collect::<Result<Vec<_>, _>>()?;
        let mut staged = 0;
        for (object, (arrived, new)) in objects.iter().zip(checked.into_iter().flatten()) {
            let is_tree = matches!(arrived, Arrived::Tree(..));
            let layer = admit(arrived)?;
            let new = match object {
                Incoming::Whole(id, compressed) if is_tree => {
                    !self.held(*id)?
                        && self.stage(layer, *id, ObjectKind::Tree, None, compressed)?
                }
                _ => new,
            };
            staged += usize::from(new);
        }
        Ok(staged)
    }

    /// Decompresses the object `id` and checks it, and stages it if it is a blob or
    /// an attachment. Returns whether it staged it.
    fn check(&self, id: ObjectId, compressed: &[u8]) -> Result<(Arrived, bool), StoreError> {
        let failed = |source| StoreError::Received { id, source };
        let size = EncodedObject::decompressed_size(compressed).map_err(failed)?;
        let kind = if let Some(kind) = Self::large_content(size, compressed).map_err(failed)? {
            Self::check_large(id, kind, size, compressed)?;
            kind
        } else {
            let bytes = EncodedObject::decompress(compressed).map_err(failed)?;
            let object = EncodedObject::verify(id, bytes)?;
            let decode = |source| StoreError::Decode { id, source };
            match object.kind().map_err(decode)? {
                kind @ (ObjectKind::Blob | ObjectKind::Attachment) => kind,
                ObjectKind::Tree => {
                    let tree = object.decode_as().map_err(decode)?;
                    return Ok((Arrived::Tree(id, tree), false));
                }
                _ => return Ok((Arrived::Record(object), false)),
            }
        };
        let new = !self.held(id)? && self.stage(0, id, kind, None, compressed)?;
        Ok((Arrived::Content(id, kind), new))
    }

    /// Returns the kind of an object of `size` bytes if it is a blob or an
    /// attachment too large to be whole in memory, given the start of its compressed
    /// encoding. Fails if it is another object, and too large to receive.
    fn large_content(size: u64, start: &[u8]) -> io::Result<Option<ObjectKind>> {
        if size <= WHOLE_MAX {
            return Ok(None);
        }
        let mut kind = [0];
        zstd::Decoder::with_buffer(start)?.read_exact(&mut kind)?;
        match ObjectKind::from_byte(kind[0]) {
            Ok(kind @ (ObjectKind::Blob | ObjectKind::Attachment)) => Ok(Some(kind)),
            _ if size > Self::OBJECT_MAX => Err(io::ErrorKind::FileTooLarge.into()),
            _ => Ok(None),
        }
    }

    /// Decompresses the object `id` of `kind`, whose encoding has `size` bytes, and
    /// checks it, a chunk at a time.
    fn check_large(
        id: ObjectId,
        kind: ObjectKind,
        size: u64,
        compressed: impl Read,
    ) -> Result<(), StoreError> {
        let failed = |source| StoreError::Received { id, source };
        let mut decoder = zstd::Decoder::new(compressed).map_err(failed)?;
        let mut byte = [0];
        decoder.read_exact(&mut byte).map_err(failed)?;
        let wrong_size = || {
            let error = "the zstd frame records another size";
            failed(io::Error::new(io::ErrorKind::InvalidData, error))
        };
        let mut content = decoder.take(size.checked_sub(1).ok_or_else(wrong_size)?);
        let mut hasher = ContentHasher::new(kind);
        hasher.read(&mut content).map_err(failed)?;
        let whole = content.limit() == 0;
        if !whole || content.into_inner().read(&mut byte).map_err(failed)? > 0 {
            return Err(wrong_size());
        }
        let actual = hasher.id();
        if actual != id {
            let expected = id;
            return Err(IdMismatch { expected, actual }.into());
        }
        Ok(())
    }

    /// Checks the object `id` of `kind` and stages it, a chunk at a time, unless the
    /// store has it. Returns whether it was new.
    fn receive_large(
        &self,
        id: ObjectId,
        kind: ObjectKind,
        size: u64,
        compressed: impl Read,
    ) -> Result<bool, StoreError> {
        if self.held(id)? {
            Self::check_large(id, kind, size, compressed)?;
            return Ok(false);
        }
        self.write.stage_in(0, self.store.path(id), |staged| {
            let mut failed = None;
            let copied = Copied {
                from: compressed,
                to: staged,
                failed: &mut failed,
            };
            let checked = Self::check_large(id, kind, size, copied);
            failed.map_or(checked, |error| Err(error.into()))
        })?;
        Ok(true)
    }
}

/// Copies what is read from `from` to `to`. If writing fails, so does reading,
/// and `failed` says why.
struct Copied<'s, R> {
    from: R,
    to: &'s mut StagedFile,
    failed: &'s mut Option<origin_os::Error>,
}

impl<R: Read> Read for Copied<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.from.read(buf)?;
        if let Err(error) = self.to.write_all(&buf[..len]) {
            *self.failed = Some(error);
            return Err(io::ErrorKind::Other.into());
        }
        Ok(len)
    }
}

#[cfg(test)]
mod tests;
