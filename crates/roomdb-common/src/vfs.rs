use std::io;
use std::sync::atomic::AtomicU64;

/// The only way RoomDB reaches storage. Production uses `roomdb_storage::os::OsVfs`;
/// tests use `roomdb_sim::SimVfs`, which can crash, drop unsynced writes and replay.
///
/// # Directory durability
///
/// A file's name is part of the directory, not of the file. After [`Vfs::create`]
/// or [`Vfs::remove`], the change is only guaranteed to survive a crash once
/// [`Vfs::sync_dir`] returns `Ok`.
/// A file system. Implementations are cheap to clone: a handle keeps its own copy so it can open
/// files after the call that created it.
pub trait Vfs: Clone {
    /// Handle to an open file.
    type File: VfsFile;

    /// Creates a new file. Fails if the name already exists.
    fn create(&self, path: &str) -> io::Result<Self::File>;

    /// Opens an existing file for reading and writing.
    fn open(&self, path: &str) -> io::Result<Self::File>;

    /// Reports whether a file with this name exists.
    fn exists(&self, path: &str) -> io::Result<bool>;

    /// Removes a file by name.
    fn remove(&self, path: &str) -> io::Result<()>;

    /// Makes pending creates and removes in `dir` durable.
    fn sync_dir(&self, dir: &str) -> io::Result<()>;
}

/// Mode for a file lock. Exclusive is the write lease; shared is for readers (later).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// Many holders may share the range.
    Shared,
    /// One holder; excludes all others.
    Exclusive,
}

/// Memory shared between processes that map the same coordination file (M2).
pub trait SharedRegion: Send + Sync {
    /// Size of the region in bytes.
    fn len(&self) -> usize;

    /// Returns true if the region is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Atomic word at a byte offset, which must be 8-byte aligned and in range.
    fn atomic_u64(&self, offset: usize) -> &AtomicU64;
}

/// An open file.
///
/// # Durability contract
///
/// After [`VfsFile::sync`] returns `Ok`, every byte written to this file before
/// the call, and the file's length, survive a power loss. Bytes written after
/// the last successful `sync` may be lost, partly kept, or reordered. A write
/// that spans a page boundary is not guaranteed to be atomic; the WAL in M2
/// is what makes multi-page changes atomic.
pub trait VfsFile {
    /// Current length in bytes.
    fn size(&self) -> io::Result<u64>;

    /// Reads exactly `buf.len()` bytes at `offset`. Fails with `UnexpectedEof` past the end.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;

    /// Writes all of `buf` at `offset`, extending the file if needed.
    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()>;

    /// Sets the file length, truncating or zero-extending.
    fn set_len(&mut self, len: u64) -> io::Result<()>;

    /// Flushes data and length to durable storage. See the durability contract above.
    fn sync(&mut self) -> io::Result<()>;

    /// Takes a lock on the whole file, without waiting. Fails with `WouldBlock` if
    /// another open handle holds a conflicting lock. Locks belong to this handle:
    /// they end when it is unlocked, dropped, or its process dies.
    fn lock(&mut self, mode: LockMode) -> io::Result<()>;

    /// Releases this handle's lock, if it holds one.
    fn unlock(&mut self) -> io::Result<()>;

    /// Maps `len` bytes of this file as shared memory. Signature fixed in M1; implemented in M2.
    fn map_shared(&mut self, len: usize) -> io::Result<Box<dyn SharedRegion>>;

    /// Nanoseconds on a clock that never goes backwards and is the same for every handle
    /// on the machine, so one process can judge the age of another's snapshot.
    fn monotonic_nanos(&self) -> u64;
}
