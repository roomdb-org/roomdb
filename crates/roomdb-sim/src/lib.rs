//! Deterministic simulation of the OS boundary.
//!
//! [`SimVfs`] is an in-memory disk. It keeps every write made since the last
//! `sync` apart from durable data, so [`SimVfs::crash`] can drop them, keep a
//! seeded random subset, or leave them as they are. Everything it does is
//! driven by explicit calls and seeds, so a failing run replays exactly.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, atomic::AtomicU64, atomic::Ordering};

use roomdb_common::{Clock, LockMode, Rng, SharedRegion, Vfs, VfsFile};

/// How a crash treats writes made since the last sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashMode {
    /// Every unsynced write is lost. The disk reverts to its last-synced state.
    DropUnsynced,
    /// Each unsynced write independently survives with probability 1/2, drawn
    /// from a generator seeded with this value. Writes apply in issue order.
    KeepRandom(u64),
    /// Each unsynced write is dropped, applied in full, or applied only as a
    /// random prefix of its bytes (a torn write). Drawn from the seed.
    Torn(u64),
}

#[derive(Debug, Clone)]
enum Op {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
}

impl Op {
    /// The first `n` bytes of this operation, with `n` drawn from `rng`.
    /// Length changes are not torn: they apply whole or not at all.
    fn torn_prefix(&self, rng: &mut SplitMix64) -> Op {
        match self {
            Op::Write { offset, data } => {
                let n = (rng.next_u64() % (data.len() as u64 + 1)) as usize;
                Op::Write {
                    offset: *offset,
                    data: data[..n].to_vec(),
                }
            }
            Op::SetLen(len) => Op::SetLen(*len),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FileState {
    /// Contents as of the last successful sync.
    durable: Vec<u8>,
    /// Operations issued since the last sync, in order.
    pending: Vec<Op>,
    /// What reads see right now: `durable` with `pending` applied.
    live: Vec<u8>,
}

impl FileState {
    fn apply(data: &mut Vec<u8>, op: &Op) {
        match op {
            Op::Write {
                offset,
                data: bytes,
            } => {
                if bytes.is_empty() {
                    return;
                }
                let end = *offset as usize + bytes.len();
                if data.len() < end {
                    data.resize(end, 0);
                }
                data[*offset as usize..end].copy_from_slice(bytes);
            }
            Op::SetLen(len) => data.resize(*len as usize, 0),
        }
    }
}

#[derive(Debug, Default)]
struct DiskState {
    files: BTreeMap<String, FileState>,
    /// Locks held per file, by handle owner. Released when a handle drops or a crash happens.
    locks: BTreeMap<String, BTreeMap<u64, LockMode>>,
    /// Owner id for the next handle. Each open or create makes a new handle.
    next_owner: u64,
    /// Names created since the last `sync_dir`. A crash removes them.
    created_unsynced: BTreeSet<String>,
    /// Files removed since the last `sync_dir`. A crash restores them.
    removed_unsynced: BTreeMap<String, FileState>,
    /// Shared memory by file name. Every handle to the file maps the same words.
    shm: BTreeMap<String, Arc<Vec<AtomicU64>>>,
    /// The simulated monotonic clock. Moves only when a test advances it.
    clock_nanos: u64,
    /// Mutating operations that have succeeded. See [`SimVfs::mutating_ops`].
    mutating_ops: u64,
    /// Armed fault: how many more mutating operations may succeed before the next one fails.
    /// `None` when no fault is armed. See [`SimVfs::fail_after`].
    fail_budget: Option<u64>,
}

/// Counts one mutating operation against an armed fault. Fails once the budget is spent, and
/// the failing operation then changes nothing.
fn charge(disk: &mut DiskState) -> io::Result<()> {
    if let Some(left) = disk.fail_budget.as_mut() {
        if *left == 0 {
            return Err(io::Error::other(
                "injected fault: operation after the power cut",
            ));
        }
        *left -= 1;
    }
    disk.mutating_ops += 1;
    Ok(())
}

/// In-memory disk. Cloning shares the same disk.
#[derive(Debug, Clone, Default)]
pub struct SimVfs {
    disk: Arc<Mutex<DiskState>>,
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

    /// Disarms any armed fault without crashing.
    pub fn clear_fault(&self) {
        self.lock().fail_budget = None;
    }

    /// How many mutating operations have succeeded since this disk was created. A test runs an
    /// operation once with no fault armed and reads the difference, to learn how many operations
    /// it takes.
    pub fn mutating_ops(&self) -> u64 {
        self.lock().mutating_ops
    }

    fn lock(&self) -> MutexGuard<'_, DiskState> {
        self.disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Simulates a power loss. Open handles are invalid afterwards; reopen by name.
    pub fn crash(&self, mode: CrashMode) {
        let mut disk = self.lock();
        // Every process dies in a crash, so every lock is gone. Shared memory is not
        // durable: after a crash it reads back as zeros, so the next mapping starts fresh.
        disk.locks.clear();
        disk.shm.clear();
        // The process that armed an injected fault is gone too.
        disk.fail_budget = None;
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

/// Handle to one file on a [`SimVfs`].
#[derive(Debug)]
pub struct SimFile {
    disk: Arc<Mutex<DiskState>>,
    name: String,
    /// The handle's identity for locks. Two handles on one file are two processes.
    owner: u64,
}

impl Drop for SimFile {
    fn drop(&mut self) {
        // A closed handle is a closed file description: its locks go with it.
        let _ = self.unlock();
    }
}

impl SimFile {
    fn with_state<T>(&self, f: impl FnOnce(&mut FileState) -> T) -> io::Result<T> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match disk.files.get_mut(&self.name) {
            Some(state) => Ok(f(state)),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "file was removed")),
        }
    }

    /// Like `with_state`, for a mutating operation: the operation is charged against any armed
    /// fault before it touches the file, under the same lock.
    fn with_state_mut<T>(&self, f: impl FnOnce(&mut FileState) -> T) -> io::Result<T> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        charge(&mut disk)?;
        match disk.files.get_mut(&self.name) {
            Some(state) => Ok(f(state)),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "file was removed")),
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

impl VfsFile for SimFile {
    fn size(&self) -> io::Result<u64> {
        self.with_state(|s| s.live.len() as u64)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.with_state(|s| {
            let start = offset as usize;
            let end = start.checked_add(buf.len()).filter(|&e| e <= s.live.len());
            match end {
                Some(end) => {
                    buf.copy_from_slice(&s.live[start..end]);
                    Ok(())
                }
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read past end",
                )),
            }
        })?
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.with_state_mut(|s| {
            let op = Op::Write {
                offset,
                data: buf.to_vec(),
            };
            FileState::apply(&mut s.live, &op);
            s.pending.push(op);
        })
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.with_state_mut(|s| {
            let op = Op::SetLen(len);
            FileState::apply(&mut s.live, &op);
            s.pending.push(op);
        })
    }

