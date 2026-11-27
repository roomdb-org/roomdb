use std::collections::{BTreeMap, BTreeSet};

use crate::btree::BTree;
use crate::btree::tests::power::*;
use crate::counts_tests::Counts;
use crate::slot_tests::Slot;
use crate::snap_tests::Snap;
use roomdb_common::Error;
use roomdb_common::Rng;
use roomdb_sim::{SimVfs, SplitMix64};
use std::fmt::{Debug, Display};
/// One seed's run: the processes, the disk and the model.
pub(crate) struct Run {
    pub(crate) seed: u64,
    pub(crate) step_no: usize,
    pub(crate) family: Family,
    pub(crate) rng: SplitMix64,
    pub(crate) vfs: SimVfs,
    pub(crate) seq: u64,
    /// The committed state. The only state that a crash must keep.
    pub(crate) committed: Map,
    /// What the writer shows now: `committed` with every open transaction's writes applied.
    pub(crate) live: Map,
    /// The open transaction that holds each written key.
    pub(crate) locks: BTreeMap<Vec<u8>, usize>,
    pub(crate) slots: Vec<Slot>,
    pub(crate) writer: Option<BTree<SimVfs>>,
    /// Snapshots the writer process holds.
    pub(crate) writer_snaps: Vec<Snap>,
    /// Read-only processes, each with the snapshots it holds.
    pub(crate) readers: Vec<(BTree<SimVfs>, Vec<Snap>)>,
    pub(crate) counts: Counts,
}

impl Run {
    pub(crate) fn new(seed: u64, family: Family) -> Self {
        let vfs = SimVfs::new();
        let writer = BTree::create(&vfs, PATH, PAGE, CACHE)
            .unwrap_or_else(|e| panic!("seed {seed}: create failed: {e:?}"));
        let mut run = Run {
            seed,
            step_no: 0,
            family,
            rng: SplitMix64::new(seed),
            vfs,
            seq: 0,
            committed: Map::new(),
            live: Map::new(),
            locks: BTreeMap::new(),
            slots: (0..SLOTS).map(|_| Slot::default()).collect(),
            writer: Some(writer),
            writer_snaps: Vec::new(),
            readers: Vec::new(),
            counts: Counts::default(),
        };
        run.open_readers();
        run
    }

    /// Panics with the seed and the step, so a failure can be replayed.
    pub(crate) fn fail(&self, what: impl Display) -> ! {
        panic!("seed {} step {}: {what}", self.seed, self.step_no)
    }

    pub(crate) fn ok<T, E: Debug>(&self, r: Result<T, E>, what: &str) -> T {
        match r {
            Ok(v) => v,
            Err(e) => self.fail(format!("{what}: unexpected error {e:?}")),
        }
    }

    pub(crate) fn check(&self, cond: bool, what: impl Display) {
        if !cond {
            self.fail(what);
        }
    }

    pub(crate) fn w(&mut self) -> &mut BTree<SimVfs> {
        self.writer.as_mut().expect("the writer is open")
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.rng.next_u64() % n
    }

    /// Picks one option, weighted.
    pub(crate) fn pick<T: Copy>(&mut self, options: &[(u64, T)]) -> T {
        let total: u64 = options.iter().map(|(w, _)| *w).sum();
        let mut r = self.below(total);
        for &(w, t) in options {
            if r < w {
                return t;
            }
            r -= w;
        }
        self.fail("pick over an empty option list")
    }

    /// A random slot, among the idle ones or the busy ones.
    pub(crate) fn random_slot(&mut self, busy: bool) -> usize {
        let candidates: Vec<usize> = (0..SLOTS)
            .filter(|&s| self.slots[s].id.is_some() == busy)
            .collect();
        let n = self.below(candidates.len() as u64) as usize;
        candidates[n]
    }

    pub(crate) fn value(&mut self) -> Vec<u8> {
        self.seq += 1;
        // Most values are small. Some are a few hundred bytes, which stay in the leaf. Some are
        // above the inline limit (page/4), so they are stored in overflow chains.
        let len = match self.below(16) {
            0 => 1100 + self.below(6000) as usize,
            1 | 2 => 300 + self.below(701) as usize,
            _ => self.below(60) as usize,
        };
        let mut v = self.seq.to_be_bytes().to_vec();
        let n = len.max(v.len());
        v.resize(n, self.seq as u8);
        v
    }

    pub(crate) fn key_index(&mut self) -> u32 {
        self.below(KEYS as u64) as u32
    }

    pub(crate) fn writer_open(&self) -> bool {
        self.slots.iter().any(|s| s.id.is_some())
    }

