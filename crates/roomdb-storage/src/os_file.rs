#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use crate::os::flock;
use crate::os::map_file;
use crate::os::monotonic_clock;
use crate::os::sync_durably;
use roomdb_common::{LockMode, SharedRegion, VfsFile};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

/// A file on disk.
#[derive(Debug)]
pub struct OsFile {
    pub(crate) file: File,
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
