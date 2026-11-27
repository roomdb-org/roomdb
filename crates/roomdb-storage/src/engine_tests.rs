use roomdb_common::Error;
use roomdb_sim::{CrashMode, SimVfs};

use crate::btree::tests::*;
use crate::tuple_header::TupleHeader;
use crate::{BTree, TxnId};

mod version_store {
    use super::*;

    fn payloads(chain: &[(TupleHeader, Vec<u8>)]) -> Vec<(TxnId, bool, Vec<u8>)> {
        chain
            .iter()
            .map(|(h, p)| (h.writer, h.tombstone, p.clone()))
            .collect()
    }

    #[test]
    fn updates_and_deletes_keep_older_versions_reachable() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        tree.put(t1, b"k", b"v1").unwrap();
        tree.commit(t1).unwrap();
        let t2 = tree.begin().unwrap();
        tree.put(t2, b"k", b"v2").unwrap();
        tree.commit(t2).unwrap();
        let t3 = tree.begin().unwrap();
        assert!(tree.delete(t3, b"k").unwrap());
        tree.commit(t3).unwrap();

        // A tombstone is the newest version; the key reads as absent.
        assert_eq!(tree.entries().unwrap(), vec![]);
        let chain = tree.version_chain(b"k").unwrap();
        assert_eq!(
            payloads(&chain),
            vec![
                (t3, true, vec![]),
                (t2, false, b"v2".to_vec()),
                (t1, false, b"v1".to_vec()),
            ]
        );
        assert_eq!(
            chain.last().unwrap().0.undo,
            0,
            "oldest version ends the chain"
        );
    }

    #[test]
    fn rolling_back_a_delete_restores_the_exact_version() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t1 = tree.begin().unwrap();
        tree.put(t1, b"k", b"v1").unwrap();
        tree.commit(t1).unwrap();
        let before = tree.version_chain(b"k").unwrap();

        let t2 = tree.begin().unwrap();
        assert!(tree.delete(t2, b"k").unwrap());
        tree.rollback(t2).unwrap();

        assert_eq!(tree.version_chain(b"k").unwrap(), before);
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"v1".to_vec())]
        );
    }

    #[test]
    fn deleting_twice_or_an_absent_key_writes_nothing() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        assert!(!tree.delete(t, b"never").unwrap());
        tree.put(t, b"k", b"v").unwrap();
        assert!(tree.delete(t, b"k").unwrap());
        assert!(!tree.delete(t, b"k").unwrap());
        tree.commit(t).unwrap();
        assert_eq!(tree.version_chain(b"k").unwrap().len(), 2);
    }

    #[test]
    fn long_histories_span_many_undo_pages_and_survive_a_crash() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for round in 0..200u32 {
            let t = tree.begin().unwrap();
            tree.put(t, b"hot", &vec![(round % 251) as u8; 900])
                .unwrap();
            tree.commit(t).unwrap();
        }
        let chain = tree.version_chain(b"hot").unwrap();
        assert_eq!(chain.len(), 200, "every update kept its predecessor");
        assert_eq!(chain[0].1, vec![199u8; 900]);
        assert_eq!(chain[199].1, vec![0u8; 900]);
        tree.check().unwrap();

        drop(tree);
        vfs.crash(CrashMode::Torn(11));
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        tree.check().unwrap();
        assert_eq!(tree.version_chain(b"hot").unwrap().len(), 200);
    }
}

#[test]
pub(crate) fn regression_rollback_interrupted_by_a_torn_crash_keeps_the_free_list_sound() {
    // Found by the interleaved model. The rollback's header change was torn off the
    // log, so recovery undid it and then re-ran the inverse, which must see the
    // restored header rather than its own stale copy.
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
    let a = tree.begin().unwrap();
    let b = tree.begin().unwrap();
    tree.put(b, &[b'a'; 12], &vec![7u8; 925]).unwrap();
    tree.commit(a).unwrap();
    tree.rollback(b).unwrap();
    drop(tree);
    vfs.crash(CrashMode::Torn(4664057492497843698));
    let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
    tree.check().unwrap();
    assert!(tree.entries().unwrap().is_empty());
}

mod commit_table {
    use super::*;

