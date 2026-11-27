//! Coordination between the processes that open one database.
//!
//! Each database has a coordination file, `<name>-shm`, that every open process maps.
//! It holds 8-byte atomic words:
//!
//! - the **stable LSN**: a snapshot taken at this LSN sees every transaction committed
//!   before it, and no operation is half-logged. The lease holder publishes it after
//!   each commit, rollback and checkpoint.
//! - the **safe LSN**: the stable LSN at the last moment no read-write transaction was active,
//!   or zero while one is. A reader in another process takes its snapshots only at a safe LSN,
//!   so a snapshot never sees a transaction that is still running. The dependency tracker in
//!   `ssi` cannot see reads made in other processes, so this is what keeps them serializable.
//!   The lease holder zeroes it on attach and publishes it with each stable LSN.
//! - two **horizons**, written only by the lease holder. The purge horizon is the
//!   lowest snapshot that purge must keep versions for. The read horizon is the lowest
//!   snapshot a reader in another process holds, so a checkpoint can overwrite the data
//!   file only when every such reader is at or past it.
//! - one **slot** per open process, with two words: the snapshot LSN that process
//!   publishes for purge, and the one it publishes for reads. Each holds the LSN or `NONE`.
//!
//! A process owns a slot by holding an exclusive `flock` on the slot's file,
//! `<name>-slot-<i>`. The kernel drops the lock when the process dies, so a slot whose
//! lock another process can take belongs to nobody, and its words are ignored.
//!
//! The coordination file is not durable. The lease holder rebuilds it when its magic
//! word is wrong, and resets both horizons on every open.
//!
//! Ordering: every access is `SeqCst`. A process publishes its snapshot and then checks
//! the horizons. The lease holder stores a horizon and then rescans the slots. Whichever
//! comes second sees the other, so a snapshot is never below a horizon that was computed
//! without it.

use std::io;
use std::sync::atomic::Ordering::SeqCst;

use roomdb_common::{Error, LockMode, Result, SharedRegion, Vfs, VfsFile};

/// Most processes that may have one database open at once.
pub const MAX_SLOTS: usize = 64;

/// Size of the coordination region. Only the words below `SLOT_BASE + 32 * MAX_SLOTS` are used.
const REGION_LEN: usize = 4096;
const MAGIC: u64 = 0x524F_4F4D_434F_4F52; // "ROOMCOOR"
const NONE: u64 = u64::MAX;
/// Written by the lease holder over a reader's read word when the reader is older than
/// the age limit. Above every real LSN, so the minimum computations skip it.
const EXPIRED: u64 = u64::MAX - 1;
const MAGIC_AT: usize = 0;
const STABLE_AT: usize = 8;
const PURGE_HORIZON_AT: usize = 16;
const READ_HORIZON_AT: usize = 24;
/// The safe LSN. Zero means no safe snapshot exists. Offset 32 is the header's free gap.
const SAFE_AT: usize = 32;
const SLOT_BASE: usize = 64;
/// Offsets within a slot: the purge snapshot, the read snapshot, and the monotonic time
/// at which the read snapshot was pinned.
const PURGE_WORD: usize = 0;
const READ_WORD: usize = 8;
const STARTED_WORD: usize = 16;

fn slot_word(index: usize, which: usize) -> usize {
    SLOT_BASE + 32 * index + which
}

/// This process's attachment to a database's coordination state.
pub(crate) struct Coord<V: Vfs> {
    region: Box<dyn SharedRegion>,
    /// A handle to every slot file. The handle at `slot` holds this process's lock.
    slots: Vec<V::File>,
    slot: usize,
    /// Age, in monotonic nanoseconds, after which a reader's pin is expired. Only the
    /// lease holder uses it.
    max_age: u64,
}