    /// What slot `s` sees for `k`: its own write, or else its snapshot.
    pub(crate) fn slot_view(&self, s: usize, k: &[u8]) -> Option<Vec<u8>> {
        if self.slots[s].touched.contains(k) {
            self.live.get(k).cloned()
        } else {
            self.slots[s].snapshot.get(k).cloned()
        }
    }

    pub(crate) fn locked_by_another(&self, s: usize, k: &[u8]) -> bool {
        self.locks.get(k).is_some_and(|&owner| owner != s)
    }

    /// Forgets slot `s`'s transaction after the tree ended it, and reverts the keys it wrote.
    pub(crate) fn revert(&mut self, s: usize) {
        for k in std::mem::take(&mut self.slots[s].touched) {
            match self.committed.get(&k) {
                Some(v) => {
                    self.live.insert(k.clone(), v.clone());
                }
                None => {
                    self.live.remove(&k);
                }
            }
            self.locks.remove(&k);
        }
        self.slots[s].id = None;
        self.slots[s].snapshot.clear();
    }

    /// Opens one read-only handle per reader process. Each takes one snapshot, checks it against
    /// the committed state and ends it, so the checkpoints after it are not held back.
    pub(crate) fn open_readers(&mut self) {
        self.readers.clear();
        for _ in 0..READERS {
            let r = BTree::open_read_only(&self.vfs, PATH, CACHE);
            let mut tree = self.ok(r, "reader open");
            let r = tree.begin_snapshot();
            let id = self.ok(r, "liveness: a reader's first snapshot after recovery");
            let snap = Snap {
                id,
                state: self.committed.clone(),
            };
            let streamed_before = self.counts.get("large-value stream checked");
            let verdict = read_checked(&mut tree, &snap, &mut self.counts);
            must_read(self, verdict, "reader after recovery");
            if self.counts.get("large-value stream checked") > streamed_before {
                self.counts.bump("large-value stream after recovery");
            }
            let r = tree.commit(id);
            self.ok(r, "reader ends its check snapshot");
            self.readers.push((tree, Vec::new()));
        }
    }

    /// One step: a power loss, or one operation by a process the generator picks.
    pub(crate) fn act(&mut self) {
        if self.below(CRASH_ONE_IN) == 0 {
            self.power_loss();
            return;
        }
        // The writer is picked twice as often as each reader.
        let turn = self.below(2 + READERS as u64) as usize;
        if turn < 2 {
            self.writer_act();
        } else {
            self.reader_act(turn - 2);
        }
    }

    pub(crate) fn writer_act(&mut self) {
        let idle = self.slots.iter().any(|s| s.id.is_none());
        let busy = self.writer_open();
        let mut options: Vec<(u64, Act)> = Vec::new();
        if idle {
            options.push((4, Act::Begin));
        }
        if busy {
            options.extend([
                (10, Act::Put),
                (3, Act::Delete),
                (2, Act::Get),
                (4, Act::Commit),
                (1, Act::Rollback),
            ]);
        }
        options.extend([(2, Act::Checkpoint), (1, Act::Purge), (2, Act::SnapBegin)]);
        if !self.writer_snaps.is_empty() {
            options.extend([(3, Act::SnapRead), (3, Act::SnapEnd)]);
        }
        match self.pick(&options) {
            Act::Begin => {
                let s = self.random_slot(false);
                self.begin(s);
            }
            Act::Put => {
                let s = self.random_slot(true);
                self.put(s);
            }
            Act::Delete => {
                let s = self.random_slot(true);
                self.delete(s);
            }
            Act::Get => {
                let s = self.random_slot(true);
                self.get(s);
            }
            Act::Commit => {
                let s = self.random_slot(true);
                self.commit(s);
            }
            Act::Rollback => {
                let s = self.random_slot(true);
                self.rollback(s);
            }
            Act::Checkpoint => self.checkpoint(),
            Act::Purge => self.purge(),
            Act::SnapBegin => self.writer_snap_begin(),
            Act::SnapRead => self.writer_snap_read(),
            Act::SnapEnd => self.writer_snap_end(),
        }
    }

    pub(crate) fn reader_act(&mut self, i: usize) {
        let open = self.readers[i].1.len();
        let mut options: Vec<(u64, Act)> = Vec::new();
        if open < MAX_READER_SNAPS {
            options.push((2, Act::SnapBegin));
        }
        if open > 0 {
            options.extend([(6, Act::SnapRead), (4, Act::SnapEnd)]);
        }
        match self.pick(&options) {
            Act::SnapBegin => self.reader_snap_begin(i),
            Act::SnapRead => self.reader_snap_read(i),
            Act::SnapEnd => self.reader_snap_end(i),
            other => self.fail(format!("reader scheduled {other:?}")),
        }
    }

