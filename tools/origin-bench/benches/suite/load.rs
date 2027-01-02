//! Benchmarks a server that up to 100 agents use at once, over HTTP on
//! localhost: how long each agent waits, and how many operations the server
//! handles in a second. The agents share the machine with the server, and
//! never pause.

use origin_bench::{Bench, suite};
use origin_shared::api::{At, BrowseQuery, FetchRecords, LandRequest, TargetInfo};
use origin_shared::landing::{Landing, Proposal};
use origin_shared::pack::Pack;
use origin_shared::{
    Base, EncodedObject, EntryKind, Record, RecordId, RepoPath, TargetName, Tree, TreeEntry,
};

use crate::fixtures::{Repository, Served, own_statement, records};
use crate::http::serve;

suite!("load":
    read[1, 10, 100],
    write[1, 10, 100],
    land[1, 10, 100],
);

/// Fetches one record.
fn read(bench: &mut Bench<'_>, agents: u32) {
    let repository = Repository::new();
    let records = records(1_000);
    repository
        .store()
        .write_all(&records)
        .expect("the records are written");
    let served = Served::new(repository);
    bench.run_at_once(agents, |agent| {
        let mut next = agent as usize;
        let (served, records) = (&served, &records);
        move || {
            next = (next + 1) % records.len();
            let request = FetchRecords {
                ids: vec![records[next].id()],
            };
            served.answer(served.sdk.fetch_records(&request));
        }
    });
}

/// Puts one statement, durably.
fn write(bench: &mut Bench<'_>, agents: u32) {
    let (served, revision) = serve();
    bench.run_at_once(agents, |agent| {
        let mut next = 0;
        let served = &served;
        move || {
            next += 1;
            let kind = format!("bench.a{agent}.k{next}");
            let objects = vec![own_statement(revision, &kind)];
            served.answer(served.sdk.put_records(&Pack { objects }));
        }
    });
}

/// Does what an agent does to land an edit of a file of its own: finds the
/// tip of `main` and its files, puts a change on it, and lands the change. The
/// server rebases it onto what the other agents landed meanwhile.
fn land(bench: &mut Bench<'_>, agents: u32) {
    let served = Served::new(Repository::new());
    bench.run_at_once(agents, |agent| {
        let mut version = 0_u32;
        let served = &served;
        move || {
            version += 1;
            let content = format!("edit {version} by agent {agent}\n");
            served.land_edit(&format!("file-{agent}"), &content);
        }
    });
}

impl Served {
    /// Lands a change that writes `content` to the file `name` at the root of
    /// `main`, with the SDK alone.
    fn land_edit(&self, name: &str, content: &str) {
        let targets = self.answer(self.sdk.targets());
        let tip = TargetInfo::tip(&targets, &TargetName::MAIN).expect("the target exists");
        let root = BrowseQuery {
            at: At::Record(RecordId::Acceptance(tip)),
            path: RepoPath::default(),
        };
        let mut tree = Tree::default();
        for entry in self.answer(self.sdk.tree(&root)).entries {
            let (kind, id) = (entry.kind, entry.id);
            tree.insert(entry.name, TreeEntry { kind, id });
        }
        let file = EncodedObject::blob(content.as_bytes());
        let entry = TreeEntry {
            kind: EntryKind::File,
            id: file.id(),
        };
        tree.insert(name.parse().expect("the name is valid"), entry);
        let tree = tree.encode();
        let (change, records) = self
            .repository
            .change(Base::Acceptance(tip), tree.id().into());
        let objects = [file, tree].into_iter().chain(records).collect();
        self.answer(self.sdk.put_records(&Pack { objects }));
        let request = LandRequest {
            proposal: Proposal::Change(change.id),
            onto: None,
        };
        let landed = self.answer(self.sdk.land(&request)).landings;
        assert!(matches!(landed[..], [Landing::Landed { .. }]), "{landed:?}");
    }
}
