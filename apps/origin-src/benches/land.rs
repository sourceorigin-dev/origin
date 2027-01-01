//! Benchmarks the landing queue. It measures the latency of one landing,
//! with the change made on the target's tip or rebased onto it, with and
//! without a requirement, and of landing one target on another after long
//! histories. It also measures the throughput of several proposers landing
//! different changes on one target at once. Run it on a real disk: syncs are
//! most of the cost.

#![expect(clippy::expect_used, reason = "A benchmark fails by panicking.")]

use std::fmt::Write;
use std::thread;

use divan::Bencher;
use divan::counter::ItemsCount;
use origin_os::Native;
use origin_shared::landing::Landing;
use origin_shared::{
    AcceptanceId, Base, ChangeId, EncodedObject, EntryKind, EntryName, Kind, NodeKey,
    PrincipalName, Record, RecordId, Revision, Statement, TargetName, Tree, TreeEntry, Verdict,
};
use origin_src::annotations::Annotations;
use origin_src::queue::Queue;
use origin_src::store::{Store, StoreError};
use origin_src::tree::{Moves, OnConflict};

fn main() {
    divan::main();
}

/// A repository in which the node `queue` orders the `policy` and `main`
/// targets.
struct Repo {
    _dir: tempfile::TempDir,
    store: Store,
    key: NodeKey,
}

impl Repo {
    /// Creates a repository where landing on `main` requires `require`, a TOML
    /// array.
    fn new(require: &str) -> Self {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("`init()` succeeds");
        let repo = Self {
            _dir: dir,
            store,
            key: NodeKey::from_bytes(&[7; 32]),
        };
        let policy = format!(
            "[nodes]\nqueue = \"{}\"\n[groups]\nrunners = [\"node:ci\"]\n\
             [targets.policy]\nauthority = \"node:queue\"\n\
             [targets.feature]\nauthority = \"node:queue\"\n\
             [targets.main]\nauthority = \"node:queue\"\nrequire = {require}\n",
            repo.key.public()
        );
        repo.queue()
            .init(&policy)
            .expect("`init(&policy)` succeeds");
        repo
    }

    fn queue(&self) -> Queue<'_> {
        Queue::new(
            &self.store,
            &self.key,
            PrincipalName::new("queue").expect("`PrincipalName::new()` succeeds"),
        )
    }

    fn tip(&self) -> AcceptanceId {
        self.tip_of(&TargetName::MAIN)
    }

    fn tip_of(&self, target: &TargetName) -> AcceptanceId {
        self.store
            .head(target)
            .expect("`head(target)` succeeds")
            .expect("the target has a head")
            .acceptance
    }

    /// Writes a change made on `base`, a tip of `main`, that adds the file
    /// `file-<n>`.
    fn change(&self, n: usize, base: AcceptanceId) -> ChangeId {
        self.edit(n, base, format!("file-{n}"), &format!("fn f{n}() {{}}\n"))
    }

    fn edit(&self, n: usize, base: AcceptanceId, name: String, text: &str) -> ChangeId {
        let mut tree: Tree = self
            .store
            .get(
                self.store
                    .get(base)
                    .expect("`get(base)` succeeds")
                    .body()
                    .state,
            )
            .expect("`get()` succeeds");
        let content = EncodedObject::blob(text.as_bytes());
        tree.insert(
            EntryName::new(name).expect("the file name is valid"),
            TreeEntry {
                kind: EntryKind::File,
                id: content.id(),
            },
        );
        let tree = tree.encode();
        let mut id = [0; 16];
        id[..8].copy_from_slice(&(n as u64).to_le_bytes());
        let change = ChangeId::from_bytes(id);
        let revision = Revision {
            timestamp: origin_shared::Timestamp(0),
            work: origin_shared::object::work::Work::Snapshot,
            change,
            predecessors: Vec::new(),
            base: Base::Acceptance(base),
            deps: Vec::new(),
            snapshot: tree.id().into(),
            description: EncodedObject::blob(b"").id().into(),
            author: "user:bench".parse().expect("`parse()` succeeds"),
        }
        .encode();
        let description = EncodedObject::attachment(b"");
        self.store
            .write_all(&[content, tree, description])
            .expect("the records are stored");
        self.store
            .write_all(&[revision])
            .expect("the records are stored");
        change
    }

    fn land(&self, change: ChangeId) {
        self.land_on(change, &TargetName::MAIN);
    }

    fn land_on(&self, change: ChangeId, onto: &TargetName) {
        let mut annotations =
            Annotations::open(&self.store).expect("`Annotations::open(&self.store)` succeeds");
        let landings = self
            .queue()
            .land_change(&mut annotations, change, onto)
            .expect("`land_change(&mut annotations, change, onto)` succeeds");
        assert!(
            matches!(landings[..], [Landing::Landed { .. }]),
            "{landings:?}"
        );
    }
}

