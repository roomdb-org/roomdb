//! Production backend for the OS boundary (Unix only in M1).
//!
//! This is the only module in RoomDB that calls the operating system directly,
//! so the determinism lints are allowed here and nowhere else.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::File;
use std::io;

pub use crate::os_file::OsFile;
pub use crate::os_region::OsRegion;
pub use crate::os_vfs::OsVfs;
pub use crate::system_clock::SystemClock;

/// Maps the first `len` bytes of `file` shared with other processes.
#[allow(unsafe_code)]
pub(crate) fn map_file(file: &File, len: usize) -> io::Result<OsRegion> {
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
pub(crate) fn monotonic_clock() -> u64 {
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
pub(crate) fn flock(file: &File, op: libc::c_int) -> io::Result<()> {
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
pub(crate) fn sync_durably(file: &File) -> io::Result<()> {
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
pub(crate) fn sync_durably(file: &File) -> io::Result<()> {
    file.sync_data()
}
