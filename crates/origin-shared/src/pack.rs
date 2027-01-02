//! The binary format in which objects are transferred.
//!
//! A pack is a sequence of entries, each
//! `id:[u8; 32] len:u64 bytes:[u8; len]`, where `bytes` is the object's
//! encoding as one zstd frame that records its size, the form in which stores
//! keep objects. Receivers check every object against its id.
//!
//! A snapshot is one pack of any size. A push request holds up to
//! [`Pack::PUSH_LIMIT`] bytes, and an answer with records up to [`Pack::LIMIT`],
//! which a [`Packer`] fills: it can stop short at a [`Part`].

use std::collections::HashSet;
use std::io::{self, Read};

use crate::object::{IdMismatch, Reader};
use crate::{EncodedObject, ObjectId};

/// A batch of objects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pack {
    /// The objects, in the order they were added.
    pub objects: Vec<EncodedObject>,
}

impl Pack {
    /// How many bytes come before an entry's `bytes`.
    pub const HEADER_LEN: usize = ObjectId::LEN + 8;

    /// The most bytes of records, before compression, in one answer. It always
    /// holds at least one record, so a larger one is sent alone.
    pub const LIMIT: usize = 64 << 20;

    /// The most bytes one request of a push can take.
    pub const PUSH_LIMIT: u64 = 1 << 30;

    /// Returns the number of bytes `object` takes in a pack, before compression.
    fn encoded_len(object: &EncodedObject) -> usize {
        Self::HEADER_LEN + object.bytes().len()
    }

    /// Encodes the pack as bytes.
    ///
    /// # Errors
    ///
    /// Fails if an object cannot be compressed.
    pub fn encode(&self) -> Result<Vec<u8>, PackError> {
        let mut out = Vec::new();
        for object in &self.objects {
            let id = object.id();
            let compressed = object
                .compress()
                .map_err(|source| PackError::Compress { id, source })?;
            out.extend_from_slice(&Self::header(id, compressed.len() as u64));
            out.extend_from_slice(&compressed);
        }
        Ok(out)
    }

    /// Encodes what comes before an entry's `bytes`: the object's id, and how many
    /// bytes there are.
    #[must_use]
    pub fn header(id: ObjectId, len: u64) -> [u8; Self::HEADER_LEN] {
        let mut header = [0; Self::HEADER_LEN];
        header[..ObjectId::LEN].copy_from_slice(id.as_bytes());
        header[ObjectId::LEN..].copy_from_slice(&len.to_le_bytes());
        header
    }

    /// Reads the id and length of the next entry of a pack, or `None` at the
    /// pack's end. Read the entry's bytes from `source` before the next header.
    ///
    /// # Errors
    ///
    /// Fails if `source` does, or ends in the middle of the header.
    pub fn read_header(source: &mut impl Read) -> io::Result<Option<(ObjectId, u64)>> {
        let mut header = Vec::with_capacity(Self::HEADER_LEN);
        source
            .take(Self::HEADER_LEN as u64)
            .read_to_end(&mut header)?;
        if header.is_empty() {
            return Ok(None);
        }
        let mut reader = Reader::new(&header);
        let truncated = |_| io::Error::from(io::ErrorKind::UnexpectedEof);
        let id = ObjectId::from_bytes(reader.array().map_err(truncated)?);
        Ok(Some((id, reader.u64().map_err(truncated)?)))
    }

    /// Reads a whole pack into memory, and checks each object against its id. An
    /// object sent twice is kept once.
    ///
    /// # Errors
    ///
    /// Fails if `source` does, the pack is truncated, or an object is not valid zstd
    /// or does not match its id.
    pub fn decode(mut source: impl Read) -> Result<Self, PackError> {
        let mut objects = Vec::new();
        let mut seen = HashSet::new();
        while let Some((id, len)) = Self::read_header(&mut source).map_err(PackError::Read)? {
            let mut compressed = Vec::new();
            source
                .by_ref()
                .take(len)
                .read_to_end(&mut compressed)
                .map_err(PackError::Read)?;
            let bytes = EncodedObject::decompress(&compressed)
                .map_err(|source| PackError::Decompress { id, source })?;
            let object = EncodedObject::verify(id, bytes)?;
            if seen.insert(id) {
                objects.push(object);
            }
        }
        Ok(Self { objects })
    }
}