/// Lands one change made on the tip, with no rebase and no requirement.
#[divan::bench(sample_count = 50)]
fn land_on_tip(bencher: Bencher<'_, '_>) {
    let repo = Repo::new("[]");
    let mut n = 0;
    bencher
        .with_inputs(|| {
            n += 1;
            repo.change(n, repo.tip())
        })
        .bench_local_values(|change| repo.land(change));
}

/// Lands one change made on an older tip, which the queue rebases into a new
/// revision.
#[divan::bench(sample_count = 50)]
fn land_rebased(bencher: Bencher<'_, '_>) {
    let repo = Repo::new("[]");
    let first = repo.tip();
    let mut n = 0;
    bencher
        .with_inputs(|| {
            n += 1;
            repo.change(n, first)
        })
        .bench_local_values(|change| repo.land(change));
}

/// Lands one edit in a 1,000-line file or every tenth line in a 64,000-line
/// file after another line changed on the tip.
#[divan::bench(args = [1_000, 64_000], sample_count = 50, sample_size = 1)]
fn land_same_file(bencher: Bencher<'_, '_>, size: usize) {
    let repo = Repo::new("[]");
    let mut lines: Vec<_> = (0..size).map(|i| format!("line {i}\n")).collect();
    let edit = |n, base, text: String| repo.edit(n, base, "shared".into(), &text);
    repo.land(edit(0, repo.tip(), lines.concat()));
    let mut n = 0;
    bencher
        .with_inputs(|| {
            let base = repo.tip();
            n += 1;
            let mut concurrent = lines.clone();
            concurrent[101] = format!("first {n}\n");
            repo.land(edit(2 * n, base, concurrent.concat()));
            let stride = if size == 1_000 { size } else { 10 };
            for i in (0..size).step_by(stride) {
                lines[i] = format!("second {n} line {i}\n");
            }
            let change = edit(2 * n + 1, base, lines.concat());
            lines[101].clone_from(&concurrent[101]);
            change
        })
        .bench_local_values(|change| repo.land(change));
}

/// Lands one change made on the tip, with the `ci.test` result that `main`
/// requires.
#[divan::bench(sample_count = 50)]
fn land_with_requirement(bencher: Bencher<'_, '_>) {
    let repo = Repo::new(r#"[{ kind = "ci.test", verdict = "pass", issuer = "group:runners" }]"#);
    let mut n = 0;
    bencher
        .with_inputs(|| {
            n += 1;
            let change = repo.change(n, repo.tip());
            let annotations =
                Annotations::open(&repo.store).expect("`Annotations::open(&repo.store)` succeeds");
            let head = annotations.index().heads(change)[0];
            let result = Statement {
                timestamp: origin_shared::Timestamp(0),
                subject: RecordId::Revision(head),
                kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
                verdict: Some(Verdict::Pass),
                issuer: "node:ci".parse().expect("`parse()` succeeds"),
                inputs: None,
                payload: None,
                supersedes: None,
                promoted_from: None,
            };
            annotations
                .issue(&result, None)
                .expect("`issue(&result, None)` succeeds");
            change
        })
        .bench_local_values(|change| repo.land(change));
}

/// How many changes each target lands before the targets merge.
const HISTORY: usize = 1_000;

/// Lands the tip of `feature` on `main` after each target landed `HISTORY`
/// changes since `feature` forked, and `feature` landed one more. Finding
/// the merge base reads both histories in full.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn land_target_after_long_histories(bencher: Bencher<'_, '_>) {
    let repo = Repo::new("[]");
    let feature = TargetName::new("feature").expect("`TargetName::new()` succeeds");
    repo.queue()
        .create_target(&feature, &TargetName::MAIN)
        .expect("`create_target(&feature, &TargetName::MAIN)` succeeds");
    for n in 0..HISTORY {
        repo.land(repo.change(n, repo.tip()));
        let change = repo.change(HISTORY + n, repo.tip_of(&feature));
        repo.land_on(change, &feature);
    }
    let mut n = 2 * HISTORY;
    bencher
        .with_inputs(|| {
            n += 1;
            let change = repo.change(n, repo.tip_of(&feature));
            repo.land_on(change, &feature);
        })
        .bench_local_values(|()| {
            let mut annotations =
                Annotations::open(&repo.store).expect("`Annotations::open(&repo.store)` succeeds");
            let landing = repo
                .queue()
                .land_target(&mut annotations, &feature, &TargetName::MAIN)
                .expect("`land_target()` succeeds");
            assert!(matches!(landing, Landing::Landed { .. }), "{landing:?}");
        });
}

