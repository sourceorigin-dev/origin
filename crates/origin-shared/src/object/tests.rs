use super::*;
use crate::{ChangeId, Digest, RepoPath, TargetName, TreeId};

/// A tree with an entry of each kind, also used by the tree tests.
pub(crate) fn sample_tree() -> Tree {
    [
        ("b.txt", EntryKind::File, EncodedObject::blob(b"b").id()),
        ("a", EntryKind::Tree, Tree::default().encode().id()),
        (
            "run.sh",
            EntryKind::Executable,
            EncodedObject::blob(b"#!").id(),
        ),
    ]
    .into_iter()
    .map(|(name, kind, id)| {
        (
            EntryName::new(name).expect("the name is valid"),
            TreeEntry { kind, id },
        )
    })
    .collect()
}

fn id<T: From<ObjectId>>(seed: &str) -> T {
    EncodedObject::blob(seed.as_bytes()).id().into()
}

fn sample_revision() -> Revision {
    Revision {
        timestamp: Timestamp(0x0102_0304_0506_0708),
        work: crate::object::work::Work::Snapshot,
        change: ChangeId::from_bytes([7; 16]),
        predecessors: vec![id("old")],
        base: Base::Acceptance(id("main")),
        deps: vec![id("dep-1"), id("dep-2")],
        snapshot: TreeId::from(sample_tree().encode().id()),
        description: id("Add retries to fetch"),
        author: "user:alice".parse().expect("the text parses"),
    }
}

fn sample_statement() -> Statement {
    Statement {
        timestamp: Timestamp(0x0102_0304_0506_0708),
        subject: RecordId::Revision(sample_revision().encode().id().into()),
        kind: Kind::new("ci.test").expect("the name is valid"),
        verdict: Some(Verdict::Pass),
        issuer: "node:ci-1".parse().expect("the text parses"),
        inputs: Some(Inputs {
            paths: vec![
                RepoPath::new("src").expect("the path is valid"),
                RepoPath::root(),
            ],
            target_paths: Vec::new(),
            definition: Digest::of(b"cargo test"),
            toolchain: Digest::of(b"rustc 1.99.0"),
            external: false,
        }),
        payload: Some(id("log")),
        supersedes: None,
        promoted_from: Some(id("original")),
    }
}

/// A key that signs the same way in every run.
pub(crate) fn sample_key() -> NodeKey {
    NodeKey::from_bytes(&[42; 32])
}

pub(crate) fn sample_acceptance() -> Acceptance {
    AcceptanceBody {
        timestamp: Timestamp(0x0102_0304_0506_0708),
        target: TargetName::MAIN.id(),
        seq: 1,
        prev: Some(id("genesis")),
        state: TreeId::from(sample_tree().encode().id()),
        landed: vec![
            Source::Revision(sample_revision().encode().id().into()),
            Source::Target(id("overhaul")),
        ],
        evidence: vec![sample_statement().encode().id().into()],
        policy: Some(id("policy")),
    }
    .sign(&sample_key())
}

fn samples() -> [Object; 11] {
    use super::work::{Choice, Paths, Recipe, Step, Transfer, Work};
    let plan = |steps| {
        Object::Revision(Revision {
            work: Work::Plan(Box::new(Recipe {
                input: id("input"),
                digest: Digest::of(b"plan"),
                steps,
            })),
            ..sample_revision()
        })
    };
    let write = || work::Write {
        path: RepoPath::new("run.sh").expect("path"),
        entry: *sample_tree().get("run.sh").expect("file"),
    };
    let paths = |from: &str, to: &str| Paths {
        from: RepoPath::new(from).expect("path"),
        to: RepoPath::new(to).expect("path"),
    };
    [
        Object::Blob(b"hello\n".to_vec()),
        Object::Blob(Vec::new()),
        Object::Attachment(b"hello\n".to_vec()),
        Object::Tree(Tree::default()),
        Object::Tree(sample_tree()),
        Object::Revision(sample_revision()),
        Object::Statement(sample_statement()),
        Object::Acceptance(sample_acceptance()),
        plan(vec![
            Step::Write(write()),
            Step::Delete(RepoPath::new("deleted").expect("path")),
            Step::Rename(paths("old", "new")),
            Step::Move(Transfer {
                original: None,
                paths: paths("a", "b"),
                start: 5,
                count: 2,
                before: 257,
                replaced: 3,
                output: Some(work::Span {
                    start: 254,
                    count: 4,
                }),
            }),
        ]),
        plan(vec![Step::Resolve(Choice {
            path: RepoPath::new("lib.rs").expect("path"),
            id: Digest::of(b"conflict"),
            expected: Digest::of(b"marked"),
            offset: 513,
            length: 7,
        })]),
        plan(vec![Step::DeleteLines(write())]),
    ]
}

#[test]
fn objects_round_trip() {
    for object in samples() {
        let encoded = object.encode();
        assert_eq!(
            encoded.kind().expect("the object has a kind"),
            object.kind()
        );
        assert_eq!(encoded.decode().expect("the object decodes"), object);
        let verified = EncodedObject::verify(encoded.id(), encoded.bytes().to_vec())
            .expect("the signature verifies");
        assert_eq!(verified, encoded);
    }
}

