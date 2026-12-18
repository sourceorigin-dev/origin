//! Tests for the evidence a policy requires: results, promoted or not.

use origin_shared::{Statement, Verdict};

use super::*;

#[test]
fn rebasing_requires_fresh_evidence_even_with_identical_inputs() {
    let repo = Repo::new(
        "[groups]\nrunners = [\"node:ci\"]\n[targets.main]\nauthority = \"node:queue\"\n\
         require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"group:runners\" }]\n",
    );
    let code = repo.change_on_main(1, &[("src/lib.rs", "fn a() {}")]);
    let docs = repo.change_on_main(2, &[("docs/guide.md", "# Guide")]);
    let waiting = repo.land(1);
    let [Landing::Pending(pending)] = &waiting[..] else {
        panic!("{waiting:?}")
    };
    assert!(matches!(&pending.blocked, Blocked::Evidence(missing) if missing.len() == 1));
    assert_eq!(
        Queue::pending(&repo.store).expect("`Queue::pending(&repo.store)` succeeds"),
        std::slice::from_ref(pending)
    );

    let annotations =
        Annotations::open(&repo.store).expect("`Annotations::open(&repo.store)` succeeds");
    annotations
        .issue(&ci_test(code, "user:mallory"), None)
        .expect("`issue()` succeeds");
    assert_eq!(repo.land(1), waiting);
    let result = annotations
        .issue(&ci_test(code, "node:ci"), None)
        .expect("`issue()` succeeds");
    let [landing] = &repo.land(1)[..] else {
        panic!()
    };
    let acceptance = repo
        .store
        .get(repo.tip(&TargetName::MAIN).acceptance)
        .expect("`get(repo.tip(&TargetName::MAIN).acceptance)` succeeds");
    assert_eq!(landed(landing), code);
    assert_eq!(acceptance.body().evidence, [result]);
    assert_eq!(
        Queue::pending(&repo.store).expect("`Queue::pending(&repo.store)` succeeds"),
        []
    );

    let [Landing::Pending(pending)] = &repo.land(2)[..] else {
        panic!("the rebased revision needs its own result")
    };
    let RecordId::Revision(rebased) = pending.subject else {
        panic!()
    };
    let direct = repo
        .annotations()
        .issue(&ci_test(rebased, "node:ci"), None)
        .expect("a fresh result");
    assert_eq!(landed(&repo.land(2)[0]), rebased);
    assert_ne!(rebased, docs);
    let acceptance = repo
        .store
        .get(repo.tip(&TargetName::MAIN).acceptance)
        .expect("`get(repo.tip(&TargetName::MAIN).acceptance)` succeeds");
    assert_eq!(acceptance.body().evidence, [direct]);
}

#[test]
fn results_from_another_target_never_count() {
    let require =
        "require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"group:runners\" }]\n";
    let repo = Repo::new(&format!(
        "[groups]\nrunners = [\"node:ci\"]\n[targets.main]\nauthority = \"node:queue\"\n\
         {require}[targets.release]\nauthority = \"node:queue\"\n{require}"
    ));
    let (main, overhaul) = (
        TargetName::MAIN,
        TargetName::new("overhaul").expect("the name is valid"),
    );
    let release = TargetName::new("release").expect("the name is valid");
    let queue = repo.queue();
    queue
        .create_target(&overhaul, &main)
        .expect("the target is created");
    queue
        .create_target(&release, &main)
        .expect("the target is created");
    let on_overhaul = Base::Acceptance(repo.tip(&overhaul).acceptance);
    let tested = repo.revision(2, &[], on_overhaul, &[("src/lib.rs", "fn a() {}")]);
    let change = ChangeId::from_bytes([2; 16]);
    queue
        .land_change(&mut repo.annotations(), change, &overhaul)
        .expect("the change lands");
    let issue = |statement: &Statement| {
        Annotations::open(&repo.store)
            .expect("the store opens")
            .issue(statement, None)
            .expect("the annotation is issued");
    };
    issue(&ci_test(tested, "node:ci"));
    let waits = |landing: &Landing| matches!(landing, Landing::Pending(pending) if matches!(pending.blocked, Blocked::Evidence(_)));

    let Landing::Pending(on_release) = queue
        .land_target(&mut repo.annotations(), &overhaul, &release)
        .expect("the target lands")
    else {
        panic!("the overhaul's own result doesn't count on release")
    };
    issue(&Statement {
        subject: on_release.subject,
        ..ci_test(tested, "node:ci")
    });

    let landing = queue
        .land_target(&mut repo.annotations(), &overhaul, &main)
        .expect("the target lands");
    assert!(waits(&landing), "{landing:?}");
}

#[test]
fn forged_promotions_are_no_evidence() {
    let repo = requiring_ci();
    let failed = repo.change_on_main(1, &[("src/lib.rs", "bad")]);
    let mut original = ci_test(failed, "user:ci");
    original.verdict = Some(Verdict::Fail);
    let id = Annotations::open(&repo.store)
        .expect("`Annotations::open(&repo.store)` succeeds")
        .issue(&original, None)
        .expect("`issue(&original, None)` succeeds");
    let forged = Statement {
        verdict: Some(Verdict::Pass),
        issuer: "user:eve".parse().expect("`parse()` succeeds"),
        promoted_from: Some(id),
        ..original.clone()
    };
    let old = repo.change_on_main(3, &[("src/lib.rs", "bad")]);
    let docs = repo.change_on_main(2, &[("src/lib.rs", "bad"), ("docs", "d")]);
    let mut external = ci_test(old, "user:ci");
    external
        .inputs
        .as_mut()
        .expect("`as_mut()` yields a value")
        .external = true;
    let external_id: StatementId = external.encode().id().into();
    let reused = Statement {
        subject: RecordId::Revision(docs),
        issuer: "user:eve".parse().expect("`parse()` succeeds"),
        promoted_from: Some(external_id),
        ..external.clone()
    };
    repo.store
        .write_all(&[external.encode()])
        .expect("`write_all(&[external.encode()])` succeeds");
    repo.store
        .write_all(&[forged.encode(), reused.encode()])
        .expect("`write_all(&[forged.encode(), reused.encode()])` succeeds");
    assert!(matches!(repo.land(1)[..], [Landing::Pending(_)]));
    assert!(matches!(repo.land(2)[..], [Landing::Pending(_)]));
}

#[test]
fn an_explicit_promotion_cannot_satisfy_policy() {
    let repo = requiring_ci();
    let old = repo.change_on_main(1, &[("src/lib.rs", "code")]);
    let new = repo.change_on_main(2, &[("src/lib.rs", "code"), ("docs", "new")]);
    let original = ci_test(old, "user:ci");
    let annotations =
        Annotations::open(&repo.store).expect("`Annotations::open(&repo.store)` succeeds");
    annotations
        .issue(&original, None)
        .expect("`issue(&original, None)` succeeds");
    Annotations::open(&repo.store)
        .expect("the store opens")
        .promote(
            RecordId::Revision(new),
            &"node:queue".parse().expect("the text parses"),
            |_| Ok(true),
        )
        .expect("the promotion is checked");
    assert!(matches!(repo.land(2)[..], [Landing::Pending(_)]));
}