    pub(crate) fn begin(&mut self, s: usize) {
        let r = self.w().begin();
        let id = self.ok(r, "writer begin");
        let snapshot = self.committed.clone();
        self.slots[s] = Slot {
            id: Some(id),
            touched: BTreeSet::new(),
            snapshot,
        };
        self.counts.bump("writer begin");
    }

    pub(crate) fn put(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let k = key(self.key_index());
        let v = self.value();
        let blocked = self.locked_by_another(s, &k);
        let r = self.w().put(id, &k, &v);
        match r {
            Ok(()) if !blocked => {
                let v_len = v.len();
                self.live.insert(k.clone(), v);
                self.locks.insert(k.clone(), s);
                self.slots[s].touched.insert(k);
                if v_len > PAGE as usize / 4 {
                    self.counts.bump("writer put of an overflow value");
                }
                self.counts.bump("writer put");
            }
            Err(Error::Conflict(_)) if blocked => {
                self.counts.bump("writer put refused by a key lock")
            }
            Err(Error::Conflict(_)) => {
                // The first-committer or serializability check refused it. The transaction is
                // doomed, and its owner rolls it back.
                self.slots[s].touched.insert(k);
                self.doomed_rollback(s);
            }
            other => self.fail(format!(
                "writer put: unexpected {other:?} (key locked by another transaction: {blocked})"
            )),
        }
    }

    pub(crate) fn delete(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let k = key(self.key_index());
        let blocked = self.locked_by_another(s, &k);
        let r = self.w().delete(id, &k);
        match r {
            Err(Error::Conflict(_)) if blocked => {
                self.counts.bump("writer delete refused by a key lock")
            }
            Ok(present) if !blocked => {
                let view = self.slot_view(s, &k).is_some();
                self.check(
                    present == view,
                    format!("delete of {k:?} reported {present}, the transaction sees {view}"),
                );
                if present {
                    self.live.remove(&k);
                }
                self.locks.insert(k.clone(), s);
                self.slots[s].touched.insert(k);
                self.counts.bump("writer delete");
            }
            Err(Error::Conflict(_)) => {
                self.slots[s].touched.insert(k);
                self.doomed_rollback(s);
            }
            other => self.fail(format!(
                "writer delete: unexpected {other:?} (key locked by another transaction: {blocked})"
            )),
        }
    }

    pub(crate) fn get(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let k = key(self.key_index());
        let r = self.w().get(id, &k);
        match r {
            Ok(got) => {
                let want = self.slot_view(s, &k);
                self.check(
                    got == want,
                    format!("writer get of {k:?}: read {got:?}, the transaction sees {want:?}"),
                );
                self.counts.bump("writer get");
            }
            Err(Error::Conflict(_)) => self.doomed_rollback(s),
            Err(e) => self.fail(format!("writer get: unexpected {e:?}")),
        }
    }

    /// The tree refused a write for a reason other than a key lock. The transaction is doomed,
    /// so its owner rolls it back.
    pub(crate) fn doomed_rollback(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let r = self.w().rollback(id);
        self.ok(r, "rollback of a doomed transaction");
        self.revert(s);
        self.counts.bump("writer transaction doomed");
    }

    pub(crate) fn commit(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let r = self.w().commit(id);
        match r {
            Ok(()) => {
                for k in std::mem::take(&mut self.slots[s].touched) {
                    match self.live.get(&k) {
                        Some(v) => {
                            let v = v.clone();
                            self.committed.insert(k.clone(), v);
                        }
                        None => {
                            self.committed.remove(&k);
                        }
                    }
                    self.locks.remove(&k);
                }
                self.slots[s].id = None;
                self.slots[s].snapshot.clear();
                self.counts.bump("commit ok");
            }
            Err(Error::Conflict(_)) => {
                // Refused by the serializability check, which has already rolled it back.
                self.revert(s);
                self.counts.bump("commit refused");
            }
            Err(e) => self.fail(format!("writer commit: unexpected {e:?}")),
        }
    }

    pub(crate) fn rollback(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let r = self.w().rollback(id);
        self.ok(r, "writer rollback");
        self.revert(s);
        self.counts.bump("writer rollback");
    }

    pub(crate) fn checkpoint(&mut self) {
        let before = self.w().log_base();
        let r = self.w().checkpoint();
        self.ok(r, "checkpoint");
        if self.w().log_base() > before {
            self.counts.bump("checkpoint truncated the log");
        }
        self.counts.bump("checkpoint");
    }