/// Ids are the storage and wire format: changing the encoding changes
/// every id, so it must never happen by accident.
#[test]
fn encoding_is_stable() {
    let vectors = include_str!("vectors.txt").lines();
    assert_eq!(vectors.clone().count(), samples().len());
    for (sample, vector) in samples().into_iter().zip(vectors) {
        let encoded = sample.encode();
        let (id, bytes) = vector
            .split_once(' ')
            .expect("each vector holds an id and bytes");
        assert_eq!(encoded.id().to_hex(), id);
        assert_eq!(crate::id::hex::string(encoded.bytes()), bytes);
    }
    assert_eq!(
        crate::id::hex::string(&sample_key().public().to_bytes()),
        "01197f6b23e16c8532c6abc838facd5ea789be0c76b2920334039bfa8b3d368d61"
    );
}

#[test]
fn acceptances_verify_only_against_their_signer() {
    let acceptance = sample_acceptance();
    acceptance
        .verify(&sample_key().public())
        .expect("the signature verifies");
    let other = NodeKey::from_bytes(&[1; 32]);
    assert!(acceptance.verify(&other.public()).is_err());
    let public = sample_key().public();
    assert_eq!(
        public
            .to_string()
            .parse::<NodePublicKey>()
            .expect("the text parses"),
        public
    );
    assert!("ab".parse::<NodePublicKey>().is_err());

    let mut bytes = acceptance.encode().into_bytes();
    let tag = bytes.len() - ed25519_dalek::SIGNATURE_LENGTH - 1;
    bytes[tag] = 2;
    assert!(
        EncodedObject::hash(bytes.clone())
            .decode_as::<Acceptance>()
            .is_err()
    );
    bytes[tag] = 1;
    bytes[tag - 1] ^= 1;
    let tampered: Acceptance = EncodedObject::hash(bytes)
        .decode_as()
        .expect("the object decodes");
    assert_ne!(tampered.body().timestamp, acceptance.body().timestamp);
    assert!(tampered.verify(&sample_key().public()).is_err());
}

#[test]
fn decode_rejects_non_canonical_fields() {
    let encoded = sample_statement().encode();
    let decode = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = encoded.bytes().to_vec();
        edit(&mut bytes);
        EncodedObject::hash(bytes).decode_as::<Statement>()
    };
    assert_eq!(
        decode(&|bytes| bytes[1] = 9),
        Err(DecodeError::UnknownTag {
            field: "RecordId",
            tag: 9
        })
    );
    let external = encoded.bytes().len() - 8 - 2 * (1 + ObjectId::LEN) - 1 - 1;
    assert_eq!(
        decode(&|bytes| bytes[external] = 2),
        Err(DecodeError::UnknownTag {
            field: "bool",
            tag: 2
        })
    );
    assert_eq!(
        decode(&|bytes| bytes.push(0)),
        Err(DecodeError::TrailingBytes)
    );
    assert_eq!(
        decode(&|bytes| {
            bytes.pop();
        }),
        Err(DecodeError::Truncated)
    );
}

#[test]
fn paths_decode_only_in_canonical_form() {
    let mut bytes = Vec::new();
    Reader::write_str("/src/", &mut bytes);
    assert_eq!(
        RepoPath::read(&mut Reader::new(&bytes)),
        Err(DecodeError::NonCanonical("path"))
    );
}

#[test]
fn blob_from_reader_matches_blob() {
    let content = b"some file content";
    let read = EncodedObject::read_blob(&content[..], content.len()).expect("the blob reads");
    assert_eq!(read, EncodedObject::blob(content));
    assert_eq!(read.blob_content().expect("the object is a blob"), content);
}

#[test]
fn empty_encodings_are_errors() {
    let empty = EncodedObject::hash(Vec::new());
    assert_eq!(empty.decode(), Err(DecodeError::Truncated));
    assert_eq!(empty.blob_content(), Err(DecodeError::Truncated));
}

#[test]
fn verify_rejects_wrong_id() {
    let blob = EncodedObject::blob(b"a");
    let other = EncodedObject::blob(b"b");
    assert!(EncodedObject::verify(blob.id(), other.into_bytes()).is_err());
}

#[test]
fn typed_decoders_check_the_kind() {
    let blob = EncodedObject::blob(b"x");
    assert_eq!(
        blob.decode_as::<Tree>(),
        Err(DecodeError::WrongKind {
            expected: ObjectKind::Tree,
            actual: ObjectKind::Blob,
        })
    );
    let statement = sample_statement().encode();
    assert!(statement.decode_as::<Statement>().is_ok());
    assert!(statement.decode_as::<Revision>().is_err());
}

#[test]
fn distinguishes_new_recipe_versions_from_malformed_revisions() {
    let decode = |work: &[u8]| {
        let mut bytes = sample_revision().encode().into_bytes();
        bytes.pop();
        bytes.extend_from_slice(work);
        EncodedObject::hash(bytes).decode_as::<Revision>()
    };
    assert_eq!(decode(&[]), Err(DecodeError::Truncated));
    assert_eq!(decode(&[1]), Err(DecodeError::RetiredRecipe));
    assert_eq!(decode(&[2]), Err(DecodeError::Truncated));
    assert_eq!(decode(&[3]), Err(DecodeError::UnsupportedRecipeVersion(3)));
}