    #[test]
    fn purge_forgets_commits_that_no_version_refers_to() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for i in 0..200u32 {
            let t = tree.begin().unwrap();
            tree.put(t, &i.to_be_bytes(), b"v").unwrap();
            tree.commit(t).unwrap();
        }
        assert!(tree.commit_table_len() >= 200);
        let stats = tree.purge().unwrap();
        assert!(stats.commits_forgotten >= 200);
        assert_eq!(
            tree.commit_table_len(),
            0,
            "every value is frozen, so no writer is needed"
        );
        assert_eq!(tree.entries().unwrap().len(), 200);
        tree.check().unwrap();
    }

    #[test]
    fn writers_of_keys_still_locked_stay_in_the_table() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        let t = tree.begin().unwrap();
        tree.put(t, b"k", b"committed").unwrap();
        tree.commit(t).unwrap();
        let writer = tree.begin().unwrap();
        tree.put(writer, b"k", b"draft").unwrap();
        tree.purge().unwrap();
        // The locked key keeps its chain, so the committed writer it refers to must stay known.
        assert_eq!(tree.commit_table_len(), 1);
        tree.rollback(writer).unwrap();
        assert_eq!(
            tree.entries().unwrap(),
            vec![(b"k".to_vec(), b"committed".to_vec())]
        );
        tree.check().unwrap();
    }

    #[test]
    fn reopening_rebuilds_commits_and_purge_trims_them_again() {
        let vfs = SimVfs::new();
        let mut tree = BTree::create(&vfs, PATH, PAGE, 8).unwrap();
        for i in 0..50u32 {
            let t = tree.begin().unwrap();
            tree.put(t, &i.to_be_bytes(), b"v").unwrap();
            tree.commit(t).unwrap();
        }
        tree.purge().unwrap();
        drop(tree);
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        assert!(tree.commit_table_len() > 0, "rebuilt from the log");
        tree.purge().unwrap();
        assert_eq!(tree.commit_table_len(), 0);
        assert_eq!(tree.entries().unwrap().len(), 50);
        tree.check().unwrap();
    }
}

/// Truncating the log at checkpoints: what is cut, and what must still work after it.
mod log_truncation {
    use crate::btree::BTree;
    use roomdb_sim::{CrashMode, SimVfs};

    const PAGE: u32 = 4096;
    const CACHE: usize = 16;

