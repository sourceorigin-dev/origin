use origin_shared::{Record, Tree};

use super::*;

/// Builds the history of `edges`, each a record and its parents.
fn ancestry(edges: &[(u8, &[u8])]) -> Ancestry<u8> {
    let tips: Vec<_> = edges.iter().map(|&(id, _)| id).collect();
    let empty = Tree::default().encode().id().into();
    Ancestry::walk(&tips, |id| {
        let parents = edges.iter().find(|&&(of, _)| of == id).map(|&(_, p)| p);
        Ok::<_, ()>((parents.unwrap_or_default().to_vec(), empty))
    })
    .expect("the walk never fails")
}

fn bases(history: &Ancestry<u8>, tips: &[u8]) -> Vec<u8> {
    let groups: Vec<_> = tips.iter().map(std::slice::from_ref).collect();
    history.best_common(&groups)
}

#[test]
fn the_newest_shared_ancestor_wins_however_far() {
    let history = ancestry(&[
        (2, &[1]),
        (3, &[2]),
        (4, &[3]),
        (5, &[4]),
        (6, &[5]),
        (7, &[2]),
        (8, &[7]),
        (9, &[8]),
        (10, &[9]),
        (11, &[1]),
        (12, &[6, 11]),
        (13, &[1]),
        (14, &[10, 13]),
    ]);
    assert_eq!(bases(&history, &[12, 14]), [2]);
    assert_eq!(bases(&history, &[12, 6]), [6], "an ancestor of the other");
}

#[test]
fn criss_cross_merges_have_two_bases() {
    let history = ancestry(&[(2, &[1]), (3, &[1]), (4, &[2, 3]), (5, &[3, 2])]);
    assert_eq!(bases(&history, &[4, 5]), [2, 3]);
    assert_eq!(bases(&history, &[4, 5, 3]), [3]);
    assert_eq!(history.best_common(&[&[2], &[3]]), [1]);
}

#[test]
fn unrelated_histories_have_none() {
    let history = ancestry(&[(2, &[1]), (4, &[3])]);
    assert_eq!(bases(&history, &[2, 4]), Vec::<u8>::new());
}

#[test]
fn truncated_history_reports_incomplete_when_hidden_parents_could_matter() {
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let store = Store::new(dir.path().join(".origin"), origin_os::Native::default());
    store.init().expect("the repository initializes");
    let empty_obj = Tree::default().encode();
    let empty: TreeId = empty_obj.id().into();
    store.write_all(&[empty_obj]).expect("the tree is stored");

    let still = |_, _| Ok(Moves::default());

    let unheld_intermediary = ancestry(&[(2, &[1]), (3, &[1]), (4, &[3])]);
    assert_eq!(
        unheld_intermediary
            .merge_base_checked(&store, &[2, 4], &HashSet::from([3]), still)
            .expect("the merge base is computed"),
        MergeBase::Incomplete,
        "truncated node above an older shared base may hide a newer base"
    );

    let crisscross = ancestry(&[(4, &[2, 3]), (5, &[3, 2])]);
    assert_eq!(
        crisscross
            .merge_base_checked(&store, &[4, 5], &HashSet::from([2, 3]), still)
            .expect("the merge base is computed"),
        MergeBase::Incomplete,
        "criss-cross bases truncated before their own shared ancestor"
    );

    let post_clone = ancestry(&[(2, &[1]), (3, &[1])]);
    assert_eq!(
        post_clone
            .merge_base_checked(&store, &[2, 3], &HashSet::from([1]), still)
            .expect("the merge base is computed"),
        MergeBase::Exact(Some(empty), vec![Moves::default(); 2]),
        "truncation at or below the shared base cannot hide a newer base"
    );

    let fast_forward = ancestry(&[(2, &[1]), (3, &[2])]);
    assert_eq!(
        fast_forward
            .merge_base_checked(&store, &[1, 3], &HashSet::from([1, 3]), still)
            .expect("the merge base is computed"),
        MergeBase::Exact(Some(empty), vec![Moves::default(); 2]),
        "one side descending from the other is exact despite truncation"
    );
}