impl<V: Vfs> Coord<V> {
    /// Attaches as the lease holder: creates any missing files, initializes the region
    /// if it is not valid, resets both horizons, and claims a free slot. Readers pinned
    /// for longer than `max_age` nanoseconds are expired by this handle's sweeps. Call
    /// only while holding the write lease.
    pub(crate) fn attach(vfs: &V, path: &str, max_age: u64) -> Result<Self> {
        let shm_name = format!("{path}-shm");
        let mut shm = if vfs.exists(&shm_name)? {
            vfs.open(&shm_name)?
        } else {
            vfs.create(&shm_name)?
        };
        let region = shm.map_shared(REGION_LEN)?;
        drop(shm);

        let mut slots = Vec::with_capacity(MAX_SLOTS);
        for index in 0..MAX_SLOTS {
            let name = slot_name(path, index);
            let handle = if vfs.exists(&name)? {
                vfs.open(&name)?
            } else {
                vfs.create(&name)?
            };
            slots.push(handle);
        }
        vfs.sync_dir(parent_dir(path))?;

        if region.atomic_u64(MAGIC_AT).load(SeqCst) != MAGIC {
            // A fresh or lost region: no process can hold a snapshot in it.
            for index in 0..MAX_SLOTS {
                for which in [PURGE_WORD, READ_WORD] {
                    region
                        .atomic_u64(slot_word(index, which))
                        .store(NONE, SeqCst);
                }
            }
            region.atomic_u64(STABLE_AT).store(0, SeqCst);
            region.atomic_u64(MAGIC_AT).store(MAGIC, SeqCst);
        }
        // The stable LSN can move backwards after a recovery cuts a torn tail, so no
        // horizon from an earlier run can be trusted. Both start at zero.
        region.atomic_u64(PURGE_HORIZON_AT).store(0, SeqCst);
        region.atomic_u64(READ_HORIZON_AT).store(0, SeqCst);
        // No read-write transaction of an earlier run can be trusted to have ended, so no safe
        // snapshot exists until this writer publishes one.
        region.atomic_u64(SAFE_AT).store(0, SeqCst);

        let slot = claim(&mut slots)?;
        let coord = Self {
            region,
            slots,
            slot,
            max_age,
        };
        coord.clear_snapshot();
        Ok(coord)
    }

    /// Attaches as a reader beside a writer. Creates nothing: the database's files must
    /// exist, and a writer must have initialized the coordination region.
    pub(crate) fn attach_reader(vfs: &V, path: &str) -> Result<Self> {
        let shm_name = format!("{path}-shm");
        if !vfs.exists(&shm_name)? {
            return Err(Error::Corrupt(
                "coordination file is missing; open the database for writing first".into(),
            ));
        }
        let mut shm = vfs.open(&shm_name)?;
        let region = shm.map_shared(REGION_LEN)?;
        drop(shm);
        if region.atomic_u64(MAGIC_AT).load(SeqCst) != MAGIC {
            return Err(Error::Corrupt(
                "coordination file is not initialized; open the database for writing first".into(),
            ));
        }

        let mut slots = Vec::with_capacity(MAX_SLOTS);
        for index in 0..MAX_SLOTS {
            slots.push(vfs.open(&slot_name(path, index))?);
        }
        let slot = claim(&mut slots)?;
        let coord = Self {
            region,
            slots,
            slot,
            // A reader never sweeps, so its limit is never used.
            max_age: u64::MAX,
        };
        coord.clear_snapshot();
        Ok(coord)
    }

    /// Records that every transaction committed before `lsn` is complete and no operation
    /// is half-logged. Used at open and after each commit, rollback and checkpoint.
    pub(crate) fn set_stable(&self, lsn: u64) {
        self.region.atomic_u64(STABLE_AT).store(lsn, SeqCst);
    }

    /// Publishes the safe LSN: the stable LSN while no read-write transaction is active, and
    /// zero while one is. Called by the lease holder after `set_stable`, so a reader that
    /// sees a safe LSN also sees a stable LSN at least as new.
    pub(crate) fn set_safe(&self, lsn: u64) {
        self.region.atomic_u64(SAFE_AT).store(lsn, SeqCst);
    }

