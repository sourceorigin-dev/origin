//! Run the plugin against real working copy conflicts.

#![expect(clippy::expect_used, reason = "Test helpers fail by panicking.")]

#[path = "../../origin-src/tests/common/mod.rs"]
mod common;

use common::Repo;

#[test]
fn the_plugin_resolves_only_independent_unedited_additions() {
    let repo = Repo::new();
    let write = |field: &str, method: &str| {
        repo.write(
            "src/data.rs",
            &format!("#[derive(Debug)]\nstruct Data {{\n{field}}}\n"),
        );
        repo.write("methods.rs", &format!("impl Data {{\n{method}}}\n"));
        repo.write("edited.rs", &format!("struct Other {{\n{field}}}\n"));
        repo.write("collision.rs", &format!("struct Clash {{\n{field}}}\n"));
    };
    write("", "");
    repo.ok(&["land"]);
    write(
        "    /// Number of attempts.\n    a: u8,\n",
        "    fn a() {}\n",
    );
    let left = repo.change();
    repo.ok(&["new", "--on", "main"]);
    write(
        "    b: u8,\n",
        "    #[must_use]\n    fn b(flag: bool) -> bool { !flag }\n",
    );
    repo.write("collision.rs", "struct Clash {\n    a: u32,\n}\n");
    repo.ok(&["land"]);
    repo.ok(&["edit", &left]);
    let ours = repo.read("src/data.rs");
    repo.ok(&["pull"]);
    repo.write("edited.rs", "work in progress\n");
    assert_eq!(
        repo.ok(&["merge-rust", "--dry-run"]),
        "methods.rs\nsrc/data.rs\n"
    );
    assert_eq!(repo.read("src/data.rs"), ours);
    repo.ok(&["merge-rust"]);
    assert_eq!(
        repo.read("src/data.rs"),
        "#[derive(Debug)]\nstruct Data {\n    /// Number of attempts.\n    a: u8,\n    b: u8,\n}\n"
    );
    assert_eq!(
        repo.read("methods.rs"),
        "impl Data {\n    #[must_use]\n    fn b(flag: bool) -> bool { !flag }\n    fn a() {}\n}\n"
    );
    assert_eq!(repo.read("edited.rs"), "work in progress\n");
    assert_eq!(repo.ok(&["conflicts"]), "collision.rs\nedited.rs\n");
    assert!(repo.fails(&["land"]).contains("unresolved conflicts"));
}
