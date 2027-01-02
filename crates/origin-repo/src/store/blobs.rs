//! Reads and writes blobs in chunks, so a large file never has to fit in
//! memory.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use origin_os::{Platform, StagedFile};
use origin_shared::object::{ContentHasher, DecodeError, IdMismatch, ObjectKind};
use origin_shared::{EncodedObject, ObjectId};

use super::{Batch, Compressed, Drafted, Store, StoreError};

/// How many bytes of a large blob are read at once.
const CHUNK: usize = 128 * 1024;

/// The most bytes of a blob, compressed or not, that are read or written at
/// once instead of in chunks, which is faster.
pub(super) const WHOLE_MAX: u64 = 1 << 20;

/// A blob's content, read a chunk at a time.
#[derive(Debug)]
pub struct BlobReader(Content);

/// What is left of a blob's content.
#[derive(Debug)]
enum Content {
    /// A small blob, and whether it was read.
    Whole { blob: EncodedObject, read: bool },
    /// A larger one.
    Stream(Box<Stream>),
}

/// A large blob being read.
struct Stream {
    id: ObjectId,
    content: Box<dyn Read + Send>,
    hasher: ContentHasher,
    buffer: Vec<u8>,
    /// The file it is read from: its own, a pack, or a draft's.
    path: PathBuf,
    drafted: bool,
}

impl BlobReader {
    fn whole(id: ObjectId, blob: EncodedObject) -> Result<Self, StoreError> {
        blob.blob_content()
            .map_err(|source| StoreError::Decode { id, source })?;
        Ok(Self(Content::Whole { blob, read: false }))
    }

    /// Returns the next bytes of the content, or `None` at its end. Large
    /// content is checked against its id only at the end, so don't rely on any of it
    /// before.
    ///
    /// # Errors
    ///
    /// Fails if the content cannot be read or is corrupt, or if it's a draft of
    /// a file that changed since.
    pub fn next_chunk(&mut self) -> Result<Option<&[u8]>, StoreError> {
        match &mut self.0 {
            Content::Whole { read: true, .. } => Ok(None),
            Content::Whole { blob, read } => {
                *read = true;
                let id = blob.id();
                let content = blob.blob_content();
                content
                    .map(Some)
                    .map_err(|source| StoreError::Decode { id, source })
            }
            Content::Stream(stream) => stream.next_chunk(),
        }
    }
}

impl Stream {
    fn new(id: ObjectId, path: PathBuf, content: Box<dyn Read + Send>) -> Self {
        Self {
            id,
            content,
            hasher: ContentHasher::new(ObjectKind::Blob),
            buffer: vec![0; CHUNK],
            path,
            drafted: false,
        }
    }

    /// Streams the blob `id`, compressed in `compressed`, which was read from
    /// `path`.
    fn decompress(
        id: ObjectId,
        path: PathBuf,
        compressed: impl Read + Send + 'static,
    ) -> Result<Self, StoreError> {
        let mut kind = [0];
        let opened = zstd::Decoder::new(compressed).and_then(|mut decoder| {
            decoder.read_exact(&mut kind)?;
            Ok(decoder)
        });
        let decoder = match opened {
            Ok(decoder) => decoder,
            Err(source) => return Err(StoreError::Decompress { id, path, source }),
        };
        match ObjectKind::from_byte(kind[0]) {
            Ok(ObjectKind::Blob) => Ok(Self::new(id, path, Box::new(decoder))),
            other => Err(StoreError::Decode {
                id,
                source: other.map_or_else(
                    |error| error,
                    |actual| DecodeError::WrongKind {
                        expected: ObjectKind::Blob,
                        actual,
                    },
                ),
            }),
        }
    }

