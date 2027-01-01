use origin_os::Native;
use origin_shared::{EntryKind, EntryName, Record, Tree, TreeEntry};

use super::*;
use crate::tree::{Moves, OnConflict};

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
            hunks: Vec::new(),
            path: path("file"),
            written: Some(marked.id()),
        },
        Conflicted {
            hunks: Vec::new(),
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
        Err(StoreError::WithheldConflicts(subject)) if subject == statement.subject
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
        work: origin_shared::object::work::Work::Snapshot,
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
        hunks: Vec::new(),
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
fn newer_conflicts_replace_older_ones() {
    let older = Conflicts::new(vec![
        Conflicted {
            hunks: Vec::new(),
            path: path("a"),
            written: None,
        },
        Conflicted {
            hunks: Vec::new(),
            path: path("b"),
            written: None,
        },
    ]);
    let id = EncodedObject::blob(b"newer").id();
    let newer = Conflicts::new(vec![Conflicted {
        hunks: Vec::new(),
        path: path("b"),
        written: Some(id),
    }]);
    let mut both = older.with(newer);
    assert_eq!(
        both,
        Conflicts::new(vec![
            Conflicted {
                hunks: Vec::new(),
                path: path("a"),
                written: None,
            },
            Conflicted {
                hunks: Vec::new(),
                path: path("b"),
                written: Some(id),
            },
        ])
    );
    assert_eq!(both.resolve(&[path("a"), path("c")]), [path("a")]);
    assert_eq!(both.paths(), [path("b")]);
}

#[test]
fn overlapping_edits_merge_once_or_conflict_in_either_order() {
    for (base, left, right, expected) in [
        ("a\na\n", "a\n", "a\na\na\n", None),
        ("a\nb\n", "c\n", "a\nb\nb\n", None),
        ("x\na\nb\na\nb\n", "X\na\nb\n", "x\na\nb\n", None),
        ("a\nx\na\n", "a\n", "x\na\n", None),
        ("x\na\na\n", "a\n", "x\na\n", None),
        ("a\n", "x\na\na\n", "a\na\n", None),
        ("x\ny\na\na\n", "X\na\n", "x\ny\na\nZ\n", None),
        ("a\na\nold\n", "a\nX\n", "Y\na\nold\n", None),
        (
            "a\na\na\nb\nb\n",
            "X\na\na\nb\n",
            "a\na\na\nb\n",
            Some("X\na\na\nb\n"),
        ),
        (
            "a\na\na\na\na\n",
            "x1\nx2\na\na\na\ny1\ny2\ny3\n",
            "a\na\na\na\nZ\n",
            None,
        ),
        ("f\nt\n", "t\nt\n", "f\nf\n", Some("t\nf\n")),
        ("old\na\na\n", "a\nX\n", "old\na\nY\n", None),
        ("a\na\na\nb\n", "x\na\na\n", "y\na\na\nb\n", None),
        (
            "a\na\na\nb\n",
            "x\na\na\n",
            "x\na\na\nb\n",
            Some("x\na\na\n"),
        ),
        (
            "a\na\na\na\na\n",
            "x\na\nx\na\nx\n",
            "a\ny\na\na\na\n",
            Some("x\ny\nx\na\nx\n"),
        ),
        (
            "a\na\na\na\na\n",
            "x\na\nx\na\nx\n",
            "y\na\na\na\na\n",
            None,
        ),
        ("p\na\nb\nc\n", "P\nc\n", "P\na\n", None),
        ("a\nb\nc\n", "X\nY\nZ\nc\n", "X\nY\nZ\nB\n", None),
        ("a\nb\n", "x\nA\nb\n", "x\na\nb\n", Some("x\nA\nb\n")),
        ("a\nb\n", "x\nA\nb\n", "y\na\nb\n", None),
        ("a\nb\n", "A\nb\n", "A\nB\n", Some("A\nB\n")),
        ("a\nb\n", "a\nb", "a\nb\nc\n", None),
        ("a\nb\n", "a\n", "a\nB\n", None),
        ("a\n}\n}\n", "x\na\n}\n", "a\n}\n", Some("x\na\n}\n")),
        ("a\nb\n", "A\nX\nb\n", "a\nX\nB\n", None),
        ("a\n", "A\nx", "a\nx", Some("A\nx")),
        (
            "a\na\na\nb\n",
            "x\na\na\nB\n",
            "a\nx\na\nb\n",
            Some("x\nx\na\nB\n"),
        ),
        ("a\na\na\nb\n", "x\na\na\nB\n", "y\na\na\nb\n", None),
    ] {
        for (ours, theirs) in [(left, right), (right, left)] {
            let result = TextMerge::merge(
                base.as_bytes(),
                ours.as_bytes(),
                theirs.as_bytes(),
                lines::Render::None,
                [&[]; 3],
                Origin {
                    path: &path("file"),
                    entries: [None; 3],
                },
            );
            assert_eq!(
                result.content.as_deref(),
                expected.map(str::as_bytes),
                "{ours:?}, {theirs:?}"
            );
        }
    }
}

#[test]
fn an_interior_edit_keeps_the_insertion_at_the_far_edge_in_the_conflict() {
    let result = TextMerge::merge(
        b"a\nb\nc\n",
        b"A\nB\nX\nc\n",
        b"a\nY\nb\nZ\nc\n",
        lines::Render::Markers(["ours", "main"]),
        [&[]; 3],
        Origin {
            path: &path("file"),
            entries: [None; 3],
        },
    );
    assert_eq!(result.hunks[0].theirs, LineRange { start: 1, count: 4 });
    let id = result.hunks[0].id;
    let marked = format!(
        "<<<<<<< ours [origin:{id}]\nA\nB\nX\n=======\na\nY\nb\nZ\n>>>>>>> main [origin:{id}]\nc\n"
    );
    assert_eq!(result.content.as_deref(), Some(marked.as_bytes()));
}

#[test]
fn crossing_blocks_merge_as_one_without_absorbing_the_next_block() {
    let origin = Origin {
        path: &path("file"),
        entries: [None; 3],
    };
    let blocks = [0..3, 1..5, 3..6, 6..8].map(|span| ConflictHunk {
        id: origin.id(span.start),
        projection: None,
        base: (0..1).into(),
        ours: (0..1).into(),
        theirs: (0..1).into(),
        marked: Some(span.into()),
    });
    let result = TextMerge::merge(
        b"a\nb\nc\nd\ne\nf\ng\nh\n",
        b"A\nb\nc\nd\ne\nf\ng\nh\n",
        b"a\nb\nc\nd\ne\nF\ng\nh\n",
        lines::Render::None,
        [&blocks; 3],
        origin,
    );
    assert_eq!(result.hunks.len(), 1);
    assert_eq!(result.hunks[0].base, (0..6).into());
}

#[test]
fn identical_conflicts_keep_their_ids_through_reordering_and_partial_edits() {
    let path = path("src/a");
    let origin = Origin {
        path: &path,
        entries: [None; 3],
    };
    let mut entry = Conflicted {
        path: path.clone(),
        written: None,
        hunks: vec![],
    };
    let mut blocks = Vec::new();
    for i in 0..5 {
        let id = origin.id(i);
        let mut bytes = Vec::new();
        Conflicts::write_markers(&mut bytes, b"x", b"y", ["ours", "main"], id);
        blocks.push(bytes);
        let source = (i..i + 1).into();
        entry.hunks.push(ConflictHunk {
            id,
            projection: None,
            base: source,
            ours: source,
            theirs: source,
            marked: Some((5 * i..5 * i + 5).into()),
        });
    }
    let old = blocks.concat();
    for mask in 0..32 {
        for shift in 0..5 {
            let mut edited = Vec::new();
            let mut expected = Vec::new();
            for i in (0..5)
                .map(|i| (i + shift) % 5)
                .rev()
                .filter(|i| mask & (1 << i) != 0)
            {
                let start = Conflicts::lines(&edited).count();
                edited.extend_from_slice(&blocks[i]);
                expected.push(ConflictHunk {
                    marked: Some((start..start + 5).into()),
                    ..entry.hunks[i]
                });
            }
            let mut draft = entry.clone();
            draft.relocate(&old, &edited, Match::Boundaries);
            assert_eq!(draft.hunks, expected);
            edited
                .iter_mut()
                .filter(|b| **b == b'x')
                .for_each(|b| *b = b'z');
            draft.relocate(&old, &edited, Match::Boundaries);
            assert_eq!(draft.hunks, expected);
            draft.relocate(&old, &edited, Match::IntactBlock);
            assert_eq!(draft.hunks, Vec::<ConflictHunk>::new());
        }
    }
    for ambiguous in [
        blocks[0].repeat(2),
        Conflicts::lines(&blocks[0])
            .next()
            .expect("opening marker")
            .to_vec(),
    ] {
        let mut draft = entry.clone();
        draft.relocate(&old, &ambiguous, Match::Boundaries);
        assert_eq!(draft.hunks.len(), 1);
        assert_eq!(draft.hunks[0].marked, None);
    }
}

#[test]
fn carrying_both_inputs_matches_relocating_the_stored_result() {
    use crate::test_repo::{Repo, build};
    let repo = Repo::new("");
    let store = &repo.store;
    let snapshot = |text: &str| {
        store
            .write_all(&[EncodedObject::blob(text.as_bytes())])
            .expect("write fixture");
        build(store, &[("file", text)])
    };
    let empty = Conflicts::default();
    let still = Moves::default();
    let base = snapshot("one\nmid\ntwo\n");
    let side = |values: [&str; 2]| {
        let [a, b] = values.map(snapshot);
        let merge = store
            .merge_moved(
                Some(base),
                [a, b],
                [&still; 2],
                OnConflict::Mark(["left", "right"], [&empty; 3]),
            )
            .expect("mark one block");
        store.write_all(&merge.objects).expect("write side");
        merge
    };
    let a = side(["x\nmid\ntwo\n", "y\nmid\ntwo\n"]);
    let b = side(["one\nmid\nx\n", "one\nmid\ny\n"]);
    for (left, right) in [(&a, &b), (&b, &a)] {
        let merge = store
            .merge_moved(
                Some(base),
                [left.tree, right.tree],
                [&still; 2],
                OnConflict::Mark(["l", "r"], [&empty, &left.conflicts, &right.conflicts]),
            )
            .expect("merge sides");
        store.write_all(&merge.objects).expect("write output");
        assert!(merge.conflicts.is_empty());
        assert_eq!(merge.locations.len(), 1);
        for input in [left, right] {
            let carried = input
                .conflicts
                .clone()
                .carry(store, &merge, &empty)
                .expect("carry");
            assert_eq!(
                carried,
                input
                    .conflicts
                    .clone()
                    .after_edit(store, merge.tree)
                    .expect("relocate")
            );
            let hunk = carried.hunks().next().expect("survives").1[0];
            assert_eq!(
                hunk.marked.expect("range").start,
                if hunk.base.start == 1 { 1 } else { 7 }
            );
        }
    }
}

#[cfg(feature = "rust")]
#[test]
fn rust_additions_preserve_bytes_and_fall_back_on_uncertainty() {
    let repo = crate::test_repo::Repo::new("");
    let empty = Conflicts::default();
    let verify = |path: &str, before: &str, after: &str, a: &str, b: &str, clean: bool| {
        let tree = |text: &str| repo.files(&[(path, &format!("{before}{text}{after}"))]);
        let base = tree("");
        let [left, right] = [a, b].map(tree);
        let expected = tree(&format!("{}{}", a.min(b), a.max(b)));
        for (one, two) in [(left, right), (right, left)] {
            let store = &repo.store;
            let queued = store.merge(Some(base), one, two).expect("queue");
            let marked = store
                .merge_moved(
                    Some(base),
                    [one, two],
                    [&Moves::default(); 2],
                    OnConflict::Mark(["a", "b"], [&empty; 3]),
                )
                .expect("workspace");
            assert_eq!(queued.conflicts.is_empty(), clean, "{before}{a}{b}{after}");
            assert_eq!(marked.conflicts.is_empty(), clean);
            if clean {
                assert_eq!(queued.tree, expected);
                assert_eq!(marked.tree, expected);
                let ancestor = store
                    .merge_bases(Some(base), [one, two], [&Moves::default(); 2])
                    .expect("merge bases");
                assert!(!ancestor.conflicts.is_empty());
            } else {
                let first = |c: &Conflicts| c.hunks().next().expect("overlap").1[0];
                assert_eq!(first(&queued.conflicts).id, first(&marked.conflicts).id);
                assert!(first(&marked.conflicts).marked.is_some());
            }
        }
    };
    for nl in ["\n", "\r\n"] {
        let a = format!("    pub a: u8,{nl}");
        let b = format!("    pub b: Vec<u8>,{nl}    c: bool,{nl}");
        for pos in 0..=3 {
            let fields = ["i: usize,", "j: u32,", "k: bool,"].map(|s| format!("{s}{nl}"));
            let before = format!("pub struct S {{{nl}{}", fields[..pos].concat());
            let after = format!("{}}}{nl}fn other() {{}}", fields[pos..].concat());
            verify("src/lib.rs", &before, &after, &a, &b, true);
            verify("src/lib.txt", &before, &after, &a, &b, false);
            verify(
                "src/lib.rs",
                &before,
                &after,
                &a,
                &format!("    pub a: u16,{nl}"),
                false,
            );
        }
    }
    for (before, after, a, b, clean) in [
        (
            "fn f() {}\n",
            "type Count = u32;\n",
            "fn g() {}\n",
            "pub fn h() {}\n",
            true,
        ),
        (
            "",
            "struct S;\n",
            "use std::io::Read;\n",
            "use std::fmt::Write;\n",
            true,
        ),
        (
            "",
            "struct S;\n",
            "use std::io::Write;\n",
            "use std::fmt::Write;\n",
            false,
        ),
        (
            "",
            "struct S;\n",
            "use std::io::*;\n",
            "use std::fmt::Write;\n",
            false,
        ),
        (
            "",
            "struct S;\n",
            "enum Mode { On }\n",
            "struct Config;\n",
            true,
        ),
        ("", "struct S;\n", "fn S() {}\n", "fn b() {}\n", false),
        (
            "",
            "struct S;\n",
            "fn café() {}\n",
            "fn cafe\u{301}() {}\n",
            false,
        ),
        (
            "/// existing\n",
            "fn f() {}\n",
            "fn a() {}\n",
            "fn b() {}\n",
            false,
        ),
        (
            "struct S;\nimpl S {\n",
            "}\n",
            "fn a(&self) {}\n",
            "fn b(&self) {}\n",
            true,
        ),
        (
            "impl S {\n",
            "fn a() {}\n}\n",
            "fn a(&self) {}\n",
            "fn b() {}\n",
            false,
        ),
        (
            "impl T for S {\n",
            "}\n",
            "fn a() {}\n",
            "fn b() {}\n",
            false,
        ),
        ("fn outer() {\n", "}\n", "fn a() {}\n", "fn b() {}\n", false),
    ] {
        verify("s.rs", before, after, a, b, clean);
    }
    let prefix = "fn f() { let _ = 1; }\n".repeat(100);
    verify(
        "s.rs",
        &format!("{prefix}/// Record\nstruct S {{\n"),
        "    /// Stable key\n    key: usize,\n}\n",
        "a: u32,\n",
        "b: bool,\n",
        true,
    );
    verify(
        "s.rs",
        "struct S {\n    /// Stable key\n",
        "    key: usize,\n}\n",
        "a: u32,\n",
        "b: bool,\n",
        false,
    );
    verify(
        "s.rs",
        "struct S {\n",
        "}\n",
        &format!("a: {}u32,\n", "&".repeat(512)),
        "b: bool,\n",
        false,
    );
    for (before, after) in [
        ("#[repr(C)]\nstruct S {\n", "}\n"),
        ("struct S {\n", "a: u8,\n}\n"),
        ("enum S {\n", "}\n"),
        ("macro_call! {\n", "}\n"),
        ("const S: &str = r#\"\n", "\"#;\n"),
        ("struct S {\n", ""),
    ] {
        verify("s.rs", before, after, "a: u32,\n", "b: bool,\n", false);
    }
    for field in [
        "_: u32,\n",
        "a: u32\n",
        "a: u32, // note\n",
        "#[cfg(test)] a: u8,\n",
        "a: u32, c: u8,\n",
    ] {
        verify("s.rs", "struct S {\n", "}\n", field, "b: bool,\n", false);
    }
}
