use std::fs;

use origin_os::Native;
use origin_shared::EncodedObject;

use super::WHOLE_MAX;
use crate::store::{Drafted, Store, StoreError};

/// Content too large to read or write whole, which zstd can't shrink below that
/// size.
fn large() -> Vec<u8> {
    let mut state = 1_u32;
    (0..WHOLE_MAX * 2)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_le_bytes()[3]
        })
        .collect()
}

/// Reads a blob to its end.
fn read(store: &Store<Native>, blob: &EncodedObject) -> Result<Vec<u8>, StoreError> {
    let mut reader = store.open_blob(blob.id())?.expect("the store has the blob");
    let mut content = Vec::new();
    while let Some(chunk) = reader.next_chunk()? {
        content.extend_from_slice(chunk);
    }
    Ok(content)
}

#[test]
fn large_files_are_stored_and_read_like_any_blob() {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("the store is created");
    let zeros = vec![0; large().len()];
    for content in [large(), zeros] {
        let blob = EncodedObject::blob(&content);
        let file = dir.path().join("file");
        fs::write(&file, &content).expect("the file is written");

        let batch = store.batch();
        let id = batch
            .write_file(&file, content.len() as u64)
            .expect("the file is staged");
        batch.commit().expect("the batch commits");

        assert_eq!(id, blob.id());
        assert!(
            read(&store, &blob).expect("the blob reads") == content,
            "in chunks"
        );
        assert!(
            store.read(id).expect("the blob reads") == blob,
            "and at once"
        );
    }
}

#[test]
fn a_large_blob_that_changed_is_caught_at_its_end() {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let mut store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("the store is created");
    let blob = EncodedObject::blob(&large());
    let mut other = large();
    other[0] ^= 1;

    let path = store.path(blob.id());
    let compressed = zstd::bulk::compress(EncodedObject::blob(&other).bytes(), 1);
    fs::write(&path, compressed.expect("the blob compresses")).expect("the object is replaced");
    assert!(matches!(read(&store, &blob), Err(StoreError::Corrupt(_))));

    let file = dir.path().join("file");
    fs::write(&file, &other).expect("the file is written");
    store.draft([(blob.id(), Drafted::File(file))]);
    assert!(matches!(read(&store, &blob), Err(StoreError::Edited(_))));
}
