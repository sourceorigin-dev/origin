use origin_os::Native;
use origin_shared::{EntryKind, EntryName, Record, Tree, TreeEntry};

use super::*;

fn path(path: &str) -> RepoPath {
    RepoPath::new(path).expect("`RepoPath::new(path)` succeeds")
}

#[test]
fn a_path_resolves_once_its_entry_changes() {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    let marked = EncodedObject::blob(b"<<<<<<< a\nours\n=======\ntheirs\n>>>>>>> b\n");
    let resolved = EncodedObject::blob(b"Heading\n=======\nresolved\n");
    let snapshot = |file: &EncodedObject| {
        let mut tree = Tree::default();
        tree.insert(
            EntryName::new("file").expect("`EntryName::new()` succeeds"),
            TreeEntry {
                kind: EntryKind::File,
                id: file.id(),
            },
        );
        let tree = tree.encode();
        store
            .write_all(&[file.clone(), tree.clone()])
            .expect("`write_all(&[file.clone(), tree.clone()])` succeeds");
        TreeId::from(tree.id())
    };
    let conflicts = Conflicts::new(vec![
        Conflicted {
            path: path("file"),
            written: Some(marked.id()),
        },
        Conflicted {
            path: path("removed"),
            written: None,
        },
    ]);
    let (payload, statement) = conflicts.statement(
        origin_shared::Timestamp(0),
        RecordId::Snapshot(snapshot(&marked)),
        "user:ada".parse().expect("`parse()` succeeds"),
        None,
    );
    assert!(matches!(
        Conflicts::listed(&store, &statement),
        Err(StoreError::NotFound(id)) if id == payload.id()
    ));
    store
        .write_all(&[payload])
        .expect("`write_all(&[payload])` succeeds");
    assert_eq!(
        Conflicts::listed(&store, &statement)
            .expect("`Conflicts::listed(&store, &statement)` succeeds"),
        conflicts
    );

    let unchanged = conflicts.clone().remaining(&store, snapshot(&marked));
    assert_eq!(unchanged.expect("`unchanged` succeeds"), conflicts);
    let remaining = conflicts
        .remaining(&store, snapshot(&resolved))
        .expect("`remaining(&store, snapshot(&resolved))` succeeds");
    assert_eq!(remaining.paths(), [path("removed")]);
}

#[test]
fn only_the_authors_conflicts_leave_a_revision_unresolved() {
    let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("`init()` succeeds");
    let tree = Tree::default().encode();
    store
        .write_all(std::slice::from_ref(&tree))
        .expect("`write_all(std::slice::from_ref(&tree))` succeeds");
    let revision = |author: &str| Revision {
        timestamp: origin_shared::Timestamp(0),
        change: origin_shared::ChangeId::from_bytes([1; 16]),
        predecessors: Vec::new(),
        base: origin_shared::Base::Acceptance(EncodedObject::blob(b"base").id().into()),
        deps: Vec::new(),
        snapshot: tree.id().into(),
        description: EncodedObject::blob(b"").id().into(),
        author: author.parse().expect("`parse()` succeeds"),
    };
    let subject = RecordId::Revision(revision("user:ada").encode().id().into());
    let conflicts = Conflicts::new(vec![Conflicted {
        path: path("file"),
        written: None,
    }]);
    let claims = |kind: Kind, issuer: &str| {
        let (payload, statement) = conflicts.statement(
            origin_shared::Timestamp(0),
            subject,
            issuer.parse().expect("`parse()` succeeds"),
            None,
        );
        let statement = Statement { kind, ..statement };
        store
            .write_all(&[payload])
            .expect("`write_all(&[payload])` succeeds");
        let id = statement.encode().id().into();
        [store
            .claim(id, statement)
            .expect("`claim(id, statement)` succeeds")
            .expect("`claim(id, statement)` yields a value")]
    };
    let ada = revision("user:ada");
    assert_eq!(
        Conflicts::of(&store, &claims(Kind::CONFLICT, "user:ada"), &ada)
            .expect("`Conflicts::of()` succeeds"),
        conflicts
    );
    assert!(
        Conflicts::of(&store, &claims(Kind::CONFLICT, "user:eve"), &ada)
            .expect("`Conflicts::of()` succeeds")
            .is_empty()
    );
    let worker = revision("node:worker");
    assert_eq!(
        Conflicts::of(&store, &claims(Kind::CONFLICT, "node:worker"), &worker)
            .expect("the worker's unresolved paths are read"),
        conflicts
    );
    assert!(
        Conflicts::of(&store, &claims(Kind::BLOCKED, "node:worker"), &worker)
            .expect("`Conflicts::of()` succeeds")
            .is_empty()
    );
}

