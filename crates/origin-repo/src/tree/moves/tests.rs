use origin_os::Native;
use origin_shared::object::work::Span;
use origin_shared::{EntryKind, Record as _, Tree};

use super::*;
use crate::conflict::Conflicted;
use crate::tree::{Merge, OnConflict};

/// A repeatable source of small numbers.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).expect("a small number")
    }
}

/// A line, with the text it had in the base, if any, to follow it by.
#[derive(Clone)]
struct Line {
    origin: Option<String>,
    text: String,
}

/// Files whose lines are followed through every edit.
#[derive(Clone, Default)]
struct Files(BTreeMap<String, Vec<Line>>);

impl Files {
    fn new(random: &mut Random) -> Self {
        let file = |name: &str, len| {
            let line = |i| Line {
                origin: Some(format!("{name}{i}")),
                text: format!("{name}{i}"),
            };
            (name.to_owned(), (0..len).map(line).collect())
        };
        Self(
            ["a", "b", "c"]
                .map(|name| file(name, 1 + random.below(4)))
                .into(),
        )
    }

    fn write(&self, store: &Store<Native>) -> TreeId {
        let empty = Tree::default().encode();
        let mut merge = Merge::clean(empty.id().into());
        store.write_all(&[empty]).expect("write the empty tree");
        let mut edits = BTreeMap::new();
        for (path, lines) in &self.0 {
            let mut text = String::new();
            for line in lines {
                text.push_str(&line.text);
                text.push('\n');
            }
            let blob = merge.blob(EntryKind::File, text.as_bytes());
            edits.insert(path.parse().expect("a path"), Some(blob));
        }
        let merge = merge.finish(store, edits).expect("read the empty tree");
        let merge = merge.expect("no path is both a file and a directory");
        store.write_all(&merge.objects).expect("write the files");
        merge.tree
    }

    /// Makes one random change: edits, deletes or inserts lines, moves some or
    /// renames a file, sometimes over another. Returns what moved. `tag` makes
    /// new texts and paths unique.
    fn change(&mut self, random: &mut Random, tag: &str) -> Moves {
        let names: Vec<_> = self.0.keys().cloned().collect();
        let from = names[random.below(names.len())].clone();
        let lines = self.0.get_mut(&from).expect("the file is there");
        let path = |name: &str| name.parse().expect("a path");
        let step = if lines.is_empty() { 4 } else { random.below(7) };
        let at = random.below(lines.len().max(1));
        let end = (at + 1 + random.below(3)).min(lines.len());
        let new = Line {
            origin: None,
            text: format!("new {tag}"),
        };
        match step {
            0 => {
                for (i, line) in lines[at..end].iter_mut().enumerate() {
                    line.text = format!("edit {tag} {i}");
                }
            }
            1 => drop(lines.drain(at..end)),
            2 | 3 => {
                let count = 1 + random.below((lines.len() - at).min(4));
                let block: Vec<_> = lines.drain(at..at + count).collect();
                let to = names[random.below(names.len())].clone();
                let lines = self.0.get_mut(&to).expect("the file is there");
                let gap = random.below(lines.len() + 1);
                lines.splice(gap..gap, block);
                return Moves::from(Transfer {
                    paths: Paths {
                        from: path(&from),
                        to: path(&to),
                    },
                    source: Span::from(at..at + count),
                    output: Span::from(gap..gap + count),
                });
            }
            4 => lines.insert(at, new),
            5 => {
                lines[at].text = format!("edit {tag}");
                lines.insert(at + random.below(2), new);
            }
            _ => {
                let lines = self.0.remove(&from).expect("the file is there");
                let to = match self.0.keys().nth(random.below(6)) {
                    Some(replaced) => replaced.clone(),
                    None => format!("file {tag}"),
                };
                self.0.insert(to.clone(), lines);
                return Moves::from(Paths {
                    from: path(&from),
                    to: path(&to),
                });
            }
        }
        Moves::default()
    }

    fn lines(&self) -> impl Iterator<Item = (&str, &str)> {
        let files = self.0.iter();
        files.flat_map(|(path, lines)| lines.iter().map(|line| (path.as_str(), line.text.as_str())))
    }

