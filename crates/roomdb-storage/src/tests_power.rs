//! Power loss with several simulated processes.
//!
//! The processes are [`BTree`] handles on one [`SimVfs`]. The writer holds the write lease and
//! runs up to [`SLOTS`] write transactions at once, and [`READERS`] read-only handles run beside
//! it. A seeded generator picks which process runs its next operation. Between any two
//! operations the power may fail. A power loss drops every handle (their processes are dead),
//! applies a [`CrashMode`] to the disk, and recovers: a read-only handle opened on the crashed
//! files first, then the writer with [`BTree::open`], then the readers with
//! [`BTree::open_read_only`]. Dropping a handle writes nothing to the disk (`Coord` clears shared
//! memory, and the file handles release their locks), so dropping before the crash is the same as
//! a power cut.
//!
//! The model is the committed state. It changes only when a commit returns `Ok`. The invariants:
//!
//! - Durability: after each recovery the writer's entries equal the committed state. Writes whose
//!   commit returned `Ok` are visible, and nothing else is.
//! - Structure: `BTree::check` passes on the reopened writer.
//! - Reader safety: a snapshot read that succeeds returns the committed state at the snapshot's
//!   point. A snapshot begins only while no writer transaction is open. A read-only handle that
//!   is opened on the crashed files, before recovery, takes no snapshot.
//! - Liveness: after recovery a writer transaction commits, and each reader takes a snapshot.
//!   At the end of each seed a checkpoint lets a fresh snapshot begin.
//!
//! The writer's transactions follow the rules of `interleaved_transactions_are_isolated_and_durable`
//! in `tests.rs`: a key is locked by one open transaction, a write to a key another transaction
//! holds is refused and changes nothing, and a refusal for any other reason dooms the transaction.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Display};

use roomdb_common::{Error, Rng};
use roomdb_sim::{CrashMode, SimVfs, SplitMix64};

use crate::{BTree, TxnId};

const PATH: &str = "db";
const PAGE: u32 = 4096;
/// Small, so dirty pages outgrow the cache and the writer checkpoints while transactions are open.
const CACHE: usize = 8;
/// Write transactions the writer process runs at once.
const SLOTS: usize = 3;
/// Read-only processes beside the writer.
const READERS: usize = 2;
/// Workload keys are `0..KEYS`. Key `PROBE` is written by the liveness check after each recovery.
const KEYS: u32 = 40;
const PROBE: u32 = KEYS;
const SEEDS: u64 = 40;
const STEPS: usize = 200;
/// Snapshots a reader holds at once.
const MAX_READER_SNAPS: usize = 3;
/// A power loss happens on average once in this many steps.
const CRASH_ONE_IN: u64 = 40;

type Map = BTreeMap<Vec<u8>, Vec<u8>>;

/// Key `i`. Key lengths vary, up to 300 bytes, which is under page/8 for 4 KiB pages.
fn key(i: u32) -> Vec<u8> {
    let mut k = format!("key{i:03}").into_bytes();
    let n = k.len() + (i as usize % 4) * 100;
    k.resize(n, b'#');
    k
}

fn entries_of(map: &Map) -> Vec<(Vec<u8>, Vec<u8>)> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Which crash modes a run draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Any,
    Drop,
    Keep,
    Torn,
}

impl Family {
    /// The crash mode for one power loss. The seed of a random mode is drawn from `rng`.
    fn mode(self, rng: &mut SplitMix64) -> CrashMode {
        let kind = match self {
            Family::Any => rng.next_u64() % 3,
            Family::Drop => 0,
            Family::Keep => 1,
            Family::Torn => 2,
        };
        match kind {
            0 => CrashMode::DropUnsynced,
            1 => CrashMode::KeepRandom(rng.next_u64()),
            _ => CrashMode::Torn(rng.next_u64()),
        }
    }
}

