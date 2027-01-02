//! Benchmarks encoding, hashing and signing objects.

use std::hint::black_box;

use origin_bench::{Bench, KIB, MIB, suite};
use origin_shared::{
    AcceptanceBody, Base, ChangeId, Digest, EncodedObject, EntryKind, EntryName, Inputs, Kind,
    NodeKey, Object, ObjectId, Record, RecordId, RepoPath, Revision, Source, Statement, TargetName,
    Tree, TreeEntry, Verdict,
};

suite!("object":
    hash_blob[4 * KIB, MIB, 64 * MIB],
    encode_tree[16, 1024],
    decode_tree[16, 1024],
    encode_statement,
    decode_statement,
    encode_revision,
    sign_acceptance,
    verify_acceptance,
);

/// Times hashing a blob of `len` bytes, as snapshotting a changed
/// file does.
fn hash_blob(bench: &mut Bench<'_>, len: u32) {
    let content = vec![0xa5_u8; len as usize];
    bench
        .bytes(len)
        .run(|| EncodedObject::blob(black_box(&content)));
}

fn tree(len: u32) -> Tree {
    (0..len)
        .map(|i| {
            let name = EntryName::new(format!("file-{i:06}.rs")).expect("the name is valid");
            let id = EncodedObject::blob(&i.to_le_bytes()).id();
            let entry = TreeEntry {
                kind: EntryKind::File,
                id,
            };
            (name, entry)
        })
        .collect()
}

/// Times encoding and hashing a tree of `len` entries.
fn encode_tree(bench: &mut Bench<'_>, len: u32) {
    let tree = Object::Tree(tree(len));
    bench.run(|| black_box(&tree).encode());
}

/// Times decoding a tree of `len` entries, as every tree read does.
fn decode_tree(bench: &mut Bench<'_>, len: u32) {
    let encoded = Object::Tree(tree(len)).encode();
    bench.run(|| {
        black_box(&encoded)
            .decode_as::<Tree>()
            .expect("the object decodes")
    });
}

/// Builds an id of any type by hashing `seed` as a blob.
fn id<T: From<ObjectId>>(seed: &str) -> T {
    EncodedObject::blob(seed.as_bytes()).id().into()
}

/// Builds a CI result with declared inputs, the most common statement.
fn statement() -> Statement {
    Statement {
        timestamp: origin_shared::Timestamp(0),
        subject: RecordId::Revision(id("revision")),
        kind: Kind::new("ci.test").expect("the name is valid"),
        verdict: Some(Verdict::Pass),
        issuer: "node:ci-1".parse().expect("the text parses"),
        inputs: Some(Inputs {
            paths: ["src", "Cargo.toml", "Cargo.lock"]
                .map(|path| RepoPath::new(path).expect("the name is valid"))
                .into(),
            target_paths: Vec::new(),
            definition: Digest::of(b"cargo test"),
            toolchain: Digest::of(b"rustc 1.99.0"),
            external: false,
        }),
        payload: Some(id("log")),
        supersedes: None,
        promoted_from: None,
    }
}

/// Times encoding and hashing a statement.
fn encode_statement(bench: &mut Bench<'_>) {
    let statement = statement();
    bench.run(|| black_box(&statement).encode());
}

/// Times decoding a statement, as every statement read does.
fn decode_statement(bench: &mut Bench<'_>) {
    let encoded = statement().encode();
    bench.run(|| {
        black_box(&encoded)
            .decode_as::<Statement>()
            .expect("the object decodes")
    });
}

/// Times encoding and hashing a revision.
fn encode_revision(bench: &mut Bench<'_>) {
    let revision = Revision {
        timestamp: origin_shared::Timestamp(0),
        change: ChangeId::from_bytes([7; 16]),
        predecessors: vec![id("old")],
        base: Base::Acceptance(id("main")),
        deps: Vec::new(),
        snapshot: id("tree"),
        description: id("description"),
        author: "user:alice".parse().expect("the text parses"),
    };
    bench.run(|| black_box(&revision).encode());
}

fn acceptance() -> AcceptanceBody {
    AcceptanceBody {
        timestamp: origin_shared::Timestamp(0),
        target: TargetName::MAIN.id(),
        seq: 41,
        prev: Some(id("prev")),
        state: id("tree"),
        landed: vec![Source::Revision(id("revision"))],
        evidence: vec![statement().encode().id().into()],
        policy: Some(id("policy")),
    }
}

/// Times signing an acceptance. A target's authority signs one per
/// landing.
fn sign_acceptance(bench: &mut Bench<'_>) {
    let key = NodeKey::from_bytes(&[42; 32]);
    let body = acceptance();
    bench.run(|| black_box(&body).clone().sign(&key));
}

/// Times verifying an acceptance. A fetch verifies each acceptance
/// of every chain it brings.
fn verify_acceptance(bench: &mut Bench<'_>) {
    let key = NodeKey::from_bytes(&[42; 32]);
    let public = key.public();
    let acceptance = acceptance().sign(&key);
    bench.run(|| {
        black_box(&acceptance)
            .verify(&public)
            .expect("the signature verifies");
    });
}
