//! A `Vfs` that pauses before each read. The multi-process tests give it to a reader, so a page
//! read stays open for longer, and a checkpoint of another process can rewrite the page while the
//! read is still in progress. Writes, syncs and locks pass straight through.

use std::io;
use std::time::Duration;

use roomdb_common::{LockMode, SharedRegion, Vfs, VfsFile};

/// Wraps a `Vfs` or a file. Each `read_at` on the file at `slow_path` sleeps for `pause` first.
/// Other files pass through unpaused, unless the wrapper was made with [`Slow::all`], which
/// pauses every file.
#[derive(Clone)]
pub(crate) struct Slow<T> {
    inner: T,
    pause: Duration,
    slow_path: String,
    all: bool,
}

impl<T> Slow<T> {
    /// Wraps `inner` so that reads of the file named `slow_path` pause for `pause`.
    pub(crate) fn new(inner: T, pause: Duration, slow_path: &str) -> Self {
        Self {
            inner,
            pause,
            slow_path: slow_path.to_owned(),
            all: false,
        }
    }

    /// Wraps `inner` so that reads of every file pause for `pause`, the data file and the
    /// control file and both logs alike.
    pub(crate) fn all(inner: T, pause: Duration) -> Self {
        Self {
            inner,
            pause,
            slow_path: String::new(),
            all: true,
        }
    }

    /// The pause for a file opened as `path`.
    fn pause_for(&self, path: &str) -> Duration {
        if self.all || path == self.slow_path {
            self.pause
        } else {
            Duration::ZERO
        }
    }
}

impl<V: Vfs> Vfs for Slow<V> {
    type File = Slow<V::File>;

    fn create(&self, path: &str) -> io::Result<Self::File> {
        Ok(Slow::file(self.inner.create(path)?, self.pause_for(path)))
    }

    fn open(&self, path: &str) -> io::Result<Self::File> {
        Ok(Slow::file(self.inner.open(path)?, self.pause_for(path)))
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

impl<F> Slow<F> {
    /// Wraps an open file. Its reads pause for `pause`.
    fn file(inner: F, pause: Duration) -> Self {
        Self {
            inner,
            pause,
            slow_path: String::new(),
            all: false,
        }
    }
}

impl<F: VfsFile> VfsFile for Slow<F> {
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }

    #[allow(clippy::disallowed_methods)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        std::thread::sleep(self.pause);
        self.inner.read_at(buf, offset)
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_at(buf, offset)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.inner.sync()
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
