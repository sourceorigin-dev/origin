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
use origin_src::store::Store;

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
        let file = EncodedObject::blob(text);
        let mut tree = Tree::default();
        tree.insert(
            EntryName::new(name).expect("file name"),
            TreeEntry {
                kind: EntryKind::File,
                id: file.id(),
            },
        );
        let tree = tree.encode();
        let id = tree.id().into();
        self.store.write_all(&[file, tree]).expect("write fixture");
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
        .merge_marked(Some(base), left, right, ["left", "right"], [&empty; 3])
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
            .merge_marked(
                Some(base),
                a,
                b,
                ["left", "right"],
                [&empty, recorded, &empty],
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
    use origin_shared::RepoPath;
    use origin_shared::object::work::{Paths, Recipe, Step, Work};
    let repo = Repo::new("[]");
    let text = Repo::sections(count, "base");
    let changed = Repo::sections(count, "changed");
    let base = repo.file_tree("old", text.as_bytes());
    let onto = repo.file_tree("old", changed.as_bytes());
    let expected = repo.file_tree("new", changed.as_bytes());
    let key = |s| Recipe::key(&RepoPath::new(s).expect("path"));
    let revision = Revision {
        timestamp: origin_shared::Timestamp(0),
        work: Work::Plan(Box::new(Recipe {
            input: base,
            digest: key("plan"),
            steps: vec![Step::Rename(Paths {
                from: key("old"),
                to: key("new"),
            })],
        })),
        change: ChangeId::from_bytes([1; 16]),
        predecessors: Vec::new(),
        base: Base::Acceptance(repo.tip()),
        deps: Vec::new(),
        snapshot: repo.file_tree("new", text.as_bytes()),
        description: EncodedObject::blob(b"").id().into(),
        author: "user:bench".parse().expect("user"),
    };
    let run = || {
        repo.store
            .replay_transfers(base, &revision, onto, None, || {
                unreachable!("expected rename replay")
            })
            .expect("rename")
    };
    assert_eq!(run().tree, expected);
    bencher.bench_local(run);
}

#[divan::bench(consts = [false, true], args=[20,100],sample_count=3,sample_size=1)]
fn replay_target_moves<const DELETE: bool>(bencher: Bencher<'_, '_>, count: usize) {
    let mut dst = String::new();
    for i in 0..2000 {
        writeln!(dst, "line{i}").expect("line");
    }
    let mut src = String::new();
    for i in 0..count + 2 {
        writeln!(src, "call{i}").expect("line");
    }
    bencher
        .with_inputs(|| {
            let repo = common::Repo::new();
            repo.write("dst", &dst);
            repo.write("src", &src);
            repo.ok(&["land"]);
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            repo.ok(&["new", "--on", "feature"]);
            for i in 0..count {
                let before = 2 + i * (2000 / (count + 1));
                if DELETE {
                    repo.apply_operations(serde_json::json!([
                        {"op":"move","from":"src","range":{"start":2,"count":1},"to":"dst","before":before},
                        {"op":"replace","path":"dst","range":{"start":before+3,"count":1},"text":""}
                    ]));
                } else {
                    repo.move_second_line("src", "dst", before);
                }
                repo.ok(&["land", "--onto", "feature"]);
            }
            repo.ok(&["new", "--on", "main"]);
            repo.write("dst", &dst.replacen("line0", "LINE0", 1));
            repo.ok(&["land"]);
            repo
        })
        .bench_local_refs(|repo| {
            assert!(
                repo.ok(&["land", "--from", "feature", "--onto", "main"])
                    .contains("Landed")
            );
        });
}

