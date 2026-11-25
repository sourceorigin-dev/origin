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
    .unwrap()
}

fn bases(history: &Ancestry<u8>, tips: &[u8]) -> Vec<u8> {
    let groups: Vec<_> = tips.iter().map(std::slice::from_ref).collect();
    history.best_common(&groups)
}

#[test]
fn the_newest_shared_ancestor_wins_however_far() {
    // 2 follows 1; 3 to 6 and 7 to 10 grow apart from 2, then each
    // lands a side line forked from 1: 1 is nearer, but 2 is newer.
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
    // 2 and 3 fork from 1, then each merges the other.
    let history = ancestry(&[(2, &[1]), (3, &[1]), (4, &[2, 3]), (5, &[3, 2])]);
    assert_eq!(bases(&history, &[4, 5]), [2, 3]);
    assert_eq!(bases(&history, &[4, 5, 3]), [3]);
    // Merging those two needs their own base.
    assert_eq!(history.best_common(&[&[2], &[3]]), [1]);
}

#[test]
fn unrelated_histories_have_none() {
    let history = ancestry(&[(2, &[1]), (4, &[3])]);
    assert_eq!(bases(&history, &[2, 4]), Vec::<u8>::new());
}

#[test]
fn truncated_history_reports_incomplete_when_hidden_parents_could_matter() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(
        dir.path().join(".origin"),
        origin_platform::Native::default(),
    );
    store.init().unwrap();
    let empty_obj = Tree::default().encode();
    let empty: TreeId = empty_obj.id().into();
    store.write_all(&[empty_obj]).unwrap();

    let unheld_intermediary = ancestry(&[(2, &[1]), (3, &[1]), (4, &[3])]);
    assert_eq!(
        unheld_intermediary
            .merge_base_checked(&store, &[2, 4], &HashSet::from([3]))
            .unwrap(),
        MergeBase::Incomplete,
        "truncated node above an older shared base may hide a newer base"
    );

    let crisscross = ancestry(&[(4, &[2, 3]), (5, &[3, 2])]);
    assert_eq!(
        crisscross
            .merge_base_checked(&store, &[4, 5], &HashSet::from([2, 3]))
            .unwrap(),
        MergeBase::Incomplete,
        "criss-cross bases truncated before their own shared ancestor"
    );

    let post_clone = ancestry(&[(2, &[1]), (3, &[1])]);
    assert_eq!(
        post_clone
            .merge_base_checked(&store, &[2, 3], &HashSet::from([1]))
            .unwrap(),
        MergeBase::Exact(Some(empty)),
        "truncation at or below the shared base cannot hide a newer base"
    );

    let fast_forward = ancestry(&[(2, &[1]), (3, &[2])]);
    assert_eq!(
        fast_forward
            .merge_base_checked(&store, &[1, 3], &HashSet::from([1, 3]))
            .unwrap(),
        MergeBase::Exact(Some(empty)),
        "one side descending from the other is exact despite truncation"
    );
}