/// How many changes each proposer lands.
const EACH: usize = 8;

/// Lands `EACH` changes on `main` from each of `proposers` threads at once.
/// All the changes are made on the first tip of `main`, so all but the first
/// are rebased. Each thread takes the queue's lock the way a separate process
/// would, because the lock belongs to the open file.
#[divan::bench(args = [1, 2, 4, 8], sample_count = 5, sample_size = 1)]
fn concurrent_proposers(bencher: Bencher<'_, '_>, proposers: usize) {
    bencher
        .counter(ItemsCount::new(proposers * EACH))
        .with_inputs(|| {
            let repo = Repo::new("[]");
            let first = repo.tip();
            let changes: Vec<_> = (0..proposers * EACH)
                .map(|n| repo.change(n, first))
                .collect();
            (repo, changes)
        })
        .bench_local_values(|(repo, changes)| {
            thread::scope(|scope| {
                for changes in changes.chunks(EACH) {
                    let repo = &repo;
                    scope.spawn(move || {
                        for &change in changes {
                            repo.land(change);
                        }
                    });
                }
            });
            (repo, changes)
        });
}

impl Repo {
    fn sections(count: usize, value: &str) -> String {
        let mut text = String::new();
        for i in 0..count {
            writeln!(text, "section {i}\n{value}").expect("write fixture");
        }
        text
    }

    fn file_tree(&self, name: &str, text: &[u8]) -> origin_shared::TreeId {
        self.files_tree(&[(name, text)])
    }

    fn files_tree(&self, files: &[(&str, &[u8])]) -> origin_shared::TreeId {
        let mut objects = Vec::new();
        let mut tree = Tree::default();
        for &(name, text) in files {
            let file = EncodedObject::blob(text);
            tree.insert(
                EntryName::new(name).expect("file name"),
                TreeEntry {
                    kind: EntryKind::File,
                    id: file.id(),
                },
            );
            objects.push(file);
        }
        let tree = tree.encode();
        let id = tree.id().into();
        objects.push(tree);
        self.store.write_all(&objects).expect("write fixture");
        id
    }
}

#[divan::bench(args=[1,100,500],sample_count=50)]
fn relocate_reversed(bencher: Bencher<'_, '_>, count: usize) {
    let repo = Repo::new("[]");
    let [base, left, right] = ["base", "ours", "theirs"].map(|v| {
        let text = Repo::sections(count, v);
        repo.file_tree("file", text.as_bytes())
    });
    let empty = origin_src::conflict::Conflicts::default();
    let merge = repo
        .store
        .merge_moved(
            Some(base),
            [left, right],
            [&Moves::default(); 2],
            OnConflict::Mark(["left", "right"], [&empty; 3]),
        )
        .expect("merge");
    repo.store
        .write_all(&merge.objects)
        .expect("write merged tree");
    let tree: Tree = repo.store.get(merge.tree).expect("read tree");
    let data = repo
        .store
        .try_blob(tree.get("file").expect("file entry").id)
        .expect("read blob")
        .expect("merged bytes");
    let lines: Vec<_> = data.split_inclusive(|&b| b == b'\n').collect();
    let mut changed = b"prefix\n".to_vec();
    for block in lines.as_chunks::<6>().0.iter().rev() {
        changed.extend(block.concat());
    }
    let snapshot = repo.file_tree("file", &changed);
    let locate = || {
        merge
            .conflicts
            .clone()
            .after_edit(&repo.store, snapshot)
            .expect("relocate")
    };
    assert_eq!(locate().hunks().next().expect("conflicts").1.len(), count);
    bencher.bench_local(locate);
}