#[divan::bench(args=[20, 80], sample_count=3, sample_size=1)]
fn replay_after_target_merges(bencher: Bencher<'_, '_>, count: usize) {
    let merge = ["land", "--from", "feature", "--onto", "main"];
    bencher
        .with_inputs(|| {
            let repo = common::Repo::new();
            for i in 0..2000 {
                repo.write(&format!("f{i}"), "original\n");
            }
            repo.write("src", "start\ncall\nend\n");
            repo.write("dst", "head\nbody\nend\n");
            repo.ok(&["land"]);
            repo.ok(&["target", "new", "feature", "--from", "main"]);
            repo.move_second_line("src", "dst", 2);
            repo.ok(&["land"]);
            for i in 0..count {
                repo.ok(&["new", "--on", "feature"]);
                repo.write(&format!("f{i}"), "edited\n");
                repo.ok(&["land", "--onto", "feature"]);
                repo.ok(&["new", "--on", "main"]);
                repo.write("note", &format!("{i}\n"));
                repo.ok(&["land"]);
                if i + 1 < count {
                    repo.ok(&merge);
                }
            }
            repo
        })
        .bench_local_refs(|repo| assert!(repo.ok(&merge).contains("Landed")));
}

#[divan::bench(args=[0, 30, 100, 300], sample_count=10, sample_size=1)]
fn replay_moves_sharing_a_line(bencher: Bencher<'_, '_>, count: usize) {
    replay_moves(bencher, count, 0, "dst", |_| {});
}

#[divan::bench(args=[30, 100, 300], sample_count=5, sample_size=1)]
fn replay_pending_plans(bencher: Bencher<'_, '_>, count: usize) {
    pending_plans(bencher, count, false);
}

#[divan::bench(args=[30, 100, 300], sample_count=5, sample_size=1)]
fn replay_after_manual_saves(bencher: Bencher<'_, '_>, count: usize) {
    let repo = common::Repo::new();
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nend\n");
    repo.write("note", "original\n");
    repo.ok(&["land"]);
    for i in 0..count {
        repo.write("note", &format!("edit {i}\n"));
        repo.ok(&["record"]);
    }
    repo.move_second_line("src", "dst", 2);
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        repo.write("other", "independent\n");
        repo.ok(&["land"]);
    });
}

#[divan::bench(args=[20, 200], sample_count=5, sample_size=1)]
fn replay_after_convergence(bencher: Bencher<'_, '_>, saves_per_branch: usize) {
    let repo = common::Repo::new();
    let file = |i: usize| format!("d{}/f{i}", i % 40);
    for i in 0..4_000 {
        repo.write(&file(i), &format!("file {i}\nline\nend\n"));
    }
    repo.ok(&["land"]);
    repo.write(&file(2_000), "file 2000\nline\nedited\n");
    repo.ok(&["record"]);
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        let change = repo.change();
        let dir = tempfile::tempdir().expect("workspace directory");
        let other = dir.path().join("other");
        repo.workspace(&other, &["--change", &change]);
        for i in 0..saves_per_branch {
            repo.write(&file(i), "local edit\n");
            repo.ok(&["record"]);
            std::fs::write(other.join(file(3_999 - i)), "peer edit\n").expect("edit peer file");
            repo.ok_in(&other, &["record"]);
        }
        repo.ok(&["converge", &change]);
        repo.ok(&["land"]);
    });
}

#[divan::bench(args=[20_000, 100_000], sample_count=5, sample_size=1)]
fn replay_after_destination_cut(bencher: Bencher<'_, '_>, lines: usize) {
    let repo = common::Repo::new();
    let mut text = String::new();
    for i in 0..lines {
        writeln!(text, "line {i}").expect("line");
    }
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", &text);
    repo.ok(&["land"]);
    repo.move_second_line("src", "dst", lines / 2);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":lines-9,"count":1},"text":""}
    ]));
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        repo.write("other", "independent\n");
        repo.ok(&["land"]);
    });
}

#[divan::bench(args=[30, 100, 300], sample_count=5, sample_size=1)]
fn replay_pending_plans_separate_files(bencher: Bencher<'_, '_>, count: usize) {
    pending_plans(bencher, count, true);
}