    /// Finds the line that had the text `origin` in the base, and its file.
    fn find(&self, origin: &str) -> Option<(&str, &Line)> {
        self.0.iter().find_map(|(path, lines)| {
            let mut lines = lines.iter();
            let line = lines.find(|line| line.origin.as_deref() == Some(origin))?;
            Some((path.as_str(), line))
        })
    }

    /// Returns these files as a base to follow lines from.
    fn as_base(&self) -> Self {
        let mut files = self.clone();
        for line in files.0.values_mut().flatten() {
            line.origin = Some(line.text.clone());
        }
        files
    }

    /// Returns the text in `other` of the line that is `text` in a merge of
    /// both, if it is there.
    fn origin_in(&self, other: &Self, text: &str) -> Option<String> {
        if other.0.values().flatten().any(|line| line.text == text) {
            return Some(text.to_owned());
        }
        let line = self.0.values().flatten().find(|line| line.text == text)?;
        Some(other.find(line.origin.as_ref()?)?.1.text.clone())
    }

    /// Returns the sorted lines a merge of `sides` must have, or `None` if
    /// both changed one line and a person must choose.
    fn merged(&self, sides: [&Self; 2]) -> Option<Vec<String>> {
        let mut texts = Vec::new();
        for Line { text: old, .. } in self.0.values().flatten() {
            match sides.map(|side| Some(side.find(old)?.1)) {
                [None, None] => {}
                [Some(kept), None] | [None, Some(kept)] if kept.text == *old => {}
                [Some(a), Some(b)] if [&a.text, &b.text].contains(&old) => {
                    texts.push(if a.text == *old { &b.text } else { &a.text }.clone());
                }
                _ => return None,
            }
        }
        let new = sides.iter().flat_map(|side| side.0.values().flatten());
        texts.extend(
            new.filter(|line| line.origin.is_none())
                .map(|line| line.text.clone()),
        );
        texts.sort();
        Some(texts)
    }
}

/// A version of some files, stored, with what moved since the base.
struct Version {
    files: Files,
    tree: TreeId,
    moves: Moves,
}

impl Version {
    /// Makes one to six random changes to `base`, stored as `tree`.
    fn random(
        store: &Store<Native>,
        random: &mut Random,
        (base, tree): (&Files, TreeId),
        side: &str,
    ) -> Self {
        let (mut files, mut at, mut parts) = (base.clone(), tree, Vec::new());
        let together = random.below(2) == 0;
        for i in 0..=random.below(6) {
            let step = files.change(random, &format!("{side} {i}"));
            let next = files.write(store);
            parts.push(([at, next], step));
            if !together {
                let moves = store.join_moves(parts).expect("read the files");
                parts = vec![([tree, next], moves)];
            }
            at = next;
        }
        Self {
            files,
            tree: at,
            moves: store.join_moves(parts).expect("read the files"),
        }
    }

