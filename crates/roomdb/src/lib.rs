//! RoomDB: an embeddable, transactional database.
//!
//! M1 provides a durable, ordered key-value store on one file. SQL, transactions
//! and the write-ahead log arrive in later milestones; see the design doc.
//!
//! ```
//! use roomdb::{Database, Options, OsVfs};
//!
//! # let dir = std::env::temp_dir().join(format!("roomdb-doc-{}", std::process::id()));
//! # std::fs::create_dir_all(&dir).unwrap();
//! # let path = dir.join("doc.room");
//! # let path = path.to_str().unwrap().to_owned();
//! # let _ = std::fs::remove_file(&path);
//! let vfs = OsVfs;
//! let mut db = Database::create(&vfs, &path, Options::default()).unwrap();
//! db.put(b"greeting", b"hello").unwrap();
//! db.sync().unwrap();
//! drop(db);
//!
//! let mut db = Database::open(&vfs, &path, Options::default()).unwrap();
//! assert_eq!(db.get(b"greeting").unwrap(), Some(b"hello".to_vec()));
//! # std::fs::remove_file(&path).unwrap();
//! ```

#![forbid(unsafe_code)]

pub use roomdb_common::{Error, Result, Vfs, VfsFile};
pub use roomdb_storage::os::{OsFile, OsVfs, SystemClock};

use roomdb_storage::BTree;

/// Settings for creating or opening a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Page size in bytes, used only when creating: a power of two from 4096 to 65536.
    pub page_size: u32,
    /// Pages held in memory. Minimum 2; larger values trade memory for fewer reads.
    pub cache_pages: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 8192,
            cache_pages: 1024,
        }
    }
}

/// An ordered key-value database on one file.
#[derive(Debug)]
pub struct Database<V: Vfs> {
    tree: BTree<V>,
}

impl<V: Vfs> Database<V> {
    /// Creates a new database. Fails if `path` already exists.
    pub fn create(vfs: &V, path: &str, options: Options) -> Result<Self> {
        Ok(Self {
            tree: BTree::create(vfs, path, options.page_size, options.cache_pages)?,
        })
    }

    /// Opens an existing database. The page size is read from the file; `options.page_size` is ignored.
    pub fn open(vfs: &V, path: &str, options: Options) -> Result<Self> {
        Ok(Self {
            tree: BTree::open(vfs, path, options.cache_pages)?,
        })
    }

    /// Returns the value for `key`, if present.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.tree.get(key)
    }

    /// Inserts or replaces `key`. Durable only after [`Database::sync`].
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.tree.put(key, value)
    }

    /// Removes `key`. Returns whether it was present. Durable only after [`Database::sync`].
    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.tree.delete(key)
    }

    /// Makes all changes so far durable. Returns only after the data is on stable storage.
    pub fn sync(&mut self) -> Result<()> {
        self.tree.sync()
    }

    /// Largest key accepted, in bytes.
    pub fn max_key_len(&self) -> usize {
        self.tree.max_key_len()
    }

    /// Largest value accepted, in bytes.
    pub fn max_value_len(&self) -> usize {
        self.tree.max_value_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomdb_sim::{CrashMode, SimVfs};

    #[test]
    fn synced_writes_survive_a_crash_and_unsynced_ones_do_not() {
        let vfs = SimVfs::new();
        let mut db = Database::create(
            &vfs,
            "db",
            Options {
                page_size: 4096,
                cache_pages: 4,
            },
        )
        .unwrap();
        db.put(b"kept", b"1").unwrap();
        db.sync().unwrap();
        db.put(b"lost", b"2").unwrap();
        drop(db);

        vfs.crash(CrashMode::DropUnsynced);
        let mut db = Database::open(&vfs, "db", Options::default()).unwrap();
        assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"lost").unwrap(), None);
    }
}