fn pending_plans(bencher: Bencher<'_, '_>, count: usize, separate: bool) {
    let repo = common::Repo::new();
    let mut dst = String::from("header\n");
    for i in 0..2000 {
        writeln!(dst, "line {i}").expect("line");
    }
    repo.write("dst", &dst);
    repo.write("note", "original\n");
    for i in 0..count {
        if separate {
            repo.write(&format!("dst{i}"), &dst);
        }
        repo.write(&format!("src{i}"), &format!("head\nmoved {i}\nend\n"));
    }
    repo.ok(&["land"]);
    for i in 0..count {
        let src = format!("src{i}");
        if separate {
            repo.move_second_line(&src, &format!("dst{i}"), 2);
        } else {
            repo.move_second_line(&src, "dst", 2 + 2 * i);
        }
    }
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"note","range":{"start":1,"count":1},"text":"updated\n"}
    ]));
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        repo.write("dst", &dst.replace("line 1999", "LINE 1999"));
        repo.ok(&["land"]);
    });
}

#[divan::bench(consts=[false, true], args=[0, 30, 100], sample_count=5, sample_size=1)]
fn replay_across_targets_after_renames<const MANUAL: bool>(bencher: Bencher<'_, '_>, count: usize) {
    let repo = common::Repo::new();
    for i in 0..20_000 {
        repo.write(&format!("dir/f{i}"), &i.to_string());
    }
    repo.write("note", "original\n");
    repo.ok(&["land"]);
    repo.ok(&["target", "new", "feature", "--from", "main"]);
    repo.ok(&["new", "--on", "feature"]);
    for i in 0..count {
        let from = format!("dir/f{i}");
        let to = format!("dir/g{i}");
        if MANUAL {
            std::fs::rename(repo.path(&from), repo.path(&to)).expect("rename file");
        } else {
            repo.apply_operations(serde_json::json!([{"op":"rename", "from":from, "to":to}]));
        }
        repo.ok(&["land", "--onto", "feature"]);
    }
    repo.write("note", "edited\n");
    repo.ok(&["record"]);
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        repo.write("other", "independent\n");
        repo.ok(&["land"]);
    });
}

