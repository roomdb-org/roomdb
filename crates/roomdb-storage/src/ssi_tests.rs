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

/// Serializable range reads: a scan records an interval, and a write inside it creates the same
/// edge a point read does. These drive [`Ssi`] directly, so the edges and refusals are visible.
mod ranges {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ops::{Bound, RangeBounds};

    use proptest::prelude::*;

    use crate::ssi::{Doom, Ssi};
    use crate::wal::TxnId;

    use Bound::{Excluded, Included, Unbounded};

    const A: &[u8] = b"a";
    const B: &[u8] = b"b";
    const C: &[u8] = b"c";
    const D: &[u8] = b"d";

    /// A scan's lower and upper ends, owned, as the model keeps them.
    type Scan = (Bound<Vec<u8>>, Bound<Vec<u8>>);

    /// A scan's ends, the key to write, and whether that write creates an edge.
    type Case = (
        Bound<&'static [u8]>,
        Bound<&'static [u8]>,
        &'static [u8],
        bool,
    );

    /// A tracker with the given transactions begun, in order.
    fn begun(ids: &[TxnId]) -> Ssi {
        let mut ssi = Ssi::default();
        for &t in ids {
            ssi.begin(t);
        }
        ssi
    }

    /// Whether the tracker holds an edge `from -> to`.
    fn has_edge(ssi: &Ssi, from: TxnId, to: TxnId) -> bool {
        ssi.out.get(&from).is_some_and(|set| set.contains(&to))
    }

    /// The write skew shape, with a range read: `t1` scans `[a, c)`, then writes `z`, which
    /// `t2` read. `t2` then writes `b`, inside `t1`'s range. Each reads what the other wrote, so
    /// each is a pivot, and the second writer is refused.
    #[test]
    fn a_range_reader_and_a_writer_inside_it_form_a_pivot_that_is_refused() {
        let (t1, t2) = (1, 2);
        let mut ssi = begun(&[t1, t2]);
        ssi.read_range(t1, Included(A), Excluded(C));
        ssi.read(t2, b"z");

        assert!(ssi.wrote(t1, b"z").is_empty(), "one edge, no pivot yet");
        assert!(has_edge(&ssi, t2, t1));

        let pivots = ssi.wrote(t2, B);
        assert!(
            has_edge(&ssi, t1, t2),
            "the range reader must serialize before the writer"
        );
        assert!(ssi.is_pivot(t1) && ssi.is_pivot(t2));
        assert!(!pivots.is_empty());
        assert!(
            ssi.resolve(t2, &pivots),
            "the current writer completes the pivot and must fail"
        );
    }

    /// A key outside the scanned interval creates no edge, on either side of it.
    #[test]
    fn a_write_outside_the_range_makes_no_edge() {
        let mut ssi = begun(&[1, 2]);
        ssi.read_range(1, Included(B), Excluded(D));
        assert!(ssi.wrote(2, A).is_empty());
        assert!(ssi.wrote(2, b"e").is_empty());
        assert_eq!(ssi.out.get(&1), None);
        assert_eq!(ssi.inn.get(&2), None);
    }

    /// A writer at each end of an interval: an included end takes the key, an excluded end
    /// does not.
    #[test]
    fn the_range_ends_decide_a_writer_at_the_exact_bound() {
        let cases: [Case; 4] = [
            (Included(B), Excluded(D), B, true),
            (Included(B), Excluded(D), D, false),
            (Excluded(B), Included(D), B, false),
            (Excluded(B), Included(D), D, true),
        ];
        for (lo, hi, key, expect) in cases {
            let mut ssi = begun(&[1, 2]);
            ssi.read_range(1, lo, hi);
            ssi.wrote(2, key);
            assert_eq!(
                has_edge(&ssi, 1, 2),
                expect,
                "range {lo:?}..{hi:?}, key {key:?}"
            );
        }
    }

    /// A writer that began after the reader committed is not concurrent with it, so no edge
    /// forms. The reader stays tracked because an active transaction overlaps it.
    #[test]
    fn a_writer_that_starts_after_the_reader_committed_makes_no_edge() {
        let mut ssi = begun(&[1, 3]);
        ssi.read_range(1, Included(A), Excluded(C));
        ssi.committed(1, 4);
        assert_eq!(
            ssi.tracked_len(),
            2,
            "the reader overlaps the active transaction 3"
        );
        ssi.begin(5);
        assert!(ssi.wrote(5, B).is_empty());
        assert_eq!(ssi.out.get(&1), None);
    }

