//! Production backend for the OS boundary (Unix only in M1).
//!
//! This is the only module in RoomDB that calls the operating system directly,
//! so the determinism lints are allowed here and nowhere else.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::AtomicU64;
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

    fn lock(&mut self, mode: LockMode) -> io::Result<()> {
        let op = match mode {
            LockMode::Exclusive => libc::LOCK_EX,
            LockMode::Shared => libc::LOCK_SH,
        };
        flock(&self.file, op | libc::LOCK_NB)
    }

    fn unlock(&mut self) -> io::Result<()> {
        flock(&self.file, libc::LOCK_UN)
    }

    fn monotonic_nanos(&self) -> u64 {
        monotonic_clock()
    }

    fn map_shared(&mut self, len: usize) -> io::Result<Box<dyn SharedRegion>> {
        if len == 0 || !len.is_multiple_of(8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared region length must be a non-zero multiple of 8",
            ));
        }
        if self.file.metadata()?.len() < len as u64 {
            self.file.set_len(len as u64)?;
        }
        Ok(Box::new(map_file(&self.file, len)?))
    }
}

/// A `MAP_SHARED` mapping of a file's first bytes. Every process that maps the file
/// sees the same words, and the words are only read and written as atomics.
#[derive(Debug)]
pub struct OsRegion {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is shared memory that is only accessed through `AtomicU64`,
// so sending or sharing the handle cannot create a data race within this process.
#[allow(unsafe_code)]
unsafe impl Send for OsRegion {}

// SAFETY: see `Send` above; all access goes through atomics.
#[allow(unsafe_code)]
unsafe impl Sync for OsRegion {}

impl SharedRegion for OsRegion {
    fn len(&self) -> usize {
        self.len
    }

    #[allow(unsafe_code)]
    fn atomic_u64(&self, offset: usize) -> &AtomicU64 {
        assert!(
            offset.is_multiple_of(8) && offset < self.len,
            "offset {offset} is misaligned or out of range"
        );
        // SAFETY: the offset is in range and 8-aligned, and `mmap` returns page-aligned
        // memory, so the cast is aligned. The mapping lives as long as `self`.
        unsafe { &*(self.ptr.add(offset).cast::<AtomicU64>()) }
    }
}

impl Drop for OsRegion {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` came from one successful `mmap`, unmapped only here.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// Maps the first `len` bytes of `file` shared with other processes.
#[allow(unsafe_code)]
fn map_file(file: &File, len: usize) -> io::Result<OsRegion> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor belongs to `file`, which outlives the call; a null hint
    // lets the kernel pick the address; the result is checked against MAP_FAILED.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(OsRegion {
        ptr: ptr.cast(),
        len,
    })
}

/// Reads `CLOCK_MONOTONIC`, which both Linux and macOS share across processes. It
/// returns zero only if the system clock is unavailable, which these platforms do not do.
#[allow(unsafe_code)]
fn monotonic_clock() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return 0;
    }
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

/// Applies a whole-file `flock`. Locks follow the open file description, so two
/// handles conflict even inside one process, and a lock ends when its file closes.
#[allow(unsafe_code)]
fn flock(file: &File, op: libc::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor belongs to `file`, which outlives this call, and flock
    // takes no pointers.
    let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