    /// Publishes the LSN of this process's oldest in-process snapshot, so purge keeps
    /// what it reads. Checkpoints ignore it: they never affect in-process readers.
    pub(crate) fn publish_snapshot(&self, lsn: u64) {
        self.region
            .atomic_u64(slot_word(self.slot, PURGE_WORD))
            .store(lsn, SeqCst);
    }

    /// Pins a snapshot for a reader in this process and returns its LSN, which is the safe
    /// LSN. Never waits. Fails with `Error::Conflict` when no safe LSN exists, or when a horizon
    /// is above it. A refused pin publishes nothing.
    ///
    /// `held` is the oldest snapshot this process already holds, if any. Its pin stays where it
    /// is, since the safe LSN is never below it. `started` is the monotonic time the pin begins.
    ///
    /// Without `held` the pin is published before the horizons are checked. A writer that
    /// computes a horizon concurrently either sees this pin or has already published a horizon
    /// that the check refuses, by the ordering argument in the module doc.
    pub(crate) fn pin_safe(&self, held: Option<u64>, started: u64) -> Result<u64> {
        let safe = self.region.atomic_u64(SAFE_AT).load(SeqCst);
        if safe == 0 {
            return Err(no_safe_snapshot());
        }
        if let Some(oldest) = held {
            return if safe < oldest {
                Err(no_safe_snapshot())
            } else {
                Ok(safe)
            };
        }
        self.region
            .atomic_u64(slot_word(self.slot, STARTED_WORD))
            .store(started, SeqCst);
        self.region
            .atomic_u64(slot_word(self.slot, PURGE_WORD))
            .store(safe, SeqCst);
        self.region
            .atomic_u64(slot_word(self.slot, READ_WORD))
            .store(safe, SeqCst);
        let purge = self.region.atomic_u64(PURGE_HORIZON_AT).load(SeqCst);
        let read = self.region.atomic_u64(READ_HORIZON_AT).load(SeqCst);
        if purge <= safe && read <= safe {
            return Ok(safe);
        }
        self.clear_snapshot();
        Err(no_safe_snapshot())
    }

    /// Moves this process's pin from `from`, the snapshot it publishes now, up to `to`, the
    /// oldest snapshot it holds, and gives it the start time `started`. The read word changes
    /// by compare-and-swap, so a pin the writer has expired is never revived. Returns false
    /// when the swap fails. The caller then holds nothing and must clear the words.
    pub(crate) fn move_pin(&self, from: u64, to: u64, started: u64) -> bool {
        self.region
            .atomic_u64(slot_word(self.slot, STARTED_WORD))
            .store(started, SeqCst);
        self.region
            .atomic_u64(slot_word(self.slot, PURGE_WORD))
            .store(to, SeqCst);
        self.region
            .atomic_u64(slot_word(self.slot, READ_WORD))
            .compare_exchange(from, to, SeqCst, SeqCst)
            .is_ok()
    }

    /// Withdraws this process's snapshots from both words.
    pub(crate) fn clear_snapshot(&self) {
        for which in [PURGE_WORD, READ_WORD] {
            self.region
                .atomic_u64(slot_word(self.slot, which))
                .store(NONE, SeqCst);
        }
    }

    /// Whether this process's read snapshot is still `snapshot`. It stops being so when
    /// the lease holder expires the pin, so readers check it before and after each read.
    pub(crate) fn pin_valid(&self, snapshot: u64) -> bool {
        self.region
            .atomic_u64(slot_word(self.slot, READ_WORD))
            .load(SeqCst)
            == snapshot
    }

    /// Current monotonic time, from the same clock every process uses.
    pub(crate) fn now(&self) -> u64 {
        self.slots[self.slot].monotonic_nanos()
    }