    fn sync(&mut self) -> io::Result<()> {
        // Applying only the pending operations keeps sync proportional to the
        // data written, not to the file size.
        self.with_state_mut(|s| {
            let FileState {
                durable, pending, ..
            } = s;
            for op in pending.drain(..) {
                FileState::apply(durable, &op);
            }
        })
    }

    fn lock(&mut self, mode: LockMode) -> io::Result<()> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let holders = disk.locks.entry(self.name.clone()).or_default();
        let conflict = holders.iter().any(|(&other, &held)| {
            other != self.owner && (mode == LockMode::Exclusive || held == LockMode::Exclusive)
        });
        if conflict {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "file is locked"));
        }
        holders.insert(self.owner, mode);
        Ok(())
    }

    fn unlock(&mut self) -> io::Result<()> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(holders) = disk.locks.get_mut(&self.name) {
            holders.remove(&self.owner);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clock_nanos
    }

    fn map_shared(&mut self, len: usize) -> io::Result<Box<dyn SharedRegion>> {
        if len == 0 || !len.is_multiple_of(8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared region length must be a non-zero multiple of 8",
            ));
        }
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !disk.files.contains_key(&self.name) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "file was removed"));
        }
        let words = disk
            .shm
            .entry(self.name.clone())
            .or_insert_with(|| Arc::new((0..len / 8).map(|_| AtomicU64::new(0)).collect()));
        if words.len() * 8 != len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared region is already mapped with another length",
            ));
        }
        Ok(Box::new(SimRegion {
            words: Arc::clone(words),
        }))
    }
}

/// Shared memory on a [`SimVfs`]. Clones of the region see the same words.
#[derive(Debug)]
pub struct SimRegion {
    words: Arc<Vec<AtomicU64>>,
}

impl SharedRegion for SimRegion {
    fn len(&self) -> usize {
        self.words.len() * 8
    }

    fn atomic_u64(&self, offset: usize) -> &AtomicU64 {
        assert!(
            offset.is_multiple_of(8) && offset < self.len(),
            "offset {offset} is misaligned or out of range"
        );
        &self.words[offset / 8]
    }
}

/// SplitMix64: a small, fast, seedable generator. Not for cryptography.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a generator from a seed. The same seed gives the same sequence.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }
}

impl Rng for SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// A clock that only moves when the test advances it.
#[derive(Debug, Default)]
pub struct SimClock {
    now: AtomicU64,
}

impl SimClock {
    /// Adds `nanos` to the simulated time.
    pub fn advance(&self, nanos: u64) {
        self.now.fetch_add(nanos, Ordering::SeqCst);
    }
}

impl Clock for SimClock {
    fn now_nanos(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(f: &SimFile) -> Vec<u8> {
        let mut buf = vec![0u8; f.size().unwrap() as usize];
        f.read_at(&mut buf, 0).unwrap();
        buf
    }

    #[test]
    fn unsynced_write_is_lost_on_crash() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir(".").unwrap();
        f.write_at(b"hello", 0).unwrap();
        vfs.crash(CrashMode::DropUnsynced);
        let f = vfs.open("a").unwrap();
        assert_eq!(read_all(&f), b"");
    }