    /// A write committed before the scan began is not a dependency of that scan.
    #[test]
    fn a_write_committed_before_the_scan_began_makes_no_edge() {
        let mut ssi = begun(&[1]);
        ssi.wrote(1, B);
        ssi.committed(1, 2);
        ssi.begin(3);
        ssi.read_range(3, Included(A), Excluded(C));
        assert_eq!(ssi.out.len(), 0);
        assert_eq!(ssi.inn.len(), 0);
    }

    /// A committed scanner keeps its range while an overlapping transaction is active. Here
    /// `x` scans `[a, c)`, and `q` reads `z`, which `x` then writes, so `q -> x`. `x` commits
    /// with `q` and `w` still running. `w` then writes `b`, which `x` scanned, so `x -> w`, and
    /// `x` is a committed pivot. `w` must be refused. Forgetting `x`'s range at its commit
    /// would hide the pivot.
    #[test]
    fn a_committed_range_reader_keeps_its_place_while_an_overlapping_transaction_is_active() {
        let (x, q, w) = (1, 2, 3);
        let mut ssi = begun(&[x, q, w]);
        ssi.read_range(x, Included(A), Excluded(C));
        ssi.read(q, b"z");
        assert!(ssi.wrote(x, b"z").is_empty());
        ssi.committed(x, 10);
        assert_eq!(ssi.tracked_len(), 3, "x overlaps q and w, so it is kept");
        assert_eq!(ssi.ranges_len(), 1, "x keeps its range");

        let pivots = ssi.wrote(w, B);
        assert!(has_edge(&ssi, x, w));
        assert!(pivots.contains(&x), "x is now a pivot");
        assert!(
            ssi.resolve(w, &pivots),
            "a committed pivot must fail the current writer"
        );
    }

    /// Once nothing overlaps a committed scanner, it and its range are forgotten together.
    #[test]
    fn a_committed_range_reader_is_forgotten_with_its_range() {
        let mut ssi = begun(&[1]);
        ssi.read_range(1, Included(A), Excluded(C));
        ssi.committed(1, 2);
        assert_eq!(ssi.tracked_len(), 0);
        assert_eq!(ssi.ranges_len(), 0);
    }

    /// Rolling a transaction back drops its scans, so a later write into the range has no edge.
    #[test]
    fn forget_drops_the_range_reads_of_a_transaction() {
        let mut ssi = begun(&[1, 2]);
        ssi.read_range(1, Included(A), Excluded(C));
        ssi.forget(1);
        assert_eq!(ssi.ranges_len(), 0);
        assert!(ssi.wrote(2, B).is_empty());
        assert_eq!(ssi.out.get(&1), None);
    }

    /// Scans by untracked transactions are not recorded, as with point reads.
    #[test]
    fn read_range_ignores_untracked_transactions() {
        let mut ssi = Ssi::default();
        ssi.read_range(7, Unbounded, Unbounded);
        assert_eq!(ssi.ranges_len(), 0);
    }

    /// Identical scans by one transaction are stored once.
    #[test]
    fn repeated_identical_scans_are_stored_once() {
        let mut ssi = begun(&[1]);
        for _ in 0..50 {
            ssi.read_range(1, Included(A), Excluded(C));
        }
        assert_eq!(ssi.ranges.get(&1).map(BTreeSet::len), Some(1));
    }

    /// Brute-force oracle. It keeps every transaction that began, with its commit position, and
    /// every read, with no pruning. Edges and pivots come from the definitions alone, and
    /// interval membership comes from std's `RangeBounds`.
    #[derive(Default)]
    struct Model {
        clock: u64,
        /// Transactions not rolled back, with their commit position if committed.
        spans: BTreeMap<TxnId, Option<u64>>,
        doomed: BTreeSet<TxnId>,
        points: BTreeMap<TxnId, BTreeSet<Vec<u8>>>,
        scans: BTreeMap<TxnId, Vec<Scan>>,
        edges: BTreeSet<(TxnId, TxnId)>,
    }