    /// Expires every reader pinned for longer than the age limit. Each pin is replaced
    /// by `EXPIRED` with a compare-and-swap, so a pin a reader has just taken is never
    /// cleared by mistake. The purge word is withdrawn the same way.
    fn expire_stale(&self) {
        let now = self.now();
        for index in 0..MAX_SLOTS {
            let read_at = slot_word(index, READ_WORD);
            let read = self.region.atomic_u64(read_at).load(SeqCst);
            if read >= EXPIRED {
                continue;
            }
            let started = self
                .region
                .atomic_u64(slot_word(index, STARTED_WORD))
                .load(SeqCst);
            if now.saturating_sub(started) <= self.max_age {
                continue;
            }
            let expired = self
                .region
                .atomic_u64(read_at)
                .compare_exchange(read, EXPIRED, SeqCst, SeqCst)
                .is_ok();
            if expired {
                let purge_at = slot_word(index, PURGE_WORD);
                let purge = self.region.atomic_u64(purge_at).load(SeqCst);
                if purge < EXPIRED {
                    let _ = self
                        .region
                        .atomic_u64(purge_at)
                        .compare_exchange(purge, NONE, SeqCst, SeqCst);
                }
            }
        }
    }

    /// Computes and publishes the purge horizon, after expiring stale readers. Call only
    /// while holding the write lease.
    pub(crate) fn purge_horizon(&mut self) -> Result<u64> {
        self.expire_stale();
        self.horizon(PURGE_WORD, PURGE_HORIZON_AT)
    }

    /// Computes and publishes the read horizon, after expiring stale readers: a checkpoint
    /// may write the data file only if this is at or above the stable LSN. Call only while
    /// holding the write lease.
    pub(crate) fn read_horizon(&mut self) -> Result<u64> {
        self.expire_stale();
        self.horizon(READ_WORD, READ_HORIZON_AT)
    }

    /// Lowest published snapshot in `which`, capped at the stable LSN, stored in `horizon_at`.
    fn horizon(&mut self, which: usize, horizon_at: usize) -> Result<u64> {
        let mut candidate = self.lowest(which)?;
        loop {
            self.region.atomic_u64(horizon_at).store(candidate, SeqCst);
            // A process that published after the scan above either sees this horizon
            // or is seen by the rescan. Lower the candidate for any snapshot below it.
            let rescan = self.lowest(which)?;
            if rescan >= candidate {
                return Ok(candidate);
            }
            candidate = rescan;
        }
    }

    /// Lowest snapshot published in `which` by a live process, capped at the stable LSN.
    fn lowest(&mut self, which: usize) -> Result<u64> {
        let mut lowest = self.region.atomic_u64(STABLE_AT).load(SeqCst);
        for index in 0..MAX_SLOTS {
            let value = self.region.atomic_u64(slot_word(index, which)).load(SeqCst);
            if value >= EXPIRED || value >= lowest {
                continue;
            }
            if index == self.slot || self.is_live(index)? {
                lowest = value;
            }
        }
        Ok(lowest)
    }

