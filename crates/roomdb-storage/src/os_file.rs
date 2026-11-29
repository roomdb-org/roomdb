#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use crate::os::map_file;
use crate::os::monotonic_clock;
use crate::os::sync_durably;
use roomdb_common::{LockMode, SharedRegion, VfsFile};
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
#[cfg(windows)]
use windows_sys::Win32::Foundation::ERROR_NOT_LOCKED;

/// A file on disk.
#[derive(Debug)]
pub struct OsFile {
    pub(crate) file: File,
}

/// Writes part of `buf` at `offset` and returns how many bytes were written. The position
/// argument is explicit on both platforms, so no file cursor is shared.
#[cfg(unix)]
fn write_some(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    file.write_at(buf, offset)
}

/// Windows `seek_write` moves the file cursor and may write fewer bytes than asked, so the
/// caller loops.
#[cfg(windows)]
fn write_some(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    file.seek_write(buf, offset)
}

impl VfsFile for OsFile {
    fn size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    /// Windows `seek_read` may return fewer bytes than asked, so this loops. A read of zero
    /// bytes means the file ends before `buf` is full.
    #[cfg(windows)]
    fn read_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let read = self.file.seek_read(buf, offset)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read returned zero bytes",
                ));
            }
            buf = &mut buf[read..];
            offset += read as u64;
        }
        Ok(())
    }

    fn write_at(&mut self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let written = write_some(&self.file, buf, offset)?;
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

    /// Takes a whole-file lock without waiting. std maps a held lock to `WouldBlock` on both
    /// platforms: `flock` with `LOCK_NB` on Unix, and `LockFileEx` with
    /// `LOCKFILE_FAIL_IMMEDIATELY` on Windows.
    fn lock(&mut self, mode: LockMode) -> io::Result<()> {
        let result = match mode {
            LockMode::Exclusive => self.file.try_lock(),
            LockMode::Shared => self.file.try_lock_shared(),
        };
        result.map_err(io::Error::from)
    }

    fn unlock(&mut self) -> io::Result<()> {
        match self.file.unlock() {
            // On Windows, unlocking a handle that holds no lock fails with ERROR_NOT_LOCKED.
            // The contract releases a lock only if one is held, so that is not an error here.
            #[cfg(windows)]
            Err(e) if e.raw_os_error() == Some(ERROR_NOT_LOCKED as i32) => Ok(()),
            other => other,
        }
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