/// Fills a pack up to a limit, in the order objects are added.
#[derive(Debug)]
pub struct Packer {
    limit: usize,
    pack: Pack,
    /// How many bytes `pack` takes before compression.
    len: usize,
}

impl Packer {
    /// Creates a packer that fills a pack up to `limit` bytes.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            pack: Pack::default(),
            len: 0,
        }
    }

    /// Adds `objects` if the pack has room for all of them, and returns whether it
    /// did. An empty pack has room for anything.
    #[must_use]
    pub fn add(&mut self, objects: Vec<EncodedObject>) -> bool {
        let len: usize = objects.iter().map(Pack::encoded_len).sum();
        let fits = self.pack.objects.is_empty() || self.len + len <= self.limit;
        if fits {
            self.len += len;
            self.pack.objects.extend(objects);
        }
        fits
    }

    /// Returns the pack.
    #[must_use]
    pub fn finish(self) -> Pack {
        self.pack
    }
}

/// The records a fetch asked for. It may stop short of all of them, to stay
/// within [`Pack::LIMIT`]. Then `more` is set, and asking again for the rest
/// returns the next part (see [`FetchRecords`](crate::api::FetchRecords)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Part {
    /// The objects of this part.
    pub pack: Pack,
    /// Whether the answer stopped short.
    pub more: bool,
}

/// Bytes that are not a valid pack.
#[derive(Debug, thiserror::Error)]
pub enum PackError {
    /// An object does not match its id.
    #[error(transparent)]
    Corrupt(#[from] IdMismatch),
    /// The pack could not be read to its end.
    #[error("cannot read pack")]
    Read(#[source] io::Error),
    /// An object could not be compressed.
    #[error("cannot compress object {id}")]
    Compress {
        /// The object.
        id: ObjectId,
        /// Why compressing failed.
        source: io::Error,
    },
    /// An object is not valid zstd.
    #[error("cannot decompress object {id}")]
    Decompress {
        /// The object.
        id: ObjectId,
        /// Why decompressing failed.
        source: io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(objects: Vec<EncodedObject>) -> Vec<u8> {
        Pack { objects }.encode().expect("the objects compress")
    }

    #[test]
    fn packs_keep_each_object_once() {
        let [a, empty] = [b"a".as_slice(), b""].map(EncodedObject::blob);
        let bytes = encoded(vec![a.clone(), empty.clone(), a.clone()]);
        let pack = Pack::decode(&bytes[..]).expect("the pack decodes");
        assert_eq!(pack.objects, [a, empty]);
        let nothing = Pack::decode(&[][..]).expect("the pack decodes");
        assert_eq!(nothing, Pack::default());
    }

    #[test]
    fn packers_fill_a_pack_within_the_limit() {
        let [small, large] = [&[b'x'; 1][..], &[b'x'; 100]].map(EncodedObject::blob);
        let mut packer = Packer::new(2 * Pack::encoded_len(&small) + 1);
        assert!(packer.add(vec![small.clone(), small.clone()]));
        assert!(!packer.add(vec![small.clone()]));
        assert_eq!(packer.finish().objects.len(), 2);
        let mut packer = Packer::new(1);
        assert!(packer.add(vec![large]), "a large object goes alone");
    }

    #[test]
    fn rejects_truncated_and_corrupt_packs() {
        let bytes = encoded(vec![EncodedObject::blob(b"content")]);
        for len in [bytes.len() - 1, Pack::HEADER_LEN - 1] {
            Pack::decode(&bytes[..len]).expect_err("the pack is truncated");
        }
        let mut other = encoded(vec![EncodedObject::blob(b"another")]);
        other[..ObjectId::LEN].copy_from_slice(&bytes[..ObjectId::LEN]);
        assert!(matches!(
            Pack::decode(&other[..]),
            Err(PackError::Corrupt(_))
        ));
    }
}
