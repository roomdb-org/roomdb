//! A `Vfs` over the OS backend whose log and data syncs pause and are counted. Group commit shares
//! a sync only when commits arrive during one, so the pause makes sharing visible on real files.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use roomdb::{OsFile, OsVfs, Vfs};

use super::slow_sync_file::SlowSyncFile;

/// Wraps [`OsVfs`]. Every file it opens is a [`SlowSyncFile`] sharing one sync count.
#[derive(Clone)]
pub(crate) struct SlowSync {
    inner: OsVfs,
    pause: Duration,
    syncs: Arc<AtomicU64>,
    fail: Arc<AtomicBool>,
}

impl SlowSync {
    pub(crate) fn new(pause: Duration) -> Self {
        Self {
            inner: OsVfs,
            pause,
            syncs: Arc::new(AtomicU64::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Successful file syncs made through this `Vfs` or its files so far.
    pub(crate) fn syncs(&self) -> u64 {
        self.syncs.load(Ordering::SeqCst)
    }

    /// Makes the next file sync through this `Vfs` or its files fail with an I/O error, once.
    pub(crate) fn fail_next_sync(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }

    fn wrap(&self, file: OsFile) -> SlowSyncFile {
        SlowSyncFile::new(
            file,
            self.pause,
            Arc::clone(&self.syncs),
            Arc::clone(&self.fail),
        )
    }
}

impl Vfs for SlowSync {
    type File = SlowSyncFile;

    fn create(&self, path: &str) -> io::Result<Self::File> {
        let file = self.inner.create(path)?;
        Ok(self.wrap(file))
    }

    fn open(&self, path: &str) -> io::Result<Self::File> {
        let file = self.inner.open(path)?;
        Ok(self.wrap(file))
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        self.inner.exists(path)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.inner.remove(path)
    }

    fn sync_dir(&self, dir: &str) -> io::Result<()> {
        self.inner.sync_dir(dir)
    }
}