#[divan::bench(args=[false,true],sample_count=50)]
fn carry_merged(bencher: Bencher<'_, '_>, reuse: bool) {
    let repo = Repo::new("[]");
    let [base, left, right] = ["base", "ours", "theirs"].map(|v| {
        let text = Repo::sections(100, v);
        repo.file_tree("file", text.as_bytes())
    });
    let empty = origin_src::conflict::Conflicts::default();
    let mark = |a, b, recorded| {
        repo.store
            .merge_moved(
                Some(base),
                [a, b],
                [&Moves::default(); 2],
                OnConflict::Mark(["left", "right"], [&empty, recorded, &empty]),
            )
            .expect("merge")
    };
    let first = mark(left, right, &empty);
    repo.store.write_all(&first.objects).expect("write side");
    let tail = Repo::sections(100, "base");
    let other = repo.file_tree("file", format!("prefix\n{tail}").as_bytes());
    let merged = mark(first.tree, other, &first.conflicts);
    repo.store.write_all(&merged.objects).expect("write output");
    let run = || {
        if reuse {
            first.conflicts.clone().carry(&repo.store, &merged, &empty)
        } else {
            first.conflicts.clone().after_edit(&repo.store, merged.tree)
        }
        .expect("carry")
    };
    assert_eq!(run().hunks().next().expect("marked").1.len(), 100);
    bencher.bench_local(run);
}

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/common/operations.rs"]
mod operations;

#[divan::bench(args=[1,100,500],sample_count=12,sample_size=1)]
fn replay_decisions(bencher: Bencher<'_, '_>, count: usize) {
    let repo = common::Repo::new();
    repo.write("file", &Repo::sections(count, "base"));
    repo.ok(&["land"]);
    let change = repo.change();
    repo.write("file", &Repo::sections(count, "left"));
    repo.ok(&["new", "--on", "main"]);
    repo.write("file", &Repo::sections(count, "right"));
    repo.ok(&["land", &change]);
    repo.ok(&["pull"]);
    let mut choices: Vec<serde_json::Value> =
        serde_json::from_str(&repo.ok(&["conflicts", "--json"])).expect("plan");
    assert_eq!(choices.len(), count);
    for choice in &mut choices {
        choice["replacement"] = "fixed\n".into();
    }
    let file = repo.config().join("choices.json");
    std::fs::write(&file, serde_json::to_vec(&choices).expect("plan")).expect("write");
    let digest = repo.ok(&["resolve", "--plan", file.to_str().expect("path")]);
    let expected = Repo::sections(count, "fixed");
    bencher
        .with_inputs(|| {
            assert_eq!(repo.read("file"), expected);
            repo.ok(&["undo"]);
        })
        .bench_local_values(|()| {
            assert_eq!(repo.ok(&["resolve", "--plan", digest.trim()]), digest);
        });
}

#[divan::bench(args=[1,100,10000],sample_count=12,sample_size=1)]
fn replay_move(bencher: Bencher<'_, '_>, count: usize) {
    let repo = common::Repo::new();
    repo.write(
        "parser",
        &format!("head\n{}end\n", Repo::sections(count, "base")),
    );
    let mut plan: serde_json::Value =
        serde_json::from_str(&repo.ok(&["operations"])).expect("plan");
    plan["operations"] = serde_json::json!([{"op":"move","from":"parser","range":{"start":2,"count":count*2},"to":"syntax","before":1}]);
    let file = repo.config().join("edits.json");
    std::fs::write(&file, serde_json::to_vec(&plan).expect("plan")).expect("write");
    let expected = Repo::sections(count, "fixed");
    repo.write("parser", &format!("head\n{expected}end\n"));
    let digest = repo.ok(&["apply", file.to_str().expect("path"), "--rebase"]);
    bencher
        .with_inputs(|| {
            assert_eq!(repo.read("syntax"), expected);
            repo.ok(&["undo"]);
        })
        .bench_local_values(|()| {
            assert_eq!(repo.ok(&["apply", digest.trim(), "--rebase"]), digest);
        });
}

