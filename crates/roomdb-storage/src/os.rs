//! Production backend for the OS boundary (Unix and Windows).
//!
//! This is the only module in RoomDB that calls the operating system directly,
//! so the determinism lints are allowed here and nowhere else. Each platform compiles
//! only its own calls. File locks are not here: `OsFile` uses std's `try_lock` family.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::File;
use std::io;

pub use crate::os_file::OsFile;
pub use crate::os_region::OsRegion;
pub use crate::os_vfs::OsVfs;
pub use crate::system_clock::SystemClock;

/// Maps the first `len` bytes of `file` shared with other processes.
#[cfg(unix)]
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

/// Maps the first `len` bytes of `file` shared with other processes. The caller has already
/// extended the file to at least `len` bytes. The mapping handle is closed once the view
/// exists, because the view keeps the mapping alive.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn map_file(file: &File, len: usize) -> io::Result<OsRegion> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE,
    };
    // SAFETY: the handle belongs to `file`, which outlives the call. Null security attributes
    // and a null name are allowed. A maximum size of zero maps the whole file, which is at
    // least `len` bytes long.
    let mapping = unsafe {
        CreateFileMappingW(
            file.as_raw_handle(),
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            0,
            std::ptr::null(),
        )
    };
    if mapping.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `mapping` is the live mapping handle from the call above. A zero offset and
    // `len` bytes map from the start of the file, which is at least that long.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, len) };
    // Read the error before CloseHandle, which may overwrite it.
    let failure = view.Value.is_null().then(io::Error::last_os_error);
    // SAFETY: `mapping` is valid and closed exactly once. An open view keeps its mapping
    // alive, so closing the handle now does not drop the view.
    unsafe { CloseHandle(mapping) };
    if let Some(err) = failure {
        return Err(err);
    }
    Ok(OsRegion {
        ptr: view.Value.cast(),
        len,
    })
}

/// Reads `CLOCK_MONOTONIC`, which both Linux and macOS share across processes. It
/// returns zero only if the system clock is unavailable, which these platforms do not do.
#[cfg(unix)]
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

/// Reads `QueryPerformanceCounter`, which Windows keeps for the whole machine, so every process
/// sees the same timeline, as with `CLOCK_MONOTONIC`. The count is scaled to nanoseconds in
/// `u128` and then truncated to `u64`. Windows does not document whether the counter keeps
/// running through a suspend, so this clock makes no suspend promise. Returns zero if the
/// counter is unavailable, as the Unix code does.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn monotonic_clock() -> u64 {
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    let mut count: i64 = 0;
    let mut frequency: i64 = 0;
    // SAFETY: the pointer names a live local i64 that is written only during the call.
    let counted = unsafe { QueryPerformanceCounter(&mut count) };
    // SAFETY: the pointer names a live local i64 that is written only during the call.
    let scaled = unsafe { QueryPerformanceFrequency(&mut frequency) };
    if counted == 0 || scaled == 0 || frequency <= 0 || count < 0 {
        return 0;
    }
    ((count as u128 * 1_000_000_000) / frequency as u128) as u64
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

/// Linux and Windows: `sync_data` flushes the data and the length needed to read it back
/// (`fdatasync` on Linux, `FlushFileBuffers` on Windows).
#[cfg(not(target_os = "macos"))]
pub(crate) fn sync_durably(file: &File) -> io::Result<()> {
    file.sync_data()
}
