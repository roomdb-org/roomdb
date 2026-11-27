//! Coordination between the processes that open one database.
//!
//! Each database has a coordination file, `<name>-shm`, that every open process maps.
//! It holds three kinds of state, all as 8-byte atomic words:
//!
//! - the **stable LSN**: a snapshot taken at this LSN sees every transaction committed
//!   before it, and no operation is half-logged. The lease holder publishes it after
//!   each commit and rollback.
//! - the **horizon**: the lowest snapshot LSN that purge may assume. Only the lease
//!   holder writes it. Every live snapshot is at or above it.
//! - one **slot** per open process, holding the snapshot LSN that process is reading
//!   at, or `NONE`.
//!
//! A process owns a slot by holding an exclusive `flock` on the slot's file,
//! `<name>-slot-<i>`. The kernel drops the lock when the process dies, so a slot whose
//! lock another process can take belongs to nobody, and its value is ignored.
//!
//! The coordination file is not durable. Its contents are rebuilt when they are missing
//! or the magic word is wrong, and the lease holder restores the stable LSN from the log
//! on every open.
//!
//! Ordering: every access is `SeqCst`. A reader publishes its snapshot and then checks
//! the horizon; the lease holder stores the horizon and then rescans the slots. Whichever
//! comes second sees the other, so a reader is never left below the horizon.

use std::io;
use std::sync::atomic::Ordering::SeqCst;

use roomdb_common::{Error, LockMode, Result, SharedRegion, Vfs, VfsFile};

/// Most processes that may have one database open at once.
pub const MAX_SLOTS: usize = 64;

/// Size of the coordination region. Only the first `SLOT_BASE + 8 * MAX_SLOTS` bytes are used.
const REGION_LEN: usize = 4096;
const MAGIC: u64 = 0x524F_4F4D_434F_4F52; // "ROOMCOOR"
const NONE: u64 = u64::MAX;
const MAGIC_AT: usize = 0;
const STABLE_AT: usize = 8;
const HORIZON_AT: usize = 16;
const SLOT_BASE: usize = 64;

fn slot_at(index: usize) -> usize {
    SLOT_BASE + 8 * index
}

/// This process's attachment to a database's coordination state.
pub(crate) struct Coord<V: Vfs> {
    region: Box<dyn SharedRegion>,
    /// A handle to every slot file. The handle at `slot` holds this process's lock.
    slots: Vec<V::File>,
    slot: usize,
}

impl<V: Vfs> Coord<V> {
    /// Attaches to the coordination state of the database at `path`, creating any of its
    /// files that are missing, and claims a free slot. Call only while holding the write lease.
    pub(crate) fn attach(vfs: &V, path: &str) -> Result<Self> {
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
                region.atomic_u64(slot_at(index)).store(NONE, SeqCst);
            }
            region.atomic_u64(STABLE_AT).store(0, SeqCst);
            region.atomic_u64(HORIZON_AT).store(0, SeqCst);
            region.atomic_u64(MAGIC_AT).store(MAGIC, SeqCst);
        }

        let mut slot = None;
        for (index, handle) in slots.iter_mut().enumerate() {
            match handle.lock(LockMode::Exclusive) {
                Ok(()) => {
                    slot = Some(index);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        let Some(slot) = slot else {
            return Err(Error::TooManyProcesses);
        };
        region.atomic_u64(slot_at(slot)).store(NONE, SeqCst);
        Ok(Self {
            region,
            slots,
            slot,
        })
    }

    /// Records that every transaction committed before `lsn` is complete and no operation
    /// is half-logged. Used at open and after each commit or rollback.
    pub(crate) fn set_stable(&self, lsn: u64) {
        self.region.atomic_u64(STABLE_AT).store(lsn, SeqCst);
    }

    /// Publishes the LSN of this process's oldest live snapshot, so the lease holder's
    /// horizon stays at or below it. The LSN must be at or above the current horizon;
    /// the lease holder only ever moves the horizon up to the stable LSN, which a snapshot
    /// taken now cannot be below.
    pub(crate) fn publish_snapshot(&self, lsn: u64) {
        self.region
            .atomic_u64(slot_at(self.slot))
            .store(lsn, SeqCst);
    }

    /// Withdraws this process's snapshot from the slot.
    pub(crate) fn clear_snapshot(&self) {
        self.region
            .atomic_u64(slot_at(self.slot))
            .store(NONE, SeqCst);
    }

    /// Computes and publishes a new horizon: the lowest LSN any live process may read at,
    /// capped at the stable LSN. Call only while holding the write lease, before purge.
    pub(crate) fn horizon(&mut self) -> Result<u64> {
        let mut candidate = self.min_snapshot()?;
        loop {
            self.region.atomic_u64(HORIZON_AT).store(candidate, SeqCst);
            // A reader that published after the scan above either sees this horizon or
            // is seen by the rescan. Lower the candidate for any reader below it.
            let rescan = self.min_snapshot()?;
            if rescan >= candidate {
                return Ok(candidate);
            }
            candidate = rescan;
        }
    }

    /// The lowest snapshot published by a live process, capped at the stable LSN.
    fn min_snapshot(&mut self) -> Result<u64> {
        let mut lowest = self.region.atomic_u64(STABLE_AT).load(SeqCst);
        for index in 0..MAX_SLOTS {
            let value = self.region.atomic_u64(slot_at(index)).load(SeqCst);
            if value == NONE || value >= lowest {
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
        // Clear the slot before the lock goes, so no reader treats a freed slot as live.
        self.region
            .atomic_u64(slot_at(self.slot))
            .store(NONE, SeqCst);
    }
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

    fn attach(vfs: &SimVfs) -> Result<Coord<SimVfs>> {
        Coord::attach(vfs, "db")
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
        assert_eq!(w.horizon().unwrap(), 100);
    }

    #[test]
    fn live_snapshot_holds_the_horizon_back() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach(&vfs).unwrap();
        w.set_stable(100);
        r.publish_snapshot(100);
        w.set_stable(200);
        assert_eq!(w.horizon().unwrap(), 100);
        r.clear_snapshot();
        assert_eq!(w.horizon().unwrap(), 200);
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
        assert_eq!(w.horizon().unwrap(), 120);
        b.clear_snapshot();
        assert_eq!(w.horizon().unwrap(), 150);
    }

    #[test]
    fn dead_process_does_not_hold_the_horizon_back() {
        let vfs = SimVfs::new();
        let mut w = attach(&vfs).unwrap();
        let r = attach(&vfs).unwrap();
        w.set_stable(100);
        r.publish_snapshot(100);
        // Every process dies in a crash: the reader's lock goes, its value stays.
        vfs.crash(CrashMode::DropUnsynced);
        w.set_stable(200);
        assert_eq!(w.horizon().unwrap(), 200);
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
        assert_eq!(again.horizon().unwrap(), 0);
        assert_eq!(again.min_snapshot().unwrap(), 0);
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
        assert_eq!(w.horizon().unwrap(), 10);
    }
}