    #[test]
    fn checkpoint_truncates_the_log_and_recovery_still_works() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let base_before = w.log_base();
        for round in 0..20u32 {
            let t = w.begin().unwrap();
            for i in 0..50u32 {
                w.put(t, &(round * 50 + i).to_be_bytes(), &[round as u8; 32])
                    .unwrap();
            }
            w.commit(t).unwrap();
            w.checkpoint().unwrap();
        }
        assert!(
            w.log_base() > base_before,
            "checkpoints did not truncate the log"
        );
        let expected = w.entries().unwrap();
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), expected);
    }

    #[test]
    fn transaction_open_across_a_truncation_is_rolled_back_after_a_crash() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"loser", b"gone").unwrap();
        // The checkpoint truncates the log, but must keep the open transaction's records.
        w.checkpoint().unwrap();
        for i in 0..200u32 {
            let c = w.begin().unwrap();
            w.put(c, &i.to_be_bytes(), b"kept").unwrap();
            w.commit(c).unwrap();
        }
        w.checkpoint().unwrap();
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap().len(), 200);
    }

    #[test]
    fn reader_follows_the_log_across_a_truncation() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"before", b"1").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();

        let mut r = BTree::open_read_only(&vfs, "db", CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"after", b"2").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        // The commit of `before` is now below the log's base, so the reader must take its
        // status from the checkpoint.
        assert!(w.log_base() > 1);

        let s = r.begin_snapshot().unwrap();
        assert_eq!(r.get(s, b"before").unwrap(), Some(b"1".to_vec()));
        assert_eq!(r.get(s, b"after").unwrap(), Some(b"2".to_vec()));
        r.commit(s).unwrap();
    }

    /// A checkpoint that fails after copying the log, before naming the copy, loses nothing:
    /// the old log is still the active one, whatever the crash does to the copy.
    #[test]
    fn crash_between_the_log_copy_and_the_control_write_loses_nothing() {
        for seed in 0..25u64 {
            let vfs = SimVfs::new();
            let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
            for round in 0..3u32 {
                let t = w.begin().unwrap();
                for i in 0..20u32 {
                    w.put(t, &(round * 20 + i).to_be_bytes(), &[round as u8; 40])
                        .unwrap();
                }
                w.commit(t).unwrap();
            }
            w.checkpoint().unwrap();
            let t = w.begin().unwrap();
            w.put(t, b"late", b"x").unwrap();
            w.commit(t).unwrap();
            let expected = w.entries().unwrap();

            w.fail_next_checkpoint_after_copy();
            assert!(w.checkpoint().is_err(), "the copy did not happen");
            drop(w);
            vfs.crash(CrashMode::Torn(seed));

            let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
            w.check().unwrap();
            assert_eq!(w.entries().unwrap(), expected, "seed {seed}");
            w.checkpoint().unwrap();
        }
    }

    /// The same failure without a crash: the writer carries on, and the next checkpoint
    /// copies the log again and names the copy.
    #[test]
    fn failed_checkpoint_is_retried_by_the_next_one() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"a", b"1").unwrap();
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        let t = w.begin().unwrap();
        w.put(t, b"b", b"2").unwrap();
        w.commit(t).unwrap();

        w.fail_next_checkpoint_after_copy();
        assert!(w.checkpoint().is_err());
        w.checkpoint().unwrap();
        let base = w.log_base();
        drop(w);
        let mut w = BTree::open(&vfs, "db", CACHE).unwrap();
        // Opening checkpoints again, so the base can only have moved up.
        assert!(w.log_base() >= base);
        let s = w.begin_snapshot().unwrap();
        assert_eq!(w.get(s, b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(w.get(s, b"b").unwrap(), Some(b"2".to_vec()));
        w.commit(s).unwrap();
    }

    /// Truncation copies the live tail. Over a long run, the copies never exceed the bytes
    /// written: each copy costs no more than the span it cuts away, and those spans add up
    /// to the log's growth.
    #[test]
    fn log_copies_stay_within_the_bytes_written() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let start = w.log_end();
        let copied_before = crate::wal::copied_bytes();
        for round in 0..300u32 {
            let a = w.begin().unwrap();
            for i in 0..5u32 {
                w.put(a, &(round * 5 + i).to_be_bytes(), &[round as u8; 60])
                    .unwrap();
            }
            // Open across the checkpoint, so it holds the cut back.
            let b = w.begin().unwrap();
            w.commit(a).unwrap();
            w.checkpoint().unwrap();
            w.commit(b).unwrap();
        }
        let written = w.log_end() - start;
        let copied = crate::wal::copied_bytes() - copied_before;
        assert!(
            copied <= written,
            "copied {copied} bytes after writing {written}"
        );
    }

    /// The commit table would otherwise grow with every writer. Checkpoints purge once it is
    /// large, so the table, and the checkpoint records that carry it, stay small.
    #[test]
    fn commit_table_stays_bounded_across_checkpoints() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        for i in 0..6000u32 {
            let t = w.begin().unwrap();
            w.put(t, &i.to_be_bytes(), b"v").unwrap();
            w.commit(t).unwrap();
        }
        w.checkpoint().unwrap();
        // Without purge the table would hold all 6000. Purge runs once it passes the limit.
        assert!(
            w.commit_table_len() <= 4096,
            "commit table holds {}",
            w.commit_table_len()
        );
        assert_eq!(w.entries().unwrap().len(), 6000);
    }

    /// A transaction open from the start pins the cut at its first record. Checkpoints
    /// then have nothing to cut and copy nothing; the cost shows up as log growth instead,
    /// which the transaction age limit bounds.
    #[test]
    fn long_open_transaction_stops_copies_and_the_log_grows() {
        let vfs = SimVfs::new();
        let mut w = BTree::create(&vfs, "db", PAGE, CACHE).unwrap();
        let held = w.begin().unwrap();
        let start = w.log_end();
        let copied_before = crate::wal::copied_bytes();
        for round in 0..100u32 {
            let t = w.begin().unwrap();
            for i in 0..5u32 {
                w.put(t, &(round * 5 + i).to_be_bytes(), &[round as u8; 60])
                    .unwrap();
            }
            w.commit(t).unwrap();
            w.checkpoint().unwrap();
        }
        assert_eq!(
            crate::wal::copied_bytes(),
            copied_before,
            "checkpoints copied the tail"
        );
        assert!(
            w.log_end() > start + 10_000,
            "the log should grow while the transaction is open"
        );
        w.rollback(held).unwrap();
        w.checkpoint().unwrap();
        assert!(
            w.log_base() > start,
            "the log is cut once the transaction ends"
        );
    }

    /// The copy-cost rule: a checkpoint copies the live tail only when the span it cuts away is at
    /// least as long as the tail. Four transactions stay open and roll forward one at a time, so
    /// the cut moves a little each round while the tail stays about four rounds long. Copying at
    /// every checkpoint would copy that tail each round, about four times the bytes written. With
    /// the rule, each copy is paid for by the span it cuts away, and the total stays within the
    /// bytes written.
    #[test]
    fn copy_rule_stops_a_slowly_moving_cut_from_recopying_the_tail() {
        const OPEN: usize = 4;
        let vfs = SimVfs::new();
        // A large cache keeps automatic checkpoints out of the run, so only the explicit ones copy.
        let mut w = BTree::create(&vfs, "db", PAGE, 1024).unwrap();
        let start = w.log_end();
        let copied_before = crate::wal::copied_bytes();
        let mut open = std::collections::VecDeque::new();
        let mut copies = 0usize;
        for round in 0..200u32 {
            let t = w.begin().unwrap();
            w.put(t, &round.to_be_bytes(), &[round as u8; 900]).unwrap();
            w.commit(t).unwrap();
            open.push_back(w.begin().unwrap());
            if open.len() > OPEN {
                let oldest = open.pop_front().unwrap();
                w.commit(oldest).unwrap();
            }
            let base = w.log_base();
            let before = crate::wal::copied_bytes();
            w.checkpoint().unwrap();
            let copied = crate::wal::copied_bytes() - before;
            if copied > 0 {
                copies += 1;
                let cut_away = w.log_base() - base;
                assert!(
                    copied <= cut_away,
                    "round {round}: copied {copied} bytes to cut away {cut_away}"
                );
            }
        }
        let written = w.log_end() - start;
        let copied = crate::wal::copied_bytes() - copied_before;
        assert!(
            copies > 0,
            "the rule should allow some copies once the cut has moved far enough"
        );
        assert!(
            copied <= written,
            "copied {copied} bytes after writing {written}"
        );
        for id in open {
            w.commit(id).unwrap();
        }
        w.checkpoint().unwrap();
        assert_eq!(w.entries().unwrap().len(), 200);
    }
}