#[divan::bench(args=[1,100,1000],sample_count=50)]
fn rename_and_edit(bencher: Bencher<'_, '_>, count: usize) {
    let repo = Repo::new("[]");
    let [base, renamed, edited, expected] =
        [("old", "a"), ("new", "a"), ("old", "b"), ("new", "b")].map(|(prefix, v)| {
            let mut tree = Tree::default();
            for n in 0..count {
                let id = EncodedObject::blob(format!("{v}{n}").as_bytes()).id();
                tree.insert(
                    EntryName::new(format!("{prefix}{n}")).expect("file name"),
                    TreeEntry {
                        kind: EntryKind::File,
                        id,
                    },
                );
            }
            let object = tree.encode();
            let tree = object.id().into();
            repo.store.write_all(&[object]).expect("write fixture");
            tree
        });
    let run = || {
        repo.store
            .merge(Some(base), renamed, edited)
            .expect("merge")
    };
    assert_eq!(run().tree, expected);
    bencher.bench_local(run);
}

#[divan::bench(args = [1, 4, 12],sample_count=50)]
fn rust_fields(bencher: Bencher<'_, '_>, count: usize) {
    Repo::merge_fields(bencher, count, 0);
}

#[divan::bench(args=[10,100,1000],sample_count=50)]
fn rust_surrounding_items(bencher: Bencher<'_, '_>, items: usize) {
    Repo::merge_fields(bencher, 1, items);
}

impl Repo {
    fn merge_fields(bencher: Bencher<'_, '_>, count: usize, items: usize) {
        let repo = Repo::new("[]");
        let [base, left, right] = ["", "a", "b"].map(|v| {
            let mut text = String::new();
            for n in 0..items {
                writeln!(text, "fn other{n}() {{ let _ = {n}; }}").expect("item");
            }
            text.push_str("pub struct Record {\n");
            if !v.is_empty() {
                for i in 0..count {
                    writeln!(text, "    pub {v}{i}: u32,").expect("field");
                }
            }
            text.push_str("}\n");
            repo.file_tree("lib.rs", text.as_bytes())
        });
        let run = || repo.store.merge(Some(base), left, right).expect("merge");
        assert!(run().conflicts.is_empty());
        bencher.bench_local(run);
    }
}

#[divan::bench(args=[1,100,10000],sample_count=50)]
fn recorded_rename(bencher: Bencher<'_, '_>, count: usize) {
    use origin_shared::object::work::Step;
    let repo = Repo::new("[]");
    let text = Repo::sections(count, "base");
    let changed = Repo::sections(count, "changed");
    let base = repo.file_tree("old", text.as_bytes());
    let onto = repo.file_tree("old", changed.as_bytes());
    let expected = repo.file_tree("new", changed.as_bytes());
    let snapshot = repo.file_tree("new", text.as_bytes());
    repo.bench_transfer(
        bencher,
        [base, snapshot, onto, expected],
        vec![Step::Rename(Repo::paths())],
    );
}

#[divan::bench(args=[(10,"both"),(1000,"both"),(10,"edit"),(1000,"edit"),(1000,"indent")],sample_count=50)]
fn recorded_block(bencher: Bencher<'_, '_>, (count, change): (usize, &str)) {
    use origin_shared::object::work::{Span, Step, Transfer};
    let repo = Repo::new("[]");
    let body = Repo::sections(count, "    value");
    let updated = match change {
        "indent" => body.replace("    value", "        value"),
        _ => body.replacen("value", "fixed", 1),
    };
    let source = |text| repo.file_tree("old", format!("head\nstart\n{text}end\ntail\n").as_bytes());
    let moved = |text: &str| {
        repo.files_tree(&[
            ("old", b"head\ntail\n"),
            ("new", format!("start\n{text}end\n").as_bytes()),
        ])
    };
    let both = change == "both";
    let snapshot = |text: &str| {
        if both {
            moved(&format!("{text}    extra\n"))
        } else {
            moved(text)
        }
    };
    let trees = [
        source(&body),
        snapshot(&body),
        source(&updated),
        snapshot(&updated),
    ];
    let lines = count * 2 + 2;
    let step = Step::Move(Transfer {
        paths: Repo::paths(),
        source: Span::from(1..1 + lines),
        output: Span::from(0..lines + usize::from(both)),
    });
    repo.bench_transfer(bencher, trees, vec![step]);
}

