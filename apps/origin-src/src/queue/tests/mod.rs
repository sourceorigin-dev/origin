//! The queue's tests, grouped by topic, and the test repository they share.

mod changes;
mod conflicts;
mod evidence;
mod policy;
mod targets;

use origin_platform::Native;
use origin_shared::access::{Level, PathAccess};
use origin_shared::landing::{Blocked, Landing, Pending, Proposal};
use origin_shared::policy::Requirement;
use origin_shared::{
    AcceptanceBody, AttachmentId, Base, ChangeId, Digest, EncodedObject, Head, Inputs, Kind,
    NodeKey, PrincipalName, Record, RecordId, RepoPath, Revision, RevisionId, Source, Statement,
    StatementId, TargetName, Tree, TreeId, Verdict,
};

use super::*;
use crate::annotations::Annotations;
use crate::conflict::Conflicts;
use crate::permissions::{Caller, Scope};
use crate::policy::{Policy, PolicyError};
use crate::store::Store;
use crate::tree::tests::build;

/// A test repository whose `policy` and `main` targets the node `queue`
/// orders. `Repo::new` adds `extra` to its `policy.toml`.
pub(crate) struct Repo {
    _dir: tempfile::TempDir,
    pub(crate) store: Store,
    key: NodeKey,
}

impl Repo {
    pub(crate) fn new(extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("`tempfile::tempdir()` succeeds");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("`init()` succeeds");
        let key = NodeKey::from_bytes(&[7; 32]);
        let repo = Self {
            _dir: dir,
            store,
            key,
        };
        repo.queue()
            .init(&repo.policy_toml(extra))
            .expect("`init(&repo.policy_toml(extra))` succeeds");
        repo
    }

    /// Returns a `policy.toml` that makes this node the authority of `policy`,
    /// followed by `extra`.
    fn policy_toml(&self, extra: &str) -> String {
        format!(
            "[nodes]\nqueue = \"{}\"\n[targets.policy]\nauthority = \"node:queue\"\n{extra}",
            self.key.public()
        )
    }

    /// Writes a snapshot of `files`, with their contents, and returns its tree.
    pub(crate) fn files(&self, files: &[(&str, &str)]) -> TreeId {
        let blobs: Vec<_> = files
            .iter()
            .map(|(_, content)| EncodedObject::blob(content.as_bytes()))
            .collect();
        self.store
            .write_all(&blobs)
            .expect("`write_all(&blobs)` succeeds");
        build(&self.store, files)
    }

    pub(crate) fn queue(&self) -> Queue<'_> {
        Queue::new(
            &self.store,
            &self.key,
            PrincipalName::new("queue").expect("`PrincipalName::new()` succeeds"),
        )
    }

    pub(crate) fn tip(&self, target: &TargetName) -> Head {
        self.store
            .head(target)
            .expect("`head(target)` succeeds")
            .expect("`head(target)` yields a value")
    }

    fn state(&self, target: &TargetName) -> TreeId {
        self.store
            .get(self.tip(target).acceptance)
            .expect("`get(self.tip(target).acceptance)` succeeds")
            .body()
            .state
    }

    /// Writes a revision of `change` with `files`, made on `base`.
    pub(crate) fn revision(
        &self,
        change: u8,
        predecessors: &[RevisionId],
        base: Base,
        files: &[(&str, &str)],
    ) -> RevisionId {
        let encoded = Revision {
            change: ChangeId::from_bytes([change; 16]),
            predecessors: predecessors.to_vec(),
            base,
            deps: Vec::new(),
            snapshot: self.files(files),
            description: AttachmentId::from(EncodedObject::attachment(b"").id()),
            author: "user:ada".parse().expect("the text parses"),
        }
        .encode();
        self.store
            .write_all(std::slice::from_ref(&encoded))
            .expect("`write_all(std::slice::from_ref(&encoded))` succeeds");
        encoded.id().into()
    }

    /// Writes a revision of the new change `change` on the tip of `main`,
    /// adding `files` to `main`'s files.
    pub(crate) fn change_on_main(&self, change: u8, files: &[(&str, &str)]) -> RevisionId {
        let base = Base::Acceptance(self.tip(&TargetName::MAIN).acceptance);
        let mut all = self.main_files();
        all.extend(
            files
                .iter()
                .map(|&(path, content)| (path.to_owned(), content.to_owned())),
        );
        let all: Vec<_> = all.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
        self.revision(change, &[], base, &all)
    }

    /// Returns the files of `main`'s tip, with their contents.
    fn main_files(&self) -> Vec<(String, String)> {
        let empty = build(&self.store, &[]);
        self.store
            .diff(empty, self.state(&TargetName::MAIN))
            .expect("`diff(empty, self.state(&TargetName::MAIN))` succeeds")
            .into_iter()
            .map(|change| {
                let content = self
                    .store
                    .try_blob(change.new.expect("`new` yields a value").id)
                    .expect("`try_blob(change.new.id)` succeeds")
                    .expect("`try_blob(change.new.id)` yields a value");
                (
                    change.path.as_str().to_owned(),
                    String::from_utf8(content).expect("`String::from_utf8(content)` succeeds"),
                )
            })
            .collect()
    }

    pub(crate) fn land(&self, change: u8) -> Vec<Landing> {
        self.queue()
            .land_change(
                &mut self.annotations(),
                ChangeId::from_bytes([change; 16]),
                &TargetName::MAIN,
            )
            .expect("`land_change` succeeds")
    }

    pub(crate) fn annotations(&self) -> Annotations<'_> {
        Annotations::open(&self.store).expect("`Annotations::open(&self.store)` succeeds")
    }
}

fn change(id: u8) -> Proposal {
    Proposal::Change(ChangeId::from_bytes([id; 16]))
}

/// Returns the revision a landing landed. Panics if it landed no revision.
fn landed(landing: &Landing) -> RevisionId {
    match landing {
        Landing::Landed {
            source: Source::Revision(revision),
            ..
        } => *revision,
        other => panic!("expected a landed revision, got {other:?}"),
    }
}

/// Returns a passing `ci.test` result about `subject` from `issuer`, whose
/// inputs are `src`.
pub(crate) fn ci_test(subject: RevisionId, issuer: &str) -> Statement {
    Statement {
        subject: RecordId::Revision(subject),
        kind: Kind::new("ci.test").expect("`Kind::new()` succeeds"),
        verdict: Some(Verdict::Pass),
        issuer: issuer.parse().expect("`parse()` succeeds"),
        inputs: Some(Inputs {
            paths: vec![RepoPath::new("src").expect("the path is valid")],
            target_paths: Vec::new(),
            definition: Digest::of(b"cargo test"),
            toolchain: Digest::of(b"rustc"),
            external: false,
        }),
        payload: None,
        supersedes: None,
        promoted_from: None,
    }
}

/// Returns a repository whose `main` requires a passing `ci.test` from
/// `user:ci`.
fn requiring_ci() -> Repo {
    Repo::new(
        "[targets.main]\nauthority = \"node:queue\"\n\
         require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"user:ci\" }]\n",
    )
}