/// Undo size, its alert and the automatic purge. Pages are 4 KiB. Each update of a 900-byte
/// value leaves one superseded version of about 900 bytes, so a page holds four of them.
mod undo_retention {
    use super::*;
    use crate::btree::DEFAULT_MAX_TRANSACTION_AGE_NANOS;

    const PAGE_BYTES: u64 = PAGE as u64;
    /// A threshold no test reaches, so only an explicit purge runs.
    const NEVER: u64 = 1 << 40;

    fn create(vfs: &SimVfs, alert: u64, purge: u64) -> BTree<SimVfs> {
        BTree::create_with_undo_limits(
            vfs,
            PATH,
            PAGE,
            8,
            DEFAULT_MAX_TRANSACTION_AGE_NANOS,
            alert,
            purge,
        )
        .unwrap()
    }

    fn value(round: u32) -> Vec<u8> {
        vec![(round % 251) as u8; 900]
    }

    /// Sets `key` in a transaction of its own.
    fn update(tree: &mut BTree<SimVfs>, key: &[u8], round: u32) {
        let t = tree.begin().unwrap();
        tree.put(t, key, &value(round)).unwrap();
        tree.commit(t).unwrap();
    }

    #[test]
    fn undo_bytes_grow_with_updates_and_shrink_after_purge() {
        let vfs = SimVfs::new();
        let mut tree = create(&vfs, NEVER, NEVER);
        assert_eq!(tree.undo_bytes().unwrap(), 0);
        let mut previous = 0;
        for round in 0..40 {
            update(&mut tree, b"hot", round);
            let now = tree.undo_bytes().unwrap();
            assert!(now >= previous, "undo shrank without a purge");
            previous = now;
        }
        assert!(
            previous > 4 * PAGE_BYTES,
            "40 updates left only {previous} bytes of undo"
        );
        let stats = tree.purge().unwrap();
        assert!(stats.undo_pages_freed > 0);
        // Nothing in the chain is reachable any more, the tail page included, so none remains.
        assert_eq!(tree.undo_bytes().unwrap(), 0);
        assert_eq!(tree.entries().unwrap(), vec![(b"hot".to_vec(), value(39))]);
        tree.check().unwrap();
    }

    #[test]
    fn alert_fires_above_the_threshold_and_not_at_or_below_it() {
        let vfs = SimVfs::new();
        let mut tree = create(&vfs, PAGE_BYTES, NEVER);
        update(&mut tree, b"hot", 0);
        assert_eq!(tree.undo_bytes().unwrap(), 0);
        assert!(!tree.undo_over_alert().unwrap());
        // The first superseded version fills exactly one page: at the threshold, not over it.
        update(&mut tree, b"hot", 1);
        assert_eq!(tree.undo_bytes().unwrap(), PAGE_BYTES);
        assert!(
            !tree.undo_over_alert().unwrap(),
            "at the threshold is not over it"
        );
        // Every step must agree with the byte count, and the alert must rise on the step that passes it.
        let mut round = 2;
        while tree.undo_bytes().unwrap() <= PAGE_BYTES {
            update(&mut tree, b"hot", round);
            round += 1;
            let over = tree.undo_over_alert().unwrap();
            assert_eq!(over, tree.undo_bytes().unwrap() > PAGE_BYTES);
        }
        assert!(tree.undo_over_alert().unwrap());
        assert!(tree.undo_bytes().unwrap() <= 2 * PAGE_BYTES);
    }

    #[test]
    fn automatic_purge_keeps_undo_bounded_under_a_long_run_of_updates_with_no_reader() {
        let vfs = SimVfs::new();
        let purge_at = 3 * PAGE_BYTES;
        let mut tree = create(&vfs, NEVER, purge_at);
        let keys: [&[u8]; 3] = [b"a", b"b", b"c"];
        let mut peak = 0;
        for round in 0..3000u32 {
            let key = keys[(round % 3) as usize];
            let t = tree.begin().unwrap();
            tree.put(t, key, &value(round)).unwrap();
            let during = tree.undo_bytes().unwrap();
            tree.commit(t).unwrap();
            let after = tree.undo_bytes().unwrap();
            // A write cannot reclaim the versions of the keys it holds, and one update adds at
            // most one page, so during the write undo may be one page over the threshold. Once
            // the write commits, it must be back under the threshold.
            assert!(
                during <= purge_at + PAGE_BYTES && after <= purge_at,
                "update {round}: undo {during} bytes during the write, {after} after commit"
            );
            peak = peak.max(during);
        }
        assert!(
            peak > PAGE_BYTES,
            "undo never grew past one page, so purge did no work"
        );
        assert_eq!(tree.entries().unwrap().len(), 3);
        tree.check().unwrap();
    }

