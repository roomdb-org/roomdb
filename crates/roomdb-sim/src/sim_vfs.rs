use crate::CrashMode;
use crate::SimFile;
use crate::SplitMix64;
use crate::charge;
use crate::disk_state::DiskState;
use crate::file_state::FileState;
use roomdb_common::{Rng, Vfs};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

/// In-memory disk. Cloning shares the same disk.
#[derive(Debug, Clone, Default)]
pub struct SimVfs {
    pub(crate) disk: Arc<Mutex<DiskState>>,
}

impl SimVfs {
    /// Creates an empty disk.
    pub fn new() -> Self {
        Self::default()
    }

    /// Moves the simulated monotonic clock forward. Every handle sees the new time.
    pub fn advance_clock(&self, nanos: u64) {
        let mut disk = self.lock();
        disk.clock_nanos += nanos;
    }

    /// Test-only fault injection. The next `n` mutating operations succeed, and the one after
    /// them fails with an injected I/O error and changes nothing. Every later mutating operation
    /// fails too, so code that ignores one error cannot carry on as if the disk had kept it.
    /// Mutating operations are `create`, `remove`, `sync_dir`, `write_at`, `set_len` and `sync`.
    /// [`SimVfs::crash`] disarms the fault, because a power cut ends the process that armed it.
    pub fn fail_after(&self, n: u64) {
        self.lock().fail_budget = Some(n);
    }

    /// Test-only fault injection. The next file sync fails with an injected I/O error and makes
    /// nothing durable, and the fault then disarms itself. Other operations are unaffected, so a
    /// test can fail one log sync and still roll back. [`SimVfs::crash`] disarms it.
    pub fn fail_next_sync(&self) {
        self.lock().fail_next_sync = true;
    }

    /// Disarms any armed fault without crashing.
    pub fn clear_fault(&self) {
        let mut disk = self.lock();
        disk.fail_budget = None;
        disk.fail_next_sync = false;
    }

    /// How many mutating operations have succeeded since this disk was created. A test runs an
    /// operation once with no fault armed and reads the difference, to learn how many operations
    /// it takes.
    pub fn mutating_ops(&self) -> u64 {
        self.lock().mutating_ops
    }

    /// Number of successful file syncs, across all files, since the simulator was created.
    /// Tests use it to count how many log syncs a group of commits shared.
    pub fn syncs(&self) -> u64 {
        self.lock().syncs
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, DiskState> {
        self.disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Simulates a power loss. Open handles are invalid afterwards; reopen by name.
    /// Shared memory reads back as zeros, so the next mapping starts fresh.
    pub fn crash(&self, mode: CrashMode) {
        self.crash_inner(mode, false);
    }

    /// Simulates a power loss in which shared memory keeps the values it held at the crash, as
    /// the coordination file does when the OS has written it back. A process that reads it
    /// before the writer recovers sees the last published safe LSN and stable LSN.
    pub fn crash_keeping_shm(&self, mode: CrashMode) {
        self.crash_inner(mode, true);
    }

    fn crash_inner(&self, mode: CrashMode, keep_shm: bool) {
        let mut disk = self.lock();
        // Every process dies in a crash, so every lock is gone.
        disk.locks.clear();
        if !keep_shm {
            disk.shm.clear();
        }
        // The process that armed an injected fault is gone too.
        disk.fail_budget = None;
        disk.fail_next_sync = false;
        let created = std::mem::take(&mut disk.created_unsynced);
        for name in created {
            disk.files.remove(&name);
        }
        let removed = std::mem::take(&mut disk.removed_unsynced);
        for (name, state) in removed {
            disk.files.insert(name, state);
        }

        let seed = match mode {
            CrashMode::DropUnsynced => None,
            CrashMode::KeepRandom(seed) | CrashMode::Torn(seed) => Some(seed),
        };
        let mut rng = seed.map(SplitMix64::new);
        for state in disk.files.values_mut() {
            let mut survived = state.durable.clone();
            for op in std::mem::take(&mut state.pending) {
                match (mode, rng.as_mut()) {
                    (CrashMode::KeepRandom(_), Some(r)) => {
                        if r.next_u64() & 1 == 1 {
                            FileState::apply(&mut survived, &op);
                        }
                    }
                    (CrashMode::Torn(_), Some(r)) => match r.next_u64() % 3 {
                        0 => {}
                        1 => FileState::apply(&mut survived, &op),
                        _ => FileState::apply(&mut survived, &op.torn_prefix(r)),
                    },
                    _ => {}
                }
            }
            state.durable = survived.clone();
            state.live = survived;
        }
    }
}

impl Vfs for SimVfs {
    type File = SimFile;

    fn create(&self, path: &str) -> io::Result<SimFile> {
        let mut disk = self.lock();
        if disk.files.contains_key(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                path.to_owned(),
            ));
        }
        charge(&mut disk)?;
        disk.files.insert(path.to_owned(), FileState::default());
        disk.created_unsynced.insert(path.to_owned());
        let owner = disk.next_owner;
        disk.next_owner += 1;
        Ok(SimFile {
            disk: Arc::clone(&self.disk),
            name: path.to_owned(),
            owner,
        })
    }

    fn open(&self, path: &str) -> io::Result<SimFile> {
        let mut disk = self.lock();
        if !disk.files.contains_key(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, path.to_owned()));
        }
        let owner = disk.next_owner;
        disk.next_owner += 1;
        Ok(SimFile {
            disk: Arc::clone(&self.disk),
            name: path.to_owned(),
            owner,
        })
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        Ok(self.lock().files.contains_key(path))
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        let mut disk = self.lock();
        if !disk.files.contains_key(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, path.to_owned()));
        }
        charge(&mut disk)?;
        let state = disk
            .files
            .remove(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.to_owned()))?;
        if !disk.created_unsynced.remove(path) {
            disk.removed_unsynced.insert(path.to_owned(), state);
        }
        Ok(())
    }

    fn sync_dir(&self, _dir: &str) -> io::Result<()> {
        // The simulator has one flat namespace, so every directory is the same.
        let mut disk = self.lock();
        charge(&mut disk)?;
        disk.created_unsynced.clear();
        disk.removed_unsynced.clear();
        Ok(())
    }
}

#[cfg(test)]
#[path = "sim_vfs_tests.rs"]
mod tests;