    /// Merges two versions of `base`, stored as `tree`. If that is clean,
    /// checks the merged lines, the files of the unedited ones unless a side
    /// renamed any, and that the order of the versions changes nothing. Then
    /// returns the lines of the merge followed from the second version, with
    /// what the first moved since. For every third seed, `base` has a conflict
    /// that both versions resolved.
    fn merge(
        store: &Store<Native>,
        (base, tree): (&Files, TreeId),
        [ours, theirs]: [&Self; 2],
        seed: u64,
    ) -> Option<Self> {
        let [mut resolved, none] = [Conflicts::default(), Conflicts::default()];
        if seed.is_multiple_of(3) {
            resolved.push_unsorted(Conflicted {
                path: "c".parse().expect("a path"),
                written: None,
                hunks: Vec::new(),
            });
        }
        let mode = OnConflict::Mark(["ours", "theirs"], [&resolved, &none, &none]);
        let merge = |[a, b]: [&Self; 2]| {
            let moves = [&a.moves, &b.moves];
            let merge = store.merge_moved(Some(tree), [a.tree, b.tree], moves, mode);
            merge.expect("read the files")
        };
        let merged = merge([ours, theirs]);
        let swapped = merge([theirs, ours]);
        assert_eq!(
            merged.conflicts.is_empty(),
            swapped.conflicts.is_empty(),
            "seed {seed}"
        );
        if !merged.conflicts.is_empty() {
            return None;
        }
        assert_eq!(merged.tree, swapped.tree, "seed {seed}");
        store.write_all(&merged.objects).expect("write the merge");
        let mut files = Files::default();
        let empty = files.write(store);
        for change in store.diff(empty, merged.tree).expect("read the merge") {
            let entry = change.new.expect("a file");
            let bytes = store.try_blob(entry.id).expect("read a file");
            let text = String::from_utf8(bytes.expect("the file is stored")).expect("text");
            let line = |text: &str| Line {
                origin: ours.files.origin_in(&theirs.files, text),
                text: text.to_owned(),
            };
            let lines = text.lines().map(line).collect();
            files.0.insert(change.path.to_string(), lines);
        }
        let mut lines: Vec<_> = files.lines().map(|(_, text)| text.to_owned()).collect();
        lines.sort();
        let sides = [&ours.files, &theirs.files];
        assert_eq!(Some(lines), base.merged(sides), "seed {seed}");
        let kept = |side: &Self| side.moves.renames == Renames::default();
        for (path, line) in base.lines().filter(|_| kept(ours) && kept(theirs)) {
            let Some((found, _)) = files.lines().find(|(_, text)| *text == line) else {
                continue;
            };
            let mut paths = sides.iter().filter_map(|side| Some(side.find(line)?.0));
            let moved = paths.find(|moved| *moved != path);
            assert_eq!(found, moved.unwrap_or(path), "seed {seed}: {line}");
        }
        let [moves, _] = merged.moves;
        Some(Self {
            files,
            tree: merged.tree,
            moves,
        })
    }
}

fn store() -> (tempfile::TempDir, Store<Native>) {
    let dir = tempfile::tempdir().expect("a directory");
    let store = Store::new(dir.path().join(".origin"), Native::default());
    store.init().expect("a new store");
    (dir, store)
}

#[test]
fn blocks_that_share_lines_are_joined() {
    let path = |path| RepoPath::new(path).expect("a path");
    let block = |lines: Range<usize>, to, at| {
        Moves::from(Transfer {
            paths: Paths {
                from: path("src"),
                to: path(to),
            },
            output: (at..at + lines.len()).into(),
            source: lines.into(),
        })
    };
    let (short, long) = (block(1..2, "dst", 0), block(1..3, "dst", 0));
    assert_eq!(short.clone().with(long.clone()), long);
    assert_eq!(long.clone().with(short), long);

    let disputed = |a: &Moves, b: &Moves| a.disputed(b).count();
    assert_eq!(disputed(&long, &block(2..4, "other", 0)), 1);
    assert_eq!(disputed(&long, &block(1..2, "other", 0)), 1);

    let apart = block(0..2, "dst", 0).with(block(4..6, "dst", 4));
    assert_eq!(apart.with(block(1..5, "dst", 1)), block(0..6, "dst", 0));

    let renamed = |from, to| {
        let [from, to] = [from, to].map(path);
        Moves::from(Paths { from, to })
    };
    assert_eq!(disputed(&renamed("a", "c"), &renamed("b", "c")), 2);

    let (elsewhere, below) = (block(1..2, "end", 0), block(1..2, "dst", 3));
    for (inside, part) in [
        (&elsewhere, block(2..3, "dst", 1).with(elsewhere.clone())),
        (&below, block(0..1, "dst", 0)),
    ] {
        let nested = block(0..3, "dst", 0).with(inside.clone());
        for (a, b) in [(&nested, &part), (&part, &nested)] {
            let Moves { blocks, .. } = a.clone().with(b.clone());
            assert_eq!((blocks.len(), disputed(a, b)), (2, 0));
            assert!(blocks.iter().any(|b| b.source == (0..3).into()));
        }
    }
}