    #[test]
    fn automatic_purge_keeps_the_version_an_open_snapshot_needs() {
        let vfs = SimVfs::new();
        let purge_at = 3 * PAGE_BYTES;
        let mut tree = create(&vfs, NEVER, purge_at);
        update(&mut tree, b"hot", 0);
        let snapshot = tree.begin_snapshot().unwrap();
        for round in 1..=400 {
            update(&mut tree, b"hot", round);
            let bytes = tree.undo_bytes().unwrap();
            assert!(bytes <= purge_at, "round {round}: undo is {bytes} bytes");
            if round % 50 == 0 {
                assert_eq!(
                    tree.get(snapshot, b"hot").unwrap(),
                    Some(value(0)),
                    "round {round}"
                );
            }
        }
        assert_eq!(
            tree.get(snapshot, b"hot").unwrap(),
            Some(value(0)),
            "an automatic purge removed the version the snapshot reads"
        );
        tree.purge().unwrap();
        assert_eq!(
            tree.version_chain(b"hot").unwrap().len(),
            2,
            "the head and the snapshot's version remain"
        );
        tree.commit(snapshot).unwrap();
        tree.purge().unwrap();
        assert_eq!(tree.version_chain(b"hot").unwrap().len(), 1);
        tree.check().unwrap();
    }

    #[test]
    fn zero_undo_thresholds_are_refused_before_any_file_is_made() {
        let vfs = SimVfs::new();
        for (alert, purge) in [(0, PAGE_BYTES), (PAGE_BYTES, 0)] {
            let refused = BTree::create_with_undo_limits(
                &vfs,
                PATH,
                PAGE,
                8,
                DEFAULT_MAX_TRANSACTION_AGE_NANOS,
                alert,
                purge,
            );
            assert!(matches!(refused, Err(Error::BadUndoThreshold)));
        }
        assert!(
            BTree::create(&vfs, PATH, PAGE, 8).is_ok(),
            "a refused create must leave no files behind"
        );
    }

    #[test]
    fn undo_size_and_the_alert_are_stored_in_the_file() {
        let vfs = SimVfs::new();
        let alert = 2 * PAGE_BYTES;
        let mut tree = create(&vfs, alert, NEVER);
        for round in 0..30 {
            update(&mut tree, b"hot", round);
        }
        let before = tree.undo_bytes().unwrap();
        assert!(before > alert);
        tree.checkpoint().unwrap();
        drop(tree);
        // Open takes no thresholds, so the alert stored at creation is the one in force.
        let mut tree = BTree::open(&vfs, PATH, 8).unwrap();
        assert_eq!(tree.undo_bytes().unwrap(), before);
        assert!(tree.undo_over_alert().unwrap());
    }
}

/// A crash during recovery. Recovery writes (it rolls back losers and checkpoints), so a crash
/// in the middle of it must leave a database that the next open recovers exactly.
mod crash_during_recovery {
    use roomdb_sim::{CrashMode, SimVfs};

    use super::{PAGE, PATH, model_entries};
    use crate::BTree;

    const CACHE: usize = 16;

    /// Committed state: what every recovery must end with.
    type Model = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

    /// Builds a disk that recovery has real work on, then crashes it with `mode`. Returns the
    /// disk, the committed state, and the id of the loser transaction that was left open.
    ///
    /// The loser overwrites committed keys and adds new ones. A checkpoint runs while it is open,
    /// so its changes reach the data file and the log, which recovery must undo. Committed work
    /// after the checkpoint gives recovery commits to redo.
    fn crashed_disk(mode: CrashMode) -> (SimVfs, Model, u64) {
        let vfs = SimVfs::new();
        let mut model = Model::new();
        let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
        let t = w.begin().unwrap();
        for i in 0..40u32 {
            let key = format!("a{i:03}").into_bytes();
            let value = vec![b'A'; 40 + i as usize];
            w.put(t, &key, &value).unwrap();
            model.insert(key, value);
        }
        w.commit(t).unwrap();

        let loser = w.begin().unwrap();
        for i in 0..5u32 {
            w.put(loser, format!("a{i:03}").as_bytes(), b"loser overwrite")
                .unwrap();
        }
        for i in 0..30u32 {
            w.put(loser, format!("l{i:03}").as_bytes(), &[b'L'; 60])
                .unwrap();
        }
        w.checkpoint().unwrap();

        let t = w.begin().unwrap();
        for i in 0..40u32 {
            let key = format!("b{i:03}").into_bytes();
            let value = vec![b'B'; 30];
            w.put(t, &key, &value).unwrap();
            model.insert(key, value);
        }
        w.commit(t).unwrap();
        drop(w);
        vfs.crash(mode);
        (vfs, model, loser)
    }

