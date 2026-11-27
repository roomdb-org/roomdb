/// Serializable snapshot isolation: the anomalies it must refuse, and the ones it must allow.
mod serializable {
    use crate::btree::BTree;
    use roomdb_common::Error;
    use roomdb_sim::SimVfs;

    const PAGE: u32 = 4096;

    /// Write skew: each transaction reads both keys, then writes one of them. Under plain
    /// snapshot isolation both would commit, and no serial order gives that result.
    #[test]
    fn write_skew_is_refused() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let setup = tree.begin().unwrap();
        tree.put(setup, b"a", b"1").unwrap();
        tree.put(setup, b"b", b"1").unwrap();
        tree.commit(setup).unwrap();

        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        for t in [t1, t2] {
            assert_eq!(tree.get(t, b"a").unwrap(), Some(b"1".to_vec()));
            assert_eq!(tree.get(t, b"b").unwrap(), Some(b"1".to_vec()));
        }
        tree.put(t1, b"a", b"0").unwrap();
        assert!(
            matches!(tree.put(t2, b"b", b"0"), Err(Error::Conflict(_))),
            "the second writer must be refused"
        );
        tree.rollback(t2).unwrap();
        tree.commit(t1).unwrap();

        let check = tree.begin_snapshot().unwrap();
        assert_eq!(tree.get(check, b"a").unwrap(), Some(b"0".to_vec()));
        assert_eq!(tree.get(check, b"b").unwrap(), Some(b"1".to_vec()));
        tree.commit(check).unwrap();
    }

    /// Transactions that touch disjoint keys have no dependency between them, so both commit.
    #[test]
    fn disjoint_transactions_both_commit() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        assert_eq!(tree.get(t1, b"a").unwrap(), None);
        assert_eq!(tree.get(t2, b"c").unwrap(), None);
        tree.put(t1, b"b", b"1").unwrap();
        tree.put(t2, b"d", b"2").unwrap();
        tree.commit(t1).unwrap();
        tree.commit(t2).unwrap();
    }

    /// First committer wins: a write to a key that changed after the transaction began is refused.
    #[test]
    fn first_committer_wins() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        let t2 = tree.begin().unwrap();
        tree.put(t2, b"k", b"second").unwrap();
        tree.commit(t2).unwrap();
        assert!(matches!(
            tree.put(t1, b"k", b"first"),
            Err(Error::Conflict(_))
        ));
        tree.rollback(t1).unwrap();
        let check = tree.begin().unwrap();
        assert_eq!(tree.get(check, b"k").unwrap(), Some(b"second".to_vec()));
        tree.commit(check).unwrap();
    }

    /// A read that skips a version written before the read began is a dependency too. Here
    /// `r` reads `x` at its old value after `w` wrote and committed it, then writes `y`, which
    /// `w` read. Each must serialize before the other, so `r`'s write is refused.
    #[test]
    fn reading_an_overwritten_version_is_a_dependency() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        let setup = tree.begin().unwrap();
        tree.put(setup, b"x", b"0").unwrap();
        tree.put(setup, b"y", b"0").unwrap();
        tree.commit(setup).unwrap();

        let w = tree.begin().unwrap();
        assert_eq!(tree.get(w, b"y").unwrap(), Some(b"0".to_vec()));
        let r = tree.begin().unwrap();
        tree.put(w, b"x", b"1").unwrap();
        tree.commit(w).unwrap();
        assert_eq!(tree.get(r, b"x").unwrap(), Some(b"0".to_vec()));
        assert!(
            matches!(tree.put(r, b"y", b"1"), Err(Error::Conflict(_))),
            "the reader's write must be refused"
        );
        tree.rollback(r).unwrap();
    }

    /// Committed transactions that nothing overlaps are forgotten, so tracking stays small.
    #[test]
    fn dependency_tracking_is_pruned_after_commits() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, "db", PAGE, 8).unwrap();
        for i in 0..500u32 {
            let t = tree.begin().unwrap();
            assert_eq!(tree.get(t, &i.to_be_bytes()).unwrap(), None);
            tree.put(t, &i.to_be_bytes(), b"v").unwrap();
            tree.commit(t).unwrap();
        }
        assert!(
            tree.ssi_tracked() <= 2,
            "tracking holds {} transactions",
            tree.ssi_tracked()
        );
    }
}

/// A committed transaction that still overlaps a running one must keep its dependencies. Here
/// `x` reads `k2`, which `w` overwrites and commits before `r` begins. `x` then commits, and
/// `r` reads `k3`, which `x` wrote. That makes `x` a pivot, so `r` must be refused. Forgetting
/// `w` when `x` commits would hide the pivot.
#[test]
fn a_committed_pivot_is_found_after_an_unrelated_commit() {
    use crate::btree::BTree;
    use roomdb_sim::SimVfs;

    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 8).unwrap();
    let setup = tree.begin().unwrap();
    tree.put(setup, b"k2", b"old").unwrap();
    tree.commit(setup).unwrap();

    let x = tree.begin().unwrap();
    assert_eq!(tree.get(x, b"k2").unwrap(), Some(b"old".to_vec()));
    let w = tree.begin().unwrap();
    tree.put(w, b"k2", b"new").unwrap();
    tree.commit(w).unwrap();
    let r = tree.begin().unwrap();
    tree.put(x, b"k3", b"x").unwrap();
    tree.commit(x).unwrap();
    assert!(tree.get(r, b"k3").is_err());
}