    fn next_chunk(&mut self) -> Result<Option<&[u8]>, StoreError> {
        let len = self.content.read(&mut self.buffer).map_err(|source| {
            let path = self.path.clone();
            if self.drafted {
                StoreError::Io { path, source }
            } else {
                let id = self.id;
                StoreError::Decompress { id, path, source }
            }
        })?;
        let chunk = &self.buffer[..len];
        self.hasher.update(chunk);
        if len > 0 {
            return Ok(Some(chunk));
        }
        let actual = self.hasher.id();
        if actual == self.id {
            Ok(None)
        } else if self.drafted {
            Err(StoreError::Edited(self.path.clone()))
        } else {
            let expected = self.id;
            Err(IdMismatch { expected, actual }.into())
        }
    }
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream")
            .field("id", &self.id)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl<P: Platform> Store<P> {
    /// Opens a blob to read its content in chunks, or returns `None` if the
    /// store does not have it.
    ///
    /// # Errors
    ///
    /// Fails if the object cannot be read, is corrupt, or isn't a blob.
    pub fn open_blob(&self, id: ObjectId) -> Result<Option<BlobReader>, StoreError> {
        match self.drafts.get(&id) {
            Some(Drafted::Object(blob)) => return BlobReader::whole(id, blob.clone()).map(Some),
            Some(Drafted::File(path)) => {
                let file = File::open(path).map_err(|source| StoreError::io(path, source))?;
                return Ok(Some(BlobReader(Content::Stream(Box::new(Stream {
                    drafted: true,
                    ..Stream::new(id, path.clone(), Box::new(file))
                })))));
            }
            None => {}
        }
        let (compressed, path) = match self.open_compressed(id)? {
            Some((Compressed::Loose { file, len }, path)) if len > WHOLE_MAX => {
                let stream = Stream::decompress(id, path, file)?;
                return Ok(Some(BlobReader(Content::Stream(Box::new(stream)))));
            }
            Some(opened) => opened,
            None => return Ok(None),
        };
        let compressed = compressed
            .read()
            .map_err(|source| StoreError::io(&path, source))?;
        let size = zstd::zstd_safe::get_frame_content_size(&compressed);
        if matches!(size, Ok(Some(size)) if size > WHOLE_MAX) {
            let stream = Stream::decompress(id, path, io::Cursor::new(compressed))?;
            return Ok(Some(BlobReader(Content::Stream(Box::new(stream)))));
        }
        BlobReader::whole(id, Self::decode(id, &compressed, path)?).map(Some)
    }
}

impl<P: Platform> Batch<'_, P> {
    /// Stages the first `size` bytes of the file at `path` as a blob, like
    /// [`Batch::write`], and returns its id.
    ///
    /// # Errors
    ///
    /// Fails like [`Batch::write`], or if the file cannot be read or is shorter.
    pub fn write_file(&self, path: &Path, size: u64) -> Result<ObjectId, StoreError> {
        let io_error = |source| StoreError::io(path, source);
        let mut file = File::open(path).map_err(io_error)?;
        if size <= WHOLE_MAX {
            let hint = usize::try_from(size).unwrap_or(0);
            let blob = EncodedObject::read_blob(file, hint).map_err(io_error)?;
            self.write(&blob)?;
            return Ok(blob.id());
        }
        let mut hasher = ContentHasher::new(ObjectKind::Blob);
        let shard = self.store.loose().join("00");
        self.write.stage_as(0, &shard, |staged| {
            Self::compress(&mut file, size, &mut hasher, staged).map_err(io_error)?;
            let object = self.store.path(hasher.id());
            let held = self.hold(&object, || self.packed(hasher.id()))?;
            Ok::<_, StoreError>((!held).then_some(object))
        })?;
        Ok(hasher.id())
    }

    /// Compresses the first `size` bytes of `content` as a blob's encoding into
    /// `staged`, and adds them to `hasher`.
    fn compress(
        content: &mut impl Read,
        size: u64,
        hasher: &mut ContentHasher,
        staged: &mut StagedFile,
    ) -> io::Result<()> {
        let mut encoder = zstd::Encoder::new(staged, EncodedObject::COMPRESSION_LEVEL)?;
        encoder.set_pledged_src_size(Some(size + 1))?;
        encoder.write_all(&[ObjectKind::Blob as u8])?;
        let mut buffer = vec![0; CHUNK];
        let mut content = content.take(size);
        loop {
            let len = content.read(&mut buffer)?;
            if len == 0 {
                break;
            }
            hasher.update(&buffer[..len]);
            encoder.write_all(&buffer[..len])?;
        }
        if content.limit() > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        encoder.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
