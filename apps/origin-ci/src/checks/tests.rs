use std::slice;

use super::*;

const LINT_AND_LINKS: &str = "[checks.lint]\ncommand = \"cargo clippy\"\n\
    inputs = [\"src\", \"Cargo.toml\"]\ntoolchain = \"rustc -V\"\n\
    [checks.links]\ncommand = \"lychee docs\"\nexternal = true\n";

#[test]
fn parses_checks_by_kind() {
    let checks = Checks::parse(LINT_AND_LINKS, Defined::InSnapshot).expect("the checks parse");
    let lint = checks
        .get(&Kind::new("ci.lint").expect("the kind is valid"))
        .expect("the lint check is defined");
    assert_eq!(
        lint.inputs,
        [
            RepoPath::new("src").expect("the path is valid"),
            RepoPath::new("Cargo.toml").expect("the path is valid"),
            RepoPath::new("checks.toml").expect("the path is valid"),
        ],
        "the checks are an input of each"
    );
    assert_eq!(lint.target_inputs, []);
    assert_eq!(lint.toolchain.as_deref(), Some("rustc -V"));
    let links = checks
        .get(&Kind::new("ci.links").expect("the kind is valid"))
        .expect("the links check is defined");
    assert_eq!(
        Checks::kind("links").expect("the kind is valid"),
        links.kind
    );
    assert_eq!(links.inputs, [RepoPath::root()], "the whole snapshot");
    assert!(links.external && links.inputs(b"").external);
    assert_eq!(checks.iter().count(), 2);

    let parse = |text| Checks::parse(text, Defined::InSnapshot);
    assert!(
        parse("[checks.Lint]\ncommand = \"x\"\n").is_err(),
        "not a kind"
    );
    assert!(
        parse("[checks.lint]\ncmd = \"x\"\n").is_err(),
        "unknown key"
    );
    assert_eq!(parse("").expect("the empty text parses"), Checks::default());
}

#[test]
fn checks_in_force_on_a_target_read_it_there() {
    let checks = Checks::parse(LINT_AND_LINKS, Defined::OnTarget).expect("the checks parse");
    let file = RepoPath::new(Checks::FILE).expect("the path is valid");
    for check in checks.iter() {
        assert_eq!(check.target_inputs, slice::from_ref(&file), "{check:?}");
        assert!(!check.inputs.contains(&file), "{check:?}");
    }
    let lint = checks
        .get(&Kind::new("ci.lint").expect("the kind is valid"))
        .expect("the lint check is defined");
    let in_snapshot = Checks::parse(LINT_AND_LINKS, Defined::InSnapshot).expect("the checks parse");
    let ran = lint.inputs(b"rustc 1.99.0");
    assert_eq!(ran.target_paths, [file]);
    assert_ne!(
        ran,
        in_snapshot
            .get(&lint.kind)
            .expect("the lint check is defined")
            .inputs(b"rustc 1.99.0")
    );
}

#[test]
fn inputs_follow_the_command_and_toolchain() {
    let check = |command: &str| Check {
        kind: Kind::new("ci.test").expect("the kind is valid"),
        command: command.to_owned(),
        inputs: vec![RepoPath::new("src").expect("the path is valid")],
        target_inputs: Vec::new(),
        toolchain: None,
        external: false,
    };
    let inputs = check("cargo test").inputs(b"rustc 1.99.0");
    assert_eq!(inputs, check("cargo test").inputs(b"rustc 1.99.0"));
    assert_ne!(
        inputs,
        check("cargo test --release").inputs(b"rustc 1.99.0")
    );
    assert_ne!(inputs, check("cargo test").inputs(b"rustc 1.100.0"));
}

#[test]
fn adhoc_checks_quote_their_words() {
    let words = ["A=1", "printf", "%s\\n", "a b", "it's", ""].map(String::from);
    let check = Check::adhoc("say", &words, Vec::new(), None, false).expect("the check is built");
    assert_eq!(check.kind, Checks::kind("say").expect("the kind is valid"));
    assert_eq!(check.command, r"'A=1' printf '%s\n' 'a b' 'it'\''s' ''");
    assert_eq!(check.inputs, [RepoPath::root()], "the whole snapshot");
    assert_eq!(check.target_inputs, [], "no checks.toml");
}
