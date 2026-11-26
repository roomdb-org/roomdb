//! Production backend for the OS boundary (Unix only in M1).
//!
//! This is the only module in RoomDB that calls the operating system directly,
//! so the determinism lints are allowed here and nowhere else.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use roomdb_common::{Clock, LockMode, SharedRegion, Vfs, VfsFile};

/// Real files on the local file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsVfs;

impl Vfs for OsVfs {
    type File = OsFile;

    fn create(&self, path: &str) -> io::Result<OsFile> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(OsFile { file })
    }

    fn open(&self, path: &str) -> io::Result<OsFile> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(OsFile { file })
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        Path::new(path).try_exists()
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn sync_dir(&self, dir: &str) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }
}

/// A file on disk.
#[derive(Debug)]
pub struct OsFile {
    file: File,
}

impl VfsFile for OsFile {
    fn size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    fn write_at(&mut self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let written = self.file.write_at(buf, offset)?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned zero bytes",
                ));
            }
            buf = &buf[written..];
            offset += written as u64;
        }
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync(&mut self) -> io::Result<()> {
        sync_durably(&self.file)
    }

    fn lock(&mut self, _mode: LockMode, _range: Range<u64>) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "byte-range locks arrive in M2",
        ))
    }

    fn unlock(&mut self, _range: Range<u64>) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "byte-range locks arrive in M2",
        ))
    }

    fn map_shared(&mut self, _len: usize) -> io::Result<Box<dyn SharedRegion>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "shared mappings arrive in M2",
        ))
    }
}

/// On macOS, `fsync` does not flush the drive's cache, so `F_FULLFSYNC` is required.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn sync_durably(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor belongs to `file`, which outlives this call, and
    // F_FULLFSYNC takes no argument.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Linux: `fdatasync` flushes the data and the length needed to read it back.
#[cfg(not(target_os = "macos"))]
fn sync_durably(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// Wall-clock-independent monotonic time, measured from when the clock was created.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    /// Starts a clock at zero.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_nanos(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }
}