#[test]
fn a_clean_merge_of_moved_lines_loses_and_repeats_nothing() {
    let (_dir, store) = store();
    let mut clean = [0; 2];
    for seed in (1..=300).chain([
        1507, 2286, 707_554, 1_008_693, 2_020_153, 6_005_472, 6_010_605,
    ]) {
        let random = &mut Random(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed));
        let files = Files::new(random);
        let base = (&files, files.write(&store));
        let [ours, theirs] =
            ["ours", "theirs"].map(|side| Version::random(&store, random, base, side));
        let Some(merged) = Version::merge(&store, base, [&ours, &theirs], seed) else {
            continue;
        };
        clean[0] += 1;
        let landed = theirs.files.as_base();
        let base = (&landed, theirs.tree);
        let later = Version::random(&store, random, base, "later");
        clean[1] += usize::from(Version::merge(&store, base, [&merged, &later], seed).is_some());
    }
    assert!(clean[0] > 60 && clean[1] > 20, "{clean:?} clean merges");
}

/// Stores files `a` and `b`, given their lines separated by spaces.
fn pair(store: &Store<Native>, [a, b]: [&str; 2]) -> TreeId {
    let line = |text: &str| Line {
        origin: None,
        text: text.to_owned(),
    };
    let file = |name: &str, text: &str| (name.to_owned(), text.split(' ').map(line).collect());
    Files([file("a", a), file("b", b)].into()).write(store)
}

/// Moves lines of `a` to `b`.
fn moved(source: Range<usize>, output: Range<usize>) -> Moves {
    let [from, to] = ["a", "b"].map(|name| name.parse().expect("a path"));
    Moves::from(Transfer {
        paths: Paths { from, to },
        source: Span::from(source),
        output: Span::from(output),
    })
}

#[test]
fn a_deleted_line_is_not_mistaken_for_an_identical_one() {
    let (_dir, store) = store();
    let moved = moved(1..2, 1..2);
    let trees = [
        ["start call end", "head call end"],
        ["start end", "head call call end"],
        ["start end", "head call end"],
    ];
    let trees = trees.map(|files| pair(&store, files));
    let path = "b".parse().expect("a path");
    for (deleted, moves) in [(1..2, &Moves::default()), (2..3, &moved)] {
        let found = store.follow_edit(trees, &moved, &path, deleted);
        assert_eq!(found.expect("read the files"), *moves);
    }
    let guessed = store.follow_moves(trees, &moved, &Moves::default());
    assert_eq!(guessed.expect("read the files"), Moves::default());
}

#[test]
fn a_line_kept_from_the_other_side_is_not_part_of_the_block() {
    let (_dir, store) = store();
    let [base, ours, theirs, merged] = [
        ["head call one two end", "start kept last"],
        ["head end", "start kept one two last"],
        ["head call one two end", "start last"],
        ["head end", "start one two last"],
    ]
    .map(|files| pair(&store, files));
    let moves = [&moved(1..4, 1..4), &Moves::default()];
    let merge = store.merge_moved(Some(base), [ours, theirs], moves, OnConflict::KeepOurs);
    let merge = merge.expect("read the files");
    assert!(merge.conflicts.is_empty());
    assert_eq!(merge.tree, merged);
}