    /// Whether another process holds the slot's lock. A free lock is taken and released
    /// at once, which proves the owner is gone.
    fn is_live(&mut self, index: usize) -> Result<bool> {
        let handle = &mut self.slots[index];
        match handle.lock(LockMode::Shared) {
            Ok(()) => {
                handle.unlock()?;
                Ok(false)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(e) => Err(e.into()),
        }
    }
}

impl<V: Vfs> Drop for Coord<V> {
    fn drop(&mut self) {
        // Clear the words before the lock goes, so no process treats a freed slot as live.
        self.clear_snapshot();
    }
}

/// Takes the first free slot whose lock this process can get.
fn claim<F: VfsFile>(slots: &mut [F]) -> Result<usize> {
    for (index, handle) in slots.iter_mut().enumerate() {
        match handle.lock(LockMode::Exclusive) {
            Ok(()) => return Ok(index),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::TooManyProcesses)
}

/// The refusal for a snapshot that no safe LSN allows yet.
fn no_safe_snapshot() -> Error {
    Error::Conflict("no safe snapshot is available; retry".into())
}

/// Name of a process slot's lock file.
fn slot_name(path: &str, index: usize) -> String {
    format!("{path}-slot-{index}")
}

/// Directory that holds `path`, for syncing its entries.
fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomdb_sim::{CrashMode, SimVfs};

    /// The age limit the tests use: 100 simulated nanoseconds.
    const AGE: u64 = 100;

    fn attach(vfs: &SimVfs) -> Result<Coord<SimVfs>> {
        Coord::attach(vfs, "db", AGE)
    }

    fn attach_reader(vfs: &SimVfs) -> Result<Coord<SimVfs>> {
        Coord::attach_reader(vfs, "db")
    }

    #[test]
    fn attaching_processes_get_distinct_slots() {
        let vfs = SimVfs::new();
        let a = attach(&vfs).unwrap();
        let b = attach(&vfs).unwrap();
        assert_eq!(a.slot, 0);
        assert_eq!(b.slot, 1);
    }

    #[test]
    fn slots_run_out_after_max_processes() {
        let vfs = SimVfs::new();
        let held: Vec<_> = (0..MAX_SLOTS).map(|_| attach(&vfs).unwrap()).collect();
        assert!(matches!(attach(&vfs), Err(Error::TooManyProcesses)));
        drop(held);
        assert!(attach(&vfs).is_ok());
    }

    #[test]
    fn dropped_process_frees_its_slot() {
        let vfs = SimVfs::new();
        let a = attach(&vfs).unwrap();
        drop(a);
        let b = attach(&vfs).unwrap();
        assert_eq!(b.slot, 0);
    }

    #[test]
    fn horizon_is_the_stable_lsn_without_snapshots() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        w.set_stable(100);
        assert_eq!(w.purge_horizon().unwrap(), 100);
        assert_eq!(w.read_horizon().unwrap(), 100);
    }