    /// Reopens with no fault armed. The database must check out, hold exactly the committed
    /// state, and show no trace of the loser, then accept a new commit.
    fn assert_recovers(vfs: &SimVfs, model: &Model, loser: u64, context: &str) {
        let mut w = BTree::open(vfs, PATH, CACHE)
            .unwrap_or_else(|e| panic!("{context}: reopen failed: {e:?}"));
        w.check()
            .unwrap_or_else(|e| panic!("{context}: check failed: {e:?}"));
        assert_eq!(
            w.entries().unwrap(),
            model_entries(model),
            "{context}: committed state"
        );
        for key in model.keys() {
            assert_ne!(
                w.writer_of(key).unwrap(),
                Some(loser),
                "{context}: loser write still visible under {key:?}"
            );
        }
        let t = w.begin().unwrap();
        w.put(t, b"after recovery", b"ok").unwrap();
        w.commit(t).unwrap();
        w.check().unwrap();
    }

    /// Interrupts recovery at every operation it takes. For each k, the fault is armed after k
    /// operations, so the (k+1)th and every later one fail. The open must fail. Then the process
    /// crashes again and the database must recover on a reopen with no fault. Returns how many
    /// operations recovery takes on this disk.
    fn interrupt_recovery_everywhere(mode: CrashMode, second: impl Fn(u64) -> CrashMode) -> u64 {
        // Counting run: the operations of one uninterrupted recovery.
        let (vfs, model, loser) = crashed_disk(mode);
        let before = vfs.mutating_ops();
        let w = BTree::open(&vfs, PATH, CACHE).unwrap();
        let total = vfs.mutating_ops() - before;
        drop(w);
        assert!(total > 0, "recovery did nothing on {mode:?}");
        assert_recovers(&vfs, &model, loser, &format!("{mode:?}, no interruption"));

        // Exactly `total` operations are enough, and one fewer is not.
        let (vfs, model, loser) = crashed_disk(mode);
        vfs.fail_after(total);
        BTree::open(&vfs, PATH, CACHE).expect("exactly the counted operations must suffice");
        vfs.clear_fault();
        assert_recovers(&vfs, &model, loser, &format!("{mode:?}, budget {total}"));

        for k in 0..total {
            let (vfs, model, loser) = crashed_disk(mode);
            vfs.fail_after(k);
            let attempt = BTree::open(&vfs, PATH, CACHE);
            assert!(
                attempt.is_err(),
                "{mode:?}, k={k}: an injected fault during recovery was swallowed"
            );
            drop(attempt);
            vfs.crash(second(k));
            assert_recovers(
                &vfs,
                &model,
                loser,
                &format!("{mode:?}, interrupted at k={k}"),
            );
        }
        total
    }

    #[test]
    fn recovery_interrupted_at_every_operation_recovers_drop_unsynced() {
        let total =
            interrupt_recovery_everywhere(CrashMode::DropUnsynced, |_| CrashMode::DropUnsynced);
        assert!(total >= 10, "recovery took only {total} operations");
    }

