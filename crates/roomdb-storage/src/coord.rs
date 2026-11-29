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
//! - the **data-written word**: the highest log position the lease holder has let the data
//!   file receive. A checkpoint raises it to the log end after its gate passes and before it
//!   flushes a page. Every page in the data file is below it, so a pin above it is refused.
//!   It is zeroed when the region is first initialized and by `create`, never lowered by a
//!   checkpoint, and kept across a writer restart, so a reader holding a safe LSN from before
//!   the restart is still refused.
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
//!
//! Why no accepted pin at S sits beside a page above S. Let C be a checkpoint that flushes such
//! a page, so its log position `at` is above S. Write `h` for C's last horizon store, `s` for its
//! final scan of the read words, `d` for its data-written store and `f` for its flush. Program
//! order gives `h < s < d < f`, and no later checkpoint's store falls before `f`. Let a reader
//! pinning S store its read word at `r1`, load the horizons at `r2` and load the data-written
//! word at `r3`, with `r1 < r2 < r3`.
//!
//! If the reader's word still held S at `s`, the scan would lower C's horizon below `at`, and
//! C would refuse. So either the sweep expired the reader's word before `s`, or `r1 > s`.
//! Take `r1 > s` first. If `r3 > d`, the reader loads `at` and refuses. If `r3 < d`, then
//! `r2 < f`, and `r2` reads the value of `h`, which is at least `at`, so it refuses.
//!
//! That leaves the expiry case. A pin accepted in it was expired before `s`, so before `f`.
//! Its word then stays `EXPIRED` until the reader stores again, and each read is followed by a
//! check of the word. A page written at `f` can be read only after `f`, so that check sees the
//! expiry, and the read fails with `SnapshotTooOld` rather than returning a page above S.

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
/// The safe LSN. Zero means no safe snapshot exists.
const SAFE_AT: usize = 32;
/// The data-written word. Offsets 48 and 56 are free.
const DATA_WRITTEN_AT: usize = 40;
const SLOT_BASE: usize = 64;
/// Offsets within a slot: the purge snapshot, the read snapshot, and the monotonic time
/// at which the read snapshot was pinned.
const PURGE_WORD: usize = 0;
const READ_WORD: usize = 8;
const STARTED_WORD: usize = 16;

fn slot_word(index: usize, which: usize) -> usize {
    SLOT_BASE + 32 * index + which
}

/// Points in `pin_safe` where a test can run code. Each one fires at most once per arming.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinPoint {
    /// After the safe LSN is loaded, before this process publishes its pin.
    AfterSafeLoad,
    /// After the read word is stored, before the horizons and the data-written word are loaded.
    AfterReadStore,
}

#[cfg(test)]
type PinHook = (PinPoint, Box<dyn FnOnce()>);

#[cfg(test)]
thread_local! {
    static PIN_HOOK: std::cell::RefCell<Option<PinHook>> = const { std::cell::RefCell::new(None) };
}

/// Arms `hook` to run once at `point` during the next `pin_safe` on this thread.
#[cfg(test)]
pub(crate) fn set_pin_hook(point: PinPoint, hook: Box<dyn FnOnce()>) {
    PIN_HOOK.with(|slot| *slot.borrow_mut() = Some((point, hook)));
}

#[cfg(test)]
fn run_pin_hook(point: PinPoint) {
    let hook = PIN_HOOK.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|(p, _)| *p == point) {
            slot.take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(all(test, loom))]
#[path = "coord_loom_tests.rs"]
mod loom_tests;