#[divan::bench(args=[0, 10, 40], sample_count=10, sample_size=1)]
fn replay_after_round_trip_renames(bencher: Bencher<'_, '_>, trips: usize) {
    replay_moves(bencher, 1, 10_000, "dst", |repo| {
        for i in 0..trips {
            let temp = repo.path(&format!("tmp{i}"));
            let destination = repo.path("dst");
            for (from, to) in [(&destination, &temp), (&temp, &destination)] {
                std::fs::rename(from, to).expect("rename destination");
                repo.ok(&["land"]);
            }
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    Edit,
    Add,
    DeleteAfterRename,
    DeleteAndEditAfterRename,
}

use Activity::{Add, DeleteAfterRename, DeleteAndEditAfterRename, Edit};

impl Activity {
    fn update(self, repo: &common::Repo, i: usize, path: &str) {
        if self == DeleteAndEditAfterRename && i % 2 == 1 {
            repo.write(path, "edited");
        } else {
            std::fs::remove_file(repo.path(path)).expect("delete");
        }
    }

    fn after_rename(self) -> bool {
        matches!(self, DeleteAfterRename | DeleteAndEditAfterRename)
    }
}

impl common::Repo {
    fn rename_for_replay(&self, path: &str) {
        self.apply_operations(serde_json::json!([{"op":"rename","from":path,"to":"renamed"}]));
    }
}

#[divan::bench(consts=[false, true], args=[(0, false, Edit), (100, false, Edit), (0, true, Edit), (100, true, Edit), (100, false, Add), (100, true, Add), (100, false, DeleteAfterRename), (100, false, DeleteAndEditAfterRename)], sample_count=5, sample_size=1)]
fn replay_after_unrelated_landings<const NESTED: bool>(
    bencher: Bencher<'_, '_>,
    (count, moved, change): (usize, bool, Activity),
) {
    let repo = common::Repo::new();
    let file = |i| {
        if NESTED {
            format!("d{}/f{i}", i % 50)
        } else {
            format!("f{i}")
        }
    };
    for i in 0..5000 {
        repo.write(&file(i), "original");
    }
    repo.write("src", "start\ncall\nend\n");
    repo.write("dst", "head\nbody\nend\n");
    repo.ok(&["land"]);
    repo.apply_operations(serde_json::json!([
        {"op":"replace","path":"dst","range":{"start":3,"count":1},"text":"END\n"}
    ]));
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        if moved && change == Add {
            repo.replace_second_line_with_move("src", "dst");
        } else if moved {
            repo.move_second_line("src", "dst", 2);
        } else if change.after_rename() {
            repo.rename_for_replay(&file(499));
        } else {
            repo.write("src", "start\nCALL\nend\n");
        }
        repo.ok(&["land"]);
        for i in 0..count {
            match change {
                Edit => repo.write(&file(i), "edited"),
                Add => repo.write(&file(5000 + i), "edited"),
                DeleteAfterRename | DeleteAndEditAfterRename => change.update(&repo, i, &file(i)),
            }
            repo.ok(&["land"]);
        }
    });
}

#[divan::bench(consts=[false, true], args=[1, 30], sample_count=10, sample_size=1)]
fn replay_after_edits_then_moves<const GAP: bool>(bencher: Bencher<'_, '_>, count: usize) {
    let repo = common::Repo::new();
    for i in 0..20_000 {
        repo.write(&format!("f{i:05}"), "original\n");
    }
    let mut src = String::from("head\n");
    for i in 0..count {
        writeln!(src, "line {i}").expect("line");
    }
    repo.write("src", &src);
    repo.write("dst", if GAP { "head\ncall\nend\n" } else { "end\n" });
    repo.ok(&["land"]);
    if GAP {
        repo.write("dst", "head\ncall\nEND\n");
    } else {
        repo.write("f19999", "pending\n");
    }
    repo.ok(&["record"]);
    bench_replay(bencher, &repo, || {
        repo.ok(&["new", "--on", "main"]);
        if GAP {
            repo.write("dst", "head\nend\n");
            repo.ok(&["record"]);
            repo.move_second_line("src", "dst", 2);
            repo.ok(&["land"]);
        }
        for i in 0..count {
            repo.write(&format!("f{i:05}"), "edited\n");
            if !GAP {
                repo.ok(&["record"]);
                repo.move_second_line("src", "dst", 1);
            }
            repo.ok(&["land"]);
        }
    });
}

#[divan::bench(args=[(1, Edit), (100, Edit), (100, Add), (100, DeleteAfterRename), (100, DeleteAndEditAfterRename)], sample_count=3, sample_size=1)]
fn replay_lazy_pull_over_http(bencher: Bencher<'_, '_>, (count, change): (usize, Activity)) {
    let server = common::Server::start();
    let user = common::User::new("ada");
    let writer = common::Repo::clone(&user, &server.url(), &[]);
    let file = |i| format!("d{}/f{i}", i % 50);
    for i in 0..500 {
        writer.write(&file(i), "original");
    }
    writer.write("pending", "original");
    writer.ok(&["land"]);
    let mut next = 500;
    bencher
        .with_inputs(|| {
            if change.after_rename() && writer.path("renamed").exists() {
                std::fs::rename(writer.path("renamed"), writer.path(&file(499))).expect("reset");
                for i in 0..count {
                    writer.write(&file(i), "original");
                }
                writer.ok(&["land"]);
            }
            let reader = common::Repo::clone(&user, &server.url(), &[]);
            reader.write("pending", "edited");
            reader.ok(&["record"]);
            if change.after_rename() {
                writer.rename_for_replay(&file(499));
                writer.ok(&["land"]);
            }
            for i in 0..count {
                match change {
                    Add => {
                        writer.write(&file(next), "new");
                        next += 1;
                    }
                    Edit => {
                        let path = file(i % 50);
                        writer.write(&path, &format!("{}!", writer.read(&path)));
                    }
                    DeleteAfterRename | DeleteAndEditAfterRename => {
                        change.update(&writer, i, &file(i));
                    }
                }
                assert!(writer.ok(&["land"]).contains("Landed"));
            }
            reader
        })
        .bench_local_refs(|reader| {
            let output = reader.ok(&["pull"]);
            assert!(output.contains("Working copy") && !output.contains("Conflicts"));
        });
}

#[divan::bench(sample_count = 10, sample_size = 1)]
fn replay_after_unrelated_deletion(bencher: Bencher<'_, '_>) {
    replay_moves(bencher, 1, 10_000, "dst", |repo| {
        std::fs::remove_file(repo.path("obsolete")).expect("remove unrelated file");
        repo.ok(&["land"]);
    });
}

#[divan::bench(sample_count = 10, sample_size = 1)]
fn replay_after_unrelated_edit(bencher: Bencher<'_, '_>) {
    replay_moves(bencher, 1, 10_000, "other-dst", |repo| {
        repo.write("obsolete", "edited");
        repo.ok(&["land"]);
    });
}

#[divan::bench(sample_count = 10, sample_size = 1)]
fn replay_after_destination_edit(bencher: Bencher<'_, '_>) {
    replay_moves(bencher, 1, 10_000, "dst", |repo| {
        repo.write("another", "head\nother\nend\n");
        repo.move_second_line("another", "obsolete", 1);
        repo.ok(&["land"]);
        for suffix in ["extra", "footer"] {
            repo.write("dst", &format!("{}{suffix}\n", repo.read("dst")));
            repo.ok(&["land"]);
        }
    });
}

fn replay_moves(
    bencher: Bencher<'_, '_>,
    count: usize,
    files: usize,
    earlier_destination: &str,
    prepare: impl FnOnce(&common::Repo),
) {
    let repo = common::Repo::new();
    if files > 0 {
        repo.write("obsolete", "unrelated");
    }
    for i in 0..files {
        repo.write(&format!("other/{i}"), &i.to_string());
    }
    let mut dst = String::from("header\n");
    for i in 0..2000 {
        writeln!(dst, "line {i}").expect("line");
    }
    if earlier_destination != "dst" {
        repo.write(earlier_destination, &dst);
        dst.push_str("shared();\n");
    }
    repo.write("dst", &format!("{dst}end\n"));
    for i in 0..=count {
        repo.write(
            &format!("src{i}"),
            &format!("head\nmoved {i}\nshared();\nend\n"),
        );
    }
    repo.ok(&["land"]);
    let insert = |i: usize, before: usize, to: &str| {
        repo.apply_operations(serde_json::json!([{
            "op":"move", "from":format!("src{i}"), "range":{"start":2, "count":2},
            "to":to, "before":before
        }]));
    };
    insert(count, 2, "dst");
    bench_replay(bencher, &repo, || {
        for i in 0..count {
            repo.ok(&["new", "--on", "main"]);
            insert(i, 2002 + 2 * i, earlier_destination);
            repo.ok(&["land"]);
        }
        prepare(&repo);
    });
}

fn bench_replay(bencher: Bencher<'_, '_>, repo: &common::Repo, advance: impl FnOnce()) {
    let store = Store::new(repo.path(".origin"), Native::default());
    let id: origin_shared::RevisionId = repo.revision().parse().expect("revision ID");
    let pending = store.get(id).expect("pending");
    let base = store.base_snapshot(pending.base).expect("base");
    advance();
    let tip = store
        .head(&TargetName::MAIN)
        .expect("read head")
        .expect("main")
        .acceptance;
    let onto = store.get(tip).expect("acceptance").body().state;
    let run = || {
        store
            .replay_transfers(base, &pending, onto, Some(tip), || {
                origin_src::tree::OnConflict::KeepOurs
            })
            .expect("replay")
    };
    assert!(run().conflicts.is_empty());
    bencher.bench_local(run);
}

#[divan::bench(args=[500, 1000, 2500], sample_count=10, sample_size=1)]
fn draft_move_across_reorder(bencher: Bencher<'_, '_>, count: usize) {
    let mut text = String::new();
    for i in 0..count {
        writeln!(text, "fn f{i}() {{\n    body({i});\n}}\n").expect("function");
    }
    let split = text.find(&format!("fn f{}()", count / 10)).expect("split");
    let end = text.rfind("fn ").expect("last function");
    let reordered = [&text[split..end], &text[..split], &text[end..]].concat();
    let draft = format!("{text}fn extra() {{}}\n");
    Repo::new("[]").bench_draft_move(
        bencher,
        [draft, text, reordered],
        2 * count as u64 + 1,
        100,
        "",
        None,
    );
}

#[divan::bench(consts = [false, true], args=[1000, 10000, 50000], sample_count=10, sample_size=1)]
fn draft_move_past_deletion<const SWAP: bool>(bencher: Bencher<'_, '_>, lines: usize) {
    let repeated = "x\n".repeat(lines);
    let target = format!("a\nb\n{repeated}");
    let base = format!("removed\n{target}");
    let first = if SWAP { "b\na" } else { "a\nb" };
    let draft = format!(
        "removed\n{first}\n{repeated}{}new\n",
        "x\n".repeat(lines / 25)
    );
    let start = draft.lines().count() as u64;
    Repo::new("[]").bench_draft_move(bencher, [draft, base, target], start, 1, "", None);
}

#[divan::bench(args=[20_000, 50_000, 200_000], sample_count=10, sample_size=1)]
fn draft_move_after_rebase(bencher: Bencher<'_, '_>, lines: usize) {
    let repeated = "x\n".repeat(lines);
    let added = "x\n".repeat(lines / 100);
    let initial = format!("start\n    call();\nend\nobsolete\n{repeated}");
    let draft = format!("start\ncall();\nend\n{repeated}");
    let base = format!("{initial}{added}");
    let target = base.replace("obsolete\n", "");
    Repo::new("[]").bench_draft_move(
        bencher,
        [draft, base, target],
        2,
        1,
        "existing\n",
        Some((&initial, &added)),
    );
}

#[divan::bench(args=[2000, 3200], sample_count=10, sample_size=1)]
fn draft_move_into_existing_file(bencher: Bencher<'_, '_>, lines: usize) {
    let repeated = "x\n".repeat(lines);
    let initial = format!("head\n{repeated}keep\nx\nremoved\n");
    let draft = format!("HEAD\n{repeated}keep\nx\nremoved\n");
    let added = "footer\n";
    let base = format!("{initial}{added}");
    let target = base.replace("removed\n", "");
    Repo::new("[]").bench_draft_move(
        bencher,
        [draft, base, target],
        2,
        lines as u64,
        &"x\n".repeat(3000),
        Some((&initial, added)),
    );
}

impl Repo {
    fn bench_draft_move(
        &self,
        bencher: Bencher<'_, '_>,
        [draft, base, target]: [String; 3],
        start: u64,
        count: u64,
        destination: &str,
        rebase: Option<(&str, &str)>,
    ) {
        use origin_shared::RepoPath;
        use origin_shared::object::work::{Paths, Recipe, Transfer};
        let moved = start..start + count;
        let mut remaining = String::new();
        let mut inserted = String::new();
        for (n, line) in (1..).zip(draft.split_inclusive('\n')) {
            if moved.contains(&n) {
                inserted.push_str(line);
            } else {
                remaining.push_str(line);
            }
        }
        inserted.push_str(destination);
        let (initial, added) = rebase.unwrap_or_default();
        remaining.push_str(added);
        let files = [
            draft,
            base,
            target,
            remaining,
            inserted,
            destination.to_owned(),
            initial.to_owned(),
        ]
        .map(|s| EncodedObject::blob(s.as_bytes()));
        self.store.write_all(&files).expect("files");
        let [input, base, target, remaining, inserted, old, initial] = files.map(|file| {
            Some(TreeEntry {
                kind: EntryKind::File,
                id: file.id(),
            })
        });
        let src = origin_src::tree::FileChange {
            path: RepoPath::new("src").expect("path"),
            old: base,
            new: remaining,
        };
        let dst = origin_src::tree::FileChange {
            path: RepoPath::new("dst").expect("path"),
            old: old.filter(|_| !destination.is_empty()),
            new: inserted,
        };
        let transfer = Transfer {
            original: None,
            paths: Paths {
                from: Recipe::key(&src.path),
                to: Recipe::key(&dst.path),
            },
            start,
            count,
            before: 1,
            replaced: 0,
        };
        let run = || {
            self.store
                .removes_lines(
                    input,
                    base,
                    target,
                    &transfer,
                    Some((&src, &dst, rebase.and(initial))),
                )
                .expect("check move")
        };
        assert!(!run());
        bencher.bench_local(run);
    }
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