#[test]
fn a_merge_does_not_guess_what_the_other_side_moved() {
    let (_dir, store) = store();
    let rename = Moves::from(Paths {
        from: "a".parse().expect("a path"),
        to: "b".parse().expect("a path"),
    });
    let gone = |path: &str, tree| {
        let merge = Merge::clean(tree);
        let edits = [(path.parse().expect("a path"), None)].into();
        let merge = merge.finish(&store, edits).expect("read the files");
        let merge = merge.expect("no path is both a file and a directory");
        store.write_all(&merge.objects).expect("write the files");
        merge.tree
    };
    let same = pair(&store, ["same", "same"]);
    let stayed = Moves::default();
    let cases = [
        (
            [
                pair(&store, ["head one two end", "start one last"]),
                pair(&store, ["head end", "start one two last"]),
                pair(&store, ["head one two end", "start ONE last"]),
            ],
            [&moved(1..3, 1..3), &stayed],
            "b",
        ),
        (
            [
                pair(&store, ["head call end", "start next last"]),
                pair(&store, ["head end", "start CALL next last"]),
                pair(&store, ["head end", "start call new last"]),
            ],
            [&moved(1..2, 1..2), &stayed],
            "b",
        ),
        (
            [
                pair(&store, ["head one two three", "helper last"]),
                pair(&store, ["head", "helper last one two three"]),
                pair(&store, ["head one TWO new helper THREE", "last"]),
            ],
            [&moved(1..4, 2..5), &moved(4..5, 0..1).inverse()],
            "a b",
        ),
        (
            [
                pair(&store, ["head one two", "helper last"]),
                pair(&store, ["head", "helper last one two"]),
                pair(&store, ["head one helper two", "last"]),
            ],
            [&moved(1..3, 2..4), &moved(2..3, 0..1).inverse()],
            "a b",
        ),
        (
            [
                pair(&store, ["head one two end", "last"]),
                pair(&store, ["head end", "last one two"]),
                pair(&store, ["head helper ONE two end", "last"]),
            ],
            [&moved(1..3, 1..3), &stayed],
            "a b",
        ),
        (
            [
                pair(&store, ["head one two end", "last"]),
                pair(&store, ["head end", "last one two"]),
                pair(&store, ["head one TWO helper end", "last"]),
            ],
            [&moved(1..3, 1..3), &stayed],
            "a b",
        ),
        (
            [
                same,
                gone("a", pair(&store, ["same", "edited"])),
                gone("a", same),
            ],
            [&rename, &stayed],
            "b",
        ),
        (
            [same, gone("a", same), gone("b", same)],
            [&rename, &stayed],
            "b",
        ),
    ];
    for ([base, ours, theirs], moves, conflicted) in cases {
        let merge = store.merge_moved(Some(base), [ours, theirs], moves, OnConflict::KeepOurs);
        let conflicts = merge.expect("read the files").conflicts;
        let paths: Vec<_> = conflicts.paths().iter().map(ToString::to_string).collect();
        assert_eq!(paths.join(" "), conflicted);
    }
}

#[test]
fn a_merged_base_marks_conflicts_whose_paths_overlap() {
    let repo = crate::test_repo::Repo::new("");
    let base = repo.files(&[("a", "1\n2\n3\n")]);
    let sides = [
        repo.files(&[("a", "1\n"), ("b", "2\n"), ("d/b", "3\n")]),
        repo.files(&[("a", "1\n"), ("d", "file")]),
    ];
    let to = |to: &str, source: Range<usize>| {
        let [from, to] = ["a", to].map(|name| name.parse().expect("a path"));
        Moves::from(Transfer {
            paths: Paths { from, to },
            source: Span::from(source),
            output: Span::from(0..1),
        })
    };
    let conflicts = |base, moves: &Moves| {
        let merge = repo
            .store
            .merge_bases(Some(base), sides, [moves, &Moves::default()])
            .expect("merge the sides");
        let paths = merge.conflicts.paths();
        let paths: Vec<_> = paths.iter().map(ToString::to_string).collect();
        (merge.tree, paths)
    };
    let (merged, paths) = conflicts(base, &to("b", 1..2).with(to("d/b", 2..3)));
    assert_eq!(paths, ["b", "d", "d/b"]);
    let (_, later) = conflicts(merged, &Moves::default());
    assert_eq!(later, ["b", "d"], "`b` is still unresolved");

    let [from, to] = ["d/b", "c"].map(|name| name.parse().expect("a path"));
    let renamed = Moves::from(Paths { from, to });
    let base = repo
        .store
        .forget_moved(merged, BTreeSet::new(), [&[], &[renamed]])
        .expect("mark `c`");
    let sides = [repo.files(&[("c", "edited\n")]), repo.files(&[])];
    let merge = repo.store.merge(Some(base), sides[0], sides[1]);
    let paths = merge.expect("merge the sides").conflicts.paths();
    assert_eq!(paths, ["c".parse().expect("a path")]);
}
