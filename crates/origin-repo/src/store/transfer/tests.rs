use origin_shared::{EntryKind, EntryName, Record, Tree, TreeEntry};

use super::super::tests::store;
use super::*;

/// Returns `len` bytes that don't compress.
fn noise(len: usize) -> Vec<u8> {
    let mut content = Vec::with_capacity(len + 32);
    while content.len() < len {
        let block = blake3_of(content.len());
        content.extend_from_slice(block.as_bytes());
    }
    content.truncate(len);
    content
}

fn blake3_of(seed: usize) -> ObjectId {
    EncodedObject::blob(&seed.to_le_bytes()).id()
}

/// Reads the whole pack that sends `ids`.
fn sent(store: &Store, ids: Vec<ObjectId>) -> Vec<u8> {
    let mut outgoing = store.send(ids);
    let mut pack = Vec::new();
    while let Some(chunk) = outgoing.next_chunk().expect("the objects are read") {
        pack.extend(chunk);
    }
    pack
}

fn receive(store: &Store, pack: &[u8]) -> Result<usize, StoreError> {
    let batch = store.batch();
    let new = batch.receive(pack, |_| Ok::<_, StoreError>(0))?;
    batch.commit()?;
    Ok(new)
}

#[test]
fn objects_of_every_size_arrive() {
    let (_dir, from) = store();
    let entry = |n: usize| {
        let name = EntryName::new(format!("{n:0>200}")).expect("the name is valid");
        let kind = EntryKind::File;
        let id = blake3_of(n);
        (name, TreeEntry { kind, id })
    };
    let objects = [
        EncodedObject::blob(b""),
        EncodedObject::blob(b"small"),
        EncodedObject::blob(&noise(3 << 20)),
        EncodedObject::blob(&vec![0; 3 << 20]),
        EncodedObject::attachment(&noise(3 << 20)),
        (0..40_000).map(entry).collect::<Tree>().encode(),
    ];
    from.write_all(&objects).expect("the objects are written");
    let pack = sent(&from, objects.iter().map(EncodedObject::id).collect());

    let (_dir, to) = store();
    let new = receive(&to, &pack).expect("the objects arrive");
    assert_eq!(new, objects.len());
    for object in &objects {
        assert_eq!(
            to.read(object.id()).expect("the object arrived"),
            *object,
            "{} bytes",
            object.bytes().len()
        );
    }
    let new = receive(&to, &pack).expect("they can be sent again");
    assert_eq!(new, 0);
}

#[test]
fn invalid_objects_are_refused() {
    let (_dir, to) = store();
    let compress = |bytes: &[u8]| zstd::bulk::compress(bytes, 1).expect("the bytes compress");
    for content in [b"content".to_vec(), noise(3 << 20), vec![0; 3 << 20]] {
        let blob = EncodedObject::blob(&content);
        let entry = |id: ObjectId, compressed: &[u8]| {
            [&Pack::header(id, compressed.len() as u64)[..], compressed].concat()
        };
        let whole = compress(blob.bytes());
        let extended = [&whole[..], &compress(b"more")].concat();
        let unsized_ = zstd::encode_all(blob.bytes(), 1).expect("the bytes compress");
        for (case, pack) in [
            ("another object", entry(blake3_of(1), &whole)),
            ("more than the object", entry(blob.id(), &extended)),
            ("no size", entry(blob.id(), &unsized_)),
            ("not zstd", entry(blob.id(), blob.bytes())),
            ("half a frame", entry(blob.id(), &whole[..whole.len() / 2])),
            ("half an entry", {
                let mut pack = entry(blob.id(), &whole);
                pack.truncate(pack.len() / 2 + 20);
                pack
            }),
            ("half a header", entry(blob.id(), &whole)[..20].to_vec()),
        ] {
            receive(&to, &pack).expect_err(case);
            assert!(
                !to.contains(blob.id()).expect("the store answers"),
                "{case}"
            );
            let (_dir, holder) = store();
            holder
                .write_all(std::slice::from_ref(&blob))
                .expect("the blob is written");
            receive(&holder, &pack).expect_err("holding the object proves nothing");
        }
    }
}