    pub(crate) fn purge(&mut self) {
        let r = self.w().purge();
        self.ok(r, "purge");
        self.counts.bump("purge");
    }

    pub(crate) fn writer_snap_begin(&mut self) {
        let r = self.w().begin_snapshot();
        let id = self.ok(r, "writer snapshot begin");
        let state = self.committed.clone();
        self.writer_snaps.push(Snap { id, state });
        self.counts.bump("writer snapshot begin");
    }

    pub(crate) fn writer_snap_read(&mut self) {
        let j = self.below(self.writer_snaps.len() as u64) as usize;
        let verdict = read_checked(
            self.writer.as_mut().expect("the writer is open"),
            &self.writer_snaps[j],
            &mut self.counts,
        );
        match verdict {
            Read::Ok => self.counts.bump("writer snapshot read"),
            Read::Refused => {
                // The writer's snapshots are serializable, so the dependency check can refuse
                // a read. The owner then ends the snapshot.
                let snap = self.writer_snaps.swap_remove(j);
                let r = self.w().rollback(snap.id);
                self.ok(r, "rollback of a refused writer snapshot");
                self.counts.bump("writer snapshot read refused");
            }
            Read::Wrong(d) => self.fail(format!("writer snapshot read: {d}")),
        }
    }

    pub(crate) fn writer_snap_end(&mut self) {
        let j = self.below(self.writer_snaps.len() as u64) as usize;
        let snap = self.writer_snaps.swap_remove(j);
        let commit = self.below(2) == 0;
        self.end_writer_snap(snap, commit);
    }

    /// Ends a writer snapshot. A commit can be refused by the dependency check, which ends the
    /// snapshot anyway.
    pub(crate) fn end_writer_snap(&mut self, snap: Snap, commit: bool) {
        let r = if commit {
            self.w().commit(snap.id)
        } else {
            self.w().rollback(snap.id)
        };
        match r {
            Ok(()) => {}
            Err(Error::Conflict(_)) => self.counts.bump("writer snapshot end refused"),
            Err(e) => self.fail(format!("writer snapshot end: unexpected {e:?}")),
        }
    }

    pub(crate) fn reader_snap_begin(&mut self, i: usize) {
        let r = self.readers[i].0.begin_snapshot();
        match r {
            Ok(id) => {
                let open = self.writer_open();
                self.check(
                    !open,
                    "a reader took a snapshot while a writer transaction was open",
                );
                let state = self.committed.clone();
                self.readers[i].1.push(Snap { id, state });
                self.counts.bump("reader snapshot begun");
            }
            Err(Error::Conflict(_)) => {
                let what = if self.writer_open() {
                    "reader snapshot refused: writer transaction open"
                } else {
                    "reader snapshot refused: no writer transaction open"
                };
                self.counts.bump(what);
            }
            Err(e) => self.fail(format!("reader snapshot begin: unexpected {e:?}")),
        }
    }

    pub(crate) fn reader_snap_read(&mut self, i: usize) {
        let j = self.below(self.readers[i].1.len() as u64) as usize;
        let (tree, snaps) = &mut self.readers[i];
        let verdict = read_checked(tree, &snaps[j], &mut self.counts);
        must_read(self, verdict, &format!("reader {i} snapshot read"));
        self.counts.bump("reader snapshot read");
    }

    pub(crate) fn reader_snap_end(&mut self, i: usize) {
        let j = self.below(self.readers[i].1.len() as u64) as usize;
        let snap = self.readers[i].1.swap_remove(j);
        let r = if self.below(2) == 0 {
            self.readers[i].0.commit(snap.id)
        } else {
            self.readers[i].0.rollback(snap.id)
        };
        self.ok(r, "reader snapshot end");
    }

    /// A power loss between two operations. Every process dies, the disk keeps what the crash
    /// mode says, and then the processes come back.
    pub(crate) fn power_loss(&mut self) {
        self.counts.bump("power loss");
        if self.writer_open() {
            self.counts
                .bump("power loss with a writer transaction open");
        }
        if self.readers.iter().any(|(_, snaps)| !snaps.is_empty()) {
            self.counts.bump("power loss with a reader snapshot open");
        }
        let open_at_crash = self.writer_open();
        // The processes die with their handles. Dropping them writes nothing to the disk.
        self.writer = None;
        self.writer_snaps.clear();
        self.readers.clear();
        self.live = self.committed.clone();
        self.locks.clear();
        for slot in &mut self.slots {
            *slot = Slot::default();
        }
        let mode = self.family.mode(&mut self.rng);
        // Half the crashes leave shared memory as it was: a read-only process started before
        // recovery then sees the safe LSN the writer last published.
        let keep_shm = self.below(2) == 0;
        if keep_shm {
            self.counts.bump("power loss with shared memory kept");
            self.vfs.crash_keeping_shm(mode);
        } else {
            self.vfs.crash(mode);
        }
        self.probe_before_recovery(open_at_crash, keep_shm);
        self.recover();
    }