#[test]
fn marks_both_sides() {
    let marked = Conflicts::mark(b"ours\n", b"theirs", ["a", "b"])
        .expect("`Conflicts::mark()` yields a value");
    assert_eq!(
        String::from_utf8(marked).expect("`String::from_utf8(marked)` succeeds"),
        "<<<<<<< a\nours\n=======\ntheirs\n>>>>>>> b\n"
    );
    assert_eq!(
        Conflicts::mark(b"", b"kept\n", ["a", "b"]).expect("`Conflicts::mark()` yields a value"),
        b"<<<<<<< a\n=======\nkept\n>>>>>>> b\n",
        "a removed side is empty"
    );
    assert_eq!(Conflicts::mark(b"\0binary", b"text", ["a", "b"]), None);
}

#[test]
fn text_merges_keep_the_line_endings_and_uncontested_edits() {
    let labels = Some(["left", "right"]);
    let merged = Conflicts::merge_text([b"a\r\nb\nc", b"A\r\nb\nc", b"a\r\nb\nC"], labels);
    assert_eq!(merged, (b"A\r\nb\nC".to_vec(), false));
    let inputs: [&[u8]; 3] = [b"a\nb\nc\n", b"a\nb\nleft\n", b"A\nb\nright\n"];
    assert_eq!(
        Conflicts::merge_text(inputs, None),
        (b"A\nb\nleft\n".to_vec(), true)
    );
    let merged = Conflicts::merge_text(inputs, labels);
    assert_eq!(
        merged,
        (
            b"A\nb\n<<<<<<< left\nleft\n=======\nright\n>>>>>>> right\n".to_vec(),
            true
        )
    );
}

#[test]
fn ambiguous_braces_cannot_disappear_or_double_in_a_clean_merge() {
    let labels = Some(["left", "right"]);
    let (_, conflict) = Conflicts::merge_text(
        [
            b"}\n}\ne\ne\nb\n",
            b"}\n}\n}\ne\ne\nb\n",
            b"}\n}\n}\ne\nb\n",
        ],
        labels,
    );
    assert!(conflict);
    let kept = b"a\n}\na\nf\n";
    let (merged, conflict) = Conflicts::merge_text([b"}\na\n}\nf\n", kept, b"a\n}\nf\n"], labels);
    assert!(conflict || merged == kept);
}

#[test]
fn moving_the_same_command_to_different_places_needs_review() {
    let base = "setup\nkeep\npublish\nbuild\ntest\nlint\npackage\nsign\n";
    let moved = "setup\nkeep\nbuild\ntest\npublish\nlint\npackage\nsign\n";
    let end = "setup\nkeep\nbuild\ntest\nlint\npackage\nsign\npublish\n";
    for (left, right) in [
        (moved.to_owned(), end.to_owned()),
        (
            moved.replace("setup", "configure"),
            end.replace("setup", "configure"),
        ),
        (
            format!("{moved}publish\n"),
            end.replace("setup", "configure"),
        ),
        (
            format!("publish\n{moved}"),
            end.replace("package", "publish\npackage"),
        ),
    ] {
        let inputs = [base.as_bytes(), left.as_bytes(), right.as_bytes()];
        assert!(Conflicts::merge_text(inputs, None).1);
    }
}

#[test]
fn moving_closing_lines_conflicts_with_removing_their_block() {
    let check = |base: &[u8], moved: &[u8], unwrapped: &[u8]| {
        assert!(Conflicts::merge_text([base, moved, unwrapped], None).1);
    };
    check(
        b"setup\nprepare\nif ready; then\nif also; then\nbuild\nfi\nfi\ntest\nlint\ncheck\npackage\n",
        b"configure\nprepare\nif ready; then\nif also; then\nbuild\ntest\nlint\ncheck\nfi\nfi\npackage\n",
        b"setup\nprepare\nbuild\ntest\nlint\ncheck\npackage\n",
    );
    check(
        b"if ready; then\nbuild\nfi\ntest\nlint\npackage\nif more; then\nfinish\nfi\n",
        b"if ready; then\nbuild\n# run tests\ntest\nlint\nverify\nfi\npackage\nif more; then\nfinish\nfi\n",
        b"build\n# run tests\ntest\nlint\npackage\nif more; then\nfinish\nfi\n",
    );
}