/// This process's attachment to a database's coordination state.
pub(crate) struct Coord<V: Vfs> {
    region: Box<dyn SharedRegion>,
    /// The file system and database path, to open another slot file when a liveness probe needs it.
    vfs: V,
    path: String,
    /// This handle's own slot file. Its lock is held for as long as the handle lives.
    own: V::File,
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
        Self::attach_region(vfs, path, region, max_age)
    }

    /// Attaches as the lease holder over a mapped region. See `attach`.
    fn attach_region(
        vfs: &V,
        path: &str,
        region: Box<dyn SharedRegion>,
        max_age: u64,
    ) -> Result<Self> {
        // Every slot file is created once, here. A handle opens only the slot it claims, and the
        // others only when a liveness probe needs them.
        for index in 0..MAX_SLOTS {
            let name = slot_name(path, index);
            if !vfs.exists(&name)? {
                drop(vfs.create(&name)?);
            }
        }
        vfs.sync_dir(parent_dir(path))?;

        if region.word(MAGIC_AT).load(SeqCst) != MAGIC {
            // A fresh or lost region: no process can hold a snapshot in it.
            for index in 0..MAX_SLOTS {
                for which in [PURGE_WORD, READ_WORD] {
                    region.word(slot_word(index, which)).store(NONE, SeqCst);
                }
            }
            region.word(STABLE_AT).store(0, SeqCst);
            region.word(DATA_WRITTEN_AT).store(0, SeqCst);
            region.word(MAGIC_AT).store(MAGIC, SeqCst);
        }
        // The stable LSN can move backwards after a recovery cuts a torn tail, so no
        // horizon from an earlier run can be trusted. Both start at zero.
        region.word(PURGE_HORIZON_AT).store(0, SeqCst);
        region.word(READ_HORIZON_AT).store(0, SeqCst);
        // No read-write transaction of an earlier run can be trusted to have ended, so no safe
        // snapshot exists until this writer publishes one.
        region.word(SAFE_AT).store(0, SeqCst);

        let (slot, own) = claim(vfs, path)?;
        let coord = Self {
            region,
            vfs: vfs.clone(),
            path: path.to_owned(),
            own,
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
        Self::attach_reader_region(vfs, path, region)
    }

    /// Attaches as a reader over a mapped region. See `attach_reader`.
    fn attach_reader_region(vfs: &V, path: &str, region: Box<dyn SharedRegion>) -> Result<Self> {
        if region.word(MAGIC_AT).load(SeqCst) != MAGIC {
            return Err(Error::Corrupt(
                "coordination file is not initialized; open the database for writing first".into(),
            ));
        }

        let (slot, own) = claim(vfs, path)?;
        let coord = Self {
            region,
            vfs: vfs.clone(),
            path: path.to_owned(),
            own,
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
        self.region.word(STABLE_AT).store(lsn, SeqCst);
    }

    /// Publishes the safe LSN: the stable LSN while no read-write transaction is active, and
    /// zero while one is. Called by the lease holder after `set_stable`. Readers in other
    /// processes read only the safe LSN, so the order of the two stores is not relied on across
    /// processes. The writer's own horizon reads see both stores, since it runs them in program order.
    pub(crate) fn set_safe(&self, lsn: u64) {
        self.region.word(SAFE_AT).store(lsn, SeqCst);
    }

    /// Raises the data-written word to `lsn`. Called by the lease holder before a checkpoint
    /// flushes any page, with the log end that `publish_stable` returned. That log end was synced
    /// first, and every page the flush writes is below it, since the flush runs before the
    /// checkpoint record is appended. The word never goes down, so a later attach cannot lower it.
    pub(crate) fn note_data_written(&self, lsn: u64) {
        self.region.word(DATA_WRITTEN_AT).fetch_max(lsn, SeqCst);
    }

    /// Sets the data-written word to zero. Used only by `create`, which starts a database that
    /// has no data file anyone can read, even if an old coordination file is still present.
    pub(crate) fn clear_data_written(&self) {
        self.region.word(DATA_WRITTEN_AT).store(0, SeqCst);
    }

    /// Publishes the LSN of this process's oldest in-process snapshot, so purge keeps
    /// what it reads. Checkpoints ignore it: they never affect in-process readers.
    pub(crate) fn publish_snapshot(&self, lsn: u64) {
        self.region
            .word(slot_word(self.slot, PURGE_WORD))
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
        let safe = self.region.word(SAFE_AT).load(SeqCst);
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
        #[cfg(test)]
        run_pin_hook(PinPoint::AfterSafeLoad);
        self.region
            .word(slot_word(self.slot, STARTED_WORD))
            .store(started, SeqCst);
        self.region
            .word(slot_word(self.slot, PURGE_WORD))
            .store(safe, SeqCst);
        self.region
            .word(slot_word(self.slot, READ_WORD))
            .store(safe, SeqCst);
        #[cfg(test)]
        run_pin_hook(PinPoint::AfterReadStore);
        // The data-written word is loaded last, after both horizons, as the module doc's
        // ordering argument needs.
        let purge = self.region.word(PURGE_HORIZON_AT).load(SeqCst);
        let read = self.region.word(READ_HORIZON_AT).load(SeqCst);
        let written = self.region.word(DATA_WRITTEN_AT).load(SeqCst);
        if purge <= safe && read <= safe && written <= safe {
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
            .word(slot_word(self.slot, STARTED_WORD))
            .store(started, SeqCst);
        self.region
            .word(slot_word(self.slot, PURGE_WORD))
            .store(to, SeqCst);
        self.region
            .word(slot_word(self.slot, READ_WORD))
            .compare_exchange(from, to, SeqCst, SeqCst)
            .is_ok()
    }

    /// Withdraws this process's snapshots from both words.
    pub(crate) fn clear_snapshot(&self) {
        for which in [PURGE_WORD, READ_WORD] {
            self.region
                .word(slot_word(self.slot, which))
                .store(NONE, SeqCst);
        }
    }

    /// Whether this process's read snapshot is still `snapshot`. It stops being so when
    /// the lease holder expires the pin, so readers check it before and after each read.
    pub(crate) fn pin_valid(&self, snapshot: u64) -> bool {
        self.region
            .word(slot_word(self.slot, READ_WORD))
            .load(SeqCst)
            == snapshot
    }

    /// This process's read word, for tests that check a refused pin published nothing.
    #[cfg(test)]
    pub(crate) fn read_word_for_test(&self) -> u64 {
        self.region
            .word(slot_word(self.slot, READ_WORD))
            .load(SeqCst)
    }

    /// Current monotonic time, from the same clock every process uses.
    pub(crate) fn now(&self) -> u64 {
        self.own.monotonic_nanos()
    }

    /// Expires every reader pinned for longer than the age limit. Each pin is replaced
    /// by `EXPIRED` with a compare-and-swap, so a pin a reader has just taken is never
    /// cleared by mistake. The purge word is withdrawn the same way.
    fn expire_stale(&self) {
        let now = self.now();
        for index in 0..MAX_SLOTS {
            let read_at = slot_word(index, READ_WORD);
            let read = self.region.word(read_at).load(SeqCst);
            if read >= EXPIRED {
                continue;
            }
            let started = self
                .region
                .word(slot_word(index, STARTED_WORD))
                .load(SeqCst);
            if now.saturating_sub(started) <= self.max_age {
                continue;
            }
            let expired = self
                .region
                .word(read_at)
                .compare_exchange(read, EXPIRED, SeqCst, SeqCst)
                .is_ok();
            if expired {
                let purge_at = slot_word(index, PURGE_WORD);
                let purge = self.region.word(purge_at).load(SeqCst);
                if purge < EXPIRED {
                    let _ = self
                        .region
                        .word(purge_at)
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
            self.region.word(horizon_at).store(candidate, SeqCst);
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
        let mut lowest = self.region.word(STABLE_AT).load(SeqCst);
        for index in 0..MAX_SLOTS {
            let value = self.region.word(slot_word(index, which)).load(SeqCst);
            if value >= EXPIRED || value >= lowest {
                continue;
            }
            if index == self.slot || self.is_live(index)? {
                lowest = value;
            }
        }
        Ok(lowest)
    }

    /// Whether another process holds the slot's lock. The slot file is opened for this probe and
    /// closed after it. A free lock is taken and released at once, which proves the owner is gone.
    /// A slot with no file has no owner.
    fn is_live(&mut self, index: usize) -> Result<bool> {
        let mut handle = match self.vfs.open(&slot_name(&self.path, index)) {
            Ok(handle) => handle,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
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

/// Claims the first free slot. Each slot file is opened in turn and its exclusive lock taken. A
/// slot that is held is closed again. Returns the slot's index and its open file, which holds the
/// lock.
fn claim<V: Vfs>(vfs: &V, path: &str) -> Result<(usize, V::File)> {
    for index in 0..MAX_SLOTS {
        let mut handle = vfs.open(&slot_name(path, index))?;
        match handle.lock(LockMode::Exclusive) {
            Ok(()) => return Ok((index, handle)),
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
#[path = "coord_tests.rs"]
mod tests;