    #[test]
    fn live_snapshot_holds_the_horizon_back() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach(&vfs).unwrap();
        w.set_stable(100);
        r.publish_snapshot(100);
        w.set_stable(200);
        assert_eq!(w.purge_horizon().unwrap(), 100);
        r.clear_snapshot();
        assert_eq!(w.purge_horizon().unwrap(), 200);
    }

    #[test]
    fn horizon_is_the_oldest_of_several_snapshots() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let a = attach(&vfs).unwrap();
        let b = attach(&vfs).unwrap();
        w.set_stable(300);
        a.publish_snapshot(150);
        b.publish_snapshot(120);
        assert_eq!(w.purge_horizon().unwrap(), 120);
        b.clear_snapshot();
        assert_eq!(w.purge_horizon().unwrap(), 150);
    }

    #[test]
    fn in_process_snapshots_do_not_hold_the_read_horizon() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let a = attach(&vfs).unwrap();
        w.set_stable(100);
        a.publish_snapshot(40);
        assert_eq!(w.read_horizon().unwrap(), 100);
        assert_eq!(w.purge_horizon().unwrap(), 40);
    }

    /// The read word this process publishes, as the writer's sweeps see it.
    fn read_word(c: &Coord<SimVfs>) -> u64 {
        c.region
            .atomic_u64(slot_word(c.slot, READ_WORD))
            .load(SeqCst)
    }

    #[test]
    fn pinned_reader_holds_both_horizons() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(100);
        w.set_safe(100);
        assert_eq!(r.pin_safe(None, r.now()).unwrap(), 100);
        w.set_stable(200);
        assert_eq!(w.read_horizon().unwrap(), 100);
        assert_eq!(w.purge_horizon().unwrap(), 100);
        r.clear_snapshot();
        assert_eq!(w.read_horizon().unwrap(), 200);
    }

    #[test]
    fn dead_process_does_not_hold_the_horizon_back() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach(&vfs).unwrap();
        w.set_stable(100);
        r.publish_snapshot(100);
        // Every process dies in a crash: the reader's lock goes, its word stays.
        vfs.crash(CrashMode::DropUnsynced);
        w.set_stable(200);
        assert_eq!(w.purge_horizon().unwrap(), 200);
        std::mem::forget(r);
    }

    #[test]
    fn region_reads_as_fresh_after_a_crash() {
        let vfs = SimVfs::new();
        let w = attach(&vfs).unwrap();
        w.set_stable(50);
        drop(w);
        vfs.crash(CrashMode::DropUnsynced);
        let mut again = attach(&vfs).unwrap();
        assert_eq!(again.purge_horizon().unwrap(), 0);
        assert_eq!(again.read_horizon().unwrap(), 0);
    }

    #[test]
    fn reader_cannot_attach_before_a_writer_initializes_the_region() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("db-shm").unwrap();
        f.write_at(&[0u8; 8], 0).unwrap();
        assert!(matches!(attach_reader(&vfs), Err(Error::Corrupt(_))));
    }

    #[test]
    fn reader_older_than_the_limit_stops_holding_the_horizons() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(50);
        w.set_safe(50);
        assert_eq!(r.pin_safe(None, r.now()).unwrap(), 50);
        vfs.advance_clock(AGE + 1);
        w.set_stable(200);
        assert_eq!(w.read_horizon().unwrap(), 200);
        assert_eq!(w.purge_horizon().unwrap(), 200);
        assert!(!r.pin_valid(50), "the reader must see its pin is gone");
    }

    #[test]
    fn reader_within_the_limit_still_holds_the_horizons() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(50);
        w.set_safe(50);
        r.pin_safe(None, r.now()).unwrap();
        vfs.advance_clock(AGE);
        w.set_stable(200);
        assert_eq!(w.read_horizon().unwrap(), 50);
        assert!(r.pin_valid(50));
    }

    #[test]
    fn expired_reader_can_pin_again() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(50);
        w.set_safe(50);
        r.pin_safe(None, r.now()).unwrap();
        vfs.advance_clock(AGE + 1);
        w.set_stable(200);
        w.set_safe(200);
        w.read_horizon().unwrap();
        assert_eq!(r.pin_safe(None, r.now()).unwrap(), 200);
        assert!(r.pin_valid(200));
        assert_eq!(w.read_horizon().unwrap(), 200);
    }

    #[test]
    fn pin_without_a_safe_lsn_is_refused_and_publishes_nothing() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(100);
        // A fresh writer publishes no safe LSN until it says so.
        assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
        assert_eq!(read_word(&r), NONE);
        assert_eq!(w.read_horizon().unwrap(), 100);
    }

    #[test]
    fn pin_is_refused_when_a_horizon_is_above_the_safe_lsn() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(200);
        w.set_safe(100);
        // Nothing holds a snapshot, so the purge horizon moves up to the stable LSN.
        assert_eq!(w.purge_horizon().unwrap(), 200);
        assert!(matches!(r.pin_safe(None, r.now()), Err(Error::Conflict(_))));
        assert_eq!(
            read_word(&r),
            NONE,
            "a refused pin must leave the words as they were"
        );
    }

    #[test]
    fn held_pin_does_not_move_when_a_newer_safe_lsn_is_taken() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(100);
        w.set_safe(100);
        let first = r.pin_safe(None, r.now()).unwrap();
        w.set_stable(200);
        w.set_safe(200);
        assert_eq!(r.pin_safe(Some(first), r.now()).unwrap(), 200);
        assert_eq!(
            read_word(&r),
            100,
            "the pin stays at the oldest snapshot held"
        );
        assert_eq!(w.read_horizon().unwrap(), 100);
    }

    #[test]
    fn move_pin_refuses_a_pin_the_writer_expired() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach_reader(&vfs).unwrap();
        w.set_stable(50);
        w.set_safe(50);
        r.pin_safe(None, r.now()).unwrap();
        vfs.advance_clock(AGE + 1);
        w.read_horizon().unwrap();
        assert!(
            !r.move_pin(50, 60, r.now()),
            "an expired pin must not be revived"
        );
        assert_eq!(read_word(&r), EXPIRED);
    }

    #[test]
    fn horizon_never_passes_the_stable_lsn() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach(&vfs).unwrap();
        w.set_stable(10);
        // A snapshot begun after the last commit is above the stable LSN; the horizon
        // stays at the stable LSN, which is equivalent because nothing commits in between.
        r.publish_snapshot(20);
        assert_eq!(w.purge_horizon().unwrap(), 10);
    }
}