    #[test]
    fn recovery_interrupted_at_every_operation_recovers_after_torn_crashes() {
        for seed in 0..8u64 {
            interrupt_recovery_everywhere(CrashMode::Torn(seed), |k| {
                CrashMode::Torn(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }
}

/// Reclaiming free pages at the end of the file. A checkpoint that runs with no reader holding
/// it back cuts the file to the last page in use, and the file grows again when pages are needed.
mod reclaim {
    use std::collections::BTreeMap;

    use roomdb_common::{Vfs, VfsFile};
    use roomdb_sim::{CrashMode, SimVfs};

    use super::{PAGE, PATH, model_entries};
    use crate::BTree;

    /// Cache for the writer in these tests. It is large enough that no checkpoint runs on its
    /// own, so each test decides when the checkpoint happens.
    const BIG: usize = 1 << 14;
    /// Cache for readers and for reopened trees.
    const CACHE: usize = 16;
    /// Keys loaded by each test.
    const N: u32 = 1200;

    type Model = BTreeMap<Vec<u8>, Vec<u8>>;

    fn key(i: u32) -> Vec<u8> {
        format!("k{i:06}").into_bytes()
    }

    fn value(i: u32) -> Vec<u8> {
        vec![b'v'; 60 + (i as usize % 40)]
    }

    fn file_len(vfs: &SimVfs) -> u64 {
        vfs.open(PATH).unwrap().size().unwrap()
    }

    /// Every key below `N` that the snapshot `s` reads, with its value.
    fn read_all(r: &mut BTree<SimVfs>, s: u64) -> Model {
        let mut out = Model::new();
        for i in 0..N {
            if let Some(v) = r.get(s, &key(i)).unwrap() {
                out.insert(key(i), v);
            }
        }
        out
    }

    /// The keys that stay after `delete_the_tail_keys` on `n` loaded keys.
    fn kept_keys(n: u32) -> Model {
        (0..n / 10).map(|i| (key(i), value(i))).collect()
    }

    /// Loads `n` keys, commits them and checkpoints.
    fn loaded(vfs: &SimVfs, n: u32) -> BTree<SimVfs> {
        let mut w = BTree::create(vfs, PATH, PAGE, BIG).unwrap();
        let t = w.begin().unwrap();
        for i in 0..n {
            w.put(t, &key(i), &value(i)).unwrap();
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        w
    }

    /// Deletes every key from the last nine tenths of the `n` loaded keys and commits. Those keys
    /// were inserted last, so their pages sit at the end of the file. The caller purges, which
    /// frees the pages, and then decides when to checkpoint.
    fn delete_the_tail_keys(w: &mut BTree<SimVfs>, n: u32) {
        let t = w.begin().unwrap();
        for i in n / 10..n {
            assert!(w.delete(t, &key(i)).unwrap());
        }
        w.commit(t).unwrap();
    }

    #[test]
    fn freed_pages_at_the_end_are_returned_to_the_file_at_a_checkpoint() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.purge().unwrap();
        let before_len = file_len(&vfs);
        let before_pages = w.page_count();

        w.checkpoint().unwrap();
        let pages = w.page_count();
        assert!(
            pages < before_pages,
            "no page was reclaimed: {pages} pages before and after"
        );
        assert!(file_len(&vfs) < before_len, "the file did not shrink");
        assert_eq!(file_len(&vfs), pages * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept_keys(N)));
    }

    #[test]
    fn keys_inserted_after_the_shrink_reuse_the_pages_and_the_file_grows_again() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.purge().unwrap();
        w.checkpoint().unwrap();
        let shrunk_len = file_len(&vfs);
        let shrunk_pages = w.page_count();

        let mut expected = kept_keys(N);
        let t = w.begin().unwrap();
        for i in N..N + 1500 {
            w.put(t, &key(i), &value(i)).unwrap();
            expected.insert(key(i), value(i));
        }
        w.commit(t).unwrap();
        w.checkpoint().unwrap();
        assert!(
            w.page_count() > shrunk_pages,
            "no page was added after the shrink"
        );
        assert!(file_len(&vfs) > shrunk_len, "the file did not grow again");
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&expected));

        // The grown file reopens with the same contents.
        drop(w);
        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&expected));
    }

    /// Every key below `N`, with the value `loaded` wrote.
    fn full_model(n: u32) -> Model {
        (0..n).map(|i| (key(i), value(i))).collect()
    }

    /// The reader takes a snapshot after each of two checkpoints of the writer. Each checkpoint
    /// follows a commit, so the log is copied and the reader's view moves onto the new log.
    #[test]
    fn a_snapshot_starts_after_the_log_has_moved_twice_between_snapshots() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let mut expected = full_model(N);
        let s = r.begin_snapshot().unwrap();
        assert_eq!(read_all(&mut r, s), expected);
        r.commit(s).unwrap();
        for round in 0..2u8 {
            let t = w.begin().unwrap();
            let v = vec![b'a' + round; 80];
            w.put(t, &key(u32::from(round)), &v).unwrap();
            w.commit(t).unwrap();
            expected.insert(key(u32::from(round)), v);
            w.checkpoint().unwrap();
            let s = r.begin_snapshot().unwrap();
            assert_eq!(read_all(&mut r, s), expected, "after checkpoint {round}");
            r.commit(s).unwrap();
        }
    }

    /// The tail deletes are checkpointed before the reader pins its snapshot, so the leaves
    /// that the purge frees hold their last state in the data file alone. The reader still
    /// needs those leaves, since its snapshot predates the purge. The checkpoint must wait,
    /// the file keeps its length while the snapshot is open, and the snapshot keeps reading.
    /// After the snapshot ends, the next checkpoint cuts the file.
    #[test]
    fn a_pinned_reader_blocks_the_truncation_until_it_ends() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.checkpoint().unwrap();
        let kept = kept_keys(N);

        let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
        let s = r.begin_snapshot().unwrap();
        assert_eq!(read_all(&mut r, s), kept);

        // The purge frees the tail leaves after the snapshot, and nothing is flushed yet.
        w.purge().unwrap();
        let before_len = file_len(&vfs);
        let before_pages = w.page_count();
        w.checkpoint().unwrap();
        assert_eq!(
            file_len(&vfs),
            before_len,
            "the file changed while a reader held an old snapshot"
        );
        assert_eq!(w.page_count(), before_pages);
        assert_eq!(read_all(&mut r, s), kept, "the pinned snapshot changed");

        r.commit(s).unwrap();
        w.checkpoint().unwrap();
        assert!(
            w.page_count() < before_pages,
            "no page was reclaimed after the reader ended"
        );
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept));
        let s = r.begin_snapshot().unwrap();
        assert_eq!(read_all(&mut r, s), kept);
        r.commit(s).unwrap();
    }

    /// No checkpoint trims while a transaction is open in this process, because undoing that
    /// transaction could need the pages the trim removes. The next checkpoint after it ends does.
    #[test]
    fn an_open_transaction_postpones_the_trim_to_the_next_checkpoint() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        delete_the_tail_keys(&mut w, N);
        w.purge().unwrap();
        let pages = w.page_count();

        let open = w.begin().unwrap();
        w.checkpoint().unwrap();
        assert_eq!(w.page_count(), pages, "a trim ran with a transaction open");
        w.commit(open).unwrap();

        w.checkpoint().unwrap();
        assert!(w.page_count() < pages);
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        assert_eq!(w.entries().unwrap(), model_entries(&kept_keys(N)));
    }

    /// Undo pages are pages too. Live undo pages are in use, so the trim never removes them and
    /// the chain still checks after a reopen.
    #[test]
    fn undo_pages_are_never_reclaimed() {
        let vfs = SimVfs::new();
        let mut w = loaded(&vfs, N);
        for round in 1..=4u8 {
            let t = w.begin().unwrap();
            for i in 0..300 {
                w.put(t, &key(i), &[b'0' + round; 80]).unwrap();
            }
            w.commit(t).unwrap();
        }
        w.checkpoint().unwrap();
        assert_eq!(file_len(&vfs), w.page_count() * PAGE as u64);
        w.check().unwrap();
        drop(w);

        let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
        w.check().unwrap();
        let entries = w.entries().unwrap();
        assert_eq!(entries.len(), N as usize);
        assert!(entries[..300].iter().all(|(_, v)| v == &vec![b'4'; 80]));
    }

    /// Keys for the crash sweep. Each run rebuilds the disk, so this stays small.
    const CRASH_N: u32 = 300;

    /// Runs one trimming checkpoint with a fault at every operation of it. After each, the
    /// disk crashes with `mode(k)`. The reopened tree must check out, hold the committed keys,
    /// and never be shorter than its header claims.
    fn crash_at_every_operation_of_a_trimming_checkpoint(mode: impl Fn(u64) -> CrashMode) {
        // A fresh disk with the tail freed and no checkpoint since.
        let build = || {
            let vfs = SimVfs::new();
            let mut w = loaded(&vfs, CRASH_N);
            delete_the_tail_keys(&mut w, CRASH_N);
            w.purge().unwrap();
            (vfs, w)
        };
        let kept = kept_keys(CRASH_N);

        // Counting run: how many operations the trimming checkpoint takes.
        let (vfs, mut w) = build();
        let before_pages = w.page_count();
        let start = vfs.mutating_ops();
        w.checkpoint().unwrap();
        let total = vfs.mutating_ops() - start;
        assert!(
            w.page_count() < before_pages,
            "the counted checkpoint must trim"
        );
        assert!(total > 0);
        drop(w);

        for k in 0..total {
            let (vfs, mut w) = build();
            vfs.fail_after(k);
            let attempt = w.checkpoint();
            assert!(attempt.is_err(), "k={k}: an injected fault was swallowed");
            drop(w);
            vfs.crash(mode(k));
            let context = format!("{:?} interrupted at k={k} of {total}", mode(k));
            let mut w = BTree::open(&vfs, PATH, CACHE)
                .unwrap_or_else(|e| panic!("{context}: reopen failed: {e:?}"));
            w.check()
                .unwrap_or_else(|e| panic!("{context}: check failed: {e:?}"));
            assert_eq!(
                w.entries().unwrap(),
                model_entries(&kept),
                "{context}: entries"
            );
            assert!(
                file_len(&vfs) >= w.page_count() * PAGE as u64,
                "{context}: the file is shorter than the header claims"
            );
        }
    }

    #[test]
    fn crash_at_every_operation_of_a_trimming_checkpoint_recovers() {
        crash_at_every_operation_of_a_trimming_checkpoint(|_| CrashMode::DropUnsynced);
    }

    #[test]
    fn crash_during_a_trimming_checkpoint_recovers_after_random_survival() {
        for seed in 0..3u64 {
            crash_at_every_operation_of_a_trimming_checkpoint(move |k| {
                CrashMode::KeepRandom(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }

    #[test]
    fn crash_during_a_trimming_checkpoint_recovers_after_torn_writes() {
        for seed in 0..3u64 {
            crash_at_every_operation_of_a_trimming_checkpoint(move |k| {
                CrashMode::Torn(seed.wrapping_mul(0x9E37_79B9).wrapping_add(k))
            });
        }
    }
}
