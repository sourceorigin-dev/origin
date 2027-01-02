use std::cell::Cell;
use std::fs;
use std::path::PathBuf;

use origin_bench::{Bench, FixtureTree};
use origin_os::Native;
use origin_src::config::Tokens;
use origin_src::store::Store;
use origin_workspace::Workspace;
use origin_workspace::layout::Layout;

use super::{Served, User};

/// A user's working copy, on a new change on the tip of `main`.
pub struct Project {
    pub user: User,
    /// Holds the working copy, and the workspaces made beside it.
    dir: tempfile::TempDir,
    files: FixtureTree,
    /// Counts the edits of its files and the paths [`Project::sibling`]
    /// returned.
    version: Cell<u64>,
}

impl Project {
    /// Returns files like those of a large repository, `files` of them.
    pub fn tree(files: u32) -> FixtureTree {
        FixtureTree {
            files: files as usize,
            ..FixtureTree::LARGE
        }
    }

    /// Creates a repository whose `main` holds `files` files.
    pub fn new(files: u32) -> Self {
        let project = Self::empty(files);
        project.origin(&["init"]);
        project
            .files
            .write(&project.root())
            .expect("the files are written");
        project.origin(&["describe", "Import"]);
        project.origin(&["land"]);
        project.start();
        User::settle(&project.root());
        project
    }

    /// Clones the repository of `served`, whose `main` holds `files` files.
    pub fn clone_of(served: &Served, files: u32) -> Self {
        let project = Self::empty(files);
        project.origin(&["clone", &served.url.to_string(), "."]);
        User::settle(&project.root());
        project
    }

    fn empty(files: u32) -> Self {
        let project = Self {
            user: User::new(),
            dir: tempfile::tempdir().expect("a temporary directory is created"),
            files: Self::tree(files),
            version: Cell::new(0),
        };
        fs::create_dir(project.root()).expect("the directory is created");
        project
    }

    /// Returns the root of the working copy.
    pub fn root(&self) -> PathBuf {
        self.dir.path().join("demo")
    }

    /// Runs `origin` in the working copy.
    pub fn origin(&self, args: &[&str]) {
        self.user.origin(&self.root(), args);
    }

    /// Measures running `origin` with `args` in the working copy, without a
    /// setup.
    pub fn measure(&self, bench: &mut Bench<'_>, args: &[&str]) {
        bench.run(|| self.origin(args));
    }

    /// Starts a new change on the tip of `main`.
    pub fn start(&self) {
        self.origin(&["new", "--on", "main"]);
    }

    /// Edits `count` files, differently each time.
    pub fn edit(&self, count: u32) {
        self.version.set(self.version.get() + 1);
        self.files
            .edit(&self.root(), count as usize, self.version.get())
            .expect("the files are edited");
    }

    pub fn write(&self, path: &str, content: &str) {
        fs::write(self.root().join(path), content).expect("the file is written");
    }

    pub fn store(&self) -> Store {
        Store::new(self.root().join(Layout::DIR), Native::default())
    }

    /// Returns the id of the working copy's change.
    pub fn change(&self) -> String {
        let workspace =
            Workspace::discover(&self.root(), &Tokens::default()).expect("the working copy opens");
        let revision = self
            .store()
            .get(workspace.revision())
            .expect("the revision is read");
        revision.change.to_string()
    }

    /// Starts a change with two heads, which changed the same line of a file,
    /// as two agents working on one change leave it.
    pub fn diverge(&self) {
        self.start();
        self.write("shared", "base\n");
        self.origin(&["record"]);
        let pointer = self.root().join(Layout::DIR).join("workspace");
        let started = fs::read(&pointer).expect("the pointer is read");
        self.write("shared", "left\n");
        self.origin(&["record"]);
        fs::write(&pointer, started).expect("the pointer is written");
        self.write("shared", "right\n");
        self.origin(&["record"]);
    }

    /// Returns a path beside the working copy, different each time.
    pub fn sibling(&self) -> String {
        self.version.set(self.version.get() + 1);
        let name = format!("workspace-{}", self.version.get());
        let path = self.dir.path().join(name);
        path.to_str().expect("the path is UTF-8").to_owned()
    }
}