    impl Model {
        fn tick(&mut self) -> u64 {
            self.clock += 1;
            self.clock
        }

        /// Overlap as the definition states it: each ended after the other began. A begin
        /// position is the transaction id.
        fn overlaps(&self, a: TxnId, b: TxnId) -> bool {
            let ends_after = |t: TxnId, other: TxnId| match self.spans[&t] {
                None => true,
                Some(commit) => commit > other,
            };
            ends_after(a, b) && ends_after(b, a)
        }

        fn read_key(&self, r: TxnId, key: &[u8]) -> bool {
            let owned = key.to_vec();
            self.points
                .get(&r)
                .is_some_and(|keys| keys.contains(&owned))
                || self.scans.get(&r).is_some_and(|scans| {
                    scans
                        .iter()
                        .any(|(lo, hi)| (lo.clone(), hi.clone()).contains(&owned))
                })
        }

        fn is_pivot(&self, t: TxnId) -> bool {
            self.edges.iter().any(|&(r, _)| r == t) && self.edges.iter().any(|&(_, w)| w == t)
        }

        /// Adds every edge the write makes. Returns the pivots among the edge ends, as
        /// [`Ssi::wrote`] reports them.
        fn write(&mut self, w: TxnId, key: &[u8]) -> BTreeSet<TxnId> {
            let readers: Vec<TxnId> = self
                .spans
                .keys()
                .copied()
                .filter(|&r| r != w && self.read_key(r, key) && self.overlaps(r, w))
                .collect();
            let mut ends = BTreeSet::new();
            for r in readers {
                self.edges.insert((r, w));
                ends.insert(r);
                ends.insert(w);
            }
            ends.into_iter().filter(|&t| self.is_pivot(t)).collect()
        }

        fn must_fail(&self, current: TxnId, pivots: &BTreeSet<TxnId>) -> bool {
            pivots
                .iter()
                .any(|&p| p == current || self.spans[&p].is_some())
        }

        fn open(&self) -> Vec<TxnId> {
            self.spans
                .iter()
                .filter(|(_, c)| c.is_none())
                .map(|(&t, _)| t)
                .collect()
        }

        fn remove(&mut self, t: TxnId) {
            self.spans.remove(&t);
            self.doomed.remove(&t);
            self.points.remove(&t);
            self.scans.remove(&t);
            self.edges.retain(|&(r, w)| r != t && w != t);
        }

        /// Checks the tracker against the model: its edges between tracked transactions, its
        /// pivots, its doom marks, and the open set. Every model edge must still have both ends
        /// tracked, so pruning never drops a transaction that still has a dependency.
        fn check(&self, ssi: &Ssi) {
            for &(r, w) in &self.edges {
                assert!(
                    ssi.tracked.contains_key(&r) && ssi.tracked.contains_key(&w),
                    "pruning dropped {r} or {w} while they still have an edge"
                );
            }
            for &a in ssi.tracked.keys() {
                assert!(
                    self.spans.contains_key(&a),
                    "tracks {a}, which the model rolled back"
                );
                assert_eq!(ssi.is_pivot(a), self.is_pivot(a), "pivot status of {a}");
                assert_eq!(
                    ssi.doom_reason(a).is_some(),
                    self.doomed.contains(&a),
                    "doom of {a}"
                );
                for &b in ssi.tracked.keys() {
                    if a != b {
                        assert_eq!(
                            has_edge(ssi, a, b),
                            self.edges.contains(&(a, b)),
                            "edge {a} -> {b}"
                        );
                    }
                }
            }
            assert!(
                ssi.ranges.keys().all(|t| ssi.tracked.contains_key(t)),
                "a range is kept for an untracked transaction"
            );
            assert_eq!(ssi.active(), self.open(), "open transactions");
        }
    }

