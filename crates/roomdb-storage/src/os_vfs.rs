#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use crate::os_file::OsFile;
use roomdb_common::Vfs;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;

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

    #[cfg(unix)]
    fn sync_dir(&self, dir: &str) -> io::Result<()> {
        std::fs::File::open(dir)?.sync_all()
    }

    /// Windows does not open a directory as a file, so there is nothing to sync here. NTFS
    /// journals metadata changes, so a create or remove reaches the disk without a directory sync.
    #[cfg(windows)]
    fn sync_dir(&self, _dir: &str) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "os_vfs_tests.rs"]
mod tests;