    /// A read-only handle on the crashed files, before the writer recovers. Whether it opens depends
    /// on the shared memory the crash left. If that memory was cleared, the handle refuses to open.
    /// If it was kept, the handle opens and may take a snapshot, but only at the safe LSN the writer
    /// last published. A read-write transaction open at the crash published none, so the snapshot
    /// is refused then. Any snapshot that succeeds must read the committed state.
    pub(crate) fn probe_before_recovery(&mut self, open_at_crash: bool, keep_shm: bool) {
        let r = BTree::open_read_only(&self.vfs, PATH, CACHE);
        let mut tree = match r {
            Ok(tree) => tree,
            Err(Error::Corrupt(msg)) if msg.contains("not initialized") && !keep_shm => {
                self.counts.bump("pre-recovery reader refused at open");
                return;
            }
            Err(e) => self.fail(format!("reader open before recovery: unexpected {e:?}")),
        };
        match tree.begin_snapshot() {
            Err(Error::Conflict(_)) => {
                self.counts.bump("pre-recovery reader refused");
            }
            Ok(id) => {
                self.check(
                    !open_at_crash,
                    "a reader took a snapshot before recovery while a writer transaction was open",
                );
                let snap = Snap {
                    id,
                    state: self.committed.clone(),
                };
                let verdict = read_checked(&mut tree, &snap, &mut self.counts);
                must_read(self, verdict, "pre-recovery snapshot");
                self.counts.bump("pre-recovery reader snapshot read");
            }
            Err(e) => self.fail(format!("pre-recovery snapshot: unexpected {e:?}")),
        }
    }

    /// Reopens the writer, which recovers, and checks durability, structure and liveness. Then
    /// reopens the readers.
    pub(crate) fn recover(&mut self) {
        let r = BTree::open(&self.vfs, PATH, CACHE);
        let mut w = self.ok(r, "writer reopen after power loss");
        let r = w.check();
        self.ok(r, "structure check after recovery");
        let r = w.entries();
        let got = self.ok(r, "entries after recovery");
        if got != entries_of(&self.committed) {
            self.fail(format!(
                "durability: after recovery the writer's entries differ from the committed state: {}",
                describe_diff(&got, &self.committed)
            ));
        }
        // Liveness: a writer transaction commits.
        let r = w.begin();
        let t = self.ok(r, "begin after recovery");
        let v = self.value();
        let r = w.put(t, &key(PROBE), &v);
        self.ok(r, "put after recovery");
        let r = w.commit(t);
        self.ok(r, "commit after recovery");
        self.committed.insert(key(PROBE), v);
        self.live = self.committed.clone();
        self.writer = Some(w);
        self.counts.bump("recovery");
        self.open_readers();
    }

    /// The end of a seed: settle every open transaction and snapshot, check the live state, and
    /// finish with a power loss, which checks the committed state after recovery.
    pub(crate) fn finish(&mut self) {
        for s in 0..SLOTS {
            if self.slots[s].id.is_some() {
                if self.below(2) == 0 {
                    self.commit(s);
                } else {
                    self.rollback(s);
                }
            }
        }
        while let Some(snap) = self.writer_snaps.pop() {
            self.end_writer_snap(snap, true);
        }
        for i in 0..READERS {
            while let Some(snap) = self.readers[i].1.pop() {
                let r = self.readers[i].0.commit(snap.id);
                self.ok(r, "reader snapshot end at finish");
            }
        }
        self.checkpoint();
        let r = self.w().entries();
        let got = self.ok(r, "entries at finish");
        if got != entries_of(&self.committed) {
            self.fail(format!(
                "writer's entries at finish differ from the committed state: {}",
                describe_diff(&got, &self.committed)
            ));
        }
        // Liveness: with no writer transaction open, each reader takes a snapshot that reads the
        // committed state.
        for i in 0..READERS {
            let r = self.readers[i].0.begin_snapshot();
            let id = self.ok(r, "liveness: reader snapshot at finish");
            let snap = Snap {
                id,
                state: self.committed.clone(),
            };
            let verdict = read_checked(&mut self.readers[i].0, &snap, &mut self.counts);
            must_read(self, verdict, "reader at finish");
            let r = self.readers[i].0.commit(id);
            self.ok(r, "reader snapshot end after finish");
        }
        self.power_loss();
    }
}
