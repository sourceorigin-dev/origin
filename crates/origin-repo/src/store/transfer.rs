//! Sends and receives compressed objects between repositories, as they are
//! stored and without holding them all in memory.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::{mem, panic, thread, vec};

use origin_os::{Native, Platform};
use origin_shared::object::{BlobHasher, IdMismatch, ObjectKind};
use origin_shared::pack::Pack;
use origin_shared::{EncodedObject, ObjectId};

use super::blobs::WHOLE_MAX;
use super::{Batch, Checked, Compressed, Store, StoreError};

/// Objects being sent, as a compressed [`Pack`] that is read a chunk at a time.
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

impl<P: Platform> Batch<'_, P> {
    /// How many bytes of small objects are received before they are checked and
    /// staged, using every core.
    const RECEIVED_MAX: u64 = 1 << 20;

    /// Stages the objects of a compressed [`Pack`], read from `source` to its
    /// end, like [`Batch::write`], after checking each against its id.
    ///
    /// # Errors
    ///
    /// Fails like [`Batch::write`], or if `source` fails, the pack is malformed or
    /// an object does not match its id.
    pub fn receive(&self, mut source: impl Read) -> Result<(), StoreError> {
        thread::scope(|scope| {
            let (sender, received) = mpsc::sync_channel::<Vec<_>>(1);
            let staging = scope.spawn(move || {
                received
                    .iter()
                    .try_for_each(|objects| self.receive_all(&objects))
            });
            let receiving = self.receive_each(&mut source, |objects| sender.send(objects).is_ok());
            drop(sender);
            staging
                .join()
                .unwrap_or_else(|panic| panic::resume_unwind(panic))?;
            receiving
        })
    }

    /// Reads the objects of `source`, stages the large ones, and hands the others
    /// to `each`, several at once and still compressed, until it returns `false`.
    fn receive_each(
        &self,
        source: &mut impl Read,
        mut each: impl FnMut(Vec<(ObjectId, Vec<u8>)>) -> bool,
    ) -> Result<(), StoreError> {
        let mut received = Vec::new();
        let mut size = 0;
        while let Some((id, len)) = Pack::read_header(source).map_err(StoreError::Receive)? {
            let mut object = source.by_ref().take(len);
            if len > WHOLE_MAX {
                self.receive_large(id, &mut object)?;
            } else {
                let mut compressed = Vec::new();
                object
                    .read_to_end(&mut compressed)
                    .map_err(|source| StoreError::Received { id, source })?;
                received.push((id, compressed));
                size += len;
            }
            if object.limit() > 0 {
                let source = io::ErrorKind::UnexpectedEof.into();
                return Err(StoreError::Received { id, source });
            }
            if size >= Self::RECEIVED_MAX {
                size = 0;
                if !each(mem::take(&mut received)) {
                    return Ok(());
                }
            }
        }
        each(received);
        Ok(())
    }

    /// Checks and stages `objects`, given compressed, using every core.
    fn receive_all(&self, objects: &[(ObjectId, Vec<u8>)]) -> Result<(), StoreError> {
        Store::<P>::on_every_core(objects, |objects| {
            objects.iter().try_for_each(|(id, compressed)| {
                let id = *id;
                if !self.held(id)? {
                    let size = EncodedObject::decompressed_size(compressed)
                        .map_err(|source| StoreError::Received { id, source })?;
                    let object = if size > WHOLE_MAX {
                        Checked::decompress(id, size, &compressed[..])?
                    } else {
                        let bytes = EncodedObject::decompress(compressed)
                            .map_err(|source| StoreError::Received { id, source })?;
                        Checked::of(&EncodedObject::verify(id, bytes)?)?
                    };
                    self.stage(0, object, id, compressed)?;
                }
                Ok(())
            })
        })
        .into_iter()
        .collect()
    }

    /// Checks the object `id`, which `compressed` holds, and stages it as a loose
    /// object, a chunk at a time.
    fn receive_large(&self, id: ObjectId, compressed: &mut impl Read) -> Result<(), StoreError> {
        /// How many bytes of a zstd frame are enough to read its size.
        const FRAME_HEADER: usize = 18;
        let io_error = |source| StoreError::Received { id, source };
        if self.held(id)? {
            return io::copy(compressed, &mut io::sink())
                .map(drop)
                .map_err(io_error);
        }
        let mut start = [0; FRAME_HEADER];
        compressed.read_exact(&mut start).map_err(io_error)?;
        let size = EncodedObject::decompressed_size(&start).map_err(io_error)?;
        let path = self.store.path(id);
        self.write.stage_in(0, path, |staged| {
            let compressed = Copied {
                from: start.chain(compressed),
                to: staged,
            };
            let object = Checked::decompress(id, size, compressed)?;
            self.entries.lock().extend(object.entry);
            Ok(())
        })
    }
}

impl Checked {
    /// Decompresses the large object `id`, whose encoding has `size` bytes, and
    /// checks it. A blob is never whole in memory.
    fn decompress(id: ObjectId, size: u64, compressed: impl Read) -> Result<Self, StoreError> {
        let io_error = |source| StoreError::Received { id, source };
        let mut decoder = zstd::Decoder::new(compressed).map_err(io_error)?;
        let mut kind = [0];
        decoder.read_exact(&mut kind).map_err(io_error)?;
        let mut content = decoder.take(size.saturating_sub(1));
        let checked = if ObjectKind::from_byte(kind[0]) == Ok(ObjectKind::Blob) {
            let mut hasher = BlobHasher::default();
            hasher.read(&mut content).map_err(io_error)?;
            let actual = hasher.id();
            if actual != id {
                return Err(IdMismatch {
                    expected: id,
                    actual,
                }
                .into());
            }
            Self {
                kind: ObjectKind::Blob,
                entry: None,
            }
        } else {
            let mut bytes = kind.to_vec();
            content.read_to_end(&mut bytes).map_err(io_error)?;
            Self::of(&EncodedObject::verify(id, bytes)?)?
        };
        let whole = content.limit() == 0;
        if !whole || content.into_inner().read(&mut kind).map_err(io_error)? > 0 {
            let wrong_size = "the zstd frame records another size";
            return Err(io_error(io::Error::new(
                io::ErrorKind::InvalidData,
                wrong_size,
            )));
        }
        Ok(checked)
    }
}

/// Copies what is read from `from` to `to`.
struct Copied<'s, R, W> {
    from: R,
    to: &'s mut W,
}

impl<R: Read, W: Write> Read for Copied<'_, R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.from.read(buf)?;
        self.to.write_all(&buf[..len])?;
        Ok(len)
    }
}

#[cfg(test)]
mod tests;