/// How often each event happened. Tests assert that the interesting ones happened at all.
#[derive(Debug, Default)]
struct Counts(BTreeMap<&'static str, u64>);

impl Counts {
    fn bump(&mut self, what: &'static str) {
        *self.0.entry(what).or_default() += 1;
    }

    fn get(&self, what: &str) -> u64 {
        self.0.get(what).copied().unwrap_or(0)
    }

    fn merge(&mut self, other: &Counts) {
        for (&what, &n) in &other.0 {
            *self.0.entry(what).or_default() += n;
        }
    }
}

/// A snapshot a process holds, with the committed state it must read.
#[derive(Debug)]
struct Snap {
    id: TxnId,
    state: Map,
}

/// One writer transaction slot, as the model tracks it.
#[derive(Debug, Default)]
struct Slot {
    id: Option<TxnId>,
    /// Every key the transaction has written, which it locks.
    touched: BTreeSet<Vec<u8>>,
    /// The committed state when the transaction began. Its reads of other keys see this.
    snapshot: Map,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Begin,
    Put,
    Delete,
    Get,
    Commit,
    Rollback,
    Checkpoint,
    Purge,
    SnapBegin,
    SnapRead,
    SnapEnd,
}

/// One seed's run: the processes, the disk and the model.
struct Run {
    seed: u64,
    step_no: usize,
    family: Family,
    rng: SplitMix64,
    vfs: SimVfs,
    seq: u64,
    /// The committed state. The only state that a crash must keep.
    committed: Map,
    /// What the writer shows now: `committed` with every open transaction's writes applied.
    live: Map,
    /// The open transaction that holds each written key.
    locks: BTreeMap<Vec<u8>, usize>,
    slots: Vec<Slot>,
    writer: Option<BTree<SimVfs>>,
    /// Snapshots the writer process holds.
    writer_snaps: Vec<Snap>,
    /// Read-only processes, each with the snapshots it holds.
    readers: Vec<(BTree<SimVfs>, Vec<Snap>)>,
    counts: Counts,
}

impl Run {
    fn new(seed: u64, family: Family) -> Self {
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
    fn fail(&self, what: impl Display) -> ! {
        panic!("seed {} step {}: {what}", self.seed, self.step_no)
    }

    fn ok<T, E: Debug>(&self, r: Result<T, E>, what: &str) -> T {
        match r {
            Ok(v) => v,
            Err(e) => self.fail(format!("{what}: unexpected error {e:?}")),
        }
    }

    fn check(&self, cond: bool, what: impl Display) {
        if !cond {
            self.fail(what);
        }
    }

    fn w(&mut self) -> &mut BTree<SimVfs> {
        self.writer.as_mut().expect("the writer is open")
    }

    fn below(&mut self, n: u64) -> u64 {
        self.rng.next_u64() % n
    }

    /// Picks one option, weighted.
    fn pick<T: Copy>(&mut self, options: &[(u64, T)]) -> T {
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
    fn random_slot(&mut self, busy: bool) -> usize {
        let candidates: Vec<usize> = (0..SLOTS)
            .filter(|&s| self.slots[s].id.is_some() == busy)
            .collect();
        let n = self.below(candidates.len() as u64) as usize;
        candidates[n]
    }

    fn value(&mut self) -> Vec<u8> {
        self.seq += 1;
        let len = if self.below(8) == 0 {
            300 + self.below(701) as usize
        } else {
            self.below(60) as usize
        };
        let mut v = self.seq.to_be_bytes().to_vec();
        let n = len.max(v.len());
        v.resize(n, self.seq as u8);
        v
    }

    fn key_index(&mut self) -> u32 {
        self.below(KEYS as u64) as u32
    }

    fn writer_open(&self) -> bool {
        self.slots.iter().any(|s| s.id.is_some())
    }

    /// What slot `s` sees for `k`: its own write, or else its snapshot.
    fn slot_view(&self, s: usize, k: &[u8]) -> Option<Vec<u8>> {
        if self.slots[s].touched.contains(k) {
            self.live.get(k).cloned()
        } else {
            self.slots[s].snapshot.get(k).cloned()
        }
    }

    fn locked_by_another(&self, s: usize, k: &[u8]) -> bool {
        self.locks.get(k).is_some_and(|&owner| owner != s)
    }

    /// Forgets slot `s`'s transaction after the tree ended it, and reverts the keys it wrote.
    fn revert(&mut self, s: usize) {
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
    fn open_readers(&mut self) {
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
            let verdict = snapshot_mismatch(&mut tree, &snap);
            must_read(self, verdict, "reader after recovery");
            let r = tree.commit(id);
            self.ok(r, "reader ends its check snapshot");
            self.readers.push((tree, Vec::new()));
        }
    }

    /// One step: a power loss, or one operation by a process the generator picks.
    fn act(&mut self) {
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

    fn writer_act(&mut self) {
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

    fn reader_act(&mut self, i: usize) {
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

    fn begin(&mut self, s: usize) {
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

    fn put(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let k = key(self.key_index());
        let v = self.value();
        let blocked = self.locked_by_another(s, &k);
        let r = self.w().put(id, &k, &v);
        match r {
            Ok(()) if !blocked => {
                self.live.insert(k.clone(), v);
                self.locks.insert(k.clone(), s);
                self.slots[s].touched.insert(k);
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

    fn delete(&mut self, s: usize) {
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

    fn get(&mut self, s: usize) {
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
    fn doomed_rollback(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let r = self.w().rollback(id);
        self.ok(r, "rollback of a doomed transaction");
        self.revert(s);
        self.counts.bump("writer transaction doomed");
    }

    fn commit(&mut self, s: usize) {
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

    fn rollback(&mut self, s: usize) {
        let id = self.slots[s].id.expect("slot is open");
        let r = self.w().rollback(id);
        self.ok(r, "writer rollback");
        self.revert(s);
        self.counts.bump("writer rollback");
    }

    fn checkpoint(&mut self) {
        let before = self.w().log_base();
        let r = self.w().checkpoint();
        self.ok(r, "checkpoint");
        if self.w().log_base() > before {
            self.counts.bump("checkpoint truncated the log");
        }
        self.counts.bump("checkpoint");
    }

    fn purge(&mut self) {
        let r = self.w().purge();
        self.ok(r, "purge");
        self.counts.bump("purge");
    }

    fn writer_snap_begin(&mut self) {
        let r = self.w().begin_snapshot();
        let id = self.ok(r, "writer snapshot begin");
        let state = self.committed.clone();
        self.writer_snaps.push(Snap { id, state });
        self.counts.bump("writer snapshot begin");
    }

    fn writer_snap_read(&mut self) {
        let j = self.below(self.writer_snaps.len() as u64) as usize;
        let verdict = snapshot_mismatch(
            self.writer.as_mut().expect("the writer is open"),
            &self.writer_snaps[j],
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

    fn writer_snap_end(&mut self) {
        let j = self.below(self.writer_snaps.len() as u64) as usize;
        let snap = self.writer_snaps.swap_remove(j);
        let commit = self.below(2) == 0;
        self.end_writer_snap(snap, commit);
    }

    /// Ends a writer snapshot. A commit can be refused by the dependency check, which ends the
    /// snapshot anyway.
    fn end_writer_snap(&mut self, snap: Snap, commit: bool) {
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

    fn reader_snap_begin(&mut self, i: usize) {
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

    fn reader_snap_read(&mut self, i: usize) {
        let j = self.below(self.readers[i].1.len() as u64) as usize;
        let (tree, snaps) = &mut self.readers[i];
        let verdict = snapshot_mismatch(tree, &snaps[j]);
        must_read(self, verdict, &format!("reader {i} snapshot read"));
        self.counts.bump("reader snapshot read");
    }

    fn reader_snap_end(&mut self, i: usize) {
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
    fn power_loss(&mut self) {
        self.counts.bump("power loss");
        if self.writer_open() {
            self.counts
                .bump("power loss with a writer transaction open");
        }
        if self.readers.iter().any(|(_, snaps)| !snaps.is_empty()) {
            self.counts.bump("power loss with a reader snapshot open");
        }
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
        self.vfs.crash(mode);
        self.probe_before_recovery();
        self.recover();
    }

    /// A read-only handle on the crashed files, before the writer recovers. Shared memory is
    /// zero after a crash, so no safe point exists: the handle either refuses to open, because
    /// the coordination region is uninitialized, or it opens and must refuse a snapshot.
    fn probe_before_recovery(&mut self) {
        let r = BTree::open_read_only(&self.vfs, PATH, CACHE);
        let mut tree = match r {
            Ok(tree) => tree,
            Err(Error::Corrupt(msg)) if msg.contains("not initialized") => {
                self.counts.bump("pre-recovery reader refused at open");
                return;
            }
            Err(e) => self.fail(format!("reader open before recovery: unexpected {e:?}")),
        };
        match tree.begin_snapshot() {
            Err(Error::Conflict(_)) => self.counts.bump("pre-recovery reader refused"),
            Ok(id) => {
                let snap = Snap {
                    id,
                    state: self.committed.clone(),
                };
                let verdict = snapshot_mismatch(&mut tree, &snap);
                must_read(self, verdict, "pre-recovery snapshot");
                self.fail("a reader took a snapshot before recovery, at an unsafe point");
            }
            Err(e) => self.fail(format!("pre-recovery snapshot: unexpected {e:?}")),
        }
    }

    /// Reopens the writer, which recovers, and checks durability, structure and liveness. Then
    /// reopens the readers.
    fn recover(&mut self) {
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
    fn finish(&mut self) {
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
            let verdict = snapshot_mismatch(&mut self.readers[i].0, &snap);
            must_read(self, verdict, "reader at finish");
            let r = self.readers[i].0.commit(id);
            self.ok(r, "reader snapshot end after finish");
        }
        self.power_loss();
    }
}

/// What a full read through a snapshot showed.
enum Read {
    /// Every key matched the snapshot's committed state.
    Ok,
    /// The tree refused a read with a conflict. The refusal is not a wrong answer.
    Refused,
    /// A read failed or returned a value other than the committed state.
    Wrong(String),
}

/// Reads every workload key through `snap` and checks each against the snapshot's committed state.
fn snapshot_mismatch(tree: &mut BTree<SimVfs>, snap: &Snap) -> Read {
    for i in 0..=PROBE {
        let k = key(i);
        let got = match tree.get(snap.id, &k) {
            Ok(got) => got,
            Err(Error::Conflict(_)) => return Read::Refused,
            Err(e) => return Read::Wrong(format!("get through snapshot {}: {e:?}", snap.id)),
        };
        let want = snap.state.get(&k);
        if got.as_deref() != want.map(Vec::as_slice) {
            return Read::Wrong(format!(
                "snapshot {} key {i}: read {}, the committed state at the snapshot has {}",
                snap.id,
                show(got.as_deref()),
                show(want.map(Vec::as_slice)),
            ));
        }
    }
    Read::Ok
}

/// For a snapshot that must read: a refusal or a wrong read is a failure.
fn must_read(run: &Run, verdict: Read, what: &str) {
    match verdict {
        Read::Ok => {}
        Read::Refused => run.fail(format!("{what}: the read was refused")),
        Read::Wrong(d) => run.fail(format!("{what}: {d}")),
    }
}

/// A value, shown by its length and the write it came from.
fn show(v: Option<&[u8]>) -> String {
    match v {
        None => "no value".to_owned(),
        Some(b) => {
            let seq = b
                .get(..8)
                .map(|p| u64::from_be_bytes(p.try_into().expect("eight bytes")))
                .unwrap_or(0);
            format!("a {}-byte value from write {seq}", b.len())
        }
    }
}

/// The first few keys that are missing, unexpected, or changed.
fn describe_diff(got: &[(Vec<u8>, Vec<u8>)], want: &Map) -> String {
    let got: Map = got.iter().cloned().collect();
    let missing: Vec<String> = want
        .keys()
        .filter(|k| !got.contains_key(*k))
        .take(3)
        .map(|k| format!("{:?}", String::from_utf8_lossy(k)))
        .collect();
    let unexpected: Vec<String> = got
        .keys()
        .filter(|k| !want.contains_key(*k))
        .take(3)
        .map(|k| format!("{:?}", String::from_utf8_lossy(k)))
        .collect();
    let changed: Vec<String> = want
        .iter()
        .filter(|(k, v)| got.get(*k).is_some_and(|g| g != *v))
        .take(3)
        .map(|(k, _)| format!("{:?}", String::from_utf8_lossy(k)))
        .collect();
    format!("missing {missing:?}, unexpected {unexpected:?}, changed {changed:?}")
}

fn run_seed(seed: u64, family: Family) -> Counts {
    let mut run = Run::new(seed, family);
    for step in 0..STEPS {
        run.step_no = step;
        run.act();
    }
    run.step_no = STEPS;
    run.finish();
    run.counts
}

fn run_family(family: Family) -> Counts {
    let mut total = Counts::default();
    for seed in 0..SEEDS {
        total.merge(&run_seed(seed, family));
    }
    eprintln!("{family:?}: {:?}", total.0);
    total
}

/// Asserts that a run reached each event the invariants are about. Without this, a harness that
/// never crashed with a transaction open would pass.
fn assert_exercised(c: &Counts) {
    for what in [
        "power loss",
        "power loss with a writer transaction open",
        "power loss with a reader snapshot open",
        "pre-recovery reader refused at open",
        "recovery",
        "commit ok",
        "writer put",
        "checkpoint truncated the log",
        "reader snapshot begun",
        "reader snapshot refused: writer transaction open",
        "reader snapshot read",
        "writer snapshot read",
    ] {
        assert!(c.get(what) > 0, "the run never reached: {what}");
    }
}

/// Invariants: durability, structure, reader safety and liveness, with every crash mode.
#[test]
fn power_loss_with_mixed_crash_modes_keeps_committed_state_and_reader_safety() {
    assert_exercised(&run_family(Family::Any));
}

/// The same invariants, with every power loss dropping all unsynced writes.
#[test]
fn power_loss_dropping_unsynced_writes_keeps_committed_state() {
    assert_exercised(&run_family(Family::Drop));
}

/// The same invariants, with every power loss keeping a random subset of unsynced writes.
#[test]
fn power_loss_keeping_random_unsynced_writes_keeps_committed_state() {
    assert_exercised(&run_family(Family::Keep));
}

/// The same invariants, with every power loss tearing unsynced writes at random lengths.
#[test]
fn power_loss_tearing_unsynced_writes_keeps_committed_state() {
    assert_exercised(&run_family(Family::Torn));
}

/// Reader safety at an unsafe point, deterministically: a writer transaction is open after
/// recovery, and its uncommitted write has been checkpointed into the data file. A read-only
/// handle opened then must refuse a snapshot.
#[test]
fn reader_refuses_snapshots_while_a_recovered_writer_has_a_transaction_open() {
    let vfs = SimVfs::new();
    let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
    let t = w.begin().unwrap();
    w.put(t, b"kept", b"1").unwrap();
    w.commit(t).unwrap();
    drop(w);
    vfs.crash(CrashMode::DropUnsynced);

    let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
    let t = w.begin().unwrap();
    w.put(t, b"in-flight", b"2").unwrap();
    w.checkpoint().unwrap();

    let mut r = BTree::open_read_only(&vfs, PATH, CACHE).unwrap();
    assert!(
        matches!(r.begin_snapshot(), Err(Error::Conflict(_))),
        "a snapshot was taken at an unsafe point"
    );

    w.commit(t).unwrap();
    let s = r.begin_snapshot().unwrap();
    assert_eq!(r.get(s, b"in-flight").unwrap(), Some(b"2".to_vec()));
    r.commit(s).unwrap();
}

/// Recovery rolls back losers: a write that a checkpoint put into the data file, from a
/// transaction that never committed, is gone after a power loss.
#[test]
fn losers_checkpointed_before_power_loss_are_gone_after_recovery() {
    let vfs = SimVfs::new();
    let mut w = BTree::create(&vfs, PATH, PAGE, CACHE).unwrap();
    let t = w.begin().unwrap();
    w.put(t, b"kept", b"1").unwrap();
    w.commit(t).unwrap();
    let t = w.begin().unwrap();
    w.put(t, b"loser", b"2").unwrap();
    w.checkpoint().unwrap();
    drop(w);
    vfs.crash(CrashMode::DropUnsynced);

    let mut w = BTree::open(&vfs, PATH, CACHE).unwrap();
    w.check().unwrap();
    assert_eq!(
        w.entries().unwrap(),
        vec![(b"kept".to_vec(), b"1".to_vec())],
        "an uncommitted write survived recovery"
    );
}
