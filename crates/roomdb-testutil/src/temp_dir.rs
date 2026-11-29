use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Gives each directory a name that no earlier call in this process has used.
static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

/// A new empty directory under the system temporary directory. The directory and everything in it
/// are removed when the value is dropped.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates the directory. The name includes the process id and a counter, and a name already on
    /// disk is skipped, so a leftover directory from an earlier run is never reused.
    pub fn new() -> io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT_NAME.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("roomdb-{pid}-{n}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Cleanup is best effort. A failure here leaves a directory in the temp dir and must not
        // panic during unwinding.
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
#[path = "temp_dir_tests.rs"]
mod tests;
