//! A file whose syncs pause and are counted. See `slow_sync.rs`.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use roomdb::OsFile;
use roomdb_common::{LockMode, SharedRegion, VfsFile};

/// Wraps an OS file. Each `sync` sleeps for `pause`. If `fail` is armed, the sync fails once instead
/// of syncing. Otherwise it syncs, then bumps the shared count.
pub(crate) struct SlowSyncFile {
    inner: OsFile,
    pause: Duration,
    syncs: Arc<AtomicU64>,
    fail: Arc<AtomicBool>,
}

impl SlowSyncFile {
    pub(crate) fn new(
        inner: OsFile,
        pause: Duration,
        syncs: Arc<AtomicU64>,
        fail: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            pause,
            syncs,
            fail,
        }
    }
}

impl VfsFile for SlowSyncFile {
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.inner.read_at(buf, offset)
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_at(buf, offset)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }

    #[allow(clippy::disallowed_methods)]
    fn sync(&mut self) -> io::Result<()> {
        // The pause is what lets other commits append while this sync is running.
        std::thread::sleep(self.pause);
        if self.fail.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("injected sync failure"));
        }
        self.inner.sync()?;
        self.syncs.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn lock(&mut self, mode: LockMode) -> io::Result<()> {
        self.inner.lock(mode)
    }

    fn unlock(&mut self) -> io::Result<()> {
        self.inner.unlock()
    }

    fn map_shared(&mut self, len: usize) -> io::Result<Box<dyn SharedRegion>> {
        self.inner.map_shared(len)
    }

    fn monotonic_nanos(&self) -> u64 {
        self.inner.monotonic_nanos()
    }
}