    #[test]
    fn synced_write_survives_crash() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir(".").unwrap();
        f.write_at(b"hello", 0).unwrap();
        f.sync().unwrap();
        f.write_at(b"XX", 0).unwrap();
        vfs.crash(CrashMode::DropUnsynced);
        assert_eq!(read_all(&vfs.open("a").unwrap()), b"hello");
    }

    #[test]
    fn created_file_needs_sync_dir_to_survive() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("kept").unwrap();
        f.write_at(b"x", 0).unwrap();
        f.sync().unwrap();
        vfs.crash(CrashMode::DropUnsynced);
        assert!(!vfs.exists("kept").unwrap());

        let mut f = vfs.create("kept").unwrap();
        f.write_at(b"x", 0).unwrap();
        f.sync().unwrap();
        vfs.sync_dir(".").unwrap();
        vfs.crash(CrashMode::DropUnsynced);
        assert_eq!(read_all(&vfs.open("kept").unwrap()), b"x");
    }

    #[test]
    fn removed_file_reappears_until_sync_dir() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("gone").unwrap();
        f.write_at(b"data", 0).unwrap();
        f.sync().unwrap();
        vfs.sync_dir(".").unwrap();
        vfs.remove("gone").unwrap();
        vfs.crash(CrashMode::DropUnsynced);
        assert_eq!(read_all(&vfs.open("gone").unwrap()), b"data");

        vfs.remove("gone").unwrap();
        vfs.sync_dir(".").unwrap();
        vfs.crash(CrashMode::DropUnsynced);
        assert!(!vfs.exists("gone").unwrap());
    }

    #[test]
    fn random_crash_keeps_a_subset_and_replays_from_seed() {
        let run = |seed| {
            let vfs = SimVfs::new();
            let mut f = vfs.create("a").unwrap();
            vfs.sync_dir(".").unwrap();
            f.write_at(&[0u8; 64], 0).unwrap();
            f.sync().unwrap();
            for i in 0..64u64 {
                f.write_at(&[1u8], i).unwrap();
            }
            vfs.crash(CrashMode::KeepRandom(seed));
            read_all(&vfs.open("a").unwrap())
        };
        let first = run(7);
        assert_eq!(first, run(7), "same seed must replay identically");
        assert!(first.iter().all(|&b| b <= 1));
        assert!(
            first.contains(&1) && first.contains(&0),
            "a subset should survive"
        );
        assert_ne!(first, run(8), "different seeds should differ");
    }

    #[test]
    fn torn_crash_leaves_some_prefix_of_each_unsynced_write() {
        let old = b"XXXX";
        let new = b"abcdef";
        for seed in 0..200 {
            let vfs = SimVfs::new();
            let mut f = vfs.create("a").unwrap();
            vfs.sync_dir(".").unwrap();
            f.write_at(old, 0).unwrap();
            f.sync().unwrap();
            f.write_at(new, 0).unwrap();
            vfs.crash(CrashMode::Torn(seed));
            let result = read_all(&vfs.open("a").unwrap());
            // The result must equal the old bytes with some prefix of `new` applied.
            let explained = (0..=new.len()).any(|n| {
                let mut expected = old.to_vec();
                if n > 0 {
                    if expected.len() < n {
                        expected.resize(n, 0);
                    }
                    expected[..n].copy_from_slice(&new[..n]);
                }
                expected == result
            });
            assert!(explained, "seed {seed} produced {result:?}");
        }
    }

    #[test]
    fn armed_fault_fails_every_mutation_after_n_and_crash_disarms_it() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("a").unwrap();
        vfs.sync_dir(".").unwrap();
        let before = vfs.mutating_ops();
        vfs.fail_after(2);
        f.write_at(b"ok", 0).unwrap();
        f.sync().unwrap();
        assert_eq!(vfs.mutating_ops() - before, 2);
        assert!(
            f.write_at(b"no", 2).is_err(),
            "the third mutation must fail"
        );
        assert!(f.sync().is_err(), "a failure is sticky");
        assert_eq!(read_all(&f), b"ok", "a failed write changes nothing");
        assert_eq!(
            vfs.mutating_ops() - before,
            2,
            "failed operations are not counted"
        );
        vfs.crash(CrashMode::DropUnsynced);
        let mut f = vfs.open("a").unwrap();
        f.write_at(b"fine", 0).unwrap();
        assert_eq!(vfs.mutating_ops() - before, 3);
    }

    #[test]
    fn read_past_end_is_unexpected_eof() {
        let vfs = SimVfs::new();
        let mut f = vfs.create("a").unwrap();
        f.write_at(b"ab", 0).unwrap();
        let mut buf = [0u8; 4];
        let err = f.read_at(&mut buf, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