impl Repo {
    fn paths() -> origin_shared::object::work::Paths {
        origin_shared::object::work::Paths {
            from: origin_shared::RepoPath::new("old").expect("path"),
            to: origin_shared::RepoPath::new("new").expect("path"),
        }
    }

    fn bench_transfer(
        &self,
        bencher: Bencher<'_, '_>,
        [base, snapshot, onto, expected]: [origin_shared::TreeId; 4],
        steps: Vec<origin_shared::object::work::Step>,
    ) {
        let moves = Moves::from(&origin_shared::object::work::Recipe {
            input: base,
            digest: origin_shared::Digest::of(b"plan"),
            steps,
        });
        let still = Moves::default();
        let run = || {
            let (sides, moves) = ([snapshot, onto], [&moves, &still]);
            self.store
                .merge_moved(Some(base), sides, moves, OnConflict::KeepOurs)
                .expect("merge")
        };
        assert_eq!(run().tree, expected);
        bencher.bench_local(run);
    }
}

#[divan::bench(args=[3,21,101], sample_count=30)]
fn split_move(bencher: Bencher<'_, '_>, n: usize) {
    use origin_shared::object::work::{Span, Step, Transfer};
    let repo = Repo::new("[]");
    let chunks: Vec<_> = (0..n)
        .map(|i| format!("start {i}\nvalue {i}\nend {i}\n"))
        .collect();
    let original = chunks.concat();
    let updated = original.replace("value ", "fixed ");
    let source = |text| repo.file_tree("old", format!("head\n{text}tail\n").as_bytes());
    let split = |data: &str| {
        let mut sides = [String::new(), String::new()];
        for (i, line) in data.lines().enumerate() {
            writeln!(sides[(i / 3) % 2], "{line}").expect("line");
        }
        repo.files_tree(&[
            ("old", b"head\ntail\n"),
            ("new", sides[0].as_bytes()),
            ("other", sides[1].as_bytes()),
        ])
    };
    let base = source(&original);
    let onto = source(&updated);
    let expected = split(&updated);
    let steps = (0..n)
        .map(|i| {
            let mut paths = Repo::paths();
            if i % 2 == 1 {
                paths.to = origin_shared::RepoPath::new("other").expect("path");
            }
            Step::Move(Transfer {
                paths,
                source: Span::from(1 + 3 * i..4 + 3 * i),
                output: Span::from((i / 2) * 3..(i / 2) * 3 + 3),
            })
        })
        .collect();
    repo.bench_transfer(bencher, [base, split(&original), onto, expected], steps);
}