    #[derive(Debug, Clone)]
    enum Step {
        Begin,
        Read {
            t: usize,
            key: u8,
        },
        Scan {
            t: usize,
            lo: (u8, u8),
            hi: (u8, u8),
        },
        Write {
            t: usize,
            key: u8,
        },
        Commit {
            t: usize,
        },
        Rollback {
            t: usize,
        },
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            1 => Just(Step::Begin),
            3 => (any::<usize>(), 0u8..5).prop_map(|(t, key)| Step::Read { t, key }),
            3 => (any::<usize>(), (0u8..3, 0u8..5), (0u8..3, 0u8..5))
                .prop_map(|(t, lo, hi)| Step::Scan { t, lo, hi }),
            3 => (any::<usize>(), 0u8..5).prop_map(|(t, key)| Step::Write { t, key }),
            2 => any::<usize>().prop_map(|t| Step::Commit { t }),
            1 => any::<usize>().prop_map(|t| Step::Rollback { t }),
        ]
    }

    /// Kind 0 is an included end, 1 excluded, anything else unbounded.
    fn end(kind: u8, key: u8) -> Bound<Vec<u8>> {
        match kind {
            0 => Included(vec![key]),
            1 => Excluded(vec![key]),
            _ => Unbounded,
        }
    }

    /// The open transaction at index `t`, or none if there is none to pick. With `usable`, a
    /// doomed transaction is skipped, since the caller would refuse it.
    fn pick(model: &Model, t: usize, usable: bool) -> Option<TxnId> {
        let open: Vec<TxnId> = model
            .open()
            .into_iter()
            .filter(|x| !usable || !model.doomed.contains(x))
            .collect();
        if open.is_empty() {
            None
        } else {
            Some(open[t % open.len()])
        }
    }

    /// Runs the steps against the tracker and the model together. Each step targets an open
    /// transaction chosen by index. A step the real caller would refuse is skipped: reads and
    /// writes by a doomed transaction, and anything after a transaction ended.
    fn run(steps: &[Step]) {
        let mut ssi = Ssi::default();
        let mut model = Model::default();
        for step in steps {
            match *step {
                Step::Begin => {
                    let t = model.tick();
                    ssi.begin(t);
                    model.spans.insert(t, None);
                }
                Step::Read { t, key } => {
                    let Some(r) = pick(&model, t, true) else {
                        continue;
                    };
                    ssi.read(r, &[key]);
                    model.points.entry(r).or_default().insert(vec![key]);
                }
                Step::Scan { t, lo, hi } => {
                    let Some(r) = pick(&model, t, true) else {
                        continue;
                    };
                    let (lo, hi) = (end(lo.0, lo.1), end(hi.0, hi.1));
                    ssi.read_range(
                        r,
                        lo.as_ref().map(Vec::as_slice),
                        hi.as_ref().map(Vec::as_slice),
                    );
                    model.scans.entry(r).or_default().push((lo, hi));
                }
                Step::Write { t, key } => {
                    let Some(w) = pick(&model, t, true) else {
                        continue;
                    };
                    let expected = model.write(w, &[key]);
                    let got: BTreeSet<TxnId> = ssi.wrote(w, &[key]).into_iter().collect();
                    assert_eq!(
                        got, expected,
                        "pivots reported by the write of {key} by {w}"
                    );
                    let must = ssi.resolve(w, &got.iter().copied().collect::<Vec<_>>());
                    assert_eq!(must, model.must_fail(w, &expected), "refusal of {w}");
                    if must {
                        ssi.doom(w, Doom::Pivot);
                        model.doomed.insert(w);
                    } else {
                        for &p in &expected {
                            model.doomed.insert(p);
                        }
                    }
                }
                Step::Commit { t } => {
                    let Some(c) = pick(&model, t, false) else {
                        continue;
                    };
                    if model.doomed.contains(&c) || model.is_pivot(c) {
                        ssi.forget(c);
                        model.remove(c);
                    } else {
                        let lsn = model.tick();
                        ssi.committed(c, lsn);
                        model.spans.insert(c, Some(lsn));
                    }
                }
                Step::Rollback { t } => {
                    let Some(x) = pick(&model, t, false) else {
                        continue;
                    };
                    ssi.forget(x);
                    model.remove(x);
                }
            }
            model.check(&ssi);
        }
    }

    proptest! {
        /// Random point reads, range reads, writes, commits and rollbacks, interleaved. The
        /// tracker's edges, pivots and refusals must match the brute-force model at every step.
        /// Run more cases with `PROPTEST_CASES=N`.
        #[test]
        fn tracker_matches_the_brute_force_model(
            steps in proptest::collection::vec(step(), 1..60),
        ) {
            run(&steps);
        }
    }
}