/// Rebases a pending move of one line, in a tree of 5,000 files, past an edit
/// to its source and `landings` other changes, which edit one file each or, if
/// `moving`, move a line into a shared file.
#[divan::bench(args=[(0, false), (100, false), (100, true)], sample_count=20, sample_size=1)]
fn rebase_past_landings(bencher: Bencher<'_, '_>, (landings, moving): (usize, bool)) {
    let repo = common::Repo::new();
    let file = |i| format!("d{}/f{i}", i % 50);
    for i in 0..5000 {
        repo.write(&file(i), &format!("head {i}\nline {i}\nend\n"));
    }
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.write("log", "head\nend\n");
    repo.ok(&["land"]);
    repo.apply_operations(serde_json::json!([
        {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":2}
    ]));
    let store = Store::new(repo.path(".origin"), Native::default());
    let id: origin_shared::RevisionId = repo.revision().parse().expect("revision ID");
    let pending = store.get(id).expect("pending");
    repo.ok(&["new", "--on", "main"]);
    repo.write("src", "start\nCALL\nend\n");
    repo.ok(&["land"]);
    for i in 0..landings {
        if moving {
            repo.move_second_line(&file(i), "log", 2);
        } else {
            repo.write(&file(i), "edited\n");
        }
        repo.ok(&["land"]);
    }
    let tip = store.head(&TargetName::MAIN).expect("read head");
    let tip = tip.expect("main").acceptance;
    let run = || {
        let mode = OnConflict::KeepOurs;
        store
            .rebase(&pending, tip, mode, |_| Ok::<_, StoreError>(()), |_| Ok(()))
            .expect("rebase")
    };
    assert!(run().conflicts.is_empty());
    bencher.bench_local(run);
}

#[divan::bench(args=[1,10,100,1000],sample_count=20)]
fn compose_agents(bencher: Bencher<'_, '_>, count: usize) {
    let repo = Repo::new("[]");
    let empty = Tree::default().encode();
    repo.store
        .write_all(std::slice::from_ref(&empty))
        .expect("base");
    let sides: Vec<_> = (0..count)
        .map(|i| repo.file_tree(&format!("file-{i}"), b"added\n"))
        .collect();
    let combine = || {
        repo.store
            .compose(empty.id().into(), &sides)
            .expect("read")
            .expect("independent")
    };
    let merged = combine();
    repo.store.write_all(&merged.objects).expect("merged");
    assert_eq!(
        repo.store
            .diff(empty.id().into(), merged.tree)
            .expect("diff")
            .len(),
        count
    );
    bencher.counter(ItemsCount::new(count)).bench_local(combine);
}

#[divan::bench(args=[2,3,10,100,1000],sample_count=10,sample_size=1)]
fn compose_same_file(bencher: Bencher<'_, '_>, count: usize) {
    let repo = Repo::new("[]");
    let snapshot = |changed: std::ops::Range<usize>| {
        let mut text = String::new();
        for line in 0..1000 {
            let value = if changed.contains(&line) {
                "new"
            } else {
                "old"
            };
            writeln!(text, "{line} {value}").expect("line");
        }
        repo.file_tree("file", text.as_bytes())
    };
    let base = snapshot(0..0);
    let sides: Vec<_> = (0..count).map(|i| snapshot(i..i + 1)).collect();
    let run = || {
        repo.store
            .compose(base, &sides)
            .expect("compose")
            .expect("independent")
    };
    assert_eq!(run().tree, snapshot(0..count));
    bencher.counter(ItemsCount::new(count)).bench_local(run);
}

#[divan::bench(args=[1,4,12],sample_count=50)]
fn rust_methods(bencher: Bencher<'_, '_>, count: usize) {
    let repo = Repo::new("[]");
    let [base, left, right] = ["", "fn a(&self) {}\n", "fn b(&self) {}\n"].map(|addition| {
        let mut file = String::from("struct S;\nimpl S {\n");
        for i in 0..count {
            writeln!(file, "fn m{i}(&self) {{}}").expect("method");
        }
        file.push_str(addition);
        file.push_str("}\n");
        repo.file_tree("lib.rs", file.as_bytes())
    });
    let run = || repo.store.merge(Some(base), left, right).expect("merge");
    assert!(run().conflicts.is_empty());
    bencher.bench_local(run);
}

#[divan::bench(args=[1,10,100,1000],sample_count=10,sample_size=1)]
fn compose_existing(bencher: Bencher<'_, '_>, count: usize) {
    let repo = Repo::new("[]");
    let [old, new] = [b"old", b"new"].map(|v| EncodedObject::blob(v));
    let entry = |file: &EncodedObject| TreeEntry {
        kind: EntryKind::File,
        id: file.id(),
    };
    let name = |i| EntryName::new(format!("file-{i}")).expect("file name");
    let mut tree = Tree::default();
    for i in 0..1000 {
        tree.insert(name(i), entry(&old));
    }
    let base = tree.encode();
    let mut objects = vec![base.clone(), old.clone(), new.clone()];
    let sides: Vec<_> = (0..count)
        .map(|i| {
            tree.insert(name(i), entry(&new));
            let next = tree.encode();
            tree.insert(name(i), entry(&old));
            let id = next.id().into();
            objects.push(next);
            id
        })
        .collect();
    repo.store.write_all(&objects).expect("snapshots");
    for i in 0..count {
        tree.insert(name(i), entry(&new));
    }
    let run = || {
        repo.store
            .compose(base.id().into(), &sides)
            .expect("compose")
            .expect("independent")
    };
    assert_eq!(run().tree, tree.encode().id().into());
    bencher.counter(ItemsCount::new(count)).bench_local(run);
}
